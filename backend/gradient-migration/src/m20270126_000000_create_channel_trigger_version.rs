/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS public.channel_trigger_version (
    trigger uuid NOT NULL,
    channel uuid NOT NULL,
    final_url text NOT NULL,
    tarball_etag text,
    last_modified_header text,
    CONSTRAINT channel_trigger_version_pkey PRIMARY KEY (trigger, channel),
    CONSTRAINT "fk-channel_trigger_version-trigger" FOREIGN KEY (trigger)
        REFERENCES public.task_trigger(id) ON DELETE CASCADE,
    CONSTRAINT "fk-channel_trigger_version-channel" FOREIGN KEY (channel)
        REFERENCES public.project_nix_channel(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS "idx-channel_trigger_version-channel"
    ON public.channel_trigger_version USING btree (channel);
"#;

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.channel_trigger_version;";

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
