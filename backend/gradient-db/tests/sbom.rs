/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_api_types::HashAlgorithm;
use gradient_db::WorkerDb;
use gradient_db::evaluations::build_output_hash_pipeline::insert_reported_hashes;
use gradient_db::evaluations::compute_pipeline::{
    DerivationToCompute, MissingResultTarget, any_missing_result, collect_pending_derivations,
};
use gradient_db::evaluations::latest_evaluation_status_of_tasks;
use gradient_db::evaluations::sbom::{active_evaluation_ids, start_sbom_evaluation};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::{Shape, shape};
use gradient_types::{DerivationId, EEvaluation, EvaluationId};
use gradient_wire::types::{ComputeStep, DerivationOutput, FileHash, HashValue, OutputPathHashes};
use sea_orm::EntityTrait;

const A: &str = "d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0-a.drv";
const A_OUT: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";
const OTHER_VARIANT_PLACEHOLDER: &str = "b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";
const OTHER_NAR_HASH: &str = "sha256:other";

struct Fixture {
    db: TestDatabase,
    sbom: EvaluationId,
    derivation: DerivationId,
    store_path: String,
}

impl Fixture {
    async fn pending(&self, target: MissingResultTarget<'_>) -> Vec<DerivationToCompute> {
        collect_pending_derivations(&WorkerDb::new(self.db.connection()), target)
            .await
            .expect("the pending derivations are readable")
    }

    async fn any_missing_result(&self) -> bool {
        any_missing_result(&WorkerDb::new(self.db.connection()), self.sbom)
            .await
            .expect("the missing results are readable")
    }

    async fn pending_of_evaluation(&self) -> Vec<DerivationToCompute> {
        self.pending(MissingResultTarget::Evaluations(&[self.sbom]))
            .await
    }

    async fn pending_of_derivation(&self) -> Vec<DerivationToCompute> {
        self.pending(MissingResultTarget::Derivation {
            evaluation: self.sbom,
            derivation: self.derivation,
        })
        .await
    }
}

fn every_hash_step() -> Vec<ComputeStep> {
    let algorithms = HashAlgorithm::ALL.to_vec();
    vec![
        ComputeStep::HashNarOutputs(algorithms.clone()),
        ComputeStep::HashOutputFiles(algorithms),
    ]
}

async fn fixture() -> Fixture {
    fixture_from(|shape| shape).await
}

async fn fixture_with_variant_of_another_project() -> Fixture {
    let f = fixture_from(|shape| {
        shape
            .evaluation(EvaluationId::now_v7())
            .cached_path(OTHER_VARIANT_PLACEHOLDER, "a")
    })
    .await;
    f.db.execute(&format!(
        "UPDATE cached_path SET hash = '{A_OUT}', \
           package = (SELECT package FROM cached_path WHERE hash = '{A_OUT}'), \
           nar_hash = '{OTHER_NAR_HASH}', nar_object_storage_key = 'other' \
         WHERE hash = '{OTHER_VARIANT_PLACEHOLDER}'"
    ))
    .await;
    f
}

async fn fixture_from(extend: impl FnOnce(Shape) -> Shape) -> Fixture {
    let source = EvaluationId::now_v7();
    let source_shape = shape()
        .evaluation(source)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(A)
        .output(A_OUT)
        .job()
        .cached_output(A);
    let db = extend(source_shape).into_database().await;
    let sbom = start_sbom_evaluation(&db.connection(), source)
        .await
        .expect("the sbom evaluation starts");
    let derivation = db.find_derivation(A).await.expect("derivation a").id;
    let name = db
        .texts(&format!(
            "SELECT hash || '-' || package FROM cached_path WHERE hash = '{A_OUT}'"
        ))
        .await
        .remove(0);
    Fixture {
        db,
        sbom,
        derivation,
        store_path: format!("/nix/store/{name}"),
    }
}

fn hashes(algorithms: &[HashAlgorithm]) -> Vec<HashValue> {
    algorithms
        .iter()
        .map(|algorithm| HashValue {
            algorithm: *algorithm,
            hex: "00".to_owned(),
        })
        .collect()
}

fn report(store_path: &str, nar: &[HashAlgorithm], files: &[HashAlgorithm]) -> OutputPathHashes {
    OutputPathHashes {
        store_path: store_path.to_owned(),
        nar_hash: "sha256:def".to_owned(),
        nar: hashes(nar),
        files: if files.is_empty() {
            Vec::new()
        } else {
            vec![FileHash {
                path: "bin/a".to_owned(),
                hashes: hashes(files),
            }]
        },
        complete_file_algorithms: files.to_vec(),
        skipped_non_utf8_files: 0,
    }
}

async fn count(db: &TestDatabase, table: &str) -> String {
    db.texts(&format!("SELECT count(*)::text FROM {table}"))
        .await
        .remove(0)
}

#[tokio::test]
async fn a_started_sbom_evaluation_is_active_and_misses_every_hash() {
    let f = fixture().await;
    let connection = f.db.connection();

    assert_eq!(
        active_evaluation_ids(&connection).await.unwrap(),
        vec![f.sbom]
    );
    let pending = f.pending_of_evaluation().await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].derivation, f.derivation);
    assert_eq!(
        pending[0].outputs,
        vec![DerivationOutput {
            name: "out".to_owned(),
            path: f.store_path.clone(),
        }]
    );
    assert_eq!(pending[0].steps, every_hash_step());
    assert!(f.any_missing_result().await);
    f.db.finish().await;
}

#[tokio::test]
async fn a_started_sbom_evaluation_does_not_replace_the_task_status() {
    let f = fixture().await;
    let conn = f.db.connection();
    let sbom = EEvaluation::find_by_id(f.sbom)
        .one(&conn)
        .await
        .expect("the evaluation is readable")
        .expect("the evaluation exists");
    let task = sbom.task.expect("the evaluation has a task");
    let current = latest_evaluation_status_of_tasks(&conn, &[task])
        .await
        .expect("the task status is readable");
    assert_eq!(Some(current[&task].id), sbom.previous);
    f.db.finish().await;
}

#[tokio::test]
async fn recording_twice_adds_no_rows() {
    let f = fixture().await;
    let connection = f.db.connection();
    let reports = [report(
        &f.store_path,
        &HashAlgorithm::ALL,
        &HashAlgorithm::ALL,
    )];

    let first = insert_reported_hashes(&connection, f.sbom, f.derivation, &reports)
        .await
        .unwrap();
    let second = insert_reported_hashes(&connection, f.sbom, f.derivation, &reports)
        .await
        .unwrap();

    assert_eq!(first.inserted, 15);
    assert_eq!(second.inserted, 0);
    f.db.finish().await;
}

#[tokio::test]
async fn nar_only_report_adds_no_file_rows() {
    let f = fixture().await;
    let reports = [report(&f.store_path, &[HashAlgorithm::Blake3], &[])];

    insert_reported_hashes(&f.db.connection(), f.sbom, f.derivation, &reports)
        .await
        .unwrap();

    assert_eq!(count(&f.db, "nar_extra_hash").await, "1");
    assert_eq!(count(&f.db, "nar_file_hash").await, "0");
    assert_eq!(count(&f.db, "nar_file_hash_complete").await, "0");
    f.db.finish().await;
}

#[tokio::test]
async fn file_only_report_adds_no_nar_rows() {
    let f = fixture().await;
    let reports = [report(&f.store_path, &[], &[HashAlgorithm::Md5])];

    insert_reported_hashes(&f.db.connection(), f.sbom, f.derivation, &reports)
        .await
        .unwrap();

    assert_eq!(count(&f.db, "nar_extra_hash").await, "0");
    assert_eq!(count(&f.db, "nar_file_hash").await, "1");
    assert_eq!(count(&f.db, "nar_file_hash_complete").await, "1");
    f.db.finish().await;
}

#[tokio::test]
async fn pending_lists_only_missing_algorithms() {
    let f = fixture().await;
    let connection = f.db.connection();
    let reports = [report(
        &f.store_path,
        &HashAlgorithm::ALL,
        &[HashAlgorithm::Sha1],
    )];
    insert_reported_hashes(&connection, f.sbom, f.derivation, &reports)
        .await
        .unwrap();

    let pending = f.pending_of_evaluation().await;

    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].steps,
        vec![ComputeStep::HashOutputFiles(vec![
            HashAlgorithm::Blake3,
            HashAlgorithm::Sha512,
            HashAlgorithm::Md5,
            HashAlgorithm::Sha384
        ])]
    );
    f.db.finish().await;
}

#[tokio::test]
async fn two_evaluations_list_shared_pending_derivation() {
    let f = fixture().await;
    let connection = f.db.connection();
    let source = EEvaluation::find_by_id(f.sbom)
        .one(&connection)
        .await
        .expect("the evaluation is readable")
        .and_then(|sbom| sbom.previous)
        .expect("the sbom evaluation has a source");
    let second = start_sbom_evaluation(&connection, source)
        .await
        .expect("a second sbom evaluation starts");

    let pending = f
        .pending(MissingResultTarget::Evaluations(&[f.sbom, second]))
        .await;

    let listed: Vec<_> = pending
        .iter()
        .map(|pending| (pending.evaluation, pending.derivation))
        .collect();
    assert_eq!(listed, [(f.sbom, f.derivation), (second, f.derivation)]);
    assert!(
        pending
            .iter()
            .all(|pending| pending.steps == every_hash_step())
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_file_chunk_without_marker_leaves_files_missing() {
    let f = fixture().await;
    let connection = f.db.connection();
    let mut chunk = report(&f.store_path, &HashAlgorithm::ALL, &HashAlgorithm::ALL);
    chunk.complete_file_algorithms.clear();
    insert_reported_hashes(&connection, f.sbom, f.derivation, &[chunk])
        .await
        .unwrap();

    assert!(!f.pending_of_derivation().await.is_empty());
    f.db.finish().await;
}

#[tokio::test]
async fn path_without_regular_files_is_complete_after_marker() {
    let f = fixture().await;
    let connection = f.db.connection();
    let mut without_files = report(&f.store_path, &HashAlgorithm::ALL, &[]);
    without_files.complete_file_algorithms = HashAlgorithm::ALL.to_vec();

    insert_reported_hashes(&connection, f.sbom, f.derivation, &[without_files])
        .await
        .unwrap();

    assert!(f.pending_of_evaluation().await.is_empty());
    assert!(!f.any_missing_result().await);
    assert!(f.pending_of_derivation().await.is_empty());
    f.db.finish().await;
}

#[tokio::test]
async fn a_report_for_another_derivation_adds_no_rows() {
    let f = fixture().await;
    let reports = [report(
        &f.store_path,
        &HashAlgorithm::ALL,
        &HashAlgorithm::ALL,
    )];

    let inserted =
        insert_reported_hashes(&f.db.connection(), f.sbom, DerivationId::now_v7(), &reports)
            .await
            .unwrap();

    assert_eq!(inserted.inserted, 0);
    f.db.finish().await;
}

#[tokio::test]
async fn cascade_deletes_hash_rows() {
    let f = fixture().await;
    let reports = [report(
        &f.store_path,
        &HashAlgorithm::ALL,
        &HashAlgorithm::ALL,
    )];
    insert_reported_hashes(&f.db.connection(), f.sbom, f.derivation, &reports)
        .await
        .unwrap();

    f.db.execute("DELETE FROM cached_path").await;

    for table in ["nar_extra_hash", "nar_file_hash", "nar_file_hash_complete"] {
        assert_eq!(count(&f.db, table).await, "0", "{table}");
    }
    f.db.finish().await;
}

#[tokio::test]
async fn hashes_stored_on_another_projects_variant_leave_the_evaluation_incomplete() {
    let f = fixture_with_variant_of_another_project().await;
    f.db.execute(&format!(
        "INSERT INTO nar_extra_hash (cached_path, algorithm, digest) \
         SELECT cp.id, a, '00' FROM cached_path cp, unnest(ARRAY[{all}]::int2[]) a \
         WHERE cp.nar_hash = '{OTHER_NAR_HASH}'; \
         INSERT INTO nar_file_hash_complete (cached_path, algorithm) \
         SELECT cp.id, a FROM cached_path cp, unnest(ARRAY[{all}]::int2[]) a \
         WHERE cp.nar_hash = '{OTHER_NAR_HASH}'",
        all = HashAlgorithm::ALL
            .map(|algorithm| i16::from(algorithm).to_string())
            .join(", "),
    ))
    .await;

    assert!(f.any_missing_result().await);
    assert!(!f.pending_of_derivation().await.is_empty());
    let pending = f.pending_of_evaluation().await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].steps, every_hash_step());
    f.db.finish().await;
}

#[tokio::test]
async fn a_report_for_another_projects_variant_stores_nothing_and_names_the_path() {
    let f = fixture_with_variant_of_another_project().await;
    let connection = f.db.connection();
    let reports = [OutputPathHashes {
        nar_hash: OTHER_NAR_HASH.to_owned(),
        ..report(&f.store_path, &HashAlgorithm::ALL, &HashAlgorithm::ALL)
    }];

    let stored = insert_reported_hashes(&connection, f.sbom, f.derivation, &reports)
        .await
        .unwrap();

    assert_eq!(stored.inserted, 0);
    assert_eq!(stored.unmatched, vec![f.store_path.clone()]);
    assert!(f.any_missing_result().await);
    f.db.finish().await;
}

#[tokio::test]
async fn a_report_for_the_variant_the_project_reads_completes_the_evaluation() {
    let f = fixture_with_variant_of_another_project().await;
    let connection = f.db.connection();
    let reports = [report(
        &f.store_path,
        &HashAlgorithm::ALL,
        &HashAlgorithm::ALL,
    )];

    let stored = insert_reported_hashes(&connection, f.sbom, f.derivation, &reports)
        .await
        .unwrap();

    assert!(stored.unmatched.is_empty());
    assert!(!f.any_missing_result().await);
    f.db.finish().await;
}
