/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::http::StatusCode;

use super::chunked_upload_across_servers_on_real_db::start_three_servers_with_cache_admin;

const DRV_HASH: &str = "1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f";

#[tokio::test]
async fn cache_admin_removes_a_drv_text_once_and_the_cache_never_serves_it() {
    let setup = start_three_servers_with_cache_admin().await;
    let (db, cache) = (&setup.db, setup.cache);
    let cache_name = format!("cache-{}", cache.into_inner().simple());
    db.execute(&format!(
        "INSERT INTO derivation (id, hash, name, architecture, inputs_recorded, created_at) \
         VALUES (uuidv7(), '{DRV_HASH}', 'hello', '', true, now()); \
         INSERT INTO derivation_text SELECT id, '' FROM derivation; \
         INSERT INTO derivation_text_producer (derivation, writable_cache_uuids) \
         SELECT id, ARRAY['{cache}'::uuid] FROM derivation"
    ))
    .await;
    let get_narinfo = async || {
        setup.servers[0]
            .get(&format!("/cache/{cache_name}/{DRV_HASH}.narinfo"))
            .await
            .status_code()
    };
    let delete = async || {
        setup.servers[0]
            .delete(&format!("/api/v1/caches/{cache_name}/nars/{DRV_HASH}"))
            .add_header("authorization", setup.authorization.clone())
            .await
            .status_code()
    };

    assert_ne!(get_narinfo().await, StatusCode::OK);
    assert_eq!(delete().await, StatusCode::NO_CONTENT);
    assert_eq!(delete().await, StatusCode::NOT_FOUND);
    assert_ne!(get_narinfo().await, StatusCode::OK);

    let rows = db
        .texts(
            "SELECT writable_cache_uuids::text FROM derivation_text_producer \
             UNION ALL SELECT store_path_hash FROM removed_store_paths \
             UNION ALL SELECT metadata->>'store_path' FROM audit_log",
        )
        .await;
    assert_eq!(
        rows,
        [
            "{}".to_owned(),
            DRV_HASH.to_owned(),
            format!("/nix/store/{DRV_HASH}-hello.drv"),
        ]
    );
    drop(setup.servers);
    setup.db.finish().await;
}
