/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::{
    drop_index_sql, run,
};

const OPEN_CONNECTION_INDEX: &str = "idx-worker_connection-worker_id-open";

const CLOSE_DUPLICATE_OPEN_CONNECTIONS_SQL: &str = "UPDATE public.worker_connection c \
     SET disconnected_at = (now() AT TIME ZONE 'UTC'), reason = 1 \
     WHERE c.disconnected_at IS NULL \
       AND EXISTS (SELECT 1 FROM public.worker_connection n \
                   WHERE n.worker_id = c.worker_id AND n.disconnected_at IS NULL \
                     AND (n.connected_at, n.id) > (c.connected_at, c.id));";

fn create_unique_open_connection_index_sql() -> String {
    format!(
        "CREATE UNIQUE INDEX CONCURRENTLY \"{OPEN_CONNECTION_INDEX}\" \
         ON public.worker_connection USING btree (worker_id) WHERE (disconnected_at IS NULL);"
    )
}

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        Some(false)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run(
            manager,
            vec![
                drop_index_sql(OPEN_CONNECTION_INDEX),
                CLOSE_DUPLICATE_OPEN_CONNECTIONS_SQL.to_owned(),
                create_unique_open_connection_index_sql(),
            ],
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run(manager, vec![drop_index_sql(OPEN_CONNECTION_INDEX)]).await
    }
}
