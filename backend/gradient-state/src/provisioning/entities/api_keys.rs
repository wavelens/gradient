/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::DynError;
use super::super::{StateApplicator, StateFileManagedUserIdsByUsername};
use super::super::{parse_api_key_hash, read_credential};
use crate::config::*;
use anyhow::Result;
use gradient_db::api_keys::ApiKeyTargetMasks;
use gradient_entity::*;
use gradient_types::permissions::{
    CachePermission, Permission, PermissionMask, cache_mask_from, mask_from,
    mask_with_view_project_permission, superuser_permissions_mask,
};
use gradient_types::*;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, Set};
use std::collections::{HashMap, HashSet};

impl<'a> StateApplicator<'a> {
    pub(crate) async fn apply_api_keys(
        &self,
        state_api_keys: &HashMap<String, StateApiKey>,
        state_users: &StateFileManagedUserIdsByUsername,
    ) -> Result<(), DynError> {
        let project_lookup = self.project_lookup().await?;
        let cache_lookup = self.cache_lookup().await?;
        let now = now();

        for (attribute, state_api_key) in state_api_keys {
            let Some(owner) = api_key_owner_from_names(
                state_api_key,
                state_users,
                &project_lookup,
                &cache_lookup,
            ) else {
                continue;
            };

            let mask = project_permission_bitmask_from_wire_names(
                state_api_key,
                &state_api_key.permissions,
            )?;
            let cache_mask = parse_cache_permission_names_to_bitmask(
                state_api_key,
                &state_api_key.cache_permissions,
            )?;
            let targets = target_masks_from_entries(state_api_key, &project_lookup, &cache_lookup)?;
            self.check_permissions_within_owner(
                state_api_key,
                owner,
                mask | cache_mask,
                &targets,
                &project_lookup,
                &cache_lookup,
            )
            .await?;
            if mask == 0 && cache_mask == 0 && targets.is_empty() {
                return Err(format!(
                    "Declare at least one permission or cache permission for API key '{}'.",
                    state_api_key.name
                )
                .into());
            }

            let (key_value, key_path) = read_credential(
                self.credentials_dir,
                "api",
                attribute,
                "key",
                "API key file",
            )?;
            let key_hash = parse_api_key_hash(&key_value, &key_path)?;

            let existing_api_key =
                gradient_db::api_keys::by_owner_and_name(self.db, owner, &state_api_key.name)
                    .await?;

            if let Some(api_key_model) = existing_api_key {
                warn_if_declared_permissions_remove_use_superuser_rights(
                    state_api_key,
                    api_key_model.permission,
                    mask,
                );
                let mut api_key: api::ActiveModel = api_key_model.into();
                api_key.key = Set(key_hash);
                api_key.managed = Set(true);
                api_key.permission = Set(mask);
                api_key.cache_permission = Set(cache_mask);
                let api_key = api_key.update(self.db).await?;
                gradient_db::api_keys::replace_target_masks(self.db, api_key.id, &targets).await?;
                tracing::info!(name = %state_api_key.name, "Updated managed API key");
            } else {
                let api_key_model = api::Model {
                    id: ApiId::now_v7(),
                    name: state_api_key.name.clone(),
                    key: key_hash,
                    last_used_at: now,
                    created_at: now,
                    managed: true,
                    permission: mask,
                    cache_permission: cache_mask,
                    ..Default::default()
                }
                .set_owner_columns(owner)
                .into_active_model();

                let api_key = api_key_model.insert(self.db).await?;
                gradient_db::api_keys::replace_target_masks(self.db, api_key.id, &targets).await?;
                tracing::info!(name = %state_api_key.name, "Created managed API key");
            }
        }

        Ok(())
    }

    pub(crate) async fn delete_undeclared_api_keys(
        &self,
        state_api_keys: &HashMap<String, StateApiKey>,
        state_users: &StateFileManagedUserIdsByUsername,
    ) -> Result<(), DynError> {
        let project_lookup = self.project_lookup().await?;
        let cache_lookup = self.cache_lookup().await?;
        let declared: HashSet<(ApiKeyOwner, &str)> = state_api_keys
            .values()
            .filter_map(|state_api_key| {
                let owner = api_key_owner_from_names(
                    state_api_key,
                    state_users,
                    &project_lookup,
                    &cache_lookup,
                )?;
                Some((owner, state_api_key.name.as_str()))
            })
            .collect();

        let managed = api::Entity::find()
            .filter(api::Column::Managed.eq(true))
            .all(self.db)
            .await?;
        for key in managed {
            if key
                .owner()
                .is_some_and(|owner| declared.contains(&(owner, key.name.as_str())))
            {
                continue;
            }
            api::Entity::delete_by_id(key.id).exec(self.db).await?;
            tracing::info!(kind = "API key", name = %key.name, "Deleted managed entity");
        }
        Ok(())
    }

    async fn check_permissions_within_owner(
        &self,
        state_api_key: &StateApiKey,
        owner: ApiKeyOwner,
        all_scope_mask: PermissionMask,
        targets: &ApiKeyTargetMasks,
        project_lookup: &HashMap<String, ProjectId>,
        cache_lookup: &HashMap<String, CacheId>,
    ) -> Result<(), DynError> {
        let Some(allowed) =
            gradient_db::api_keys::get_owner_projects_and_caches(self.db, owner).await?
        else {
            return Ok(());
        };
        if all_scope_mask != 0 {
            return Err(format!(
                "API key \"{}\" is for a project or cache. The key cannot include `permissions` or `cache_permissions`.",
                state_api_key.name
            )
            .into());
        }
        let outside = state_api_key
            .projects
            .keys()
            .find(|name| {
                project_lookup
                    .get(*name)
                    .is_none_or(|id| !allowed.projects.contains(id))
            })
            .or_else(|| {
                state_api_key.caches.keys().find(|name| {
                    cache_lookup.get(*name).is_none_or(|id| {
                        !allowed.caches.contains_key(id)
                            || allowed.excess_cache_permissions(
                                *id,
                                targets.caches.get(id).copied().unwrap_or(0),
                            ) != 0
                    })
                })
            });
        match outside {
            Some(name) => Err(format!(
                "API key \"{}\" can access only its own project, the caches linked to that project, or its own caches. The key can hold `readStore` on a linked cache only for projects with read access to that cache. The key can hold `writeStore` only for projects with write access. Remove \"{}\" from the key or lower the permissions on that key.",
                state_api_key.name, name
            )
            .into()),
            None => Ok(()),
        }
    }
}

fn api_key_owner_from_names(
    state_api_key: &StateApiKey,
    state_users: &StateFileManagedUserIdsByUsername,
    project_lookup: &HashMap<String, ProjectId>,
    cache_lookup: &HashMap<String, CacheId>,
) -> Option<ApiKeyOwner> {
    let owner = match state_api_key.parse_owner() {
        ApiKeyOwnerName::User(user) => {
            return state_users
                .resolve_username_to_user_id(
                    user,
                    &format!("API key '{}' owner", state_api_key.name),
                )
                .map(ApiKeyOwner::User);
        }
        ApiKeyOwnerName::Project(project) => project_lookup
            .get(project)
            .copied()
            .map(ApiKeyOwner::Project),
        ApiKeyOwnerName::Cache(cache) => cache_lookup.get(cache).copied().map(ApiKeyOwner::Cache),
    };
    if owner.is_none() {
        tracing::warn!(name = %state_api_key.name, owned_by = %state_api_key.owned_by, "API key owner not found");
    }
    owner
}

fn warn_if_declared_permissions_remove_use_superuser_rights(
    state_api_key: &StateApiKey,
    stored_mask: PermissionMask,
    declared_mask: PermissionMask,
) {
    if stored_mask & !declared_mask & superuser_permissions_mask() != 0 {
        tracing::warn!(
            name = %state_api_key.name,
            "The declared permissions remove superuser rights from this key. Add readSuperuser and writeSuperuser to the permission list to keep superuser access."
        );
    }
}

fn target_masks_from_entries(
    state_api_key: &StateApiKey,
    project_lookup: &HashMap<String, ProjectId>,
    cache_lookup: &HashMap<String, CacheId>,
) -> Result<ApiKeyTargetMasks, DynError> {
    let mut targets = ApiKeyTargetMasks::default();
    for (name, permissions) in &state_api_key.projects {
        let project = lookup_entry_target(state_api_key, "Project", project_lookup, name)?;
        let mask = project_permission_bitmask_from_wire_names(state_api_key, permissions)?;
        targets.projects.insert(project, mask);
    }
    for (name, permissions) in &state_api_key.caches {
        let cache = lookup_entry_target(state_api_key, "Cache", cache_lookup, name)?;
        let mask = parse_cache_permission_names_to_bitmask(state_api_key, permissions)?;
        targets.caches.insert(cache, mask);
    }
    Ok(targets)
}

fn lookup_entry_target<T: Copy>(
    state_api_key: &StateApiKey,
    kind: &str,
    lookup: &HashMap<String, T>,
    name: &str,
) -> Result<T, DynError> {
    lookup.get(name).copied().ok_or_else(|| {
        format!(
            "{} '{}' referenced by API key '{}' not found",
            kind, name, state_api_key.name
        )
        .into()
    })
}

fn project_permission_bitmask_from_wire_names(
    state_api_key: &StateApiKey,
    wires: &[String],
) -> Result<PermissionMask, DynError> {
    let mut perms = Vec::with_capacity(wires.len());
    for wire in wires {
        perms.push(Permission::from_wire_name(wire).ok_or_else(|| {
            format!(
                "API key '{}' references unknown permission '{}'",
                state_api_key.name, wire
            )
        })?);
    }
    Ok(if perms.is_empty() {
        0
    } else {
        mask_with_view_project_permission(mask_from(&perms))
    })
}

fn parse_cache_permission_names_to_bitmask(
    state_api_key: &StateApiKey,
    wires: &[String],
) -> Result<PermissionMask, DynError> {
    let mut perms = Vec::with_capacity(wires.len());
    for wire in wires {
        perms.push(CachePermission::from_wire_name(wire).ok_or_else(|| {
            format!(
                "API key '{}' references unknown cache permission '{}'",
                state_api_key.name, wire
            )
        })?);
    }
    Ok(cache_mask_from(&perms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;

    #[tokio::test]
    async fn state_api_key_cache_permissions_are_provisioned() {
        let db = TestDatabase::create().await;
        let connection = db.connection();
        let owner = MUser {
            account_origin: AccountOrigin::DeclaredInStateFile,
            managed: true,
            ..rows::user()
        }
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
        let credentials_dir =
            std::env::temp_dir().join(format!("gradient-state-{}", ApiId::now_v7()));
        std::fs::create_dir_all(&credentials_dir).unwrap();
        std::fs::write(
            credentials_dir.join("gradient_api_ci_key"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        )
        .unwrap();
        let transaction = sea_orm::TransactionTrait::begin(&connection).await.unwrap();
        let app = StateApplicator {
            db: &transaction,
            crypt_secret_file: "",
            credentials_dir: &credentials_dir,
            host_name: "host",
            email_enabled: false,
            serve_url: "",
            user_url_destination_allowlist: &Default::default(),
        };

        let state_users = [(owner.username.clone(), owner.id)].into_iter().collect();
        let applied = app
            .apply_api_keys(
                &HashMap::from([(
                    "ci".to_string(),
                    StateApiKey {
                        name: "ci".into(),
                        key_file: String::new(),
                        owned_by: owner.username.clone(),
                        permissions: Vec::new(),
                        cache_permissions: vec!["readStore".into(), "writeStore".into()],
                        projects: Default::default(),
                        caches: Default::default(),
                    },
                )]),
                &state_users,
            )
            .await;
        std::fs::remove_dir_all(&credentials_dir).unwrap();
        applied.unwrap();
        transaction.commit().await.unwrap();

        let key = db
            .rows::<api::Entity>()
            .await
            .into_iter()
            .find(|key| key.name == "ci")
            .expect("the declared key is written");
        assert_eq!(key.permission, 0);
        assert_eq!(
            key.cache_permission,
            cache_mask_from(&[CachePermission::ReadStore, CachePermission::WriteStore])
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn same_named_keys_of_different_owners_keep_their_own_credential_and_removal() {
        let db = TestDatabase::create().await;
        let connection = db.connection();
        let owner = MUser {
            account_origin: AccountOrigin::DeclaredInStateFile,
            managed: true,
            ..rows::user()
        }
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
        let project = rows::project()
            .into_active_model()
            .insert(&connection)
            .await
            .unwrap();
        let credentials_dir =
            std::env::temp_dir().join(format!("gradient-state-{}", ApiId::now_v7()));
        std::fs::create_dir_all(&credentials_dir).unwrap();
        let user_hash = "a".repeat(64);
        let project_hash = "b".repeat(64);
        std::fs::write(
            credentials_dir.join("gradient_api_user-deploy_key"),
            &user_hash,
        )
        .unwrap();
        std::fs::write(
            credentials_dir.join("gradient_api_project-deploy_key"),
            &project_hash,
        )
        .unwrap();
        let user_key = StateApiKey {
            name: "deploy".into(),
            key_file: String::new(),
            owned_by: owner.username.clone(),
            permissions: Vec::new(),
            cache_permissions: vec!["readStore".into()],
            projects: Default::default(),
            caches: Default::default(),
        };
        let project_key = StateApiKey {
            owned_by: format!("project:{}", project.name),
            cache_permissions: Vec::new(),
            projects: [(project.name.clone(), vec!["viewProject".into()])].into(),
            ..user_key.clone()
        };
        let transaction = sea_orm::TransactionTrait::begin(&connection).await.unwrap();
        let app = StateApplicator {
            db: &transaction,
            crypt_secret_file: "",
            credentials_dir: &credentials_dir,
            host_name: "host",
            email_enabled: false,
            serve_url: "",
            user_url_destination_allowlist: &Default::default(),
        };

        let state_users = [(owner.username.clone(), owner.id)].into_iter().collect();
        let applied = app
            .apply_api_keys(
                &HashMap::from([
                    ("user-deploy".to_string(), user_key),
                    ("project-deploy".to_string(), project_key.clone()),
                ]),
                &state_users,
            )
            .await;
        std::fs::remove_dir_all(&credentials_dir).unwrap();
        applied.unwrap();
        let hashes = |keys: Vec<api::Model>| {
            let mut hashes: Vec<_> = keys.into_iter().map(|key| key.key).collect();
            hashes.sort();
            hashes
        };
        assert_eq!(
            hashes(api::Entity::find().all(&transaction).await.unwrap()),
            [user_hash, project_hash.clone()]
        );

        app.delete_undeclared_api_keys(
            &HashMap::from([("project-deploy".to_string(), project_key)]),
            &state_users,
        )
        .await
        .unwrap();
        let remaining = api::Entity::find().all(&transaction).await.unwrap();
        assert_eq!(
            remaining
                .iter()
                .map(|key| key.owned_by_project)
                .collect::<Vec<_>>(),
            [Some(project.id)]
        );
        assert_eq!(hashes(remaining), [project_hash]);
        transaction.commit().await.unwrap();
        db.finish().await;
    }

    #[tokio::test]
    async fn state_api_key_project_and_cache_entries_are_provisioned_as_target_masks() {
        let db = TestDatabase::create().await;
        let connection = db.connection();
        let owner = MUser {
            account_origin: AccountOrigin::DeclaredInStateFile,
            managed: true,
            ..rows::user()
        }
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
        let project = rows::project()
            .into_active_model()
            .insert(&connection)
            .await
            .unwrap();
        let cache = rows::cache()
            .into_active_model()
            .insert(&connection)
            .await
            .unwrap();
        let credentials_dir =
            std::env::temp_dir().join(format!("gradient-state-{}", ApiId::now_v7()));
        std::fs::create_dir_all(&credentials_dir).unwrap();
        std::fs::write(
            credentials_dir.join("gradient_api_ci_key"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        )
        .unwrap();
        let transaction = sea_orm::TransactionTrait::begin(&connection).await.unwrap();
        let app = StateApplicator {
            db: &transaction,
            crypt_secret_file: "",
            credentials_dir: &credentials_dir,
            host_name: "host",
            email_enabled: false,
            serve_url: "",
            user_url_destination_allowlist: &Default::default(),
        };

        let state_users = [(owner.username.clone(), owner.id)].into_iter().collect();
        let applied = app
            .apply_api_keys(
                &HashMap::from([(
                    "ci".to_string(),
                    StateApiKey {
                        name: "ci".into(),
                        key_file: String::new(),
                        owned_by: owner.username.clone(),
                        permissions: Vec::new(),
                        cache_permissions: Vec::new(),
                        projects: [(project.name.clone(), vec!["triggerEvaluation".into()])].into(),
                        caches: [(cache.name.clone(), vec!["readStore".into()])].into(),
                    },
                )]),
                &state_users,
            )
            .await;
        std::fs::remove_dir_all(&credentials_dir).unwrap();
        applied.unwrap();
        transaction.commit().await.unwrap();

        let key = db
            .rows::<api::Entity>()
            .await
            .into_iter()
            .find(|key| key.name == "ci")
            .expect("the declared key is written");
        let targets = gradient_db::api_keys::target_masks(&connection, key.id)
            .await
            .unwrap();
        assert_eq!((key.permission, key.cache_permission), (0, 0));
        assert_eq!(
            targets.projects.get(&project.id).copied(),
            Some(mask_from(&[
                Permission::ViewProject,
                Permission::TriggerEvaluation
            ]))
        );
        assert_eq!(
            targets.caches.get(&cache.id).copied(),
            Some(cache_mask_from(&[CachePermission::ReadStore]))
        );
        db.finish().await;
    }
}
