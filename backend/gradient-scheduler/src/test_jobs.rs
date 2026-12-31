/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use gradient_entity::evaluation::EvaluationKind;
use gradient_pool::session_port::{SessionPort, SessionSignal};
use gradient_types::ids::*;
use gradient_wire::host_resource_project_access::WorkerResourceProjectAccess;
use gradient_wire::types::{
    BuildJob, BuildSpec, BuildSpecKind, ComputeJob, ComputeStep, FlakeJob, FlakeStep,
    GradientCapabilities, HashAlgorithm,
};
use tokio::sync::mpsc;

use crate::jobs::{PendingComputeJob, PendingEvalJob, PendingExecJob};
use gradient_pool::{WorkerCaps, WorkerInfo, WorkerJob, WorkerJobPolicy};
use gradient_types::exec::{
    DeviceClass, ExecAllow, ExecDefaults, ExecInventory, ExecSpec, PortRange, PortRanges,
};

pub(crate) const TRUSTED_KEY: &str = "trusted-1:t0t0t0t0t0t0t0t0t0t0t0t0t0t0t0t0t0t0t0t0t0t=";
pub(crate) const RESTRICTED_WORKER: &str = "restricted";

#[derive(Debug)]
pub(crate) struct TrustedSubstitutionsOnly;

impl WorkerJobPolicy for TrustedSubstitutionsOnly {
    fn allows(&self, worker: &str, job: WorkerJob<'_>) -> bool {
        worker != RESTRICTED_WORKER
            || matches!(job, WorkerJob::Substitution { verifying_keys }
                if verifying_keys.iter().all(|key| key.as_deref() == Some(TRUSTED_KEY)))
    }
}

pub(crate) fn substitution_job(
    peer: ProjectId,
    derivation_build: DerivationBuildId,
    verifying_keys: Vec<Option<String>>,
) -> PendingComputeJob {
    let mut job = build_job(EvaluationId::now_v7(), peer, derivation_build);
    job.job.build.kind = BuildSpecKind::Substitute;
    job.job.requirement.architecture = gradient_types::BUILTIN_ARCH.into();
    job.substitute = true;
    job.verifying_keys = verifying_keys;
    job
}

pub(crate) fn store_path_hashes(count: usize) -> Vec<String> {
    const NIX_BASE32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    (0..count)
        .map(|i| {
            let suffix = [NIX_BASE32[i / 32 % 32], NIX_BASE32[i % 32]];
            format!(
                "0123456789abcdfghijklmnpqrsvwx{}",
                String::from_utf8_lossy(&suffix)
            )
        })
        .collect()
}

pub(crate) fn port() -> (Arc<dyn SessionPort>, mpsc::UnboundedReceiver<SessionSignal>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Arc::new(tx), rx)
}

pub(crate) fn eval_job(peer: ProjectId) -> PendingEvalJob {
    PendingEvalJob {
        evaluation_id: EvaluationId::now_v7(),
        task_id: None,
        project_id: peer,
        commit_id: CommitId::now_v7(),
        repository: "https://example.com/repo".into(),
        job: FlakeJob {
            steps: vec![FlakeStep::EvaluateDerivations],
            source: gradient_wire::types::FlakeSource::Repository {
                url: "https://example.com/repo".into(),
                commit: "abc123".into(),
                fetch_submodules: false,
            },
            wildcards: vec!["*".into()],
            timeout_secs: None,
            input_overrides: vec![],
            input_update: None,
            flake_dir: None,
            run_overrides: None,
            nix_evaluation_fetch_url_access: Default::default(),
            nix_channels: None,
            hide_other_evaluations: false,
            project_id: None,
        },
        shared_direct_input_store_paths_with_probe_words_and_nar_sizes: Default::default(),
        queued_at: gradient_types::now(),
        ready_at: gradient_types::now(),
        rescore_count: 0,
        prioritized: false,
        build_request: false,
        estimate: Default::default(),
        walk_mode: Default::default(),
        eval_index: 0,
        continuation: None,
        evaluation_kind: EvaluationKind::Normal,
        flake_fetch_needs_secrets: false,
        derivation_batch_save_failure_message: None,
        allows_project_credentials_and_privileged_actions: true,
    }
}

pub(crate) fn sbom_outputs_job(
    evaluation_id: EvaluationId,
    project_id: ProjectId,
) -> PendingComputeJob {
    let derivation = DerivationId::now_v7();
    PendingComputeJob {
        derivation,
        evaluation_id,
        project_id,
        job: ComputeJob {
            build: BuildSpec {
                build_id: crate::jobs::sbom_outputs_job_key(
                    evaluation_id,
                    derivation,
                    crate::cases::A_OUT,
                ),
                kind: BuildSpecKind::Download,
                ..Default::default()
            },
            requirement: gradient_wire::types::BuildRequirement {
                architecture: gradient_types::BUILTIN_ARCH.into(),
                ..Default::default()
            },
            steps: vec![ComputeStep::HashNarOutputs(vec![HashAlgorithm::Sha512])].into(),
        },
        queued_at: gradient_types::now(),
        ready_at: gradient_types::now(),
        ..Default::default()
    }
}

pub(crate) fn build_job(
    evaluation_id: EvaluationId,
    peer: ProjectId,
    derivation_build: DerivationBuildId,
) -> PendingComputeJob {
    PendingComputeJob {
        build_ram: None,
        derivation_build: Some(derivation_build),
        derivation: DerivationId::now_v7(),
        evaluation_id,
        project_id: peer,
        job: BuildJob {
            build: BuildSpec {
                build_id: derivation_build.to_string(),
                drv_path: "aaaa-hello.drv".into(),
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
        dependency_count: 0,
        critical_path_seconds: 1.0,
        chain: gradient_pool::score::ChainRank::default(),
        closure_size: None,
        closure_size_already_stored: false,
        prefer_local_build: false,
        is_fixed_output: false,
        estimate: Default::default(),
        history_key: None,
        queued_at: gradient_types::now(),
        ready_at: gradient_types::now(),
        rescore_count: 0,
        prioritized: false,
        build_request: false,
        ifd: false,
        pname: None,
        substitute: false,
        verifying_keys: Vec::new(),
    }
}

pub(crate) fn exec_job(spec: ExecSpec) -> PendingExecJob {
    PendingExecJob {
        exec_job: ExecJobId::now_v7(),
        node_index: 0,
        evaluation_id: EvaluationId::now_v7(),
        project_id: ProjectId::now_v7(),
        task_id: TaskId::now_v7(),
        project_name: "infra".into(),
        task_name: "master".into(),
        parent_job: None,
        entry_point: "apps.x86_64-linux.train".into(),
        repository: "git+ssh://git@example.com/repo".into(),
        commit: "abc123".into(),
        source_repository_commit: None,
        architecture: "x86_64-linux".into(),
        retries_left: spec.retries,
        keep_vm_running: false,
        spec,
        image_path: None,
        attempts_done: 0,
        last_phase: None,
        shared_direct_input_store_paths_with_probe_words_and_nar_sizes: Default::default(),
        queued_at: gradient_types::now(),
        ready_at: gradient_types::now(),
        rescore_count: 0,
        api_url: "http://127.0.0.1:3000".into(),
        assignment: None,
        secrets: Default::default(),
        allows_project_credentials_and_privileged_actions: true,
    }
}

pub(crate) fn allow_all() -> ExecAllow {
    ExecAllow {
        retries: u32::MAX,
        network: true,
        ssh: true,
        ports: PortRanges(vec![PortRange {
            first: 1,
            last: u16::MAX,
        }]),
        nodes: 1,
        custom_images: true,
        ..ExecAllow::default()
    }
}

pub(crate) fn exec_caps(allow: ExecAllow, defaults: ExecDefaults) -> WorkerCaps {
    WorkerCaps {
        architectures: vec!["x86_64-linux".into()],
        capabilities: GradientCapabilities {
            exec: true,
            ..GradientCapabilities::default()
        },
        exec: Some(ExecInventory {
            labels: vec!["w1".into()],
            allow,
            defaults,
            ..ExecInventory::default()
        }),
        ..WorkerCaps::default()
    }
}

pub(crate) fn build_only_caps() -> WorkerCaps {
    WorkerCaps {
        architectures: vec!["x86_64-linux".into()],
        capabilities: GradientCapabilities {
            build: true,
            ..GradientCapabilities::default()
        },
        ..WorkerCaps::default()
    }
}

pub(crate) fn eight_gpu_exec_caps() -> WorkerCaps {
    eight_gpu_exec_caps_with_free(8)
}

pub(crate) fn eight_gpu_exec_caps_with_free(free: u32) -> WorkerCaps {
    let mut caps = exec_caps(
        ExecAllow {
            devices: vec!["gpu:h100".into()],
            mounts: vec!["datasets".into()],
            ..allow_all()
        },
        ExecDefaults::default(),
    );
    if let Some(inventory) = caps.exec.as_mut() {
        inventory.devices = vec![DeviceClass {
            name: "gpu:h100".into(),
            total: 8,
            free,
        }];
        inventory.mounts = vec!["datasets".into()];
    }
    caps
}

pub(crate) fn exec_worker_caps_allowing_all_commands_with_sops_secret_for_one_project(
    name: &str,
    project_id: ProjectId,
) -> WorkerCaps {
    let mut caps = exec_caps(allow_all(), ExecDefaults::default());
    if let Some(inventory) = caps.exec.as_mut() {
        inventory.secrets = vec![name.to_owned()];
        inventory
            .project_release_by_resource_name
            .released_projects_by_worker_sops_secret_name = [(
            name.to_owned(),
            WorkerResourceProjectAccess::OnlyProjects([project_id.into_inner()].into()),
        )]
        .into();
    }
    caps
}

pub(crate) fn exec_caps_labelled(label: &str) -> WorkerCaps {
    let mut caps = exec_caps(allow_all(), ExecDefaults::default());
    if let Some(inventory) = caps.exec.as_mut() {
        inventory.labels.push(label.to_owned());
    }
    caps
}

pub(crate) fn worker_info(id: &str, caps: WorkerCaps) -> WorkerInfo {
    WorkerInfo {
        id: id.to_owned(),
        capabilities: caps.capabilities,
        architectures: caps.architectures,
        system_features: caps.system_features,
        max_concurrent_builds: 1,
        assigned_job_count: 0,
        assigned_build_count: 0,
        protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
        draining: false,
        project_access: gradient_pool::ProjectAccess::AllProjects,
        cpu_usage_pct: None,
        ram_free_mb: None,
        ram_without_jobs_mb: None,
        ram_without_jobs_mb_with_only_builds: None,
        disk_space: None,
        ram_total_mb: 0,
        disk_speed_mbps: None,
        upload_speed_mbps: None,
        download_speed_mbps: None,
        zone: None,
        exec: caps.exec,
        proxy_worker_id: None,
        manages_workers: false,
        vm_kinds: Vec::new(),
    }
}
