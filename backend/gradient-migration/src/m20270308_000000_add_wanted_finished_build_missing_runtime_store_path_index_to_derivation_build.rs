/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::{
    create_index_sql, drop_index_sql, run,
};

pub(crate) const INDEX: (&str, &str) = (
    "idx-derivation_build-finished-missing-runtime-paths",
    "ON public.derivation_build USING btree (id) WHERE (derivation_build.wanted \
     AND (derivation_build.status IN (3, 7) AND derivation_build.missing_runtime_deps > 0))",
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
            vec![drop_index_sql(name), create_index_sql(name, definition)],
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run(manager, vec![drop_index_sql(INDEX.0)]).await
    }
}
