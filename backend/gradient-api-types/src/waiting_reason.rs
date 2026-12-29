/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EvalCapability {
    Network,
    Secrets,
    Eval,
    Exec,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitingReason {
    Workers {
        unmet: Vec<UnmetRequirement>,
        connected_workers: u32,
        available_architectures: Vec<String>,
    },
    /// `connected_workers` is the whole connected pool. It can be above zero while only
    /// build-only workers are online and an eval or network worker is missing.
    EvalWorkers {
        capability: EvalCapability,
        connected_workers: u32,
    },
    NoCache,
    CacheStorageFull,
    Draining,
    GraphStuck {
        pending_shared_builds: u32,
    },
    UpstreamCaches {
        pending_shared_builds: u32,
        failing_upstream_caches: Vec<String>,
    },
    ExecWorkers {
        unmet: ExecUnmet,
        connected_workers: u32,
        matching_workers: u32,
    },
    ManualStart,
    ExecJobs {
        waiting_exec_jobs: u32,
    },
    MoreMemoryWorkers {
        builds_waiting_for_memory: u32,
        needed_free_memory_mb: u64,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ExecUnmet {
    #[serde(default)]
    pub architecture: Option<String>,
    pub labels: Vec<String>,
    pub devices: Vec<DeviceRequest>,
    pub mounts: Vec<String>,
    pub nodes: u32,
    pub custom_image: bool,
    #[serde(default)]
    pub secrets: Vec<String>,
    #[serde(default)]
    pub guest: GuestSize,
    #[serde(default)]
    pub network: bool,
    #[serde(default)]
    pub ssh: bool,
    #[serde(default)]
    pub ports: Vec<u16>,
    #[serde(default)]
    pub unapproved_fork_vm_missing: bool,
    #[serde(default)]
    pub zone_workers_across_servers: bool,
}

impl ExecUnmet {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

impl std::fmt::Display for ExecUnmet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut labels: Vec<String> = self.labels.iter().map(|l| format!("label:{l}")).collect();
        labels.sort();
        let mut parts: Vec<String> = self
            .architecture
            .iter()
            .map(|a| format!("architecture:{a}"))
            .collect();
        parts.extend(labels);
        let mut devices: Vec<String> = self.devices.iter().map(|d| format!("device:{d}")).collect();
        devices.sort();
        parts.extend(devices);
        let mut mounts: Vec<String> = self.mounts.iter().map(|m| format!("mount:{m}")).collect();
        mounts.sort();
        parts.extend(mounts);
        if self.nodes > 0 {
            parts.push(format!("nodes:{}", self.nodes));
        }
        if self.custom_image {
            parts.push("custom-image".to_owned());
        }
        parts.extend(guest_parts(&self.guest));
        let mut secrets: Vec<String> = self.secrets.iter().map(|s| format!("secret:{s}")).collect();
        secrets.sort();
        parts.extend(secrets);
        if self.network {
            parts.push("network".to_owned());
        }
        if self.ssh {
            parts.push("ssh".to_owned());
        }
        let mut ports = self.ports.clone();
        ports.sort_unstable();
        parts.extend(ports.iter().map(|port| format!("port:{port}")));
        if self.unapproved_fork_vm_missing {
            parts.push("vm-for-unapproved-fork".to_owned());
        }
        if self.zone_workers_across_servers {
            parts.push("same-server-instance".to_owned());
        }
        f.write_str(&parts.join(","))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct UnmetRequirement {
    pub architecture: String,
    pub required_features: Vec<String>,
    pub build_count: u32,
}

impl std::fmt::Display for UnmetRequirement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.architecture)?;
        if !self.required_features.is_empty() {
            write!(f, " with features {}", self.required_features.join(", "))?;
        }

        write!(f, " ({} builds)", self.build_count)
    }
}

impl WaitingReason {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }

    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        serde_json::from_value::<Self>(value.clone()).ok()
    }

    pub fn from_status_and_json_if_waiting(
        status: crate::EvaluationStatus,
        value: Option<&serde_json::Value>,
    ) -> Option<Self> {
        use crate::EvaluationStatus::{Building, Waiting};
        let reason = value.and_then(Self::from_json)?;
        match (status, &reason) {
            (Waiting, _) | (Building, Self::ExecJobs { .. } | Self::MoreMemoryWorkers { .. }) => {
                Some(reason)
            }
            _ => None,
        }
    }

    pub fn can_be_replaced_by_newer_trigger(&self) -> bool {
        matches!(
            self,
            Self::Workers { .. }
                | Self::EvalWorkers { .. }
                | Self::ExecWorkers { .. }
                | Self::NoCache
                | Self::CacheStorageFull
        )
    }

    pub fn workers(
        unmet: Vec<UnmetRequirement>,
        connected_workers: u32,
        available_architectures: Vec<String>,
    ) -> Self {
        Self::Workers {
            unmet,
            connected_workers,
            available_architectures,
        }
    }

    pub fn eval_workers(capability: EvalCapability, connected_workers: u32) -> Self {
        Self::EvalWorkers {
            capability,
            connected_workers,
        }
    }

    pub fn graph_stuck(pending_shared_builds: u32) -> Self {
        Self::GraphStuck {
            pending_shared_builds,
        }
    }

    pub fn upstream_caches(
        pending_shared_builds: u32,
        failing_upstream_caches: Vec<String>,
    ) -> Self {
        Self::UpstreamCaches {
            pending_shared_builds,
            failing_upstream_caches,
        }
    }

    pub fn without_secret_names(mut self) -> Self {
        if let Self::ExecWorkers { unmet, .. } = &mut self {
            unmet.secrets.clear();
        }
        self
    }

    pub fn worker_gap(&self) -> Option<String> {
        match self {
            Self::Workers { unmet, .. } if !unmet.is_empty() => {
                let mut gaps: Vec<String> = unmet
                    .iter()
                    .map(|u| {
                        let mut features = u.required_features.clone();
                        features.sort();
                        format!("{}[{}]", u.architecture, features.join(","))
                    })
                    .collect();
                gaps.sort();
                gaps.dedup();
                Some(gaps.join(";"))
            }
            Self::EvalWorkers { capability, .. } => Some(match capability {
                EvalCapability::Network => "network".to_owned(),
                EvalCapability::Secrets => "secrets".to_owned(),
                EvalCapability::Eval => "eval".to_owned(),
                EvalCapability::Exec => "exec".to_owned(),
            }),
            Self::ExecWorkers { unmet, .. } if !unmet.is_empty() => Some(format!("exec[{unmet}]")),
            _ => None,
        }
    }
}

fn guest_parts(guest: &GuestSize) -> Vec<String> {
    let cpus = (guest.cpus > 0).then(|| format!("{} CPUs", guest.cpus));
    let memory = (guest.memory_mb > 0).then(|| format!("{} MB memory", guest.memory_mb));
    let disk = (guest.disk_mb > 0).then(|| format!("{} MB disk", guest.disk_mb));
    [cpus, memory, disk].into_iter().flatten().collect()
}
