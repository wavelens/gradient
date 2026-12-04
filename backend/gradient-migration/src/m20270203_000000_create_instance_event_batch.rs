/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = "CREATE UNLOGGED TABLE IF NOT EXISTS public.instance_event_batch ( \
         server_instance uuid NOT NULL, \
         sequence_number bigint NOT NULL, \
         created_at timestamp without time zone NOT NULL, \
         events jsonb NOT NULL, \
         PRIMARY KEY (server_instance, sequence_number) \
     ); \
     CREATE OR REPLACE FUNCTION public.notify_instance_event_batch() RETURNS trigger \
     LANGUAGE plpgsql AS $$ \
     BEGIN \
         PERFORM pg_notify('instance_event_batch', ''); \
         RETURN NULL; \
     END $$; \
     DROP TRIGGER IF EXISTS instance_event_batch_insert_notify ON public.instance_event_batch; \
     CREATE TRIGGER instance_event_batch_insert_notify AFTER INSERT ON public.instance_event_batch \
         FOR EACH STATEMENT EXECUTE FUNCTION public.notify_instance_event_batch();";

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.instance_event_batch; \
     DROP FUNCTION IF EXISTS public.notify_instance_event_batch();";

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
