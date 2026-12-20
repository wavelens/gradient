/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

pub const EVALUATION_SHARED_BUILD_COUNTS_SQL: &str = "CREATE OR REPLACE FUNCTION public.evaluation_shared_build_counts(status integer, wanted boolean, missing_runtime_deps integer, OUT active integer, OUT failed integer, OUT queued integer, OUT building integer) RETURNS record \
    LANGUAGE sql IMMUTABLE \
    AS $$ SELECT (((evaluation_shared_build_counts.status IN (0, 1, 2, 8, 10) AND (evaluation_shared_build_counts.wanted OR evaluation_shared_build_counts.status IN (1, 2))) OR (evaluation_shared_build_counts.wanted AND (evaluation_shared_build_counts.status IN (3, 7) AND evaluation_shared_build_counts.missing_runtime_deps > 0))))::int, (evaluation_shared_build_counts.status IN (4, 5, 6, 9))::int, (evaluation_shared_build_counts.status = 1)::int, (evaluation_shared_build_counts.status = 2)::int $$;";

const SHARED_BUILD_MOVED_SQL: &str = "CREATE OR REPLACE FUNCTION public.evaluation_shared_build_moved() RETURNS trigger \
    LANGUAGE plpgsql \
    AS $$ BEGIN IF NOT EXISTS (SELECT id, status, wanted, missing_runtime_deps > 0 FROM new_rows EXCEPT SELECT id, status, wanted, missing_runtime_deps > 0 FROM old_rows) THEN RETURN NULL; END IF; INSERT INTO evaluation_shared_build_delta (evaluation, named, active, failed, queued, building) SELECT m.evaluation, 0, m.active, m.failed, m.queued, m.building FROM (SELECT d.evaluation, sum(d.active)::int AS active, sum(d.failed)::int AS failed, sum(d.queued)::int AS queued, sum(d.building)::int AS building FROM (SELECT bj.evaluation, c.active, c.failed, c.queued, c.building FROM new_rows n CROSS JOIN LATERAL evaluation_shared_build_counts(n.status, n.wanted, n.missing_runtime_deps) c JOIN build_job bj ON bj.derivation_build = n.id UNION ALL SELECT bj.evaluation, -c.active, -c.failed, -c.queued, -c.building FROM old_rows o CROSS JOIN LATERAL evaluation_shared_build_counts(o.status, o.wanted, o.missing_runtime_deps) c JOIN build_job bj ON bj.derivation_build = o.id) d GROUP BY d.evaluation) m JOIN evaluation e ON e.id = m.evaluation WHERE e.status IN (0, 8, 1, 2, 3, 4) AND (m.active, m.failed, m.queued, m.building) <> (0, 0, 0, 0); RETURN NULL; END $$;";

const SHARED_BUILD_NAMED_SQL: &str = "CREATE OR REPLACE FUNCTION public.evaluation_shared_build_named() RETURNS trigger \
    LANGUAGE plpgsql \
    AS $$ BEGIN INSERT INTO evaluation_shared_build_delta (evaluation, named, active, failed, queued, building) SELECT n.evaluation, count(*)::int, sum(c.active)::int, sum(c.failed)::int, sum(c.queued)::int, sum(c.building)::int FROM new_rows n JOIN evaluation e ON e.id = n.evaluation JOIN derivation_build db ON db.id = n.derivation_build CROSS JOIN LATERAL evaluation_shared_build_counts(db.status, db.wanted, db.missing_runtime_deps) c WHERE e.status IN (0, 8, 1, 2, 3, 4) GROUP BY n.evaluation; RETURN NULL; END $$;";

const SHARED_BUILD_UNNAMED_SQL: &str = "CREATE OR REPLACE FUNCTION public.evaluation_shared_build_unnamed() RETURNS trigger \
    LANGUAGE plpgsql \
    AS $$ BEGIN INSERT INTO evaluation_shared_build_delta (evaluation, named, active, failed, queued, building) SELECT o.evaluation, -count(*)::int, -coalesce(sum(c.active), 0)::int, -coalesce(sum(c.failed), 0)::int, -coalesce(sum(c.queued), 0)::int, -coalesce(sum(c.building), 0)::int FROM old_rows o JOIN evaluation e ON e.id = o.evaluation LEFT JOIN derivation_build db ON db.id = o.derivation_build LEFT JOIN LATERAL evaluation_shared_build_counts(db.status, db.wanted, db.missing_runtime_deps) c ON db.id IS NOT NULL WHERE e.status IN (0, 8, 1, 2, 3, 4) GROUP BY o.evaluation; RETURN NULL; END $$;";

fn recount_active_evaluations_sql(counts: &str) -> String {
    format!(
        "WITH active AS (SELECT id FROM public.evaluation WHERE status IN (0, 8, 1, 2, 3, 4)), \
         gone AS (DELETE FROM public.evaluation_shared_build_delta d USING active a WHERE d.evaluation = a.id), \
         c AS (SELECT a.id, count(bj.id)::int AS named, coalesce(sum(x.active), 0)::int AS active, \
                      coalesce(sum(x.failed), 0)::int AS failed, coalesce(sum(x.queued), 0)::int AS queued, \
                      coalesce(sum(x.building), 0)::int AS building \
               FROM active a LEFT JOIN public.build_job bj ON bj.evaluation = a.id \
               LEFT JOIN public.derivation_build db ON db.id = bj.derivation_build \
               LEFT JOIN LATERAL public.evaluation_shared_build_counts({counts}) x ON db.id IS NOT NULL \
               GROUP BY a.id) \
         UPDATE public.evaluation e SET named_shared_builds = c.named, active_shared_builds = c.active, \
         failed_shared_builds = c.failed, queued_shared_builds = c.queued, building_shared_builds = c.building \
         FROM c WHERE e.id = c.id"
    )
}

fn baseline_function(name: &str) -> &'static str {
    let start = crate::BASELINE_MIGRATION_SQL
        .find(&format!("CREATE FUNCTION public.{name}("))
        .expect("the function in the baseline");
    let rest = &crate::BASELINE_MIGRATION_SQL[start..];
    &rest[..rest.find("$$;").expect("the function end") + 3]
}

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let recount =
            recount_active_evaluations_sql("db.status, db.wanted, db.missing_runtime_deps");
        run_all(
            manager,
            &[
                "LOCK TABLE public.derivation_build, public.build_job IN SHARE ROW EXCLUSIVE MODE",
                EVALUATION_SHARED_BUILD_COUNTS_SQL,
                SHARED_BUILD_MOVED_SQL,
                SHARED_BUILD_NAMED_SQL,
                SHARED_BUILD_UNNAMED_SQL,
                "DROP FUNCTION IF EXISTS public.evaluation_shared_build_counts(integer, boolean)",
                &recount,
            ],
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let recount = recount_active_evaluations_sql("db.status, db.wanted");
        let [counts, moved, named, unnamed] = [
            "evaluation_shared_build_counts",
            "evaluation_shared_build_moved",
            "evaluation_shared_build_named",
            "evaluation_shared_build_unnamed",
        ]
        .map(|name| {
            baseline_function(name).replacen("CREATE FUNCTION", "CREATE OR REPLACE FUNCTION", 1)
        });
        run_all(
            manager,
            &[
                "LOCK TABLE public.derivation_build, public.build_job IN SHARE ROW EXCLUSIVE MODE",
                &counts,
                &moved,
                &named,
                &unnamed,
                "DROP FUNCTION IF EXISTS public.evaluation_shared_build_counts(integer, boolean, integer)",
                &recount,
            ],
        )
        .await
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
