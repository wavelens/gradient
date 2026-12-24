/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.project
    ADD COLUMN IF NOT EXISTS git_credential_hosts text[] NOT NULL DEFAULT '{}'::text[];
"#;

const LIST_HOSTS_IN_USE_SQL: &str = r#"
CREATE OR REPLACE FUNCTION pg_temp.ssh_host_with_port(url text) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT
    AS $$ SELECT lower(CASE
        WHEN url ~ '^(git\+)?ssh://' THEN regexp_replace(
            substring(url FROM '^(?:git\+)?ssh://(?:[^/@]*@)?([^/@?#]+)'), ':22$', '')
        WHEN url ~ '^[^/@:]+@[^/@:]+:' THEN substring(url FROM '^[^/@:]+@([^/@:]+):')
    END) $$;

UPDATE public.project p
SET git_credential_hosts = hosts.names
FROM (
    SELECT used.project, array_agg(DISTINCT used.host ORDER BY used.host) AS names
    FROM (
        SELECT c.project, lower(c.host) AS host
        FROM public.project_git_https_credential c
        WHERE NOT c.taken_from_repository_address
        UNION ALL
        SELECT t.project, pg_temp.ssh_host_with_port(t.repository)
        FROM public.task t
        WHERE NOT (t.managed AND t.name = 'build-request')
        UNION ALL
        SELECT t.project, pg_temp.ssh_host_with_port(s.repository_url)
        FROM public.task_flake_input_source s
        JOIN public.task t ON t.id = s.task
    ) used
    WHERE used.host <> ''
    GROUP BY used.project
) hosts
WHERE hosts.project = p.id;
"#;

const DROP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.project DROP COLUMN IF EXISTS git_credential_hosts;
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let connection = manager.get_connection();
        connection.execute_unprepared(ADD_SQL).await?;
        connection.execute_unprepared(LIST_HOSTS_IN_USE_SQL).await?;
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
