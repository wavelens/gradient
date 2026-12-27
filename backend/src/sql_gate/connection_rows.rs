/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result};
use sea_orm::{ConnectionTrait, DatabaseConnection};

use crate::amplify::execute;

const STATEMENT_PROJECT_UUID: &str = "11111111-1111-1111-1111-111111111111";
const PAST_WORKER_CONNECTION_COUNT: u32 = 50_000;

const INSERT_CLOSED_PROXY_ADDED_WORKER_CONNECTIONS_SQL: &str = "INSERT INTO worker_connection \
     (id, worker_id, connected_at, disconnected_at, capabilities, proxy_worker_id, display_name) \
     SELECT uuidv7(ended_at - interval '30 minutes' - (now() AT TIME ZONE 'UTC')), 'past-' || n, \
            ended_at - interval '30 minutes', ended_at, '{\"build\": true}', 'proxy', 'VM ' || n \
     FROM (SELECT n, (now() AT TIME ZONE 'UTC') - n * interval '150 seconds' AS ended_at \
           FROM generate_series(1, $1) n) past";

const INSERT_CLOSED_PROXY_CONNECTIONS_SQL: &str = "INSERT INTO worker_connection \
     (id, worker_id, connected_at, disconnected_at, capabilities) \
     SELECT uuidv7(ended_at - interval '1 minute' - (now() AT TIME ZONE 'UTC')), 'proxy', \
            ended_at - interval '1 minute', ended_at, '{}' \
     FROM (SELECT (now() AT TIME ZONE 'UTC') - n * interval '150 seconds' AS ended_at \
           FROM generate_series(1, $1) n) past";

const INSERT_CONNECTED_WORKERS_SQL: &str = "\
     INSERT INTO worker_connection \
         (id, worker_id, connected_at, capabilities, proxy_worker_id, display_name) \
     SELECT uuidv7(-interval '1 hour'), 'connected-' || n, \
            (now() AT TIME ZONE 'UTC') - interval '1 hour', '{\"build\": true}', 'proxy', 'VM ' || n \
     FROM generate_series(1, 50) n; \
     INSERT INTO proxy_added_workers \
         (worker_id, proxy_worker_id, display_name, proxy_proof, added_at) \
     SELECT worker_id, proxy_worker_id, display_name, '{}', connected_at \
     FROM worker_connection WHERE proxy_worker_id = 'proxy' AND disconnected_at IS NULL; \
     INSERT INTO worker_sample (id, worker_id, at, capabilities, max_concurrent_builds) \
     SELECT uuidv7(coalesce(disconnected_at - (now() AT TIME ZONE 'UTC'), -interval '1 minute')), worker_id, \
            coalesce(disconnected_at, (now() AT TIME ZONE 'UTC') - interval '1 minute'), capabilities, 1 \
     FROM worker_connection WHERE proxy_worker_id = 'proxy'";

/// Statements about workers must not read more rows for each past connection of a proxy.
pub async fn write_proxy_rows(db: &DatabaseConnection, scale: u32) -> Result<()> {
    let past = i32::try_from(PAST_WORKER_CONNECTION_COUNT / scale.max(1))?;

    db.execute_unprepared(&insert_project_proxy_worker_sql())
        .await
        .context("write the project and its proxy")?;
    execute(db, INSERT_CLOSED_PROXY_ADDED_WORKER_CONNECTIONS_SQL, past).await?;
    execute(db, INSERT_CLOSED_PROXY_CONNECTIONS_SQL, past).await?;
    db.execute_unprepared(INSERT_CONNECTED_WORKERS_SQL)
        .await
        .context("write the connected workers of the proxy")?;

    println!("proxy: {past} past connections of the proxy and as many of its workers");
    Ok(())
}

fn insert_project_proxy_worker_sql() -> String {
    format!(
        "INSERT INTO project \
             (id, name, display_name, description, public_key, private_key, created_by, created_at) \
         SELECT '{STATEMENT_PROJECT_UUID}', 'gate-proxy', 'gate-proxy', '', '', '', id, now() \
         FROM \"user\" ORDER BY id LIMIT 1; \
         INSERT INTO worker_registration \
             (id, peer_id, worker_id, token_hash, created_at, can_manage_workers) \
         VALUES (uuidv7(), '{STATEMENT_PROJECT_UUID}', 'proxy', '', now(), true)"
    )
}
