/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_entity::build::BuildStatus;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};

fn active_or_changed_builds_sql() -> String {
    format!(
        "SELECT b.id, b.status, d.name, b.updated_at >= bj.created_at AS finished_after_job \
         FROM build_job bj JOIN derivation_build b ON b.id = bj.derivation_build \
         JOIN derivation d ON d.id = bj.derivation \
         WHERE bj.evaluation = $1 \
           AND ($2::timestamp IS NULL OR b.status = {building} OR b.updated_at >= $2 OR bj.created_at >= $2) \
         ORDER BY bj.id",
        building = crate::sql::status::build(BuildStatus::Building),
    )
}

crate::sql_fn! {
    ACTIVE_OR_CHANGED_BUILDS = active_or_changed_builds_sql,
        params = [EvaluationId, Now],
        tier = Bulk,
        budget = crate::sql::Budget::bulk().buffers(600_000)
            .because("One status read per build is enough for the live log of an evaluation. One evaluation can contain 100,000 builds.");
}

#[derive(Clone, Debug, PartialEq, Eq, FromQueryResult)]
pub struct LogStreamBuild {
    pub id: DerivationBuildId,
    pub status: BuildStatus,
    pub name: String,
    pub finished_after_job: bool,
}

pub async fn load_active_or_changed_builds<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    changed_since: Option<NaiveDateTime>,
) -> Result<Vec<LogStreamBuild>, DbErr> {
    LogStreamBuild::find_by_statement(
        ACTIVE_OR_CHANGED_BUILDS.bind([evaluation.into_inner().into(), changed_since.into()]),
    )
    .all(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::shape::shape;

    #[tokio::test]
    async fn only_builds_that_run_or_changed_are_read_again() {
        let evaluation = EvaluationId::now_v7();
        let path = |letter: &str| format!("{}-{letter}.drv", letter.repeat(32));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&path("a"))
            .build_status(BuildStatus::Completed)
            .job()
            .derivation(&path("b"))
            .build_status(BuildStatus::Building)
            .job()
            .derivation(&path("c"))
            .build_status(BuildStatus::FailedPermanent)
            .job()
            .into_database()
            .await;
        db.execute("UPDATE build_job SET created_at = '2026-01-02 00:00:00'")
            .await;
        db.execute("UPDATE derivation_build SET updated_at = '2026-01-01 00:00:00'")
            .await;
        let failed = db.shared_build(&path("c")).await.id;
        db.execute(&format!(
            "UPDATE derivation_build SET updated_at = '2026-01-03 00:00:00' WHERE id = '{failed}'"
        ))
        .await;
        let since = "2026-01-02T12:00:00".parse().expect("a time");

        let all = load_active_or_changed_builds(&db.connection(), evaluation, None)
            .await
            .expect("the query runs");
        let changed = load_active_or_changed_builds(&db.connection(), evaluation, Some(since))
            .await
            .expect("the query runs");
        db.finish().await;

        let summary = |builds: &[LogStreamBuild]| {
            let mut rows: Vec<_> = builds
                .iter()
                .map(|b| (b.name.clone(), b.finished_after_job))
                .collect();
            rows.sort();
            rows
        };
        let row = |name: &str, after: bool| (name.to_owned(), after);
        assert_eq!(
            summary(&all),
            [row("a", false), row("b", false), row("c", true)]
        );
        assert_eq!(summary(&changed), [row("b", false), row("c", true)]);
    }
}
