/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
ALTER TABLE public.evaluation
    ADD COLUMN IF NOT EXISTS flake_generated boolean DEFAULT false NOT NULL,
    ADD COLUMN IF NOT EXISTS commit_was_branch_head boolean DEFAULT false NOT NULL;

CREATE TABLE IF NOT EXISTS public.evaluation_channel_pin (
    evaluation uuid NOT NULL,
    name text NOT NULL,
    url text NOT NULL,
    locked_url text NOT NULL,
    nar_hash text NOT NULL,
    last_modified bigint NOT NULL,
    CONSTRAINT evaluation_channel_pin_pkey PRIMARY KEY (evaluation, name),
    CONSTRAINT "fk-evaluation_channel_pin-evaluation" FOREIGN KEY (evaluation)
        REFERENCES public.evaluation(id) ON DELETE CASCADE
);
"#;

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.evaluation_channel_pin; \
     ALTER TABLE public.evaluation DROP COLUMN IF EXISTS commit_was_branch_head, \
     DROP COLUMN IF EXISTS flake_generated;";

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
