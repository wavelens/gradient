/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_fixtures::database::TestDatabase;

#[tokio::test]
async fn deleting_cached_path_removes_awaiting_row() {
    let db = TestDatabase::create().await;
    db.execute(
        "INSERT INTO cached_path (id, hash, nar_object_storage_key, package, nar_hash, nar_size, created_at) \
         VALUES ('00000000-0000-7000-8000-000000000001', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'k', 'p', 'sha256:x', 1, now()); \
         INSERT INTO nar_awaiting_store_path (cached_path_id) \
         VALUES ('00000000-0000-7000-8000-000000000001')",
    )
    .await;
    let waiting = "SELECT count(*)::text FROM nar_awaiting_store_path";
    assert_eq!(db.texts(waiting).await, vec!["1".to_owned()]);

    db.execute("DELETE FROM cached_path").await;

    assert_eq!(db.texts(waiting).await, vec!["0".to_owned()]);
    db.finish().await;
}
