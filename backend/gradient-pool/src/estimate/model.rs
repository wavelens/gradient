/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use gradient_types::ids::DerivationId;
use gradient_wire::types::ResourceUsageSegment;
use serde::Serialize;

use super::{BuildEstimate, LogCurve, OwnUploadTime, log_cores};
use crate::score::weights::{
    BUILD_TIME_CORE_SLOPE, FEW_SAMPLES_SPREAD, GROUP_PRIOR_MIN_SAMPLES, MIN_INPUT_OVERLAP,
    MIN_SPREAD, OUTPUT_COUNT_BUCKETS, OWN_SAMPLE_CLIP_LOG_DISTANCE, OWN_SAMPLE_DECAY_DAYS,
    OWN_SAMPLE_PRIOR_WEIGHT, RAM_CORE_SLOPE, REFERENCE_CORES, SIMILAR_BUILDS,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Target {
    Ram,
    BuildTime,
    OutputNar,
    UploadTime,
    AverageCores,
}

impl Target {
    const ALL: [Self; 4] = [
        Self::Ram,
        Self::BuildTime,
        Self::OutputNar,
        Self::AverageCores,
    ];

    const fn core_slope(self) -> f64 {
        match self {
            Self::Ram => RAM_CORE_SLOPE,
            Self::BuildTime => BUILD_TIME_CORE_SLOPE,
            Self::OutputNar | Self::UploadTime | Self::AverageCores => 0.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    pub derivation: DerivationId,
    pub architecture: String,
    pub pname: String,
    pub input_pnames: Vec<String>,
    pub cores: Option<u32>,
    pub peak_ram_mb: Option<u64>,
    pub build_ms: Option<f64>,
    pub reported_build_ms: Option<f64>,
    pub cpu_time_ms: Option<u64>,
    pub output_nar_bytes: Option<u64>,
    pub upload_ms: Option<f64>,
    pub lower_bound: bool,
    pub created_at: NaiveDateTime,
    pub traits: DerivationTraits,
    pub usage_phases: Vec<ResourceUsageSegment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupKey {
    pub architecture: String,
    pub pname: String,
    pub input_pnames: Vec<String>,
    pub traits: DerivationTraits,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct DerivationTraits {
    pub required_features: Vec<String>,
    pub prefer_local_build: bool,
    pub outputs: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorSource {
    SimilarBuilds,
    ArchitectureFeaturesLocalOutputs,
    ArchitectureFeaturesLocal,
    ArchitectureFeatures,
    Features,
    Architecture,
}

impl PriorSource {
    const GROUPS: [(Self, usize); 5] = [
        (
            Self::ArchitectureFeaturesLocalOutputs,
            GROUP_PRIOR_MIN_SAMPLES,
        ),
        (Self::ArchitectureFeaturesLocal, GROUP_PRIOR_MIN_SAMPLES),
        (Self::ArchitectureFeatures, GROUP_PRIOR_MIN_SAMPLES),
        (Self::Features, 1),
        (Self::Architecture, 1),
    ];
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PriorGroup {
    source: PriorSource,
    architecture: Option<String>,
    required_features: Vec<String>,
    prefer_local_build: Option<bool>,
    output_bucket: Option<u32>,
}

impl PriorGroup {
    fn of(source: PriorSource, architecture: &str, traits: &DerivationTraits) -> Option<Self> {
        let with = |by_architecture: bool, features: bool, local: bool, outputs: bool| PriorGroup {
            source,
            architecture: by_architecture.then(|| architecture.to_owned()),
            required_features: if features {
                traits.required_features.clone()
            } else {
                Vec::new()
            },
            prefer_local_build: local.then_some(traits.prefer_local_build),
            output_bucket: outputs.then(|| traits.outputs.min(OUTPUT_COUNT_BUCKETS)),
        };
        Some(match source {
            PriorSource::SimilarBuilds => return None,
            PriorSource::ArchitectureFeaturesLocalOutputs => with(true, true, true, true),
            PriorSource::ArchitectureFeaturesLocal => with(true, true, true, false),
            PriorSource::ArchitectureFeatures => with(true, true, false, false),
            PriorSource::Features if traits.required_features.is_empty() => return None,
            PriorSource::Features => with(false, true, false, false),
            PriorSource::Architecture => with(true, false, false, false),
        })
    }
}

pub fn input_overlap(a: &[String], b: &[String]) -> f64 {
    let (a, b): (HashSet<&String>, HashSet<&String>) = (a.iter().collect(), b.iter().collect());
    let union = a.union(&b).count();
    if union == 0 {
        return 1.0;
    }
    a.intersection(&b).count() as f64 / union as f64
}

impl Sample {
    pub fn group(&self) -> GroupKey {
        GroupKey {
            architecture: self.architecture.clone(),
            pname: self.pname.clone(),
            input_pnames: self.input_pnames.clone(),
            traits: self.traits.clone(),
        }
    }

    fn value(&self, target: Target) -> Option<f64> {
        let raw = match target {
            Target::Ram => self.peak_ram_mb.map(|mb| mb as f64),
            Target::BuildTime if !self.lower_bound => self.build_ms,
            Target::OutputNar if !self.lower_bound => self.output_nar_bytes.map(|b| b as f64),
            Target::UploadTime if !self.lower_bound => self.upload_ms,
            Target::AverageCores if !self.lower_bound => self.average_cores(),
            Target::BuildTime | Target::OutputNar | Target::UploadTime | Target::AverageCores => {
                None
            }
        };
        raw.filter(|v| *v > 0.0).map(f64::ln)
    }

    fn average_cores(&self) -> Option<f64> {
        let build_ms = self.reported_build_ms.filter(|ms| *ms > 0.0)?;
        Some(self.cpu_time_ms? as f64 / build_ms)
    }

    fn censored(&self, target: Target) -> bool {
        target == Target::Ram && self.lower_bound
    }

    fn at_reference(&self, target: Target) -> Option<f64> {
        let cores = self.cores.map_or(0.0, log_cores);
        Some(self.value(target)? - target.core_slope() * cores)
    }
}

/// The newest measured build of every pname on one architecture, and the pnames per input.
#[derive(Clone, Debug, Default)]
struct Builds {
    newest: HashMap<String, Sample>,
    by_input: HashMap<String, Vec<String>>,
}

impl Builds {
    fn new(samples: Vec<&Sample>) -> Self {
        let mut newest = HashMap::new();
        for sample in samples.into_iter().filter(|s| !s.lower_bound) {
            newest.insert(sample.pname.clone(), sample.clone());
        }
        let mut by_input: HashMap<String, Vec<String>> = HashMap::new();
        for sample in newest.values() {
            for input in &sample.input_pnames {
                by_input
                    .entry(input.clone())
                    .or_default()
                    .push(sample.pname.clone());
            }
        }
        Self { newest, by_input }
    }

    fn similar(&self, key: &GroupKey) -> Vec<(f64, &Sample)> {
        let mut shared: HashMap<&str, usize> = HashMap::new();
        let inputs: HashSet<&String> = key.input_pnames.iter().collect();
        for input in &inputs {
            for pname in self.by_input.get(*input).into_iter().flatten() {
                *shared.entry(pname).or_default() += 1;
            }
        }
        let mut similar: Vec<(f64, &Sample)> = shared
            .into_iter()
            .map(|(pname, both)| {
                let sample = &self.newest[pname];
                let union = inputs.len() + sample.input_pnames.len() - both;
                (both as f64 / union as f64, sample)
            })
            .filter(|(overlap, _)| *overlap >= MIN_INPUT_OVERLAP)
            .collect();
        similar.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.pname.cmp(&b.1.pname)));
        similar.truncate(SIMILAR_BUILDS);
        similar
    }

    fn curve(&self, similar: &[(f64, &Sample)], target: Target) -> Option<LogCurve> {
        let points: Vec<(f64, f64)> = similar
            .iter()
            .filter_map(|(overlap, s)| Some((overlap * overlap, s.at_reference(target)?)))
            .collect();
        let total: f64 = points.iter().map(|(weight, _)| weight).sum();
        if total <= 0.0 {
            return None;
        }
        let mean = points.iter().map(|(w, v)| w * v).sum::<f64>() / total;
        let variance = points
            .iter()
            .map(|(w, v)| w * (v - mean).powi(2))
            .sum::<f64>()
            / total;
        Some(LogCurve {
            at_reference: mean,
            per_log_core: target.core_slope(),
            spread: variance.sqrt().max(FEW_SAMPLES_SPREAD),
        })
    }
}

fn median_curve(values: &mut [f64], target: Target) -> Option<LogCurve> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let median = values[values.len() / 2];
    let variance = values.iter().map(|v| (v - median).powi(2)).sum::<f64>() / values.len() as f64;
    Some(LogCurve {
        at_reference: median,
        per_log_core: target.core_slope(),
        spread: variance.sqrt().max(FEW_SAMPLES_SPREAD),
    })
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    architectures: HashMap<String, Builds>,
    group_priors: HashMap<PriorGroup, HashMap<Target, LogCurve>>,
}

impl Model {
    pub fn fit(samples: &[Sample]) -> Self {
        let mut by_architecture: HashMap<&str, Vec<&Sample>> = HashMap::new();
        let mut group_values: HashMap<PriorGroup, HashMap<Target, Vec<f64>>> = HashMap::new();
        for sample in samples {
            by_architecture
                .entry(&sample.architecture)
                .or_default()
                .push(sample);
            if sample.lower_bound {
                continue;
            }
            for (source, _) in PriorSource::GROUPS {
                let Some(group) = PriorGroup::of(source, &sample.architecture, &sample.traits)
                else {
                    continue;
                };
                let values = group_values.entry(group).or_default();
                for target in Target::ALL {
                    if let Some(value) = sample.at_reference(target) {
                        values.entry(target).or_default().push(value);
                    }
                }
            }
        }
        let min_samples: HashMap<PriorSource, usize> = PriorSource::GROUPS.into_iter().collect();
        let group_priors = group_values
            .into_iter()
            .map(|(group, by_target)| {
                let needed = min_samples[&group.source];
                let curves = by_target
                    .into_iter()
                    .filter(|(_, values)| values.len() >= needed)
                    .filter_map(|(target, mut values)| {
                        Some((target, median_curve(&mut values, target)?))
                    })
                    .collect();
                (group, curves)
            })
            .collect();
        Self {
            architectures: by_architecture
                .into_iter()
                .map(|(architecture, samples)| (architecture.to_owned(), Builds::new(samples)))
                .collect(),
            group_priors,
        }
    }

    fn group_prior(&self, key: &GroupKey, target: Target) -> Option<(PriorSource, LogCurve)> {
        PriorSource::GROUPS.into_iter().find_map(|(source, _)| {
            let group = PriorGroup::of(source, &key.architecture, &key.traits)?;
            Some((source, *self.group_priors.get(&group)?.get(&target)?))
        })
    }

    fn prior(
        &self,
        builds: &Builds,
        similar: &[(f64, &Sample)],
        key: &GroupKey,
        target: Target,
    ) -> Option<(PriorSource, LogCurve)> {
        let Some(from_similar) = builds.curve(similar, target) else {
            return self.group_prior(key, target);
        };
        let longer_group = (target == Target::BuildTime)
            .then(|| self.group_prior(key, target))
            .flatten()
            .filter(|(_, group)| group.at_reference > from_similar.at_reference);
        longer_group.or(Some((PriorSource::SimilarBuilds, from_similar)))
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded and positive"
    )]
    pub fn estimate(&self, key: &GroupKey, own: &[(f64, &Sample)]) -> BuildEstimate {
        let Some(builds) = self.architectures.get(&key.architecture) else {
            return BuildEstimate::default();
        };
        let similar = builds.similar(key);
        let prior = |target: Target| self.prior(builds, &similar, key, target);
        let blended = |target: Target, prior: Option<(PriorSource, LogCurve)>| {
            prior.map(|(_, curve)| blend(curve, own, target))
        };
        let curve = |target: Target| blended(target, prior(target));
        let build_time_prior = prior(Target::BuildTime);
        let ram = curve(Target::Ram);
        let build_time = blended(Target::BuildTime, build_time_prior);
        let avg_cores = curve(Target::AverageCores).map(|c| c.median(REFERENCE_CORES));
        let usage_phases = scale_recent_phase_profile(
            own,
            build_time.map(|c| c.median(REFERENCE_CORES)),
            ram.map(|c| c.upper(REFERENCE_CORES)),
        );
        BuildEstimate {
            ram,
            build_time,
            build_time_prior: build_time_prior.map(|(source, _)| source),
            avg_cores,
            output_nar_bytes: curve(Target::OutputNar)
                .map(|c| c.median(REFERENCE_CORES).round() as u64),
            output_nar_bytes_known: false,
            own_upload_time: weighted_mean(&weighted_own_values(own, Target::UploadTime))
                .map(|(mean_log_ms, _)| OwnUploadTime { mean_log_ms }),
            own_samples: u32::try_from(own.iter().filter(|(_, s)| !s.lower_bound).count())
                .unwrap_or(u32::MAX),
            ram_floor: own
                .iter()
                .filter(|(_, s)| s.lower_bound)
                .filter_map(|(_, s)| Some((s.cores?, s.peak_ram_mb?)))
                .collect(),
            max_cores: None,
            similar_builds: similar
                .iter()
                .map(|(overlap, s)| (s.pname.clone(), *overlap))
                .collect(),
            usage_phases,
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped positive scaled durations and RAM values"
)]
fn scale_recent_phase_profile(
    own: &[(f64, &Sample)],
    predicted_build_ms: Option<f64>,
    predicted_ram_mb: Option<f64>,
) -> Vec<ResourceUsageSegment> {
    let Some((_, latest)) = own
        .iter()
        .filter(|(_, sample)| !sample.lower_bound && sample.usage_phases.len() >= 2)
        .max_by_key(|(_, sample)| sample.created_at)
    else {
        return Vec::new();
    };
    let raw_total_ms: u64 = latest
        .usage_phases
        .iter()
        .map(|segment| segment.duration_ms)
        .sum();
    let raw_peak_ram: u64 = latest
        .usage_phases
        .iter()
        .map(|segment| segment.peak_ram_mb)
        .max()
        .unwrap_or(0);
    let time_scale = match predicted_build_ms {
        Some(ms) if ms > 0.0 && raw_total_ms > 0 => (ms / raw_total_ms as f64).clamp(0.25, 4.0),
        _ => 1.0,
    };
    let ram_scale = match predicted_ram_mb {
        Some(mb) if mb > 0.0 && raw_peak_ram > 0 => (mb / raw_peak_ram as f64).clamp(0.5, 4.0),
        _ => 1.0,
    };
    latest
        .usage_phases
        .iter()
        .map(|segment| ResourceUsageSegment {
            duration_ms: ((segment.duration_ms as f64 * time_scale).round() as u64).max(1),
            avg_millicores: segment.avg_millicores,
            peak_ram_mb: (segment.peak_ram_mb as f64 * ram_scale).round() as u64,
        })
        .collect()
}

/// Own builds count at the cores they ran with. The core term only shapes the estimate from
/// similar builds, so it fades as own builds add up.
fn blend(model: LogCurve, own: &[(f64, &Sample)], target: Target) -> LogCurve {
    let measured = weighted_own_values(own, target);
    let Some((own_mean, total)) = weighted_mean(&measured) else {
        return model;
    };
    let overlap: f64 = measured.iter().map(|m| m.overlap).sum();
    let spread = if overlap >= 3.0 {
        let variance = measured
            .iter()
            .map(|m| m.weight * (m.value - own_mean).powi(2))
            .sum::<f64>()
            / total;
        variance.sqrt().max(MIN_SPREAD)
    } else {
        FEW_SAMPLES_SPREAD
    };
    let model_share = OWN_SAMPLE_PRIOR_WEIGHT / (total + OWN_SAMPLE_PRIOR_WEIGHT);
    LogCurve {
        at_reference: own_mean + model_share * (model.at_reference - own_mean),
        per_log_core: model_share * model.per_log_core,
        spread,
    }
}

struct OwnValue {
    overlap: f64,
    weight: f64,
    value: f64,
}

fn weighted_mean(measured: &[OwnValue]) -> Option<(f64, f64)> {
    let total: f64 = measured.iter().map(|m| m.weight).sum();
    (total > 0.0).then(|| {
        (
            measured.iter().map(|m| m.weight * m.value).sum::<f64>() / total,
            total,
        )
    })
}

fn weighted_own_values(own: &[(f64, &Sample)], target: Target) -> Vec<OwnValue> {
    let decay_and_clip = target != Target::Ram;
    let usable: Vec<(f64, &Sample, f64)> = own
        .iter()
        .filter(|(_, s)| !s.censored(target))
        .filter_map(|(overlap, s)| Some((*overlap, *s, s.value(target)?)))
        .collect();
    let Some(newest) = usable.iter().map(|(_, s, _)| s.created_at).max() else {
        return Vec::new();
    };
    let mut measured: Vec<OwnValue> = usable
        .into_iter()
        .map(|(overlap, s, value)| {
            let age_days = (newest - s.created_at).num_seconds() as f64 / 86_400.0;
            let weight = if decay_and_clip {
                overlap * (-age_days / OWN_SAMPLE_DECAY_DAYS).exp()
            } else {
                overlap
            };
            OwnValue {
                overlap,
                weight,
                value,
            }
        })
        .collect();
    let undecayed: f64 = measured.iter().map(|m| m.overlap).sum();
    let decayed: f64 = measured.iter().map(|m| m.weight).sum();
    let scale = undecayed / decayed.max(f64::MIN_POSITIVE);
    for m in &mut measured {
        m.weight *= scale;
    }
    if decay_and_clip && measured.len() >= 3 {
        let mut values: Vec<f64> = measured.iter().map(|m| m.value).collect();
        values.sort_by(f64::total_cmp);
        let middle = values.len() / 2;
        let median = if values.len().is_multiple_of(2) {
            f64::midpoint(values[middle - 1], values[middle])
        } else {
            values[middle]
        };
        for m in &mut measured {
            m.value = m.value.clamp(
                median - OWN_SAMPLE_CLIP_LOG_DISTANCE,
                median + OWN_SAMPLE_CLIP_LOG_DISTANCE,
            );
        }
    }
    measured
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(pname: &str, inputs: &[&str], cores: u32, ram: u64, ms: f64) -> Sample {
        Sample {
            derivation: DerivationId::now_v7(),
            architecture: "x86_64-linux".into(),
            pname: pname.into(),
            input_pnames: inputs.iter().map(|i| (*i).to_owned()).collect(),
            cores: Some(cores),
            peak_ram_mb: Some(ram),
            build_ms: Some(ms),
            reported_build_ms: Some(ms),
            cpu_time_ms: None,
            output_nar_bytes: Some(1_000_000),
            upload_ms: None,
            lower_bound: false,
            created_at: now(),
            traits: DerivationTraits::default(),
            usage_phases: Vec::new(),
        }
    }

    fn now() -> NaiveDateTime {
        chrono::DateTime::UNIX_EPOCH.naive_utc()
    }

    fn key(pname: &str, inputs: &[&str]) -> GroupKey {
        sample(pname, inputs, 16, 1, 1.0).group()
    }

    fn own<'a>(samples: &'a [Sample], key: &GroupKey) -> Vec<(f64, &'a Sample)> {
        samples
            .iter()
            .filter(|s| &s.group() == key)
            .map(|s| (1.0, s))
            .collect()
    }

    fn torch_and_torch_bin() -> Vec<Sample> {
        let mut samples = Vec::new();
        for _ in 0..5 {
            samples.push(sample(
                "torch",
                &["cmake", "cudatoolkit", "magma"],
                64,
                100_000,
                3_000_000.0,
            ));
            samples.push(sample(
                "torch",
                &["python3-wheel", "autoPatchelfHook"],
                64,
                2_000,
                60_000.0,
            ));
            samples.push(sample("hello", &["gnumake"], 64, 200, 5_000.0));
        }
        samples
    }

    fn python_packages() -> Vec<Sample> {
        vec![
            sample(
                "llama-index-llms-openai",
                &["python3", "hatchling", "llama-index-core", "openai"],
                16,
                126,
                7_000.0,
            ),
            sample(
                "cuda-kernels",
                &["cmake", "cudatoolkit", "ninja"],
                16,
                50_000,
                900_000.0,
            ),
            sample("unit-file", &["bash"], 16, 5, 100.0),
        ]
    }

    #[test]
    fn a_shared_pname_with_other_inputs_gets_its_own_estimate() {
        let samples = torch_and_torch_bin();
        let model = Model::fit(&samples);
        let source = key("torch", &["cmake", "cudatoolkit", "magma"]);
        let wheel = key("torch", &["python3-wheel", "autoPatchelfHook"]);

        let source_ram = model
            .estimate(&source, &own(&samples, &source))
            .ram_mb(64)
            .unwrap();
        let wheel_ram = model
            .estimate(&wheel, &own(&samples, &wheel))
            .ram_mb(64)
            .unwrap();

        assert!(source_ram > 50_000, "source build {source_ram}");
        assert!(wheel_ram < 10_000, "wheel build {wheel_ram}");
    }

    #[test]
    fn a_build_never_seen_takes_the_builds_with_the_most_similar_inputs() {
        let model = Model::fit(&python_packages());
        let unseen = key(
            "llama-index-embeddings-openai",
            &[
                "python3",
                "hatchling",
                "llama-index-core",
                "openai",
                "numpy",
            ],
        );

        let estimate = model.estimate(&unseen, &[]);

        let median = estimate.ram.unwrap().median(16);
        assert!(median > 60.0 && median < 250.0, "{estimate:?}");
        assert_eq!(estimate.similar_builds[0].0, "llama-index-llms-openai");
        assert_eq!(estimate.own_samples, 0);
    }

    #[test]
    fn a_build_without_similar_inputs_gets_the_median_of_all_builds() {
        let model = Model::fit(&python_packages());

        let estimate = model.estimate(&key("never-built", &["also-unknown"]), &[]);

        let median = estimate.ram.unwrap().median(16);
        assert!((median - 126.0).abs() < 1.0, "{estimate:?}");
        assert!(estimate.similar_builds.is_empty());
        assert!(estimate.build_ms(16).unwrap() > 0.0);
    }

    #[test]
    fn an_out_of_memory_kill_is_no_similar_build() {
        let mut samples = python_packages();
        let mut killed = sample(
            "llama-index-core",
            &["python3", "hatchling", "openai"],
            16,
            90_000,
            1.0,
        );
        killed.lower_bound = true;
        killed.build_ms = None;
        samples.push(killed);
        let model = Model::fit(&samples);

        let estimate = model.estimate(&key("other", &["python3", "hatchling", "openai"]), &[]);

        assert!(estimate.ram_mb(16).unwrap() < 1_000, "{estimate:?}");
    }

    #[test]
    fn one_own_build_moves_the_estimate_only_part_of_the_way() {
        let mut samples: Vec<Sample> = (0..10)
            .map(|_| sample("lib", &["cmake"], 16, 1_000, 10_000.0))
            .collect();
        samples.push(sample("lib", &["cmake", "extra"], 16, 8_000, 10_000.0));
        let model = Model::fit(&samples[..10]);
        let changed = key("lib", &["cmake", "extra"]);

        let median = model
            .estimate(&changed, &own(&samples, &changed))
            .ram
            .unwrap()
            .median(16);

        assert!(median > 1_000.0 && median < 8_000.0, "{median}");
    }

    #[test]
    fn an_out_of_memory_kill_raises_the_ram_at_its_core_count_only() {
        let mut samples = torch_and_torch_bin();
        let mut killed = sample("big", &["cmake"], 64, 117_905, 1.0);
        killed.lower_bound = true;
        killed.build_ms = None;
        samples.push(killed);
        let model = Model::fit(&samples);
        let big = key("big", &["cmake"]);
        let estimate = model.estimate(&big, &own(&samples, &big));

        assert!(estimate.ram_mb(64).unwrap() > 117_905, "{estimate:?}");
        assert!(estimate.ram_mb(43).unwrap() < estimate.ram_mb(64).unwrap());
    }

    #[test]
    fn own_builds_count_at_the_cores_they_ran_with() {
        let mut samples = torch_and_torch_bin();
        for _ in 0..3 {
            samples.push(sample("flat", &["cc"], 16, 4_000, 20_000.0));
        }
        let model = Model::fit(&samples);
        let flat = key("flat", &["cc"]);
        let estimate = model.estimate(&flat, &own(&samples, &flat));

        let (at_16, at_64) = (estimate.ram_mb(16).unwrap(), estimate.ram_mb(64).unwrap());
        assert!(
            at_64 * 10 < at_16 * 12,
            "{at_16} at 16 cores, {at_64} at 64"
        );
    }

    #[test]
    fn a_similar_build_counts_at_the_cores_it_ran_with() {
        let model = Model::fit(&[sample("par", &["cc", "make"], 64, 16_000, 6_000.0)]);

        let estimate = model.estimate(&key("other", &["cc", "make"]), &[]);

        assert!(estimate.ram.unwrap().median(16) < 16_000.0, "{estimate:?}");
        assert!(estimate.ram_mb(64).unwrap() > estimate.ram_mb(16).unwrap());
        assert!(estimate.build_ms(64).unwrap() < estimate.build_ms(16).unwrap());
    }

    #[test]
    fn an_architecture_without_samples_has_no_estimate() {
        let model = Model::fit(&torch_and_torch_bin());
        let mut other = key("torch", &["cmake"]);
        other.architecture = "aarch64-linux".into();

        let estimate = model.estimate(&other, &[]);

        assert_eq!((estimate.ram, estimate.build_time), (None, None));
        assert!(Model::fit(&[]).estimate(&other, &[]).ram.is_none());
    }

    fn traits(features: &[&str], prefer_local_build: bool, outputs: u32) -> DerivationTraits {
        DerivationTraits {
            required_features: features.iter().map(|f| (*f).to_owned()).collect(),
            prefer_local_build,
            outputs,
        }
    }

    fn grouped(
        architecture: &str,
        traits: &DerivationTraits,
        ms: f64,
        count: usize,
    ) -> Vec<Sample> {
        (0..count)
            .map(|i| {
                let mut built = sample(&format!("{architecture}-{ms}-{i}"), &[], 16, 1_000, ms);
                built.architecture = architecture.into();
                built.traits = traits.clone();
                built
            })
            .collect()
    }

    fn cold(inputs: &[&str], traits: DerivationTraits) -> GroupKey {
        GroupKey {
            traits,
            ..key("never-built", inputs)
        }
    }

    fn build_time_prior(model: &Model, key: &GroupKey) -> (Option<PriorSource>, f64) {
        let estimate = model.estimate(key, &[]);
        (estimate.build_time_prior, estimate.build_ms(16).unwrap())
    }

    fn assert_near(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-6 * expected,
            "{actual} != {expected}"
        );
    }

    #[test]
    fn the_group_prior_takes_the_most_specific_group_with_five_builds() {
        let big = traits(&["big-parallel"], false, 1);
        let mut samples = grouped("x86_64-linux", &big, 100_000.0, 5);
        samples.extend(grouped(
            "x86_64-linux",
            &traits(&["big-parallel"], true, 1),
            1_000.0,
            5,
        ));
        let model = Model::fit(&samples);

        let (source, ms) = build_time_prior(&model, &cold(&[], big));

        assert_eq!(source, Some(PriorSource::ArchitectureFeaturesLocalOutputs));
        assert_near(ms, 100_000.0);
    }

    #[test]
    fn the_group_prior_falls_back_one_level_at_a_time() {
        let mut samples = grouped(
            "x86_64-linux",
            &traits(&["big-parallel"], false, 1),
            100_000.0,
            4,
        );
        samples.extend(grouped(
            "x86_64-linux",
            &traits(&["big-parallel"], false, 2),
            50_000.0,
            5,
        ));
        let model = Model::fit(&samples);

        for (wanted, expected) in [
            (
                traits(&["big-parallel"], false, 1),
                PriorSource::ArchitectureFeaturesLocal,
            ),
            (
                traits(&["big-parallel"], true, 1),
                PriorSource::ArchitectureFeatures,
            ),
            (traits(&[], false, 1), PriorSource::Architecture),
        ] {
            let (source, ms) = build_time_prior(&model, &cold(&[], wanted));

            assert_eq!(source, Some(expected));
            assert_near(ms, 50_000.0);
        }
    }

    #[test]
    fn one_build_with_the_same_features_on_another_architecture_comes_before_the_architecture_median()
     {
        let kvm = traits(&["kvm"], false, 1);
        let mut samples = grouped("aarch64-linux", &kvm, 1_000_000.0, 1);
        samples.extend(grouped("x86_64-linux", &traits(&[], false, 1), 1_000.0, 5));
        let model = Model::fit(&samples);

        let (source, ms) = build_time_prior(&model, &cold(&[], kvm));

        assert_eq!(source, Some(PriorSource::Features));
        assert_near(ms, 1_000_000.0);
    }

    #[test]
    fn similar_builds_below_the_group_prior_are_raised_to_it() {
        let big = traits(&["big-parallel"], false, 1);
        let mut samples = grouped("x86_64-linux", &big, 1_000_000.0, 5);
        samples.push(sample("small", &["cc", "make"], 16, 1_000, 1_000.0));
        let model = Model::fit(&samples);

        let (source, ms) = build_time_prior(&model, &cold(&["cc", "make"], big));

        assert_eq!(source, Some(PriorSource::ArchitectureFeaturesLocalOutputs));
        assert_near(ms, 1_000_000.0);
    }

    #[test]
    fn similar_builds_above_the_group_prior_are_kept() {
        let big = traits(&["big-parallel"], false, 1);
        let mut samples = grouped("x86_64-linux", &big, 1_000.0, 5);
        samples.push(sample("large", &["cc", "make"], 16, 1_000, 1_000_000.0));
        let model = Model::fit(&samples);

        let (source, ms) = build_time_prior(&model, &cold(&["cc", "make"], big));

        assert_eq!(source, Some(PriorSource::SimilarBuilds));
        assert_near(ms, 1_000_000.0);
    }

    #[test]
    fn own_builds_blend_with_an_unchanged_prior_as_before() {
        let big = traits(&["big-parallel"], false, 1);
        let mut samples = grouped("x86_64-linux", &big, 1_000.0, 5);
        samples.push(sample("other", &["cc"], 16, 1_000, 10_000.0));
        let model = Model::fit(&samples);
        let lib = GroupKey {
            traits: big,
            ..key("lib", &["cc"])
        };
        let built = sample("lib", &["cc"], 16, 1_000, 20_000.0);

        let estimate = model.estimate(&lib, &[(1.0, &built)]);

        let model_share = OWN_SAMPLE_PRIOR_WEIGHT / (1.0 + OWN_SAMPLE_PRIOR_WEIGHT);
        let expected = 20_000f64.ln() + model_share * (10_000f64.ln() - 20_000f64.ln());
        let curve = estimate.build_time.unwrap();
        assert!((curve.at_reference - expected).abs() < 1e-9, "{curve:?}");
        assert_eq!(estimate.build_time_prior, Some(PriorSource::SimilarBuilds));
    }

    fn built_days_ago(ms: f64, days: i64) -> Sample {
        let mut built = sample("lib", &["cc"], 16, 1_000, ms);
        built.created_at = now() - chrono::Duration::days(days);
        built
    }

    fn uploaded_in(upload_ms: f64) -> Sample {
        Sample {
            upload_ms: Some(upload_ms),
            ..built_days_ago(10_000.0, 0)
        }
    }

    #[test]
    fn average_cores_learns_cpu_time_over_build_time() {
        let builds: Vec<Sample> = (0..3)
            .map(|_| Sample {
                cpu_time_ms: Some(30_000),
                reported_build_ms: Some(10_000.0),
                ..sample("lib", &["cc"], 16, 1_000, 5_000.0)
            })
            .collect();
        let model = Model::fit(&builds);
        let key = builds[0].group();

        let estimate = model.estimate(&key, &own(&builds, &key));

        assert_near(estimate.avg_cores.unwrap(), 3.0);
    }

    #[test]
    fn own_builds_give_their_upload_time_and_builds_without_uploads_give_none() {
        let builds = [
            uploaded_in(2_000.0),
            uploaded_in(2_000.0),
            built_days_ago(10_000.0, 0),
        ];
        let model = Model::fit(&builds);
        let key = builds[0].group();

        let warm = model
            .estimate(&key, &own(&builds, &key))
            .own_upload_time
            .unwrap();
        let cold = model
            .estimate(&key, &own(&builds[2..], &key))
            .own_upload_time;

        assert!((warm.ms() - 2_000.0).abs() < 1e-6, "{warm:?}");
        assert_eq!(cold, None);
    }

    #[test]
    fn one_slow_upload_moves_the_upload_time_only_to_the_clipping_band() {
        let builds = [
            uploaded_in(1_000.0),
            uploaded_in(1_000.0),
            uploaded_in(1_000.0),
            uploaded_in(1_000.0),
            uploaded_in(600_000.0),
        ];
        let model = Model::fit(&builds);
        let key = builds[0].group();

        let upload = model
            .estimate(&key, &own(&builds, &key))
            .own_upload_time
            .unwrap();

        let clipped_mean = 1_000f64.ln() + OWN_SAMPLE_CLIP_LOG_DISTANCE / 5.0;
        assert!(
            (upload.mean_log_ms - clipped_mean).abs() < 1e-9,
            "{upload:?}"
        );
        assert!(upload.ms() < 1_200.0, "{upload:?}");
    }

    fn prior(at_reference: f64) -> LogCurve {
        LogCurve {
            at_reference,
            per_log_core: BUILD_TIME_CORE_SLOPE,
            spread: FEW_SAMPLES_SPREAD,
        }
    }

    #[test]
    fn a_fresh_own_build_outweighs_an_old_one() {
        let (fresh, old) = (built_days_ago(10_000.0, 0), built_days_ago(1_000.0, 28));
        let midpoint = f64::midpoint(10_000f64.ln(), 1_000f64.ln());

        let curve = blend(
            prior(midpoint),
            &[(1.0, &old), (1.0, &fresh)],
            Target::BuildTime,
        );

        assert!(curve.at_reference > midpoint + 0.5, "{curve:?}");
    }

    #[test]
    fn an_outlier_own_build_is_clipped_to_the_band_around_the_median() {
        let usual = built_days_ago(10_000.0, 0);
        let outlier = built_days_ago(1_000_000.0, 0);
        let own = [(1.0, &usual), (1.0, &usual), (1.0, &usual), (1.0, &outlier)];

        let curve = blend(prior(10_000f64.ln()), &own, Target::BuildTime);

        let clipped_mean = 10_000f64.ln() + OWN_SAMPLE_CLIP_LOG_DISTANCE / 4.0;
        let model_share = OWN_SAMPLE_PRIOR_WEIGHT / (4.0 + OWN_SAMPLE_PRIOR_WEIGHT);
        let expected = clipped_mean + model_share * (10_000f64.ln() - clipped_mean);
        assert!((curve.at_reference - expected).abs() < 1e-9, "{curve:?}");
    }

    #[test]
    fn own_builds_of_equal_age_without_outliers_take_the_weighted_mean() {
        for days in [0, 7] {
            let builds = [
                built_days_ago(10_000.0, days),
                built_days_ago(12_000.0, days),
                built_days_ago(15_000.0, days),
            ];
            let own = [(1.0, &builds[0]), (0.5, &builds[1]), (0.8, &builds[2])];
            let weighted_mean = own
                .iter()
                .map(|(w, s)| w * s.build_ms.unwrap().ln())
                .sum::<f64>()
                / 2.3;

            let curve = blend(prior(weighted_mean), &own, Target::BuildTime);

            assert!(
                (curve.at_reference - weighted_mean).abs() < 1e-9,
                "{curve:?}"
            );
        }
    }

    #[test]
    fn the_age_of_own_builds_leaves_the_share_of_the_similar_builds_estimate_unchanged() {
        let similar = 1_000f64.ln();
        let own = 10_000f64.ln();
        let model_share = OWN_SAMPLE_PRIOR_WEIGHT / (1.0 + OWN_SAMPLE_PRIOR_WEIGHT);
        let expected = own + model_share * (similar - own);

        for days in [0, 28] {
            let built = built_days_ago(10_000.0, days);

            let curve = blend(prior(similar), &[(1.0, &built)], Target::BuildTime);

            assert!(
                (curve.at_reference - expected).abs() < 1e-9,
                "{days} days: {curve:?}"
            );
        }
    }
}
