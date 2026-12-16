/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_types::ids::ApiKeyProjectCachePermissionId;
use gradient_types::permissions::{CachePermission, PermissionMask};
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel,
    QueryFilter, QueryOrder,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApiKeyTargetMasks {
    pub projects: BTreeMap<ProjectId, PermissionMask>,
    pub caches: BTreeMap<CacheId, PermissionMask>,
}

impl ApiKeyTargetMasks {
    pub fn is_empty(&self) -> bool {
        self.projects.is_empty() && self.caches.is_empty()
    }

    fn add(&mut self, row: MApiKeyProjectCachePermission) {
        match (row.project, row.cache) {
            (Some(project), _) => {
                self.projects.insert(project, row.permission);
            }
            (None, Some(cache)) => {
                self.caches.insert(cache, row.permission);
            }
            (None, None) => {}
        }
    }

    pub fn retain_project_and_cache_ids(&mut self, allowed: &AllowedProjectCachePermissions) {
        self.projects
            .retain(|project, _| allowed.projects.contains(project));
        self.caches.retain(|cache, mask| {
            *mask &= !allowed.excess_cache_permissions(*cache, *mask);
            allowed.caches.contains_key(cache)
        });
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AllowedProjectCachePermissions {
    pub projects: BTreeSet<ProjectId>,
    pub caches: BTreeMap<CacheId, PermissionMask>,
}

impl AllowedProjectCachePermissions {
    pub fn excess_cache_permissions(&self, cache: CacheId, mask: PermissionMask) -> PermissionMask {
        mask & !self.caches.get(&cache).copied().unwrap_or(0)
    }
}

pub async fn get_owner_projects_and_caches<C: ConnectionTrait>(
    db: &C,
    owner: ApiKeyOwner,
) -> Result<Option<AllowedProjectCachePermissions>, DbErr> {
    Ok(match owner {
        ApiKeyOwner::User(_) => None,
        ApiKeyOwner::Project(project) => {
            let view = CachePermission::ViewCache.bit();
            let mut caches: BTreeMap<CacheId, PermissionMask> = BTreeMap::new();
            for cache in crate::cache_paths::project_read_caches(db, project).await? {
                *caches.entry(cache).or_default() |= view | CachePermission::ReadStore.bit();
            }
            for cache in crate::cache_paths::project_write_caches(db, project).await? {
                *caches.entry(cache).or_default() |= view | CachePermission::WriteStore.bit();
            }
            Some(AllowedProjectCachePermissions {
                projects: BTreeSet::from([project]),
                caches,
            })
        }
        ApiKeyOwner::Cache(cache) => Some(AllowedProjectCachePermissions {
            projects: BTreeSet::new(),
            caches: BTreeMap::from([(cache, PermissionMask::MAX)]),
        }),
    })
}

fn owned_by(owner: ApiKeyOwner) -> Condition {
    let condition = Condition::all();
    match owner {
        ApiKeyOwner::User(user) => condition.add(CApi::OwnedBy.eq(user)),
        ApiKeyOwner::Project(project) => condition.add(CApi::OwnedByProject.eq(project)),
        ApiKeyOwner::Cache(cache) => condition.add(CApi::CacheId.eq(cache)),
    }
}

pub async fn target_masks<C: ConnectionTrait>(
    db: &C,
    api: ApiId,
) -> Result<ApiKeyTargetMasks, DbErr> {
    Ok(target_masks_of(db, &[api])
        .await?
        .remove(&api)
        .unwrap_or_default())
}

pub async fn target_masks_of<C: ConnectionTrait>(
    db: &C,
    apis: &[ApiId],
) -> Result<HashMap<ApiId, ApiKeyTargetMasks>, DbErr> {
    let rows = EApiKeyProjectCachePermission::find()
        .filter(CApiKeyProjectCachePermission::Api.is_in(apis.iter().copied()))
        .all(db)
        .await?;
    let mut masks: HashMap<ApiId, ApiKeyTargetMasks> = HashMap::new();
    for row in rows {
        masks.entry(row.api).or_default().add(row);
    }
    Ok(masks)
}

pub async fn replace_target_masks<C: ConnectionTrait>(
    db: &C,
    api: ApiId,
    masks: &ApiKeyTargetMasks,
) -> Result<(), DbErr> {
    EApiKeyProjectCachePermission::delete_many()
        .filter(CApiKeyProjectCachePermission::Api.eq(api))
        .exec(db)
        .await?;
    let rows = masks
        .projects
        .iter()
        .map(|(project, permission)| (Some(*project), None, *permission))
        .chain(
            masks
                .caches
                .iter()
                .map(|(cache, permission)| (None, Some(*cache), *permission)),
        )
        .map(
            |(project, cache, permission)| AApiKeyProjectCachePermission {
                id: Set(ApiKeyProjectCachePermissionId::now_v7()),
                api: Set(api),
                project: Set(project),
                cache: Set(cache),
                permission: Set(permission),
            },
        )
        .collect::<Vec<_>>();
    if !rows.is_empty() {
        EApiKeyProjectCachePermission::insert_many(rows)
            .exec(db)
            .await?;
    }
    Ok(())
}

pub async fn list_by_owner<C: ConnectionTrait>(
    db: &C,
    owner: ApiKeyOwner,
) -> Result<Vec<MApi>, DbErr> {
    EApi::find()
        .filter(owned_by(owner))
        .order_by_desc(CApi::CreatedAt)
        .all(db)
        .await
}

pub async fn by_owner_and_name<C: ConnectionTrait>(
    db: &C,
    owner: ApiKeyOwner,
    name: &str,
) -> Result<Option<MApi>, DbErr> {
    EApi::find()
        .filter(owned_by(owner).add(CApi::Name.eq(name)))
        .one(db)
        .await
}

pub async fn other_with_name<C: ConnectionTrait>(
    db: &C,
    owner: ApiKeyOwner,
    name: &str,
    api_key: ApiId,
) -> Result<Option<MApi>, DbErr> {
    EApi::find()
        .filter(
            owned_by(owner)
                .add(CApi::Name.eq(name))
                .add(CApi::Id.ne(api_key)),
        )
        .one(db)
        .await
}

pub async fn by_key_hash<C: ConnectionTrait>(
    db: &C,
    key_hash: &str,
) -> Result<Option<MApi>, DbErr> {
    EApi::find().filter(CApi::Key.eq(key_hash)).one(db).await
}

pub async fn stamp_last_used<C: ConnectionTrait>(
    db: &C,
    api_key: MApi,
    at: NaiveDateTime,
) -> Result<(), DbErr> {
    let mut active = api_key.into_active_model();
    active.last_used_at = Set(at);
    active.save(db).await?;
    Ok(())
}

pub async fn set_api_key_secret_hash_and_clear_last_used_at<C: ConnectionTrait>(
    db: &C,
    api_key: MApi,
    key_hash: String,
) -> Result<MApi, DbErr> {
    let mut active = api_key.into_active_model();
    active.key = Set(key_hash);
    active.last_used_at = Set(*consts::NULL_TIME);
    active.update(db).await
}

pub async fn revoke<C: ConnectionTrait>(
    db: &C,
    api_key: MApi,
    at: NaiveDateTime,
) -> Result<MApi, DbErr> {
    let mut active = api_key.into_active_model();
    active.revoked_at = Set(Some(at));
    active.update(db).await
}
