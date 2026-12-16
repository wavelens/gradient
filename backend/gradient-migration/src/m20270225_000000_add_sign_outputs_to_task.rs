/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.task ADD COLUMN IF NOT EXISTS sign_outputs boolean DEFAULT true NOT NULL;

CREATE OR REPLACE TRIGGER enqueue_signable_change_after_update AFTER UPDATE OF name, project, sign_outputs ON public.task
    FOR EACH ROW WHEN (OLD.name IS DISTINCT FROM NEW.name
                       OR OLD.project IS DISTINCT FROM NEW.project
                       OR OLD.sign_outputs IS DISTINCT FROM NEW.sign_outputs)
    EXECUTE FUNCTION public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures();

CREATE OR REPLACE FUNCTION public.set_unsigned_signature_backfill_requested_at_from_task_signing() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    UPDATE public.project_cache
    SET unsigned_signature_backfill_requested_at = (now() AT TIME ZONE 'UTC')
    WHERE project = NEW.project AND sign_outputs;
    RETURN NULL;
END $$;

CREATE OR REPLACE TRIGGER request_signature_backfill_on_sign_outputs_change AFTER UPDATE OF sign_outputs ON public.task
    FOR EACH ROW WHEN (NEW.sign_outputs AND NOT OLD.sign_outputs)
    EXECUTE FUNCTION public.set_unsigned_signature_backfill_requested_at_from_task_signing();
"#;

const DROP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
DROP TRIGGER IF EXISTS request_signature_backfill_on_sign_outputs_change ON public.task;
DROP FUNCTION IF EXISTS public.set_unsigned_signature_backfill_requested_at_from_task_signing();

CREATE OR REPLACE TRIGGER enqueue_signable_change_after_update AFTER UPDATE OF name, project ON public.task
    FOR EACH ROW WHEN (OLD.name IS DISTINCT FROM NEW.name OR OLD.project IS DISTINCT FROM NEW.project)
    EXECUTE FUNCTION public.queue_sign_sweep_recheck_all_unsigned_cached_path_signatures();

ALTER TABLE public.task DROP COLUMN IF EXISTS sign_outputs;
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
