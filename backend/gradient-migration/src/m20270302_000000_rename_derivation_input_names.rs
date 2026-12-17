/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    r#"DO $$
    BEGIN
        IF EXISTS (SELECT 1 FROM information_schema.columns
                   WHERE table_schema = 'public' AND table_name = 'derivation'
                     AND column_name = 'walked') THEN
            ALTER TABLE public.derivation RENAME COLUMN walked TO inputs_recorded;
            ALTER TABLE public.derivation
                RENAME COLUMN unwalked_inputs TO unrecorded_input_closure_count;
        END IF;
    END $$"#,
    "DROP FUNCTION IF EXISTS public.ripple_unwalked_inputs(uuid[], boolean)",
    ADJUST_UNRECORDED_INPUT_COUNTS_SQL,
];

pub const ADJUST_UNRECORDED_INPUT_COUNTS_SQL: &str = r#"CREATE OR REPLACE FUNCTION public.adjust_unrecorded_input_counts(frontier uuid[], down boolean) RETURNS SETOF uuid
    LANGUAGE plpgsql
    AS $$
DECLARE
    wave uuid[] := frontier;
    parents uuid[];
    counts int[];
BEGIN
    WHILE cardinality(wave) > 0 LOOP
        SELECT coalesce(array_agg(x.derivation ORDER BY x.derivation), '{}'),
               coalesce(array_agg(x.n ORDER BY x.derivation), '{}')
          INTO parents, counts
          FROM (SELECT e.derivation, count(*)::int AS n FROM derivation_dependency e
                 WHERE e.dependency = ANY(wave) AND e.kind IN (0, 2)
                 GROUP BY e.derivation) x;
        EXIT WHEN cardinality(parents) = 0;
        PERFORM 1 FROM derivation WHERE id = ANY(parents) ORDER BY id FOR NO KEY UPDATE;
        WITH moved AS (
            UPDATE derivation d
               SET unrecorded_input_closure_count = d.unrecorded_input_closure_count + CASE WHEN down THEN -c.n ELSE c.n END
              FROM unnest(parents, counts) AS c(id, n)
             WHERE d.id = c.id
            RETURNING d.id, (d.inputs_recorded AND d.unrecorded_input_closure_count = CASE WHEN down THEN 0 ELSE c.n END) AS flipped)
        SELECT coalesce(array_agg(id ORDER BY id), '{}') INTO wave FROM moved WHERE flipped;
        RETURN QUERY SELECT unnest(wave);
    END LOOP;
END $$;"#;

const DOWN_STATEMENTS: &[&str] = &[
    "SET LOCAL lock_timeout = '5s'",
    "DROP FUNCTION IF EXISTS public.adjust_unrecorded_input_counts(uuid[], boolean)",
    "ALTER TABLE public.derivation RENAME COLUMN inputs_recorded TO walked",
    "ALTER TABLE public.derivation \
     RENAME COLUMN unrecorded_input_closure_count TO unwalked_inputs",
];

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run_all(manager, UP_STATEMENTS).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run_all(manager, DOWN_STATEMENTS).await?;
        let baseline_function =
            crate::find_function_statement(crate::BASELINE_MIGRATION_SQL, "ripple_unwalked_inputs")
                .expect("the ripple_unwalked_inputs function in the baseline");
        run_all(manager, &[baseline_function]).await
    }
}

async fn run_all(manager: &SchemaManager<'_>, statements: &[&str]) -> Result<(), DbErr> {
    for statement in statements {
        manager
            .get_connection()
            .execute_unprepared(statement)
            .await?;
    }
    Ok(())
}
