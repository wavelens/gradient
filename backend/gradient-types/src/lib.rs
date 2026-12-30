/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod actions;

extern crate self as gradient_types;

pub mod branch_key;
pub mod checked_uploader_stated_store_path_metadata;
pub mod cli;
pub mod config;
pub mod constants;
pub mod consts;
pub mod events;
pub mod exec;
pub mod fetch_source_allowlist_and_request_validation;
pub mod flake_url;
pub mod frontend_page_urls;
pub mod git_host;
pub mod https_git_url_host;
pub mod ids;
pub mod input;
pub mod log_api;
pub mod memory_kill_retries;
pub mod nix_channel;
pub mod path_tracking;
pub mod permissions;
pub mod repository_address;
pub use gradient_api_types::Paginated;
pub use gradient_secret as secret;
pub mod triggers;
pub mod version_compare;
pub mod waiting_reason;
pub mod wildcard;

mod entity_aliases;
mod io;
mod nix_cache;
mod user_or_api_key;

pub use self::actions::{ActionConfig, ActionType, PatchGeneratorKind, PrGranularity, VerifyGate};
pub use self::cli::{
    BuildArgs, CacheArgs, CidrParseError, CreatePermission, DatabaseArgs, EmailArgs, EvalArgs,
    ExecArgs, GcArgs, GitHostSoftwareChoice, GitHubAppArgs, GitHubTokenArgs,
    GiteaOAuth2ApplicationArgs, GradientCiArgs, HttpArgs, LogArgs, MetricsArgs, NarArgs,
    NarStoreKind, NixStoreArgs, OidcArgs, OutboundConnectionArgs, PermissionsArgs, ProtoArgs,
    PullRequestsArgs, RegistrationArgs, S3Args, SbomArgs, SchedulerArgs, ScimArgs, ScoringPolicy,
    SecretsArgs, SentryArgs, ServerArgs, SshArgs, StateArgs, StorageKindArgs, TrustArgs,
    UploadArgs, in_any, parse_cidr_list,
};
pub use self::config::{
    ConfigError, EmailConfig, GitHubAppConfig, GiteaOAuthConfig, MetricsConfig, NetworkConfig,
    NixStoreConfig, OidcConfig, RuntimeConfig, S3Config, ScimConfig, StorageSettingsError,
};
pub use self::consts::*;
pub use self::entity_aliases::*;
pub use self::events::build::{BuildProgress, BuildProgressPhase};
pub use self::events::evaluation::EvaluationProgress;
pub use self::events::{Envelope, Event, EventBus, EventRx};
pub use self::flake_url::{
    NixFlakeUrl, RepositoryLocation, RepositoryUrl, check_flake_dir, is_plain_name_segment,
    make_slug, parse_owner_repo, repository_url_host_port_path, repository_url_is_allowed,
    repository_url_key, strip_git_suffix, task_name_prefix_from_url,
};
pub use self::git_host::GitHostType;
pub use self::https_git_url_host::{
    https_host_from_repository_url, normalize_bare_https_git_host, normalize_git_credential_hosts,
};
pub use self::ids::*;
pub use self::input::*;
pub use self::io::*;
pub use self::log_api::{LogChunkIndex, LogChunkMeta, LogSearchDone, LogSearchHit};
pub use self::nix_cache::*;
pub use self::triggers::{
    ChangedFilePathFilter, ConcurrencyPolicy, MissingChannelBranchError, TaskKind, TriggerConfig,
    TriggerConfigError, TriggerType,
};
pub use self::user_or_api_key::UserOrApiKey;
pub use self::waiting_reason::{EvalCapability, ExecUnmet, UnmetRequirement, WaitingReason};
pub use self::wildcard::*;
pub use gradient_secret::{SecretBytes, SecretString};

use chrono::NaiveDateTime;
use clap::Parser;
use gradient_derive::config_group;
use serde::{Deserialize, Serialize};

#[inline]
pub fn now() -> NaiveDateTime {
    chrono::Utc::now().naive_utc()
}

#[config_group(no_default)]
#[derive(Parser, Debug, Clone, Default)]
#[command(name = "Gradient", display_name = "Gradient", bin_name = "gradient-server", author = "Wavelens", version, about, long_about = None)]
pub struct Cli {
    #[command(flatten)]
    pub server: ServerArgs,
    #[command(flatten)]
    pub secrets: SecretsArgs,
    #[command(flatten)]
    pub state: StateArgs,
    #[command(flatten)]
    pub permissions: PermissionsArgs,
    #[command(flatten)]
    pub registration: RegistrationArgs,
    #[command(flatten)]
    pub sbom: SbomArgs,
    #[command(flatten)]
    pub trust: TrustArgs,
    #[command(flatten)]
    pub gradient_ci: GradientCiArgs,
    #[command(flatten)]
    pub sentry: SentryArgs,
    #[command(flatten)]
    pub pull_requests: PullRequestsArgs,
    #[command(flatten)]
    pub database: DatabaseArgs,
    #[command(flatten)]
    pub http: HttpArgs,
    #[command(flatten)]
    pub proto: ProtoArgs,
    #[command(flatten)]
    pub outbound: OutboundConnectionArgs,
    #[command(flatten)]
    pub upload: UploadArgs,
    #[command(flatten)]
    pub nar: NarArgs,
    #[command(flatten)]
    pub cache: CacheArgs,
    #[command(flatten)]
    pub gc: GcArgs,
    #[command(flatten)]
    pub eval: EvalArgs,
    #[command(flatten)]
    pub build: BuildArgs,
    #[command(flatten)]
    pub scheduler: SchedulerArgs,
    #[command(flatten)]
    pub metrics: MetricsArgs,
    #[command(flatten)]
    pub log: LogArgs,
    #[command(flatten)]
    pub oidc: OidcArgs,
    #[command(flatten)]
    pub scim: ScimArgs,
    #[command(flatten)]
    pub email: EmailArgs,
    #[command(flatten)]
    pub s3: S3Args,
    #[command(flatten)]
    pub storage: StorageKindArgs,
    #[command(flatten)]
    pub nix_store: NixStoreArgs,
    #[command(flatten)]
    pub github_app: GitHubAppArgs,
    #[command(flatten)]
    pub github: GitHubTokenArgs,
    #[command(flatten)]
    pub gitea_app: GiteaOAuth2ApplicationArgs,
    #[command(flatten)]
    pub ssh: SshArgs,
    #[command(flatten)]
    pub exec: ExecArgs,
}

impl Cli {
    pub fn parse_args_and_env_with_option_value_sources() -> (Self, Vec<cli::EffectiveConfigOption>)
    {
        use clap::{CommandFactory, FromArgMatches};

        let command = Self::command();
        let matches = command.clone().get_matches();
        let cli = Self::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
        let options = cli::collect_active_options_with_secret_values_hidden(
            &command,
            &matches,
            &Self::options(),
        );
        (cli, options)
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct BaseResponse<T> {
    pub error: bool,
    pub message: T,
}

#[derive(Deserialize, Debug, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PaginationParams {
    pub page: Option<u64>,
    pub per_page: Option<u64>,
}

impl PaginationParams {
    pub fn page(&self) -> u64 {
        self.page.unwrap_or(1).max(1)
    }
    pub fn per_page(&self) -> u64 {
        self.per_page.unwrap_or(50).clamp(1, 100)
    }
}
