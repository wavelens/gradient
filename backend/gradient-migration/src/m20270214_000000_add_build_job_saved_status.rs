/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
ALTER TABLE public.build_job ADD COLUMN IF NOT EXISTS status_at_evaluation_end integer;

UPDATE public.build_job bj
SET status_at_evaluation_end = CASE
        WHEN db.status IN (0, 1, 2, 8, 10) OR (db.status <> 5 AND db.updated_at > e.finished_at) THEN 5
        ELSE db.status
    END
FROM public.evaluation e, public.derivation_build db
WHERE e.id = bj.evaluation AND db.id = bj.derivation_build
  AND e.status = 7 AND bj.status_at_evaluation_end IS NULL;

UPDATE public.build_job bj
SET status_at_evaluation_end = CASE WHEN db.status IN (0, 1, 2) THEN 5 WHEN db.status = 8 THEN 4 ELSE db.status END
FROM public.evaluation e, public.derivation_build db
WHERE e.id = bj.evaluation AND db.id = bj.derivation_build
  AND e.status IN (5, 6) AND bj.status_at_evaluation_end IS NULL;

DROP INDEX IF EXISTS public."idx-build_job-evaluation-shared_build";
CREATE INDEX "idx-build_job-evaluation-shared_build" ON public.build_job USING btree (evaluation) INCLUDE (derivation_build, status_at_evaluation_end);

-- Finished evaluations keep the build results from evaluation end. Later evaluations can requeue or rebuild the same shared build. Saved results stay unchanged. Builds that don't finish count as aborted. Evaluations that reopen to run the exec job again keep the saved results, because exec jobs rebuild nothing.
CREATE OR REPLACE FUNCTION public.set_build_job_status_at_evaluation_end_on_evaluation_status_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    updated_build_job_count integer;
BEGIN
    UPDATE public.build_job bj
    SET status_at_evaluation_end = CASE WHEN db.status IN (0, 1, 2) THEN 5 WHEN db.status = 8 THEN 4 ELSE db.status END
    FROM public.derivation_build db
    WHERE db.id = bj.derivation_build AND bj.evaluation = NEW.id AND bj.status_at_evaluation_end IS NULL;
    GET DIAGNOSTICS updated_build_job_count = ROW_COUNT;
    IF updated_build_job_count > 0 THEN
        NEW.graph_version := NEW.graph_version + 1;
    END IF;
    RETURN NEW;
END $$;

CREATE OR REPLACE TRIGGER evaluation_save_build_statuses
    BEFORE UPDATE OF status ON public.evaluation
    FOR EACH ROW WHEN (OLD.status IS DISTINCT FROM NEW.status AND NEW.status IN (5, 6, 7))
    EXECUTE FUNCTION public.set_build_job_status_at_evaluation_end_on_evaluation_status_change();
"#;

const DROP_SQL: &str = r#"
DROP TRIGGER IF EXISTS evaluation_save_build_statuses ON public.evaluation;
DROP FUNCTION IF EXISTS public.set_build_job_status_at_evaluation_end_on_evaluation_status_change();
DROP INDEX IF EXISTS public."idx-build_job-evaluation-shared_build";
ALTER TABLE public.build_job DROP COLUMN IF EXISTS status_at_evaluation_end;
CREATE INDEX "idx-build_job-evaluation-shared_build" ON public.build_job USING btree (evaluation) INCLUDE (derivation_build);
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(ADD_SQL).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DROP_SQL)
            .await?;
        Ok(())
    }
}
