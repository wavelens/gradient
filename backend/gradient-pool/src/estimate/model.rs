/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use gradient_types::ids::DerivationId;
use gradient_wire::types::ResourceUsageSegment;

use super::log_measure_prediction::{MeasuredPackage, MeasurementEstimate, PropertyColumns};
use super::{BuildEstimate, LogCurve, log_cores};
use crate::score::weights::{
    BIG_BUILD_CORE_EXPONENT, CORE_EFFECT_GROWTH_BUILD_TIME_RANGE_MS, CORE_EFFECT_RAM_RANGE_MB,
    FEW_SAMPLES_SPREAD, LONG_BUILD_CORE_EXPONENT, MIN_SPREAD, OWN_SAMPLE_CLIP_LOG_DISTANCE,
    OWN_SAMPLE_DECAY_DAYS, OWN_SAMPLE_PRIOR_WEIGHT, REFERENCE_CORES,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Target {
    Ram,
    BuildTime,
    OutputNar,
    AverageCores,
}

impl Target {
    const ALL: [Self; 4] = [
        Self::Ram,
        Self::BuildTime,
        Self::OutputNar,
        Self::AverageCores,
    ];

    fn core_exponent(self, log_value: f64) -> f64 {
        let share_of_full_effect = |(start, full): (f64, f64)| {
            ((log_value - start.ln()) / (full.ln() - start.ln())).clamp(0.0, 1.0)
        };
        match self {
            Self::Ram => BIG_BUILD_CORE_EXPONENT * share_of_full_effect(CORE_EFFECT_RAM_RANGE_MB),
            Self::BuildTime => {
                LONG_BUILD_CORE_EXPONENT
                    * share_of_full_effect(CORE_EFFECT_GROWTH_BUILD_TIME_RANGE_MS)
            }
            Self::OutputNar | Self::AverageCores => 0.0,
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
    pub other_builds_on_worker: u32,
    pub output_nar_bytes: Option<u64>,
    pub compressed_per_output_byte: Option<f64>,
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
            Target::AverageCores if !self.lower_bound => self.average_cores(),
            Target::BuildTime | Target::OutputNar | Target::AverageCores => None,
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

    fn core_exponent(&self) -> Option<f64> {
        let general = Target::BuildTime.core_exponent(self.value(Target::BuildTime)?);
        let cores = self.cores.filter(|cores| *cores > 1).map(f64::from)?;
        let used_cores = self.average_cores()?;
        let even_share = cores / (f64::from(self.other_builds_on_worker) + 1.0);
        let exponent_with = |available: f64| {
            if available > 1.0 {
                -(used_cores.ln() / available.ln()).clamp(0.0, 1.0)
            } else {
                -1.0
            }
        };
        Some(general.clamp(exponent_with(even_share), exponent_with(cores)))
    }

    fn at_reference(&self, target: Target, core_exponent: impl Fn(f64) -> f64) -> Option<f64> {
        let value = self.value(target)?;
        let cores = self.cores.map_or(0.0, log_cores);
        Some(value - core_exponent(value) * cores)
    }
}

#[derive(Default)]
struct OwnCoreExponentTotals {
    weight: f64,
    weighted_sum: f64,
}

impl OwnCoreExponentTotals {
    fn new(own: &[(f64, &Sample)], target: Target) -> Self {
        if target != Target::BuildTime {
            return Self::default();
        }
        own.iter()
            .filter_map(|(overlap, sample)| Some((overlap, sample.core_exponent()?)))
            .fold(Self::default(), |totals, (overlap, exponent)| Self {
                weight: totals.weight + overlap,
                weighted_sum: totals.weighted_sum + overlap * exponent,
            })
    }

    fn own_core_exponent(&self, target: Target, log_value: f64) -> f64 {
        (self.weighted_sum + OWN_SAMPLE_PRIOR_WEIGHT * target.core_exponent(log_value))
            / (self.weight + OWN_SAMPLE_PRIOR_WEIGHT)
    }
}

type NewestValues = HashMap<Target, (NaiveDateTime, f64)>;

#[derive(Clone, Debug, Default)]
pub struct Model {
    columns: PropertyColumns,
    measurements: HashMap<Target, MeasurementEstimate>,
}

impl Model {
    pub fn fit(samples: &[Sample]) -> Self {
        let mut newest: HashMap<GroupKey, NewestValues> = HashMap::new();
        for sample in samples.iter().filter(|sample| !sample.lower_bound) {
            let values = newest.entry(sample.group()).or_default();
            for target in Target::ALL {
                let Some(value) = sample.at_reference(target, |value| target.core_exponent(value))
                else {
                    continue;
                };
                let known = values.entry(target).or_insert((sample.created_at, value));
                if known.0 <= sample.created_at {
                    *known = (sample.created_at, value);
                }
            }
        }
        let (columns, rows) = PropertyColumns::of_every_package(newest.keys());
        let fit_target = |target: Target| {
            let packages: Vec<MeasuredPackage<'_>> = newest
                .iter()
                .zip(&rows)
                .filter_map(|((key, values), row)| {
                    Some(MeasuredPackage {
                        pname: &key.pname,
                        row,
                        log_value: values.get(&target)?.1,
                    })
                })
                .collect();
            Some((target, MeasurementEstimate::fit(&packages, columns.len())?))
        };
        let measurements = Target::ALL.into_iter().filter_map(fit_target).collect();
        Self {
            columns,
            measurements,
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded and positive"
    )]
    pub fn estimate(&self, key: &GroupKey, own: &[(f64, &Sample)]) -> BuildEstimate {
        let row = self.columns.row(key);
        let curve = |target: Target| {
            let measurement = self.measurements.get(&target)?;
            let at_reference = measurement.log_value(&row);
            let never_built = LogCurve {
                at_reference,
                per_log_core: target.core_exponent(at_reference),
                spread: measurement.spread(at_reference),
            };
            Some(blend(never_built, own, target))
        };
        let ram = curve(Target::Ram);
        let build_time = curve(Target::BuildTime);
        let at_reference_cores = |curve: LogCurve| curve.median(REFERENCE_CORES);
        BuildEstimate {
            ram,
            build_time,
            avg_cores: curve(Target::AverageCores).map(at_reference_cores),
            output_nar_bytes: curve(Target::OutputNar)
                .map(|curve| at_reference_cores(curve).round() as u64),
            output_nar_bytes_known: false,
            compressed_per_output_byte: median(
                own.iter()
                    .filter_map(|(_, sample)| sample.compressed_per_output_byte)
                    .collect(),
            ),
            own_samples: u32::try_from(own.iter().filter(|(_, s)| !s.lower_bound).count())
                .unwrap_or(u32::MAX),
            ram_floor: own
                .iter()
                .filter(|(_, s)| s.lower_bound)
                .filter_map(|(_, s)| Some((s.cores?, s.peak_ram_mb?)))
                .collect(),
            max_cores: None,
            usage_phases: scale_recent_phase_profile(
                own,
                build_time.map(at_reference_cores),
                ram.map(|curve| curve.upper(REFERENCE_CORES)),
            ),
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

/// RAM of own builds counts at the cores the builds ran with, and the core term fades as own
/// builds add up.
fn blend(model: LogCurve, own: &[(f64, &Sample)], target: Target) -> LogCurve {
    let exponents = OwnCoreExponentTotals::new(own, target);
    let measured = weighted_own_values(own, target, &exponents);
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
    let own_log_cores = measured.iter().map(|m| m.weight * m.log_cores).sum::<f64>() / total;
    let own_exponent = exponents.own_core_exponent(target, model.at_reference);
    let predicted = model.at_reference
        + (target.core_exponent(model.at_reference) - own_exponent) * own_log_cores;
    let at_reference = own_mean + model_share * (predicted - own_mean);
    LogCurve {
        at_reference,
        per_log_core: match target {
            Target::Ram => model_share * model.per_log_core,
            _ => exponents.own_core_exponent(target, at_reference),
        },
        spread,
    }
}

pub fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_unstable_by(f64::total_cmp);
    let upper = *values.get(values.len() / 2)?;
    let lower = values[(values.len() - 1) / 2];
    Some(f64::midpoint(lower, upper))
}

struct OwnValue {
    overlap: f64,
    weight: f64,
    value: f64,
    log_cores: f64,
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

fn weighted_own_values(
    own: &[(f64, &Sample)],
    target: Target,
    exponents: &OwnCoreExponentTotals,
) -> Vec<OwnValue> {
    let decay_and_clip = target != Target::Ram;
    let usable: Vec<(f64, &Sample, f64)> = own
        .iter()
        .filter(|(_, s)| !s.censored(target))
        .filter_map(|(overlap, s)| {
            let value = match target {
                Target::Ram => s.value(target)?,
                _ => s.at_reference(target, |value| exponents.own_core_exponent(target, value))?,
            };
            Some((*overlap, *s, value))
        })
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
                log_cores: s.cores.map_or(0.0, log_cores),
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
        let median = median(measured.iter().map(|m| m.value).collect()).unwrap_or_default();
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
            other_builds_on_worker: 0,
            output_nar_bytes: Some(1_000_000),
            compressed_per_output_byte: None,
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
    fn the_compression_ratio_is_the_median_of_the_own_builds() {
        let mut samples: Vec<Sample> = [Some(0.1), Some(0.2), Some(0.9), None]
            .into_iter()
            .map(|compressed_per_output_byte| Sample {
                compressed_per_output_byte,
                ..sample("lib", &["cmake"], 16, 1_000, 10_000.0)
            })
            .collect();
        samples.push(sample("other", &["cmake"], 16, 1_000, 10_000.0));
        let model = Model::fit(&samples);
        let ratio = |key: &GroupKey| {
            let estimate = model.estimate(key, &own(&samples, key));
            estimate.compressed_per_output_byte
        };

        assert_eq!(ratio(&key("lib", &["cmake"])), Some(0.2));
        assert_eq!(ratio(&key("other", &["cmake"])), None);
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

        assert!(estimate.ram.unwrap().median(16) < 1_000.0, "{estimate:?}");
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
        let model = Model::fit(&[sample("par", &["cc", "make"], 64, 16_000, 6_000_000.0)]);

        let estimate = model.estimate(&key("other", &["cc", "make"]), &[]);

        assert!(estimate.ram.unwrap().median(16) < 16_000.0, "{estimate:?}");
        assert!(estimate.ram_mb(64).unwrap() > estimate.ram_mb(16).unwrap());
        assert!(estimate.build_ms(64).unwrap() < estimate.build_ms(16).unwrap());
    }

    #[test]
    fn an_architecture_without_samples_is_estimated_from_the_others() {
        let model = Model::fit(&torch_and_torch_bin());
        let mut other = key("torch", &["cmake"]);
        other.architecture = "aarch64-linux".into();

        let estimate = model.estimate(&other, &[]);

        assert!(estimate.ram.is_some() && estimate.build_time.is_some());
        assert!(Model::fit(&[]).estimate(&other, &[]).ram.is_none());
    }

    fn built_days_ago(ms: f64, days: i64) -> Sample {
        let mut built = sample("lib", &["cc"], 16, 1_000, ms);
        built.created_at = now() - chrono::Duration::days(days);
        built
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

        assert!((estimate.avg_cores.unwrap() - 3.0).abs() < 1e-9);
    }

    fn predicted_speedup(built: &Sample, fewer: u32, more: u32) -> f64 {
        let model = Model::fit(std::slice::from_ref(built));
        let estimate = model.estimate(&built.group(), &[(1.0, built)]);
        estimate.build_ms(fewer).unwrap() / estimate.build_ms(more).unwrap()
    }

    fn built_on_two_cores(cpu_time_ms: Option<u64>) -> Sample {
        Sample {
            cpu_time_ms,
            ..sample("lib", &["cc"], 2, 100, 62_000.0)
        }
    }

    fn predicted_speedup_from_two_to_eight_cores(cpu_time_ms: Option<u64>) -> f64 {
        predicted_speedup(&built_on_two_cores(cpu_time_ms), 2, 8)
    }

    #[test]
    fn a_build_that_kept_all_its_cores_busy_is_predicted_to_scale_with_cores() {
        let speedup = predicted_speedup_from_two_to_eight_cores(Some(124_000));

        assert!(speedup > 3.0 && speedup <= 4.0, "{speedup}");
    }

    #[test]
    fn a_build_that_used_one_of_its_cores_is_not_predicted_to_scale_with_cores() {
        let speedup = predicted_speedup_from_two_to_eight_cores(Some(62_000));

        assert!((1.0..1.1).contains(&speedup), "{speedup}");
    }

    #[test]
    fn a_build_without_measured_cpu_time_keeps_the_general_effect_of_cores() {
        let speedup = predicted_speedup_from_two_to_eight_cores(None);

        assert!((1.2..1.5).contains(&speedup), "{speedup}");
    }

    #[test]
    fn a_build_that_used_few_cores_beside_other_builds_keeps_the_general_effect_of_cores() {
        let beside_others = Sample {
            other_builds_on_worker: 3,
            ..built_on_two_cores(Some(62_000))
        };

        let speedup = predicted_speedup(&beside_others, 2, 8);

        assert!((1.2..1.5).contains(&speedup), "{speedup}");
    }

    #[test]
    fn a_build_that_kept_all_its_cores_busy_beside_other_builds_is_predicted_to_scale_with_cores() {
        let beside_others = Sample {
            other_builds_on_worker: 3,
            ..built_on_two_cores(Some(124_000))
        };

        let speedup = predicted_speedup(&beside_others, 2, 8);

        assert!(speedup > 3.0 && speedup <= 4.0, "{speedup}");
    }

    #[test]
    fn a_build_that_used_less_than_an_even_share_beside_others_is_not_predicted_to_scale_with_cores()
     {
        let beside_others = Sample {
            cpu_time_ms: Some(62_000),
            other_builds_on_worker: 7,
            ..sample("lib", &["cc"], 128, 100, 62_000.0)
        };

        let speedup = predicted_speedup(&beside_others, 2, 8);

        assert!((1.0..1.1).contains(&speedup), "{speedup}");
    }

    #[test]
    fn a_build_measured_on_one_core_keeps_the_general_effect_of_cores() {
        let one_core = Sample {
            cpu_time_ms: Some(62_000),
            ..sample("lib", &["cc"], 1, 100, 62_000.0)
        };

        let speedup = predicted_speedup(&one_core, 2, 8);

        assert!((1.2..1.5).contains(&speedup), "{speedup}");
    }

    #[test]
    fn a_build_that_used_part_of_many_cores_takes_about_its_cpu_time_on_one_core() {
        let part_used = Sample {
            cpu_time_ms: Some(8 * 200_000),
            ..sample("lib", &["cc"], 64, 100, 200_000.0)
        };

        let speedup = predicted_speedup(&part_used, 1, 64);

        assert!(speedup > 7.0 && speedup <= 8.0, "{speedup}");
    }

    #[test]
    fn the_effect_of_cores_does_not_depend_on_the_speed_of_the_cores() {
        let on_slow_cores = Sample {
            build_ms: Some(31_000.0),
            ..built_on_two_cores(Some(62_000))
        };
        let on_fast_cores = Sample {
            build_ms: Some(124_000.0),
            ..built_on_two_cores(Some(124_000))
        };

        let sequential = predicted_speedup(&on_slow_cores, 2, 8);
        let parallel = predicted_speedup(&on_fast_cores, 2, 8);

        assert!((1.0..1.1).contains(&sequential), "{sequential}");
        assert!(parallel > 3.0 && parallel <= 4.0, "{parallel}");
    }

    #[test]
    fn a_build_is_predicted_to_take_its_measured_time_on_the_same_cores() {
        for used_cores in [1, 16, 128] {
            let built = Sample {
                cpu_time_ms: Some(used_cores * 62_000),
                ..sample("lib", &["cc"], 128, 100, 62_000.0)
            };
            let estimate =
                Model::fit(std::slice::from_ref(&built)).estimate(&built.group(), &[(1.0, &built)]);

            let build_ms = estimate.build_ms(128).unwrap();

            assert!(
                (build_ms / 62_000.0 - 1.0).abs() < 0.03,
                "{build_ms} ms with {used_cores} used cores"
            );
        }
    }

    #[test]
    fn a_very_short_build_gains_less_than_its_own_time_from_more_cores() {
        let short = Sample {
            cpu_time_ms: Some(400),
            ..sample("lib", &["cc"], 2, 10, 200.0)
        };
        let model = Model::fit(std::slice::from_ref(&short));
        let estimate = model.estimate(&short.group(), &[(1.0, &short)]);

        let gain_ms = estimate.build_ms(2).unwrap() - estimate.build_ms(8).unwrap();

        assert!((0.0..200.0).contains(&gain_ms), "{gain_ms}");
    }

    #[test]
    fn a_version_with_more_common_inputs_decides_more_about_the_effect_of_cores() {
        let parallel = built_on_two_cores(Some(124_000));
        let sequential = built_on_two_cores(Some(62_000));
        let model = Model::fit(&[parallel.clone(), sequential.clone()]);
        let speedup = |parallel_overlap: f64, sequential_overlap: f64| {
            let own = [
                (parallel_overlap, &parallel),
                (sequential_overlap, &sequential),
            ];
            let estimate = model.estimate(&parallel.group(), &own);
            estimate.build_ms(2).unwrap() / estimate.build_ms(8).unwrap()
        };

        assert!(speedup(1.0, 0.3) > 2.5, "{}", speedup(1.0, 0.3));
        assert!(speedup(0.3, 1.0) < 1.5, "{}", speedup(0.3, 1.0));
    }

    fn prior(at_reference: f64) -> LogCurve {
        LogCurve {
            at_reference,
            per_log_core: 0.0,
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
