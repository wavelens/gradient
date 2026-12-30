/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::time::Instant;

use gradient_types::ids::ProjectId;

use gradient_wire::types::{
    BuildSpec, BuildSpecKind, ComputeJob, ComputeStep, DeviceClass, ExecInventory, ExecRequirement,
    FlakeJob, FlakeStep, GradientCapabilities, JobKind, ResourceAmount,
};

use crate::exec_fit::ExecFit;
use crate::score::WorkerMetricsView;

pub fn build_needs_network(kind: BuildSpecKind, is_fixed_output: bool) -> bool {
    kind != BuildSpecKind::Build || is_fixed_output
}

pub trait WorkerNeeds {
    fn allows_step(&self, capabilities: &GradientCapabilities, build: &BuildSpec) -> bool;

    fn uses_compiler_cores(&self, build_kind: BuildSpecKind, outputs_present: bool) -> bool;
}

impl WorkerNeeds for ComputeStep {
    fn allows_step(&self, capabilities: &GradientCapabilities, build: &BuildSpec) -> bool {
        match self {
            Self::Prefetch | Self::Upload => true,
            Self::Build => {
                (build.kind != BuildSpecKind::Build || capabilities.build)
                    && (capabilities.network
                        || !build_needs_network(build.kind, build.is_fixed_output))
            }
            Self::HashNarOutputs(_) | Self::HashOutputFiles(_) | Self::ReadOutputFiles(_) => {
                capabilities.build
            }
        }
    }

    fn uses_compiler_cores(&self, build_kind: BuildSpecKind, outputs_present: bool) -> bool {
        match self {
            Self::Build => build_kind == BuildSpecKind::Build && !outputs_present,
            Self::Prefetch
            | Self::Upload
            | Self::HashNarOutputs(_)
            | Self::HashOutputFiles(_)
            | Self::ReadOutputFiles(_) => false,
        }
    }
}

pub fn capability_flags_allow_job(capabilities: &GradientCapabilities, job: &ComputeJob) -> bool {
    job.steps
        .iter()
        .all(|step| step.allows_step(capabilities, &job.build))
}

pub fn effective_free(reported: &DeviceClass, held: u32) -> u32 {
    reported.free.min(reported.total.saturating_sub(held))
}

pub fn effective_free_amount(reported: &ResourceAmount, held: u64) -> u64 {
    reported.free.min(reported.total.saturating_sub(held))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceCount {
    Free,
    Total,
}

impl DeviceCount {
    pub(crate) fn of(self, class: &DeviceClass) -> u32 {
        match self {
            Self::Free => class.free,
            Self::Total => class.total,
        }
    }

    pub(crate) fn amount(self, amount: &ResourceAmount) -> u64 {
        match self {
            Self::Free => amount.free,
            Self::Total => amount.total,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedJobRelease {
    pub job_id: String,
    pub ram_mb: u64,
    pub cpu_millicores: u32,
    pub expected_end: Option<Instant>,
}

#[derive(Debug, Clone, Default)]
pub struct WorkerCaps {
    pub architectures: Vec<String>,
    pub system_features: Vec<String>,
    pub capabilities: gradient_wire::types::GradientCapabilities,
    pub metrics: Option<WorkerMetricsView>,
    pub zone: Option<String>,
    pub endpoint: Option<String>,
    pub exec: Option<ExecInventory>,
    pub allowed_jobs: crate::AllowedJobs,
    pub protocol_version: u16,
    pub proxy_worker_id: Option<String>,
    pub manages_workers: bool,
    pub running_build_phases: Vec<crate::estimate::BuildResourceTimeline>,
    pub job_end_resources: Vec<ExpectedJobRelease>,
}

impl WorkerCaps {
    pub fn without_running_jobs(&self, job_ids: &HashSet<String>) -> Self {
        let (removed, job_end_resources): (Vec<_>, Vec<_>) = self
            .job_end_resources
            .iter()
            .cloned()
            .partition(|release| job_ids.contains(&release.job_id));
        let metrics = self.metrics.map(|metrics| {
            let reserved_job_metrics = WorkerMetricsView {
                ram_free_mb: None,
                ..metrics
            };
            removed
                .iter()
                .fold(reserved_job_metrics, |metrics, release| WorkerMetricsView {
                    ram_reserved_mb: metrics.ram_reserved_mb.saturating_sub(release.ram_mb),
                    running_build_millicores: metrics
                        .running_build_millicores
                        .saturating_sub(release.cpu_millicores),
                    assigned_build_job_count: metrics
                        .assigned_build_job_count
                        .saturating_sub(u32::from(release.cpu_millicores > 0)),
                    ..metrics
                })
        });
        let running_build_phases = self
            .running_build_phases
            .iter()
            .filter(|timeline| !job_ids.contains(&timeline.job_key))
            .cloned()
            .collect();
        Self {
            metrics,
            running_build_phases,
            job_end_resources,
            ..self.clone()
        }
    }

    pub fn takes_jobs_of(&self, kind: &JobKind) -> bool {
        !self.manages_workers
            && match kind {
                JobKind::Flake => self.capabilities.eval || self.capabilities.network,
                JobKind::Build => self.capabilities.build,
                JobKind::Exec => self.capabilities.exec,
            }
    }

    pub(crate) fn runs_architecture(&self, architecture: &str) -> bool {
        architecture == gradient_types::BUILTIN_ARCH
            || self.architectures.iter().any(|a| a == architecture)
    }

    pub fn can_build(&self, architecture: &str, required_features: &[String]) -> bool {
        let features_ok = required_features
            .iter()
            .all(|f| self.system_features.iter().any(|sf| sf == f));
        self.takes_jobs_of(&JobKind::Build) && self.runs_architecture(architecture) && features_ok
    }

    pub fn can_run_exec(&self, req: &ExecRequirement, project_id: ProjectId) -> bool {
        self.fits_exec(req, DeviceCount::Free, project_id)
    }

    pub fn fits_exec(
        &self,
        req: &ExecRequirement,
        devices: DeviceCount,
        project_id: ProjectId,
    ) -> bool {
        ExecFit::of(self, devices).is_some_and(|fit| fit.fits(req, project_id))
    }

    pub fn can_run_compute(&self, job: &ComputeJob) -> bool {
        let only_transfers = job.build.kind != BuildSpecKind::Build;
        let runs_here = only_transfers
            || self.can_build(
                &job.requirement.architecture,
                &job.requirement.required_features,
            );
        runs_here
            && capability_flags_allow_job(&self.capabilities, job)
            && job.supports_protocol(self.protocol_version)
    }

    pub fn can_eval(&self, job: &FlakeJob, flake_fetch_needs_secrets: bool) -> bool {
        self.allows_flake_job(job, flake_fetch_needs_secrets)
            && job.supports_protocol(self.protocol_version)
    }

    pub fn allows_flake_job(&self, job: &FlakeJob, flake_fetch_needs_secrets: bool) -> bool {
        let needs_eval = job
            .steps
            .iter()
            .any(|step| !matches!(step, FlakeStep::FetchFlake));

        (!job.steps.contains(&FlakeStep::FetchFlake)
            || self.can_fetch_input(flake_fetch_needs_secrets))
            && (!needs_eval || self.capabilities.eval)
    }

    pub fn can_fetch_input(&self, needs_secrets: bool) -> bool {
        self.capabilities.network && (!needs_secrets || self.capabilities.secrets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::types::{
        DeviceClass, DeviceRequest, ExecAllow, ExecInventory, ExecRequirement,
        GradientCapabilities, GuestCapacity, GuestSize,
    };

    fn x86_worker(build: bool) -> WorkerCaps {
        WorkerCaps {
            architectures: vec!["x86_64-linux".into()],
            capabilities: GradientCapabilities {
                eval: true,
                build,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn without_running_jobs_removes_job_resources() {
        let release = |job_id: &str, ram_mb, cpu_millicores| ExpectedJobRelease {
            job_id: job_id.into(),
            ram_mb,
            cpu_millicores,
            expected_end: None,
        };
        let timeline = |job_key: &str| crate::estimate::BuildResourceTimeline {
            job_key: job_key.into(),
            elapsed_ms: 0,
            remaining_ms: None,
            usage_phases: Vec::new(),
            flat_cpu_millicores: 1_000,
            flat_ram_mb: 1_000,
            observed_peak_ram_mb: 0,
            observed_current_ram_mb: None,
            observed_cpu_millicores: None,
        };
        let caps = WorkerCaps {
            metrics: Some(WorkerMetricsView {
                ram_total_mb: 64_000,
                ram_free_mb: Some(20_000),
                ram_reserved_mb: 14_000,
                running_build_millicores: 5_000,
                assigned_build_job_count: 2,
                ..Default::default()
            }),
            running_build_phases: vec![timeline("short"), timeline("long")],
            job_end_resources: vec![
                release("short", 4_000, 2_000),
                release("long", 9_000, 3_000),
                release("evaluation", 1_000, 0),
            ],
            ..x86_worker(true)
        };

        let without = caps.without_running_jobs(&["short", "evaluation"].map(String::from).into());

        let metrics = without.metrics.unwrap();
        assert_eq!(metrics.ram_available_mb(), Some(55_000));
        assert_eq!(metrics.ram_reserved_mb, 9_000);
        assert_eq!(metrics.running_build_millicores, 3_000);
        assert_eq!(metrics.assigned_build_job_count, 1);
        assert_eq!(without.running_build_phases, [timeline("long")]);
        assert_eq!(without.job_end_resources, [release("long", 9_000, 3_000)]);
    }

    #[test]
    fn a_worker_without_build_builds_no_job() {
        let eval_only = x86_worker(false);
        assert!(!eval_only.can_build(gradient_types::BUILTIN_ARCH, &[]));
        assert!(!eval_only.can_build("x86_64-linux", &[]));

        let builder = x86_worker(true);
        assert!(builder.can_build(gradient_types::BUILTIN_ARCH, &[]));
        assert!(builder.can_build("x86_64-linux", &[]));
    }

    fn dependency_description_job() -> FlakeJob {
        FlakeJob {
            steps: vec![FlakeStep::EvaluateDependencyDescriptions(Default::default())],
            source: gradient_wire::types::FlakeSource::Cached {
                store_path: "/nix/store/abc-source".into(),
                commit: None,
            },
            wildcards: Vec::new(),
            timeout_secs: None,
            input_overrides: Vec::new(),
            input_update: None,
            flake_dir: None,
            run_overrides: None,
            nix_evaluation_fetch_url_access: Default::default(),
            nix_channels: None,
            hide_other_evaluations: false,
            project_id: None,
        }
    }

    #[test]
    fn a_worker_below_80_cannot_evaluate_dependency_descriptions() {
        let worker = |protocol_version| WorkerCaps {
            protocol_version,
            ..x86_worker(false)
        };

        assert!(!worker(79).can_eval(&dependency_description_job(), false));
        assert!(worker(80).can_eval(&dependency_description_job(), false));
    }

    #[test]
    fn the_step_needs_the_evaluation_capability() {
        let fetch_only = WorkerCaps {
            capabilities: GradientCapabilities {
                network: true,
                ..Default::default()
            },
            protocol_version: 80,
            ..Default::default()
        };

        assert!(!fetch_only.can_eval(&dependency_description_job(), false));
        assert!(!fetch_only.allows_flake_job(&dependency_description_job(), false));
        assert!(x86_worker(false).allows_flake_job(&dependency_description_job(), false));
    }

    #[test]
    fn reading_output_files_needs_build_and_no_compiler_cores() {
        let step = ComputeStep::ReadOutputFiles(vec!["*.lock".into()]);
        let build = BuildSpec::default();

        assert!(step.allows_step(&x86_worker(true).capabilities, &build));
        assert!(!step.allows_step(&x86_worker(false).capabilities, &build));
        assert!(!step.uses_compiler_cores(BuildSpecKind::Build, false));
    }

    fn fixed_output_job() -> ComputeJob {
        job_of(BuildSpecKind::Build)
    }

    fn job_of(kind: BuildSpecKind) -> ComputeJob {
        ComputeJob {
            build: gradient_wire::types::BuildSpec {
                build_id: "b1".into(),
                drv_path: String::new(),
                kind,
                is_fixed_output: true,
                outputs: Vec::new(),
                timeout_secs: None,
                max_silent_secs: None,
                build_cores: None,
                input_realisations: Vec::new(),
                ..Default::default()
            },
            requirement: gradient_wire::types::BuildRequirement {
                architecture: "x86_64-linux".into(),
                required_features: Vec::new(),
            },
            steps: gradient_wire::types::ComputeStep::BUILD_JOB.into(),
        }
    }

    #[test]
    fn a_fixed_output_build_needs_network_and_build() {
        let with = |network: bool, build: bool| WorkerCaps {
            architectures: vec!["x86_64-linux".into()],
            capabilities: GradientCapabilities {
                network,
                build,
                ..Default::default()
            },
            ..Default::default()
        };
        let job = fixed_output_job();
        assert!(with(true, true).can_run_compute(&job));
        assert!(
            !with(true, false).can_run_compute(&job),
            "network without build"
        );
        assert!(
            !with(false, true).can_run_compute(&job),
            "build without network"
        );
    }

    #[test]
    fn a_substitute_or_download_needs_only_network() {
        let network_only = WorkerCaps {
            capabilities: GradientCapabilities {
                network: true,
                ..Default::default()
            },
            ..Default::default()
        };
        for kind in [BuildSpecKind::Substitute, BuildSpecKind::Download] {
            assert!(network_only.can_run_compute(&job_of(kind)), "{kind:?}");
            assert!(
                !WorkerCaps::default().can_run_compute(&job_of(kind)),
                "{kind:?} without network"
            );
        }
    }

    #[test]
    fn test_worker_with_network_capability_fetches_only_inputs_without_secrets() {
        let network_only = WorkerCaps {
            capabilities: GradientCapabilities {
                network: true,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(network_only.can_fetch_input(false));
        assert!(!network_only.can_fetch_input(true));
        assert!(!WorkerCaps::default().can_fetch_input(false));
    }

    fn exec_worker() -> WorkerCaps {
        let device = |name: &str, total: u32| DeviceClass {
            name: name.into(),
            total,
            free: total,
        };
        WorkerCaps {
            architectures: vec!["x86_64-linux".into()],
            capabilities: GradientCapabilities {
                exec: true,
                ..Default::default()
            },
            exec: Some(ExecInventory {
                labels: vec!["w1".into(), "lab-a".into()],
                devices: vec![device("gpu:h100", 8), device("kvm", 1)],
                mounts: vec!["datasets".into(), "scratch".into()],
                allow: ExecAllow {
                    network: true,
                    ssh: false,
                    ports: gradient_wire::types::PortRanges::unprivileged(),
                    nodes: 8,
                    devices: vec!["gpu:h100".into(), "kvm".into()],
                    mounts: vec!["datasets".into(), "scratch".into()],
                    custom_images: false,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn req(edit: impl FnOnce(&mut ExecRequirement)) -> ExecRequirement {
        let mut requirement = ExecRequirement {
            architecture: "x86_64-linux".into(),
            ..Default::default()
        };
        edit(&mut requirement);
        requirement
    }

    fn gpus(count: u32) -> Vec<DeviceRequest> {
        vec![DeviceRequest {
            name: "gpu:h100".into(),
            count,
        }]
    }

    #[test]
    fn worker_sops_names_must_be_advertised() {
        let mut w = exec_worker();
        w.exec.as_mut().unwrap().secrets = vec!["lab-key".into()];
        assert!(w.can_run_exec(
            &req(|r| r.secrets = vec!["lab-key".into()]),
            ProjectId::nil()
        ));
        assert!(!w.can_run_exec(
            &req(|r| r.secrets = vec!["hf-token".into()]),
            ProjectId::nil()
        ));
    }

    #[test]
    fn server_held_secrets_need_the_secrets_capability() {
        let mut w = exec_worker();
        w.capabilities.secrets = false;
        assert!(!w.can_run_exec(
            &req(|r| r.server_secrets = vec!["wandb-token".into()]),
            ProjectId::nil()
        ));
        w.capabilities.secrets = true;
        assert!(w.can_run_exec(
            &req(|r| r.server_secrets = vec!["wandb-token".into()]),
            ProjectId::nil()
        ));
    }

    #[test]
    fn a_worker_advertising_a_server_held_name_does_not_fit() {
        let mut w = exec_worker();
        w.capabilities.secrets = true;
        w.exec.as_mut().unwrap().secrets = vec!["wandb-token".into()];
        assert!(!w.can_run_exec(
            &req(|r| r.server_secrets = vec!["wandb-token".into()]),
            ProjectId::nil()
        ));
    }

    #[test]
    fn every_label_must_be_present_and_the_worker_id_is_one() {
        let w = exec_worker();
        assert!(w.can_run_exec(&req(|r| r.labels = vec!["w1".into()]), ProjectId::nil()));
        assert!(w.can_run_exec(
            &req(|r| r.labels = vec!["lab-a".into(), "w1".into()]),
            ProjectId::nil()
        ));
        assert!(!w.can_run_exec(
            &req(|r| r.labels = vec!["3d-printer".into()]),
            ProjectId::nil()
        ));
    }

    #[test]
    fn devices_need_enough_free_units_and_an_allowed_name() {
        let w = exec_worker();
        assert!(w.can_run_exec(&req(|r| r.devices = gpus(8)), ProjectId::nil()));
        assert!(!w.can_run_exec(&req(|r| r.devices = gpus(9)), ProjectId::nil()));
        assert!(!w.can_run_exec(
            &req(|r| r.devices = [gpus(4), gpus(5)].concat()),
            ProjectId::nil()
        ));
        let camera = vec![DeviceRequest {
            name: "camera".into(),
            count: 1,
        }];
        assert!(!w.can_run_exec(&req(|r| r.devices = camera), ProjectId::nil()));
    }

    #[test]
    fn busy_devices_fit_against_the_total_only() {
        let mut w = exec_worker();
        if let Some(inventory) = w.exec.as_mut() {
            inventory.devices[0].free = 0;
        }
        assert!(!w.fits_exec(
            &req(|r| r.devices = gpus(8)),
            DeviceCount::Free,
            ProjectId::nil()
        ));
        assert!(w.fits_exec(
            &req(|r| r.devices = gpus(8)),
            DeviceCount::Total,
            ProjectId::nil()
        ));
    }

    fn budget(total: u64, free: u64) -> ResourceAmount {
        ResourceAmount { total, free }
    }

    #[test]
    fn a_guest_larger_than_the_free_budget_fits_only_the_total() {
        let mut w = exec_worker();
        if let Some(inventory) = w.exec.as_mut() {
            inventory.guest_capacity = GuestCapacity {
                cpus: budget(4, 1),
                memory_mb: budget(8000, 8000),
                disk_mb: budget(100_000, 100_000),
            };
        }
        let two_cpus = req(|r| r.guest = GuestSize::default_request());
        assert!(!w.fits_exec(&two_cpus, DeviceCount::Free, ProjectId::nil()));
        assert!(w.fits_exec(&two_cpus, DeviceCount::Total, ProjectId::nil()));
    }

    #[test]
    fn a_worker_without_a_budget_takes_any_size() {
        let w = exec_worker();
        let huge = req(|r| {
            r.guest = GuestSize {
                cpus: 255,
                memory_mb: 1 << 30,
                disk_mb: 1 << 40,
            }
        });
        assert!(w.fits_exec(&huge, DeviceCount::Free, ProjectId::nil()));
    }

    #[test]
    fn a_worker_allows_at_most_its_node_count() {
        let mut w = exec_worker();
        if let Some(inventory) = w.exec.as_mut() {
            inventory.allow.nodes = 1;
        }
        assert!(!w.can_run_exec(&req(|r| r.nodes = 2), ProjectId::nil()));
        assert!(w.can_run_exec(&req(|r| r.nodes = 1), ProjectId::nil()));
    }

    #[test]
    fn mounts_network_ssh_and_ports_stay_inside_allow() {
        let w = exec_worker();
        assert!(w.can_run_exec(
            &req(|r| r.mounts = vec!["datasets".into()]),
            ProjectId::nil()
        ));
        assert!(!w.can_run_exec(
            &req(|r| r.mounts = vec!["checkpoints".into()]),
            ProjectId::nil()
        ));
        assert!(w.can_run_exec(&req(|r| r.network = true), ProjectId::nil()));
        assert!(
            !w.can_run_exec(&req(|r| r.ssh = true), ProjectId::nil()),
            "allow beats the request"
        );
        assert!(!w.can_run_exec(&req(|r| r.ports = vec![80]), ProjectId::nil()));
        assert!(w.can_run_exec(&req(|r| r.ports = vec![6006]), ProjectId::nil()));
    }

    #[test]
    fn every_port_must_lie_in_some_allowed_range() {
        let range = |first, last| gradient_wire::types::PortRange { first, last };
        let mut w = exec_worker();
        if let Some(inventory) = w.exec.as_mut() {
            inventory.allow.ports = gradient_wire::types::PortRanges(vec![
                range(22, 22),
                range(8000, 8100),
                range(6006, 6006),
            ]);
        }
        assert!(w.can_run_exec(&req(|r| r.ports = vec![22, 8080, 6006]), ProjectId::nil()));
        assert!(!w.can_run_exec(&req(|r| r.ports = vec![22, 8101]), ProjectId::nil()));
    }

    #[test]
    fn a_custom_image_needs_custom_images_and_a_worker_without_exec_runs_nothing() {
        assert!(!exec_worker().can_run_exec(&req(|r| r.custom_image = true), ProjectId::nil()));
        let mut custom_images = exec_worker();
        if let Some(inventory) = custom_images.exec.as_mut() {
            inventory.allow.custom_images = true;
        }
        assert!(custom_images.can_run_exec(&req(|r| r.custom_image = true), ProjectId::nil()));
        let mut no_exec = exec_worker();
        no_exec.capabilities.exec = false;
        assert!(!no_exec.can_run_exec(&req(|_| {}), ProjectId::nil()));
        let no_inventory = WorkerCaps {
            exec: None,
            ..exec_worker()
        };
        assert!(!no_inventory.can_run_exec(&req(|_| {}), ProjectId::nil()));
    }
}
