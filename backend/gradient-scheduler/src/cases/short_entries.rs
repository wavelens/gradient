/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::entry_point;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::EvaluationId;
use gradient_fixtures::shape::{Shape, shape};
use gradient_test_support::derivation_file_from_reported_facts::DerivationFileFromReportedFacts;
use gradient_wire::types::{DerivationOutput, DiscoveredDerivation, License};
use sea_orm::ConnectionTrait as _;

use super::eval_queue::{drv_file, evaluating_derivations_on, with_inline_bytes};
use super::{A, A_OUT, B, B_OUT, C, C_OUT, CaseShapes, SchedulerCase, attr_of, output_nar};

const W1: &str = "w1";
const W2: &str = "w2";

fn already_stored(record: &DiscoveredDerivation) -> DiscoveredDerivation {
    DiscoveredDerivation {
        attr: record.attr.clone(),
        drv_path: record.drv_path.clone(),
        already_stored: true,
        ..Default::default()
    }
}

fn full(file: &DerivationFileFromReportedFacts) -> DiscoveredDerivation {
    with_inline_bytes(file, &file.text)
}

fn path_of(file: &DerivationFileFromReportedFacts) -> &str {
    file.derivation.drv_path.trim_start_matches("/nix/store/")
}

fn first_output_store_hash(file: &DerivationFileFromReportedFacts) -> &str {
    let path = file.derivation.outputs[0]
        .path
        .trim_start_matches("/nix/store/");
    path.split_once('-').expect("an output store path").0
}

fn two_evaluations_of_one_project(earlier: EvaluationId, later: EvaluationId) -> Shape {
    shape()
        .evalq(earlier)
        .worker_registration(W1)
        .evalq(later)
        .worker_registration(W2)
        .same_task_as(earlier)
        .branch("later")
}

async fn entry_point_names(case: &SchedulerCase, evaluation: EvaluationId) -> Vec<String> {
    let mut names: Vec<String> = case
        .db
        .entry_points(evaluation)
        .await
        .into_iter()
        .map(|point| point.eval)
        .collect();
    names.sort_unstable();
    names
}

#[tokio::test]
async fn a_known_entry_point_is_saved_only_for_a_project_that_may_see_its_derivation() {
    for (isolated, same_project) in [(false, false), (true, false), (true, true)] {
        let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let evaluations = if same_project {
            two_evaluations_of_one_project(earlier, later)
        } else {
            shape()
                .evalq(earlier)
                .worker_registration(W1)
                .evalq(later)
                .worker_registration(W2)
        };
        let case =
            SchedulerCase::start_with(evaluations.projects_isolated(isolated), move |config| {
                config.trust.isolate_projects = isolated
            })
            .await;
        let (shared, own) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
        let key = evaluating_derivations_on(&case, W1, earlier).await;
        case.eval_result(&key, vec![full(&shared)]).await.unwrap();

        let key = evaluating_derivations_on(&case, W2, later).await;
        case.eval_result(&key, vec![already_stored(&shared.derivation), full(&own)])
            .await
            .unwrap();

        let visible = !isolated || same_project;
        let mut expected = vec![attr_of(B)];
        if visible {
            expected.insert(0, attr_of(A));
        }
        let label = format!("isolated: {isolated}, same project: {same_project}");
        assert_eq!(entry_point_names(&case, later).await, expected, "{label}");
        let job = case.job(later, path_of(&shared)).await;
        assert_eq!(job.is_some(), visible, "{label}");
        assert_ne!(
            case.evaluation(later).await.status,
            EvaluationStatus::Failed,
            "{label}"
        );

        case.eval_result(&key, vec![full(&shared)]).await.unwrap();
        assert_eq!(
            entry_point_names(&case, later).await,
            [attr_of(A), attr_of(B)],
            "{label}: the full report afterwards"
        );
        case.finish().await;
    }
}

#[tokio::test]
async fn a_full_walk_saves_no_entry_point_from_its_short_form() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(two_evaluations_of_one_project(earlier, later)).await;
    case.db
        .connection()
        .execute_unprepared(&format!(
            "UPDATE evaluation SET walk_mode = 1 WHERE id = '{later}'"
        ))
        .await
        .unwrap();
    let file = drv_file(A, A_OUT);
    let key = evaluating_derivations_on(&case, W1, earlier).await;
    case.eval_result(&key, vec![full(&file)]).await.unwrap();

    let key = evaluating_derivations_on(&case, W2, later).await;
    case.eval_result(&key, vec![already_stored(&file.derivation)])
        .await
        .unwrap();

    assert!(entry_point_names(&case, later).await.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn a_short_entry_point_can_change_nothing_about_its_derivation() {
    let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(two_evaluations_of_one_project(earlier, later)).await;
    let (file, other) = (drv_file(A, A_OUT), drv_file(C, C_OUT));
    let key = evaluating_derivations_on(&case, W1, earlier).await;
    case.eval_result(&key, vec![full(&file), full(&other)])
        .await
        .unwrap();
    let before = case.db.derivation(path_of(&file)).await;

    let forged = DiscoveredDerivation {
        licenses: vec![License::Spdx { id: "MIT".into() }],
        outputs: vec![DerivationOutput {
            name: "out".into(),
            path: format!("/nix/store/{C_OUT}"),
        }],
        dependencies: vec![other.derivation.drv_path.clone()],
        input_sources: vec![format!("/nix/store/{C_OUT}")],
        pname: Some("forged".into()),
        drv_bytes: Some(b"no derivation file".to_vec()),
        ..already_stored(&file.derivation)
    };
    let key = evaluating_derivations_on(&case, W2, later).await;
    case.eval_result(&key, vec![forged]).await.unwrap();

    assert_eq!(case.db.derivation(path_of(&file)).await, before);
    let link = case.db.dependency_link(path_of(&file), path_of(&other));
    assert!(link.await.is_none());
    assert!(case.job(later, path_of(&other)).await.is_none());
    let point = case.db.entry_points(later).await.remove(0);
    assert_eq!(
        point.licenses.0,
        [entry_point::License::Spdx { id: "MIT".into() }]
    );
    case.finish().await;
}

#[tokio::test]
async fn an_import_of_an_earlier_evaluation_is_listed_for_projects_that_may_see_it() {
    for (isolated, same_project, full_walk) in [
        (false, true, false),
        (false, true, true),
        (false, false, false),
        (true, true, false),
        (true, false, false),
    ] {
        let (earlier, later) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let evaluations = if same_project {
            two_evaluations_of_one_project(earlier, later)
        } else {
            shape()
                .evalq(earlier)
                .worker_registration(W1)
                .evalq(later)
                .worker_registration(W2)
        };
        let case =
            SchedulerCase::start_with(evaluations.projects_isolated(isolated), move |config| {
                config.trust.isolate_projects = isolated
            })
            .await;
        let file = drv_file(A, A_OUT);
        let key = evaluating_derivations_on(&case, W1, earlier).await;
        let imported = DiscoveredDerivation {
            ifd: true,
            ..full(&file)
        };
        case.eval_result(&key, vec![imported]).await.unwrap();
        let connection = case.db.connection();
        connection
            .execute_unprepared(
                "UPDATE derivation_build SET status = 3, fetchable = true, wanted = false",
            )
            .await
            .unwrap();
        case.commit_nar(output_nar(A, first_output_store_hash(&file)))
            .await;
        connection
            .execute_unprepared(&format!(
                "UPDATE evaluation SET walk_mode = {} WHERE id = '{later}'",
                i32::from(full_walk)
            ))
            .await
            .unwrap();

        let key = evaluating_derivations_on(&case, W2, later).await;
        let import = DiscoveredDerivation {
            ifd: true,
            ..already_stored(&file.derivation)
        };
        case.eval_result(&key, vec![import]).await.unwrap();

        let visible = !isolated || same_project;
        assert_eq!(
            entry_point_names(&case, later).await.len(),
            usize::from(visible),
            "isolated: {isolated}, same project: {same_project}, full walk: {full_walk}"
        );
        case.finish().await;
    }
}
