/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::sql_on_one_connection::run_sql_statements_on_one_connection;

const LOCK_TIMEOUT_SQL: &str = "SET lock_timeout = '5s';";

const RESET_LOCK_TIMEOUT_SQL: &str = "RESET lock_timeout;";

pub(crate) const INDEXES: [(&str, &str); 6] = [
    (
        "idx-derivation_build-created_at",
        "ON public.derivation_build USING brin (created_at) WITH (pages_per_range = 16)",
    ),
    (
        "idx-derivation_build-updated_at",
        "ON public.derivation_build USING brin (updated_at) WITH (pages_per_range = 16)",
    ),
    (
        "idx-derivation_build-dispatched_at",
        "ON public.derivation_build USING brin (dispatched_at) WITH (pages_per_range = 16)",
    ),
    (
        "idx-derivation_build-ready_at",
        "ON public.derivation_build USING brin (ready_at) WITH (pages_per_range = 16)",
    ),
    (
        "idx-cached_path_signature-created_at",
        "ON public.cached_path_signature USING btree (created_at)",
    ),
    (
        "idx-derivation_build-blocks-evaluation",
        "ON public.derivation_build USING btree (id) WHERE (derivation_build.status IN (0, 1, 2, 8, 10) \
         AND (derivation_build.wanted OR derivation_build.status IN (1, 2)))",
    ),
];

pub(crate) fn create_index_sql(name: &str, definition: &str) -> String {
    format!("CREATE INDEX CONCURRENTLY \"{name}\" {definition};")
}

pub(crate) fn drop_index_sql(name: &str) -> String {
    format!("DROP INDEX CONCURRENTLY IF EXISTS public.\"{name}\";")
}

pub(crate) async fn run(manager: &SchemaManager<'_>, statements: Vec<String>) -> Result<(), DbErr> {
    let statements: Vec<&str> = std::iter::once(LOCK_TIMEOUT_SQL)
        .chain(statements.iter().map(String::as_str))
        .chain(std::iter::once(RESET_LOCK_TIMEOUT_SQL))
        .collect();
    run_sql_statements_on_one_connection(manager, &statements).await
}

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
