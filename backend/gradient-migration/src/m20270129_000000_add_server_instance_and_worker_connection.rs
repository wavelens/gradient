/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = "CREATE SEQUENCE IF NOT EXISTS public.server_instance_lock_number_seq AS integer; \
     CREATE TABLE IF NOT EXISTS public.server_instance ( \
         id uuid PRIMARY KEY, \
         lock_number integer NOT NULL, \
         started_at timestamp without time zone NOT NULL, \
         ended_at timestamp without time zone, \
         host_name character varying NOT NULL, \
         version character varying NOT NULL, \
         storage_identity character varying NOT NULL, \
         secrets_fingerprint character varying NOT NULL \
     ); \
     ALTER TABLE public.worker_connection \
         ADD COLUMN IF NOT EXISTS server_instance uuid, \
         ADD COLUMN IF NOT EXISTS jobs_held_until timestamp without time zone; \
     ALTER TABLE public.dispatched_job ADD COLUMN IF NOT EXISTS worker_connection uuid;";

const FILL_OPEN_DISPATCH_CONNECTION_SQL: &str = "UPDATE public.dispatched_job dj \
     SET worker_connection = ( \
         SELECT wc.id FROM public.worker_connection wc \
         WHERE wc.worker_id = dj.worker_id \
         ORDER BY wc.connected_at DESC LIMIT 1) \
     WHERE dj.finished_at IS NULL AND dj.worker_connection IS NULL;";

const DROP_SQL: &str = "ALTER TABLE public.dispatched_job DROP COLUMN IF EXISTS worker_connection; \
     ALTER TABLE public.worker_connection \
         DROP COLUMN IF EXISTS jobs_held_until, \
         DROP COLUMN IF EXISTS server_instance; \
     DROP TABLE IF EXISTS public.server_instance; \
     DROP SEQUENCE IF EXISTS public.server_instance_lock_number_seq;";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(ADD_SQL).await?;
        db.execute_unprepared(FILL_OPEN_DISPATCH_CONNECTION_SQL)
            .await?;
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
