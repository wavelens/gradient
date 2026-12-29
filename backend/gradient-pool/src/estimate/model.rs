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
use super::{BuildEstimate, CoreEffect, LogCurve};
use crate::score::weights::{
    BIG_BUILD_CORE_EXPONENT, CORE_EFFECT_GROWTH_BUILD_TIME_RANGE_MS, CORE_EFFECT_RAM_RANGE_MB,
    FEW_SAMPLES_SPREAD, LONG_BUILD_CORE_EXPONENT, MAX_EXCLUDED_PEAK_RAM_MB, MIN_SPREAD,
    OWN_SAMPLE_CLIP_LOG_DISTANCE, OWN_SAMPLE_DECAY_DAYS, OWN_SAMPLE_PRIOR_WEIGHT,
    OWN_SAMPLES_FOR_MEASURED_SPREAD, REFERENCE_CORES,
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

    fn cpu_time_at_reference_speed(&self) -> Option<f64> {
        let cpu_time_ms = self.average_cores()? * self.build_ms?;
        (!self.lower_bound && cpu_time_ms > 0.0).then_some(cpu_time_ms)
    }

    fn censored(&self, target: Target) -> bool {
        target == Target::Ram && self.lower_bound
    }

    fn parallel_share(&self) -> Option<f64> {
        let general_exponent = Target::BuildTime.core_exponent(self.value(Target::BuildTime)?);
        let cores = self.cores.filter(|cores| *cores > 1).map(f64::from)?;
        let used_cores = self.average_cores()?;
        let even_share = cores / (f64::from(self.other_builds_on_worker) + 1.0);
        let typical_use = cores.powf(-general_exponent);
        Some(parallel_share_of(typical_use, cores).clamp(
            parallel_share_of(used_cores, cores),
            parallel_share_of(used_cores, even_share),
        ))
    }

    fn at_reference(&self, target: Target, own_effect: Option<CoreEffect>) -> Option<f64> {
        let value = self.value(target)?;
        let effect =
            own_effect.unwrap_or_else(|| CoreEffect::Exponent(target.core_exponent(value)));
        Some(value - effect.log_change_from_reference(self.cores_or_reference()))
    }

    fn cores_or_reference(&self) -> u32 {
        self.cores.unwrap_or(REFERENCE_CORES)
    }

    fn weight_by_age(&self, overlap: f64, newest: NaiveDateTime) -> f64 {
        let age_days = (newest - self.created_at).num_seconds() as f64 / 86_400.0;
        overlap * (-age_days / OWN_SAMPLE_DECAY_DAYS).exp()
    }
}

fn parallel_share_of(used_cores: f64, available_cores: f64) -> f64 {
    if available_cores <= 1.0 {
        return 1.0;
    }
    ((1.0 - 1.0 / used_cores) / (1.0 - 1.0 / available_cores)).clamp(0.0, 1.0)
}

fn own_parallel_share(own: &[(f64, &Sample)]) -> Option<f64> {
    let newest = own.iter().map(|(_, sample)| sample.created_at).max()?;
    let (weight, weighted_sum) = own
        .iter()
        .filter_map(|(overlap, sample)| {
            Some((
                sample.weight_by_age(*overlap, newest),
                sample.parallel_share()?,
            ))
        })
        .fold((0.0, 0.0), |(total, sum), (weight, share)| {
            (total + weight, sum + weight * share)
        });
    (weight > 0.0).then(|| weighted_sum / weight)
}

fn own_ram_effect(own: &[(f64, &Sample)]) -> Option<CoreEffect> {
    let measured: Vec<(f64, u32, f64)> = own
        .iter()
        .filter(|(_, sample)| !sample.censored(Target::Ram))
        .filter_map(|(overlap, sample)| {
            let log_ram = sample.value(Target::Ram)?;
            Some((*overlap, sample.cores_or_reference().max(1), log_ram))
        })
        .collect();
    let fewest_cores = measured.iter().map(|(_, cores, _)| *cores).min()?;
    let most_cores = measured.iter().map(|(_, cores, _)| *cores).max()?;
    let total: f64 = measured.iter().map(|(weight, ..)| weight).sum();
    if total <= 0.0 {
        return None;
    }
    let mean = |value: &dyn Fn(f64, f64) -> f64| {
        let weighted = |(weight, cores, log_ram): &(f64, u32, f64)| {
            weight * value(f64::from(*cores).ln(), *log_ram)
        };
        measured.iter().map(weighted).sum::<f64>() / total
    };
    let (mean_log_cores, mean_log_ram) = (mean(&|cores, _| cores), mean(&|_, ram| ram));
    let exponent_between = if fewest_cores == most_cores {
        0.0
    } else {
        (mean(&|cores, ram| (cores - mean_log_cores) * (ram - mean_log_ram))
            / mean(&|cores, _| (cores - mean_log_cores).powi(2)))
        .max(0.0)
    };
    let log_ram_at_most_cores =
        mean_log_ram + exponent_between * (f64::from(most_cores).ln() - mean_log_cores);
    let general_exponent = Target::Ram.core_exponent(log_ram_at_most_cores);
    let builds_from = |least_cores: u32| {
        measured
            .iter()
            .filter(|(_, cores, _)| *cores >= least_cores)
            .map(|(overlap, ..)| overlap)
            .sum::<f64>()
    };
    let most_cores_of_three_builds = measured
        .iter()
        .map(|(_, cores, _)| *cores)
        .filter(|cores| builds_from(*cores) >= OWN_SAMPLES_FOR_MEASURED_SPREAD)
        .max()
        .unwrap_or_default();
    Some(CoreEffect::MeasuredRam {
        fewest_cores,
        most_cores,
        most_cores_of_three_builds,
        exponent_between,
        exponent_above: exponent_between.clamp(general_exponent, 1.0),
    })
}

fn own_core_effect(own: &[(f64, &Sample)], target: Target) -> Option<CoreEffect> {
    match target {
        Target::Ram => own_ram_effect(own),
        Target::BuildTime => own_parallel_share(own).map(CoreEffect::ParallelShare),
        Target::OutputNar | Target::AverageCores => None,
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
            let excluded = |target: &Target| {
                let tiny = |mb| mb <= MAX_EXCLUDED_PEAK_RAM_MB;
                *target == Target::Ram && sample.peak_ram_mb.is_some_and(tiny)
            };
            for target in Target::ALL.into_iter().filter(|target| !excluded(target)) {
                let Some(value) = sample.at_reference(target, None) else {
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
            let never_built = self.measurements.get(&target).map(|measurement| {
                let at_reference = measurement.log_value(&row);
                LogCurve {
                    at_reference,
                    core_effect: CoreEffect::Exponent(target.core_exponent(at_reference)),
                    spread: measurement.spread(at_reference),
                }
            });
            blend(never_built, own, target)
        };
        let at_reference_cores = |curve: LogCurve| curve.median(REFERENCE_CORES);
        BuildEstimate {
            ram: curve(Target::Ram),
            build_time: curve(Target::BuildTime),
            avg_cores: curve(Target::AverageCores).map(at_reference_cores),
            cpu_time_ms: median(
                own.iter()
                    .filter_map(|(_, sample)| sample.cpu_time_at_reference_speed())
                    .collect(),
            ),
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
            attempts_killed_for_memory: Vec::new(),
            usage_phases: own
                .iter()
                .filter(|(_, sample)| !sample.lower_bound && sample.usage_phases.len() >= 2)
                .max_by_key(|(_, sample)| sample.created_at)
                .map_or_else(Vec::new, |(_, newest)| newest.usage_phases.clone()),
        }
    }
}

fn blend(model: Option<LogCurve>, own: &[(f64, &Sample)], target: Target) -> Option<LogCurve> {
    let own_effect = own_core_effect(own, target);
    let measured = weighted_own_values(own, target, own_effect);
    let Some((own_mean, total)) = weighted_mean(&measured) else {
        return model;
    };
    let overlap: f64 = measured.iter().map(|m| m.overlap).sum();
    let spread = if overlap >= OWN_SAMPLES_FOR_MEASURED_SPREAD {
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
    let model_at_reference = model.map_or(own_mean, |model| {
        own_effect.map_or(model.at_reference, |effect| {
            measured
                .iter()
                .map(|m| {
                    m.weight * (model.log_at(m.cores) - effect.log_change_from_reference(m.cores))
                })
                .sum::<f64>()
                / total
        })
    });
    let at_reference = own_mean + model_share * (model_at_reference - own_mean);
    Some(LogCurve {
        at_reference,
        core_effect: own_effect
            .unwrap_or_else(|| CoreEffect::Exponent(target.core_exponent(at_reference))),
        spread,
    })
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
    cores: u32,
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
    own_effect: Option<CoreEffect>,
) -> Vec<OwnValue> {
    let decay_and_clip = target != Target::Ram;
    let usable: Vec<(f64, &Sample, f64)> = own
        .iter()
        .filter(|(_, s)| !s.censored(target))
        .filter_map(|(overlap, s)| Some((*overlap, *s, s.at_reference(target, own_effect)?)))
        .collect();
    let Some(newest) = usable.iter().map(|(_, s, _)| s.created_at).max() else {
        return Vec::new();
    };
    let mut measured: Vec<OwnValue> = usable
        .into_iter()
        .map(|(overlap, s, value)| {
            let weight = if decay_and_clip {
                s.weight_by_age(overlap, newest)
            } else {
                overlap
            };
            OwnValue {
                overlap,
                weight,
                value,
                cores: s.cores_or_reference(),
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
    fn tiny_builds_do_not_lower_unbuilt_estimate() {
        let mut samples = torch_and_torch_bin();
        let never_built = key("other", &["cmake", "bash"]);
        let predicted =
            |samples: &[Sample]| Model::fit(samples).estimate(&never_built, &[]).ram_mb(16);
        let before = predicted(&samples);
        for number in 0..50 {
            samples.push(sample(&format!("tiny-{number}"), &["bash"], 16, 1, 100.0));
        }

        assert_eq!(predicted(&samples), before);
        let tiny = key("tiny-7", &["bash"]);
        let ram_mb = Model::fit(&samples)
            .estimate(&tiny, &own(&samples, &tiny))
            .ram_mb(16);
        assert!(ram_mb.is_some_and(|mb| mb < 10), "{ram_mb:?}");
    }

    #[test]
    fn recorded_builds_count_before_first_fit() {
        let samples = [
            sample("lib", &["cmake"], 16, 1_000, 10_000.0),
            sample("lib", &["cmake"], 16, 1_000, 10_000.0),
        ];
        let lib = key("lib", &["cmake"]);
        let not_fitted = Model::default();

        let recorded = not_fitted.estimate(&lib, &own(&samples, &lib));
        let measured = recorded
            .ram
            .zip(recorded.build_time)
            .map(|(ram, time)| [ram.median(16), time.median(16)].map(f64::round));
        assert_eq!(measured, Some([1_000.0, 10_000.0]));
        assert_eq!(
            not_fitted.estimate(&key("other", &["cmake"]), &[]),
            BuildEstimate::default()
        );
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

    fn estimate_after(measured: &[(u32, u64)]) -> BuildEstimate {
        let mut samples = torch_and_torch_bin();
        for (cores, ram_mb) in measured {
            samples.push(sample("lib", &["cc"], *cores, *ram_mb, 20_000.0));
        }
        let lib = key("lib", &["cc"]);
        Model::fit(&samples).estimate(&lib, &own(&samples, &lib))
    }

    fn ram_growth(measured: &[(u32, u64)], from: u32, to: u32) -> f64 {
        let estimate = estimate_after(measured);
        estimate.ram_mb(to).unwrap() as f64 / estimate.ram_mb(from).unwrap() as f64
    }

    #[test]
    fn a_build_with_much_ram_needs_more_on_more_cores_than_measured() {
        for builds in [1, 3, 10] {
            let growth = ram_growth(&vec![(2, 1_500); builds], 2, 8);

            assert!(growth > 1.4, "{growth} after {builds} builds");
        }
        assert!(ram_growth(&[(16, 4_000); 3], 16, 64) > 1.9);
    }

    #[test]
    fn the_ram_margin_is_only_small_up_to_the_core_count_of_three_builds() {
        let margin = |measured: &[(u32, u64)], cores: u32| {
            estimate_after(measured).ram_mb(cores).unwrap() as f64 / 1_000.0
        };
        let (two_cores, eight_cores) = ((2, 1_000), (8, 1_000));

        for builds in [3, 10] {
            let mut measured = vec![two_cores; builds];
            assert!(margin(&measured, 2) < 1.1);
            assert!(margin(&measured, 8) > 1.4);

            measured.push(eight_cores);
            assert!(margin(&measured, 2) < 1.1);
            assert!(margin(&measured, 4) > 1.4);
            assert!(margin(&measured, 8) > 1.4);

            measured.extend([eight_cores; 2]);
            assert!(margin(&measured, 8) < 1.1);
            assert!(margin(&measured, 16) > 1.4);
        }
    }

    #[test]
    fn a_build_with_little_ram_needs_the_same_on_more_cores_than_measured() {
        let growth = ram_growth(&[(2, 100)], 2, 8);

        assert!((growth - 1.0).abs() < 0.02, "{growth}");
    }

    #[test]
    fn ram_measured_on_two_core_counts_is_predicted_for_both() {
        for (on_two_cores, on_eight_cores) in [(1_500, 1_500), (1_500, 4_000)] {
            let measured = [(2, on_two_cores), (8, on_eight_cores)];

            let growth = ram_growth(&measured, 2, 8);

            let measured_growth = on_eight_cores as f64 / on_two_cores as f64;
            assert!(
                (growth / measured_growth - 1.0).abs() < 0.05,
                "{growth} instead of {measured_growth}"
            );
        }
    }

    #[test]
    fn predicted_ram_never_falls_with_more_cores() {
        for (builds_on_two_cores, on_two_cores, on_eight_cores) in
            [(1, 4_000, 3_000), (3, 5_000, 2_000), (3, 5_000, 300)]
        {
            let mut measured = vec![(2, on_two_cores); builds_on_two_cores];
            measured.push((8, on_eight_cores));
            let estimate = estimate_after(&measured);
            let ram: Vec<u64> = [1, 2, 4, 8, 16, 64]
                .into_iter()
                .filter_map(|cores| estimate.ram_mb(cores))
                .collect();

            assert!(ram.is_sorted(), "{ram:?} after {measured:?}");
        }
    }

    #[test]
    fn ram_scales_with_cores() {
        for (on_two_cores, on_eight_cores) in [(100, 2_100), (100, 5_000)] {
            let measured = [
                (8, on_eight_cores),
                (8, on_eight_cores),
                (8, on_eight_cores),
                (2, on_two_cores),
            ];
            let estimate = estimate_after(&measured);
            let ram_mb = |cores| estimate.ram_mb(cores).unwrap() as f64;

            assert!(ram_mb(2) >= on_eight_cores as f64 / 4.0, "{estimate:?}");
            assert!((ram_mb(8) / ram_mb(2) - 4.0).abs() < 0.1, "{estimate:?}");
            assert!((ram_mb(8) / ram_mb(4) - 2.0).abs() < 0.1, "{estimate:?}");
            assert!((ram_mb(1) - ram_mb(2)).abs() < 1.0, "{estimate:?}");
        }
    }

    #[test]
    fn ram_between_two_measured_core_counts_lies_between_both_values() {
        let measured = [(2, 1_500), (8, 4_000)];

        assert!(ram_growth(&measured, 2, 4) > 1.2);
        assert!(ram_growth(&measured, 4, 8) > 1.2);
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

        assert!((speedup - 4.0).abs() < 0.2, "{speedup}");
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
    fn a_build_that_used_few_cores_beside_other_builds_is_predicted_to_gain_some_time() {
        let beside_others = Sample {
            other_builds_on_worker: 3,
            ..built_on_two_cores(Some(62_000))
        };

        let speedup = predicted_speedup(&beside_others, 2, 8);

        let sequential = predicted_speedup_from_two_to_eight_cores(Some(62_000));
        let parallel = predicted_speedup_from_two_to_eight_cores(Some(124_000));
        assert!(
            sequential * 1.1 < speedup && speedup * 1.1 < parallel,
            "{speedup}"
        );
    }

    #[test]
    fn a_build_that_kept_all_its_cores_busy_beside_other_builds_is_predicted_to_scale_with_cores() {
        let beside_others = Sample {
            other_builds_on_worker: 3,
            ..built_on_two_cores(Some(124_000))
        };

        let speedup = predicted_speedup(&beside_others, 2, 8);

        assert!((speedup - 4.0).abs() < 0.2, "{speedup}");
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

        assert!((speedup - 8.0).abs() < 0.4, "{speedup}");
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
        assert!((parallel - 4.0).abs() < 0.2, "{parallel}");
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

        assert!(speedup(1.0, 0.3) > 1.1 * speedup(1.0, 1.0));
        assert!(speedup(1.0, 1.0) > 1.1 * speedup(0.3, 1.0));
    }

    const TEN_PERCENT_SEQUENTIAL_CPU_TIME_MS: f64 = 1_000_000.0;

    fn ten_percent_sequential_build_ms(cores: u32) -> f64 {
        TEN_PERCENT_SEQUENTIAL_CPU_TIME_MS * (0.1 + 0.9 / f64::from(cores))
    }

    fn ten_percent_sequential_build(cores: u32) -> Sample {
        Sample {
            cpu_time_ms: Some(1_000_000),
            ..sample(
                "lib",
                &["cc"],
                cores,
                100,
                ten_percent_sequential_build_ms(cores),
            )
        }
    }

    #[test]
    fn a_partly_parallel_build_gets_the_same_prediction_on_every_measured_core_count() {
        let (on_two, on_eight, on_64) = (
            ten_percent_sequential_build(2),
            ten_percent_sequential_build(8),
            ten_percent_sequential_build(64),
        );
        for own in [
            &[(1.0, &on_two)][..],
            &[(1.0, &on_eight)],
            &[(1.0, &on_64)],
            &[(1.0, &on_two), (1.0, &on_eight)],
            &[(1.0, &on_two), (0.5, &on_eight), (0.8, &on_64)],
        ] {
            let samples: Vec<Sample> = own.iter().map(|(_, built)| (*built).clone()).collect();
            let estimate = Model::fit(&samples).estimate(&on_two.group(), own);
            for cores in [1, 2, 4, 8, 16, 64, 128] {
                let predicted = estimate.build_ms(cores).unwrap();
                let expected = ten_percent_sequential_build_ms(cores);
                assert!(
                    (predicted / expected - 1.0).abs() < 0.1,
                    "{predicted} instead of {expected} ms on {cores} cores"
                );
            }
        }
    }

    #[test]
    fn a_fresh_own_build_decides_more_about_the_effect_of_cores_than_an_old_one() {
        let speedup = |parallel_age_days, sequential_age_days| {
            let aged = |cpu_time_ms, days| Sample {
                created_at: now() - chrono::Duration::days(days),
                ..built_on_two_cores(Some(cpu_time_ms))
            };
            let builds = [
                aged(124_000, parallel_age_days),
                aged(62_000, sequential_age_days),
            ];
            let own = [(1.0, &builds[0]), (1.0, &builds[1])];
            let estimate = Model::fit(&builds).estimate(&builds[0].group(), &own);
            estimate.build_ms(2).unwrap() / estimate.build_ms(8).unwrap()
        };

        assert!(speedup(0, 28) > 1.5 * speedup(28, 0));
    }

    fn prior(at_reference: f64) -> LogCurve {
        LogCurve {
            at_reference,
            spread: FEW_SAMPLES_SPREAD,
            ..LogCurve::default()
        }
    }

    #[test]
    fn a_fresh_own_build_outweighs_an_old_one() {
        let (fresh, old) = (built_days_ago(10_000.0, 0), built_days_ago(1_000.0, 28));
        let midpoint = f64::midpoint(10_000f64.ln(), 1_000f64.ln());

        let curve = blend(
            Some(prior(midpoint)),
            &[(1.0, &old), (1.0, &fresh)],
            Target::BuildTime,
        )
        .unwrap();

        assert!(curve.at_reference > midpoint + 0.5, "{curve:?}");
    }

    #[test]
    fn an_outlier_own_build_is_clipped_to_the_band_around_the_median() {
        let usual = built_days_ago(10_000.0, 0);
        let outlier = built_days_ago(1_000_000.0, 0);
        let own = [(1.0, &usual), (1.0, &usual), (1.0, &usual), (1.0, &outlier)];

        let curve = blend(Some(prior(10_000f64.ln())), &own, Target::BuildTime).unwrap();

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

            let curve = blend(Some(prior(weighted_mean)), &own, Target::BuildTime).unwrap();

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

            let curve = blend(Some(prior(similar)), &[(1.0, &built)], Target::BuildTime).unwrap();

            assert!(
                (curve.at_reference - expected).abs() < 1e-9,
                "{days} days: {curve:?}"
            );
        }
    }
}
