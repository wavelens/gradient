/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::{
    create_index_sql, drop_index_sql, run,
};

const INDEX: (&str, &str) = (
    "idx-evaluation_message-evaluation-level-md5",
    "ON public.evaluation_message USING btree (evaluation, level, md5(message))",
);
const REPLACED_INDEX: (&str, &str) = (
    "idx-evaluation_message-evaluation",
    "ON public.evaluation_message USING btree (evaluation)",
);

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        Some(false)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let (name, definition) = INDEX;
        run(
            manager,
            vec![
                drop_index_sql(name),
                create_index_sql(name, definition),
                drop_index_sql(REPLACED_INDEX.0),
            ],
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let (name, definition) = REPLACED_INDEX;
        run(
            manager,
            vec![
                drop_index_sql(name),
                create_index_sql(name, definition),
                drop_index_sql(INDEX.0),
            ],
        )
        .await
    }
}
