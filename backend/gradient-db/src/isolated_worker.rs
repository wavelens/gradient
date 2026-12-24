/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use gradient_types::ProjectId;
use sea_orm::{ConnectionTrait, DbErr};

crate::sql! {
    WORKER_PROJECT = "SELECT project FROM worker_project WHERE worker_id = $1",
        params = [Text("worker")];

    INSERT_WORKER_PROJECT =
        "INSERT INTO worker_project (worker_id, project, created_at) \
         VALUES ($1, $2, now() AT TIME ZONE 'UTC') ON CONFLICT (worker_id) DO NOTHING",
        params = [Text("worker"), ProjectId];
}

pub async fn worker_project<C: ConnectionTrait>(
    db: &C,
    worker_id: &str,
    authorized: &HashSet<ProjectId>,
) -> Result<Option<ProjectId>, DbErr> {
    let stored = stored_project_for_worker(db, worker_id).await?;
    let mut authorized = authorized.iter();
    let (None, Some(only), None) = (stored, authorized.next(), authorized.next()) else {
        return Ok(stored);
    };
    db.execute_raw(INSERT_WORKER_PROJECT.bind([worker_id.into(), only.into_inner().into()]))
        .await?;
    stored_project_for_worker(db, worker_id).await
}

async fn stored_project_for_worker<C: ConnectionTrait>(
    db: &C,
    worker_id: &str,
) -> Result<Option<ProjectId>, DbErr> {
    db.query_one_raw(WORKER_PROJECT.bind([worker_id.into()]))
        .await?
        .map(|row| row.try_get::<uuid::Uuid>("", "project").map(ProjectId::new))
        .transpose()
}
