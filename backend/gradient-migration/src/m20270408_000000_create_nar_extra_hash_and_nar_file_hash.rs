/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::{
    create_index_sql, drop_index_sql, run,
};

const CREATE_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS public.nar_extra_hash (
    cached_path uuid NOT NULL REFERENCES public.cached_path (id) ON DELETE CASCADE,
    algorithm smallint NOT NULL,
    digest text NOT NULL,
    PRIMARY KEY (cached_path, algorithm)
);
CREATE TABLE IF NOT EXISTS public.nar_file_hash (
    cached_path uuid NOT NULL REFERENCES public.cached_path (id) ON DELETE CASCADE,
    file_path text NOT NULL,
    algorithm smallint NOT NULL,
    digest text NOT NULL,
    PRIMARY KEY (cached_path, file_path, algorithm)
);
CREATE TABLE IF NOT EXISTS public.nar_file_hash_complete (
    cached_path uuid NOT NULL REFERENCES public.cached_path (id) ON DELETE CASCADE,
    algorithm smallint NOT NULL,
    PRIMARY KEY (cached_path, algorithm)
);
"#;

const DROP_TABLES_SQL: &str = r#"
DROP TABLE IF EXISTS public.nar_file_hash_complete;
DROP TABLE IF EXISTS public.nar_file_hash;
DROP TABLE IF EXISTS public.nar_extra_hash;
"#;

const ACTIVE_SBOM_EVALUATION_INDEX: (&str, &str) = (
    "idx_evaluation_sbom_active",
    "ON public.evaluation USING btree (id) WHERE kind = 5 AND status = ANY (ARRAY[0, 1, 2, 3, 4, 8])",
);

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        Some(false)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let (name, definition) = ACTIVE_SBOM_EVALUATION_INDEX;
        run(
            manager,
            vec![
                CREATE_TABLES_SQL.to_owned(),
                drop_index_sql(name),
                create_index_sql(name, definition),
            ],
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run(
            manager,
            vec![
                drop_index_sql(ACTIVE_SBOM_EVALUATION_INDEX.0),
                DROP_TABLES_SQL.to_owned(),
            ],
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_migration_builds_its_evaluation_index_outside_a_transaction() {
        assert_eq!(Migration.use_transaction(), Some(false));
    }
}
