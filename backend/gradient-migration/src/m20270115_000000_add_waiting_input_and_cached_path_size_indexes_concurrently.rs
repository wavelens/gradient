/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::{
    create_index_sql, drop_index_sql, run,
};

pub(crate) const INDEXES: [(&str, &str); 2] = [
    (
        "idx-derivation_build-waiting-input",
        "ON public.derivation_build USING btree (derivation) WHERE (derivation_build.wanted \
         AND derivation_build.probed AND NOT derivation_build.cache_available)",
    ),
    (
        "idx-cached_path-id-sizes",
        "ON public.cached_path USING btree (id) INCLUDE (file_size, nar_size)",
    ),
];

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        Some(false)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let statements = INDEXES
            .iter()
            .flat_map(|(name, definition)| {
                [drop_index_sql(name), create_index_sql(name, definition)]
            })
            .collect();
        run(manager, statements).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let statements = INDEXES
            .iter()
            .map(|(name, _)| drop_index_sql(name))
            .collect();
        run(manager, statements).await
    }
}
