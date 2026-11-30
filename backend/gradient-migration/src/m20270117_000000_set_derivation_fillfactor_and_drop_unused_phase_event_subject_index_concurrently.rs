/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::{
    create_index_sql, drop_index_sql, run,
};

const UNUSED_PHASE_EVENT_SUBJECT_INDEX: (&str, &str) = (
    "idx-phase_event-subject",
    "ON public.phase_event USING btree (subject_kind, subject_id, at)",
);

/// Rows written to new pages keep a tenth of each page free, so an update of a derivation can
/// stay on its page and skip the index writes. Existing pages keep their layout until rewritten.
const SET_DERIVATION_FILLFACTOR_SQL: &str = "ALTER TABLE public.derivation SET (fillfactor = 90);";

const RESET_DERIVATION_FILLFACTOR_SQL: &str = "ALTER TABLE public.derivation RESET (fillfactor);";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        Some(false)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let (name, _) = UNUSED_PHASE_EVENT_SUBJECT_INDEX;
        run(
            manager,
            vec![
                SET_DERIVATION_FILLFACTOR_SQL.to_owned(),
                drop_index_sql(name),
            ],
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let (name, definition) = UNUSED_PHASE_EVENT_SUBJECT_INDEX;
        run(
            manager,
            vec![
                RESET_DERIVATION_FILLFACTOR_SQL.to_owned(),
                drop_index_sql(name),
                create_index_sql(name, definition),
            ],
        )
        .await
    }
}
