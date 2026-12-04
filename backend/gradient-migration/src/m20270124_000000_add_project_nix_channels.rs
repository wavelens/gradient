/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
ALTER TABLE public.project
    ADD COLUMN IF NOT EXISTS enable_nix_channels boolean DEFAULT false NOT NULL;

CREATE TABLE IF NOT EXISTS public.project_nix_channel (
    id uuid NOT NULL,
    project uuid NOT NULL,
    name text NOT NULL,
    url text NOT NULL,
    managed boolean DEFAULT false NOT NULL,
    created_by uuid,
    created_at timestamp without time zone NOT NULL,
    CONSTRAINT project_nix_channel_pkey PRIMARY KEY (id),
    CONSTRAINT "uq-project_nix_channel-project-name" UNIQUE (project, name),
    CONSTRAINT "fk-project_nix_channel-project" FOREIGN KEY (project)
        REFERENCES public.project(id) ON DELETE CASCADE,
    CONSTRAINT "fk-project_nix_channel-created_by" FOREIGN KEY (created_by)
        REFERENCES public."user"(id) ON DELETE SET NULL
);

CREATE INDEX IF NOT EXISTS "idx-project_nix_channel-created_by"
    ON public.project_nix_channel USING btree (created_by) WHERE (created_by IS NOT NULL);
"#;

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.project_nix_channel; \
     ALTER TABLE public.project DROP COLUMN IF EXISTS enable_nix_channels;";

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
