/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_pool::score::weights::REFERENCE_CORES;
use gradient_pool::score::{
    BuildEstimate, CoreChoice, CoreCountReason, DerivationRef, JobContext, RamNeed, WorkerContext,
};
use gradient_wire::types::{FlakeStep, GradientCapabilities};
use serde::Serialize;

use crate::jobs::PendingJob;

#[derive(Serialize)]
pub struct WorkerContextView {
    pub architectures: Vec<String>,
    pub system_features: Vec<String>,
    pub capabilities: GradientCapabilities,
    pub cpu_count: u32,
    pub cpu_core_score: u32,
    pub ram_total_mb: u64,
    pub ram_free_mb: Option<u64>,
    pub ram_available_mb: Option<u64>,
    pub ram_without_jobs_mb: Option<u64>,
    pub cpu_usage_pct: Option<f32>,
    pub disk_speed_mbps: Option<f32>,
    pub upload_speed_mbps: Option<f32>,
    pub download_speed_mbps: Option<f32>,
    pub running_builds: u32,
    pub ram_reserved_mb: u64,
    pub ram_reserved_unused_mb: Option<u64>,
    pub ram_reserved_for_waiting_build_mb: u64,
    pub waiting_build_reserved_millicores: u32,
}

impl WorkerContextView {
    pub fn new(w: &WorkerContext<'_>, capabilities: GradientCapabilities) -> Self {
        let m = w.metrics.unwrap_or_default();
        let ram_available_mb = if m.is_idle() {
            m.ram_without_jobs_mb
        } else {
            m.ram_free_mb.and_then(|_| m.ram_available_mb())
        };
        Self {
            architectures: w.architectures.to_vec(),
            system_features: w.system_features.to_vec(),
            capabilities,
            cpu_count: m.cpu_count,
            cpu_core_score: m.cpu_core_score,
            ram_total_mb: m.ram_total_mb,
            ram_free_mb: m.ram_free_mb,
            ram_available_mb,
            ram_without_jobs_mb: m.ram_without_jobs_mb,
            cpu_usage_pct: m.cpu_usage_pct,
            disk_speed_mbps: m.disk_speed_mbps,
            upload_speed_mbps: m.upload_speed_mbps,
            download_speed_mbps: m.download_speed_mbps,
            running_builds: m.running_builds,
            ram_reserved_mb: m.ram_reserved_mb,
            ram_reserved_unused_mb: m.ram_reserved_unused_mb,
            ram_reserved_for_waiting_build_mb: m.ram_reserved_for_waiting_build_mb,
            waiting_build_reserved_millicores: m.waiting_build_reserved_millicores,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct EstimateView {
    pub own_samples: u32,
    pub cores: u32,
    pub ram_mb: Option<u64>,
    pub build_ms: Option<u64>,
    pub output_nar_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub core_count_reason: Option<CoreCountReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ram_need: Option<RamNeed>,
}

impl EstimateView {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded and positive"
    )]
    fn new(estimate: &BuildEstimate, choice: Option<&CoreChoice>) -> Self {
        let cores = choice.map_or(REFERENCE_CORES, |c| c.cores);
        Self {
            own_samples: estimate.own_samples,
            cores,
            ram_mb: estimate.ram_mb(cores),
            build_ms: estimate.build_ms(cores).map(|ms| ms.round() as u64),
            output_nar_bytes: estimate.output_nar_bytes,
            core_count_reason: choice.map(|c| c.reason.clone()),
            ram_need: choice.map(|c| c.need),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct JobContextView {
    pub kind: &'static str,
    pub architecture: String,
    pub missing_count: u32,
    pub missing_nar_size: u64,
    pub outputs_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub substitute_outputs: Option<u32>,
    pub project_work_share: Option<f32>,
    pub prioritized: bool,
    pub build_request: bool,
    pub ifd: bool,
    pub rescore_count: u32,
    pub queued_at: chrono::NaiveDateTime,
    pub ready_at: chrono::NaiveDateTime,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dependency_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closure_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefer_local_build: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_fixed_output: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate: Option<EstimateView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derivations: Option<Vec<DerivationRef>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_flake: Option<bool>,
}

impl JobContextView {
    pub fn new(ctx: &JobContext<'_>, job: &PendingJob, choice: Option<&CoreChoice>) -> Self {
        let common = |kind, architecture| Self {
            kind,
            architecture,
            missing_count: ctx.missing_count,
            missing_nar_size: ctx.missing_nar_size,
            outputs_present: ctx.outputs_present,
            substitute_outputs: ctx.substitute_outputs,
            project_work_share: ctx.project_work_share,
            prioritized: ctx.prioritized,
            build_request: ctx.build_request,
            ifd: ctx.ifd,
            rescore_count: ctx.rescore_count,
            queued_at: ctx.queued_at,
            ready_at: ctx.ready_at,
            dependency_count: None,
            pname: None,
            closure_size: None,
            prefer_local_build: None,
            is_fixed_output: None,
            estimate: None,
            derivations: None,
            fetch_flake: None,
        };

        match job {
            PendingJob::Compute(b) if b.derivation_build.is_none() => {
                common("Build", b.job.requirement.architecture.clone())
            }
            PendingJob::Compute(b) => Self {
                dependency_count: Some(ctx.dependency_count),
                pname: b.pname.clone(),
                closure_size: b.closure_size,
                prefer_local_build: Some(b.prefer_local_build),
                is_fixed_output: Some(b.is_fixed_output),
                estimate: Some(EstimateView::new(&b.estimate, choice)),
                derivations: Some(vec![DerivationRef {
                    build_id: b.job.build.build_id.clone(),
                    drv_path: gradient_types::StorePath::parse_stored(&b.job.build.drv_path)
                        .map(|sp| sp.base())
                        .unwrap_or_else(|_| b.job.build.drv_path.clone()),
                    pname: b.pname.clone(),
                }]),
                ..common("Build", b.job.requirement.architecture.clone())
            },
            PendingJob::Eval(e) => Self {
                fetch_flake: Some(e.job.steps.contains(&FlakeStep::FetchFlake)),
                ..common("Eval", String::new())
            },
            PendingJob::Exec(r) => common("Exec", r.architecture.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_pool::score::ScoredJob;
    use gradient_types::ids::{DerivationBuildId, EvaluationId, ProjectId};
    use gradient_wire::types::{BuildJob, BuildSpec, BuildSpecKind};

    fn build_pending() -> PendingJob {
        let now = gradient_types::now();
        PendingJob::Compute(crate::jobs::PendingComputeJob {
            build_ram: None,
            derivation_build: Some(DerivationBuildId::now_v7()),
            derivation: gradient_types::ids::DerivationId::now_v7(),
            evaluation_id: EvaluationId::now_v7(),
            project_id: ProjectId::now_v7(),
            job: BuildJob {
                build: BuildSpec {
                    build_id: "b1".into(),
                    drv_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-curl.drv".into(),
                    kind: BuildSpecKind::Build,
                    is_fixed_output: false,
                    outputs: vec![],
                    timeout_secs: None,
                    max_silent_secs: None,
                    build_cores: None,
                    input_realisations: Vec::new(),
                    ..Default::default()
                },
                requirement: gradient_wire::types::BuildRequirement {
                    architecture: "x86_64-linux".into(),
                    required_features: vec![],
                },
            }
            .into(),
            shared_direct_input_store_paths_with_probe_words_and_nar_sizes: Default::default(),
            output_path_bloom_filter_probe_words_after_store_path_mapping: Default::default(),
            dependency_count: 3,
            critical_path_seconds: 0.0,
            chain: gradient_pool::score::ChainRank::default(),
            closure_size: Some(42),
            closure_size_already_stored: true,
            prefer_local_build: true,
            is_fixed_output: false,
            estimate: BuildEstimate::fixed(Some(900), None, 7),
            history_key: None,
            queued_at: now,
            ready_at: now,
            rescore_count: 0,
            prioritized: false,
            build_request: false,
            ifd: false,
            pname: Some("curl".into()),
            substitute: false,
            verifying_keys: Vec::new(),
        })
    }

    #[test]
    fn build_job_context_view_carries_derivations_and_the_estimate() {
        let job = build_pending();
        let scored = ScoredJob::new_eval(
            "build:x",
            job.project_id(),
            false,
            &gradient_pool::estimate::NO_ESTIMATE,
        );
        let now = gradient_types::now();
        let ctx = JobContext {
            job: &scored,
            missing_count: 2,
            missing_nar_size: 100,
            missing_download_size: 40,
            outputs_present: false,
            substitute_outputs: None,
            dependency_count: 3,
            queued_at: now,
            ready_at: now,
            project_work_share: None,
            prioritized: false,
            build_request: false,
            ifd: false,
            rescore_count: 0,
            largest_usable_worker_ram_mb: None,
            now,
        };
        let view = JobContextView::new(&ctx, &job, None);
        assert_eq!(view.kind, "Build");
        assert_eq!(view.pname.as_deref(), Some("curl"));
        let derivations = view.derivations.expect("build derivations");
        assert_eq!(derivations.len(), 1);
        assert_eq!(derivations[0].build_id, "b1");
        assert_eq!(
            derivations[0].drv_path,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-curl.drv"
        );
        let estimate = view.estimate.expect("build estimate");
        assert_eq!((estimate.own_samples, estimate.ram_mb), (7, Some(900)));
    }
}
