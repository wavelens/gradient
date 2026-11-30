/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::{
    create_index_sql, drop_index_sql, run,
};

const BUILD_JOB_LOOKUP_INDEX: (&str, &str) = (
    "idx-build_attempt-build_job",
    "ON public.build_attempt USING btree (build_job) WHERE (build_job IS NOT NULL)",
);

/// Deleting jobs no longer rewrites their attempts. Readers join `build_job`, so an attempt whose
/// job is gone reads as an attempt without a job.
const DROP_BUILD_JOB_FOREIGN_KEY_SQL: &str =
    "ALTER TABLE public.build_attempt DROP CONSTRAINT IF EXISTS build_attempt_build_job_fkey;";

const ADD_BUILD_JOB_FOREIGN_KEY_SQL: &str = "ALTER TABLE public.build_attempt \
     ADD CONSTRAINT build_attempt_build_job_fkey FOREIGN KEY (build_job) \
     REFERENCES public.build_job(id) ON DELETE SET NULL NOT VALID;";

const CLEAR_DELETED_BUILD_JOBS_SQL: &str = "UPDATE public.build_attempt a SET build_job = NULL \
     WHERE a.build_job IS NOT NULL \
       AND NOT EXISTS (SELECT 1 FROM public.build_job j WHERE j.id = a.build_job);";

const VALIDATE_BUILD_JOB_FOREIGN_KEY_SQL: &str =
    "ALTER TABLE public.build_attempt VALIDATE CONSTRAINT build_attempt_build_job_fkey;";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        Some(false)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let (name, _) = BUILD_JOB_LOOKUP_INDEX;
        run(
            manager,
            vec![
                DROP_BUILD_JOB_FOREIGN_KEY_SQL.to_owned(),
                drop_index_sql(name),
            ],
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let (name, definition) = BUILD_JOB_LOOKUP_INDEX;
        run(
            manager,
            vec![
                drop_index_sql(name),
                create_index_sql(name, definition),
                DROP_BUILD_JOB_FOREIGN_KEY_SQL.to_owned(),
                ADD_BUILD_JOB_FOREIGN_KEY_SQL.to_owned(),
                CLEAR_DELETED_BUILD_JOBS_SQL.to_owned(),
                VALIDATE_BUILD_JOB_FOREIGN_KEY_SQL.to_owned(),
            ],
        )
        .await
    }
}
