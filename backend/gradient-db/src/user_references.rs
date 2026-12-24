/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::ids::UserId;
use sea_orm::{ConnectionTrait, DbErr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletionBlockingObject {
    pub kind: String,
    pub name: String,
}

crate::sql! {
    BLOCKING_CREATED_BY_REFERENCES = r#"
SELECT kind, name FROM (
    SELECT 'project' AS kind, name::text FROM project WHERE created_by = $1
    UNION ALL SELECT 'cache', name FROM cache WHERE created_by = $1
    UNION ALL SELECT 'task', name FROM task WHERE created_by = $1
    UNION ALL SELECT 'task action', name FROM task_action WHERE created_by = $1
    UNION ALL SELECT 'webhook', name FROM webhook WHERE created_by = $1
    UNION ALL SELECT 'Git host connection', name FROM git_host_connection WHERE created_by = $1
) AS created
ORDER BY kind, name
LIMIT 20
"#,
        params = [UserId],
        tier = Sweep;
}

pub async fn blocking_created_by_references<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<Vec<DeletionBlockingObject>, DbErr> {
    db.query_all_raw(BLOCKING_CREATED_BY_REFERENCES.bind([user.into_inner().into()]))
        .await?
        .iter()
        .map(|row| {
            Ok(DeletionBlockingObject {
                kind: row.try_get("", "kind")?,
                name: row.try_get("", "name")?,
            })
        })
        .collect()
}
