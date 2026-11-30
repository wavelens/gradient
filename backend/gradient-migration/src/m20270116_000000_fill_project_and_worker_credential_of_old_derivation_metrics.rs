/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

/// A metric row written before worker credentials were recorded takes the project of the job
/// that was dispatched for its build to its worker and the credential that
/// `find_worker_credentials_for_project_job` would record for that job today.
pub(crate) const FILL_SQL: &str = r#"
WITH dispatched AS (
    SELECT m.id, m.worker_id, job.project
    FROM derivation_metric m
    CROSS JOIN LATERAL (
        SELECT j.project
        FROM derivation_build b
        JOIN dispatched_job j ON j.job_id = 'build:' || b.id
        WHERE b.derivation = m.derivation AND j.worker_id = m.worker_id
          AND j.dispatched_at <= m.created_at
        ORDER BY j.dispatched_at DESC
        LIMIT 1
    ) job
    WHERE m.project IS NULL AND m.worker_registration IS NULL AND m.team_worker IS NULL
),
credentials AS (
    SELECT d.id, d.project,
           (SELECT t.id FROM team_worker t WHERE t.worker_id = d.worker_id AND t.active)
               AS active_team_worker,
           registration.id AS registration,
           registration.active AS registration_active
    FROM dispatched d
    JOIN project p ON p.id = d.project
    LEFT JOIN worker_registration registration
        ON registration.peer_id = d.project AND registration.worker_id = d.worker_id
)
UPDATE derivation_metric m
SET project = c.project,
    worker_registration = CASE
        WHEN c.active_team_worker IS NULL AND c.registration_active THEN c.registration
    END,
    team_worker = CASE WHEN c.registration IS NULL THEN c.active_team_worker END
FROM credentials c
WHERE m.id = c.id
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(FILL_SQL)
            .await?;
        Ok(())
    }

    async fn down(&self, _: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}
