/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::{
    StateApiKey, StateCache, StateCacheMemberEntry, StateCacheProject, StateCacheRoleEntry,
    StateCacheTeam, StateConfiguration, StateFlakeInputOverride, StateGitHostConnection,
    StateHostLoginEntry, StateNewProjectGrant, StateProject, StateProjectMemberEntry,
    StateProjectTeam, StateRole, StateTask, StateTeam, StateTeamMember, StateTrigger,
    StateUpstream, StateUser, StateWorker,
};
use crate::ExternalIdentity;
use gradient_db::git_host_connections::GitHostConnectionOwnerByDatabaseId;
use gradient_entity::api::ApiKeyOwner;
use gradient_entity::cache_upstream::CacheUpstreamKind;
use gradient_entity::ids::*;
use gradient_entity::team_project::TeamGrantSource;
use gradient_entity::team_user::{TeamMemberSource, TeamRole};
use gradient_types::actions::{ActionConfig, ActionType};
use gradient_types::git_host::GitHostConnectionOwner;
use gradient_types::input::redact_credentials;
use gradient_types::permissions::{
    PermissionMask, cache_mask_to_vec, is_builtin_cache_role, is_builtin_role, mask_to_vec,
};
use gradient_types::triggers::TriggerConfig;
use gradient_util::http_base_url::upstream_cache_url_for_display_without_username_password_query_and_fragment;
use gradient_util::nix_literal::nix_string;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};
use std::collections::{BTreeMap, HashMap};

const SECRET_KEYS: &[&str] = &[
    "password_file",
    "private_key_file",
    "signing_key_file",
    "token_file",
    "key_file",
    "secret_file",
    "access_token_file",
    "webhook_url_file",
    "basic_auth_password_file",
    "bearer_token_file",
];

/// The scope of the export is the whole running system. Rows that an admin cannot write by hand
/// stay out. Those rows are `build-request` tasks, Gradient.CI connections, members that SSO groups
/// add and the built-in `Admin`/`Write`/`View` roles. Users are the exception. Only accounts from
/// the state file go into the export. Applying an export cannot take over registered accounts,
/// SCIM accounts, or accounts with an external sign-in. References to other accounts stay empty,
/// or an export removes them.
pub async fn export_state<C: ConnectionTrait>(db: &C) -> Result<StateConfiguration, DbErr> {
    let users = gradient_entity::user::Entity::find()
        .filter(
            gradient_entity::user::Column::AccountOrigin
                .eq(gradient_types::AccountOrigin::DeclaredInStateFile),
        )
        .filter(gradient_entity::user::Column::Active.eq(true))
        .all(db)
        .await?;
    let projects = gradient_entity::project::Entity::find().all(db).await?;
    let tasks = gradient_entity::task::Entity::find().all(db).await?;
    let caches = gradient_entity::cache::Entity::find().all(db).await?;
    let roles = gradient_entity::role::Entity::find().all(db).await?;
    let cache_roles = gradient_entity::cache_role::Entity::find().all(db).await?;
    let api_keys = gradient_entity::api::Entity::find().all(db).await?;
    let mut api_key_targets = gradient_db::api_keys::target_masks_of(
        db,
        &api_keys.iter().map(|k| k.id).collect::<Vec<_>>(),
    )
    .await?;
    let registrations = gradient_entity::worker_registration::Entity::find()
        .filter(gradient_entity::worker_registration::Column::GradientCi.eq(false))
        .all(db)
        .await?;
    let teams = gradient_entity::team::Entity::find().all(db).await?;
    let team_users = gradient_entity::team_user::Entity::find()
        .filter(gradient_entity::team_user::Column::Source.is_not_in([
            TeamMemberSource::ScimGroup,
            TeamMemberSource::SignInGroupSync,
        ]))
        .all(db)
        .await?;
    let team_projects = gradient_entity::team_project::Entity::find()
        .filter(
            gradient_entity::team_project::Column::GrantSource
                .is_in([TeamGrantSource::Manual, TeamGrantSource::State]),
        )
        .all(db)
        .await?;
    let team_caches = gradient_entity::team_cache::Entity::find().all(db).await?;
    let team_workers = gradient_entity::team_worker::Entity::find()
        .filter(gradient_entity::team_worker::Column::GradientCi.eq(false))
        .filter(gradient_entity::team_worker::Column::HostName.is_null())
        .all(db)
        .await?;
    let connections = gradient_entity::git_host_connection::Entity::find()
        .all(db)
        .await?;
    let project_users = gradient_entity::project_user::Entity::find()
        .all(db)
        .await?;
    let cache_users = gradient_entity::cache_user::Entity::find().all(db).await?;
    let identities = gradient_entity::user_identity::Entity::find()
        .order_by_asc(gradient_entity::user_identity::Column::Issuer)
        .all(db)
        .await?;
    let project_caches = gradient_entity::project_cache::Entity::find()
        .all(db)
        .await?;
    let all_upstream_caches = gradient_entity::cache_upstream::Entity::find()
        .all(db)
        .await?;
    let triggers = gradient_entity::task_trigger::Entity::find()
        .all(db)
        .await?;
    let actions = gradient_entity::task_action::Entity::find().all(db).await?;
    let overrides = gradient_entity::task_flake_input_override::Entity::find()
        .all(db)
        .await?;
    let managed_secrets = gradient_entity::project_secret::Entity::find()
        .filter(gradient_entity::project_secret::Column::Managed.eq(true))
        .all(db)
        .await?;
    let git_https_credentials = gradient_entity::project_git_https_credential::Entity::find()
        .all(db)
        .await?;
    let nix_channels = gradient_entity::project_nix_channel::Entity::find()
        .filter(gradient_entity::project_nix_channel::Column::Managed.eq(true))
        .all(db)
        .await?;

    let username = id_name_map(users.iter().map(|u| (u.id, u.username.clone())));
    let project_name = id_name_map(projects.iter().map(|o| (o.id, o.name.clone())));
    let cache_name = id_name_map(caches.iter().map(|c| (c.id, c.name.clone())));
    let role_name = id_name_map(roles.iter().map(|r| (r.id, r.name.clone())));
    let cache_role_name = id_name_map(cache_roles.iter().map(|r| (r.id, r.name.clone())));
    let connection_name = id_name_map(connections.iter().map(|c| (c.id, c.name.clone())));
    let team_name = id_name_map(teams.iter().map(|t| (t.id, t.name.clone())));

    let mut config = StateConfiguration {
        users: HashMap::new(),
        projects: HashMap::new(),
        tasks: HashMap::new(),
        caches: HashMap::new(),
        roles: HashMap::new(),
        api_keys: HashMap::new(),
        workers: HashMap::new(),
        local_worker: None,
        git_host_connections: HashMap::new(),
        teams: HashMap::new(),
        unknown_state_paths: Vec::new(),
        duplicate_entry_errors: Vec::new(),
        server_team_auto_added: false,
    };

    for u in &users {
        config.users.insert(
            u.username.clone(),
            StateUser {
                username: u.username.clone(),
                name: u.name.clone(),
                email: u.email.clone(),
                existing_account_id: Some(u.id.to_string()),
                password_file: None,
                email_verified: u.email_verified,
                superuser: u.superuser,
                sign_in_identities: identities
                    .iter()
                    .filter(|identity| identity.user == u.id)
                    .map(|identity| ExternalIdentity {
                        issuer: identity.issuer.clone(),
                        subject: identity.subject.clone(),
                    })
                    .collect(),
            },
        );
    }

    for o in &projects {
        let members = export_declared_memberships(
            project_users.iter().filter(|member| member.project == o.id),
            |member| {
                Some(StateProjectMemberEntry {
                    user: username.get(&member.user)?.clone(),
                    role: role_name.get(&member.role)?.clone(),
                })
            },
        );
        let teams = team_projects
            .iter()
            .filter(|g| g.project == o.id)
            .filter_map(|g| {
                Some(StateProjectTeam {
                    team: team_name.get(&g.team)?.clone(),
                    role: g.role.and_then(|role| role_name.get(&role).cloned()),
                    users: g.includes_users,
                    workers: g.includes_workers,
                })
            })
            .collect();
        let mut project = export_project(o, &username, members, teams);
        project.owner_team = o.owner_team.and_then(|team| team_name.get(&team).cloned());
        project.secret_files = managed_secrets
            .iter()
            .filter(|s| s.project == o.id)
            .map(|s| (s.name.clone(), String::new()))
            .collect();
        project.git_https_credentials = git_https_credentials
            .iter()
            .filter(|credential| credential.project == o.id)
            .map(|credential| StateHostLoginEntry {
                host: credential.host.clone(),
                username: credential.username.clone(),
                password_file: String::new(),
            })
            .collect();
        let channels: BTreeMap<String, String> = nix_channels
            .iter()
            .filter(|channel| channel.project == o.id)
            .map(|channel| (channel.name.clone(), channel.url.clone()))
            .collect();
        project.nix_channels = (!channels.is_empty()).then_some(channels);
        config.projects.insert(o.name.clone(), project);
    }

    let task_name: HashMap<TaskId, String> = tasks.iter().map(|t| (t.id, t.name.clone())).collect();
    for p in &tasks {
        if p.managed && p.name == "build-request" {
            continue;
        }
        let task_triggers: Vec<StateTrigger> = triggers
            .iter()
            .filter(|t| t.task == p.id)
            .filter_map(export_trigger)
            .collect();
        let task_actions = actions
            .iter()
            .filter(|a| a.task == p.id)
            .filter_map(|a| export_action(a, &task_name))
            .collect();
        let flake_input_overrides = overrides
            .iter()
            .filter(|o| o.task == p.id)
            .map(|o| {
                (
                    o.input_name.clone(),
                    StateFlakeInputOverride {
                        url: o
                            .url
                            .as_deref()
                            .map(|url| redact_credentials(url).into_owned()),
                        keep_url: o.url.is_none(),
                    },
                )
            })
            .collect();
        let mut task = export_task(p, &project_name, &username);
        task.git_host_connection = p
            .git_host_connection
            .and_then(|id| connection_name.get(&id).cloned());
        task.triggers = (!task_triggers.is_empty()).then_some(task_triggers);
        task.flake_input_overrides = flake_input_overrides;
        task.actions = task_actions;
        config.tasks.insert(p.name.clone(), task);
    }

    for c in &caches {
        let projects = project_caches
            .iter()
            .filter(|oc| oc.cache == c.id)
            .filter_map(|oc| {
                Some(cache_subscription_row_to_state_cache_project(
                    oc,
                    project_name.get(&oc.project)?.clone(),
                ))
            })
            .collect();
        let upstream_caches = all_upstream_caches
            .iter()
            .filter(|u| u.cache == c.id)
            .filter_map(|u| export_upstream(u, &cache_name))
            .collect();
        let roles = cache_roles
            .iter()
            .filter(|r| r.cache == Some(c.id) && !is_builtin_cache_role(r.id))
            .map(|r| StateCacheRoleEntry {
                name: r.name.clone(),
                permissions: cache_mask_to_vec(r.permission)
                    .into_iter()
                    .map(|p| p.as_wire_name().to_string())
                    .collect(),
            })
            .collect();
        let members =
            export_declared_memberships(cache_users.iter().filter(|cu| cu.cache == c.id), |cu| {
                Some(StateCacheMemberEntry {
                    user: username.get(&cu.user)?.clone(),
                    role: cache_role_name.get(&cu.role)?.clone(),
                })
            });
        let teams = team_caches
            .iter()
            .filter(|g| g.cache == c.id)
            .filter_map(|g| {
                Some(StateCacheTeam {
                    team: team_name.get(&g.team)?.clone(),
                    role: cache_role_name.get(&g.role)?.clone(),
                })
            })
            .collect();
        config.caches.insert(
            c.name.clone(),
            StateCache {
                name: c.name.clone(),
                display_name: c.display_name.clone(),
                id: Some(c.id.to_string()),
                description: opt(&c.description),
                active: c.active,
                priority: c.priority,
                local_priority: c.local_priority,
                max_storage_gb: c.max_storage_gb,
                pull_through: c.pull_through,
                signing_key_file: String::new(),
                projects,
                upstream_caches,
                public: c.public,
                created_by: c
                    .created_by
                    .map(|user| name_or_blank(&username, user))
                    .unwrap_or_default(),
                roles,
                members,
                teams,
                owner_team: c.owner_team.and_then(|team| team_name.get(&team).cloned()),
            },
        );
    }

    for t in &teams {
        config.teams.insert(
            t.name.clone(),
            export_team(t, &team_users, &username, &role_name),
        );
    }

    for r in &roles {
        let Some(project_id) = r.project else {
            continue;
        };
        if is_builtin_role(r.id) {
            continue;
        }
        config.roles.insert(
            r.name.clone(),
            StateRole {
                name: r.name.clone(),
                id: Some(r.id.to_string()),
                project: name_or_blank(&project_name, project_id),
                permissions: mask_to_vec(r.permission)
                    .into_iter()
                    .map(|p| p.as_wire_name().to_string())
                    .collect(),
            },
        );
    }

    let mut exported_api_keys = Vec::new();
    for k in &api_keys {
        let (None, Some(owner)) = (k.revoked_at, k.owner()) else {
            continue;
        };
        let targets = api_key_targets.remove(&k.id).unwrap_or_default();
        exported_api_keys.push(StateApiKey {
            name: k.name.clone(),
            key_file: String::new(),
            owned_by: format_owned_by(owner, &username, &project_name, &cache_name),
            permissions: permission_wire_names(k.permission),
            cache_permissions: cache_permission_wire_names(k.cache_permission),
            projects: targets
                .projects
                .into_iter()
                .filter_map(|(id, mask)| {
                    Some((project_name.get(&id)?.clone(), permission_wire_names(mask)))
                })
                .collect(),
            caches: targets
                .caches
                .into_iter()
                .filter_map(|(id, mask)| {
                    Some((
                        cache_name.get(&id)?.clone(),
                        cache_permission_wire_names(mask),
                    ))
                })
                .collect(),
        });
    }
    config.api_keys = exported_api_keys
        .iter()
        .map(|key| (unique_api_key_name(key, &exported_api_keys), key.clone()))
        .collect();

    let mut worker_projects: HashMap<String, Vec<String>> = HashMap::new();
    for reg in &registrations {
        if let Some(project) = project_name.get(&reg.peer_id) {
            worker_projects
                .entry(reg.worker_id.clone())
                .or_default()
                .push(project.clone());
        }
    }
    let mut seen_worker: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for reg in &registrations {
        if !seen_worker.insert(reg.worker_id.as_str()) {
            continue;
        }
        config.workers.insert(
            reg.worker_id.clone(),
            StateWorker {
                worker_id: reg.worker_id.clone(),
                url: reg.url.clone(),
                projects: worker_projects.remove(&reg.worker_id).unwrap_or_default(),
                token_file: String::new(),
                display_name: reg.display_name.clone(),
                created_by: reg.created_by.and_then(|id| username.get(&id).cloned()),
                enable_network: reg.enable_network,
                enable_secrets: reg.enable_secrets,
                enable_exec: reg.enable_exec,
                enable_eval: reg.enable_eval,
                enable_build: reg.enable_build,
                team: None,
                enabled: reg.active,
            },
        );
    }

    for worker in &team_workers {
        config.workers.insert(
            worker.worker_id.clone(),
            export_team_worker(worker, &team_name, &username),
        );
    }

    for c in &connections {
        let owner = match GitHostConnectionOwnerByDatabaseId::of(c) {
            GitHostConnectionOwnerByDatabaseId::Instance => GitHostConnectionOwner::Instance,
            GitHostConnectionOwnerByDatabaseId::Team(id) => GitHostConnectionOwner::Team {
                name: name_or_blank(&team_name, id),
            },
            GitHostConnectionOwnerByDatabaseId::Project(id) => GitHostConnectionOwner::Project {
                name: name_or_blank(&project_name, id),
            },
        };
        config.git_host_connections.insert(
            build_exported_git_host_connection_label(&owner, &c.name),
            StateGitHostConnection {
                id: Some(c.id.to_string()),
                name: c.name.clone(),
                display_name: Some(c.display_name.clone()),
                owner: owner.to_string(),
                git_host_type: c.git_host_type.as_path_segment().to_string(),
                secret_file: None,
                base_url: c.base_url.clone(),
                allowed_repository_hosts: c.allowed_repository_hosts.clone(),
                access_token_file: None,
                oauth2_sign_in: c.oauth2_sign_in,
                receives_events: c.receives_events,
                reports_status: Some(c.reports_status),
                installation_id: c.github_installation_id,
                account_login: c.account_login.clone(),
                auto_add_project: c
                    .auto_add_project_id
                    .map(|id| name_or_blank(&project_name, id)),
                auto_add_task_defaults: (c.auto_add_task_defaults
                    != gradient_types::git_host::AutoAddedTaskDefaults::default())
                .then(|| c.auto_add_task_defaults.clone().into()),
                created_by: c
                    .created_by
                    .map(|user| name_or_blank(&username, user))
                    .unwrap_or_default(),
            },
        );
    }

    Ok(config)
}

fn build_exported_git_host_connection_label(owner: &GitHostConnectionOwner, name: &str) -> String {
    match owner {
        GitHostConnectionOwner::Instance => name.to_owned(),
        GitHostConnectionOwner::Team { name: owner }
        | GitHostConnectionOwner::Project { name: owner } => {
            format!("{owner}-{name}")
        }
    }
}

fn permission_wire_names(mask: PermissionMask) -> Vec<String> {
    mask_to_vec(mask)
        .into_iter()
        .map(|p| p.as_wire_name().to_string())
        .collect()
}

fn cache_permission_wire_names(mask: PermissionMask) -> Vec<String> {
    cache_mask_to_vec(mask)
        .into_iter()
        .map(|p| p.as_wire_name().to_string())
        .collect()
}

fn export_declared_memberships<M, E>(
    memberships: impl Iterator<Item = M>,
    export: impl Fn(M) -> Option<E>,
) -> Option<Vec<E>> {
    let memberships: Vec<M> = memberships.collect();
    let is_empty = memberships.is_empty();
    let declared: Vec<E> = memberships.into_iter().filter_map(export).collect();
    (is_empty || !declared.is_empty()).then_some(declared)
}

fn export_project(
    project: &gradient_entity::project::Model,
    username: &HashMap<UserId, String>,
    members: Option<Vec<StateProjectMemberEntry>>,
    teams: Vec<StateProjectTeam>,
) -> StateProject {
    StateProject {
        name: project.name.clone(),
        display_name: project.display_name.clone(),
        id: Some(project.id.to_string()),
        description: opt(&project.description),
        private_key_file: String::new(),
        secret_files: Default::default(),
        git_https_credentials: Vec::new(),
        git_credential_hosts: Some(project.git_credential_hosts.clone()),
        public: project.public,
        hide_build_requests: project.hide_build_requests,
        allow_exec_in_build_requests: project.allow_exec_in_build_requests,
        enable_nix_channels: project.enable_nix_channels,
        nix_channels: None,
        created_by: project
            .created_by
            .map(|user| name_or_blank(username, user))
            .unwrap_or_default(),
        members,
        teams,
        owner_team: None,
    }
}

fn export_task(
    task: &gradient_entity::task::Model,
    project_name: &HashMap<ProjectId, String>,
    username: &HashMap<UserId, String>,
) -> StateTask {
    StateTask {
        name: task.name.clone(),
        project: name_or_blank(project_name, task.project),
        display_name: task.display_name.clone(),
        id: Some(task.id.to_string()),
        description: opt(&task.description),
        repository: redact_credentials(&task.repository).into_owned(),
        wildcard: task
            .wildcard
            .split(',')
            .map(|pattern| pattern.trim().to_owned())
            .collect(),
        active: task.active,
        created_by: task
            .created_by
            .map(|user| name_or_blank(username, user))
            .unwrap_or_default(),
        keep_evaluations: task.keep_evaluations,
        triggers: None,
        concurrency: task.concurrency,
        wait_for_workers: task.wait_for_workers,
        retry_failed_builds: task.retry_failed_builds,
        sign_outputs: task.sign_outputs,
        multi_node_evaluation: task.multi_node_evaluation,
        exec_enabled: task.exec_enabled,
        only_evaluate: task.only_evaluate,
        restrict_evaluation_fetches: task.restrict_evaluation_fetches,
        extra_allowed_uri_prefixes: task.extra_allowed_uri_prefixes.clone(),
        flake_input_overrides: HashMap::new(),
        actions: Vec::new(),
        git_host_connection: None,
        report_status: task.report_status,
        kind: task.kind,
        channel_branch: task.channel_branch.clone(),
    }
}

fn export_team(
    team: &gradient_entity::team::Model,
    members: &[gradient_entity::team_user::Model],
    username: &HashMap<UserId, String>,
    role_name: &HashMap<RoleId, String>,
) -> StateTeam {
    StateTeam {
        name: team.name.clone(),
        id: Some(team.id.to_string()),
        display_name: team.display_name.clone(),
        members: members
            .iter()
            .filter(|m| m.team == team.id)
            .filter_map(|m| {
                Some(StateTeamMember {
                    user: username.get(&m.user)?.clone(),
                    role: match m.role {
                        TeamRole::Admin => "Admin",
                        TeamRole::Member => "Member",
                    }
                    .to_string(),
                })
            })
            .collect(),
        oidc_group: team.oidc_group.clone(),
        scim_group: team.scim_group.clone(),
        new_projects: StateNewProjectGrant {
            users: team.new_project_users,
            workers: team.new_project_workers,
            role: team
                .new_project_role
                .and_then(|role| role_name.get(&role).cloned()),
        },
    }
}

fn export_team_worker(
    worker: &gradient_entity::team_worker::Model,
    team_name: &HashMap<TeamId, String>,
    username: &HashMap<UserId, String>,
) -> StateWorker {
    StateWorker {
        worker_id: worker.worker_id.clone(),
        url: worker.url.clone(),
        projects: Vec::new(),
        team: team_name.get(&worker.team).cloned(),
        token_file: String::new(),
        display_name: worker.display_name.clone(),
        created_by: worker.created_by.and_then(|id| username.get(&id).cloned()),
        enable_network: worker.enable_network,
        enable_secrets: worker.enable_secrets,
        enable_exec: worker.enable_exec,
        enable_eval: worker.enable_eval,
        enable_build: worker.enable_build,
        enabled: worker.active,
    }
}

pub(crate) fn export_trigger(t: &gradient_entity::task_trigger::Model) -> Option<StateTrigger> {
    let cfg = TriggerConfig::parse_row(t.trigger_type, &t.config).ok()?;
    let mut config = cfg.to_db_json();
    if let serde_json::Value::Object(fields) = &mut config {
        fields.retain(|_, value| !value.is_null());
    }
    Some(StateTrigger {
        trigger_type: cfg.trigger_type(),
        config,
        active: t.active,
        is_default: t.is_default,
        secret_file: None,
        id: Some(t.id.to_string()),
    })
}

fn enum_str<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

pub(crate) fn export_action(
    a: &gradient_entity::task_action::Model,
    task_name: &HashMap<TaskId, String>,
) -> Option<super::StateAction> {
    let cfg: ActionConfig = serde_json::from_value(a.config.clone()).ok()?;
    let events: Vec<String> = serde_json::from_value(a.events.clone()).unwrap_or_default();
    let (action_type, config) = match cfg {
        ActionConfig::SendMail {
            recipients,
            subject_template,
        } => {
            let mut c = serde_json::Map::new();
            c.insert("recipients".into(), recipients.into());
            if let Some(s) = subject_template {
                c.insert("subject_template".into(), s.into());
            }
            (ActionType::SendMail, c)
        }
        ActionConfig::SendWebRequest { url, .. } => {
            let mut c = serde_json::Map::new();
            c.insert("url".into(), url.into());
            (ActionType::SendWebRequest, c)
        }
        ActionConfig::OpenPr {
            generator,
            granularity,
            verify_gate,
            branch_pattern,
            title_template,
            body_template,
            update_existing,
        } => {
            let mut c = serde_json::Map::new();
            c.insert("generator".into(), enum_str(&generator).into());
            c.insert("granularity".into(), enum_str(&granularity).into());
            c.insert("verify_gate".into(), enum_str(&verify_gate).into());
            c.insert("branch_pattern".into(), branch_pattern.into());
            c.insert(
                "title_template".into(),
                title_template
                    .map(Into::into)
                    .unwrap_or(serde_json::Value::Null),
            );
            c.insert(
                "body_template".into(),
                body_template
                    .map(Into::into)
                    .unwrap_or(serde_json::Value::Null),
            );
            c.insert("update_existing".into(), update_existing.into());
            (ActionType::OpenPr, c)
        }
        ActionConfig::SendMatrixMessage {
            homeserver,
            room_id,
            ..
        } => {
            let mut c = serde_json::Map::new();
            c.insert("homeserver".into(), homeserver.into());
            c.insert("room_id".into(), room_id.into());
            (ActionType::SendMatrixMessage, c)
        }
        ActionConfig::SendSlackMessage { .. } => {
            (ActionType::SendSlackMessage, serde_json::Map::new())
        }
        ActionConfig::StartEvaluation { task } => {
            let mut c = serde_json::Map::new();
            c.insert("task".into(), task_name.get(&task).cloned()?.into());
            (ActionType::StartEvaluation, c)
        }
    };
    Some(super::StateAction {
        name: a.name.clone(),
        action_type: action_type.as_str().to_string(),
        active: a.active,
        events,
        config: serde_json::Value::Object(config),
    })
}

pub(crate) fn cache_subscription_row_to_state_cache_project(
    subscription: &gradient_entity::project_cache::Model,
    project_name: String,
) -> StateCacheProject {
    let subscription_mode_writes_build_outputs = subscription.mode.writes_build_outputs_to_cache();
    let cache_signs_outputs = subscription.sign_outputs && subscription_mode_writes_build_outputs;
    StateCacheProject {
        name: project_name,
        mode: subscription.mode.clone(),
        sign_outputs: (cache_signs_outputs != subscription_mode_writes_build_outputs)
            .then_some(cache_signs_outputs),
    }
}

fn export_upstream(
    u: &gradient_entity::cache_upstream::Model,
    cache_name: &HashMap<CacheId, String>,
) -> Option<StateUpstream> {
    match u.kind {
        CacheUpstreamKind::Internal => Some(StateUpstream::Internal {
            cache_name: cache_name.get(&u.upstream_cache?)?.clone(),
            display_name: Some(u.display_name.clone()),
            mode: u.mode.clone(),
            active: u.active,
        }),
        CacheUpstreamKind::Http => Some(StateUpstream::External {
            display_name: u.display_name.clone(),
            url: upstream_cache_url_for_display_without_username_password_query_and_fragment(
                u.url.as_deref()?,
            )?
            .url,
            public_key: u.public_key.clone()?,
            http1_only: u.http1_only,
            never_copy_to_cache: u.never_copy_to_cache,
            active: u.active,
            basic_auth_user: None,
            basic_auth_password_file: None,
            bearer_token_file: None,
        }),
        // GradientProto upstream caches have no `state` representation yet.
        CacheUpstreamKind::GradientProto => None,
    }
}

fn id_name_map<K: Eq + std::hash::Hash>(
    pairs: impl Iterator<Item = (K, String)>,
) -> HashMap<K, String> {
    pairs.collect()
}

fn name_or_blank<K: Eq + std::hash::Hash>(map: &HashMap<K, String>, id: K) -> String {
    map.get(&id).cloned().unwrap_or_default()
}

fn opt(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

pub fn redact(config: &StateConfiguration) -> serde_json::Value {
    let mut value = serde_json::to_value(config).unwrap_or(serde_json::Value::Null);
    redact_value(&mut value);
    value
}

fn redact_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if SECRET_KEYS.contains(&k.as_str()) {
                    *v = serde_json::Value::Null;
                } else {
                    redact_value(v);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_value),
        _ => {}
    }
}

pub fn to_nix(value: &serde_json::Value) -> String {
    let mut out = String::from(
        "# Generated by `GET /admin/state`. Secret `*_file` fields are null and\n\
         # must be filled in with the credential paths on your host.\n",
    );
    render_nix(value, 0, &mut out);
    out.push('\n');
    out
}

fn render_nix(value: &serde_json::Value, indent: usize, out: &mut String) {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        serde_json::Value::Number(n) => out.push_str(&n.to_string()),
        serde_json::Value::String(s) => out.push_str(&nix_string(s)),
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[ ]");
                return;
            }
            out.push_str("[\n");
            let pad = "  ".repeat(indent + 1);
            for item in items {
                out.push_str(&pad);
                render_nix(item, indent + 1, out);
                out.push('\n');
            }
            out.push_str(&"  ".repeat(indent));
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{ }");
                return;
            }
            out.push_str("{\n");
            let pad = "  ".repeat(indent + 1);
            for (k, v) in map {
                out.push_str(&pad);
                out.push_str(&nix_key(k));
                out.push_str(" = ");
                render_nix(v, indent + 1, out);
                out.push_str(";\n");
            }
            out.push_str(&"  ".repeat(indent));
            out.push('}');
        }
    }
}

fn nix_key(key: &str) -> String {
    let simple = !key.is_empty()
        && key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if simple {
        key.to_string()
    } else {
        nix_string(key)
    }
}

fn format_owned_by(
    owner: ApiKeyOwner,
    username: &HashMap<UserId, String>,
    project_name: &HashMap<ProjectId, String>,
    cache_name: &HashMap<CacheId, String>,
) -> String {
    match owner {
        ApiKeyOwner::User(user) => name_or_blank(username, user),
        ApiKeyOwner::Project(project) => {
            format!("project:{}", name_or_blank(project_name, project))
        }
        ApiKeyOwner::Cache(cache) => format!("cache:{}", name_or_blank(cache_name, cache)),
    }
}

fn unique_api_key_name(key: &StateApiKey, exported_keys: &[StateApiKey]) -> String {
    let name_is_shared = exported_keys
        .iter()
        .filter(|other| other.name == key.name)
        .nth(1)
        .is_some();
    if name_is_shared {
        format!("{}-{}", key.owned_by.replace(':', "-"), key.name)
    } else {
        key.name.clone()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn keys_without_user_export_their_project_or_cache_as_owner() {
        let (project, cache) = (ProjectId::now_v7(), CacheId::now_v7());
        let project_name = HashMap::from([(project, "acme".to_string())]);
        let cache_name = HashMap::from([(cache, "main".to_string())]);
        let owned_by =
            |owner| super::format_owned_by(owner, &HashMap::new(), &project_name, &cache_name);

        assert_eq!(owned_by(ApiKeyOwner::Project(project)), "project:acme");
        assert_eq!(owned_by(ApiKeyOwner::Cache(cache)), "cache:main");
    }

    #[test]
    fn exported_keys_sharing_a_name_get_their_owner_as_prefix() {
        let key = |owned_by: &str, name: &str| StateApiKey {
            name: name.to_string(),
            key_file: String::new(),
            owned_by: owned_by.to_string(),
            permissions: vec![],
            cache_permissions: vec![],
            projects: Default::default(),
            caches: Default::default(),
        };
        let keys = vec![
            key("alice", "deploy"),
            key("project:acme", "deploy"),
            key("cache:main", "push"),
        ];

        let mut attributes: Vec<String> = keys
            .iter()
            .map(|k| super::unique_api_key_name(k, &keys))
            .collect();
        attributes.sort();

        assert_eq!(attributes, ["alice-deploy", "project-acme-deploy", "push"]);
    }

    use super::*;
    use gradient_types::triggers::TriggerType;
    use serde_json::json;

    #[test]
    fn export_team_worker_names_its_team() {
        let team = TeamId::now_v7();
        let user = UserId::now_v7();
        let worker = gradient_entity::team_worker::Model {
            team,
            worker_id: "tw-1".to_string(),
            token_hash: "hash".to_string(),
            url: Some("https://tw.example".to_string()),
            display_name: "Team Worker".to_string(),
            enable_network: true,
            enable_secrets: true,
            enable_exec: true,
            enable_eval: false,
            enable_build: true,
            active: true,
            created_by: Some(user),
            ..Default::default()
        };
        let team_name = HashMap::from([(team, "platform".to_string())]);
        let username = HashMap::from([(user, "alice".to_string())]);

        let sw = export_team_worker(&worker, &team_name, &username);

        assert_eq!(sw.team, Some("platform".to_string()));
        assert!(sw.projects.is_empty());
        assert!(sw.enabled);
        assert!(!sw.enable_eval);
        assert_eq!(sw.created_by, Some("alice".to_string()));
        assert!(sw.token_file.is_empty());
    }

    #[test]
    fn exec_enabled_of_a_task_survives_export_round_trip() {
        let task = gradient_entity::task::Model {
            name: "web".into(),
            exec_enabled: true,
            ..Default::default()
        };

        let exported = export_task(&task, &HashMap::new(), &HashMap::new());
        let reread: StateTask =
            serde_json::from_value(serde_json::to_value(&exported).unwrap()).unwrap();
        assert!(reread.exec_enabled);
    }

    #[test]
    fn wildcard_of_a_task_exports_as_a_list_of_patterns() {
        let task = gradient_entity::task::Model {
            name: "web".into(),
            wildcard: "packages.**,!packages.x86_64-linux.broken".into(),
            ..Default::default()
        };

        let exported =
            serde_json::to_value(export_task(&task, &HashMap::new(), &HashMap::new())).unwrap();
        assert_eq!(
            exported["wildcard"],
            serde_json::json!(["packages.**", "!packages.x86_64-linux.broken"])
        );
    }

    #[test]
    fn restrict_evaluation_fetches_and_extra_allowed_uri_prefixes_of_a_task_survive_export_round_trip()
     {
        let task = gradient_entity::task::Model {
            name: "web".into(),
            restrict_evaluation_fetches: true,
            extra_allowed_uri_prefixes: vec!["https://example.com/archives".into()],
            ..Default::default()
        };

        let exported = export_task(&task, &HashMap::new(), &HashMap::new());
        let reread: StateTask =
            serde_json::from_value(serde_json::to_value(&exported).unwrap()).unwrap();
        assert!(reread.restrict_evaluation_fetches);
        assert_eq!(
            reread.extra_allowed_uri_prefixes,
            ["https://example.com/archives"]
        );
    }

    #[test]
    fn test_inactive_upstream_cache_state_export_url_has_no_user_password_or_query() {
        let upstream = gradient_entity::cache_upstream::Model {
            kind: CacheUpstreamKind::Http,
            url: Some("https://alice:secret@cache.example/prefix?token=x".into()),
            public_key: Some("cache.example-1:abc".into()),
            active: false,
            ..Default::default()
        };

        let Some(StateUpstream::External { url, .. }) = export_upstream(&upstream, &HashMap::new())
        else {
            panic!("the external upstream cache is exported");
        };
        assert_eq!(url, "https://cache.example/prefix");
    }

    #[test]
    fn disabled_http1_only_upstream_survives_export_round_trip() {
        let upstream = gradient_entity::cache_upstream::Model {
            kind: CacheUpstreamKind::Http,
            url: Some("https://cache.nixos.org".into()),
            public_key: Some("cache.nixos.org-1:abc".into()),
            http1_only: true,
            never_copy_to_cache: true,
            active: false,
            ..Default::default()
        };

        let exported = export_upstream(&upstream, &HashMap::new()).unwrap();
        let reread: StateUpstream =
            serde_json::from_value(serde_json::to_value(&exported).unwrap()).unwrap();
        assert!(matches!(
            reread,
            StateUpstream::External {
                active: false,
                http1_only: true,
                never_copy_to_cache: true,
                ..
            }
        ));

        let declared: StateUpstream = serde_json::from_value(json!({
            "type": "external",
            "display_name": "nixos",
            "url": "https://cache.nixos.org",
            "public_key": "cache.nixos.org-1:abc",
        }))
        .unwrap();
        assert!(matches!(
            declared,
            StateUpstream::External {
                active: true,
                http1_only: false,
                never_copy_to_cache: false,
                ..
            }
        ));
    }

    #[test]
    fn test_export_state_writes_trigger_id_and_null_secret_file_for_post_request_trigger() {
        let trigger = gradient_entity::task_trigger::Model {
            id: TaskTriggerId::now_v7(),
            trigger_type: TriggerType::PostRequest,
            config: json!({ "branch": "main" }),
            encrypted_secret: Some("ciphertext".into()),
            ..Default::default()
        };

        let exported = serde_json::to_value(export_trigger(&trigger).unwrap()).unwrap();

        assert_eq!(exported["id"], trigger.id.to_string());
        assert!(exported["secret_file"].is_null(), "{exported}");
        assert_eq!(
            exported["config"],
            json!({ "branch": "main", "include_paths": [], "exclude_paths": [] })
        );
        assert!(!exported.to_string().contains("ciphertext"), "{exported}");
    }

    #[test]
    fn redact_nulls_secret_files_at_any_depth() {
        let mut v = json!({
            "users": { "alice": { "username": "alice", "password_file": "/etc/pw" } },
            "caches": { "main": { "signing_key_file": "/etc/key", "name": "main" } },
            "workers": { "w1": { "token_file": "/etc/tok" } }
        });
        redact_value(&mut v);
        assert!(v["users"]["alice"]["password_file"].is_null());
        assert!(v["caches"]["main"]["signing_key_file"].is_null());
        assert!(v["workers"]["w1"]["token_file"].is_null());
        assert_eq!(v["users"]["alice"]["username"], "alice");
    }

    #[test]
    fn nix_key_quotes_non_identifiers() {
        assert_eq!(nix_key("alice"), "alice");
        assert_eq!(nix_key("build-request"), "build-request");
        assert_eq!(nix_key("123e4567-uuid"), "\"123e4567-uuid\"");
        assert_eq!(nix_key("with space"), "\"with space\"");
    }

    #[test]
    fn to_nix_renders_nested_structure() {
        let v = json!({
            "users": {
                "alice": {
                    "username": "alice",
                    "superuser": true,
                    "password_file": null,
                    "tags": ["a", "b"]
                }
            },
            "empty": {}
        });
        let nix = to_nix(&v);
        assert!(nix.contains("users = {"));
        assert!(nix.contains("alice = {"));
        assert!(nix.contains("superuser = true;"));
        assert!(nix.contains("password_file = null;"));
        assert!(nix.contains("tags = [\n"));
        assert!(nix.contains("empty = { };"));
        assert!(nix.starts_with("# Generated by"));
    }

    #[test]
    fn to_nix_renders_empty_state() {
        let v = json!({});
        let nix = to_nix(&v);
        assert!(nix.contains("{ }"));
    }
}
