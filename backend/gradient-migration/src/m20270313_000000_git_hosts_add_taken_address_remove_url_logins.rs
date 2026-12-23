/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const ADD_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.project_git_https_credential
    ADD COLUMN IF NOT EXISTS taken_from_repository_address boolean NOT NULL DEFAULT false;
"#;

const REMOVE_URL_LOGINS_SQL: &str = r#"
CREATE OR REPLACE FUNCTION pg_temp.text_without_url_logins(value text) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT
    AS $$ SELECT regexp_replace(
        regexp_replace(value, '\m(https?|git)(://)[^/?#"''<>\\\s]*@', '\1\2', 'g'),
        '\m(ssh://[^/?#"''<>\\\s:@]*):[^/?#"''<>\\\s]*@', '\1@', 'g'
    ) $$;

UPDATE public.evaluation e
SET repository = pg_temp.text_without_url_logins(e.repository),
    base_repository = pg_temp.text_without_url_logins(e.base_repository)
WHERE (e.repository LIKE '%://%@%' OR e.base_repository LIKE '%://%@%')
  AND e.status IN (5, 6, 7)
  AND NOT EXISTS (SELECT 1 FROM public.task t WHERE t.id = e.task AND t.repository LIKE '%://%@%');

UPDATE public.evaluation_flake_input_override o
SET url = pg_temp.text_without_url_logins(o.url)
FROM public.evaluation e
WHERE e.id = o.evaluation AND o.url LIKE '%://%@%' AND e.status IN (5, 6, 7)
  AND NOT EXISTS (
      SELECT 1 FROM public.task_flake_input_override t WHERE t.task = e.task AND t.url = o.url
  );

UPDATE public.task_flake_input_source
SET repository_url = pg_temp.text_without_url_logins(repository_url)
WHERE repository_url LIKE '%://%@%';

UPDATE public.fork_pull_request_approval
SET head_repo_clone_url = pg_temp.text_without_url_logins(head_repo_clone_url)
WHERE head_repo_clone_url LIKE '%://%@%';

UPDATE public.commit
SET message = pg_temp.text_without_url_logins(message)
WHERE message LIKE 'Build request %://%@%';

UPDATE public.task_action_delivery
SET request_body = pg_temp.text_without_url_logins(request_body)
WHERE request_body LIKE '%://%@%';

UPDATE public.webhook_delivery
SET request_body = pg_temp.text_without_url_logins(request_body)
WHERE request_body LIKE '%://%@%';

UPDATE public.pending_delivery
SET payload = pg_temp.text_without_url_logins(payload::text)::jsonb
WHERE payload::text LIKE '%://%@%'
  AND (delivered_at IS NOT NULL OR failed_at IS NOT NULL);

UPDATE public.audit_log
SET metadata = pg_temp.text_without_url_logins(metadata::text)::json
WHERE metadata::text LIKE '%://%@%';

UPDATE public.cache_upstream
SET url = pg_temp.text_without_url_logins(url)
WHERE NOT active AND url LIKE '%://%@%';
"#;

const DROP_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
ALTER TABLE public.project_git_https_credential
    DROP COLUMN IF EXISTS taken_from_repository_address;
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let connection = manager.get_connection();
        connection.execute_unprepared(ADD_SQL).await?;
        connection.execute_unprepared(REMOVE_URL_LOGINS_SQL).await?;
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
