/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS public.channel_update (
    id uuid NOT NULL,
    task uuid NOT NULL,
    evaluation uuid,
    commit_hash bytea NOT NULL,
    advanced_at timestamp without time zone NOT NULL,
    evaluation_created_at timestamp without time zone NOT NULL,
    tarball text,
    has_default_nix boolean NOT NULL,
    CONSTRAINT channel_update_pkey PRIMARY KEY (id),
    CONSTRAINT "fk-channel_update-task" FOREIGN KEY (task)
        REFERENCES public.task(id) ON DELETE CASCADE,
    CONSTRAINT "fk-channel_update-evaluation" FOREIGN KEY (evaluation)
        REFERENCES public.evaluation(id) ON DELETE SET NULL,
    CONSTRAINT "unique-channel_update-task-evaluation" UNIQUE (task, evaluation)
);

CREATE INDEX IF NOT EXISTS "idx-channel_update-task-advanced_at"
    ON public.channel_update USING btree (task, advanced_at DESC);

CREATE INDEX IF NOT EXISTS "idx-channel_update-evaluation"
    ON public.channel_update USING btree (evaluation);

CREATE OR REPLACE FUNCTION public.channel_advance_pending_delivery_on_evaluation_completed() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND OLD.status = 5 THEN
        RETURN NULL;
    END IF;
    INSERT INTO public.pending_delivery (id, kind, key, payload, created_at, next_attempt_at)
    SELECT uuidv7(), 10, t.id::text || ':' || NEW.id::text,
           jsonb_build_object('task', t.id, 'evaluation', NEW.id),
           (now() AT TIME ZONE 'UTC'), (now() AT TIME ZONE 'UTC')
    FROM public.task t
    WHERE t.id = NEW.task AND t.kind = 1
    ON CONFLICT (kind, key) WHERE delivered_at IS NULL AND failed_at IS NULL DO NOTHING;
    RETURN NULL;
END $$;

CREATE OR REPLACE TRIGGER evaluation_advance_pending_delivery
    AFTER INSERT OR UPDATE OF status ON public.evaluation
    FOR EACH ROW WHEN (NEW.status = 5)
    EXECUTE FUNCTION public.channel_advance_pending_delivery_on_evaluation_completed();
"#;

const DROP_SQL: &str = r#"
DROP TRIGGER IF EXISTS evaluation_advance_pending_delivery ON public.evaluation;
DROP FUNCTION IF EXISTS public.channel_advance_pending_delivery_on_evaluation_completed();
DROP TABLE IF EXISTS public.channel_update;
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
