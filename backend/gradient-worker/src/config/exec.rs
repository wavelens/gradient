/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::path::PathBuf;
use std::str::FromStr;

use anyhow::Context;
use clap::Args;
use gradient_derive::config_group;
use gradient_vm::{
    DeviceConfig, MountConfig, SopsSecretFileEntry, SupervisorConfig, VmConfig, check_device_list,
    check_mount_list,
};
use gradient_wire::types::{ExecAllow, ExecDefaults, GuestSize, PortRanges};
use ipnet::{Ipv4Net, Ipv6Net};
use serde::de::DeserializeOwned;

use super::WorkerConfig;

impl WorkerConfig {
    pub fn guests_dir(&self) -> PathBuf {
        self.base_dir.join("guests")
    }
}

#[config_group("exec", env = "worker_exec")]
#[derive(Args, Debug, Clone)]
pub struct ExecArgs {
    /// Guest image from `gradient.lib.mkWorkerImage` that exec job guests boot.
    pub image: Option<PathBuf>,

    /// Guests booted from {option}`services.gradient.worker.exec.image` and paused, waiting
    /// for a job.
    #[arg(default_value_t = 0)]
    pub pre_warm: u32,

    /// Most guests kept warm for upcoming exec jobs the server reports. The worker keeps the
    /// larger of {option}`services.gradient.worker.exec.preWarm` and the reported count, capped
    /// at this value. `0` ignores the server count.
    #[arg(default_value_t = 3)]
    pub max_pre_warm: u32,

    /// CPUs the running and warm guests of this worker share. An exec job waits until its
    /// `cpus` fit. `null` uses the CPU count of the host.
    pub guest_cpus: Option<u32>,

    /// Memory in MB the running and warm guests of this worker share. An exec job waits
    /// until its `memoryMb` fits. `null` uses 80 % of the host memory, or of
    /// {option}`services.gradient.worker.system.reportedRamLimitMb` when that is lower.
    pub guest_memory_mb: Option<u64>,

    /// The disk capacity (MB) that the {file}`/work` disks of running guests share. Exec jobs wait until that `diskMb` can fit. `null` can use 80 % of the free space on {file}`<services.gradient.worker.baseDir>/guests`. The system measures the free space again before each guest starts. Space already used by running guests can count as free.
    pub guest_disk_mb: Option<u64>,

    /// Size in MB of the writable {file}`/nix/store` disk each guest boots with. It holds the
    /// paths an exec job copies into the guest store or builds there. The disk image is sparse
    /// and takes only the space the guest writes, outside of
    /// {option}`services.gradient.worker.exec.guestDiskMb`.
    #[arg(default_value_t = 20480)]
    pub guest_store_mb: u64,

    /// Whether exec jobs may boot their own guest image instead of
    /// {option}`services.gradient.worker.exec.image`.
    #[arg(default_value = "false")]
    pub allow_custom_images: bool,

    /// Whether stopping or restarting the worker stops every guest. The server queues the
    /// exec jobs of stopped guests again without using a retry. `false` keeps guests running
    /// across a worker restart and the restarted worker reattaches to them.
    #[arg(default_value = "true")]
    pub stop_guests_with_worker: bool,

    /// Whether to run exec jobs on the host instead of in a VM. The worker can run one job at a
    /// time. Each job can execute as user `gradient-exec` in a separate systemd service. That
    /// service can access the host network, devices and files. Only offer this worker to trusted
    /// projects. The worker doesn't need {option}`services.gradient.worker.exec.image` or
    /// {option}`services.gradient.worker.exec.subnet.v4` in this mode. Device, mount, port and
    /// warm guest options have no effect in this mode.
    #[arg(default_value = "false")]
    pub run_without_vm: bool,

    /// UUID of the exec job that this worker was started for. The worker doesn't fetch other
    /// exec jobs. Use `null` to fetch any matching exec job.
    pub job_id: Option<uuid::Uuid>,

    /// Labels an exec job can ask for. The worker ID is always a label too.
    #[arg(value_delimiter = ',')]
    pub labels: Vec<String>,

    /// Host devices that exec jobs can request sit in a JSON list in an environment variable. Store `name`, `projects` (string `"all"`, or a list of project UUIDs that can request it) and exactly one source in each entry. PCI addresses that belong to `vfio-pci` go in `vfio`, one device each. Device nodes go in `dev`. Put the `vendor:product` ID in `usb`.
    #[arg(value_parser = json_devices, default_value = "[]")]
    pub devices: std::vec::Vec<DeviceConfig>,

    /// Host directories that exec jobs can mount at {file}`/mnt/<name>`. A JSON list in the environment variable. An entry can contain `name`, `path`, `projects` (the string `"all"` or a list of project UUIDs that can mount the entry), `readOnly` and `perJob`. A `perJob` mount provides a new directory under `path` for each job.
    #[arg(value_parser = parse_mounts_json_and_validate_mount_names, default_value = "[]")]
    pub mounts: std::vec::Vec<MountConfig>,

    /// Network bridge the guest tap devices join.
    #[arg(default_value = "gradient-guests")]
    pub bridge: String,

    /// IPv4 subnet for {option}`services.gradient.worker.exec.bridge`. Set this option when {option}`services.gradient.worker.capabilities.exec` is on. Choose a subnet without overlap with other networks on the host. The bridge address is the first host address. Guests with network access get the lowest unused address after the bridge address. Exec jobs that span multiple nodes need a separate subnet on each Exec worker in the zone.
    pub subnet_v4: Option<String>,

    /// The IPv6 subnet for {option}`services.gradient.worker.exec.bridge`. Guests get no IPv6 address from `null`. Guests with network access get an address in this subnet with the same host offset as their IPv4 address in {option}`services.gradient.worker.exec.subnet.v4`. They can reach the internet through IPv6 masquerade. The bridge address is the first host address. The prefix length must fall between 64 and the {option}`services.gradient.worker.exec.subnet.v4` prefix length plus 96. Host bits must be zero. A random unique local `/64` (`fd00::/8`) can fit.
    pub subnet_v6: Option<String>,

    /// IPv4 addresses of the nameservers for guests with network access. An empty list uses the
    /// address of {option}`services.gradient.worker.exec.bridge`, where the NixOS module runs
    /// a DNS forwarder.
    #[arg(value_delimiter = ',')]
    pub nameservers: Vec<String>,

    /// Path to the `virtiofsd` binary, resolved via `PATH` by default.
    #[arg(default_value = "virtiofsd")]
    pub virtiofsd_bin: String,

    /// Whether exec jobs reach the network through
    /// {option}`services.gradient.worker.exec.bridge`. The worker module adds steps to
    /// `nftables.service` when `networking.nftables.enable` is on. Those steps restore the guest
    /// filter after stop/start.
    #[arg(default_value = "false")]
    pub allow_network: bool,

    /// Whether exec jobs may accept SSH sessions into their guest.
    #[arg(default_value = "false")]
    pub allow_ssh: bool,

    /// Guest ports exec jobs may forward, as a comma-separated list of single ports and
    /// `first-last` ranges such as `22,8000-8100`. An empty list allows none. `null` allows
    /// ports 1024 to 65535.
    #[arg(value_parser = PortRanges::from_str)]
    pub allow_ports: Option<PortRanges>,

    /// Most nodes an exec job may span.
    #[arg(default_value_t = 1)]
    pub allow_nodes: u32,

    /// Device names from {option}`services.gradient.worker.exec.devices` exec jobs may
    /// request. An empty list allows none.
    #[arg(value_delimiter = ',')]
    pub allow_devices: Vec<String>,

    /// Mount names from {option}`services.gradient.worker.exec.mounts` exec jobs may
    /// request. An empty list allows none.
    #[arg(value_delimiter = ',')]
    pub allow_mounts: Vec<String>,

    /// Most seconds an exec job may run. The server lowers a larger request to this value.
    /// `null` sets no cap.
    pub allow_timeout: Option<u64>,

    /// Most seconds an exec job may go without output. The server lowers a larger request to
    /// this value. `null` sets no cap.
    pub allow_max_silent: Option<u64>,

    /// Most retries an exec job may request.
    #[arg(default_value_t = 0)]
    pub allow_retries: u32,

    /// Whether an exec job that leaves `network` unset reaches the network.
    #[arg(default_value = "false")]
    pub defaults_network: bool,

    /// Whether an exec job that leaves `ssh` unset accepts SSH sessions.
    #[arg(default_value = "false")]
    pub defaults_ssh: bool,

    /// Mounts of an exec job that leaves `mounts` unset.
    #[arg(value_delimiter = ',')]
    pub defaults_mounts: Vec<String>,

    /// Seconds without output after which an exec job that leaves `maxSilent` unset times
    /// out. `null` sets no limit.
    pub defaults_max_silent: Option<u64>,

    /// List of sops files that the worker can decrypt with {option}`services.gradient.worker.exec.sops.keyFile`. Pass the list as JSON in the environment variable. Entries have `path` and `projects`. `"all"` is a string, or a list of project UUIDs that receive the values of that file. Exec jobs fetch top-level values by name. These values never reach the server.
    #[arg(value_parser = parse_worker_sops_secret_files_json_and_validate_entries, default_value = "[]")]
    pub sops_files: std::vec::Vec<SopsSecretFileEntry>,

    /// SSH private key decrypting {option}`services.gradient.worker.exec.sops.files`, an
    /// Ed25519 or RSA key. The age recipient derives from it. `null` decrypts no file.
    pub sops_key_file: Option<PathBuf>,
}

fn json_list<T: DeserializeOwned>(s: &str) -> Result<Vec<T>, String> {
    serde_json::from_str(s).map_err(|e| e.to_string())
}

fn parse_mounts_json_and_validate_mount_names(s: &str) -> Result<Vec<MountConfig>, String> {
    let mounts: Vec<MountConfig> = json_list(s)?;
    check_mount_list(&mounts)?;
    Ok(mounts)
}

fn parse_worker_sops_secret_files_json_and_validate_entries(
    s: &str,
) -> Result<Vec<SopsSecretFileEntry>, String> {
    let entries: Vec<serde_json::Value> = serde_json::from_str(s).map_err(|error| {
        format!("The list of sops files is not a JSON list of entries with `path` and `projects` ({error}). The code stopped reading the old comma-separated path list.")
    })?;
    entries
        .into_iter()
        .enumerate()
        .map(|(sops_file_entry_index, raw_sops_file_entry_json_value_for_error)| {
            serde_json::from_value(raw_sops_file_entry_json_value_for_error.clone()).map_err(|error| {
                format!("Sops file entry {sops_file_entry_index} {raw_sops_file_entry_json_value_for_error} is invalid: {error}. Each entry needs a path and projects, the string \"all\" or a list of project UUIDs.")
            })
        })
        .collect()
}

fn json_devices(s: &str) -> Result<Vec<DeviceConfig>, String> {
    let devices: Vec<DeviceConfig> = json_list(s)?;
    check_device_list(&devices)?;
    Ok(devices)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostResources {
    pub cpus: u32,
    pub memory_mb: u64,
    pub guests_dir_free_mb: u64,
}

const DEFAULT_BUDGET_PERCENT: u64 = 80;

pub(crate) fn budget_share(amount: u64) -> u64 {
    amount / 100 * DEFAULT_BUDGET_PERCENT + amount % 100 * DEFAULT_BUDGET_PERCENT / 100
}

impl ExecArgs {
    pub fn guest_budget(&self, host: &HostResources) -> GuestSize {
        GuestSize {
            cpus: self.guest_cpus.unwrap_or(host.cpus),
            memory_mb: self
                .guest_memory_mb
                .unwrap_or_else(|| budget_share(host.memory_mb)),
            disk_mb: self
                .guest_disk_mb
                .unwrap_or_else(|| budget_share(host.guests_dir_free_mb)),
        }
    }

    pub fn allow(&self) -> ExecAllow {
        ExecAllow {
            network: self.allow_network,
            ssh: self.allow_ssh,
            ports: self
                .allow_ports
                .clone()
                .unwrap_or_else(PortRanges::unprivileged),
            nodes: self.allow_nodes,
            devices: self.allow_devices.clone(),
            mounts: self.allow_mounts.clone(),
            custom_images: self.allow_custom_images,
            timeout_secs: self.allow_timeout,
            max_silent_secs: self.allow_max_silent,
            retries: self.allow_retries,
        }
    }

    pub fn defaults(&self) -> ExecDefaults {
        ExecDefaults {
            network: self.defaults_network,
            ssh: self.defaults_ssh,
            mounts: self.defaults_mounts.clone(),
            max_silent_secs: self.defaults_max_silent,
        }
    }

    pub fn vm_config(&self, guests_dir: PathBuf) -> VmConfig {
        VmConfig {
            image: self.image.clone().unwrap_or_default(),
            pre_warm: self.pre_warm,
            max_pre_warm: self.max_pre_warm,
            guest_store_mb: self.guest_store_mb,
            devices: self.devices.clone(),
            mounts: self.mounts.clone(),
            bridge: self.bridge.clone(),
            virtiofsd_bin: self.virtiofsd_bin.clone(),
            guests_dir,
        }
    }

    pub fn parse_exec_subnet_v6(&self) -> anyhow::Result<Option<Ipv6Net>> {
        let Some(subnet_v6) = self.subnet_v6.as_deref() else {
            return Ok(None);
        };
        let Some(subnet_v4) = self.subnet_v4.as_deref() else {
            anyhow::bail!("Set exec.subnet.v4 to use exec.subnet.v6.");
        };
        let guest_bridge_ipv4_subnet = gradient_vm::parse_guest_subnet(subnet_v4)?;
        gradient_vm::parse_guest_subnet_v6(subnet_v6, guest_bridge_ipv4_subnet).map(Some)
    }

    pub fn parse_guest_subnets(&self) -> anyhow::Result<(Ipv4Net, Option<Ipv6Net>)> {
        let Some(subnet_v4) = self.subnet_v4.as_deref() else {
            anyhow::bail!(
                "`capabilities.exec` can start only with `exec.subnet.v4`, the IPv4 subnet of the guest bridge."
            );
        };
        let guest_bridge_ipv4_subnet =
            gradient_vm::parse_guest_subnet(subnet_v4).context("exec.subnet.v4")?;
        Ok((guest_bridge_ipv4_subnet, self.parse_exec_subnet_v6()?))
    }

    pub fn configuration_errors(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if !self.sops_files.is_empty() && self.sops_key_file.is_none() {
            errors.push("exec.sops.files set without exec.sops.keyFile".to_owned());
        }
        if self.run_without_vm {
            return errors;
        }
        if self.image.is_none() {
            errors.push(
                "capabilities.exec needs exec.image, the guest image for exec jobs".to_owned(),
            );
        }
        if let Err(error) = self.parse_guest_subnets() {
            errors.push(format!("{error:#}"));
        }
        errors
    }

    pub fn supervisor_config(&self) -> anyhow::Result<SupervisorConfig> {
        let guest_bridge_ipv4_subnet = self
            .subnet_v4
            .as_deref()
            .map(gradient_vm::parse_guest_subnet)
            .transpose()?;
        Ok(SupervisorConfig {
            virtiofsd_bin: self.virtiofsd_bin.clone(),
            devices: self.devices.clone(),
            mounts: self.mounts.clone(),
            bridge: self.bridge.clone(),
            guest_bridge_ipv4_subnet,
            guest_bridge_ipv6_subnet: self.parse_exec_subnet_v6()?,
        })
    }
}

pub const REMOVED_GRADIENT_WORKER_EXEC_SUBNET_ENV_VAR_NAME: &str = "GRADIENT_WORKER_EXEC_SUBNET";

pub fn fail_on_removed_exec_subnet_env_var(
    removed_exec_subnet_env_var_value: Option<&std::ffi::OsStr>,
) -> anyhow::Result<()> {
    if removed_exec_subnet_env_var_value.is_some() {
        anyhow::bail!(
            "The worker won't start when the removed `GRADIENT_WORKER_EXEC_SUBNET` environment variable is set. Rename it to `GRADIENT_WORKER_EXEC_SUBNET_V4`."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    use crate::config::tests::parse;

    #[test]
    fn devices_come_from_a_json_environment_value() {
        let config = parse(&[
            "--exec-devices",
            r#"[{"name":"gpu:h100","projects":"all","vfio":["0000:17:00.0","0000:18:00.0"]},{"name":"camera","projects":[],"usb":"1d6b:0002"}]"#,
        ])
        .expect("valid devices");

        assert_eq!(
            config.exec.devices,
            vec![
                gradient_vm::DeviceConfig {
                    name: "gpu:h100".into(),
                    projects: gradient_wire::host_resource_project_access::WorkerResourceProjectAccess::EveryProject,
                    vfio: vec!["0000:17:00.0".into(), "0000:18:00.0".into()],
                    dev: None,
                    usb: None,
                },
                gradient_vm::DeviceConfig {
                    name: "camera".into(),
                    projects: gradient_wire::host_resource_project_access::WorkerResourceProjectAccess::OnlyProjects(Default::default()),
                    vfio: Vec::new(),
                    dev: None,
                    usb: Some("1d6b:0002".into()),
                },
            ]
        );
    }

    #[test]
    fn json_list_with_two_sops_files_parses_into_two_entries_with_paths_and_projects() {
        let second_sops_file_project_uuid = uuid::Uuid::now_v7();
        let sops_files_json_text_with_two_entries = format!(
            r#"[{{"path":"/a.yaml","projects":"all"}},{{"path":"/b.yaml","projects":["{second_sops_file_project_uuid}"]}}]"#
        );
        let config = parse(&["--exec-sops-files", &sops_files_json_text_with_two_entries])
            .expect("valid entries");
        assert_eq!(
            config.exec.sops_files,
            [
                gradient_vm::SopsSecretFileEntry {
                    path: PathBuf::from("/a.yaml"),
                    projects: gradient_wire::host_resource_project_access::WorkerResourceProjectAccess::EveryProject,
                },
                gradient_vm::SopsSecretFileEntry {
                    path: PathBuf::from("/b.yaml"),
                    projects: gradient_wire::host_resource_project_access::WorkerResourceProjectAccess::OnlyProjects(
                        [second_sops_file_project_uuid].into()
                    ),
                },
            ]
        );
    }

    #[test]
    fn sops_file_entry_without_projects_is_rejected_with_entry_name() {
        let sops_file_entry_without_projects_parse_error_text = parse(&[
            "--exec-sops-files",
            r#"[{"path":"/a.yaml","projects":"all"},{"path":"/b.yaml"}]"#,
        ])
        .expect_err("entry without projects")
        .to_string();
        assert!(
            sops_file_entry_without_projects_parse_error_text.contains("entry 1")
                && sops_file_entry_without_projects_parse_error_text.contains("projects"),
            "{sops_file_entry_without_projects_parse_error_text}"
        );
    }

    #[test]
    fn rejects_old_comma_separated_sops_file_path_list() {
        assert!(parse(&["--exec-sops-files", "/a.yaml,/b.yaml"]).is_err());
        assert!(parse(&["--exec-sops-files", "/a.yaml"]).is_err());
    }

    #[test]
    fn a_reversed_port_range_is_refused() {
        assert!(parse(&["--exec-allow-ports", "65535-1024"]).is_err());
    }

    #[test]
    fn allowed_ports_mix_single_ports_and_ranges() {
        let port = |first, last| gradient_wire::types::PortRange { first, last };
        let config = parse(&["--exec-allow-ports", "22,8000-8100,6006"]).expect("valid ports");
        assert_eq!(
            config.exec.allow().ports,
            PortRanges(vec![port(22, 22), port(8000, 8100), port(6006, 6006)])
        );
        let none = parse(&["--exec-allow-ports", ""]).expect("an empty list");
        assert_eq!(none.exec.allow().ports, PortRanges::default());
        let unset = parse(&[]).expect("defaults");
        assert_eq!(unset.exec.allow().ports, PortRanges::unprivileged());
    }

    #[test]
    fn custom_images_follow_allow_custom_images() {
        let allowed = parse(&["--exec-allow-custom-images"]).expect("valid flag");
        assert!(allowed.exec.allow().custom_images);
        assert!(!parse(&[]).expect("defaults").exec.allow().custom_images);
    }

    #[test]
    fn the_guest_budget_defaults_follow_the_host() {
        let host = HostResources {
            cpus: 16,
            memory_mb: 64_000,
            guests_dir_free_mb: 100_000,
        };
        let defaults = parse(&[]).expect("defaults");
        assert_eq!(
            defaults.exec.guest_budget(&host),
            GuestSize {
                cpus: 16,
                memory_mb: 51_200,
                disk_mb: 80_000
            }
        );
        let set = parse(&[
            "--exec-guest-cpus",
            "2",
            "--exec-guest-memory-mb",
            "1000",
            "--exec-guest-disk-mb",
            "4096",
        ])
        .expect("valid flags");
        assert_eq!(
            set.exec.guest_budget(&host),
            GuestSize {
                cpus: 2,
                memory_mb: 1000,
                disk_mb: 4096
            }
        );
    }

    #[test]
    fn a_device_with_two_sources_is_refused() {
        assert!(
            parse(&[
                "--exec-devices",
                r#"[{"name":"gpu","vfio":["0000:17:00.0"],"dev":"/dev/kvm"}]"#,
            ])
            .is_err()
        );
    }

    #[test]
    fn worker_supervisor_config_includes_exec_subnet_v4_and_v6_from_env() {
        let command = WorkerConfig::command();
        for (long, env) in [
            ("exec-subnet-v4", "GRADIENT_WORKER_EXEC_SUBNET_V4"),
            ("exec-subnet-v6", "GRADIENT_WORKER_EXEC_SUBNET_V6"),
        ] {
            let arg = command
                .get_arguments()
                .find(|arg| arg.get_long() == Some(long))
                .unwrap_or_else(|| panic!("--{long}"));
            assert_eq!(arg.get_env(), Some(std::ffi::OsStr::new(env)));
        }

        let config = parse(&[
            "--exec-subnet-v4",
            "10.233.0.0/16",
            "--exec-subnet-v6",
            "fd00:ec2::/64",
        ])
        .unwrap();
        let supervisor_config = config.exec.supervisor_config().unwrap();
        assert_eq!(
            supervisor_config.guest_bridge_ipv4_subnet,
            Some("10.233.0.0/16".parse().unwrap())
        );
        assert_eq!(
            supervisor_config.guest_bridge_ipv6_subnet,
            Some("fd00:ec2::/64".parse().unwrap())
        );
    }

    #[test]
    fn supervisor_config_rejects_ipv6_subnet_when_ipv4_subnet_missing() {
        let config = parse(&["--exec-subnet-v6", "fd00:ec2::/64"]).unwrap();
        assert!(config.exec.supervisor_config().is_err());
        assert!(config.exec.parse_exec_subnet_v6().is_err());
    }

    #[test]
    fn vm_mode_needs_an_image_and_a_valid_ipv4_subnet() {
        let errors = parse(&[]).unwrap().exec.configuration_errors();
        assert!(
            errors.iter().any(|e| e.contains("exec.image")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|e| e.contains("exec.subnet.v4")),
            "{errors:?}"
        );

        let errors = parse(&[
            "--exec-image",
            "/image",
            "--exec-subnet-v4",
            "10.233.0.7/16",
        ])
        .unwrap()
        .exec
        .configuration_errors();
        assert!(
            matches!(errors.as_slice(), [error] if error.contains("10.233.0.0/16")),
            "{errors:?}"
        );

        let valid = parse(&[
            "--exec-image",
            "/image",
            "--exec-subnet-v4",
            "10.233.0.0/16",
            "--exec-subnet-v6",
            "fd00:ec2::/64",
        ])
        .unwrap();
        assert_eq!(valid.exec.configuration_errors(), Vec::<String>::new());
    }

    #[test]
    fn mode_without_vm_ignores_image_and_subnets() {
        let config =
            parse(&["--exec-run-without-vm", "--exec-subnet-v6", "fd00:ec2::/64"]).unwrap();
        assert_eq!(config.exec.configuration_errors(), Vec::<String>::new());
    }

    #[test]
    fn sops_files_need_a_key_file() {
        let config = parse(&[
            "--exec-run-without-vm",
            "--exec-sops-files",
            r#"[{"path":"/a.yaml","projects":"all"}]"#,
        ])
        .unwrap();
        let errors = config.exec.configuration_errors();
        assert!(
            matches!(errors.as_slice(), [error] if error.contains("exec.sops.keyFile")),
            "{errors:?}"
        );
    }

    #[test]
    fn worker_start_check_rejects_old_subnet_variable() {
        let error = fail_on_removed_exec_subnet_env_var(Some("10.233.0.0/16".as_ref()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("`GRADIENT_WORKER_EXEC_SUBNET`"), "{error}");
        assert!(
            error.contains("`GRADIENT_WORKER_EXEC_SUBNET_V4`"),
            "{error}"
        );
        assert!(fail_on_removed_exec_subnet_env_var(None).is_ok());
    }
}
