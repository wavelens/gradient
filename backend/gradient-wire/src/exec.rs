/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;

use crate::codec::{Proto, impl_proto_for_shared_struct};
use crate::host_resource_project_access::WorkerResourceProjectAccess;
pub use gradient_api_types::{
    DeviceClass, DeviceRequest, DeviceRequestError, ExecOffer, GuestSize,
};

impl_proto_for_shared_struct!(DeviceRequest {
    name: String,
    count: u32
});
impl_proto_for_shared_struct!(GuestSize {
    cpus: u32,
    memory_mb: u64,
    disk_mb: u64
});
impl_proto_for_shared_struct!(DeviceClass {
    name: String,
    total: u32,
    free: u32
});
use crate::port_ranges::PortRanges;
use serde::{Deserialize as SerdeDeserialize, Serialize as SerdeSerialize};
use uuid::Uuid;

pub const EXEC_METRICS_SINCE: u16 = 68;

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct ExecMetrics {
    pub sequence: u32,
    pub window_ms: u32,
    pub cpu_avg: f32,
    pub cpu_max: f32,
    pub ram_avg_bytes: u64,
    pub ram_max_bytes: u64,
    pub ram_total_bytes: u64,
    pub disk_max_bytes: u64,
    pub disk_total_bytes: u64,
}

#[derive(
    Proto,
    SerdeSerialize,
    SerdeDeserialize,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    utoipa::ToSchema,
)]
pub struct WarmGuests {
    pub size: GuestSize,
    pub count: u32,
}

pub fn count_warm_guests(sizes: impl IntoIterator<Item = (GuestSize, u32)>) -> Vec<WarmGuests> {
    let mut counted: Vec<WarmGuests> = Vec::new();
    for (size, count) in sizes {
        let size = size.warm();
        match counted.iter_mut().find(|warm| warm.size == size) {
            Some(warm) => warm.count += count,
            None => counted.push(WarmGuests { size, count }),
        }
    }
    counted.retain(|warm| warm.count > 0);
    counted.sort_by_key(|warm| (warm.size.cpus, warm.size.memory_mb));
    counted
}

#[derive(
    Proto,
    SerdeSerialize,
    SerdeDeserialize,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    utoipa::ToSchema,
)]
pub struct ResourceAmount {
    pub total: u64,
    pub free: u64,
}

#[derive(
    Proto,
    SerdeSerialize,
    SerdeDeserialize,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    utoipa::ToSchema,
)]
pub struct GuestCapacity {
    pub cpus: ResourceAmount,
    pub memory_mb: ResourceAmount,
    pub disk_mb: ResourceAmount,
}

impl GuestCapacity {
    pub fn is_unset(&self) -> bool {
        *self == GuestCapacity::default()
    }
}

#[derive(
    Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Eq, Default, utoipa::ToSchema,
)]
pub struct ExecRequirement {
    pub architecture: String,
    pub labels: Vec<String>,
    pub devices: Vec<DeviceRequest>,
    pub mounts: Vec<String>,
    pub network: bool,
    pub ssh: bool,
    pub ports: Vec<u16>,
    pub custom_image: bool,
    #[proto(45, default)]
    #[serde(default)]
    pub secrets: Vec<String>,
    #[proto(45, default)]
    #[serde(default)]
    pub server_secrets: Vec<String>,
    #[proto(49, default)]
    #[serde(default)]
    pub nodes: u32,
    #[proto(51, default)]
    #[serde(default)]
    pub guest: GuestSize,
}

#[derive(
    Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Eq, Default, utoipa::ToSchema,
)]
pub struct ExecAllow {
    pub network: bool,
    pub ssh: bool,
    pub ports: PortRanges,
    pub nodes: u32,
    pub devices: Vec<String>,
    pub mounts: Vec<String>,
    pub custom_images: bool,
    pub timeout_secs: Option<u64>,
    pub max_silent_secs: Option<u64>,
    pub retries: u32,
}

#[derive(
    Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Eq, Default, utoipa::ToSchema,
)]
pub struct ExecDefaults {
    pub network: bool,
    pub ssh: bool,
    pub mounts: Vec<String>,
    pub max_silent_secs: Option<u64>,
}

#[derive(
    Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Eq, Default, utoipa::ToSchema,
)]
pub struct ExecInventory {
    pub labels: Vec<String>,
    pub devices: Vec<DeviceClass>,
    pub mounts: Vec<String>,
    pub secrets: Vec<String>,
    pub allow: ExecAllow,
    pub defaults: ExecDefaults,
    pub warm_guests: u32,
    #[proto(51, default)]
    #[serde(default)]
    pub guest_capacity: GuestCapacity,
    #[proto(53, default)]
    #[serde(default)]
    pub warm_guest_size: GuestSize,
    #[proto(54, default)]
    #[serde(default)]
    pub warm_guest_sizes: Vec<WarmGuests>,
    #[proto(64, default)]
    #[serde(default)]
    pub max_server_requested_warm_guests: Option<u32>,
    #[proto(66, default)]
    #[serde(default)]
    pub project_release_by_resource_name: WorkerExecInventoryResourceProjectAccess,
    #[proto(73, default)]
    #[serde(default)]
    pub pinned_exec_id: Option<Uuid>,
}

impl ExecInventory {
    pub fn accepts_exec_job(&self, exec_job: Uuid) -> bool {
        self.pinned_exec_id.is_none_or(|pinned| pinned == exec_job)
    }

    pub fn runs_in_vm(&self) -> bool {
        !self.guest_capacity.is_unset()
    }
}

#[derive(
    Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Eq, Default, utoipa::ToSchema,
)]
pub struct WorkerExecInventoryResourceProjectAccess {
    #[schema(value_type = BTreeMap<String, Object>)]
    pub released_projects_by_worker_sops_secret_name: BTreeMap<String, WorkerResourceProjectAccess>,
    #[schema(value_type = BTreeMap<String, Object>)]
    pub project_access_by_worker_mount: BTreeMap<String, WorkerResourceProjectAccess>,
    #[schema(value_type = BTreeMap<String, Object>)]
    pub released_projects_by_device_class: BTreeMap<String, WorkerResourceProjectAccess>,
}

pub fn is_resource_released_to_project(
    resource_name_to_project_access: &BTreeMap<String, WorkerResourceProjectAccess>,
    resource_name: &str,
    project: &Uuid,
) -> bool {
    resource_name_to_project_access
        .get(resource_name)
        .is_none_or(|stored_project_access| stored_project_access.contains(project))
}

impl ExecInventory {
    pub fn has_warm_guest_for(&self, job: GuestSize) -> bool {
        match self.warm_guest_sizes.is_empty() {
            true => self.warm_guests > 0 && self.warm_guest_size.warm_guest_takes(job),
            false => self
                .warm_guest_sizes
                .iter()
                .any(|warm| warm.count > 0 && warm.size.warm_guest_takes(job)),
        }
    }

    pub fn worker_sops_secret_names_released_to_project(&self, project: &Uuid) -> Vec<String> {
        self.secrets
            .iter()
            .filter(|advertised_worker_secret_name| {
                is_resource_released_to_project(
                    &self
                        .project_release_by_resource_name
                        .released_projects_by_worker_sops_secret_name,
                    advertised_worker_secret_name,
                    project,
                )
            })
            .cloned()
            .collect()
    }
}

#[derive(
    Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Eq, Default, utoipa::ToSchema,
)]
pub struct Phase {
    pub name: String,
    pub payload: Vec<u8>,
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
pub struct JobContext {
    pub job: String,
    pub attempt: String,
    pub evaluation: String,
    pub task: String,
    pub project: String,
    pub repository: String,
    pub commit: String,
    pub entry_point: String,
    pub last_phase: Option<Phase>,
    pub api_url: String,
    pub token: String,
    #[proto(47, default)]
    pub parent_job: Option<String>,
    #[proto(47, default)]
    pub project_name: String,
    #[proto(47, default)]
    pub task_name: String,
    #[proto(49, default)]
    pub master_port: Option<u16>,
    #[proto(70, default)]
    pub source_repository_commit: Option<RepositoryCommit>,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct RepositoryCommit {
    pub url: String,
    pub commit: String,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct ExecJob {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub image: Option<String>,
    pub requirement: ExecRequirement,
    pub context: JobContext,
    pub secrets: Vec<String>,
    pub keep_running: bool,
    pub timeout_secs: Option<u64>,
    pub max_silent_secs: Option<u64>,
    pub attempt: u32,
    #[proto(52, default)]
    pub keep_vm_running: bool,
    #[proto(57, default)]
    pub wait_for_terminal: bool,
}

#[derive(
    Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Eq, Default, utoipa::ToSchema,
)]
pub struct SopsFile {
    pub path: String,
    #[serde(with = "base64_bytes")]
    #[schema(value_type = String, format = Byte)]
    pub ciphertext: Vec<u8>,
}

mod base64_bytes {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(D::Error::custom)
    }
}

const MAX_SECRET_NAME: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("secret name \"{0}\": use 1 to 64 lowercase letters, digits or dashes")]
pub struct SecretNameError(pub String);

pub fn validate_secret_name(name: &str) -> Result<(), SecretNameError> {
    let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    let valid = (1..=MAX_SECRET_NAME).contains(&name.len())
        && name.bytes().all(allowed)
        && !name.starts_with('-');
    if valid {
        Ok(())
    } else {
        Err(SecretNameError(name.to_owned()))
    }
}

#[derive(
    Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Eq, Default, utoipa::ToSchema,
)]
pub struct ExecSpec {
    pub program: String,
    pub nodes: u32,
    pub labels: Vec<String>,
    pub devices: Vec<DeviceRequest>,
    pub network: Option<bool>,
    pub mounts: Option<Vec<String>>,
    pub image: Option<String>,
    pub ssh: Option<bool>,
    pub ports: Vec<u16>,
    pub env: BTreeMap<String, String>,
    pub args: Vec<String>,
    pub secrets: Vec<String>,
    pub sops: Vec<SopsFile>,
    pub keep_running: bool,
    pub timeout_secs: Option<u64>,
    pub max_silent_secs: Option<u64>,
    pub retries: u32,
    #[proto(51, default)]
    #[serde(default = "GuestSize::default_request")]
    pub guest: GuestSize,
    #[proto(52, default)]
    #[serde(default)]
    pub manual_start: bool,
    #[proto(57, default)]
    #[serde(default)]
    pub wait_for_terminal: bool,
    #[proto(69, default)]
    #[serde(default)]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecLimits {
    pub timeout_secs: Option<u64>,
    pub max_silent_secs: Option<u64>,
    pub retries: u32,
}

impl ExecSpec {
    pub fn requests_worker_customization(&self) -> bool {
        !self.devices.is_empty()
            || self
                .mounts
                .as_ref()
                .is_some_and(|mounts| !mounts.is_empty())
            || self.image.is_some()
    }

    pub fn requirement_on(&self, architecture: &str, defaults: &ExecDefaults) -> ExecRequirement {
        ExecRequirement {
            architecture: architecture.to_owned(),
            labels: self.labels.clone(),
            devices: self.devices.clone(),
            mounts: self
                .mounts
                .clone()
                .unwrap_or_else(|| defaults.mounts.clone()),
            network: self.network.unwrap_or(defaults.network) || self.nodes > 1,
            ssh: self.ssh.unwrap_or(defaults.ssh),
            ports: self.ports.clone(),
            custom_image: self.image.is_some(),
            secrets: Vec::new(),
            server_secrets: Vec::new(),
            nodes: self.nodes,
            guest: self.guest,
        }
    }

    pub fn limits_on(&self, allow: &ExecAllow, defaults: &ExecDefaults) -> ExecLimits {
        ExecLimits {
            timeout_secs: capped(self.timeout_secs, allow.timeout_secs),
            max_silent_secs: capped(
                self.max_silent_secs.or(defaults.max_silent_secs),
                allow.max_silent_secs,
            ),
            retries: self.retries.min(allow.retries),
        }
    }
}

fn capped(value: Option<u64>, cap: Option<u64>) -> Option<u64> {
    match (value, cap) {
        (Some(value), Some(cap)) => Some(value.min(cap)),
        (value, cap) => value.or(cap),
    }
}

pub const MAX_DURATION_SECONDS: u64 = 365 * 24 * 60 * 60;

pub const MAX_PHASE_PAYLOAD: usize = 65536;
const MAX_PHASE_NAME_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PhaseRefusal {
    #[error("phase name must be 1 to {MAX_PHASE_NAME_BYTES} printable characters")]
    Name,
    #[error("phase payload is {0} bytes, the limit is {MAX_PHASE_PAYLOAD}")]
    TooLarge(usize),
}

pub fn check_phase(name: &str, payload: &[u8]) -> Result<(), PhaseRefusal> {
    if name.is_empty() || name.len() > MAX_PHASE_NAME_BYTES || name.chars().any(char::is_control) {
        return Err(PhaseRefusal::Name);
    }
    if payload.len() > MAX_PHASE_PAYLOAD {
        return Err(PhaseRefusal::TooLarge(payload.len()));
    }
    Ok(())
}

pub const TREE_PATCH_OUTPUT: &str = "gradient/tree.patch";
pub const CONTINUE_OUTPUT: &str = "gradient/continue.json";
pub const MAX_CONTINUE_FILE_BYTES: usize = 65536;
pub const MAX_PULL_REQUEST_PATCH_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_OUTPUT_PATH_BYTES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OutputPathError {
    #[error("output path is empty")]
    Empty,
    #[error("output path is longer than {MAX_OUTPUT_PATH_BYTES} bytes")]
    TooLong,
    #[error("output path \"{0}\": the path must be relative")]
    Absolute(String),
    #[error("output path \"{0}\": empty, \".\" or \"..\" segments and NUL bytes are not allowed")]
    BadSegment(String),
}

pub fn check_output_path(path: &str) -> Result<(), OutputPathError> {
    if path.is_empty() {
        return Err(OutputPathError::Empty);
    }
    if path.len() > MAX_OUTPUT_PATH_BYTES {
        return Err(OutputPathError::TooLong);
    }
    if path.starts_with('/') {
        return Err(OutputPathError::Absolute(path.to_owned()));
    }
    let bad_segment = |segment: &str| matches!(segment, "" | "." | "..") || segment.contains('\0');
    if path.split('/').any(bad_segment) {
        return Err(OutputPathError::BadSegment(path.to_owned()));
    }
    Ok(())
}

pub fn exec_image_attr(attr: &str) -> String {
    format!("{attr}.passthru.gradient.image")
}

impl From<ExecInventory> for ExecOffer {
    fn from(inventory: ExecInventory) -> Self {
        Self {
            labels: inventory.labels,
            devices: inventory.devices,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phase_with_a_name_or_payload_above_the_limit_is_refused() {
        assert!(check_phase("epoch-3", &vec![0; MAX_PHASE_PAYLOAD]).is_ok());
        assert_eq!(
            check_phase("epoch-3", &vec![0; MAX_PHASE_PAYLOAD + 1])
                .unwrap_err()
                .to_string(),
            "phase payload is 65537 bytes, the limit is 65536"
        );
        for name in ["", "a\nb", &"n".repeat(MAX_PHASE_NAME_BYTES + 1)] {
            assert_eq!(check_phase(name, b""), Err(PhaseRefusal::Name), "{name:?}");
        }
    }

    #[test]
    fn warm_guests_count_per_cpu_and_memory_whatever_the_disk() {
        let size = |cpus, disk_mb| GuestSize {
            cpus,
            memory_mb: 2048,
            disk_mb,
        };
        let counted = count_warm_guests([(size(8, 0), 1), (size(2, 4096), 2), (size(2, 10), 1)]);
        assert_eq!(
            counted,
            [
                WarmGuests {
                    size: size(2, 0),
                    count: 3
                },
                WarmGuests {
                    size: size(8, 0),
                    count: 1
                },
            ]
        );
        assert!(count_warm_guests([(size(2, 0), 0)]).is_empty());
    }

    #[test]
    fn a_device_string_names_a_count_that_defaults_to_one() {
        assert_eq!(
            DeviceRequest::parse("gpu:h100:8").unwrap(),
            DeviceRequest {
                name: "gpu:h100".into(),
                count: 8
            }
        );
        assert_eq!(
            DeviceRequest::parse("kvm").unwrap(),
            DeviceRequest {
                name: "kvm".into(),
                count: 1
            }
        );
        assert_eq!(
            DeviceRequest::parse("gpu:h100").unwrap(),
            DeviceRequest {
                name: "gpu:h100".into(),
                count: 1
            }
        );
        assert!(matches!(
            DeviceRequest::parse("gpu:0"),
            Err(DeviceRequestError::ZeroCount)
        ));
        assert!(matches!(
            DeviceRequest::parse(""),
            Err(DeviceRequestError::Empty)
        ));
    }

    #[test]
    fn a_device_name_with_an_empty_part_is_refused() {
        for device in ["gpu:", "gpu::8", ":h100", "gpu::h100"] {
            assert!(
                matches!(
                    DeviceRequest::parse(device),
                    Err(DeviceRequestError::EmptyPart)
                ),
                "{device}"
            );
        }
    }

    #[test]
    fn defaults_fill_only_what_the_app_left_out() {
        let defaults = ExecDefaults {
            network: false,
            ssh: true,
            mounts: vec!["scratch".into()],
            max_silent_secs: Some(3600),
        };
        let spec = ExecSpec {
            network: Some(true),
            ..ExecSpec::default()
        };
        let req = spec.requirement_on("x86_64-linux", &defaults);
        assert!(req.network);
        assert!(req.ssh);
        assert_eq!(req.mounts, vec!["scratch".to_owned()]);
        let explicit = ExecSpec {
            mounts: Some(vec![]),
            ssh: Some(false),
            ..ExecSpec::default()
        };
        let req = explicit.requirement_on("x86_64-linux", &defaults);
        assert!(req.mounts.is_empty() && !req.ssh);
    }

    #[test]
    fn a_multi_node_requirement_asks_for_every_node_and_the_network() {
        let spec = ExecSpec {
            nodes: 2,
            ..ExecSpec::default()
        };
        let req = spec.requirement_on("x86_64-linux", &ExecDefaults::default());
        assert_eq!(req.nodes, 2);
        assert!(req.network);
        let single = ExecSpec {
            nodes: 1,
            ..ExecSpec::default()
        };
        assert!(
            !single
                .requirement_on("x86_64-linux", &ExecDefaults::default())
                .network
        );
    }

    #[test]
    fn limits_are_clamped_to_the_worker_caps() {
        let allow = ExecAllow {
            timeout_secs: Some(30 * 24 * 3600),
            max_silent_secs: Some(24 * 3600),
            retries: 5,
            ..ExecAllow::default()
        };
        let defaults = ExecDefaults {
            max_silent_secs: Some(3600),
            ..ExecDefaults::default()
        };
        let spec = ExecSpec {
            timeout_secs: Some(60 * 24 * 3600),
            retries: 9,
            ..ExecSpec::default()
        };
        assert_eq!(
            spec.limits_on(&allow, &defaults),
            ExecLimits {
                timeout_secs: Some(30 * 24 * 3600),
                max_silent_secs: Some(3600),
                retries: 5
            }
        );
        let open = ExecSpec::default();
        assert_eq!(
            open.limits_on(&ExecAllow::default(), &ExecDefaults::default()),
            ExecLimits {
                timeout_secs: None,
                max_silent_secs: None,
                retries: 0
            }
        );
    }

    #[test]
    fn secret_names_are_lowercase_letters_digits_and_dashes() {
        for ok in ["wandb-token", "hf2", "a"] {
            assert!(validate_secret_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "Wandb", "a_b", "-x", &"a".repeat(65)] {
            assert!(validate_secret_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sops_ciphertext_is_base64_in_json() {
        let file = SopsFile {
            path: "a.yaml".into(),
            ciphertext: b"abc".to_vec(),
        };
        let json = serde_json::to_value(&file).unwrap();
        assert_eq!(json["ciphertext"], "YWJj");
        assert_eq!(serde_json::from_value::<SopsFile>(json).unwrap(), file);
    }

    #[test]
    fn an_output_path_stays_inside_the_job() {
        for ok in ["model/weights.bin", "gradient/continue.json", "a.txt"] {
            assert!(check_output_path(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "a//b",
            "a/",
            "./a",
            "a\0b",
        ] {
            assert!(check_output_path(bad).is_err(), "{bad:?}");
        }
        assert!(matches!(
            check_output_path(&"a".repeat(MAX_OUTPUT_PATH_BYTES + 1)),
            Err(OutputPathError::TooLong)
        ));
    }

    #[test]
    fn an_env_map_round_trips_in_order() {
        let env = BTreeMap::from([
            ("B".to_owned(), "2".to_owned()),
            ("A".to_owned(), "1".to_owned()),
        ]);
        let back: BTreeMap<String, String> =
            crate::codec::from_bytes(crate::codec::to_bytes(&env, 0).unwrap(), 0).unwrap();
        assert_eq!(back, env);
    }
}
