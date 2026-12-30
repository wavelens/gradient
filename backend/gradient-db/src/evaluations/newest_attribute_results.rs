/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::attribute_build_learning::SKIP_ATTRIBUTE_MAX_AGE;
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation_message::MessageLevel;
use gradient_types::*;
use gradient_wire::types::ATTR_EVAL_SOURCE_PREFIX;
use sea_orm::{ActiveEnum, ConnectionTrait, DbErr, FromQueryResult};
use std::collections::HashMap;

fn newest_branch_attribute_statuses_sql() -> String {
    let codes = |statuses: &[BuildStatus]| {
        statuses
            .iter()
            .map(|status| i32::from(*status).to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "WITH past AS (SELECT e.id, e.commit, e.repository, e.created_at, e.flake_generated, \
                COALESCE(e.original_created_at, e.created_at) AS first_created_at FROM evaluation e \
            WHERE e.task = $1 AND e.branch = $2 AND {not_sbom} \
                AND NOT EXISTS (SELECT 1 FROM evaluation_flake_input_override o \
                    WHERE o.evaluation = e.id AND o.url IS NOT NULL)), \
        result AS (SELECT ep.evaluation, ep.eval AS attribute, \
                COALESCE(bj.status_at_evaluation_end, db.status) AS status \
            FROM past JOIN entry_point ep ON ep.evaluation = past.id AND ep.exec IS NULL \
                JOIN build_job bj ON bj.evaluation = ep.evaluation AND bj.derivation = ep.derivation \
                JOIN derivation_build db ON db.id = bj.derivation_build \
            WHERE ep.eval = ANY($4::text[]) \
            UNION ALL \
            SELECT m.evaluation, requested.attribute, {failed} \
            FROM past JOIN evaluation_message m ON m.evaluation = past.id AND m.level = {error} \
                JOIN unnest($4::text[]) AS requested(attribute) \
                    ON m.source = '{ATTR_EVAL_SOURCE_PREFIX}' || requested.attribute) \
        SELECT result.attribute, past.repository, c.hash AS commit, \
            result.status IN ({passed}) AS passed \
        FROM result JOIN past ON past.id = result.evaluation JOIN \"commit\" c ON c.id = past.commit \
        WHERE result.status IN ({failures}) \
            OR (result.status IN ({passed}) AND past.created_at > $3 \
                AND NOT past.flake_generated) \
        ORDER BY past.first_created_at DESC, past.created_at DESC, past.id DESC, passed",
        not_sbom = crate::exclude_sbom_evaluations!("e"),
        failed = i32::from(BuildStatus::FailedPermanent),
        error = MessageLevel::Error.to_value(),
        passed = codes(&BuildStatus::TERMINAL_SUCCESS),
        failures = codes(&BuildStatus::FAILURE),
    )
}

crate::sql_fn! {
    NEWEST_BRANCH_ATTRIBUTE_STATUSES = newest_branch_attribute_statuses_sql,
        params = [TaskId, Text("refs/pull/1"), Now, Texts("checks.x86_64-linux.vm", 64)],
        tier = Bulk;
}

#[derive(Debug, FromQueryResult)]
struct AttributeEvaluationRow {
    attribute: String,
    repository: String,
    commit: Vec<u8>,
    passed: bool,
}

pub async fn newest_attribute_results<C: ConnectionTrait>(
    db: &C,
    task: &MTask,
    branch: &str,
    attributes: Vec<String>,
) -> Result<HashMap<String, Option<Vec<u8>>>, DbErr> {
    let rows = AttributeEvaluationRow::find_by_statement(NEWEST_BRANCH_ATTRIBUTE_STATUSES.bind([
        task.id.into_inner().into(),
        branch.into(),
        (now() - SKIP_ATTRIBUTE_MAX_AGE).into(),
        attributes.into(),
    ]))
    .all(db)
    .await?;

    let flake_dir = RepositoryLocation::of(&task.repository).flake_dir;
    let mut newest_results = HashMap::new();
    for row in rows {
        if RepositoryLocation::of(&row.repository).flake_dir == flake_dir {
            newest_results
                .entry(row.attribute)
                .or_insert_with(|| row.passed.then_some(row.commit));
        }
    }
    Ok(newest_results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
    use gradient_fixtures::shape::shape;
    use gradient_wire::types::attr_eval_source;

    const VM_TEST: &str = "checks.x86_64-linux.vm";
    const REPOSITORY: &str = "https://git.example.com/org/repo";

    struct PastEvaluation {
        kind: EvaluationKind,
        age_days: i64,
        pull_request: u64,
        status: BuildStatus,
        repository: &'static str,
        has_url_override: bool,
        has_error: bool,
        first_age_days: Option<i64>,
        flake_generated: bool,
    }

    fn past_evaluation(age_days: i64, status: BuildStatus) -> PastEvaluation {
        PastEvaluation {
            kind: EvaluationKind::Normal,
            age_days,
            pull_request: 7,
            status,
            repository: REPOSITORY,
            has_url_override: false,
            has_error: false,
            first_age_days: None,
            flake_generated: false,
        }
    }

    async fn index_of_passing_evaluation(evaluations: &[PastEvaluation]) -> Option<Option<usize>> {
        let ids: Vec<EvaluationId> = evaluations.iter().map(|_| EvaluationId::now_v7()).collect();
        let mut seeded = shape();
        for (index, (id, past)) in ids.iter().zip(evaluations).enumerate() {
            seeded = seeded.evaluation(*id);
            if index > 0 {
                seeded = seeded.same_task_as(ids[0]);
            }
            seeded = seeded
                .evaluation_status(EvaluationStatus::Completed)
                .evaluation_kind(past.kind)
                .branch(&branch_key::pull_request(past.pull_request))
                .commit_hash(&[u8::try_from(index).unwrap(); 20])
                .evaluation_option(|e| {
                    e.created_at = now() - chrono::TimeDelta::days(past.age_days);
                    e.original_created_at = past
                        .first_age_days
                        .map(|days| now() - chrono::TimeDelta::days(days));
                    e.repository = past.repository.into();
                    e.flake_generated = past.flake_generated;
                })
                .task_option(|task| task.repository = REPOSITORY.into())
                .derivation(&format!("/nix/store/{index:032}-vm.drv"))
                .job()
                .entry_point(VM_TEST)
                .build_status(past.status);
            if past.has_url_override {
                seeded = seeded.input_override("nixpkgs", "github:NixOS/nixpkgs/other");
            }
        }
        let db = seeded.into_database().await;
        let conn = db.connection();
        for (id, past) in ids.iter().zip(evaluations) {
            if past.has_error {
                let message = MEvaluationMessage {
                    id: EvaluationMessageId::now_v7(),
                    evaluation: *id,
                    level: MessageLevel::Error,
                    message: "attribute failed to evaluate".into(),
                    source: Some(attr_eval_source(VM_TEST)),
                    created_at: now(),
                };
                crate::rows::insert::<EEvaluationMessage, _>(&conn, message)
                    .await
                    .unwrap();
            }
        }
        let task = crate::lookup::by_id::<ETask, _>(&conn, db.task_of(ids[0]).await)
            .await
            .unwrap()
            .unwrap();
        let results = newest_attribute_results(
            &conn,
            &task,
            &branch_key::pull_request(7),
            vec![VM_TEST.to_owned()],
        )
        .await
        .unwrap();
        db.finish().await;
        results
            .get(VM_TEST)
            .map(|commit| commit.as_ref().map(|commit| usize::from(commit[0])))
    }

    #[tokio::test]
    async fn an_unfinished_build_leaves_the_older_result_of_an_attribute_in_place() {
        for status in [
            BuildStatus::Created,
            BuildStatus::Building,
            BuildStatus::Aborted,
        ] {
            let evaluations = [
                past_evaluation(1, status),
                past_evaluation(2, BuildStatus::Completed),
                past_evaluation(3, BuildStatus::Completed),
            ];
            let passing = index_of_passing_evaluation(&evaluations).await;
            assert_eq!(passing, Some(Some(1)), "{status:?}");
        }
    }

    #[tokio::test]
    async fn a_failure_hides_an_older_passed_build() {
        for status in BuildStatus::FAILURE {
            let evaluations = [
                past_evaluation(1, status),
                past_evaluation(2, BuildStatus::Completed),
            ];
            let passing = index_of_passing_evaluation(&evaluations).await;
            assert_eq!(passing, Some(None), "{status:?}");
        }
    }

    #[tokio::test]
    async fn an_attribute_that_failed_to_evaluate_hides_every_passed_build() {
        let evaluations = [
            PastEvaluation {
                has_error: true,
                ..past_evaluation(1, BuildStatus::Completed)
            },
            past_evaluation(2, BuildStatus::Completed),
        ];
        assert_eq!(index_of_passing_evaluation(&evaluations).await, Some(None));
    }

    #[tokio::test]
    async fn an_sbom_evaluation_neither_counts_as_passed_nor_hides_a_result() {
        let sbom = |has_error| PastEvaluation {
            kind: EvaluationKind::Sbom,
            has_error,
            ..past_evaluation(1, BuildStatus::Completed)
        };
        let passed = past_evaluation(2, BuildStatus::Completed);
        let failed = past_evaluation(2, BuildStatus::FailedPermanent);
        assert_eq!(
            index_of_passing_evaluation(&[sbom(true), passed]).await,
            Some(Some(1))
        );
        assert_eq!(
            index_of_passing_evaluation(&[sbom(false), failed]).await,
            Some(None)
        );
        assert_eq!(index_of_passing_evaluation(&[sbom(false)]).await, None);
    }

    #[tokio::test]
    async fn a_retry_of_an_older_commit_never_hides_a_newer_failure() {
        let evaluations = [
            PastEvaluation {
                first_age_days: Some(3),
                ..past_evaluation(1, BuildStatus::Completed)
            },
            past_evaluation(2, BuildStatus::FailedPermanent),
            past_evaluation(3, BuildStatus::FailedPermanent),
        ];
        assert_eq!(index_of_passing_evaluation(&evaluations).await, Some(None));
    }

    #[tokio::test]
    async fn many_evaluations_without_a_result_never_hide_a_failure() {
        let mut evaluations: Vec<_> = (0..25)
            .map(|_| past_evaluation(1, BuildStatus::Aborted))
            .collect();
        evaluations.push(past_evaluation(2, BuildStatus::FailedPermanent));
        assert_eq!(index_of_passing_evaluation(&evaluations).await, Some(None));
    }

    #[tokio::test]
    async fn a_failure_counts_at_any_age() {
        let evaluations = [past_evaluation(15, BuildStatus::FailedPermanent)];
        assert_eq!(index_of_passing_evaluation(&evaluations).await, Some(None));
    }

    #[tokio::test]
    async fn old_evaluations_and_those_of_other_sources_do_not_count_as_passed() {
        let passed = || past_evaluation(1, BuildStatus::Completed);
        let evaluations = [
            past_evaluation(15, BuildStatus::Completed),
            PastEvaluation {
                pull_request: 8,
                ..passed()
            },
            PastEvaluation {
                has_url_override: true,
                ..passed()
            },
            PastEvaluation {
                flake_generated: true,
                ..passed()
            },
            PastEvaluation {
                repository: "https://git.example.com/org/repo?dir=nix",
                ..passed()
            },
        ];
        assert_eq!(index_of_passing_evaluation(&evaluations).await, None);
    }
}
