/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod fixtures;
mod postgres_state_apply_account_identity_tests;
mod postgres_state_apply_twice_keeps_ids_changes_names_tests;
mod postgres_state_nix_channels_tests;

use super::StateConfiguration;
use fixtures::{
    github_reporter_cfg, make_state_with_git_host_connections_and_web_task_extra_fields,
    reporter_cfg, state_with_one_user_one_project_and_git_host_connections, worker_cfg,
};

const WITHOUT_OPTIONAL_FIELDS: &str = r#"{
        "users": {
            "alice": {
                "username": "alice",
                "name": "Alice",
                "email": "alice@example.com",
                "password_file": "/dev/null"
            }
        },
        "projects": {
            "acme": {
                "name": "acme",
                "display_name": "ACME",
                "description": null,
                "private_key_file": "/dev/null",
                "public": false,
                "created_by": "alice"
            }
        },
        "tasks": {
            "web": {
                "name": "web",
                "project": "acme",
                "display_name": "Web",
                "repository": "https://example.com/acme/web.git",
                "created_by": "alice"
            }
        },
        "caches": {
            "main": {
                "name": "main",
                "display_name": "Main",
                "signing_key_file": "/dev/null",
                "public": false,
                "created_by": "alice"
            }
        }
    }"#;

#[test]
fn project_task_cache_descriptions_optional() {
    let cfg: StateConfiguration = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
    assert!(cfg.projects["acme"].description.is_none());
    assert!(cfg.tasks["web"].description.is_none());
    assert!(cfg.caches["main"].description.is_none());
    assert!(cfg.validate().is_valid);
}

#[test]
fn a_state_task_with_an_escaping_flake_directory_is_refused() {
    let with_repository = |repository: &str| {
        let mut cfg: StateConfiguration = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
        cfg.tasks.get_mut("web").unwrap().repository = repository.to_owned();
        cfg.validate()
    };
    let escaping = with_repository("https://github.com/acme/infra?dir=../x");
    let fields: Vec<&str> = escaping.errors.iter().map(|e| e.field.as_str()).collect();
    assert_eq!(fields, ["tasks.web.repository"]);
    assert!(with_repository("https://github.com/acme/infra?dir=nix").is_valid);
}

#[test]
fn declarative_state_task_without_restrict_evaluation_fetches_deserializes_with_restricted_evaluation_off()
 {
    let cfg: StateConfiguration = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
    assert!(!cfg.tasks["web"].restrict_evaluation_fetches);
}

#[test]
fn secret_files_default_to_empty() {
    let cfg: StateConfiguration = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
    assert!(cfg.projects["acme"].secret_files.is_empty());
}

#[test]
fn a_task_without_exec_enabled_keeps_exec_jobs_off() {
    let cfg: StateConfiguration = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
    assert!(!cfg.tasks["web"].exec_enabled);
}

#[test]
fn state_task_keep_evaluations_zero_rejected_by_validator() {
    let json = r#"{
        "users": {
            "alice": {
                "username": "alice",
                "name": "Alice",
                "email": "alice@example.com",
                "password_file": "/dev/null"
            }
        },
        "projects": {
            "acme": {
                "name": "acme",
                "display_name": "ACME",
                "private_key_file": "/dev/null",
                "public": false,
                "created_by": "alice"
            }
        },
        "tasks": {
            "web": {
                "name": "web",
                "project": "acme",
                "display_name": "Web",
                "repository": "https://example.com/acme/web.git",
                "created_by": "alice",
                "keep_evaluations": 0
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(!v.is_valid);
    assert!(
        v.errors
            .iter()
            .any(|e| e.field == "tasks.web.keep_evaluations" && e.message.contains("at least 1")),
        "expected keep_evaluations >= 1 validation error, got: {:?}",
        v.errors
    );
}

#[test]
fn state_task_with_two_default_triggers_rejected() {
    let mut cfg = reporter_cfg("github", "{}");
    let task = cfg.tasks.get_mut("web").unwrap();
    let triggers = task.triggers.as_mut().unwrap();
    triggers[0].is_default = true;
    triggers.push(crate::StateTrigger::default_polling());
    let v = cfg.validate();
    assert!(
        v.errors
            .iter()
            .any(|e| e.field == "tasks.web.triggers" && e.message.contains("is_default")),
        "expected a second default trigger to be rejected, got: {:?}",
        v.errors
    );
}

#[test]
fn test_state_validation_rejects_trigger_with_absolute_include_paths_pattern() {
    let cfg = make_state_with_git_host_connections_and_web_task_extra_fields(
        "{}",
        r#""triggers": [{ "type": "polling", "config": { "include_paths": ["/src/*"] } }]"#,
    );
    let errors = errors_of(&cfg);
    assert!(
        errors
            .iter()
            .any(|(field, message)| field == "tasks.web.triggers.0.config"
                && message.contains("/src/*")),
        "expected the absolute include_paths pattern to be rejected, got: {errors:?}"
    );
}

#[test]
fn test_state_validation_rejects_trigger_path_filter_with_more_than_64_patterns() {
    let include_paths: Vec<String> = (0..65).map(|i| format!("\"src/{i}/*\"")).collect();
    let cfg = make_state_with_git_host_connections_and_web_task_extra_fields(
        "{}",
        &format!(
            r#""triggers": [{{ "type": "polling", "config": {{ "include_paths": [{}] }} }}]"#,
            include_paths.join(", ")
        ),
    );
    let errors = errors_of(&cfg);
    assert!(
        errors
            .iter()
            .any(|(field, message)| field == "tasks.web.triggers.0.config"
                && message.contains("at most 64 patterns")),
        "expected the path filter with 65 patterns to be rejected, got: {errors:?}"
    );
}

#[test]
fn state_validation_rejects_same_pinned_trigger_id_in_two_tasks() {
    let mut cfg: StateConfiguration = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
    let mut api = cfg.tasks["web"].clone();
    api.name = "api".into();
    cfg.tasks.insert("api".into(), api);
    let pinned = uuid::Uuid::now_v7().to_string();
    for task in cfg.tasks.values_mut() {
        let mut trigger = crate::StateTrigger::default_polling();
        trigger.id = Some(pinned.clone());
        task.triggers = Some(vec![trigger]);
    }

    let fields: Vec<String> = cfg.validate().errors.into_iter().map(|e| e.field).collect();

    assert_eq!(fields.len(), 1, "{fields:?}");
    assert!(fields[0].ends_with(".triggers.0.id"), "{fields:?}");
}

fn errors_of(cfg: &StateConfiguration) -> Vec<(String, String)> {
    cfg.validate()
        .errors
        .into_iter()
        .map(|e| (e.field, e.message))
        .collect()
}

#[test]
fn state_validation_rejects_extra_allowed_url_prefix_with_whitespace() {
    let mut cfg = reporter_cfg("github", "{}");
    let task = cfg.tasks.get_mut("web").unwrap();
    task.restrict_evaluation_fetches = true;
    task.extra_allowed_uri_prefixes = vec!["github:".into(), "https://a https://b".into()];

    let v = cfg.validate();

    let rejected: Vec<_> = v
        .errors
        .iter()
        .filter(|e| e.field == "tasks.web.extra_allowed_uri_prefixes")
        .collect();
    assert_eq!(rejected.len(), 1, "{:?}", v.errors);
}

#[test]
fn state_validation_rejects_an_empty_or_invalid_wildcard_pattern() {
    for wildcard in [
        vec![],
        vec!["packages.**".into(), "".into()],
        vec!["#".into()],
    ] {
        let mut cfg = reporter_cfg("github", "{}");
        cfg.tasks.get_mut("web").unwrap().wildcard = wildcard.clone();

        let v = cfg.validate();

        assert!(
            v.errors.iter().any(|e| e.field == "tasks.web.wildcard"),
            "{wildcard:?}: {:?}",
            v.errors
        );
    }
}

#[test]
fn state_reporter_trigger_accepts_declared_receiving_connection() {
    let connections = r#"{
        "git-host": { "name": "git-host", "owner": "project/acme", "git_host_type": "forgejo", "base_url": "https://example.com", "secret_file": "/dev/null", "created_by": "alice" }
    }"#;
    let cfg = reporter_cfg("git-host", connections);
    let v = cfg.validate();
    assert!(v.is_valid, "errors: {:?}", v.errors);
}

#[test]
fn a_task_repository_must_fit_its_declared_connection() {
    let other_host = r#"{
        "forge": { "name": "forge", "owner": "project/acme", "git_host_type": "gitea", "base_url": "https://gitea.example.com", "secret_file": "/dev/null", "created_by": "alice" }
    }"#;
    let other_account = r#"{
        "forge": { "name": "forge", "owner": "instance", "git_host_type": "github", "installation_id": 42, "account_login": "globex", "created_by": "alice" }
    }"#;
    for (connections, expected) in [(other_host, "gitea.example.com"), (other_account, "globex")] {
        let errors = errors_of(&github_reporter_cfg("forge", connections));
        assert!(
            errors
                .iter()
                .any(|(field, message)| field == "tasks.web.git_host_connection"
                    && message.contains(expected)),
            "expected a fit error naming {expected}, got: {errors:?}"
        );
    }
}

#[test]
fn a_declared_connection_needs_the_credentials_of_its_capabilities() {
    let cfg = state_with_one_user_one_project_and_git_host_connections(
        r#"{
            "silent": { "name": "silent", "owner": "instance", "git_host_type": "gitea", "receives_events": false, "created_by": "alice" },
            "no-secret": { "name": "no-secret", "owner": "instance", "git_host_type": "gitea", "created_by": "alice" },
            "no-token": { "name": "no-token", "owner": "instance", "git_host_type": "gitea", "receives_events": false, "reports_status": true, "base_url": "https://gitea.example.com", "created_by": "alice" }
        }"#,
    );
    let errors = errors_of(&cfg);
    for field in [
        "git_host_connections.silent.receives_events",
        "git_host_connections.no-secret.secret_file",
        "git_host_connections.no-token.access_token_file",
    ] {
        assert!(
            errors.iter().any(|(f, _)| f == field),
            "expected an error on {field}, got: {errors:?}"
        );
    }
}

#[test]
fn gitlab_connection_without_base_url_passes_state_validation_with_status_reports_off_and_on_with_token_file()
 {
    let cfg = state_with_one_user_one_project_and_git_host_connections(
        r#"{
            "events": { "name": "events", "owner": "instance", "git_host_type": "gitlab", "secret_file": "/dev/null", "created_by": "alice" },
            "status": { "name": "status", "owner": "instance", "git_host_type": "gitlab", "receives_events": false, "reports_status": true, "access_token_file": "/dev/null", "created_by": "alice" }
        }"#,
    );
    let errors = errors_of(&cfg);
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn auto_add_task_defaults_from_the_nix_module_pass_validation_and_only_github_may_set_them() {
    let nix_module_defaults = r#"{
        "wildcard": ["packages.*.*", "checks.*.*", "devShells.*.*", "nixosConfigurations.*.config.system.build.toplevel"],
        "report_status": true,
        "triggers": [{ "type": "reporter_push", "config": {} }, { "type": "reporter_pull_request", "config": {} }]
    }"#;
    let cfg = state_with_one_user_one_project_and_git_host_connections(&format!(
        r#"{{
            "gitea": {{ "name": "gitea", "owner": "instance", "git_host_type": "gitea", "base_url": "https://gitea.example.com", "secret_file": "/dev/null", "auto_add_task_defaults": null, "created_by": "alice" }},
            "github": {{ "name": "github", "owner": "instance", "git_host_type": "github", "installation_id": 1, "account_login": "acme", "auto_add_task_defaults": {nix_module_defaults}, "created_by": "alice" }},
            "forgejo": {{ "name": "forgejo", "owner": "instance", "git_host_type": "forgejo", "base_url": "https://forgejo.example.com", "secret_file": "/dev/null", "auto_add_task_defaults": {nix_module_defaults}, "created_by": "alice" }}
        }}"#
    ));
    let errors = errors_of(&cfg);
    let fields: Vec<_> = errors.iter().map(|(field, _)| field.as_str()).collect();
    assert_eq!(
        fields,
        ["git_host_connections.forgejo.auto_add_task_defaults"],
        "{errors:?}"
    );
}

#[test]
fn gitlab_connection_without_base_url_with_reports_status_and_without_access_token_file_has_only_access_token_file_error()
 {
    let cfg = state_with_one_user_one_project_and_git_host_connections(
        r#"{
            "status": { "name": "status", "owner": "instance", "git_host_type": "gitlab", "receives_events": false, "reports_status": true, "created_by": "alice" }
        }"#,
    );
    let errors = errors_of(&cfg);
    let fields: Vec<_> = errors.iter().map(|(field, _)| field.as_str()).collect();
    assert_eq!(
        fields,
        ["git_host_connections.status.access_token_file"],
        "{errors:?}"
    );
}

#[test]
fn gitea_connection_without_secret_file_error_mentions_receives_events_false() {
    let cfg = state_with_one_user_one_project_and_git_host_connections(
        r#"{
            "no-secret": { "name": "no-secret", "owner": "instance", "git_host_type": "gitea", "created_by": "alice" }
        }"#,
    );
    let errors = errors_of(&cfg);
    assert!(
        errors.iter().any(
            |(field, message)| field == "git_host_connections.no-secret.secret_file"
                && message.contains("receives_events = false")
        ),
        "{errors:?}"
    );
}

#[test]
fn state_reporter_trigger_rejects_unknown_connection() {
    let cfg = reporter_cfg("ghost", "{}");
    let errors = errors_of(&cfg);
    assert!(
        errors
            .iter()
            .any(|(field, message)| field == "tasks.web.git_host_connection"
                && message.contains("ghost")),
        "expected unknown-connection error, got: {errors:?}"
    );
}

#[test]
fn push_trigger_rejects_missing_or_non_receiving_connection() {
    let deaf = r#"{
        "git-host": { "name": "git-host", "owner": "project/acme", "git_host_type": "forgejo", "base_url": "https://git.example.com", "receives_events": false, "created_by": "alice" }
    }"#;
    let errors = errors_of(&reporter_cfg("git-host", deaf));
    assert!(
        errors
            .iter()
            .any(|(field, message)| field == "tasks.web.triggers"
                && message.contains("receives_events")),
        "expected receives_events error, got: {errors:?}"
    );

    let without_connection = make_state_with_git_host_connections_and_web_task_extra_fields(
        "{}",
        r#""triggers": [{ "type": "reporter_pull_request" }]"#,
    );
    let errors = errors_of(&without_connection);
    assert!(
        errors
            .iter()
            .any(|(field, message)| field == "tasks.web.triggers"
                && message.contains("git_host_connection")),
        "expected missing-connection error, got: {errors:?}"
    );
}

#[test]
fn state_reporter_trigger_rejects_undeclared_github_app_connection() {
    let errors = errors_of(&reporter_cfg("github-acme", "{}"));
    assert!(
        errors
            .iter()
            .any(|(field, message)| field == "tasks.web.git_host_connection"
                && message.contains("github-acme")),
        "expected undeclared GitHub App connection to be rejected, got: {errors:?}"
    );
}

#[test]
fn open_pr_action_rejects_own_or_missing_task_git_host_connection() {
    let cfg = make_state_with_git_host_connections_and_web_task_extra_fields(
        "{}",
        r#""actions": [{ "name": "flake-update", "type": "open_pr", "config": { "git_host_connection": "github-acme" } }]"#,
    );
    let errors = errors_of(&cfg);
    assert!(
        errors.iter().any(|(field, message)| field
            == "tasks.web.actions.flake-update.config.git_host_connection"
            && message.contains("tasks.web.git_host_connection")),
        "expected the action connection to be rejected, got: {errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|(field, message)| field == "tasks.web.actions"
                && message.contains("git_host_connection")),
        "expected the missing task connection to be rejected, got: {errors:?}"
    );
}

#[test]
fn state_reporter_trigger_accepts_declared_github_app_connection() {
    let connections = r#"{
        "github-acme": { "name": "github-acme", "owner": "instance", "git_host_type": "github", "installation_id": 42, "account_login": "acme", "created_by": "alice" }
    }"#;
    let v = github_reporter_cfg("github-acme", connections).validate();
    assert!(v.is_valid, "errors: {:?}", v.errors);
}

#[test]
fn task_connection_name_resolves_to_project_before_owner_team_before_instance() {
    let connection = |owner: &str, reports_status: bool| {
        format!(
            r#"{{ "name": "forge", "owner": "{owner}", "git_host_type": "gitea", "base_url": "https://example.com", "access_token_file": "/dev/null", "secret_file": "/dev/null", "reports_status": {reports_status}, "created_by": "alice" }}"#
        )
    };
    let reporting = r#""git_host_connection": "forge", "report_status": true"#;
    let validate = |connections: &[(&str, String)]| {
        let entries: Vec<String> = connections
            .iter()
            .map(|(label, connection)| format!(r#""{label}": {connection}"#))
            .collect();
        let cfg = make_state_with_git_host_connections_and_web_task_extra_fields(
            &format!("{{ {} }}", entries.join(", ")),
            reporting,
        );
        cfg.validate().is_valid
    };

    let instance_reports = ("instance", connection("instance", true));
    let team_silent = ("team", connection("team/platform", false));
    let project_reports = ("project", connection("project/acme", true));

    assert!(validate(std::slice::from_ref(&instance_reports)));
    assert!(!validate(&[instance_reports.clone(), team_silent.clone()]));
    assert!(validate(&[instance_reports, team_silent, project_reports]));
}

#[test]
fn test_report_status_is_refused_for_task_without_reports_status_connection() {
    let silent = r#"{
        "forge": { "name": "forge", "owner": "instance", "git_host_type": "gitea", "base_url": "https://git.example.com", "created_by": "alice" }
    }"#;
    for task_fields in [
        r#""git_host_connection": "forge", "report_status": true"#,
        r#""report_status": true"#,
    ] {
        let cfg =
            make_state_with_git_host_connections_and_web_task_extra_fields(silent, task_fields);
        let errors = errors_of(&cfg);
        assert!(
            errors
                .iter()
                .any(|(field, _)| field == "tasks.web.report_status"),
            "{task_fields}: expected report_status error, got: {errors:?}"
        );
    }
}

#[test]
fn git_host_connection_owner_that_does_not_parse_fails_validation() {
    for owner in ["cache/x", "team/", "acme"] {
        let cfg = state_with_one_user_one_project_and_git_host_connections(&format!(
            r#"{{ "forge": {{ "name": "forge", "owner": "{owner}", "git_host_type": "gitea", "base_url": "https://git.example.com", "created_by": "alice" }} }}"#
        ));
        let errors = errors_of(&cfg);
        assert!(
            errors.iter().any(
                |(field, message)| field == "git_host_connections.forge.owner"
                    && message.contains(owner)
            ),
            "{owner}: expected owner parse error, got: {errors:?}"
        );
    }
}

#[test]
fn rejects_owner_naming_undeclared_team_or_project() {
    for owner in ["team/ghost", "project/ghost"] {
        let cfg = state_with_one_user_one_project_and_git_host_connections(&format!(
            r#"{{ "forge": {{ "name": "forge", "owner": "{owner}", "git_host_type": "gitea", "base_url": "https://git.example.com", "created_by": "alice" }} }}"#
        ));
        let errors = errors_of(&cfg);
        assert!(
            errors.iter().any(
                |(field, message)| field == "git_host_connections.forge.owner"
                    && message.contains("ghost")
            ),
            "{owner}: expected unknown owner error, got: {errors:?}"
        );
    }
}

#[test]
fn rejects_duplicate_connection_name_for_same_owner_but_allows_it_for_different_owners() {
    let duplicated = state_with_one_user_one_project_and_git_host_connections(
        r#"{
            "a": { "name": "forge", "owner": "project/acme", "git_host_type": "gitea", "base_url": "https://git.example.com", "secret_file": "/dev/null", "created_by": "alice" },
            "b": { "name": "forge", "owner": "project/acme", "git_host_type": "gitlab", "base_url": "https://git.example.com", "created_by": "alice" }
        }"#,
    );
    let errors = errors_of(&duplicated);
    assert_eq!(
        errors
            .iter()
            .filter(|(_, message)| message.contains("duplicate"))
            .count(),
        1,
        "expected one duplicate error, got: {errors:?}"
    );

    let spread = state_with_one_user_one_project_and_git_host_connections(
        r#"{
            "a": { "name": "forge", "owner": "project/acme", "git_host_type": "gitea", "base_url": "https://git.example.com", "secret_file": "/dev/null", "created_by": "alice" },
            "b": { "name": "forge", "owner": "instance", "git_host_type": "gitea", "base_url": "https://git.example.com", "secret_file": "/dev/null", "created_by": "alice" }
        }"#,
    );
    let v = spread.validate();
    assert!(v.is_valid, "errors: {:?}", v.errors);
}

#[test]
fn test_state_validation_rejects_duplicate_and_invalid_git_host_connection_pinned_ids() {
    let cfg = state_with_one_user_one_project_and_git_host_connections(
        r#"{
            "a": { "id": "00000000-0000-0000-0000-000000000000", "name": "a", "owner": "instance", "git_host_type": "gitea", "created_by": "alice" },
            "b": { "id": "00000000-0000-0000-0000-000000000000", "name": "b", "owner": "instance", "git_host_type": "gitea", "created_by": "alice" },
            "c": { "id": "not-a-uuid", "name": "c", "owner": "instance", "git_host_type": "gitea", "created_by": "alice" }
        }"#,
    );
    let id_errors: Vec<_> = errors_of(&cfg)
        .into_iter()
        .filter(|(field, _)| field.ends_with(".id"))
        .collect();
    assert_eq!(id_errors.len(), 2, "got: {id_errors:?}");
    assert!(
        id_errors
            .iter()
            .any(|(field, message)| field == "git_host_connections.c.id"
                && message.contains("not-a-uuid")),
        "got: {id_errors:?}"
    );
}

#[test]
fn state_validation_rejects_missing_or_non_plain_http_base_url_for_gitea_forgejo_and_gitlab_connections()
 {
    for (git_host_type, base_url) in [
        ("gitea", ""),
        ("forgejo", r#", "base_url": "  ""#),
        ("gitlab", r#", "base_url": "ftp://gitlab.example.com""#),
        (
            "gitea",
            r#", "base_url": "https://git.example.com?token=x""#,
        ),
        (
            "gitea",
            r#", "base_url": "https://user:pass@git.example.com""#,
        ),
        ("forgejo", r#", "base_url": "file:///srv/git""#),
    ] {
        let cfg = state_with_one_user_one_project_and_git_host_connections(&format!(
            r#"{{ "forge": {{ "name": "forge", "owner": "instance", "git_host_type": "{git_host_type}", "created_by": "alice"{base_url} }} }}"#
        ));
        let errors = errors_of(&cfg);
        assert!(
            errors
                .iter()
                .any(|(field, _)| field == "git_host_connections.forge.base_url"),
            "{git_host_type}{base_url}: expected base_url error, got: {errors:?}"
        );
    }
}

#[test]
fn oauth2_sign_in_project_connection_without_token_or_secret_is_valid_and_reports_status() {
    let cfg = state_with_one_user_one_project_and_git_host_connections(
        r#"{
            "codeberg": { "name": "codeberg", "owner": "project/acme", "git_host_type": "forgejo", "base_url": "https://codeberg.org", "oauth2_sign_in": true, "created_by": "alice" }
        }"#,
    );
    assert_eq!(errors_of(&cfg), Vec::<(String, String)>::new());
    assert!(cfg.git_host_connections["codeberg"].reports_status());
}

#[test]
fn oauth2_sign_in_requires_the_oauth2_application_on_the_same_origin() {
    let cfg = state_with_one_user_one_project_and_git_host_connections(
        r#"{
            "codeberg": { "name": "codeberg", "owner": "project/acme", "git_host_type": "forgejo", "base_url": "https://codeberg.org/", "oauth2_sign_in": true, "created_by": "alice" },
            "manual": { "name": "manual", "owner": "project/acme", "git_host_type": "gitea", "base_url": "https://gitea.example.com", "created_by": "alice" }
        }"#,
    );
    let fields = |instance: Option<&str>| -> Vec<String> {
        cfg.validate_oauth2_sign_in(instance)
            .into_iter()
            .map(|error| error.field)
            .collect()
    };

    assert!(fields(Some("https://codeberg.org")).is_empty());
    assert_eq!(
        fields(Some("https://www.codeberg.org")),
        ["git_host_connections.codeberg.base_url"]
    );
    assert_eq!(
        fields(None),
        ["git_host_connections.codeberg.oauth2_sign_in"]
    );
}

#[test]
fn oauth2_sign_in_rejects_token_file_other_owners_and_other_git_hosts() {
    let cfg = state_with_one_user_one_project_and_git_host_connections(
        r#"{
            "token": { "name": "token", "owner": "project/acme", "git_host_type": "gitea", "base_url": "https://gitea.example.com", "oauth2_sign_in": true, "access_token_file": "/dev/null", "created_by": "alice" },
            "shared": { "name": "shared", "owner": "instance", "git_host_type": "gitea", "base_url": "https://gitea.example.com", "oauth2_sign_in": true, "created_by": "alice" },
            "lab": { "name": "lab", "owner": "project/acme", "git_host_type": "gitlab", "oauth2_sign_in": true, "created_by": "alice" }
        }"#,
    );
    let mut fields: Vec<_> = errors_of(&cfg)
        .into_iter()
        .map(|(field, _)| field)
        .collect();
    fields.sort();
    assert_eq!(
        fields,
        [
            "git_host_connections.lab.git_host_type",
            "git_host_connections.shared.owner",
            "git_host_connections.token.access_token_file",
        ]
    );
}

#[test]
fn state_github_connection_requires_installation_id() {
    let connections = r#"{
        "gh": { "name": "gh", "owner": "instance", "git_host_type": "github", "created_by": "alice" }
    }"#;
    let cfg = state_with_one_user_one_project_and_git_host_connections(connections);
    let errors = errors_of(&cfg);
    assert!(
        errors
            .iter()
            .any(|(field, _)| field == "git_host_connections.gh.installation_id"),
        "expected installation_id requirement, got: {errors:?}"
    );
}

#[test]
fn state_github_connection_requires_account_login() {
    let connections = r#"{
        "gh": { "name": "gh", "owner": "instance", "git_host_type": "github", "installation_id": 42, "created_by": "alice" }
    }"#;
    let cfg = state_with_one_user_one_project_and_git_host_connections(connections);
    let errors = errors_of(&cfg);
    assert!(
        errors
            .iter()
            .any(|(field, _)| field == "git_host_connections.gh.account_login"),
        "expected account_login requirement, got: {errors:?}"
    );
}

#[test]
fn only_github_connections_report_status_unless_declared_otherwise() {
    let cfg = state_with_one_user_one_project_and_git_host_connections(
        r#"{
            "gh": { "name": "gh", "owner": "instance", "git_host_type": "github", "installation_id": 42, "account_login": "acme", "created_by": "alice" },
            "gh-silent": { "name": "gh-silent", "owner": "instance", "git_host_type": "github", "installation_id": 43, "account_login": "beta", "reports_status": false, "created_by": "alice" },
            "forge": { "name": "forge", "owner": "instance", "git_host_type": "gitea", "secret_file": "/dev/null", "created_by": "alice" }
        }"#,
    );
    let reports = |label: &str| cfg.git_host_connections[label].reports_status();
    assert!(reports("gh"));
    assert!(!reports("gh-silent"));
    assert!(!reports("forge"));
}

#[test]
fn state_github_connection_with_installation_id_is_valid() {
    let connections = r#"{
        "gh": { "name": "gh", "owner": "instance", "git_host_type": "github", "installation_id": 42, "account_login": "acme", "created_by": "alice" }
    }"#;
    let cfg = state_with_one_user_one_project_and_git_host_connections(connections);
    let v = cfg.validate();
    assert!(v.is_valid, "errors: {:?}", v.errors);
}

#[test]
fn installation_id_on_connection_not_owned_by_instance_is_refused() {
    let connections = r#"{
        "gh": { "name": "gh", "owner": "project/acme", "git_host_type": "github", "installation_id": 42, "created_by": "alice" }
    }"#;
    let cfg = state_with_one_user_one_project_and_git_host_connections(connections);
    let errors = errors_of(&cfg);
    assert!(
        errors.iter().any(
            |(field, message)| field == "git_host_connections.gh.installation_id"
                && message.contains("instance")
        ),
        "expected instance-owner requirement, got: {errors:?}"
    );
}

#[test]
fn state_action_rejects_unknown_field() {
    let json = r#"{
        "tasks": {
            "web": {
                "name": "web",
                "project": "acme",
                "display_name": "Web",
                "repository": "https://example.com/acme/web.git",
                "created_by": "alice",
                "actions": [
                    {
                        "name": "x",
                        "type": "send_mail",
                        "events": [],
                        "config": {},
                        "bogus": true
                    }
                ]
            }
        }
    }"#;
    let err = serde_json::from_str::<StateConfiguration>(json).unwrap_err();
    assert!(err.to_string().contains("bogus"), "got: {err}");
}

#[test]
fn state_action_validate_rejects_unknown_type() {
    let json = r#"{
        "users": {
            "alice": {
                "username": "alice", "name": "Alice", "email": "a@x.io",
                "password_file": "/dev/null"
            }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice"
            }
        },
        "tasks": {
            "web": {
                "name": "web", "project": "acme", "display_name": "Web",
                "repository": "https://example.com/acme/web.git", "created_by": "alice",
                "actions": [
                    { "name": "a", "type": "garbage", "config": {} }
                ]
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(!v.is_valid);
    assert!(
        v.errors
            .iter()
            .any(|e| e.field == "tasks.web.actions.a.type"),
        "expected unknown-type error, got: {:?}",
        v.errors
    );
}

#[test]
fn state_action_validate_rejects_duplicate_names() {
    let json = r#"{
        "users": {
            "alice": {
                "username": "alice", "name": "Alice", "email": "a@x.io",
                "password_file": "/dev/null"
            }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice"
            }
        },
        "tasks": {
            "web": {
                "name": "web", "project": "acme", "display_name": "Web",
                "repository": "https://example.com/acme/web.git", "created_by": "alice",
                "actions": [
                    { "name": "dup", "type": "send_mail", "config": { "recipients": ["a@x.io"] } },
                    { "name": "dup", "type": "send_mail", "config": { "recipients": ["b@x.io"] } }
                ]
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(!v.is_valid);
    assert!(
        v.errors
            .iter()
            .any(|e| e.message.contains("Duplicate action name")),
        "expected duplicate-name error, got: {:?}",
        v.errors
    );
}

#[test]
fn state_action_validate_accepts_open_pr() {
    let json = r#"{
        "users": {
            "alice": {
                "username": "alice", "name": "Alice", "email": "a@x.io",
                "password_file": "/dev/null"
            }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice"
            }
        },
        "git_host_connections": {
            "gh": { "name": "gh", "owner": "instance", "git_host_type": "github", "installation_id": 42, "account_login": "acme", "created_by": "alice" }
        },
        "tasks": {
            "web": {
                "name": "web", "project": "acme", "display_name": "Web",
                "repository": "https://github.com/acme/web.git", "created_by": "alice",
                "git_host_connection": "gh",
                "actions": [
                    { "name": "flake-update", "type": "open_pr", "config": {} }
                ]
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(
        v.is_valid,
        "open_pr must be a valid action type, got: {:?}",
        v.errors
    );
}

#[test]
fn state_action_validate_rejects_events_on_open_pr() {
    let json = r#"{
        "users": {
            "alice": {
                "username": "alice", "name": "Alice", "email": "a@x.io",
                "password_file": "/dev/null"
            }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice"
            }
        },
        "tasks": {
            "web": {
                "name": "web", "project": "acme", "display_name": "Web",
                "repository": "https://example.com/acme/web.git", "created_by": "alice",
                "actions": [
                    { "name": "x", "type": "open_pr", "events": ["build.completed"], "config": { "git_host_connection": "gh" } }
                ]
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(!v.is_valid);
    assert!(
        v.errors
            .iter()
            .any(|e| e.field == "tasks.web.actions.x.events"),
        "expected open_pr-events error, got: {:?}",
        v.errors
    );
}

#[test]
fn state_task_silently_ignores_legacy_force_evaluation_field() {
    // Old state files may still set `force_evaluation`. Serde is dropping unknown fields by
    // default, and parsing must keep working.
    let json = r#"{
        "tasks": {
            "web": {
                "name": "web",
                "project": "acme",
                "display_name": "Web",
                "repository": "https://example.com/acme/web.git",
                "created_by": "alice",
                "force_evaluation": true
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    assert_eq!(cfg.tasks["web"].name, "web");
}

#[test]
fn state_worker_accepts_multiple_projects() {
    let cfg = worker_cfg(r#"["acme", "globex"]"#);
    assert_eq!(
        cfg.workers["builder-1"].projects,
        vec!["acme".to_owned(), "globex".to_owned()]
    );
    assert!(cfg.validate().is_valid);
}

#[test]
fn state_worker_without_team_rejects_empty_projects() {
    let cfg = worker_cfg("[]");
    let v = cfg.validate();
    assert!(!v.is_valid);
    assert!(
        v.errors.iter().any(
            |e| e.field == "workers.550e8400-e29b-41d4-a716-446655440001.projects"
                && e.message
                    .contains("a team or be registered under at least one project")
        ),
        "expected at-least-one-project error, got: {:?}",
        v.errors
    );
}

#[test]
fn state_project_validator_rejects_malformed_id() {
    let json = r#"{
        "users": {
            "alice": { "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME", "id": "not-a-uuid",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice"
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(!v.is_valid);
    assert!(
        v.errors.iter().any(|e| e.field == "projects.acme.id"),
        "expected invalid-id error, got: {:?}",
        v.errors
    );
}

#[test]
fn state_project_validator_rejects_duplicate_ids() {
    let json = r#"{
        "users": {
            "alice": { "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME", "id": "018f6f3a-0000-7000-8000-000000000001",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice"
            },
            "globex": {
                "name": "globex", "display_name": "Globex", "id": "018f6f3a-0000-7000-8000-000000000001",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice"
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(!v.is_valid);
    assert!(
        v.errors
            .iter()
            .any(|e| e.message.contains("Duplicate project id")),
        "expected duplicate-id error, got: {:?}",
        v.errors
    );
}

#[test]
fn state_validation_rejects_non_bare_host_and_second_credential_for_same_host() {
    let json = r#"{
        "users": {
            "alice": { "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice",
                "git_https_credentials": [
                    { "host": "github.com", "username": "ci", "password_file": "/run/secrets/a" },
                    { "host": "https://git.example.com/acme", "username": "ci", "password_file": "/run/secrets/b" },
                    { "host": "GitHub.com", "username": "ci", "password_file": "/run/secrets/c" },
                    { "host": "git.example.com:8443", "username": " ", "password_file": "" }
                ]
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();

    let fields: Vec<String> = errors_of(&cfg)
        .into_iter()
        .map(|(field, _)| field)
        .collect();

    assert_eq!(
        fields,
        [
            "projects.acme.git_https_credentials.1.host",
            "projects.acme.git_https_credentials.2.host",
            "projects.acme.git_https_credentials.3.username",
            "projects.acme.git_https_credentials.3.password_file",
        ]
    );
}

#[test]
fn state_project_members_validator_accepts_builtin_role() {
    let json = r#"{
        "users": {
            "alice": { "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" },
            "bob":   { "username": "bob",   "name": "Bob",   "email": "b@x.io", "password_file": "/dev/null" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice",
                "members": [{ "user": "bob", "role": "Write" }]
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(v.is_valid, "errors: {:?}", v.errors);
}

#[test]
fn state_project_members_validator_accepts_custom_project_role() {
    let json = r#"{
        "users": {
            "alice": { "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice",
                "members": [{ "user": "alice", "role": "releaser" }]
            }
        },
        "roles": {
            "releaser": { "name": "releaser", "project": "acme", "permissions": ["viewProject"] }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(v.is_valid, "errors: {:?}", v.errors);
}

#[test]
fn state_project_members_validator_rejects_unknown_role() {
    let json = r#"{
        "users": {
            "alice": { "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice",
                "members": [{ "user": "alice", "role": "Ghost" }]
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(!v.is_valid);
    assert!(
        v.errors
            .iter()
            .any(|e| e.field == "projects.acme.members.alice.role"),
        "expected unknown-role error, got: {:?}",
        v.errors
    );
}

#[test]
fn state_project_members_validator_refuses_unknown_user() {
    let json = r#"{
        "users": {
            "alice": { "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice",
                "members": [{ "user": "ghost", "role": "Write" }]
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(
        v.errors
            .iter()
            .any(|e| e.field == "projects.acme.members.ghost.user"),
        "expected unknown-member error, got: {:?}",
        v.errors
    );
}

#[test]
fn state_declared_user_and_project_validator_rejects_invalid_fields() {
    let json = r#"{
        "users": {
            "a@b": { "username": "a@b", "name": "Alice", "email": "not-an-email", "password_file": "/dev/null" }
        },
        "projects": {
            "Acme Corp": {
                "name": "Acme Corp", "display_name": "ACME",
                "private_key_file": "/dev/null", "public": false, "created_by": "a@b"
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let fields: Vec<String> = cfg.validate().errors.into_iter().map(|e| e.field).collect();
    for expected in [
        "users.a@b.username",
        "users.a@b.email",
        "projects.Acme Corp.name",
    ] {
        assert!(
            fields.iter().any(|f| f == expected),
            "expected an error at {expected}, got: {fields:?}"
        );
    }
}

#[test]
fn state_user_validator_rejects_usernames_equal_ignoring_case_and_equal_emails() {
    let json = r#"{
        "users": {
            "alice": { "username": "alice", "name": "Alice", "email": "shared@x.io" },
            "Alice": { "username": "Alice", "name": "Alice", "email": "SHARED@x.io" }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(
        v.errors.iter().any(|e| e.field.ends_with(".username")),
        "expected a duplicate-username error, got: {:?}",
        v.errors
    );
    assert!(
        v.errors.iter().any(|e| e.field.ends_with(".email")),
        "expected a duplicate-email error, got: {:?}",
        v.errors
    );
}

#[test]
fn state_project_members_validator_rejects_duplicate_user() {
    let json = r#"{
        "users": {
            "alice": { "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" }
        },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME",
                "private_key_file": "/dev/null", "public": false, "created_by": "alice",
                "members": [
                    { "user": "alice", "role": "Write" },
                    { "user": "alice", "role": "View" }
                ]
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(!v.is_valid);
    assert!(
        v.errors
            .iter()
            .any(|e| e.message.contains("Duplicate member")),
        "expected duplicate-member error, got: {:?}",
        v.errors
    );
}

#[test]
fn state_worker_rejects_unknown_project_in_list() {
    let cfg = worker_cfg(r#"["acme", "ghost"]"#);
    let v = cfg.validate();
    assert!(!v.is_valid);
    assert!(
        v.errors.iter().any(
            |e| e.field == "workers.550e8400-e29b-41d4-a716-446655440001.projects"
                && e.message.contains("'ghost'")
        ),
        "expected unknown-project error mentioning 'ghost', got: {:?}",
        v.errors
    );
}

#[test]
fn state_worker_accepts_missing_created_by() {
    let json = r#"{
        "teams": { "server": { "name": "server", "display_name": "Server" } },
        "workers": {
            "local": {
                "worker_id": "550e8400-e29b-41d4-a716-446655440099",
                "token_file": "/dev/null",
                "display_name": "Local Worker",
                "team": "server"
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    assert!(cfg.workers["local"].created_by.is_none());
    let v = cfg.validate();
    assert!(v.is_valid, "errors: {:?}", v.errors);
}

#[test]
fn state_worker_rejects_unknown_created_by() {
    let json = r#"{
        "teams": { "server": { "name": "server", "display_name": "Server" } },
        "workers": {
            "builder-1": {
                "worker_id": "550e8400-e29b-41d4-a716-446655440001",
                "token_file": "/dev/null",
                "display_name": "Builder",
                "team": "server",
                "created_by": "ghost"
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(!v.is_valid);
    assert!(
        v.errors.iter().any(|e| e
            .field
            .ends_with("550e8400-e29b-41d4-a716-446655440001.created_by")
            && e.message.contains("ghost")),
        "expected unknown created_by error, got: {:?}",
        v.errors
    );
}

#[test]
fn a_team_with_an_unknown_member_is_rejected() {
    let json = r#"{
        "teams": {
            "platform": {
                "name": "platform", "display_name": "Platform",
                "members": [{ "user": "ghost", "role": "Admin" }]
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(
        v.errors
            .iter()
            .any(|e| e.field == "teams.platform.members.ghost.user"),
        "{:?}",
        v.errors
    );
}

#[test]
fn a_project_grant_with_users_needs_a_role() {
    let json = r#"{
        "users": { "alice": { "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" } },
        "teams": { "platform": { "name": "platform", "display_name": "Platform" } },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME", "private_key_file": "/dev/null",
                "public": false, "created_by": "alice",
                "teams": [{ "team": "platform", "users": true, "workers": false }]
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(
        v.errors
            .iter()
            .any(|e| e.field == "projects.acme.teams.platform.role"),
        "{:?}",
        v.errors
    );
}

#[test]
fn an_unknown_owner_team_is_rejected() {
    let json = r#"{
        "users": { "alice": { "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" } },
        "projects": {
            "acme": {
                "name": "acme", "display_name": "ACME", "private_key_file": "/dev/null",
                "public": false, "created_by": "alice", "owner_team": "ghosts"
            }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(
        v.errors
            .iter()
            .any(|e| e.field == "projects.acme.owner_team"),
        "{:?}",
        v.errors
    );
}

#[test]
fn a_worker_belongs_to_a_team_or_to_projects() {
    let json = r#"{
        "teams": { "platform": { "name": "platform", "display_name": "Platform" } },
        "workers": {
            "both": { "worker_id": "w1", "projects": ["acme"], "team": "platform", "token_file": "/dev/null", "display_name": "Both" },
            "neither": { "worker_id": "w2", "projects": [], "token_file": "/dev/null", "display_name": "Neither" }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(
        v.errors.iter().any(|e| e.field == "workers.w1.team"),
        "{:?}",
        v.errors
    );
    assert!(
        v.errors.iter().any(|e| e.field == "workers.w2.projects"),
        "{:?}",
        v.errors
    );
}

#[test]
fn a_worker_of_an_unknown_team_is_rejected() {
    let json = r#"{
        "workers": { "w": { "worker_id": "w3", "team": "ghosts", "token_file": "/dev/null", "display_name": "W" } }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(
        v.errors.iter().any(|e| e.field == "workers.w3.team"),
        "{:?}",
        v.errors
    );
}

fn parse_state_configuration_with_one_cache_subscription(
    subscription: serde_json::Value,
) -> StateConfiguration {
    let mut cfg: serde_json::Value = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
    cfg["caches"]["main"]["projects"] = serde_json::json!([subscription]);
    serde_json::from_value(cfg).unwrap()
}

#[test]
fn declared_read_only_cache_subscription_with_sign_outputs_fails_state_validation() {
    let cfg = parse_state_configuration_with_one_cache_subscription(
        serde_json::json!({ "name": "acme", "mode": "ReadOnly", "sign_outputs": true }),
    );

    let v = cfg.validate();

    assert!(
        v.errors
            .iter()
            .any(|e| e.field == "caches.main.projects.acme.sign_outputs"),
        "{:?}",
        v.errors
    );
}

#[test]
fn read_only_cache_subscription_without_signing_passes_validation() {
    for subscription in [
        serde_json::json!({ "name": "acme", "mode": "ReadOnly" }),
        serde_json::json!({ "name": "acme", "mode": "ReadOnly", "sign_outputs": false }),
    ] {
        assert!(
            parse_state_configuration_with_one_cache_subscription(subscription)
                .validate()
                .is_valid
        );
    }
}

#[test]
fn cache_subscription_without_sign_outputs_signs_only_in_write_modes() {
    for (mode, signs) in [
        ("ReadWrite", true),
        ("WriteOnly", true),
        ("ReadOnly", false),
    ] {
        let cfg = parse_state_configuration_with_one_cache_subscription(
            serde_json::json!({ "name": "acme", "mode": mode }),
        );
        assert_eq!(
            cfg.caches["main"].projects[0].signs_project_outputs(),
            signs,
            "{mode}"
        );
    }
}

#[test]
fn cache_subscription_export_import_roundtrip_keeps_signing_value() {
    use gradient_entity::project_cache::{CacheSubscriptionMode, Model};

    for (mode, sign_outputs) in [
        (CacheSubscriptionMode::ReadOnly, true),
        (CacheSubscriptionMode::ReadOnly, false),
        (CacheSubscriptionMode::ReadWrite, false),
        (CacheSubscriptionMode::WriteOnly, true),
    ] {
        let row = Model {
            mode: mode.clone(),
            sign_outputs,
            ..Default::default()
        };
        let exported =
            crate::export::cache_subscription_row_to_state_cache_project(&row, "acme".into());
        let cfg = parse_state_configuration_with_one_cache_subscription(
            serde_json::to_value(&exported).unwrap(),
        );

        assert!(cfg.validate().is_valid, "{mode:?} {sign_outputs}");
        assert_eq!(
            cfg.caches["main"].projects[0].signs_project_outputs(),
            sign_outputs && mode.writes_build_outputs_to_cache(),
            "{mode:?} {sign_outputs}"
        );
    }
}

#[test]
fn a_start_evaluation_action_survives_export() {
    use gradient_entity::ids::TaskId;
    use gradient_types::actions::{ActionConfig, ActionType};
    use std::collections::HashMap;

    let deploy = TaskId::now_v7();
    let action = gradient_entity::task_action::Model {
        name: "evaluate-deploy".into(),
        action_type: ActionType::StartEvaluation,
        config: serde_json::to_value(ActionConfig::StartEvaluation { task: deploy }).unwrap(),
        events: serde_json::json!(["exec_job.completed"]),
        active: true,
        ..Default::default()
    };
    let task_name = HashMap::from([(deploy, "deploy".to_string())]);

    let exported =
        crate::export::export_action(&action, &task_name).expect("the action is exported");

    assert_eq!(exported.action_type, "start_evaluation");
    assert_eq!(exported.config["task"], "deploy");
    assert_eq!(exported.events, vec!["exec_job.completed".to_string()]);
}

#[test]
fn rejects_project_role_with_server_wide_create_project() {
    let json = r#"{
        "users": {
            "alice": { "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" }
        },
        "projects": {
            "acme": { "name": "acme", "display_name": "ACME", "private_key_file": "/dev/null", "public": false, "created_by": "alice" }
        },
        "roles": {
            "creator": { "name": "creator", "project": "acme", "permissions": ["viewProject", "createProject"] }
        }
    }"#;
    let cfg: StateConfiguration = serde_json::from_str(json).unwrap();
    let v = cfg.validate();
    assert!(
        v.errors
            .iter()
            .any(|e| e.field == "roles.creator.permissions"),
        "errors: {:?}",
        v.errors
    );
}

#[test]
fn state_file_api_key_with_project_entries_cannot_list_create_project_but_one_without_can() {
    let state_with_key = |project: &str| {
        let json = format!(
            r#"{{
            "users": {{
                "alice": {{ "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" }}
            }},
            "projects": {{
                "acme": {{ "name": "acme", "display_name": "ACME", "private_key_file": "/dev/null", "public": false, "created_by": "alice" }}
            }},
            "api_keys": {{
                "ci": {{ "name": "ci", "key_file": "/dev/null", "owned_by": "alice", "permissions": ["createProject"]{project} }}
            }}
        }}"#
        );
        serde_json::from_str::<StateConfiguration>(&json)
            .unwrap()
            .validate()
    };

    let pinned = state_with_key(r#", "projects": { "acme": ["viewProject"] }"#);
    let unpinned = state_with_key("");

    assert!(
        pinned
            .errors
            .iter()
            .any(|e| e.field == "api_keys.ci.permissions"),
        "errors: {:?}",
        pinned.errors
    );
    assert!(unpinned.is_valid, "errors: {:?}", unpinned.errors);
}

#[test]
fn rejects_use_superuser_rights_on_api_key_of_non_superuser_but_allows_superuser() {
    let state_with_owner = |superuser: bool| {
        let json = format!(
            r#"{{
            "users": {{
                "alice": {{ "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null", "superuser": {superuser} }}
            }},
            "api_keys": {{
                "admin": {{ "name": "admin", "key_file": "/dev/null", "owned_by": "alice", "permissions": ["readSuperuser"] }}
            }}
        }}"#
        );
        serde_json::from_str::<StateConfiguration>(&json)
            .unwrap()
            .validate()
    };

    let regular_owner = state_with_owner(false);
    let superuser_owner = state_with_owner(true);

    assert!(
        regular_owner
            .errors
            .iter()
            .any(|e| e.field == "api_keys.admin.permissions"),
        "errors: {:?}",
        regular_owner.errors
    );
    assert!(
        superuser_owner.is_valid,
        "errors: {:?}",
        superuser_owner.errors
    );
}

fn validate_state_with_alice_and_ci_api_key_json(
    api_key_json: &str,
) -> crate::validation::ValidationResult {
    let json = format!(
        r#"{{
        "users": {{
            "alice": {{ "username": "alice", "name": "Alice", "email": "a@x.io", "password_file": "/dev/null" }}
        }},
        "api_keys": {{
            "ci": {api_key_json}
        }}
    }}"#
    );
    serde_json::from_str::<StateConfiguration>(&json)
        .unwrap()
        .validate()
}

#[test]
fn state_api_key_with_unknown_cache_permission_is_rejected() {
    let unknown = validate_state_with_alice_and_ci_api_key_json(
        r#"{ "name": "ci", "key_file": "/dev/null", "owned_by": "alice", "cache_permissions": ["pushEverything"] }"#,
    );
    let cache_only = validate_state_with_alice_and_ci_api_key_json(
        r#"{ "name": "ci", "key_file": "/dev/null", "owned_by": "alice", "cache_permissions": ["readStore"] }"#,
    );

    assert!(
        unknown
            .errors
            .iter()
            .any(|e| e.field == "api_keys.ci.cache_permissions"),
        "errors: {:?}",
        unknown.errors
    );
    assert!(cache_only.is_valid, "errors: {:?}", cache_only.errors);
}

fn validate_state_with_alice_acme_main_and_ci_api_key_json(
    api_key_json: &str,
) -> crate::validation::ValidationResult {
    let mut cfg: StateConfiguration = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
    cfg.api_keys
        .insert("ci".into(), serde_json::from_str(api_key_json).unwrap());
    cfg.validate()
}

#[test]
fn state_api_key_with_entries_for_a_project_and_a_cache_is_valid() {
    let result = validate_state_with_alice_acme_main_and_ci_api_key_json(
        r#"{ "name": "ci", "key_file": "/dev/null", "owned_by": "alice", "projects": { "acme": ["triggerEvaluation"] }, "caches": { "main": ["readStore"] } }"#,
    );

    assert!(result.is_valid, "errors: {:?}", result.errors);
}

#[test]
fn state_api_key_entries_naming_unknown_targets_or_permissions_are_rejected() {
    for (entries, field) in [
        (
            r#""projects": { "nope": ["viewProject"] }"#,
            "api_keys.ci.projects.nope",
        ),
        (
            r#""projects": { "acme": ["createProject"] }"#,
            "api_keys.ci.projects.acme",
        ),
        (
            r#""caches": { "nope": ["readStore"] }"#,
            "api_keys.ci.caches.nope",
        ),
        (
            r#""caches": { "main": ["pushEverything"] }"#,
            "api_keys.ci.caches.main",
        ),
        (r#""caches": { "main": [] }"#, "api_keys.ci.caches.main"),
    ] {
        let result = validate_state_with_alice_acme_main_and_ci_api_key_json(&format!(
            r#"{{ "name": "ci", "key_file": "/dev/null", "owned_by": "alice", {entries} }}"#
        ));
        assert!(
            result.errors.iter().any(|e| e.field == field),
            "{entries}: errors: {:?}",
            result.errors
        );
    }
}

#[test]
fn state_project_and_cache_keys_hold_only_targets_inside_their_owner() {
    for (key, valid_field) in [
        (
            r#""owned_by": "project:acme", "projects": { "acme": ["triggerEvaluation"] }"#,
            None,
        ),
        (
            r#""owned_by": "cache:main", "caches": { "main": ["readStore"] }"#,
            None,
        ),
        (
            r#""owned_by": "project:nope", "projects": { "acme": ["viewProject"] }"#,
            Some("api_keys.ci.owned_by"),
        ),
        (
            r#""owned_by": "project:acme", "permissions": ["viewProject"]"#,
            Some("api_keys.ci.permissions"),
        ),
        (
            r#""owned_by": "cache:main", "cache_permissions": ["readStore"]"#,
            Some("api_keys.ci.permissions"),
        ),
        (
            r#""owned_by": "cache:main", "projects": { "acme": ["viewProject"] }"#,
            Some("api_keys.ci.projects.acme"),
        ),
    ] {
        let result = validate_state_with_alice_acme_main_and_ci_api_key_json(&format!(
            r#"{{ "name": "ci", "key_file": "/dev/null", {key} }}"#
        ));
        match valid_field {
            None => assert!(result.is_valid, "{key}: errors: {:?}", result.errors),
            Some(field) => assert!(
                result.errors.iter().any(|e| e.field == field),
                "{key}: errors: {:?}",
                result.errors
            ),
        }
    }
}

#[test]
fn state_api_keys_share_a_name_only_across_owners() {
    let with_second_key = |second: &str| {
        let mut cfg: StateConfiguration = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
        cfg.api_keys.insert(
            "alice-deploy".into(),
            serde_json::from_str(
                r#"{ "name": "deploy", "key_file": "/dev/null", "owned_by": "alice", "cache_permissions": ["readStore"] }"#,
            )
            .unwrap(),
        );
        cfg.api_keys
            .insert("acme-deploy".into(), serde_json::from_str(second).unwrap());
        cfg.validate()
    };

    let other_owner = with_second_key(
        r#"{ "name": "deploy", "key_file": "/dev/null", "owned_by": "project:acme", "projects": { "acme": ["viewProject"] } }"#,
    );
    let same_owner = with_second_key(
        r#"{ "name": "deploy", "key_file": "/dev/null", "owned_by": "alice", "cache_permissions": ["pushEverything"] }"#,
    );

    assert!(other_owner.is_valid, "errors: {:?}", other_owner.errors);
    let fields: Vec<&str> = same_owner.errors.iter().map(|e| e.field.as_str()).collect();
    assert!(
        fields.contains(&"api_keys.acme-deploy.cache_permissions"),
        "{fields:?}"
    );
    assert!(
        fields.iter().any(|field| field.ends_with("-deploy.name")),
        "{fields:?}"
    );
}

#[test]
fn state_api_key_with_the_removed_project_field_does_not_parse() {
    let parsed = serde_json::from_str::<crate::config::StateApiKey>(
        r#"{ "name": "ci", "key_file": "/dev/null", "owned_by": "alice", "project": "web", "permissions": ["viewProject"] }"#,
    );

    assert!(parsed.is_err());
}

#[test]
fn state_validation_accepts_max_upstream_caches_and_rejects_one_more() {
    let errors_with_upstream_count = |count: usize| {
        let upstream: crate::config::StateUpstream = serde_json::from_value(serde_json::json!({
            "type": "external",
            "display_name": "Public",
            "url": "https://public.example",
            "public_key": "public:key",
        }))
        .unwrap();
        let mut cfg: StateConfiguration = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
        cfg.caches.get_mut("main").unwrap().upstream_caches = vec![upstream; count];
        errors_of(&cfg)
            .into_iter()
            .filter(|(field, _)| field == "caches.main.upstream_caches")
            .count()
    };
    let limit = gradient_db::caches::upstream::MAX_UPSTREAM_CACHE_COUNT;

    assert_eq!(errors_with_upstream_count(limit), 0);
    assert_eq!(errors_with_upstream_count(limit + 1), 1);
}

#[test]
fn test_state_file_validation_accepts_external_upstream_credentials_as_none_basic_user_with_password_file_or_bearer_token_file_and_reports_one_error_for_incomplete_mixed_colon_containing_or_empty_user()
 {
    let validate_upstream = |credential: serde_json::Value| {
        let mut upstream = serde_json::json!({
            "type": "external",
            "display_name": "Private",
            "url": "https://private.example",
            "public_key": "private:key",
        });
        upstream
            .as_object_mut()
            .unwrap()
            .extend(credential.as_object().unwrap().clone());
        let mut cfg: StateConfiguration = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
        cfg.caches.get_mut("main").unwrap().upstream_caches =
            vec![serde_json::from_value(upstream).unwrap()];
        errors_of(&cfg)
            .into_iter()
            .filter(|(field, _)| field == "caches.main.upstream_caches.0")
            .count()
    };

    assert_eq!(validate_upstream(serde_json::json!({})), 0);
    assert_eq!(
        validate_upstream(
            serde_json::json!({ "basic_auth_user": "alice", "basic_auth_password_file": "/run/pw" })
        ),
        0
    );
    assert_eq!(
        validate_upstream(serde_json::json!({ "bearer_token_file": "/run/t" })),
        0
    );
    assert_eq!(
        validate_upstream(serde_json::json!({ "basic_auth_user": "alice" })),
        1
    );
    assert_eq!(
        validate_upstream(serde_json::json!({ "basic_auth_password_file": "/run/pw" })),
        1
    );
    assert_eq!(
        validate_upstream(serde_json::json!({
            "basic_auth_user": "alice",
            "basic_auth_password_file": "/run/pw",
            "bearer_token_file": "/run/t",
        })),
        1
    );
    assert_eq!(
        validate_upstream(
            serde_json::json!({ "basic_auth_user": "al:ice", "basic_auth_password_file": "/run/pw" })
        ),
        1
    );
    for empty_user in ["", "  "] {
        assert_eq!(
            validate_upstream(
                serde_json::json!({ "basic_auth_user": empty_user, "basic_auth_password_file": "/run/pw" })
            ),
            1,
            "{empty_user:?}"
        );
    }
}

#[test]
fn never_copy_to_cache_upstream_is_refused_with_credentials() {
    let errors_for = |credential: serde_json::Value| {
        let mut upstream = serde_json::json!({
            "type": "external",
            "display_name": "nixos",
            "url": "https://cache.example",
            "public_key": "cache:key",
            "never_copy_to_cache": true,
        });
        upstream
            .as_object_mut()
            .unwrap()
            .extend(credential.as_object().unwrap().clone());
        let mut cfg: StateConfiguration = serde_json::from_str(WITHOUT_OPTIONAL_FIELDS).unwrap();
        cfg.caches.get_mut("main").unwrap().upstream_caches =
            vec![serde_json::from_value(upstream).unwrap()];
        errors_of(&cfg)
            .into_iter()
            .filter(|(field, _)| field == "caches.main.upstream_caches.0.never_copy_to_cache")
            .count()
    };

    assert_eq!(
        [
            errors_for(serde_json::json!({})),
            errors_for(serde_json::json!({ "bearer_token_file": "/run/t" })),
            errors_for(
                serde_json::json!({ "basic_auth_user": "alice", "basic_auth_password_file": "/run/pw" })
            ),
        ],
        [0, 1, 1]
    );
}
