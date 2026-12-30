/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::endpoints::tasks::triggers::{
    refuse_if_too_many_triggers, validate_trigger_config_and_return_config_to_store,
};
use crate::names::{check_index_name, check_task_name, validate_display_name};
use gradient_api_types::triggers::{
    DEFAULT_NIX_CHANNEL_POLLING_INTERVAL_SECS, deserialize_strict_trigger_config,
};
use gradient_types::consts::DEFAULT_TASK_WILDCARD;
use gradient_types::path_tracking::validate_path_rules;
use gradient_types::triggers::TriggerConfig;
use gradient_types::*;
use serde::Deserialize;
use std::collections::BTreeMap;

pub(crate) const MAX_TASKS_PER_FILE: usize = 100;
pub(crate) const MAX_GRADIENT_TOML_BYTES: usize = 256 * 1024;
const DEFAULT_POLLING_INTERVAL_SECS: u32 = 300;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GradientConfig {
    #[serde(default)]
    tasks: BTreeMap<String, TaskConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskConfig {
    display_name: Option<String>,
    #[serde(default)]
    description: String,
    wildcard: Option<Vec<String>>,
    triggers: Option<Vec<toml::Table>>,
    #[serde(default)]
    concurrency: ConcurrencyPolicy,
    #[serde(default)]
    only_evaluate: bool,
    #[serde(default)]
    may_skip_attributes: Vec<String>,
    #[serde(default = "default_auto_learn_skip_rules")]
    auto_learn_skip_rules: bool,
    #[serde(default)]
    skip_path_rules: SkipPathRules,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckedTaskDefinition {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub wildcard: String,
    pub triggers: Option<Vec<TriggerConfig>>,
    pub concurrency: ConcurrencyPolicy,
    pub only_evaluate: bool,
    pub may_skip_attributes: Vec<String>,
    pub auto_learn_skip_rules: bool,
    pub skip_path_rules: SkipPathRules,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum GradientTomlError {
    #[error("gradient.toml is invalid at line {line}: {reason}")]
    InvalidToml { line: usize, reason: String },
    #[error("gradient.toml isn't valid UTF-8 text, or a NUL character is in the file.")]
    NotUtf8OrNul,
    #[error(
        "There are {count} tasks in gradient.toml. The limit is {}.",
        MAX_TASKS_PER_FILE
    )]
    TooManyTasks { count: usize },
    #[error("gradient.toml: task name `{name}` in table [tasks.{key}] is invalid: {reason}")]
    InvalidTaskName {
        name: String,
        key: String,
        reason: String,
    },
    #[error("gradient.toml: [tasks.{key}] is invalid: {reason}")]
    InvalidSetting { key: String, reason: String },
}

pub(crate) fn parse_checked_tasks(
    project: &MProject,
    name_prefix: &str,
    contents: &[u8],
) -> Result<Vec<CheckedTaskDefinition>, GradientTomlError> {
    let text = std::str::from_utf8(contents).map_err(|_| GradientTomlError::NotUtf8OrNul)?;
    let invalid_toml = |error| to_invalid_toml_error(text, &error);
    let config: GradientConfig = toml::from_str(text).map_err(invalid_toml)?;
    if contains_nul_string(&toml::Value::Table(
        toml::from_str(text).map_err(invalid_toml)?,
    )) {
        return Err(GradientTomlError::NotUtf8OrNul);
    }
    if config.tasks.len() > MAX_TASKS_PER_FILE {
        return Err(GradientTomlError::TooManyTasks {
            count: config.tasks.len(),
        });
    }
    config
        .tasks
        .into_iter()
        .map(|(key, table)| check_task_table(project, name_prefix, key, table))
        .collect()
}

fn to_invalid_toml_error(text: &str, error: &toml::de::Error) -> GradientTomlError {
    let start = error.span().map_or(0, |span| span.start);
    let line = 1 + text
        .bytes()
        .take(start)
        .filter(|byte| *byte == b'\n')
        .count();
    let reason = error
        .message()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    GradientTomlError::InvalidToml { line, reason }
}

fn contains_nul_string(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(text) => text.contains('\0'),
        toml::Value::Array(values) => values.iter().any(contains_nul_string),
        toml::Value::Table(table) => table.values().any(contains_nul_string),
        _ => false,
    }
}

fn check_task_table(
    project: &MProject,
    name_prefix: &str,
    key: String,
    table: TaskConfig,
) -> Result<CheckedTaskDefinition, GradientTomlError> {
    let name = format!("{name_prefix}{key}");
    if let Err(reason) = check_index_name(&key).and_then(|()| check_task_name(&name)) {
        return Err(GradientTomlError::InvalidTaskName {
            name,
            key,
            reason: reason.to_string(),
        });
    }
    let invalid = |reason: String| GradientTomlError::InvalidSetting {
        key: key.clone(),
        reason,
    };

    let display_name = match table.display_name {
        Some(display_name) => {
            validate_display_name(&display_name).map_err(|e| invalid(e.to_string()))?;
            display_name
        }
        None => name.clone(),
    };
    let wildcard = table
        .wildcard
        .map_or_else(
            || DEFAULT_TASK_WILDCARD.to_owned(),
            |patterns| patterns.join(","),
        )
        .parse::<Wildcard>()
        .map_err(|e| invalid(e.to_string()))?
        .to_string();
    let may_skip_attributes = Wildcard::parse_optional_patterns(&table.may_skip_attributes)
        .map_err(|e| invalid(e.to_string()))?;
    let skip_path_rules = validate_path_rules(&table.skip_path_rules.0).map_err(invalid)?;
    let triggers = table
        .triggers
        .map(|tables| {
            refuse_if_too_many_triggers(tables.len()).map_err(|e| e.public_message())?;
            tables
                .into_iter()
                .enumerate()
                .map(|(position, trigger)| {
                    parse_trigger_config(project, trigger)
                        .map_err(|reason| format!("trigger {}: {reason}", position + 1))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()
        .map_err(invalid)?;

    Ok(CheckedTaskDefinition {
        name,
        display_name,
        description: table.description.trim().to_owned(),
        wildcard,
        triggers,
        concurrency: table.concurrency,
        only_evaluate: table.only_evaluate,
        may_skip_attributes,
        auto_learn_skip_rules: table.auto_learn_skip_rules,
        skip_path_rules,
    })
}

fn default_auto_learn_skip_rules() -> bool {
    true
}

fn parse_trigger_config(project: &MProject, table: toml::Table) -> Result<TriggerConfig, String> {
    let mut fields = serde_json::to_value(table).map_err(|e| e.to_string())?;
    let default_interval_secs = match fields["type"].as_str() {
        Some("polling") => Some(DEFAULT_POLLING_INTERVAL_SECS),
        Some("nix_channel_polling") => Some(DEFAULT_NIX_CHANNEL_POLLING_INTERVAL_SECS),
        _ => None,
    };
    if let (Some(seconds), Some(fields)) = (default_interval_secs, fields.as_object_mut()) {
        fields
            .entry("interval_secs")
            .or_insert_with(|| seconds.into());
    }
    let config: TriggerConfig =
        deserialize_strict_trigger_config(fields).map_err(|e: serde_json::Error| e.to_string())?;
    match &config {
        TriggerConfig::PostRequest { .. } => {
            return Err("A `post_request` trigger needs a secret, so gradient.toml cannot define it. Add it on the trigger page of the task.".to_owned());
        }
        TriggerConfig::ReporterPullRequest {
            require_approval: false,
            ..
        } => {
            return Err("`require_approval = false` runs all pull requests without approval, so `gradient.toml` can't configure it.".to_owned());
        }
        _ => {}
    }
    validate_trigger_config_and_return_config_to_store(project, config)
        .map_err(|e| e.public_message())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(contents: &str) -> Result<Vec<CheckedTaskDefinition>, GradientTomlError> {
        parse_checked_tasks(&MProject::default(), "web-", contents.as_bytes())
    }

    fn error_text(contents: &str) -> String {
        parse(contents).unwrap_err().to_string()
    }

    #[test]
    fn a_path_rule_outside_the_repository_is_an_error_of_its_task() {
        let error = error_text(
            "[[tasks.main.skip_path_rules]]\npath = \"../docs\"\nrule = \"ignore_path_changes\"",
        );
        assert!(error.contains("[tasks.main]"), "{error}");
    }

    #[test]
    fn a_file_defines_several_tasks_with_the_repository_name_in_front() {
        let tasks = parse(
            r#"
            [tasks.main]
            display_name = "Main branch"
            description = " Builds everything "
            wildcard = ["packages.x86_64-linux.*", "checks.x86_64-linux.*"]
            concurrency = "hard_abort"
            may_skip_attributes = ["checks.x86_64-linux.vm-*"]
            auto_learn_skip_rules = false
            [[tasks.main.skip_path_rules]]
            attributes = ["checks.*.vm-web"]
            path = "docs/"
            rule = "ignore_path_changes"
            [[tasks.main.triggers]]
            type = "reporter_push"
            branches = ["main"]
            [[tasks.main.triggers]]
            type = "polling"

            [tasks.pr]
            only_evaluate = true
            [[tasks.pr.triggers]]
            type = "reporter_pull_request"
            "#,
        )
        .unwrap();

        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].name, "web-main");
        assert_eq!(tasks[0].display_name, "Main branch");
        assert_eq!(tasks[0].description, "Builds everything");
        assert_eq!(
            tasks[0].wildcard,
            "packages.x86_64-linux.*,checks.x86_64-linux.*"
        );
        assert_eq!(tasks[0].concurrency, ConcurrencyPolicy::HardAbort);
        assert_eq!(tasks[0].may_skip_attributes, ["checks.x86_64-linux.vm-*"]);
        assert!(tasks[1].may_skip_attributes.is_empty());
        assert!(!tasks[0].auto_learn_skip_rules);
        assert!(tasks[1].auto_learn_skip_rules);
        assert_eq!(
            tasks[0].skip_path_rules.0,
            [ConfiguredPathRule {
                attributes: vec!["checks.*.vm-web".into()],
                path: "docs".into(),
                rule: PathChangeRule::IgnorePathChanges,
            }]
        );
        assert!(tasks[1].skip_path_rules.0.is_empty());
        let triggers = tasks[0].triggers.as_ref().unwrap();
        assert!(
            matches!(&triggers[0], TriggerConfig::ReporterPush { branches, .. } if branches == &["main"])
        );
        assert!(matches!(
            triggers[1],
            TriggerConfig::Polling {
                interval_secs: 300,
                ..
            }
        ));
        assert_eq!(tasks[1].name, "web-pr");
        assert_eq!(tasks[1].display_name, "web-pr");
        assert_eq!(tasks[1].wildcard, DEFAULT_TASK_WILDCARD);
        assert!(tasks[1].only_evaluate);
        assert!(matches!(
            tasks[1].triggers.as_deref(),
            Some([TriggerConfig::ReporterPullRequest {
                require_approval: true,
                ..
            }])
        ));
    }

    #[test]
    fn omitted_triggers_differ_from_an_empty_list() {
        let tasks = parse("[tasks.a]\n[tasks.b]\ntriggers = []").unwrap();

        assert_eq!(tasks[0].triggers, None);
        assert_eq!(tasks[1].triggers, Some(Vec::new()));
        assert_eq!(parse("").unwrap(), Vec::new());
    }

    #[test]
    fn errors_name_the_line_the_table_and_the_field() {
        let unknown = error_text("[tasks.main]\nrepository = \"https://a.example/o/r\"");
        assert!(
            unknown.starts_with(
                "gradient.toml is invalid at line 2: unknown field `repository`, expected one of "
            ),
            "{unknown}"
        );
        assert!(!unknown.contains('\n'), "{unknown}");
        assert!(unknown.contains("only_evaluate"), "{unknown}");

        for (contents, expected) in [
            (
                "[tasks.main]\nwildcard = []",
                "gradient.toml: [tasks.main] is invalid: ",
            ),
            (
                "[tasks.main]\ndisplay_name = \"\"",
                "gradient.toml: [tasks.main] is invalid: Display name cannot be empty",
            ),
            (
                "[tasks.Main]",
                "gradient.toml: task name `web-Main` in table [tasks.Main] is invalid: Name must be lowercase",
            ),
            (
                "[[tasks.main.triggers]]\ntype = \"polling\"\ninterval = 5",
                "gradient.toml: [tasks.main] is invalid: trigger 1: Unknown fields interval",
            ),
            (
                "[[tasks.main.triggers]]\ntype = \"polling\"\nbranch = \"a..b\"",
                "gradient.toml: [tasks.main] is invalid: trigger 1: 'a..b' isn't a valid name for a Git branch",
            ),
            (
                "[[tasks.main.triggers]]\nbranch = \"main\"",
                "gradient.toml: [tasks.main] is invalid: trigger 1: missing field `type`",
            ),
        ] {
            let text = error_text(contents);
            assert!(text.starts_with(expected), "{text}");
        }
    }

    #[test]
    fn a_file_cannot_open_a_task_to_requests_or_unapproved_pull_requests() {
        let secret = error_text("[[tasks.main.triggers]]\ntype = \"post_request\"");
        assert!(secret.contains("needs a secret"), "{secret}");

        let approval = error_text(
            "[[tasks.main.triggers]]\ntype = \"reporter_pull_request\"\nrequire_approval = false",
        );
        assert!(
            approval.contains("`require_approval = false`"),
            "{approval}"
        );
    }

    #[test]
    fn limits_apply_to_tasks_triggers_and_text_encoding() {
        let tasks: String = (0..=MAX_TASKS_PER_FILE)
            .map(|n| format!("[tasks.t{n}]\n"))
            .collect();
        assert_eq!(
            parse(&tasks).unwrap_err(),
            GradientTomlError::TooManyTasks {
                count: MAX_TASKS_PER_FILE + 1
            }
        );
        let triggers = "[[tasks.main.triggers]]\ntype = \"polling\"\n".repeat(51);
        assert!(error_text(&triggers).contains("at most 50 triggers"));
        assert_eq!(
            parse_checked_tasks(&MProject::default(), "web-", &[0xff]).unwrap_err(),
            GradientTomlError::NotUtf8OrNul
        );
        for contents in [
            r#"[tasks.main]
            description = "a\u0000b""#,
            r#"[[tasks.main.triggers]]
            type = "reporter_push"
            branches = ["a\u0000b"]"#,
        ] {
            assert_eq!(
                parse(contents).unwrap_err(),
                GradientTomlError::NotUtf8OrNul
            );
        }
    }

    #[test]
    fn the_name_prefix_is_the_last_part_of_the_repository_url() {
        for (url, prefix) in [
            ("https://github.com/Wavelens/Web.Site.git", "web-site-"),
            ("git@github.com:wavelens/website", "website-"),
        ] {
            assert_eq!(task_name_prefix_from_url(&url.parse().unwrap()), prefix);
        }
    }
}
