/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::api_keys::{
    ApiKeyTargetMasks, replace_target_masks, target_masks, target_masks_of,
};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows::{cache, project, user};
use gradient_types::{ApiId, MApi};
use sea_orm::{ActiveModelTrait, IntoActiveModel};
use std::collections::BTreeMap;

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
