/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::validation::ValidationError;
use gradient_api_types::{ProductRequest, TextLockReadSettings};
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_entity::proxy_added_workers::DEFAULT_MAX_ADDED_WORKERS;
use gradient_git_host::repository_fit::GitHostConnectionAddress;
use gradient_types::actions::is_matrix_room_id;
use gradient_types::git_host::{
    AutoAddedTaskDefaults, AutoAddedTaskDefaultsCheckError, GitHostConnectionCapabilities,
    base_url_of_git_host_type_and_base_url, check_auto_added_task_defaults,
};
use gradient_types::triggers::{ConcurrencyPolicy, TaskKind, TriggerType};
use gradient_types::{
    DEFAULT_TASK_WILDCARD, GitHostType, NIXOS_CACHE_NAME, NIXOS_CACHE_PUBLIC_KEY, NIXOS_CACHE_URL,
    PatchGeneratorKind, PrGranularity, SkipPathRules, VerifyGate,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::str::FromStr;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateUser {
    pub username: String,
    pub name: String,
    pub email: String,
    #[serde(default)]
    pub existing_account_id: Option<String>,
    #[serde(default)]
    pub password_file: Option<String>,
    #[serde(default = "default_true")]
    pub email_verified: bool,
    #[serde(default)]
    pub superuser: bool,
    #[serde(default)]
    pub sign_in_identities: Vec<ExternalIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExternalIdentity {
    pub issuer: String,
    pub subject: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateProject {
    pub name: String,
    pub display_name: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    pub private_key_file: String,
    #[serde(default)]
    pub secret_files: BTreeMap<String, String>,
    #[serde(default)]
    pub git_https_credentials: Vec<StateHostLoginEntry>,
    #[serde(default)]
    pub git_credential_hosts: Option<Vec<String>>,
    pub public: bool,
    #[serde(default)]
    pub hide_build_requests: bool,
    #[serde(default)]
    pub allow_exec_in_build_requests: bool,
    #[serde(default)]
    pub enable_nix_channels: bool,
    #[serde(default)]
    pub nix_channels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub task_repositories: Vec<StateTaskRepoEntry>,
    pub created_by: String,
    #[serde(default)]
    pub members: Option<Vec<StateProjectMemberEntry>>,
    #[serde(default)]
    pub teams: Vec<StateProjectTeam>,
    #[serde(default)]
    pub owner_team: Option<String>,
    #[serde(default)]
    pub sbom: SbomConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateTaskRepoEntry {
    pub repository: String,
    #[serde(default)]
    pub git_host_connection: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateHostLoginEntry {
    pub host: String,
    pub username: String,
    pub password_file: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateProjectMemberEntry {
    pub user: String,
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateTask {
    pub name: String,
    pub project: String,
    pub display_name: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    pub repository: String,
    #[serde(default = "default_wildcard")]
    pub wildcard: Vec<String>,
    #[serde(default = "default_true")]
    pub active: bool,
    pub created_by: String,
    #[serde(default = "default_keep_evaluations")]
    pub keep_evaluations: i32,
    /// `None` keeps the existing triggers. `Some([])` is an error, with at least a trigger per task.
    #[serde(default)]
    pub triggers: Option<Vec<StateTrigger>>,
    #[serde(default)]
    pub concurrency: ConcurrencyPolicy,
    #[serde(default)]
    pub wait_for_workers: bool,
    #[serde(default = "default_true")]
    pub retry_failed_builds: bool,
    #[serde(default = "default_true")]
    pub sign_outputs: bool,
    #[serde(default)]
    pub multi_node_evaluation: bool,
    #[serde(default)]
    pub exec_enabled: bool,
    #[serde(default)]
    pub only_evaluate: bool,
    #[serde(default)]
    pub restrict_evaluation_fetches: bool,
    #[serde(default)]
    pub extra_allowed_uri_prefixes: Vec<String>,
    #[serde(default)]
    pub auto_learn_wildcards: Vec<String>,
    #[serde(default)]
    pub enable_compile_cache: bool,
    #[serde(default)]
    pub skip_path_rules: SkipPathRules,
    #[serde(default)]
    pub flake_input_overrides: HashMap<String, StateFlakeInputOverride>,
    #[serde(default)]
    pub actions: Vec<StateAction>,
    #[serde(default)]
    pub git_host_connection: Option<String>,
    #[serde(default)]
    pub report_status: bool,
    #[serde(default)]
    pub kind: TaskKind,
    #[serde(default)]
    pub channel_branch: Option<String>,
    #[serde(default)]
    pub products: Vec<ProductConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SbomConfig {
    #[serde(default)]
    pub manufacturer: Option<ManufacturerConfig>,
    #[serde(default)]
    pub custom_licenses: Vec<CustomLicenseConfig>,
    #[serde(default)]
    pub lock_file_parsers: Vec<LockFileReaderConfig>,
    #[serde(default)]
    pub file_patterns: Vec<FilePatternConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManufacturerConfig {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub contact: String,
    #[serde(default)]
    pub security_contact: Option<String>,
    #[serde(default)]
    pub report_encryption_key: Option<String>,
    #[serde(default)]
    pub signing_cache: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomLicenseConfig {
    pub license_ref: String,
    pub name: String,
    pub text_file: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockFileReaderConfig {
    pub name: String,
    pub file_pattern: String,
    #[serde(default)]
    pub pname: Option<String>,
    #[serde(default)]
    pub settings: Option<TextLockReadSettings>,
    #[serde(default)]
    pub wasm_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilePatternConfig {
    pub file_pattern: String,
    #[serde(default)]
    pub executable: bool,
    #[serde(default)]
    pub archive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductConfig {
    pub name: String,
    pub packages: Vec<String>,
    #[serde(default)]
    pub tag_patterns: Vec<String>,
    #[serde(default)]
    pub next_release_branch: Option<String>,
    #[serde(default)]
    pub publish_only_when_complete: bool,
    #[serde(default)]
    pub attach_to_git_host_release: bool,
    #[serde(default)]
    pub public_page: bool,
}

impl ProductConfig {
    pub(crate) fn to_product_request(&self) -> ProductRequest {
        ProductRequest {
            name: Some(self.name.clone()),
            packages: Some(self.packages.clone()),
            tag_patterns: Some(self.tag_patterns.clone()),
            next_release_branch: Some(self.next_release_branch.clone()),
            publish_only_when_complete: Some(self.publish_only_when_complete),
            attach_to_git_host_release: Some(self.attach_to_git_host_release),
            public_page: Some(self.public_page),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateAction {
    pub name: String,
    #[serde(rename = "type")]
    pub action_type: String,
    #[serde(default = "default_true")]
    pub active: bool,
    #[serde(default)]
    pub events: Vec<String>,
    pub config: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "type",
    content = "config",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum StateActionConfig {
    SendMail {
        recipients: Vec<String>,
        subject_template: Option<String>,
    },
    SendWebRequest {
        url: String,
        token_file: Option<String>,
    },
    SendMatrixMessage {
        homeserver: String,
        room_id: String,
        access_token_file: String,
    },
    SendSlackMessage {
        webhook_url_file: String,
    },
    OpenPr {
        generator: Option<PatchGeneratorKind>,
        granularity: Option<PrGranularity>,
        verify_gate: Option<VerifyGate>,
        branch_pattern: Option<String>,
        title_template: Option<String>,
        body_template: Option<String>,
        update_existing: Option<bool>,
    },
    StartEvaluation {
        task: String,
    },
}

impl StateAction {
    pub(crate) fn parse_raw_json(&self) -> Result<StateActionConfig, String> {
        let config = serde_json::from_value(serde_json::json!({
            "type": self.action_type,
            "config": self.config,
        }))
        .map_err(|e| e.to_string())?;
        match &config {
            StateActionConfig::SendMail { recipients, .. } if recipients.is_empty() => {
                Err("recipients must be non-empty".to_owned())
            }
            StateActionConfig::SendMatrixMessage { room_id, .. } if !is_matrix_room_id(room_id) => {
                Err("room_id must be a Matrix room ID like !abc123 or !abc:example.org".to_owned())
            }
            _ => Ok(config),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateFlakeInputOverride {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub keep_url: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StateTrigger {
    #[serde(rename = "type")]
    pub trigger_type: TriggerType,
    #[serde(default)]
    pub config: serde_json::Value,
    #[serde(default = "default_active")]
    pub active: bool,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub secret_file: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
}

impl StateTrigger {
    pub fn default_polling() -> Self {
        Self {
            trigger_type: TriggerType::Polling,
            config: serde_json::json!({ "interval_secs": 300 }),
            active: true,
            is_default: true,
            secret_file: None,
            id: None,
        }
    }
}

fn default_active() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateGitHostConnection {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub owner: String,
    pub git_host_type: String,
    #[serde(default)]
    pub secret_file: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub allowed_repository_hosts: Vec<String>,
    #[serde(default)]
    pub access_token_file: Option<String>,
    #[serde(default)]
    pub oauth2_sign_in: bool,
    #[serde(default = "default_true")]
    pub receives_events: bool,
    #[serde(default)]
    pub reports_status: Option<bool>,
    #[serde(default)]
    pub installation_id: Option<i64>,
    #[serde(default)]
    pub account_login: Option<String>,
    #[serde(default)]
    pub auto_add_project: Option<String>,
    #[serde(default)]
    pub auto_add_task_defaults: Option<StateAutoAddedTaskDefaults>,
    pub created_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StateAutoAddedTaskDefaults {
    pub wildcard: Vec<String>,
    pub report_status: bool,
    pub triggers: Vec<DefaultTrigger>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DefaultTrigger {
    #[serde(rename = "type")]
    pub trigger_type: TriggerType,
    #[serde(default)]
    pub config: serde_json::Value,
}

impl From<AutoAddedTaskDefaults> for StateAutoAddedTaskDefaults {
    fn from(defaults: AutoAddedTaskDefaults) -> Self {
        Self {
            wildcard: defaults.wildcard,
            report_status: defaults.report_status,
            triggers: defaults
                .triggers
                .iter()
                .map(|trigger| DefaultTrigger {
                    trigger_type: trigger.trigger_type(),
                    config: trigger.to_db_json(),
                })
                .collect(),
        }
    }
}

impl StateAutoAddedTaskDefaults {
    pub fn to_auto_added_task_defaults(
        &self,
    ) -> Result<AutoAddedTaskDefaults, AutoAddedTaskDefaultsCheckError> {
        let triggers = self
            .triggers
            .iter()
            .map(|trigger| {
                crate::provisioning::build_trigger_config(&StateTrigger {
                    trigger_type: trigger.trigger_type,
                    config: trigger.config.clone(),
                    active: true,
                    is_default: false,
                    secret_file: None,
                    id: None,
                })
            })
            .collect::<Result<_, _>>()?;
        check_auto_added_task_defaults(AutoAddedTaskDefaults {
            wildcard: self.wildcard.clone(),
            report_status: self.report_status,
            triggers,
        })
    }
}

impl StateGitHostConnection {
    pub fn git_host_type(&self) -> Option<GitHostType> {
        GitHostType::from_path_segment(&self.git_host_type)
    }

    pub fn reports_status(&self) -> bool {
        self.reports_status
            .unwrap_or(self.oauth2_sign_in || self.git_host_type() == Some(GitHostType::GitHub))
    }

    pub fn address(&self) -> Option<GitHostConnectionAddress<'_>> {
        let git_host_type = self.git_host_type()?;
        Some(GitHostConnectionAddress {
            git_host_type,
            base_url: base_url_of_git_host_type_and_base_url(
                git_host_type,
                self.base_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|url| !url.is_empty()),
            ),
            allowed_repository_hosts: &self.allowed_repository_hosts,
            github_app_account: self.installation_id.and(self.account_login.as_deref()),
        })
    }

    pub fn capabilities(&self) -> GitHostConnectionCapabilities {
        GitHostConnectionCapabilities {
            github_app: self.installation_id.is_some(),
            receives_events: self.receives_events,
            reports_status: self.reports_status(),
            has_base_url: self
                .address()
                .is_some_and(|address| address.base_url.is_some()),
            has_access_token: self.oauth2_sign_in || self.access_token_file.is_some(),
            has_webhook_secret: self.oauth2_sign_in || self.secret_file.is_some(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateCache {
    pub name: String,
    pub display_name: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_true")]
    pub active: bool,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default)]
    pub local_priority: Option<i32>,
    #[serde(default)]
    pub max_storage_gb: i32,
    #[serde(default = "default_true")]
    pub pull_through: bool,
    pub signing_key_file: String,
    #[serde(default)]
    pub projects: Vec<StateCacheProject>,
    #[serde(default = "default_upstream_caches")]
    pub upstream_caches: Vec<StateUpstream>,
    pub public: bool,
    pub created_by: String,
    #[serde(default)]
    pub roles: Vec<StateCacheRoleEntry>,
    #[serde(default)]
    pub members: Option<Vec<StateCacheMemberEntry>>,
    #[serde(default)]
    pub teams: Vec<StateCacheTeam>,
    #[serde(default)]
    pub owner_team: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateCacheRoleEntry {
    pub name: String,
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateCacheMemberEntry {
    pub user: String,
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StateUpstream {
    Internal {
        cache_name: String,
        display_name: Option<String>,
        #[serde(default = "default_upstream_mode")]
        mode: CacheSubscriptionMode,
        #[serde(default = "default_true")]
        active: bool,
    },
    External {
        display_name: String,
        url: String,
        public_key: String,
        #[serde(default)]
        http1_only: bool,
        #[serde(default)]
        never_copy_to_cache: bool,
        #[serde(default = "default_true")]
        active: bool,
        #[serde(default)]
        basic_auth_user: Option<String>,
        #[serde(default)]
        basic_auth_password_file: Option<String>,
        #[serde(default)]
        bearer_token_file: Option<String>,
    },
}

pub(crate) const EXTERNAL_HTTP_UPSTREAM_CACHE_CREDENTIAL_FIELD_COMBINATION_ERROR_MESSAGE: &str =
    "Set basic_auth_user together with basic_auth_password_file, or set only bearer_token_file.";

fn default_upstream_mode() -> CacheSubscriptionMode {
    CacheSubscriptionMode::ReadWrite
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateApiKey {
    pub name: String,
    pub key_file: String,
    pub owned_by: String,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub cache_permissions: Vec<String>,
    #[serde(default)]
    pub projects: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub caches: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApiKeyOwnerName<'a> {
    User(&'a str),
    Project(&'a str),
    Cache(&'a str),
}

impl StateApiKey {
    pub fn parse_owner(&self) -> ApiKeyOwnerName<'_> {
        if let Some(project) = self.owned_by.strip_prefix("project:") {
            ApiKeyOwnerName::Project(project)
        } else if let Some(cache) = self.owned_by.strip_prefix("cache:") {
            ApiKeyOwnerName::Cache(cache)
        } else {
            ApiKeyOwnerName::User(&self.owned_by)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateRole {
    pub name: String,
    #[serde(default)]
    pub id: Option<String>,
    pub project: String,
    pub permissions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateWorker {
    pub worker_id: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub projects: Vec<String>,
    #[serde(default)]
    pub team: Option<String>,
    pub token_file: String,
    pub display_name: String,
    #[serde(default)]
    pub created_by: Option<String>,
    #[serde(default = "default_true")]
    pub enable_network: bool,
    #[serde(default = "default_true")]
    pub enable_secrets: bool,
    #[serde(default)]
    pub enable_exec: bool,
    #[serde(default = "default_true")]
    pub enable_eval: bool,
    #[serde(default = "default_true")]
    pub enable_build: bool,
    #[serde(default)]
    pub can_manage_workers: bool,
    #[serde(default = "default_max_added_workers")]
    pub max_added_workers: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalWorker {
    #[serde(flatten)]
    pub worker: StateWorker,
    #[serde(default)]
    pub grant_to_new_projects: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateTeam {
    pub name: String,
    #[serde(default)]
    pub id: Option<String>,
    pub display_name: String,
    #[serde(default)]
    pub members: Vec<StateTeamMember>,
    #[serde(default)]
    pub oidc_group: Option<String>,
    #[serde(default)]
    pub scim_group: Option<String>,
    #[serde(default)]
    pub new_projects: StateNewProjectGrant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateTeamMember {
    pub user: String,
    pub role: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StateNewProjectGrant {
    #[serde(default)]
    pub users: bool,
    #[serde(default)]
    pub workers: bool,
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateProjectTeam {
    pub team: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default = "default_true")]
    pub users: bool,
    #[serde(default = "default_true")]
    pub workers: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StateCacheProject {
    pub name: String,
    #[serde(default = "default_upstream_mode")]
    pub mode: CacheSubscriptionMode,
    /// Omit the field to turn signing on for subscriptions that write to the cache and off for read-only subscriptions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_outputs: Option<bool>,
}

impl StateCacheProject {
    pub fn signs_project_outputs(&self) -> bool {
        self.sign_outputs
            .unwrap_or_else(|| self.mode.writes_build_outputs_to_cache())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateCacheTeam {
    pub team: String,
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateConfiguration {
    #[serde(default)]
    pub users: HashMap<String, StateUser>,
    #[serde(default)]
    pub projects: HashMap<String, StateProject>,
    #[serde(default)]
    pub tasks: HashMap<String, StateTask>,
    #[serde(default)]
    pub caches: HashMap<String, StateCache>,
    #[serde(default)]
    pub roles: HashMap<String, StateRole>,
    #[serde(default)]
    pub api_keys: HashMap<String, StateApiKey>,
    #[serde(default)]
    pub workers: HashMap<String, StateWorker>,
    #[serde(default)]
    pub git_host_connections: HashMap<String, StateGitHostConnection>,
    #[serde(default)]
    pub teams: HashMap<String, StateTeam>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_worker: Option<LocalWorker>,
    #[serde(skip)]
    pub(crate) unknown_state_paths: Vec<String>,
    #[serde(skip)]
    pub(crate) duplicate_entry_errors: Vec<ValidationError>,
    #[serde(skip)]
    pub(crate) server_team_auto_added: bool,
}

pub(crate) const LOCAL_WORKER_TEAM_NAME: &str = "server";

fn default_true() -> bool {
    true
}

fn default_wildcard() -> Vec<String> {
    vec![DEFAULT_TASK_WILDCARD.to_string()]
}

fn default_upstream_caches() -> Vec<StateUpstream> {
    vec![StateUpstream::External {
        display_name: NIXOS_CACHE_NAME.to_string(),
        url: NIXOS_CACHE_URL.to_string(),
        public_key: NIXOS_CACHE_PUBLIC_KEY.to_string(),
        http1_only: false,
        never_copy_to_cache: false,
        active: true,
        basic_auth_user: None,
        basic_auth_password_file: None,
        bearer_token_file: None,
    }]
}

fn default_max_added_workers() -> i32 {
    DEFAULT_MAX_ADDED_WORKERS
}

fn default_priority() -> i32 {
    10
}

fn default_keep_evaluations() -> i32 {
    30
}

pub fn state_hash_without_local_worker(path: &str) -> Result<String, Box<dyn std::error::Error>> {
    let mut state: Value = serde_json::from_str(&fs::read_to_string(path)?)?;
    if let Some(fields) = state.as_object_mut() {
        fields.remove("local_worker");
    }
    state.sort_all_objects();
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&state)?)))
}

impl FromStr for StateConfiguration {
    type Err = serde_json::Error;

    fn from_str(content: &str) -> Result<Self, Self::Err> {
        let mut config: StateConfiguration = serde_json::from_str(content)?;
        config.unknown_state_paths = find_unknown_field_paths(
            &serde_json::from_str(content)?,
            &config.serialize_state_with_both_upstream_fields()?,
        );
        let errors = &mut config.duplicate_entry_errors;
        rekey_by_name_report_duplicates("users", &mut config.users, |u| &u.username, errors);
        rekey_by_name_report_duplicates("projects", &mut config.projects, |p| &p.name, errors);
        rekey_by_name_report_duplicates("caches", &mut config.caches, |c| &c.name, errors);
        rekey_by_name_report_duplicates("teams", &mut config.teams, |t| &t.name, errors);
        config.add_local_worker_and_server_team();
        Ok(config)
    }
}

impl StateConfiguration {
    pub fn from_file(path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(fs::read_to_string(path)?.parse()?)
    }

    fn add_local_worker_and_server_team(&mut self) {
        let Some(local_worker) = &self.local_worker else {
            return;
        };
        self.workers.insert(
            local_worker.worker.worker_id.clone(),
            local_worker.worker.clone(),
        );
        if local_worker.worker.team.as_deref() != Some(LOCAL_WORKER_TEAM_NAME) {
            return;
        }
        self.server_team_auto_added = !self.teams.contains_key(LOCAL_WORKER_TEAM_NAME);
        let team = self
            .teams
            .entry(LOCAL_WORKER_TEAM_NAME.to_owned())
            .or_insert_with(|| StateTeam {
                name: LOCAL_WORKER_TEAM_NAME.to_owned(),
                id: None,
                display_name: "Server".to_owned(),
                members: Vec::new(),
                oidc_group: None,
                scim_group: None,
                new_projects: StateNewProjectGrant::default(),
            });
        team.new_projects.workers |= local_worker.grant_to_new_projects;
    }

    fn serialize_state_with_both_upstream_fields(&self) -> Result<Value, serde_json::Error> {
        let mut upstream_types = default_upstream_caches();
        upstream_types.push(StateUpstream::Internal {
            cache_name: String::new(),
            display_name: None,
            mode: default_upstream_mode(),
            active: true,
        });
        let fields_of_both_types: serde_json::Map<String, Value> = upstream_types
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .filter_map(Value::as_object)
            .flatten()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();

        let mut state = serde_json::to_value(self)?;
        let upstreams = state["caches"]
            .as_object_mut()
            .into_iter()
            .flat_map(|caches| caches.values_mut())
            .filter_map(|cache| cache["upstream_caches"].as_array_mut())
            .flatten()
            .filter_map(Value::as_object_mut);
        for upstream in upstreams {
            upstream.extend(fields_of_both_types.clone());
        }
        Ok(state)
    }
}

fn rekey_by_name_report_duplicates<T>(
    section: &str,
    entries: &mut HashMap<String, T>,
    name: impl Fn(&T) -> &String,
    errors: &mut Vec<ValidationError>,
) {
    let mut by_attribute: Vec<(String, T)> = entries.drain().collect();
    by_attribute.sort_by(|(a, _), (b, _)| a.cmp(b));
    for (attribute, entry) in by_attribute {
        let name = name(&entry).clone();
        if entries.insert(name.clone(), entry).is_some() {
            errors.push(ValidationError {
                field: format!("{section}.{attribute}"),
                message: format!("Another entry in {section} already has the name '{name}'"),
            });
        }
    }
}

fn find_unknown_field_paths(state_file: &Value, known: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    let mut pending = vec![(String::new(), state_file, known)];
    while let Some((path, state_file, known)) = pending.pop() {
        let join = |name: &str| {
            if path.is_empty() {
                name.to_owned()
            } else {
                format!("{path}.{name}")
            }
        };
        match (state_file, known) {
            (Value::Object(fields), Value::Object(known_fields)) => {
                for (name, value) in fields {
                    match known_fields.get(name) {
                        Some(known) => pending.push((join(name), value, known)),
                        None if value.is_null() => {}
                        None => paths.push(join(name)),
                    }
                }
            }
            (Value::Array(entries), Value::Array(known_entries)) => {
                for (index, (entry, known)) in entries.iter().zip(known_entries).enumerate() {
                    pending.push((join(&index.to_string()), entry, known));
                }
            }
            _ => {}
        }
    }
    paths.sort();
    paths
}
