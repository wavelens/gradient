/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::estimate::CoreChoice;
use crate::score::context::InstanceContext;
use crate::score::rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};
use crate::score::rules::{
    CoreSaturationRule, CriticalPathRule, EstimatedTimeRule, FairShareRule, QosRule,
    ReadySecondsRule, RecentRejectionRule, ReserveFetchWorkersRule, ResourceSaturationRule,
    TransferLimitRule, WaitTimeRule,
};

pub trait ScoringPolicy: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &str;
    fn score(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> f64;
    fn score_detailed(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> (crate::score::ScoreBreakdown, Option<CoreChoice>) {
        let breakdown = crate::score::ScoreBreakdown {
            rules: std::collections::BTreeMap::new(),
            total: self.score(job, worker, instance),
            vetoes: Vec::new(),
            estimate: None,
            overlap_check: None,
        };
        (breakdown, job.core_choice_on_worker(worker, instance))
    }
    fn uses_history(&self) -> bool {
        false
    }
    fn uses_project_work_share(&self) -> bool {
        false
    }
    fn uses_free_cpu_cap(&self) -> bool {
        true
    }
    fn vetoes_all_builds(&self, _worker: &WorkerContext<'_>, _instance: &InstanceContext) -> bool {
        false
    }
}

#[derive(Debug)]
pub struct RulePolicy {
    name: &'static str,
    rules: Vec<Box<dyn ScoreRule>>,
    uses_history: bool,
    uses_project_work_share: bool,
    uses_free_cpu_cap: bool,
}

impl RulePolicy {
    pub fn new(name: &'static str, rules: Vec<Box<dyn ScoreRule>>, uses_history: bool) -> Self {
        let uses_project_work_share = rules.iter().any(|r| r.uses_project_work_share());
        Self {
            name,
            rules,
            uses_history,
            uses_project_work_share,
            uses_free_cpu_cap: true,
        }
    }

    pub fn without_free_cpu_cap(self) -> Self {
        Self {
            uses_free_cpu_cap: false,
            ..self
        }
    }
}

impl ScoringPolicy for RulePolicy {
    fn name(&self) -> &str {
        self.name
    }

    fn score(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> f64 {
        self.rules
            .iter()
            .map(|r| r.score(job, worker, instance))
            .sum()
    }

    fn score_detailed(
        &self,
        job: &JobContext<'_>,
        worker: &WorkerContext<'_>,
        instance: &InstanceContext,
    ) -> (crate::score::ScoreBreakdown, Option<CoreChoice>) {
        let mut rules = std::collections::BTreeMap::new();
        let mut vetoes = Vec::new();
        let mut total = 0.0;
        let estimate = CandidateEstimate::new(job, worker, instance);
        for r in &self.rules {
            let s = r.score_with_estimate(job, worker, instance, &estimate);
            total += s;
            rules.insert(std::borrow::Cow::Borrowed(r.name()), s);
            if r.veto(job, worker, instance, &estimate) {
                vetoes.push(r.name().to_string());
            }
        }
        let overlap_check = if self
            .rules
            .iter()
            .any(|r| r.name() == crate::score::rules::core_saturation::CoreSaturationRule::NAME)
        {
            estimate.capacity_check(job, worker, instance).cloned()
        } else {
            job.is_derivation_build()
                .then_some(crate::estimate::CapacityCheck::FlatCoreCheck {
                    reason: crate::estimate::FlatCoreCheckReason::PolicyWithoutCoreSaturationRule,
                })
        };
        let breakdown = crate::score::ScoreBreakdown {
            rules,
            total,
            vetoes,
            estimate: Some(estimate.time),
            overlap_check,
        };
        (breakdown, estimate.core_choice)
    }

    fn uses_history(&self) -> bool {
        self.uses_history
    }

    fn uses_project_work_share(&self) -> bool {
        self.uses_project_work_share
    }

    fn uses_free_cpu_cap(&self) -> bool {
        self.uses_free_cpu_cap
    }

    fn vetoes_all_builds(&self, worker: &WorkerContext<'_>, instance: &InstanceContext) -> bool {
        self.rules
            .iter()
            .any(|r| r.vetoes_all_builds(worker, instance))
    }
}

struct RuleSpec {
    enabled: bool,
    rule: Box<dyn ScoreRule>,
}

fn spec(enabled: bool, rule: Box<dyn ScoreRule>) -> RuleSpec {
    RuleSpec { enabled, rule }
}

fn simple_table() -> Vec<RuleSpec> {
    vec![
        spec(true, Box::new(EstimatedTimeRule::default())),
        spec(true, Box::new(WaitTimeRule::default())),
        spec(true, Box::new(ReserveFetchWorkersRule::default())),
        spec(true, Box::new(TransferLimitRule::default())),
        spec(true, Box::new(QosRule::default())),
        spec(true, Box::new(CriticalPathRule)),
        spec(true, Box::new(RecentRejectionRule)),
    ]
}

fn resource_aware_table() -> Vec<RuleSpec> {
    let mut rules = simple_table();
    rules.push(spec(true, Box::new(ResourceSaturationRule::default())));
    rules.push(spec(true, Box::new(CoreSaturationRule)));
    // FairShareRule is disabled because its idle gate is counting zero occupancy, not spare
    // capacity. Re-enabling it is a scheduling-policy decision (#476).
    rules.push(spec(false, Box::new(FairShareRule::default())));
    rules
}

fn enabled(table: Vec<RuleSpec>) -> Vec<Box<dyn ScoreRule>> {
    table
        .into_iter()
        .filter(|s| s.enabled)
        .map(|s| s.rule)
        .collect()
}

pub fn simple_rules() -> Vec<Box<dyn ScoreRule>> {
    enabled(simple_table())
}

pub fn resource_aware_rules() -> Vec<Box<dyn ScoreRule>> {
    enabled(resource_aware_table())
}

fn round_robin_table() -> Vec<RuleSpec> {
    vec![
        spec(true, Box::new(ReadySecondsRule)),
        spec(true, Box::new(RecentRejectionRule)),
    ]
}

pub fn round_robin_rules() -> Vec<Box<dyn ScoreRule>> {
    enabled(round_robin_table())
}

fn all_rule_specs() -> Vec<RuleSpec> {
    let mut rules = resource_aware_table();
    rules.extend(round_robin_table());
    rules
}

pub fn rule_catalog() -> Vec<(&'static str, &'static str)> {
    let mut catalog: Vec<(&'static str, &'static str)> = all_rule_specs()
        .iter()
        .map(|s| (s.rule.name(), s.rule.description()))
        .chain(crate::score::exec::CATALOG)
        .collect();
    catalog.sort_by_key(|(name, _)| *name);
    catalog.dedup_by_key(|(name, _)| *name);
    catalog
}

pub fn policy_for(policy: gradient_types::ScoringPolicy) -> std::sync::Arc<dyn ScoringPolicy> {
    match policy {
        gradient_types::ScoringPolicy::Simple => {
            std::sync::Arc::new(RulePolicy::new("simple", simple_rules(), false))
        }
        gradient_types::ScoringPolicy::ResourceAware => std::sync::Arc::new(RulePolicy::new(
            "resource-aware",
            resource_aware_rules(),
            true,
        )),
        gradient_types::ScoringPolicy::RoundRobin => std::sync::Arc::new(
            RulePolicy::new("round-robin", round_robin_rules(), false).without_free_cpu_cap(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::BuildEstimate;
    use crate::score::context::{ChainRank, ScoredBuild, ScoredJob, Windowed};
    use gradient_types::ids::ProjectId;
    use gradient_types::now;

    fn scored_job(arch: &str) -> ScoredJob<'_> {
        ScoredJob::new_build(
            "job",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: arch,
                ..Default::default()
            },
        )
    }

    fn worker_ctx<'a>(archs: &'a [String], feats: &'a [String]) -> WorkerContext<'a> {
        WorkerContext {
            architectures: archs,
            system_features: feats,
            ..Default::default()
        }
    }

    #[test]
    fn rule_catalog_covers_every_rule_with_a_description() {
        let catalog = rule_catalog();
        let mut rules: Vec<_> = all_rule_specs().into_iter().map(|s| s.rule).collect();
        rules.sort_by_key(|r| r.name());
        rules.dedup_by_key(|r| r.name());

        assert_eq!(
            catalog.len(),
            rules.len() + crate::score::exec::CATALOG.len(),
            "catalog must list every rule and exec term once"
        );
        for (name, description) in &catalog {
            assert!(!name.is_empty(), "rule name must not be empty");
            assert!(!description.is_empty(), "{name} is missing a description");
        }
        for r in &rules {
            assert!(
                catalog.iter().any(|(n, _)| *n == r.name()),
                "{} missing from catalog",
                r.name()
            );
        }
    }

    #[test]
    fn registry_selects_each_policy() {
        assert_eq!(
            policy_for(gradient_types::ScoringPolicy::Simple).name(),
            "simple"
        );
        assert_eq!(
            policy_for(gradient_types::ScoringPolicy::ResourceAware).name(),
            "resource-aware"
        );
        assert_eq!(
            policy_for(gradient_types::ScoringPolicy::RoundRobin).name(),
            "round-robin"
        );
    }

    #[test]
    fn round_robin_ranks_oldest_ready_job_first_on_any_worker() {
        let policy = policy_for(gradient_types::ScoringPolicy::RoundRobin);
        let archs = vec!["x86_64-linux".to_string()];
        let feats: Vec<String> = vec![];
        let idle = worker_ctx(&archs, &feats);
        let saturated = WorkerContext {
            metrics: Some(crate::score::WorkerMetricsView {
                cpu_count: 4,
                build_cores: 4,
                ram_total_mb: 1024,
                ram_free_mb: Some(0),
                cpu_usage_pct: Some(100.0),
                running_builds: 8,
                ..Default::default()
            }),
            ..idle
        };
        let j = scored_job("x86_64-linux");
        let ready_since = |secs| JobContext {
            job: &j,
            missing_nar_size: 64 << 30,
            ready_at: now() - chrono::Duration::seconds(secs),
            ..Default::default()
        };
        let full = InstanceContext {
            storage_backlog: crate::score::StorageBacklog {
                download_secs: 500.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let older = policy
            .score_detailed(&ready_since(600), &saturated, &full)
            .0;
        let newer = policy.score_detailed(&ready_since(60), &idle, &full).0;
        assert!(older.vetoes.is_empty());
        assert!(older.total > newer.total);
        assert!(newer.total >= crate::score::weights::ASSIGN_FLOOR);
        assert!(!policy.vetoes_all_builds(&saturated, &full));
        assert!(!policy.uses_free_cpu_cap());
        assert!(policy_for(gradient_types::ScoringPolicy::Simple).uses_free_cpu_cap());
    }

    #[test]
    fn an_import_build_and_a_build_request_outrank_a_capped_chain_step() {
        let policy = policy_for(gradient_types::ScoringPolicy::ResourceAware);
        let archs = vec!["x86_64-linux".to_string()];
        let w = worker_ctx(&archs, &[]);
        let chain_step = ScoredJob::new_build(
            "chain",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                chain: ChainRank {
                    priority: 1.0,
                    is_chain_step: true,
                },
                ..Default::default()
            },
        );
        let plain = scored_job("x86_64-linux");
        let score = |ctx: JobContext<'_>| policy.score(&ctx, &w, &InstanceContext::default());

        let chain = score(JobContext {
            job: &chain_step,
            ..Default::default()
        });
        let import = score(JobContext {
            job: &plain,
            ifd: true,
            ..Default::default()
        });
        let request = score(JobContext {
            job: &plain,
            build_request: true,
            ..Default::default()
        });

        assert!(import > chain, "import {import} chain {chain}");
        assert!(request > chain, "request {request} chain {chain}");
    }

    #[test]
    fn simple_policy_long_waiting_build_overcomes_fresh_cached() {
        let policy = policy_for(gradient_types::ScoringPolicy::Simple);
        let archs = vec!["x86_64-linux".to_string()];
        let feats: Vec<String> = vec![];
        let w = worker_ctx(&archs, &feats);

        let j_fresh = scored_job("x86_64-linux");
        let c_fresh = JobContext {
            job: &j_fresh,
            missing_count: 0,
            missing_nar_size: 0,
            ..Default::default()
        };

        let j_old = scored_job("x86_64-linux");
        let c_old = JobContext {
            job: &j_old,
            queued_at: now() - chrono::Duration::seconds(3600),
            ready_at: now() - chrono::Duration::seconds(3600),
            ..Default::default()
        };

        let s_old = policy.score(&c_old, &w, &InstanceContext::default());
        let s_fresh = policy.score(&c_fresh, &w, &InstanceContext::default());
        assert!(
            s_old > s_fresh,
            "1-hour-old build must beat fresh fully-cached candidate \
             (anti-starvation): old={s_old} fresh={s_fresh}"
        );
    }

    #[test]
    fn resource_aware_sends_heavy_build_to_fast_cold_worker_over_slow_warm_one() {
        use crate::score::context::WorkerMetricsView;
        let policy = policy_for(gradient_types::ScoringPolicy::ResourceAware);
        let archs = vec!["x86_64-linux".to_string()];
        let feats: Vec<String> = vec![];
        let estimate = BuildEstimate::fixed(None, Some(20 * 60_000), 5);
        let j = ScoredJob::new_build(
            "j",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: &estimate,
                ..Default::default()
            },
        );
        let on = |missing_count, missing_nar_size| JobContext {
            job: &j,
            missing_count,
            missing_nar_size,
            ..Default::default()
        };
        let with_cores = |cpu_core_score| WorkerContext {
            architectures: &archs,
            system_features: &feats,
            metrics: Some(WorkerMetricsView {
                cpu_core_score,
                ..Default::default()
            }),
            ..Default::default()
        };
        let inst = InstanceContext {
            cpu_core_score_mean: Some(4_000.0),
            ..Default::default()
        };

        let warm_slow = policy.score(&on(0, 0), &with_cores(2_000), &inst);
        let cold_fast = policy.score(&on(40, 4 << 30), &with_cores(6_000), &inst);
        assert!(
            cold_fast > warm_slow,
            "cold_fast={cold_fast} warm_slow={warm_slow}"
        );
    }

    #[test]
    fn resource_aware_sends_heavy_build_to_the_worker_holding_its_outputs() {
        use crate::score::context::WorkerMetricsView;
        let policy = policy_for(gradient_types::ScoringPolicy::ResourceAware);
        let archs = vec!["x86_64-linux".to_string()];
        let feats: Vec<String> = vec![];
        let estimate = BuildEstimate::fixed(Some(64_000), Some(30 * 60_000), 5);
        let j = ScoredJob::new_build(
            "j",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: &estimate,
                ..Default::default()
            },
        );
        let on = |outputs_present, missing_count, missing_nar_size| JobContext {
            job: &j,
            missing_count,
            missing_nar_size,
            outputs_present,
            ..Default::default()
        };
        let with_cores = |cpu_core_score, ram_free_mb| WorkerContext {
            architectures: &archs,
            system_features: &feats,
            metrics: Some(WorkerMetricsView {
                cpu_core_score,
                ram_total_mb: 128_000,
                ram_free_mb: Some(ram_free_mb),
                ..Default::default()
            }),
            ..Default::default()
        };
        let inst = InstanceContext {
            cpu_core_score_mean: Some(10_000.0),
            ..Default::default()
        };

        let holding_slow = policy.score(&on(true, 40, 4 << 30), &with_cores(2_000, 16_000), &inst);
        let cold_fast = policy.score(&on(false, 0, 0), &with_cores(20_000, 120_000), &inst);
        assert!(
            holding_slow > cold_fast,
            "holding_slow={holding_slow} cold_fast={cold_fast}"
        );
    }

    #[test]
    fn simple_policy_prefers_ready_over_costly() {
        let policy = policy_for(gradient_types::ScoringPolicy::Simple);
        let archs = vec!["x86_64-linux".to_string()];
        let feats: Vec<String> = vec![];
        let w = worker_ctx(&archs, &feats);
        let n = now();

        let j_ready = scored_job("x86_64-linux");
        let c_ready = JobContext {
            job: &j_ready,
            missing_count: 0,
            missing_nar_size: 0,
            queued_at: n,
            ready_at: n,
            ..Default::default()
        };

        let j_costly = scored_job("builtin");
        let c_costly = JobContext {
            job: &j_costly,
            missing_count: 5,
            missing_nar_size: 50_000_000,
            queued_at: n,
            ready_at: n,
            ..Default::default()
        };

        assert!(
            policy.score(&c_ready, &w, &InstanceContext::default())
                > policy.score(&c_costly, &w, &InstanceContext::default())
        );
    }

    fn score(rank: ChainRank, waited_secs: i64, instance: &InstanceContext) -> f64 {
        let policy = policy_for(gradient_types::ScoringPolicy::ResourceAware);
        let archs = vec!["x86_64-linux".to_string()];
        let feats: Vec<String> = vec![];
        let n = now();
        let job = ScoredJob::new_build(
            "job",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                chain: rank,
                ..Default::default()
            },
        );
        let ctx = JobContext {
            job: &job,
            now: n,
            queued_at: n - chrono::Duration::seconds(waited_secs),
            ready_at: n - chrono::Duration::seconds(waited_secs),
            ..Default::default()
        };
        policy.score(&ctx, &worker_ctx(&archs, &feats), instance)
    }

    #[test]
    fn a_leaf_at_the_wait_cap_outranks_a_fresh_capped_chain_step() {
        let chain_step = ChainRank {
            priority: 1.0,
            is_chain_step: true,
        };
        let leaf = ChainRank::of(3.0, 645.0, 645.0);
        let instance = InstanceContext::default();

        assert!(score(leaf, 4000, &instance) > score(chain_step, 0, &instance));
    }

    #[test]
    fn chain_steps_outrank_a_leaf_below_the_chain_cap_except_the_last_two() {
        let instance = InstanceContext {
            wait_secs: Windowed {
                w1h: Some(60.0),
                ..Default::default()
            },
            ..Default::default()
        };
        for step in 0..213 {
            let remaining = 3.0 * f64::from(215 - step);
            let chain_step = ChainRank::of(remaining, remaining, 645.0);
            let leaf = ChainRank::of(3.0, remaining, 645.0);
            assert!(
                score(chain_step, 0, &instance) > score(leaf, 1000, &instance),
                "step {step}"
            );
        }
    }

    #[test]
    fn score_detailed_sums_to_total_and_names_rules() {
        let policy = policy_for(gradient_types::ScoringPolicy::Simple);
        let archs = vec!["x86_64-linux".to_string()];
        let feats: Vec<String> = vec![];
        let w = worker_ctx(&archs, &feats);
        let j = scored_job("x86_64-linux");
        let c = JobContext {
            job: &j,
            missing_count: 0,
            missing_nar_size: 0,
            dependency_count: 2,
            ..Default::default()
        };

        let (breakdown, _) = policy.score_detailed(&c, &w, &InstanceContext::default());
        let total = policy.score(&c, &w, &InstanceContext::default());

        assert!(
            (breakdown.total - total).abs() < 1e-9,
            "total must match score()"
        );
        assert_eq!(breakdown.rules.len(), 7, "The simple policy has 7 rules.");
        assert!(breakdown.rules.contains_key("EstimatedTimeRule"));
        assert!(breakdown.rules.contains_key("QosRule"));
        assert!(breakdown.rules.contains_key("WaitTimeRule"));
        let sum: f64 = breakdown.rules.values().sum();
        assert!(
            (sum - total).abs() < 1e-9,
            "rule contributions must sum to total"
        );

        let estimate = breakdown
            .estimate
            .as_ref()
            .expect("the rule policy records the estimate");
        let rule = crate::score::rules::EstimatedTimeRule::default();
        assert_eq!(
            breakdown.rules["EstimatedTimeRule"],
            rule.points_per_sec * (rule.cap_secs - estimate.total().min(rule.cap_secs)),
            "the stored estimate matches the rule's score"
        );
    }

    #[test]
    fn score_detailed_serialises_to_the_stored_breakdown_shape() {
        let policy = RulePolicy::new("simple", simple_rules(), false);
        let archs = vec!["x86_64-linux".to_string()];
        let feats: Vec<String> = vec![];
        let at = now();
        let job = scored_job("x86_64-linux");
        let context = JobContext {
            job: &job,
            missing_count: 2,
            missing_nar_size: 1_000_000,
            missing_download_size: 1_000_000,
            dependency_count: 3,
            queued_at: at - chrono::Duration::seconds(600),
            ready_at: at - chrono::Duration::seconds(600),
            now: at,
            ..Default::default()
        };

        let (mut breakdown, _) = policy.score_detailed(
            &context,
            &worker_ctx(&archs, &feats),
            &InstanceContext::default(),
        );
        breakdown.estimate = None;

        assert_eq!(
            serde_json::to_string(&breakdown).unwrap(),
            r#"{"rules":{"CriticalPathRule":0.0,"EstimatedTimeRule":3599.64,"QosRule":0.0,"RecentRejectionRule":0.0,"ReserveFetchWorkersRule":0.0,"TransferLimitRule":0.0,"WaitTimeRule":600.0},"total":4199.639999999999,"overlap_check":{"kind":"flat_core_check","reason":"policy_without_core_saturation_rule"}}"#
        );
    }

    #[test]
    fn score_detailed_reuses_the_core_choice_each_rule_would_compute() {
        use crate::estimate::{CoreEffect, LogCurve};
        use crate::score::context::WorkerMetricsView;
        let policy = policy_for(gradient_types::ScoringPolicy::ResourceAware);
        let archs = vec!["x86_64-linux".to_string()];
        let feats: Vec<String> = vec![];
        let estimate = BuildEstimate {
            ram: Some(LogCurve {
                at_reference: 24_000f64.ln(),
                core_effect: CoreEffect::Exponent(0.3),
                spread: 0.25,
            }),
            build_time: BuildEstimate::fixed(None, Some(600_000), 0).build_time,
            own_samples: 6,
            ..Default::default()
        };
        let build = ScoredJob::new_build(
            "build",
            ProjectId::now_v7(),
            ScoredBuild {
                architecture: "x86_64-linux",
                estimate: &estimate,
                ..Default::default()
            },
        );
        let eval = ScoredJob::new_eval("eval", ProjectId::now_v7(), false, &estimate);
        let jobs = [
            JobContext {
                job: &build,
                ..Default::default()
            },
            JobContext {
                job: &build,
                outputs_present: true,
                ..Default::default()
            },
            JobContext {
                job: &build,
                substitute_outputs: Some(2),
                ..Default::default()
            },
            JobContext {
                job: &eval,
                ..Default::default()
            },
        ];
        let worker = |ram_free_mb, ram_reserved_mb| WorkerContext {
            architectures: &archs,
            system_features: &feats,
            metrics: Some(WorkerMetricsView {
                cpu_count: 128,
                ram_total_mb: 128_000,
                ram_free_mb: Some(ram_free_mb),
                ram_reserved_mb,
                ..Default::default()
            }),
            ..Default::default()
        };
        let workers = [
            worker(120_000, 0),
            worker(20_000, 0),
            worker(60_000, 50_000),
            worker_ctx(&archs, &feats),
        ];
        let inst = InstanceContext::default();

        let mut vetoed = 0;
        for job in &jobs {
            for w in &workers {
                let (breakdown, choice) = policy.score_detailed(job, w, &inst);
                let independent = w
                    .metrics
                    .as_ref()
                    .map(|m| job.core_choice(m, inst.unmeasured_build_ram_mb()));
                assert_eq!(choice, independent);
                assert!((breakdown.total - policy.score(job, w, &inst)).abs() < 1e-9);
                vetoed += usize::from(!breakdown.vetoes.is_empty());
            }
        }
        assert!(vetoed > 0, "a worker too small for the build is vetoed");
    }

    /// Rule names are persisted in `dispatched_job.score_breakdown` and served by the rule-catalog
    /// API. Renaming a rule struct must not change these strings.
    #[test]
    fn rule_names_are_pinned() {
        let expected = [
            "CoreSaturationRule",
            "CriticalPathRule",
            "EstimatedTimeRule",
            "QosRule",
            "RecentRejectionRule",
            "ReserveFetchWorkersRule",
            "ResourceSaturationRule",
            "TransferLimitRule",
            "WaitTimeRule",
        ];
        let mut got: Vec<&str> = resource_aware_rules().iter().map(|r| r.name()).collect();
        got.sort_unstable();
        assert_eq!(got, expected);
        assert_eq!(FairShareRule::default().name(), "FairShareRule");
    }

    #[test]
    fn due_uploads_delay_a_large_build_unless_it_is_on_the_critical_path_or_waited_long() {
        let policy = policy_for(gradient_types::ScoringPolicy::ResourceAware);
        let archs = vec!["x86_64-linux".to_string()];
        let w = worker_ctx(&archs, &[]);
        let estimate = |output_nar_bytes| crate::estimate::BuildEstimate {
            output_nar_bytes: Some(output_nar_bytes),
            ..Default::default()
        };
        let (large, small) = (estimate(500_000_000), estimate(1_000));
        let score = |estimate, chain, waited_secs, due_upload_secs: u64| {
            let build = ScoredJob::new_build(
                "j",
                ProjectId::now_v7(),
                ScoredBuild {
                    architecture: "x86_64-linux",
                    estimate,
                    chain,
                    ..Default::default()
                },
            );
            let job = JobContext {
                job: &build,
                ready_at: now() - chrono::Duration::seconds(waited_secs),
                ..Default::default()
            };
            let instance = storage_with_uploads_due_now(due_upload_secs);
            let breakdown = policy.score_detailed(&job, &w, &instance).0;
            assert!(breakdown.vetoes.is_empty());
            breakdown.total
        };
        let (critical, other) = (ChainRank::of(900.0, 900.0, 900.0), ChainRank::default());

        let small_build = score(&small, other, 0, 500);
        assert!(score(&large, critical, 0, 500) > small_build);
        assert!(small_build > score(&large, other, 0, 500));
        assert!(score(&large, other, 0, 500) >= crate::score::weights::ASSIGN_FLOOR);
        assert!(score(&large, other, 0, 100_000) < crate::score::weights::ASSIGN_FLOOR);
        assert!(score(&large, other, 36_000, 100_000) >= crate::score::weights::ASSIGN_FLOOR);
    }

    fn storage_with_uploads_due_now(secs: u64) -> InstanceContext {
        InstanceContext {
            storage_upload_rate_mbps: Some(8.0),
            compression_ratio: Some(1.0),
            storage_backlog: crate::score::StorageBacklog {
                expected_uploads: vec![crate::score::ExpectedUpload {
                    starts_in_secs: 0.0,
                    stored_in_secs: 0.0,
                    compressed_bytes: secs * 1_000_000,
                    is_chain_step: false,
                    prioritized: false,
                }],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn project_work_share_is_unconsumed_while_fair_share_is_disabled() {
        assert!(!policy_for(gradient_types::ScoringPolicy::Simple).uses_project_work_share());
        assert!(
            !policy_for(gradient_types::ScoringPolicy::ResourceAware).uses_project_work_share()
        );
        assert!(FairShareRule::default().uses_project_work_share());
    }
}
