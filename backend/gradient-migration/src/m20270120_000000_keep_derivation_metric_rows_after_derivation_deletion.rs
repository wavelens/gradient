/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::{
    create_index_sql, drop_index_sql, run,
};

const ADD_DERIVATION_TRAIT_COLUMNS_SQL: &str = "ALTER TABLE public.derivation_metric \
     ADD COLUMN IF NOT EXISTS required_features text[] NOT NULL DEFAULT '{}', \
     ADD COLUMN IF NOT EXISTS prefer_local_build boolean NOT NULL DEFAULT false, \
     ADD COLUMN IF NOT EXISTS output_count integer NOT NULL DEFAULT 0, \
     ADD COLUMN IF NOT EXISTS output_hashes text[] NOT NULL DEFAULT '{}', \
     ADD COLUMN IF NOT EXISTS output_nar_bytes bigint, \
     ADD COLUMN IF NOT EXISTS dispatched_job uuid, \
     ADD COLUMN IF NOT EXISTS upload_ms bigint, \
     ADD COLUMN IF NOT EXISTS completed_at timestamp without time zone;";

const LATEST_WRITE_TIME_INDEX: (&str, &str) = (
    "idx-derivation_metric-completed_at-or-created_at",
    "ON public.derivation_metric USING btree ((coalesce(completed_at, created_at)))",
);

/// A metric row takes the traits of its derivation, the latest completed job of its build on its
/// worker and that job's upload time, the same values the build history loader read through the
/// derivation before. A row with such a job counts as completed when it was written.
pub(crate) const COPY_SQL: &str = r#"
UPDATE public.derivation_metric m
SET required_features = coalesce(
        (SELECT array_agg(s.name::text ORDER BY s.name COLLATE "C")
         FROM public.derivation_feature f JOIN public.system_requirement s ON s.id = f.feature
         WHERE f.derivation = m.derivation AND s.kind = 'feature'), '{}'),
    prefer_local_build = d.prefer_local_build,
    output_count = (SELECT count(*) FROM public.derivation_output o WHERE o.derivation = m.derivation),
    output_hashes = coalesce(
        (SELECT array_agg(o.hash ORDER BY o.name COLLATE "C") FILTER (WHERE o.hash IS NOT NULL)
         FROM public.derivation_output o WHERE o.derivation = m.derivation), '{}'),
    output_nar_bytes = (
        SELECT CASE WHEN count(*) = count(sized.nar_size) THEN sum(sized.nar_size)::bigint END
        FROM public.derivation_output o
        CROSS JOIN LATERAL (
            SELECT coalesce(o.nar_size,
                            (SELECT max(c.nar_size) FROM public.cached_path c WHERE c.hash = o.hash))
                       AS nar_size
        ) sized
        WHERE o.derivation = m.derivation),
    (dispatched_job, upload_ms, completed_at) = (
        SELECT j.id,
               (SELECT sum(p.end_ms - p.start_ms)::bigint
                FROM public.dispatched_job_phase p
                WHERE p.dispatched_job = j.id AND p.phase = 11 AND p.parent_seq IS NULL),
               m.created_at
        FROM public.derivation_build b
        JOIN public.dispatched_job j ON j.job_id = 'build:' || b.id
        WHERE b.derivation = m.derivation AND j.worker_id = m.worker_id AND j.outcome = 0
        ORDER BY j.dispatched_at DESC LIMIT 1)
FROM public.derivation d
WHERE d.id = m.derivation AND m.dispatched_job IS NULL AND m.output_count = 0
"#;

const DROP_DERIVATION_FOREIGN_KEY_SQL: &str = "ALTER TABLE public.derivation_metric \
     DROP CONSTRAINT IF EXISTS \"fk-derivation_metric-derivation\";";

const DELETE_ROWS_OF_DELETED_DERIVATIONS_SQL: &str = "DELETE FROM public.derivation_metric m \
     WHERE NOT EXISTS (SELECT 1 FROM public.derivation d WHERE d.id = m.derivation);";

const ADD_DERIVATION_FOREIGN_KEY_SQL: &str = "ALTER TABLE public.derivation_metric \
     ADD CONSTRAINT \"fk-derivation_metric-derivation\" FOREIGN KEY (derivation) \
     REFERENCES public.derivation(id) ON DELETE CASCADE NOT VALID;";

const VALIDATE_DERIVATION_FOREIGN_KEY_SQL: &str = "ALTER TABLE public.derivation_metric \
     VALIDATE CONSTRAINT \"fk-derivation_metric-derivation\";";

const DROP_DERIVATION_TRAIT_COLUMNS_SQL: &str = "ALTER TABLE public.derivation_metric \
     DROP COLUMN IF EXISTS required_features, DROP COLUMN IF EXISTS prefer_local_build, \
     DROP COLUMN IF EXISTS output_count, DROP COLUMN IF EXISTS output_hashes, \
     DROP COLUMN IF EXISTS output_nar_bytes, DROP COLUMN IF EXISTS dispatched_job, \
     DROP COLUMN IF EXISTS upload_ms, DROP COLUMN IF EXISTS completed_at;";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        Some(false)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let (index, definition) = LATEST_WRITE_TIME_INDEX;
        run(
            manager,
            vec![
                ADD_DERIVATION_TRAIT_COLUMNS_SQL.to_owned(),
                COPY_SQL.to_owned(),
                DROP_DERIVATION_FOREIGN_KEY_SQL.to_owned(),
                drop_index_sql(index),
                create_index_sql(index, definition),
            ],
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let (index, _) = LATEST_WRITE_TIME_INDEX;
        run(
            manager,
            vec![
                drop_index_sql(index),
                DROP_DERIVATION_FOREIGN_KEY_SQL.to_owned(),
                ADD_DERIVATION_FOREIGN_KEY_SQL.to_owned(),
                DELETE_ROWS_OF_DELETED_DERIVATIONS_SQL.to_owned(),
                VALIDATE_DERIVATION_FOREIGN_KEY_SQL.to_owned(),
                DROP_DERIVATION_TRAIT_COLUMNS_SQL.to_owned(),
            ],
        )
        .await
    }
}
