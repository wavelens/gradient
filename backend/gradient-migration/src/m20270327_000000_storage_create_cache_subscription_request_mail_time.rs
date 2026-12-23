/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const CREATE_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS public.cache_subscription_request_mail_time (
    requested_by uuid NOT NULL REFERENCES public."user"(id) ON DELETE CASCADE,
    cache uuid NOT NULL REFERENCES public.cache(id) ON DELETE CASCADE,
    sent_at timestamp without time zone NOT NULL,
    PRIMARY KEY (requested_by, cache)
);
CREATE INDEX IF NOT EXISTS "idx-cache_subscription_request_mail_time-cache"
    ON public.cache_subscription_request_mail_time (cache);
"#;

const DROP_SQL: &str = "DROP TABLE IF EXISTS public.cache_subscription_request_mail_time;";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(CREATE_SQL)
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
