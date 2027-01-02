/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::borrow::Cow;
use std::iter::Sum;
use std::ops::AddAssign;

use crate::codec::{Proto, impl_proto_for_shared_enum, impl_proto_for_shared_struct};
use crate::messages::{
    HIDE_OTHER_EVAL_STORE_PATHS_SINCE, JOB_COMPUTE_SINCE, PROTO_VERSIONS, SBOM_COLLECTION_SINCE,
};
use gradient_secret::SecretString;
use serde::{Deserialize as SerdeDeserialize, Serialize as SerdeSerialize};

pub use gradient_api_types::{BuildProduct, GradientCapabilities, HashAlgorithm};

impl_proto_for_shared_enum!(HashAlgorithm {
    Blake3,
    Sha512,
    Md5,
    Sha1,
    Sha384,
});

impl_proto_for_shared_struct!(GradientCapabilities {
    core: bool,
    federate: bool,
    eval: bool,
    build: bool,
    cache: bool,
    network: bool,
    secrets: bool,
    exec: bool,
});

pub use crate::exec::*;
pub use crate::port_ranges::*;

#[derive(Proto, Debug, Clone, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "A dispatch can send a build job and a compute job to a worker. Boxing either variant can add one heap allocation per dispatch."
)]
pub enum Job {
    Flake(Box<FlakeJob>),
    Build(BuildJob),
    #[proto(43)]
    Exec(Box<ExecJob>),
    #[proto(78)]
    Compute(ComputeJob),
}

impl Job {
    pub fn build_spec(&self) -> Option<&BuildSpec> {
        match self {
            Self::Build(job) => Some(&job.build),
            Self::Compute(job) => Some(&job.build),
            Self::Flake(_) | Self::Exec(_) => None,
        }
    }

    pub fn build_spec_mut(&mut self) -> Option<&mut BuildSpec> {
        match self {
            Self::Build(job) => Some(&mut job.build),
            Self::Compute(job) => Some(&mut job.build),
            Self::Flake(_) | Self::Exec(_) => None,
        }
    }

    pub fn worker_kind(&self) -> JobKind {
        match self {
            Self::Flake(_) => JobKind::Flake,
            Self::Build(_) | Self::Compute(_) => JobKind::Build,
            Self::Exec(_) => JobKind::Exec,
        }
    }
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum FlakeSource {
    Repository {
        url: String,
        commit: String,
        #[proto(77, default)]
        fetch_submodules: bool,
    },
    Cached {
        store_path: String,
        #[proto(59, default)]
        commit: Option<String>,
    },
}

impl FlakeSource {
    pub fn commit(&self) -> Option<&str> {
        match self {
            Self::Repository { commit, .. } => Some(commit),
            Self::Cached { commit, .. } => commit.as_deref(),
        }
    }
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct FlakeInputOverride {
    pub input_name: String,
    pub url: Option<String>,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct InputUpdateSpec {
    pub generator: String,
    pub inputs: Vec<String>,
    pub discover_only: bool,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct BumpedInputWire {
    pub name: String,
    pub old_rev: Option<String>,
    pub new_rev: String,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct FlakeInputSourceWire {
    pub name: String,
    pub repository_url: String,
    pub branch: Option<String>,
}

pub const NIX_CHANNELS_SINCE: u16 = 71;

#[derive(Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, Default, PartialEq)]
#[serde(default)]
pub struct VmKind {
    pub architectures: Vec<String>,
    pub system_features: Vec<String>,
    pub capabilities: GradientCapabilities,
    pub cores: u32,
    pub ram_mb: u64,
    pub slots: u32,
    pub exec: Option<ExecInventory>,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct WorkerListEntry {
    pub worker_id: String,
    pub display_name: String,
    pub wants_signin: bool,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum WorkerAnswer {
    Accepted { sign_in_token: Option<SecretString> },
    Refused { reason: String },
}

#[derive(Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobTotals {
    pub jobs: u32,
    pub exec_jobs: u32,
    pub core_seconds: u64,
    pub millicores: u64,
    pub ram_mb: u64,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct JobSizeTotals {
    pub architecture: String,
    pub max_job_cores: u32,
    pub job_ram_mb: u64,
    pub totals: JobTotals,
}

impl AddAssign for JobTotals {
    fn add_assign(&mut self, other: Self) {
        self.jobs = self.jobs.saturating_add(other.jobs);
        self.exec_jobs = self.exec_jobs.saturating_add(other.exec_jobs);
        self.core_seconds = self.core_seconds.saturating_add(other.core_seconds);
        self.millicores = self.millicores.saturating_add(other.millicores);
        self.ram_mb = self.ram_mb.saturating_add(other.ram_mb);
    }
}

impl Sum for JobTotals {
    fn sum<I: Iterator<Item = Self>>(totals: I) -> Self {
        totals.fold(Self::default(), |mut sum, next| {
            sum += next;
            sum
        })
    }
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct FlakeJob {
    pub steps: Vec<FlakeStep>,
    pub source: FlakeSource,
    pub wildcards: Vec<String>,
    pub timeout_secs: Option<u64>,
    pub input_overrides: Vec<FlakeInputOverride>,
    pub input_update: Option<InputUpdateSpec>,
    #[proto(48, default)]
    pub flake_dir: Option<String>,
    #[proto(57, default)]
    pub run_overrides: Option<String>,
    #[proto(61, default)]
    pub nix_evaluation_fetch_url_access: NixEvaluationFetchUrlAccess,
    #[proto(71, default)]
    pub nix_channels: Option<Vec<NixChannelInput>>,
    #[proto(78, default)]
    pub hide_other_evaluations: bool,
    #[proto(80, default)]
    pub project_id: Option<String>,
}

impl FlakeJob {
    pub fn supports_protocol(&self, version: u16) -> bool {
        self.steps
            .iter()
            .all(|step| step.min_worker_version() <= version)
            && (self.nix_channels.is_none() || version >= NIX_CHANNELS_SINCE)
            && (!self.hide_other_evaluations || version >= HIDE_OTHER_EVAL_STORE_PATHS_SINCE)
    }
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct NixChannelInput {
    pub name: String,
    pub url: String,
    pub pin: Option<NixChannelPin>,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct NixChannelPin {
    pub locked_url: String,
    pub nar_hash: String,
    pub last_modified: i64,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct NixChannelInputPinned {
    pub name: String,
    pub url: String,
    pub pin: NixChannelPin,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub enum NixEvaluationFetchUrlAccess {
    /// Scheduler messages no longer carry this variant. Those messages carry a list of remote schemes instead. The wire tag of each variant is the position of that variant. Keep this variant.
    UnrestrictedEvaluation,
    LockedInputsPlusExtraUrlPrefixes {
        extra_allowed_uri_prefixes: Vec<String>,
    },
}

impl Default for NixEvaluationFetchUrlAccess {
    fn default() -> Self {
        Self::LockedInputsPlusExtraUrlPrefixes {
            extra_allowed_uri_prefixes: Vec::new(),
        }
    }
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum FlakeStep {
    FetchFlake,
    EvaluateFlake,
    EvaluateDerivations,
    #[proto(80)]
    EvaluateDependencyDescriptions(DependencyDescriptionQuery),
}

impl FlakeStep {
    pub fn min_worker_version(&self) -> u16 {
        match self {
            Self::FetchFlake | Self::EvaluateFlake | Self::EvaluateDerivations => {
                *PROTO_VERSIONS.start()
            }
            Self::EvaluateDependencyDescriptions(_) => SBOM_COLLECTION_SINCE,
        }
    }
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct DependencyDescriptionQuery {
    pub attribute_paths: Vec<String>,
    pub packages: Vec<NixpkgsPackageQuery>,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct NixpkgsPackageQuery {
    pub system: String,
    pub names: Vec<String>,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct BuildJob {
    pub build: BuildSpec,
    pub requirement: BuildRequirement,
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
pub struct ComputeJob {
    pub build: BuildSpec,
    pub requirement: BuildRequirement,
    pub steps: Cow<'static, [ComputeStep]>,
}

impl ComputeJob {
    pub fn has_build_job_steps(&self) -> bool {
        *self.steps == *ComputeStep::BUILD_JOB
    }

    pub fn supports_protocol(&self, version: u16) -> bool {
        self.has_build_job_steps()
            || self
                .steps
                .iter()
                .all(|step| step.min_worker_version() <= version)
    }
}

impl From<BuildJob> for ComputeJob {
    fn from(job: BuildJob) -> Self {
        Self {
            build: job.build,
            requirement: job.requirement,
            steps: Cow::Borrowed(ComputeStep::BUILD_JOB),
        }
    }
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub enum ComputeStep {
    Prefetch,
    Build,
    Upload,
    HashNarOutputs(Vec<HashAlgorithm>),
    HashOutputFiles(Vec<HashAlgorithm>),
    #[proto(80)]
    ReadOutputFiles(Vec<String>),
}

impl ComputeStep {
    pub const BUILD_JOB: &'static [Self] = &[Self::Prefetch, Self::Build, Self::Upload];

    pub fn min_worker_version(&self) -> u16 {
        match self {
            Self::Prefetch | Self::Build | Self::Upload => JOB_COMPUTE_SINCE,
            Self::HashNarOutputs(_) | Self::HashOutputFiles(_) | Self::ReadOutputFiles(_) => {
                SBOM_COLLECTION_SINCE
            }
        }
    }
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct HashValue {
    pub algorithm: HashAlgorithm,
    pub hex: String,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct FileHash {
    pub path: String,
    pub hashes: Vec<HashValue>,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct OutputPathHashes {
    pub store_path: String,
    pub nar_hash: String,
    pub nar: Vec<HashValue>,
    pub files: Vec<FileHash>,
    pub complete_file_algorithms: Vec<HashAlgorithm>,
    pub skipped_non_utf8_files: u32,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct OutputFile {
    pub path: String,
    pub size: u64,
    pub executable: bool,
    pub archive: bool,
    pub structured: bool,
    pub static_library: bool,
    pub static_binary: bool,
    pub compiled_program: bool,
    pub windows_program: bool,
    pub python_packaged: bool,
    pub compiler: Option<String>,
    pub interpreter: Option<String>,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct LockOrLicenseFile {
    pub path: String,
    pub text: Vec<u8>,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct OutputFileReport {
    pub store_path: String,
    pub nar_hash: String,
    pub files: Vec<OutputFile>,
    pub texts: Vec<LockOrLicenseFile>,
    pub skipped: Vec<String>,
    pub read_stopped_at_size_limit: bool,
    pub linked_store_paths: Vec<String>,
    pub complete_patterns: Vec<String>,
    /// First 8 bytes of the SHA-256 of each regular file, sorted, without duplicates.
    pub short_file_hashes: Vec<u8>,
    pub read_result: Option<StorePathReadResult>,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct StorePathReadResult {
    pub has_regular_files: bool,
    pub may_contain_windows_program: bool,
    pub has_unopened_package_files: bool,
    pub ecosystems: Option<Vec<String>>,
    pub extra_source_ecosystems: Option<Vec<String>>,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub enum StepResult {
    OutputHashes(Vec<OutputPathHashes>),
    #[proto(80)]
    OutputFiles(Vec<OutputFileReport>),
}

impl StepResult {
    pub fn iter_store_paths_mut(&mut self) -> Vec<&mut String> {
        match self {
            Self::OutputHashes(outputs) => outputs
                .iter_mut()
                .map(|output| &mut output.store_path)
                .collect(),
            Self::OutputFiles(reports) => reports
                .iter_mut()
                .map(|report| &mut report.store_path)
                .collect(),
        }
    }
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildRequirement {
    pub architecture: String,
    pub required_features: Vec<String>,
}

#[derive(Proto, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BuildSpecKind {
    #[default]
    Build,
    Substitute,
    Download,
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
pub struct BuildSpec {
    pub build_id: String,
    pub drv_path: String,
    pub kind: BuildSpecKind,
    pub is_fixed_output: bool,
    pub outputs: Vec<DerivationOutput>,
    pub timeout_secs: Option<u64>,
    pub max_silent_secs: Option<u64>,
    pub build_cores: Option<u32>,
    pub input_realisations: Vec<Realisation>,
    #[proto(75, default)]
    pub drv_bytes: Option<Vec<u8>>,
    #[proto(75, default)]
    pub missing_input_paths: Vec<CachedPath>,
    #[proto(75, default)]
    pub missing_drv_files: Vec<InlineDrvFile>,
    #[proto(80, default)]
    pub compile_cache: Option<CompileCache>,
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
pub struct CompileCache {
    pub read_folder_names: Vec<String>,
    pub save_folder: Option<String>,
    pub incremental: bool,
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
pub struct InlineDrvFile {
    pub path: String,
    pub drv_bytes: Vec<u8>,
}

#[derive(Proto, Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalMessageLevel {
    Error,
    Warning,
    Notice,
}

pub const ATTR_EVAL_SOURCE_PREFIX: &str = "nix-eval:";

pub fn attr_eval_source(attr: &str) -> String {
    format!("{ATTR_EVAL_SOURCE_PREFIX}{attr}")
}

pub fn attr_of_eval_source(source: &str) -> Option<&str> {
    source.strip_prefix(ATTR_EVAL_SOURCE_PREFIX)
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum JobUpdateKind {
    Fetching,
    FetchResult {
        flake_source: Option<String>,
        #[proto(71, default)]
        flake_generated: bool,
        #[proto(71, default)]
        nix_channel_pins: Vec<NixChannelInputPinned>,
    },
    EvaluatingFlake,
    EvaluatingDerivations,
    EvalResult {
        derivations: Vec<DiscoveredDerivation>,
        warnings: Vec<String>,
        errors: Vec<String>,
    },
    Building {
        build_id: String,
    },
    BuildOutput {
        build_id: String,
        outputs: Vec<BuildOutput>,
        metrics: Option<BuildMetrics>,
        substituted: bool,
        #[proto(80, default)]
        used_compile_cache: bool,
    },
    Compressing,
    EvalStats(EvalStatsReport),
    InputUpdateResult {
        candidate_lock: String,
        bumped: Vec<BumpedInputWire>,
    },
    InputUpdateExpansion {
        matched: Vec<String>,
    },
    Stage(BuildStage),
    #[proto(43)]
    ProgramStarted,
    #[proto(52)]
    AbortRequested,
    #[proto(52)]
    ProgramExited {
        code: i32,
    },
    #[proto(56)]
    InputSources {
        sources: Vec<FlakeInputSourceWire>,
    },
    #[proto(78)]
    StepResult(StepResult),
    #[proto(80)]
    SbomEvalReport(Vec<DerivationMetaReport>),
    #[proto(80)]
    EarlyBuildFailed,
    #[proto(80)]
    EarlyBuildOutput {
        outputs: Vec<BuildOutput>,
        metrics: Option<BuildMetrics>,
        inputs: Vec<WorkerBuildInput>,
    },
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct WorkerBuildInput {
    pub store_path: String,
    pub nar_hash: String,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct DerivationMetaReport {
    pub drv_path: String,
    pub license_json: Option<String>,
    pub homepage: Option<String>,
    pub source_urls: Vec<String>,
    pub cpe: Option<String>,
    pub purls: Vec<String>,
    pub pname: Option<String>,
    pub src_path: Option<String>,
    pub nixpkgs_source_store_path: Option<String>,
}

impl JobUpdateKind {
    /// Statistics stay out because a resend can make the server count twice.
    pub fn needs_acknowledgement(&self) -> bool {
        matches!(
            self,
            Self::Fetching
                | Self::FetchResult { .. }
                | Self::EvaluatingFlake
                | Self::EvaluatingDerivations
                | Self::EvalResult { .. }
                | Self::SbomEvalReport(_)
                | Self::InputUpdateResult { .. }
                | Self::InputUpdateExpansion { .. }
                | Self::InputSources { .. }
        )
    }

    pub fn variant_name(&self) -> &'static str {
        match self {
            Self::Fetching => "Fetching",
            Self::FetchResult { .. } => "FetchResult",
            Self::EvaluatingFlake => "EvaluatingFlake",
            Self::EvaluatingDerivations => "EvaluatingDerivations",
            Self::EvalResult { .. } => "EvalResult",
            Self::Building { .. } => "Building",
            Self::BuildOutput { .. } => "BuildOutput",
            Self::Compressing => "Compressing",
            Self::EvalStats(_) => "EvalStats",
            Self::InputUpdateResult { .. } => "InputUpdateResult",
            Self::InputUpdateExpansion { .. } => "InputUpdateExpansion",
            Self::Stage(_) => "Stage",
            Self::ProgramStarted => "ProgramStarted",
            Self::AbortRequested => "AbortRequested",
            Self::ProgramExited { .. } => "ProgramExited",
            Self::InputSources { .. } => "InputSources",
            Self::StepResult(_) => "StepResult",
            Self::SbomEvalReport(_) => "SbomEvalReport",
            Self::EarlyBuildFailed => "EarlyBuildFailed",
            Self::EarlyBuildOutput { .. } => "EarlyBuildOutput",
        }
    }
}

#[derive(Proto, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuildStage {
    Prefetch,
    Build,
    Upload,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct CacheInfo {
    pub file_size: u64,
    pub nar_size: u64,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum EvalCachePullOutcome {
    Miss,
    #[proto(removed(38))]
    Presigned {
        url: UrlWithSecretQuery,
    },
    #[proto(removed(38))]
    Inline {
        total_bytes: u64,
        stream_token: String,
    },
    Segments {
        keys: Vec<String>,
        fetch: Vec<SegmentFetch>,
        stream_token: Option<String>,
    },
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct SegmentFetch {
    pub key: String,
    pub source: SegmentSource,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum SegmentSource {
    Presigned { url: UrlWithSecretQuery },
    Inline { size_bytes: u64 },
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
pub struct EvalShardSpec {
    pub pattern: String,
    pub set: Vec<String>,
    pub children: Option<Vec<String>>,
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
pub struct EvalShard {
    pub id: String,
    pub pattern: String,
    pub children: Option<Vec<String>>,
    pub drv_paths: Vec<String>,
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
pub struct FinishedShard {
    pub id: String,
    pub deferred: Vec<EvalShardSpec>,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum EvalShardOutcome {
    Wait {
        retry_after_ms: u32,
    },
    Source {
        store_path: String,
        fingerprint: String,
    },
    Plan,
    Shard(EvalShard),
    Finished,
}

#[derive(Proto, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueryMode {
    #[default]
    Normal,
    Pull,
    Push,
}

/// The query string of a presigned URL can grant access to the object until expiry of the URL. The Debug output is the URL without the query, user information and fragment. This type has no Display. The wire encoding is the same as for String, so peers on older versions can read this field unchanged.
#[derive(Clone, PartialEq, Eq)]
pub struct UrlWithSecretQuery(String);

impl UrlWithSecretQuery {
    pub fn as_full_url_with_access_credential_query(&self) -> &str {
        &self.0
    }
}

impl From<String> for UrlWithSecretQuery {
    fn from(url: String) -> Self {
        Self(url)
    }
}

impl From<&str> for UrlWithSecretQuery {
    fn from(url: &str) -> Self {
        Self(url.to_owned())
    }
}

impl std::fmt::Debug for UrlWithSecretQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("UrlWithSecretQuery")
            .field(&gradient_util::http_base_url::presigned_url_without_signature_credential_user_info_and_fragment_for_error_and_log_messages_or_placeholder(&self.0))
            .finish()
    }
}

impl Proto for UrlWithSecretQuery {
    fn encode(
        &self,
        version: u16,
        out: &mut crate::codec::bytes::BytesMut,
    ) -> Result<(), crate::codec::EncodeError> {
        self.0.encode(version, out)
    }

    fn decode(
        input: &mut crate::codec::MessageInput,
        version: u16,
    ) -> Result<Self, crate::codec::DecodeError> {
        String::decode(input, version).map(Self)
    }

    fn describe(version: u16, out: &mut String) {
        String::describe(version, out);
    }
}

#[derive(Proto, Clone, PartialEq)]
pub struct PresignedMultipart {
    pub upload_id: String,
    pub part_size: u64,
    pub part_urls: Vec<UrlWithSecretQuery>,
}

impl std::fmt::Debug for PresignedMultipart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresignedMultipart")
            .field("upload_id", &self.upload_id)
            .field("part_size", &self.part_size)
            .field(
                "part_urls",
                &format_args!("{} presigned URLs", self.part_urls.len()),
            )
            .finish()
    }
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct CompletedMultipart {
    pub upload_id: String,
    pub etags: Vec<String>,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum UploadObject {
    Nar {
        store_path: String,
    },
    #[proto(removed(38))]
    EvalCache {
        fingerprint: String,
    },
    EvalCacheSegment {
        fingerprint: String,
    },
    #[proto(47)]
    ExecOutput {
        job: String,
        path: String,
    },
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum GrantTarget {
    Skip,
    Passthrough { resume_offset: u64 },
    Put { url: UrlWithSecretQuery },
    Multipart(PresignedMultipart),
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct NarUploadMetadata {
    pub file_hash: String,
    pub file_size: u64,
    pub nar_size: u64,
    pub nar_hash: String,
    pub references: Vec<String>,
    pub deriver: Option<String>,
    pub ca: Option<String>,
    pub multipart: Option<CompletedMultipart>,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum UploadMetadata {
    Nar(Box<NarUploadMetadata>),
    EvalCache {
        size_bytes: u64,
    },
    #[proto(47)]
    ExecOutput {
        size_bytes: u64,
    },
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum UploadOutcome {
    Ok,
    Retry {
        reason: String,
    },
    Rejected {
        reason: String,
    },
    #[proto(74, fallback = Rejected)]
    CacheFull {
        reason: String,
    },
    #[proto(80, fallback = Retry)]
    EarlyUploadLimitReached {
        reason: String,
    },
}

#[derive(Proto, Debug, Clone, Default, PartialEq)]
pub struct CachedPath {
    pub path: String,
    pub cached: bool,
    pub file_size: Option<u64>,
    pub nar_size: Option<u64>,
    pub url: Option<UrlWithSecretQuery>,
    pub nar_hash: Option<String>,
    pub file_hash: Option<String>,
    pub references: Option<Vec<String>>,
    pub signatures: Option<Vec<String>>,
    pub deriver: Option<String>,
    pub ca: Option<String>,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct CompressedNar {
    pub store_path: String,
    pub data: bytes::Bytes,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct UploadedNar {
    pub store_path: String,
    pub data: bytes::Bytes,
    pub metadata: NarUploadMetadata,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct RequiredPath {
    pub path: String,
    pub cache_info: Option<CacheInfo>,
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
pub struct DiscoveredDerivation {
    pub attr: String,
    pub drv_path: String,
    pub outputs: Vec<DerivationOutput>,
    pub dependencies: Vec<String>,
    pub input_sources: Vec<String>,
    pub architecture: String,
    pub required_features: Vec<String>,
    pub timeout_secs: Option<u64>,
    pub max_silent_secs: Option<u64>,
    pub prefer_local_build: bool,
    pub is_fixed_output: bool,
    pub allow_substitutes: bool,
    pub pname: Option<String>,
    pub ifd: bool,
    pub licenses: Vec<License>,
    #[proto(43, default)]
    pub exec: Option<ExecSpec>,
    #[proto(50, default)]
    pub dependency_outputs: Vec<Vec<String>>,
    #[proto(75, default)]
    pub drv_bytes: Option<Vec<u8>>,
    #[proto(80, default)]
    pub already_stored: bool,
}

#[derive(Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum License {
    Spdx { id: String },
    Name { name: String },
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub enum ImportOutcome {
    Completed {
        realisations: Vec<Realisation>,
    },
    Failed {
        drv_path: String,
        build_id: String,
        status: String,
    },
    Unknown {
        drv_path: String,
    },
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct Realisation {
    pub drv_path: String,
    pub output: String,
    pub path: String,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub enum InputOutcome {
    Fetched { response: String },
    Failed { message: String },
    Unplaced { message: String },
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct DerivationOutput {
    pub name: String,
    pub path: String,
}

impl_proto_for_shared_struct!(BuildProduct {
    file_type: String,
    subtype: String,
    name: String,
    path: String,
    size: Option<u64>
});

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct BuildOutput {
    pub name: String,
    pub store_path: String,
    pub hash: String,
    pub nar_size: Option<i64>,
    pub nar_hash: Option<String>,
    pub products: Vec<BuildProduct>,
}

#[derive(Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ResourceUsageSegment {
    pub duration_ms: u64,
    pub avg_millicores: u32,
    pub peak_ram_mb: u64,
}

#[derive(Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildUsageSample {
    pub job_id: String,
    pub current_ram_mb: u64,
    pub peak_ram_mb: u64,
    pub recent_cpu_millicores: u32,
}

#[derive(Proto, Debug, Clone, Copy, PartialEq, Eq, Default, SerdeSerialize, SerdeDeserialize)]
pub struct WorkerDiskSpace {
    pub nix_store_free_mb: u64,
    pub base_dir_free_mb: u64,
    pub nearly_full: bool,
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
pub struct BuildMetrics {
    pub peak_ram_mb: Option<u64>,
    pub cpu_time_ms: Option<u64>,
    pub avg_cpu_pct: Option<f32>,
    pub disk_read_bytes: Option<u64>,
    pub disk_write_bytes: Option<u64>,
    pub oom_killed: bool,
    pub build_time_ms: Option<u64>,
    pub concurrent_builds: Option<u32>,
    pub build_cores: Option<u32>,
    pub cpu_core_score: Option<u32>,
    #[proto(76, default)]
    pub usage_phases: Vec<ResourceUsageSegment>,
}

#[derive(Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Default)]
pub struct EvalAttrCost {
    pub attr: String,
    pub thunks: u64,
    pub fn_calls: u64,
    pub eval_ms: u64,
    pub alloc_bytes: u64,
}

#[derive(Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Default)]
pub struct FlakeOutputNode {
    pub path: String,
    pub parent: Option<String>,
    pub name: String,
    pub kind: String,
    pub is_derivation: bool,
    pub drv_path: Option<String>,
}

#[derive(Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Default)]
pub struct EvalStatsReport {
    pub total_thunks: u64,
    pub fn_calls: u64,
    pub primop_calls: u64,
    pub lookups: u64,
    pub alloc_bytes: u64,
    pub peak_heap_mb: u64,
    pub peak_rss_mb: u64,
    pub total_eval_ms: u64,
    pub worker_id: String,
    pub per_entry_point: Vec<EvalAttrCost>,
    pub flake_nodes: Vec<FlakeOutputNode>,
    pub sets: Vec<EvalSetCost>,
    pub subtrees: Vec<EvalSubtreeCost>,
}

#[derive(Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Default)]
pub struct EvalSetCost {
    pub path: Vec<String>,
    pub startup_ms: Option<u64>,
    pub peak_rss_mb: u64,
}

#[derive(Proto, SerdeSerialize, SerdeDeserialize, Debug, Clone, PartialEq, Default)]
pub struct EvalSubtreeCost {
    pub path: Vec<String>,
    pub attrs: u64,
    pub eval_ms: u64,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum EvalProgress {
    Fetching { inputs: Vec<InputFetch> },
    Evaluating { thunks: u64 },
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct InputFetch {
    pub name: String,
    pub state: InputFetchState,
    pub downloaded_bytes: u64,
    pub expected_bytes: u64,
}

#[derive(Proto, Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFetchState {
    Queued,
    Fetching,
    Done,
    Failed,
}

#[derive(Proto, Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildProgressPhase {
    Download,
    Prefetch,
    Upload,
}

#[derive(Proto, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobPhase {
    #[default]
    Fetch,
    PushInputs,
    EvalFlake,
    EvalDerivations,
    EvalCachePull,
    EvalCachePush,
    KnownDerivationsWait,
    DrvClosurePush,
    Prefetch,
    SubstituteFetch,
    Download,
    Build,
    Compress,
    NarPush,
    CacheQueryWait,
    NarFetch,
    NarImport,
    UploadWait,
    #[proto(75)]
    LastInputCommitWait,
    #[proto(80, fallback = NarFetch)]
    CommitDownload,
    #[proto(80, fallback = NarImport)]
    WriteSourcePath,
    #[proto(80, fallback = Prefetch)]
    LoadFlakeInputs,
    #[proto(80, fallback = Compress)]
    NarCompress,
    #[proto(80, fallback = NarPush)]
    SendingNarBytes,
    #[proto(80, fallback = UploadWait)]
    NarStoreWait,
}

impl JobPhase {
    pub const ALL: [Self; 25] = [
        Self::Fetch,
        Self::PushInputs,
        Self::EvalFlake,
        Self::EvalDerivations,
        Self::EvalCachePull,
        Self::EvalCachePush,
        Self::KnownDerivationsWait,
        Self::DrvClosurePush,
        Self::Prefetch,
        Self::SubstituteFetch,
        Self::Download,
        Self::Build,
        Self::Compress,
        Self::NarPush,
        Self::CacheQueryWait,
        Self::NarFetch,
        Self::NarImport,
        Self::UploadWait,
        Self::LastInputCommitWait,
        Self::CommitDownload,
        Self::WriteSourcePath,
        Self::LoadFlakeInputs,
        Self::NarCompress,
        Self::SendingNarBytes,
        Self::NarStoreWait,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::PushInputs => "push_inputs",
            Self::EvalFlake => "eval_flake",
            Self::EvalDerivations => "eval_derivations",
            Self::EvalCachePull => "eval_cache_pull",
            Self::EvalCachePush => "eval_cache_push",
            Self::KnownDerivationsWait => "known_derivations_wait",
            Self::DrvClosurePush => "drv_closure_push",
            Self::Prefetch => "prefetch",
            Self::SubstituteFetch => "substitute_fetch",
            Self::Download => "download",
            Self::Build => "build",
            Self::Compress => "compress",
            Self::NarPush => "nar_push",
            Self::CacheQueryWait => "cache_query_wait",
            Self::NarFetch => "nar_fetch",
            Self::NarImport => "nar_import",
            Self::UploadWait => "upload_wait",
            Self::LastInputCommitWait => "last_input_commit_wait",
            Self::CommitDownload => "commit_download",
            Self::WriteSourcePath => "write_source_path",
            Self::LoadFlakeInputs => "load_flake_inputs",
            Self::NarCompress => "nar_compress",
            Self::SendingNarBytes => "sending_nar_bytes",
            Self::NarStoreWait => "nar_store_wait",
        }
    }

    /// The discriminant is written out to keep a reordering from re-labelling historical rows.
    /// Value 9 is retired (`substitute_passthrough`) and must stay unused. [`Self::name_of`] is
    /// still naming it for historical spans.
    pub const fn as_i16(self) -> i16 {
        match self {
            Self::Fetch => 0,
            Self::PushInputs => 1,
            Self::EvalFlake => 2,
            Self::EvalDerivations => 3,
            Self::EvalCachePull => 4,
            Self::EvalCachePush => 5,
            Self::KnownDerivationsWait => 6,
            Self::DrvClosurePush => 7,
            Self::Prefetch => 8,
            Self::Build => 10,
            Self::Compress => 11,
            Self::NarPush => 12,
            Self::CacheQueryWait => 13,
            Self::SubstituteFetch => 14,
            Self::Download => 15,
            Self::NarFetch => 16,
            Self::NarImport => 17,
            Self::UploadWait => 18,
            Self::LastInputCommitWait => 19,
            Self::CommitDownload => 20,
            Self::WriteSourcePath => 21,
            Self::LoadFlakeInputs => 22,
            Self::NarCompress => 23,
            Self::SendingNarBytes => 24,
            Self::NarStoreWait => 25,
        }
    }

    pub const fn from_i16(v: i16) -> Option<Self> {
        Some(match v {
            0 => Self::Fetch,
            1 => Self::PushInputs,
            2 => Self::EvalFlake,
            3 => Self::EvalDerivations,
            4 => Self::EvalCachePull,
            5 => Self::EvalCachePush,
            6 => Self::KnownDerivationsWait,
            7 => Self::DrvClosurePush,
            8 => Self::Prefetch,
            10 => Self::Build,
            11 => Self::Compress,
            12 => Self::NarPush,
            13 => Self::CacheQueryWait,
            14 => Self::SubstituteFetch,
            15 => Self::Download,
            16 => Self::NarFetch,
            17 => Self::NarImport,
            18 => Self::UploadWait,
            19 => Self::LastInputCommitWait,
            20 => Self::CommitDownload,
            21 => Self::WriteSourcePath,
            22 => Self::LoadFlakeInputs,
            23 => Self::NarCompress,
            24 => Self::SendingNarBytes,
            25 => Self::NarStoreWait,
            _ => return None,
        })
    }

    pub fn name_of(v: i16) -> std::borrow::Cow<'static, str> {
        match (Self::from_i16(v), v) {
            (Some(phase), _) => phase.as_str().into(),
            (None, 9) => "substitute_passthrough".into(),
            (None, _) => format!("unknown_{v}").into(),
        }
    }
}

#[derive(Proto, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JobPhaseSpan {
    pub phase: JobPhase,
    pub start_ms: u64,
    pub end_ms: u64,
    pub parent: Option<u32>,
    pub paths: u32,
    pub bytes: u64,
}

#[derive(Proto, Debug, Clone, PartialEq)]
pub enum CredentialKind {
    #[proto(45)]
    JobSecret { job_id: String, name: String },
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct HttpsGitCredential {
    pub host: String,
    pub username: String,
    pub password: gradient_secret::SecretString,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Default)]
pub struct CredentialScope {
    pub hosts: Vec<String>,
    pub repositories: Vec<String>,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct GitServerSshHostKey {
    pub host: String,
    pub port: u16,
    pub public_key: String,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub enum GitSshHostKeyObservation {
    UnknownHostKeyAcceptedForSaving {
        key: GitServerSshHostKey,
    },
    HostKeyMismatchConnectionRefused {
        host: String,
        port: u16,
        #[proto(72, default)]
        server_key_fingerprint: String,
    },
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub enum WorkerReportAssignment {
    Job { job_id: String },
    Fetch { fetch_id: String },
}

#[derive(Proto, Debug, Clone, PartialEq, Eq, Hash)]
pub enum JobKind {
    Flake,
    Build,
    #[proto(43)]
    Exec,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub enum GuestChannelKind {
    Shell { pty: bool, attach: bool },
    Forward { port: u16 },
    Console,
}

#[derive(Proto, Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmStateKind {
    Warm,
    Running,
    Stopped,
}

pub type AssignmentId = String;

#[derive(Proto, Debug, Clone, PartialEq)]
pub struct RunningAssignment {
    pub assignment_id: AssignmentId,
    pub kind: JobKind,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct ClusterAddress {
    pub role: String,
    pub index: u32,
}

pub const SPLIT_PRIMARY_ROLE: &str = "split-evaluation-primary";
pub const SPLIT_COMPANION_ROLE: &str = "split-evaluation-companion";

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct ClusterMembership {
    pub attempt: String,
    pub role: String,
    pub index: u32,
    pub hold_secs: u32,
}

#[derive(Proto, Debug, Clone, PartialEq, Eq)]
pub struct ClusterPeer {
    pub role: String,
    pub index: u32,
    pub worker: String,
    pub zone: Option<String>,
    pub endpoint: Option<String>,
}

#[derive(Proto, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BuildFailureKind {
    /// This default is retrying a wire-decode glitch within the bounded attempt budget. A glitch
    /// must not poison the build-once shared build. Unclassified worker errors map to `Permanent`
    /// explicitly in `wire_failure`.
    #[default]
    Transient,
    Permanent,
    Timeout,
    SubstituteUnavailable,
    InputsUnavailable,
    CorruptEvalCache,
    Aborted,
    Canceled,
    #[proto(43)]
    GuestBoot,
    #[proto(74, fallback = Transient)]
    CacheFull,
}

#[cfg(test)]
mod tests {
    use super::{
        CachedPath, EvalCachePullOutcome, GrantTarget, JobPhase, PresignedMultipart, SegmentFetch,
        SegmentSource, VmKind,
    };

    #[test]
    fn debug_output_does_not_contain_presigned_s3_url_credentials() {
        let url = "https://s3.example.com/bucket/nar-uploads/obj?X-Amz-Credential=secret-key&X-Amz-Signature=secret-signature";
        let cached = CachedPath {
            path: "/nix/store/aaaa-pkg".to_owned(),
            cached: true,
            url: Some(url.into()),
            ..CachedPath::default()
        };
        let printed = [
            format!("{:?}", GrantTarget::Put { url: url.into() }),
            format!(
                "{:?}",
                GrantTarget::Multipart(PresignedMultipart {
                    upload_id: "upload".to_owned(),
                    part_size: 64 << 20,
                    part_urls: vec![url.into(), format!("{url}&partNumber=2").into()],
                })
            ),
            format!(
                "{:?}",
                SegmentFetch {
                    key: "segment".to_owned(),
                    source: SegmentSource::Presigned { url: url.into() },
                }
            ),
            format!("{:?}", EvalCachePullOutcome::Presigned { url: url.into() }),
            format!("{cached:?}"),
            format!("{:?}", cached.as_info()),
        ];
        for printed in printed {
            for secret in [
                "X-Amz-Credential",
                "X-Amz-Signature",
                "secret-key",
                "secret-signature",
            ] {
                assert!(!printed.contains(secret), "{printed}");
            }
        }
    }

    #[test]
    fn every_stored_phase_discriminant_is_listed() {
        for v in 0..=i16::from(u8::MAX) {
            let listed = JobPhase::ALL.iter().any(|p| p.as_i16() == v);
            assert_eq!(JobPhase::from_i16(v).is_some(), listed, "discriminant {v}");
        }
        for phase in JobPhase::ALL {
            assert_eq!(JobPhase::from_i16(phase.as_i16()), Some(phase));
        }
    }

    #[test]
    fn a_stored_vm_kind_without_the_newer_fields_is_read() {
        let stored = r#"{"architectures":["x86_64-linux"],"slots":2,"removed_field":1}"#;

        let kind: VmKind = serde_json::from_str(stored).expect("the VM kind is read");

        assert_eq!(
            kind,
            VmKind {
                architectures: vec!["x86_64-linux".into()],
                slots: 2,
                ..VmKind::default()
            }
        );
    }
}
