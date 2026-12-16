/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::api_keys::{
    ApiKeyTargetMasks, get_owner_projects_and_caches, replace_target_masks, target_masks,
    target_masks_of,
};
use gradient_entity::api::ApiKeyOwner;
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows::{cache, project, project_cache_link, user};
use gradient_types::permissions::CachePermission;
use gradient_types::{ApiId, CacheId, MApi, MCache, ProjectCacheId};
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use std::collections::BTreeMap;

#[tokio::test]
async fn a_project_key_holds_on_each_linked_cache_only_what_the_project_does_there() {
    let db = TestDatabase::create().await;
    let connection = db.connection();
    user()
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
    let project = project()
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
    let mut linked = Vec::new();
    for (name, mode) in [
        ("read-write", CacheSubscriptionMode::ReadWrite),
        ("read-only", CacheSubscriptionMode::ReadOnly),
        ("write-only", CacheSubscriptionMode::WriteOnly),
    ] {
        let cache = MCache {
            id: CacheId::now_v7(),
            name: name.into(),
            ..cache()
        }
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
        project_cache_link(ProjectCacheId::now_v7(), project.id, cache.id, mode)
            .into_active_model()
            .insert(&connection)
            .await
            .unwrap();
        linked.push(cache.id);
    }
    let [read_write, read_only, write_only] = linked[..] else {
        unreachable!()
    };
    let read = CachePermission::ViewCache.bit() | CachePermission::ReadStore.bit();
    let write = CachePermission::ViewCache.bit() | CachePermission::WriteStore.bit();

    let allowed = get_owner_projects_and_caches(&connection, ApiKeyOwner::Project(project.id))
        .await
        .unwrap()
        .expect("a project key has an owner limit");
    assert_eq!(
        allowed.caches,
        BTreeMap::from([
            (read_write, read | write),
            (read_only, read),
            (write_only, write),
        ]),
    );
    assert_eq!(
        allowed.excess_cache_permissions(write_only, read),
        CachePermission::ReadStore.bit(),
    );
    assert_eq!(
        allowed.excess_cache_permissions(read_write, read | write),
        0
    );

    let mut stored = ApiKeyTargetMasks {
        projects: BTreeMap::new(),
        caches: BTreeMap::from([(write_only, read | write), (read_only, read | write)]),
    };
    stored.retain_project_and_cache_ids(&allowed);
    assert_eq!(
        stored.caches,
        BTreeMap::from([(write_only, write), (read_only, read)]),
    );
    db.finish().await;
}

#[tokio::test]
async fn replacing_target_masks_overwrites_previous_rows_and_reads_back() {
    let db = TestDatabase::create().await;
    let connection = db.connection();
    let owner = user()
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
    let project = project()
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
    let cache = cache()
        .into_active_model()
        .insert(&connection)
        .await
        .unwrap();
    let key = MApi {
        id: ApiId::now_v7(),
        owned_by: Some(owner.id),
        name: "deploy".into(),
        key: "hash".into(),
        last_used_at: gradient_types::now(),
        created_at: gradient_types::now(),
        ..Default::default()
    }
    .into_active_model()
    .insert(&connection)
    .await
    .unwrap();

    let first = ApiKeyTargetMasks {
        projects: BTreeMap::from([(project.id, 5)]),
        caches: BTreeMap::from([(cache.id, 7)]),
    };
    replace_target_masks(&connection, key.id, &first)
        .await
        .unwrap();
    assert_eq!(target_masks(&connection, key.id).await.unwrap(), first);

    let second = ApiKeyTargetMasks {
        projects: BTreeMap::from([(project.id, 9)]),
        caches: BTreeMap::new(),
    };
    replace_target_masks(&connection, key.id, &second)
        .await
        .unwrap();
    assert_eq!(target_masks(&connection, key.id).await.unwrap(), second);
    assert_eq!(
        target_masks_of(&connection, &[key.id])
            .await
            .unwrap()
            .remove(&key.id),
        Some(second),
    );
    db.finish().await;
}
