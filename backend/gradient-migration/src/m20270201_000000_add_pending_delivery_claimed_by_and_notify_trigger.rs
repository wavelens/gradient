/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = "ALTER TABLE public.pending_delivery ADD COLUMN IF NOT EXISTS claimed_by uuid; \
     CREATE OR REPLACE FUNCTION public.notify_due_pending_delivery() RETURNS trigger \
     LANGUAGE plpgsql AS $$ \
     BEGIN \
         IF EXISTS (SELECT 1 FROM due_rows \
                    WHERE delivered_at IS NULL AND failed_at IS NULL \
                      AND next_attempt_at <= (now() AT TIME ZONE 'UTC')) THEN \
             PERFORM pg_notify('pending_delivery', ''); \
         END IF; \
         RETURN NULL; \
     END $$; \
     DROP TRIGGER IF EXISTS pending_delivery_insert_notify ON public.pending_delivery; \
     CREATE TRIGGER pending_delivery_insert_notify AFTER INSERT ON public.pending_delivery \
         REFERENCING NEW TABLE AS due_rows FOR EACH STATEMENT \
         EXECUTE FUNCTION public.notify_due_pending_delivery(); \
     DROP TRIGGER IF EXISTS pending_delivery_update_notify ON public.pending_delivery; \
     CREATE TRIGGER pending_delivery_update_notify AFTER UPDATE ON public.pending_delivery \
         REFERENCING NEW TABLE AS due_rows FOR EACH STATEMENT \
         EXECUTE FUNCTION public.notify_due_pending_delivery();";

const DROP_SQL: &str = "DROP TRIGGER IF EXISTS pending_delivery_update_notify ON public.pending_delivery; \
     DROP TRIGGER IF EXISTS pending_delivery_insert_notify ON public.pending_delivery; \
     DROP FUNCTION IF EXISTS public.notify_due_pending_delivery(); \
     ALTER TABLE public.pending_delivery DROP COLUMN IF EXISTS claimed_by;";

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
