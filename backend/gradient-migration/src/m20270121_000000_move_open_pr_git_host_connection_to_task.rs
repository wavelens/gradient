/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

/// Tasks without a connection to the Git host take the connection from their open_pr action.
/// Active actions take precedence over inactive ones. Ties go to the oldest action.
pub(crate) const MOVE_SQL: &str = r#"
UPDATE public.task t
SET git_host_connection = oldest.connection
FROM (
    SELECT DISTINCT ON (a.task) a.task, c.id AS connection
    FROM public.task_action a
    JOIN public.git_host_connection c ON c.id::text = a.config->>'git_host_connection_id'
    WHERE a.action_type = 3
    ORDER BY a.task, a.active DESC, a.created_at
) oldest
WHERE t.id = oldest.task AND t.git_host_connection IS NULL;

UPDATE public.task_action
SET config = config - 'git_host_connection_id'
WHERE action_type = 3 AND config ? 'git_host_connection_id';
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(MOVE_SQL)
            .await?;
        Ok(())
    }

    async fn down(&self, _: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}
