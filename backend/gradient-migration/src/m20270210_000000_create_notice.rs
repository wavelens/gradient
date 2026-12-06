/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS public.notice (
    id uuid NOT NULL,
    project uuid,
    cache uuid,
    level smallint NOT NULL,
    title text NOT NULL,
    message text DEFAULT ''::text NOT NULL,
    show_from timestamp without time zone NOT NULL,
    show_until timestamp without time zone,
    created_by uuid,
    created_at timestamp without time zone NOT NULL,
    updated_at timestamp without time zone NOT NULL,
    CONSTRAINT notice_pkey PRIMARY KEY (id),
    CONSTRAINT "chk-notice-one_owner" CHECK (((project IS NULL) OR (cache IS NULL))),
    CONSTRAINT "chk-notice-level" CHECK ((level = ANY (ARRAY[0, 1, 2]))),
    CONSTRAINT "chk-notice-show_until_after_show_from" CHECK (((show_until IS NULL) OR (show_until > show_from))),
    CONSTRAINT "fk-notice-project" FOREIGN KEY (project)
        REFERENCES public.project(id) ON DELETE CASCADE,
    CONSTRAINT "fk-notice-cache" FOREIGN KEY (cache)
        REFERENCES public.cache(id) ON DELETE CASCADE,
    CONSTRAINT "fk-notice-created_by" FOREIGN KEY (created_by)
        REFERENCES public."user"(id) ON DELETE SET NULL
);

CREATE INDEX IF NOT EXISTS "idx-notice-project-show_from"
    ON public.notice USING btree (project, show_from) WHERE (project IS NOT NULL);
CREATE INDEX IF NOT EXISTS "idx-notice-cache-show_from"
    ON public.notice USING btree (cache, show_from) WHERE (cache IS NOT NULL);
CREATE INDEX IF NOT EXISTS "idx-notice-server-show_from"
    ON public.notice USING btree (show_from) WHERE ((project IS NULL) AND (cache IS NULL));
CREATE INDEX IF NOT EXISTS "idx-notice-created_by"
    ON public.notice USING btree (created_by) WHERE (created_by IS NOT NULL);
"#;

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.notice;";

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
