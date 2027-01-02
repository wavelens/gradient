/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[repr(i16)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[cfg_attr(
    feature = "server-only-sea-orm-and-trait-derives",
    derive(
        sea_orm::DeriveActiveEnum,
        sea_orm::EnumIter,
        num_enum::IntoPrimitive,
        num_enum::TryFromPrimitive
    )
)]
#[cfg_attr(
    feature = "server-only-sea-orm-and-trait-derives",
    sea_orm(rs_type = "i16", db_type = "SmallInteger")
)]
#[serde(rename_all = "snake_case")]
pub enum TriggerType {
    #[default]
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 0)
    )]
    Polling = 0,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 1)
    )]
    ReporterPush = 1,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 2)
    )]
    ReporterPullRequest = 2,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 3)
    )]
    Time = 3,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 4)
    )]
    PostRequest = 4,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 5)
    )]
    NixChannelPolling = 5,
    #[cfg_attr(
        feature = "server-only-sea-orm-and-trait-derives",
        sea_orm(num_value = 6)
    )]
    ReporterPullRequestComment = 6,
}

impl TriggerType {
    pub fn starts_evaluation_on_evaluated_head(self) -> bool {
        matches!(self, Self::Time | Self::NixChannelPolling)
    }

    pub fn starts_evaluation_from_git_host_webhook(self) -> bool {
        matches!(
            self,
            Self::ReporterPush | Self::ReporterPullRequest | Self::ReporterPullRequestComment
        )
    }
}

pub const DEFAULT_NIX_CHANNEL_POLLING_INTERVAL_SECS: u32 = 3600;

pub const MAX_TRIGGER_PATH_FILTER_PATTERN_COUNT: usize = 64;

pub const MAX_TRIGGER_PATH_FILTER_PATTERN_CHARACTER_COUNT: usize = 512;

pub const MAX_WORD_CHARACTER_COUNT: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TriggerConfig {
    Polling {
        #[schema(minimum = 1)]
        interval_secs: u32,
        #[serde(default)]
        branch: Option<String>,
        #[serde(flatten)]
        path_filter: ChangedFilePathFilter,
    },
    ReporterPush {
        #[serde(default)]
        branches: Vec<String>,
        #[serde(default)]
        tags: Vec<String>,
        #[serde(default)]
        releases_only: bool,
        #[serde(default)]
        include_flake_inputs: bool,
        #[serde(flatten)]
        path_filter: ChangedFilePathFilter,
    },
    ReporterPullRequest {
        #[serde(default)]
        branches: Vec<String>,
        #[serde(
            default = "default_pr_actions",
            deserialize_with = "deserialize_action_names"
        )]
        actions: Vec<String>,
        #[serde(default = "default_require_approval")]
        require_approval: bool,
        #[serde(flatten)]
        path_filter: ChangedFilePathFilter,
    },
    Time {
        cron: String,
        #[serde(default)]
        branch: Option<String>,
    },
    PostRequest {
        #[serde(default)]
        branch: Option<String>,
        #[serde(flatten)]
        path_filter: ChangedFilePathFilter,
    },
    NixChannelPolling {
        #[schema(minimum = 1)]
        interval_secs: u32,
        #[serde(default)]
        branch: Option<String>,
    },
    ReporterPullRequestComment {
        word: String,
        #[serde(default)]
        branches: Vec<String>,
    },
}

pub fn deserialize_strict_trigger_config<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: serde::de::DeserializeOwned + Serialize,
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    let given = serde_json::Value::deserialize(deserializer)?;
    let config = T::deserialize(&given).map_err(D::Error::custom)?;
    let known = serde_json::to_value(&config).map_err(D::Error::custom)?;
    let unknown: Vec<&str> = given
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.keys())
        .filter(|field| known.get(field.as_str()).is_none())
        .map(String::as_str)
        .collect();
    if unknown.is_empty() {
        Ok(config)
    } else {
        Err(D::Error::custom(format!(
            "Unknown fields {}",
            unknown.join(", ")
        )))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default)]
pub struct ChangedFilePathFilter {
    pub include_paths: Vec<String>,
    pub exclude_paths: Vec<String>,
}

impl ChangedFilePathFilter {
    pub fn validate(&self) -> Result<(), TriggerConfigError> {
        for pattern in self.include_paths.iter().chain(&self.exclude_paths) {
            if pattern.is_empty() {
                return Err(TriggerConfigError::EmptyPathFilterPattern);
            }
            if pattern.starts_with('/') {
                return Err(TriggerConfigError::PathFilterNotRelative(pattern.clone()));
            }
        }
        Ok(())
    }
}

pub const MIN_POLL_INTERVAL_SECONDS: u32 = 1;
pub const MIN_CRON_INTERVAL_SECONDS: u32 = 10;

#[derive(Debug, Error)]
pub enum TriggerConfigError {
    #[error("polling interval_secs must be at least {}", MIN_POLL_INTERVAL_SECONDS)]
    PollingIntervalTooSmall,
    #[error("invalid cron expression: {0}")]
    InvalidCron(String),
    #[error("cron schedule can't fire more often than every {min_seconds} seconds")]
    CronFrequencyTooHigh { min_seconds: u32 },
    #[error("patterns of a path filter can't be empty")]
    EmptyPathFilterPattern,
    #[error("The pattern '{0}' for the path filter needs to be relative to the repository root")]
    PathFilterNotRelative(String),
    #[error(
        "a path filter can have at most {max_count} patterns in total across include and exclude patterns"
    )]
    PathFilterHasTooManyPatterns { max_count: usize },
    #[error("pattern for a path filter can't be longer than {max_length} characters")]
    PathFilterPatternTooLong { max_length: usize },
    #[error(
        "Keep the trigger word between 1 and {max_length} characters. Use only ASCII letters, digits, '-', '_' and '.'."
    )]
    InvalidTriggerWord { max_length: usize },
    #[error("malformed config: {0}")]
    Malformed(#[from] serde_json::Error),
}

impl TriggerConfig {
    pub fn trigger_type(&self) -> TriggerType {
        match self {
            Self::Polling { .. } => TriggerType::Polling,
            Self::ReporterPush { .. } => TriggerType::ReporterPush,
            Self::ReporterPullRequest { .. } => TriggerType::ReporterPullRequest,
            Self::Time { .. } => TriggerType::Time,
            Self::PostRequest { .. } => TriggerType::PostRequest,
            Self::NixChannelPolling { .. } => TriggerType::NixChannelPolling,
            Self::ReporterPullRequestComment { .. } => TriggerType::ReporterPullRequestComment,
        }
    }

    pub fn parse_row(
        trigger_type: TriggerType,
        config: &serde_json::Value,
    ) -> Result<Self, TriggerConfigError> {
        let mut value = config.clone();
        if let serde_json::Value::Object(ref mut m) = value {
            m.insert("type".into(), serde_json::to_value(trigger_type)?);
        }
        let parsed: TriggerConfig = serde_json::from_value(value)?;
        parsed.validate_and_convert_cron_to_six_fields()
    }

    pub fn validate(&self) -> Result<(), TriggerConfigError> {
        match self {
            Self::Polling { interval_secs, .. } | Self::NixChannelPolling { interval_secs, .. }
                if *interval_secs < MIN_POLL_INTERVAL_SECONDS =>
            {
                return Err(TriggerConfigError::PollingIntervalTooSmall);
            }
            Self::Time { cron, .. } => {
                cron.parse::<cron::Schedule>()
                    .map_err(|e| TriggerConfigError::InvalidCron(e.to_string()))?;
            }
            Self::ReporterPullRequestComment { word, .. } => validate_trigger_word(word)?,
            _ => {}
        }
        self.path_filter()
            .map_or(Ok(()), ChangedFilePathFilter::validate)
    }

    /// The checks cover new input only. Stored triggers above the limits still work and a later load doesn't reject them.
    pub fn validate_path_filter_pattern_limits(&self) -> Result<(), TriggerConfigError> {
        let Some(path_filter) = self.path_filter() else {
            return Ok(());
        };
        if path_filter.include_paths.len() + path_filter.exclude_paths.len()
            > MAX_TRIGGER_PATH_FILTER_PATTERN_COUNT
        {
            return Err(TriggerConfigError::PathFilterHasTooManyPatterns {
                max_count: MAX_TRIGGER_PATH_FILTER_PATTERN_COUNT,
            });
        }
        if path_filter
            .include_paths
            .iter()
            .chain(&path_filter.exclude_paths)
            .any(|pattern| {
                pattern.chars().count() > MAX_TRIGGER_PATH_FILTER_PATTERN_CHARACTER_COUNT
            })
        {
            return Err(TriggerConfigError::PathFilterPatternTooLong {
                max_length: MAX_TRIGGER_PATH_FILTER_PATTERN_CHARACTER_COUNT,
            });
        }
        Ok(())
    }

    pub fn validate_cron_interval(&self) -> Result<(), TriggerConfigError> {
        let Self::Time { cron, .. } = self else {
            return Ok(());
        };
        let schedule = cron
            .parse::<cron::Schedule>()
            .map_err(|e| TriggerConfigError::InvalidCron(e.to_string()))?;
        let fire_times: Vec<_> = schedule.upcoming(chrono::Utc).take(100).collect();
        let shortest = chrono::Duration::seconds(MIN_CRON_INTERVAL_SECONDS.into());
        if fire_times
            .windows(2)
            .any(|pair| pair[1] - pair[0] < shortest)
        {
            return Err(TriggerConfigError::CronFrequencyTooHigh {
                min_seconds: MIN_CRON_INTERVAL_SECONDS,
            });
        }
        Ok(())
    }

    pub fn path_filter(&self) -> Option<&ChangedFilePathFilter> {
        match self {
            Self::Polling { path_filter, .. }
            | Self::ReporterPush { path_filter, .. }
            | Self::ReporterPullRequest { path_filter, .. }
            | Self::PostRequest { path_filter, .. } => Some(path_filter),
            Self::Time { .. }
            | Self::NixChannelPolling { .. }
            | Self::ReporterPullRequestComment { .. } => None,
        }
    }

    pub fn validate_and_convert_cron_to_six_fields(self) -> Result<Self, TriggerConfigError> {
        let converted = match self {
            Self::Time { cron, branch } if cron.split_whitespace().count() == 5 => Self::Time {
                cron: format!("0 {}", cron.trim()),
                branch,
            },
            other => other,
        };
        converted.validate()?;
        Ok(converted)
    }

    pub fn trigger_branch(&self) -> Option<&str> {
        match self {
            Self::Polling { branch, .. }
            | Self::Time { branch, .. }
            | Self::PostRequest { branch, .. }
            | Self::NixChannelPolling { branch, .. } => branch.as_deref(),
            Self::ReporterPush { branches, .. }
            | Self::ReporterPullRequest { branches, .. }
            | Self::ReporterPullRequestComment { branches, .. } => branches
                .iter()
                .map(String::as_str)
                .find(|b| !b.starts_with('!') && !b.contains(['*', '?', '['])),
        }
    }

    pub fn with_branch(self, branch: String) -> Self {
        match self {
            Self::Polling {
                interval_secs,
                path_filter,
                ..
            } => Self::Polling {
                interval_secs,
                branch: Some(branch),
                path_filter,
            },
            Self::Time { cron, .. } => Self::Time {
                cron,
                branch: Some(branch),
            },
            Self::PostRequest { path_filter, .. } => Self::PostRequest {
                branch: Some(branch),
                path_filter,
            },
            Self::NixChannelPolling { interval_secs, .. } => Self::NixChannelPolling {
                interval_secs,
                branch: Some(branch),
            },
            Self::ReporterPush {
                tags,
                releases_only,
                include_flake_inputs,
                path_filter,
                ..
            } => Self::ReporterPush {
                branches: vec![branch],
                tags,
                releases_only,
                include_flake_inputs,
                path_filter,
            },
            Self::ReporterPullRequest {
                actions,
                require_approval,
                path_filter,
                ..
            } => Self::ReporterPullRequest {
                branches: vec![branch],
                actions,
                require_approval,
                path_filter,
            },
            Self::ReporterPullRequestComment { word, .. } => Self::ReporterPullRequestComment {
                word,
                branches: vec![branch],
            },
        }
    }

    pub fn branch_names_or_patterns_for_task_header(&self) -> Vec<Option<String>> {
        match self {
            Self::Polling { branch, .. }
            | Self::Time { branch, .. }
            | Self::PostRequest { branch, .. }
            | Self::NixChannelPolling { branch, .. } => vec![branch.clone()],
            Self::ReporterPush { branches, .. }
            | Self::ReporterPullRequest { branches, .. }
            | Self::ReporterPullRequestComment { branches, .. } => {
                let included: Vec<_> = branches
                    .iter()
                    .filter(|b| !b.starts_with('!'))
                    .cloned()
                    .map(Some)
                    .collect();
                if included.is_empty() {
                    vec![Some("*".to_owned())]
                } else {
                    included
                }
            }
        }
    }

    pub fn to_db_json(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self)
            .expect("a TriggerConfig is a derived enum of strings and numbers");
        if let serde_json::Value::Object(ref mut m) = v {
            m.remove("type");
        }
        v
    }
}

fn validate_trigger_word(word: &str) -> Result<(), TriggerConfigError> {
    let valid = (1..=MAX_WORD_CHARACTER_COUNT).contains(&word.len())
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(TriggerConfigError::InvalidTriggerWord {
            max_length: MAX_WORD_CHARACTER_COUNT,
        })
    }
}

pub fn default_pr_actions() -> Vec<String> {
    vec!["opened".into(), "synchronize".into(), "reopened".into()]
}

pub fn github_action_name(action: &str) -> String {
    match action {
        "open" => "opened",
        "synchronized" | "update" => "synchronize",
        "reopen" => "reopened",
        "merge" => "merged",
        "close" => "closed",
        other => other,
    }
    .to_owned()
}

fn deserialize_action_names<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let actions = Vec::<String>::deserialize(deserializer)?;
    Ok(actions
        .iter()
        .map(|action| github_action_name(action))
        .collect())
}

pub fn default_require_approval() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use crate::tasks::{CreateTriggerRequest, UpdateTriggerRequest};
    use serde_json::json;

    #[test]
    fn a_misspelled_trigger_field_is_refused_by_name() {
        let known = json!({ "config": { "type": "polling", "interval_secs": 60 } });
        assert!(serde_json::from_value::<CreateTriggerRequest>(known).is_ok());
        let error = serde_json::from_value::<CreateTriggerRequest>(
            json!({ "config": { "type": "polling", "interval_secs": 60, "intervall": 60 } }),
        )
        .unwrap_err();
        assert!(error.to_string().contains("Unknown fields intervall"));
    }

    #[test]
    fn an_update_may_leave_out_the_trigger_config() {
        let update: UpdateTriggerRequest =
            serde_json::from_value(json!({ "active": false })).unwrap();
        assert!(update.config.is_none());
        let update: UpdateTriggerRequest =
            serde_json::from_value(json!({ "config": null, "active": true })).unwrap();
        assert!(update.config.is_none());
    }
}
