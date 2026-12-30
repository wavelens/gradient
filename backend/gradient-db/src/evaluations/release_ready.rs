/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::evaluation::EvaluationKind;
use gradient_entity::{commit, evaluation};
use gradient_types::*;
use sea_orm::sea_query::{Expr, Query};
use sea_orm::{ColumnTrait, Condition, ExprTrait};

const BUILD_REQUEST_COMMIT_HASH: [u8; 20] = [0; 20];

pub fn is_release_ready(evaluation: &MEvaluation, commit_hash: &[u8]) -> bool {
    !matches!(
        evaluation.kind,
        EvaluationKind::InputUpdate | EvaluationKind::Sbom
    ) && !evaluation.only_evaluate
        && evaluation.skipped_attributes.is_empty()
        && branch_key::pull_request_number(&evaluation.branch).is_none()
        && !commit_hash.is_empty()
        && commit_hash != BUILD_REQUEST_COMMIT_HASH
}

pub fn list_filter() -> Condition {
    let named_commit = Query::select()
        .expr(Expr::val(1))
        .from(commit::Entity)
        .and_where(
            Expr::col((commit::Entity, CCommit::Id))
                .equals((evaluation::Entity, CEvaluation::Commit)),
        )
        .and_where(CCommit::Hash.is_not_in([Vec::new(), BUILD_REQUEST_COMMIT_HASH.to_vec()]))
        .to_owned();
    Condition::all()
        .add(CEvaluation::Kind.is_not_in([EvaluationKind::InputUpdate, EvaluationKind::Sbom]))
        .add(CEvaluation::OnlyEvaluate.eq(false))
        .add(CEvaluation::SkippedAttributes.eq(Vec::<String>::new()))
        .add(CEvaluation::Branch.not_like("pull/%"))
        .add(Expr::exists(named_commit))
}

#[cfg(test)]
mod tests {
    use gradient_entity::evaluation::EvaluationStatus;
    use gradient_fixtures::shape::shape;
    use sea_orm::{EntityTrait, QueryFilter};

    use super::*;

    #[tokio::test]
    async fn the_list_filter_finds_exactly_the_release_ready_evaluations() {
        let pull_request = branch_key::pull_request(7);
        let commit = [0xab; 20];
        let cases: [(&str, EvaluationKind, &str, &[u8], bool); 10] = [
            (
                "push",
                EvaluationKind::Normal,
                "refs/heads/main",
                &commit,
                true,
            ),
            ("tag", EvaluationKind::Normal, "refs/tags/v2", &commit, true),
            (
                "retry",
                EvaluationKind::Retry,
                "refs/heads/main",
                &commit,
                true,
            ),
            (
                "recovery",
                EvaluationKind::DrvRecovery,
                "refs/tags/v2",
                &commit,
                true,
            ),
            (
                "pull request",
                EvaluationKind::Normal,
                &pull_request,
                &commit,
                false,
            ),
            (
                "its retry",
                EvaluationKind::Retry,
                &pull_request,
                &commit,
                false,
            ),
            (
                "input update",
                EvaluationKind::InputUpdate,
                "none",
                &[],
                false,
            ),
            ("its retry", EvaluationKind::Retry, "none", &[], false),
            (
                "build request",
                EvaluationKind::Normal,
                "none",
                &[0; 20],
                false,
            ),
            ("sbom", EvaluationKind::Sbom, "refs/tags/v2", &commit, false),
        ];
        let mut builds = shape();
        let mut expected = Vec::new();
        for (name, kind, branch, hash, ready) in cases {
            let id = EvaluationId::now_v7();
            builds = builds
                .evaluation(id)
                .evaluation_status(EvaluationStatus::Completed)
                .evaluation_kind(kind)
                .branch(branch)
                .commit_hash(hash);
            expected.push((name, id, ready));
        }
        let only_evaluated = EvaluationId::now_v7();
        expected.push(("only evaluated", only_evaluated, false));
        let skipped_attributes_evaluation_id = EvaluationId::now_v7();
        expected.push((
            "skipped attributes",
            skipped_attributes_evaluation_id,
            false,
        ));
        let db = builds
            .evaluation(skipped_attributes_evaluation_id)
            .branch(branch_key::NO_BRANCH)
            .commit_hash(&commit)
            .evaluation_option(|e| e.skipped_attributes = vec!["packages.x86_64-linux.app".into()])
            .evaluation(only_evaluated)
            .commit_hash(&commit)
            .only_evaluate()
            .into_database()
            .await;

        let found: Vec<EvaluationId> = EEvaluation::find()
            .filter(list_filter())
            .all(&db.connection())
            .await
            .expect("the evaluations are listed")
            .into_iter()
            .map(|evaluation| evaluation.id)
            .collect();
        for (name, id, ready) in expected {
            let evaluation = db.find::<EEvaluation>(id).await.expect("the evaluation");
            let commit = db.find::<ECommit>(evaluation.commit).await.expect("commit");
            assert_eq!(found.contains(&id), ready, "listed: {name}");
            assert_eq!(is_release_ready(&evaluation, &commit.hash), ready, "{name}");
        }
        db.finish().await;
    }
}
