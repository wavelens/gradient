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

-- Completed evaluations keep the build results from the end of the evaluation. Later evaluations can requeue or rebuild the same shared build. The saved results stay the same. Builds that did not finish end up as aborted. Reopened evaluations discard the saved results.
CREATE OR REPLACE FUNCTION public.set_build_job_status_at_evaluation_end_on_evaluation_status_change() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NEW.status IN (5, 6, 7) THEN
        UPDATE public.build_job bj
        SET status_at_evaluation_end = CASE WHEN db.status IN (0, 1, 2) THEN 5 WHEN db.status = 8 THEN 4 ELSE db.status END
        FROM public.derivation_build db
        WHERE db.id = bj.derivation_build AND bj.evaluation = NEW.id;
    ELSE
        UPDATE public.build_job SET status_at_evaluation_end = NULL
        WHERE evaluation = NEW.id AND status_at_evaluation_end IS NOT NULL;
    END IF;
    NEW.graph_version := NEW.graph_version + 1;
    RETURN NEW;
END $$;

CREATE OR REPLACE TRIGGER evaluation_save_build_statuses
    BEFORE UPDATE OF status ON public.evaluation
    FOR EACH ROW WHEN (OLD.status IS DISTINCT FROM NEW.status
                       AND (NEW.status IN (5, 6, 7) OR OLD.status IN (5, 6, 7)))
    EXECUTE FUNCTION public.set_build_job_status_at_evaluation_end_on_evaluation_status_change();
"#;

const DROP_SQL: &str = r#"
DROP TRIGGER IF EXISTS evaluation_save_build_statuses ON public.evaluation;
DROP FUNCTION IF EXISTS public.set_build_job_status_at_evaluation_end_on_evaluation_status_change();
ALTER TABLE public.build_job DROP COLUMN IF EXISTS status_at_evaluation_end;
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
