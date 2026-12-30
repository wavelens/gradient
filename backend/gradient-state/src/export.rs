/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::{
    CustomLicenseConfig, FilePatternConfig, LockFileReaderConfig, ManufacturerConfig,
    ProductConfig, SbomConfig, StateApiKey, StateCache, StateCacheMemberEntry, StateCacheProject,
    StateCacheRoleEntry, StateCacheTeam, StateConfiguration, StateFlakeInputOverride,
    StateGitHostConnection, StateHostLoginEntry, StateNewProjectGrant, StateProject,
    StateProjectMemberEntry, StateProjectTeam, StateRole, StateTask, StateTaskRepoEntry, StateTeam,
    StateTeamMember, StateTrigger, StateUpstream, StateUser, StateWorker,
};
use crate::ExternalIdentity;
use gradient_db::git_host_connections::GitHostConnectionOwnerByDatabaseId;
use gradient_db::sbom::settings_reads::load_all_project_lock_file_readers_by_name;
use gradient_entity::api::ApiKeyOwner;
use gradient_entity::cache_upstream::{CacheUpstreamKind, UpstreamCredentialScheme};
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
use gradient_types::{
    CCustomLicense, CProduct, CProjectFilePattern, ECustomLicense, EManufacturer, EProduct,
    EProjectFilePattern, MCustomLicense, MLockFileParser, MManufacturer, MProduct, MProjectCache,
    MProjectFilePattern,
};
use gradient_util::http_base_url::{
    upstream_cache_url_for_display_without_username_password_query_and_fragment,
    url_origin_without_credentials,
};
use gradient_util::nix_literal::nix_string;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};
use std::collections::{BTreeMap, HashMap};

pub(crate) const CREDENTIAL_FILE_PLACEHOLDER: &str = "REPLACE_WITH_CREDENTIAL_FILE";
pub(crate) const PATH_PLACEHOLDER: &str = "REPLACE_WITH_PATH";
const USER_NAME_PLACEHOLDER: &str = "REPLACE_WITH_USER_NAME";
const LICENSE_TEXT_AND_PROGRAM_FILES_NOTE: &str = "The database stores the content of these files, not their paths. The export wrote REPLACE_WITH_PATH for each file. Save the texts and programs as files on the server and enter their paths.";

pub struct ExportedState {
    pub configuration: StateConfiguration,
    pub omission_notes_for_admin: Vec<String>,
}

/// The scope of the export is the whole running system. Rows that an admin cannot write by hand
/// stay out. Those rows are `build-request` tasks, Gradient.CI connections, members that SSO groups
/// add and the built-in `Admin`/`Write`/`View` roles. Users are the exception. Only accounts from
/// the state file go into the export. Applying an export cannot take over registered accounts,
/// SCIM accounts, or accounts with an external sign-in. References to other accounts stay empty,
/// or an export removes them.
pub async fn export_state<C: ConnectionTrait>(db: &C) -> Result<ExportedState, DbErr> {
    let accounts = gradient_entity::user::Entity::find().all(db).await?;
    let account_name = id_name_map(accounts.iter().map(|u| (u.id, u.username.clone())));
    let users: Vec<_> = accounts
        .into_iter()
        .filter(|account| {
            account.active
                && account.account_origin == gradient_types::AccountOrigin::DeclaredInStateFile
        })
        .collect();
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

    let manufacturers = EManufacturer::find().all(db).await?;
    let licenses = ECustomLicense::find()
        .order_by_asc(CCustomLicense::LicenseRef)
        .all(db)
        .await?;
    let readers = load_all_project_lock_file_readers_by_name(db).await?;
    let file_patterns = EProjectFilePattern::find()
        .order_by_asc(CProjectFilePattern::FilePattern)
        .all(db)
        .await?;
    let products = EProduct::find()
        .order_by_asc(CProduct::Name)
        .all(db)
        .await?;

    let task_repositories = gradient_entity::project_git_repository::Entity::find()
        .order_by_asc(gradient_entity::project_git_repository::Column::Repository)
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
    let mut omission_notes_for_admin = Vec::new();

    for u in &users {
        config.users.insert(
            u.username.clone(),
            StateUser {
                username: u.username.clone(),
                name: u.name.clone(),
                email: u.email.clone(),
                existing_account_id: Some(u.id.to_string()),
                password_file: placeholder_if_stored(&u.password),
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
        let members = export_memberships_or_note_undeclared_accounts(
            &format!("projects.{}", o.name),
            project_users
                .iter()
                .filter(|member| member.project == o.id)
                .map(|member| (member.user, name_or_blank(&role_name, member.role))),
            (&username, &account_name),
            |user, role| StateProjectMemberEntry { user, role },
            &mut omission_notes_for_admin,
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
            .map(|s| (s.name.clone(), CREDENTIAL_FILE_PLACEHOLDER.to_owned()))
            .collect();
        project.git_https_credentials = git_https_credentials
            .iter()
            .filter(|credential| credential.project == o.id)
            .map(|credential| StateHostLoginEntry {
                host: credential.host.clone(),
                username: credential.username.clone(),
                password_file: CREDENTIAL_FILE_PLACEHOLDER.to_owned(),
            })
            .collect();
        let channels: BTreeMap<String, String> = nix_channels
            .iter()
            .filter(|channel| channel.project == o.id)
            .map(|channel| (channel.name.clone(), channel.url.clone()))
            .collect();
        project.nix_channels = (!channels.is_empty()).then_some(channels);
        let manufacturer = manufacturers.iter().find(|row| row.project == o.id);
        let sbom_option = format!("projects.{}.sbom", o.name);
        project.sbom = export_sbom_config(
            &sbom_option,
            manufacturer,
            licenses.iter().filter(|license| license.project == o.id),
            readers.iter().filter(|reader| reader.project == o.id),
            file_patterns
                .iter()
                .filter(|pattern| pattern.project == o.id),
            (&project_caches, &cache_name),
            &mut omission_notes_for_admin,
        );
        let stores_files = !project.sbom.custom_licenses.is_empty()
            || (project.sbom.lock_file_parsers.iter()).any(|reader| reader.wasm_path.is_some());
        if stores_files {
            omission_notes_for_admin.push(format!(
                "{sbom_option}: {LICENSE_TEXT_AND_PROGRAM_FILES_NOTE}"
            ));
        }
        project.task_repositories = task_repositories
            .iter()
            .filter(|entry| entry.project == o.id)
            .map(|entry| StateTaskRepoEntry {
                repository: entry.repository.clone(),
                git_host_connection: entry
                    .git_host_connection
                    .and_then(|id| connection_name.get(&id).cloned()),
            })
            .collect();
        config.projects.insert(o.name.clone(), project);
    }

    let task_name: HashMap<TaskId, String> = tasks.iter().map(|t| (t.id, t.name.clone())).collect();
    for p in &tasks {
        if p.managed && p.name == "build-request" {
            continue;
        }
        if p.source_repository.is_some() {
            if products.iter().any(|row| row.task == p.id) {
                omission_notes_for_admin.push(format!(
                    "tasks.{}.products: The products for this task don't appear in the export. The task definition is in gradient.toml. Add only the products again after import.",
                    p.name
                ));
            }
            continue;
        }
        let task_triggers: Vec<StateTrigger> = triggers
            .iter()
            .filter(|t| t.task == p.id)
            .filter_map(export_trigger)
            .collect();
        let task_actions: Vec<super::StateAction> = actions
            .iter()
            .filter(|a| a.task == p.id)
            .filter_map(|a| export_action(a, &task_name))
            .collect();
        for action in &task_actions {
            let url = action.config.get("url").and_then(|url| url.as_str());
            if url.is_some_and(|url| url.ends_with(PATH_PLACEHOLDER)) {
                omission_notes_for_admin.push(format!(
                    "tasks.{}.actions: The URL of the web request action '{}' can contain a secret after the host. The export wrote {PATH_PLACEHOLDER} for that part. Enter the full URL.",
                    p.name, action.name
                ));
            }
        }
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
        task.products = export_product_configs(products.iter().filter(|row| row.task == p.id));
        let label = if tasks.iter().filter(|other| other.name == p.name).count() > 1 {
            format!("{}-{}", task.project, task.name)
        } else {
            task.name.clone()
        };
        insert_with_unique_label(&mut config.tasks, label, task);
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
        let members = export_memberships_or_note_undeclared_accounts(
            &format!("caches.{}", c.name),
            cache_users
                .iter()
                .filter(|member| member.cache == c.id)
                .map(|member| (member.user, name_or_blank(&cache_role_name, member.role))),
            (&username, &account_name),
            |user, role| StateCacheMemberEntry { user, role },
            &mut omission_notes_for_admin,
        );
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
                signing_key_file: CREDENTIAL_FILE_PLACEHOLDER.to_owned(),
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
        let project = name_or_blank(&project_name, project_id);
        let label = if roles.iter().filter(|other| other.name == r.name).count() > 1 {
            format!("{project}-{}", r.name)
        } else {
            r.name.clone()
        };
        insert_with_unique_label(
            &mut config.roles,
            label,
            StateRole {
                name: r.name.clone(),
                id: Some(r.id.to_string()),
                project,
                permissions: permission_wire_names(r.permission),
            },
        );
    }

    let mut exported_api_keys = Vec::new();
    for k in &api_keys {
        let (None, Some(owner)) = (k.revoked_at, k.owner()) else {
            continue;
        };
        if let ApiKeyOwner::User(user) = owner
            && !username.contains_key(&user)
        {
            omission_notes_for_admin.push(format!(
                "api_keys: The key '{}' of the user '{}' is not in this export. The state file has no account for that user.",
                k.name,
                name_or_blank(&account_name, user)
            ));
            continue;
        }
        let targets = api_key_targets.remove(&k.id).unwrap_or_default();
        exported_api_keys.push(StateApiKey {
            name: k.name.clone(),
            key_file: CREDENTIAL_FILE_PLACEHOLDER.to_owned(),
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
    for key in &exported_api_keys {
        let label = unique_api_key_name(key, &exported_api_keys);
        insert_with_unique_label(&mut config.api_keys, label, key.clone());
    }

    let mut registrations_by_worker_id: BTreeMap<
        &str,
        Vec<&gradient_entity::worker_registration::Model>,
    > = BTreeMap::new();
    for registration in &registrations {
        registrations_by_worker_id
            .entry(&registration.worker_id)
            .or_default()
            .push(registration);
    }
    for (worker_id, registrations) in registrations_by_worker_id {
        let exported: Vec<StateWorker> = registrations
            .into_iter()
            .map(|registration| export_project_worker(registration, &project_name, &username))
            .collect();
        if exported
            .iter()
            .any(|worker| worker_switches_and_url(worker) != worker_switches_and_url(&exported[0]))
        {
            omission_notes_for_admin.push(format!(
                "workers.{worker_id}: This worker's projects have different configurations. The export enabled only the options that were enabled in all of these projects. It used the lowest value of the maximum number of added workers."
            ));
        }
        if let Some(worker) = exported.into_iter().reduce(|mut worker, other| {
            worker.projects.extend(other.projects);
            worker.url = worker.url.or(other.url);
            worker.enable_network &= other.enable_network;
            worker.enable_secrets &= other.enable_secrets;
            worker.enable_exec &= other.enable_exec;
            worker.enable_eval &= other.enable_eval;
            worker.enable_build &= other.enable_build;
            worker.can_manage_workers &= other.can_manage_workers;
            worker.max_added_workers = worker.max_added_workers.min(other.max_added_workers);
            worker.enabled &= other.enabled;
            worker
        }) {
            insert_with_unique_label(&mut config.workers, worker_id.to_owned(), worker);
        }
    }

    for worker in &team_workers {
        insert_with_unique_label(
            &mut config.workers,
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
        insert_with_unique_label(
            &mut config.git_host_connections,
            build_exported_git_host_connection_label(&owner, &c.name),
            StateGitHostConnection {
                id: Some(c.id.to_string()),
                name: c.name.clone(),
                display_name: Some(c.display_name.clone()),
                owner: owner.to_string(),
                git_host_type: c.git_host_type.as_path_segment().to_string(),
                secret_file: placeholder_if_stored(&c.secret)
                    .filter(|_| !c.oauth2_sign_in && c.github_installation_id.is_none()),
                base_url: c.base_url.clone(),
                allowed_repository_hosts: c.allowed_repository_hosts.clone(),
                access_token_file: placeholder_if_stored(&c.access_token)
                    .filter(|_| !c.oauth2_sign_in),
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

    let notes = &mut omission_notes_for_admin;
    for (label, project) in &mut config.projects {
        for (name, url) in project.nix_channels.iter_mut().flatten() {
            strip_url_private_parts(url, &format!("projects.{label}.nix_channels.{name}"), notes);
        }
    }
    for (label, worker) in &mut config.workers {
        if let Some(url) = &mut worker.url {
            strip_url_private_parts(url, &format!("workers.{label}"), notes);
        }
    }
    for (label, connection) in &mut config.git_host_connections {
        if let Some(url) = &mut connection.base_url {
            strip_url_private_parts(url, &format!("git_host_connections.{label}"), notes);
        }
    }

    Ok(ExportedState {
        configuration: config,
        omission_notes_for_admin,
    })
}

fn strip_url_private_parts(
    url: &mut String,
    place: &str,
    omission_notes_for_admin: &mut Vec<String>,
) {
    if let Some(shown) =
        upstream_cache_url_for_display_without_username_password_query_and_fragment(url)
        && shown.had_removed_url_parts
    {
        *url = shown.url;
        omission_notes_for_admin.push(format!(
            "{place}: The stored URL contains a login, a query or a fragment. This export leaves them out."
        ));
    }
}

fn insert_with_unique_label<T>(entries: &mut HashMap<String, T>, label: String, entry: T) {
    let mut unique_label = label.clone();
    let mut number = 2;
    while entries.contains_key(&unique_label) {
        unique_label = format!("{label}-{number}");
        number += 1;
    }
    entries.insert(unique_label, entry);
}

fn placeholder_if_stored(credential: &Option<String>) -> Option<String> {
    credential
        .is_some()
        .then(|| CREDENTIAL_FILE_PLACEHOLDER.to_owned())
}

fn worker_switches_and_url(worker: &StateWorker) -> ([bool; 7], i32, &Option<String>) {
    (
        [
            worker.enable_network,
            worker.enable_secrets,
            worker.enable_exec,
            worker.enable_eval,
            worker.enable_build,
            worker.can_manage_workers,
            worker.enabled,
        ],
        worker.max_added_workers,
        &worker.url,
    )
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

fn export_memberships_or_note_undeclared_accounts<E>(
    entity: &str,
    memberships: impl Iterator<Item = (UserId, String)>,
    (declared, all_accounts): (&HashMap<UserId, String>, &HashMap<UserId, String>),
    entry: impl Fn(String, String) -> E,
    omission_notes_for_admin: &mut Vec<String>,
) -> Option<Vec<E>> {
    let mut exported = Vec::new();
    let mut undeclared = Vec::new();
    for (user, role) in memberships {
        match declared.get(&user) {
            Some(name) => exported.push(entry(name.clone(), role)),
            None => undeclared.push(name_or_blank(all_accounts, user)),
        }
    }
    if undeclared.is_empty() {
        return Some(exported);
    }

    undeclared.sort();
    omission_notes_for_admin.push(format!(
        "{entity}.members is not in this export. These members have accounts outside the state file: {}. All current members keep access.",
        undeclared.join(", ")
    ));
    None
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
        private_key_file: CREDENTIAL_FILE_PLACEHOLDER.to_owned(),
        secret_files: Default::default(),
        git_https_credentials: Vec::new(),
        git_credential_hosts: Some(project.git_credential_hosts.clone()),
        public: project.public,
        hide_build_requests: project.hide_build_requests,
        allow_exec_in_build_requests: project.allow_exec_in_build_requests,
        enable_nix_channels: project.enable_nix_channels,
        nix_channels: None,
        task_repositories: Vec::new(),
        created_by: project
            .created_by
            .map(|user| name_or_blank(username, user))
            .unwrap_or_default(),
        members,
        teams,
        owner_team: None,
        sbom: Default::default(),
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
        auto_learn_wildcards: task.auto_learn_wildcards.clone(),
        enable_compile_cache: task.enable_compile_cache,
        skip_path_rules: task.skip_path_rules.clone(),
        flake_input_overrides: HashMap::new(),
        actions: Vec::new(),
        git_host_connection: None,
        report_status: task.report_status,
        kind: task.kind,
        channel_branch: task.channel_branch.clone(),
        products: Vec::new(),
    }
}

fn export_sbom_config<'a>(
    option: &str,
    manufacturer: Option<&MManufacturer>,
    licenses: impl Iterator<Item = &'a MCustomLicense>,
    readers: impl Iterator<Item = &'a MLockFileParser>,
    file_patterns: impl Iterator<Item = &'a MProjectFilePattern>,
    caches: (&[MProjectCache], &HashMap<CacheId, String>),
    omission_notes_for_admin: &mut Vec<String>,
) -> SbomConfig {
    SbomConfig {
        manufacturer: manufacturer.and_then(|row| {
            let option = format!("{option}.manufacturer");
            manufacturer_row_to_config(&option, row, caches, omission_notes_for_admin)
        }),
        custom_licenses: licenses
            .map(|row| CustomLicenseConfig {
                license_ref: row.license_ref.clone(),
                name: row.name.clone(),
                text_file: PATH_PLACEHOLDER.to_owned(),
            })
            .collect(),
        lock_file_parsers: readers
            .map(|row| {
                let option = format!("{option}.lock_file_parsers.{}", row.name);
                lock_file_reader_config_from_row(&option, row, omission_notes_for_admin)
            })
            .collect(),
        file_patterns: file_patterns
            .map(|row| FilePatternConfig {
                file_pattern: row.file_pattern.clone(),
                executable: row.executable,
                archive: row.archive,
            })
            .collect(),
    }
}

fn manufacturer_row_to_config(
    option: &str,
    row: &MManufacturer,
    (project_caches, cache_name): (&[MProjectCache], &HashMap<CacheId, String>),
    omission_notes_for_admin: &mut Vec<String>,
) -> Option<ManufacturerConfig> {
    let (Some(name), Some(contact)) = (row.name.clone(), row.contact.clone()) else {
        tracing::warn!(
            option,
            "The export omitted the manufacturer because the project lacked a manufacturer name or contact."
        );
        omission_notes_for_admin.push(format!(
            "{option}: The manufacturer isn't in this export because its name or contact is missing. The state file needs both. The values stay in the database."
        ));
        return None;
    };
    let mut signing_cache = row
        .signing_cache
        .and_then(|id| cache_name.get(&id).cloned());
    let has_write_access = project_caches.iter().any(|subscription| {
        subscription.project == row.project
            && Some(subscription.cache) == row.signing_cache
            && subscription.mode.writes_build_outputs_to_cache()
    });
    if let Some(cache) = signing_cache.take_if(|_| !has_write_access) {
        tracing::warn!(
            option = format!("{option}.signing_cache"),
            cache,
            "The export left out the signing cache because the project has no write access to it."
        );
        omission_notes_for_admin.push(format!(
            "{option}.signing_cache: The export left out the cache \"{cache}\" because the project has no write access to it. The server rejects state files that contain such signing caches."
        ));
    }
    Some(ManufacturerConfig {
        name,
        contact,
        security_contact: row.security_contact.clone(),
        report_encryption_key: row.report_encryption_key.clone(),
        signing_cache,
    })
}

fn lock_file_reader_config_from_row(
    option: &str,
    row: &MLockFileParser,
    omission_notes_for_admin: &mut Vec<String>,
) -> LockFileReaderConfig {
    let settings = row.text_settings.clone().map(serde_json::from_value);
    let settings = settings.transpose().unwrap_or_else(|error| {
        tracing::warn!(
            option,
            %error,
            "The database contains settings of a lock file reader that the server can't read. The export left them out."
        );
        omission_notes_for_admin.push(format!(
            "{option}.settings: The export left out the settings of this reader, because the server can't read them. Enter the settings again."
        ));
        None
    });
    LockFileReaderConfig {
        name: row.name.clone(),
        file_pattern: row.file_pattern.clone(),
        pname: row.pname.clone(),
        settings,
        wasm_path: row.wasm.is_some().then(|| PATH_PLACEHOLDER.to_owned()),
    }
}

fn export_product_configs<'a>(products: impl Iterator<Item = &'a MProduct>) -> Vec<ProductConfig> {
    products
        .map(|row| ProductConfig {
            name: row.name.clone(),
            packages: row.packages.clone(),
            tag_patterns: row.tag_patterns.clone(),
            next_release_branch: row.next_release_branch.clone(),
            publish_only_when_complete: row.publish_only_when_complete,
            attach_to_git_host_release: row.attach_to_git_host_release,
            public_page: row.public_page,
        })
        .collect()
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

fn export_project_worker(
    registration: &gradient_entity::worker_registration::Model,
    project_name: &HashMap<ProjectId, String>,
    username: &HashMap<UserId, String>,
) -> StateWorker {
    StateWorker {
        worker_id: registration.worker_id.clone(),
        url: registration.url.clone(),
        projects: project_name
            .get(&registration.peer_id)
            .cloned()
            .into_iter()
            .collect(),
        team: None,
        token_file: CREDENTIAL_FILE_PLACEHOLDER.to_owned(),
        display_name: registration.display_name.clone(),
        created_by: registration
            .created_by
            .and_then(|id| username.get(&id).cloned()),
        enable_network: registration.enable_network,
        enable_secrets: registration.enable_secrets,
        enable_exec: registration.enable_exec,
        enable_eval: registration.enable_eval,
        enable_build: registration.enable_build,
        can_manage_workers: registration.can_manage_workers,
        max_added_workers: registration.max_added_workers,
        enabled: registration.active,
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
        token_file: CREDENTIAL_FILE_PLACEHOLDER.to_owned(),
        display_name: worker.display_name.clone(),
        created_by: worker.created_by.and_then(|id| username.get(&id).cloned()),
        enable_network: worker.enable_network,
        enable_secrets: worker.enable_secrets,
        enable_exec: worker.enable_exec,
        enable_eval: worker.enable_eval,
        enable_build: worker.enable_build,
        can_manage_workers: worker.can_manage_workers,
        max_added_workers: worker.max_added_workers,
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
        secret_file: placeholder_if_stored(&t.encrypted_secret),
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
    let mut cfg: ActionConfig = serde_json::from_value(a.config.clone()).ok()?;
    let stores_credential = cfg.secret_mut().is_some_and(|secret| secret.is_some());
    let events: Vec<String> = serde_json::from_value(a.events.clone()).unwrap_or_default();
    let (action_type, mut config) = match cfg {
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
            let exported = url_origin_without_credentials(&url)
                .filter(|origin| url.trim_end_matches('/') != origin)
                .map_or(url, |origin| format!("{origin}/{PATH_PLACEHOLDER}"));
            c.insert("url".into(), exported.into());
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
    if let Some(field) = action_type.secret_field().filter(|_| stores_credential) {
        config.insert(format!("{field}_file"), CREDENTIAL_FILE_PLACEHOLDER.into());
    }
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
            basic_auth_user: (u.credential_scheme == Some(UpstreamCredentialScheme::Basic))
                .then(|| USER_NAME_PLACEHOLDER.to_owned()),
            basic_auth_password_file: placeholder_if_stored(&u.encrypted_credential)
                .filter(|_| u.credential_scheme == Some(UpstreamCredentialScheme::Basic)),
            bearer_token_file: placeholder_if_stored(&u.encrypted_credential)
                .filter(|_| u.credential_scheme == Some(UpstreamCredentialScheme::Bearer)),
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

pub fn to_nix(value: &serde_json::Value, omission_notes_for_admin: &[String]) -> String {
    let mut out = format!(
        "# `GET /admin/state` generated this file.\n\
         # The server stores a password, token or key for each {CREDENTIAL_FILE_PLACEHOLDER}.\n\
         # Replace each one with the path of a file on the host that holds this credential.\n"
    );
    for note in omission_notes_for_admin {
        out.push_str(&format!("# {}\n", note.replace(['\n', '\r'], " ")));
    }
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
    fn state_export_contains_both_fields() {
        let registration = gradient_entity::worker_registration::Model {
            can_manage_workers: true,
            max_added_workers: 7,
            ..Default::default()
        };
        let team_worker = gradient_entity::team_worker::Model {
            can_manage_workers: true,
            max_added_workers: 9,
            ..Default::default()
        };

        let project = export_project_worker(&registration, &HashMap::new(), &HashMap::new());
        let team = export_team_worker(&team_worker, &HashMap::new(), &HashMap::new());

        for (worker, max) in [(project, 7), (team, 9)] {
            let exported = serde_json::to_value(&worker).unwrap();
            assert_eq!(exported["can_manage_workers"], true);
            assert_eq!(exported["max_added_workers"], max);
        }
    }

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
        assert_eq!(sw.token_file, CREDENTIAL_FILE_PLACEHOLDER);
    }

    #[test]
    fn exec_enabled_of_a_task_survives_export_round_trip() {
        let task = gradient_entity::task::Model {
            name: "web".into(),
            exec_enabled: true,
            enable_compile_cache: true,
            ..Default::default()
        };

        let exported = export_task(&task, &HashMap::new(), &HashMap::new());
        let reread: StateTask =
            serde_json::from_value(serde_json::to_value(&exported).unwrap()).unwrap();
        assert!(reread.exec_enabled);
        assert!(reread.enable_compile_cache);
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
    fn skip_settings_of_a_task_survive_an_export_round_trip() {
        let task = gradient_entity::task::Model {
            auto_learn_wildcards: vec!["checks.x86_64-linux.vm-*".into()],
            skip_path_rules: gradient_entity::task::SkipPathRules(vec![
                gradient_entity::task::ConfiguredPathRule {
                    attributes: vec!["checks.**".into()],
                    path: "docs".into(),
                    rule: gradient_entity::task::PathChangeRule::IgnorePathChanges,
                },
            ]),
            managed: true,
            ..Default::default()
        };

        let exported = export_task(&task, &HashMap::new(), &HashMap::new());
        let reread: StateTask =
            serde_json::from_value(serde_json::to_value(&exported).unwrap()).unwrap();
        assert_eq!(reread.auto_learn_wildcards, task.auto_learn_wildcards);
        assert_eq!(reread.skip_path_rules, task.skip_path_rules);
        let released = gradient_entity::task::Model {
            managed: false,
            ..task.clone()
        };
        assert_eq!(
            export_task(&released, &HashMap::new(), &HashMap::new()).skip_path_rules,
            task.skip_path_rules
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
    fn test_export_state_writes_trigger_id_and_placeholder_secret_file_for_post_request_trigger() {
        let trigger = gradient_entity::task_trigger::Model {
            id: TaskTriggerId::now_v7(),
            trigger_type: TriggerType::PostRequest,
            config: json!({ "branch": "main" }),
            encrypted_secret: Some("ciphertext".into()),
            ..Default::default()
        };

        let exported = serde_json::to_value(export_trigger(&trigger).unwrap()).unwrap();

        assert_eq!(exported["id"], trigger.id.to_string());
        assert_eq!(exported["secret_file"], CREDENTIAL_FILE_PLACEHOLDER);
        assert_eq!(
            exported["config"],
            json!({ "branch": "main", "include_paths": [], "exclude_paths": [] })
        );
        assert!(!exported.to_string().contains("ciphertext"), "{exported}");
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
        let nix = to_nix(&v, &["users.bob: line\n one".to_owned()]);
        assert!(nix.contains("\n# users.bob: line  one\n{"), "{nix}");
        assert!(nix.contains("users = {"));
        assert!(nix.contains("alice = {"));
        assert!(nix.contains("superuser = true;"));
        assert!(nix.contains("password_file = null;"));
        assert!(nix.contains("tags = [\n"));
        assert!(nix.contains("empty = { };"));
        assert!(nix.starts_with("# `GET /admin/state` generated"));
    }

    #[test]
    fn to_nix_renders_empty_state() {
        let v = json!({});
        let nix = to_nix(&v, &[]);
        assert!(nix.contains("{ }"));
    }
}
