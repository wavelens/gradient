/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::{
    create_index_sql, drop_index_sql, run,
};

const INDEXES: [(&str, &str); 2] = [
    (
        "idx-dispatched_job-evaluation_id",
        "ON public.dispatched_job USING btree (evaluation_id)",
    ),
    (
        "idx-phase_event-subject_id",
        "ON public.phase_event USING btree (subject_id)",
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
        run(
            manager,
            INDEXES
                .into_iter()
                .flat_map(|(name, definition)| {
                    [drop_index_sql(name), create_index_sql(name, definition)]
                })
                .collect(),
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run(
            manager,
            INDEXES
                .into_iter()
                .map(|(name, _)| drop_index_sql(name))
                .collect(),
        )
        .await
    }
}
