/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
DROP INDEX IF EXISTS public."idx-build_attempt-deterministic-failure";
CREATE INDEX IF NOT EXISTS "idx-build_attempt-repeated-failure" ON public.build_attempt USING btree (derivation_build) WHERE ((outcome = 3) AND (reason IN (2, 5)));
"#;

const DOWN_SQL: &str = r#"
DROP INDEX IF EXISTS public."idx-build_attempt-repeated-failure";
CREATE INDEX IF NOT EXISTS "idx-build_attempt-deterministic-failure" ON public.build_attempt USING btree (derivation_build) WHERE ((outcome = 3) AND (reason = 5));
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DOWN_SQL)
            .await?;
        Ok(())
    }
}
