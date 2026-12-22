/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_api_types::HashAlgorithm;
use gradient_db::evaluations::sbom::{
    active_evaluation_ids, insert_reported_hashes, list_derivations_missing_output_hash_algorithms,
    sbom_evaluation_has_missing_hashes, sbom_evaluation_has_missing_output_hash_algorithms,
    start_sbom_evaluation,
};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::shape;
use gradient_types::{DerivationId, EvaluationId};
use gradient_wire::types::{FileHash, HashValue, OutputPathHashes};

const A: &str = "d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0-a.drv";
const A_OUT: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";

struct Fixture {
    db: TestDatabase,
    sbom: EvaluationId,
    derivation: DerivationId,
    store_path: String,
}

async fn fixture() -> Fixture {
    let source = EvaluationId::now_v7();
    let db = shape()
        .evaluation(source)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(A)
        .output(A_OUT)
        .job()
        .cached_output(A)
        .into_database()
        .await;
    let sbom = start_sbom_evaluation(&db.connection(), source)
        .await
        .expect("the sbom evaluation starts");
    let derivation = db.find_derivation(A).await.expect("derivation a").id;
    let name = db
        .texts("SELECT hash || '-' || package FROM cached_path")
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
    let pending = list_derivations_missing_output_hash_algorithms(&connection, &[f.sbom])
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].derivation, f.derivation);
    assert_eq!(
        pending[0].outputs,
        vec![("out".to_owned(), f.store_path.clone())]
    );
    assert_eq!(pending[0].nar, HashAlgorithm::ALL.to_vec());
    assert_eq!(pending[0].files, HashAlgorithm::ALL.to_vec());
    assert!(
        sbom_evaluation_has_missing_hashes(&connection, f.sbom)
            .await
            .unwrap()
    );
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

    let first = insert_reported_hashes(&connection, f.derivation, &reports)
        .await
        .unwrap();
    let second = insert_reported_hashes(&connection, f.derivation, &reports)
        .await
        .unwrap();

    assert_eq!(first, 15);
    assert_eq!(second, 0);
    f.db.finish().await;
}

#[tokio::test]
async fn nar_only_report_adds_no_file_rows() {
    let f = fixture().await;
    let reports = [report(&f.store_path, &[HashAlgorithm::Blake3], &[])];

    insert_reported_hashes(&f.db.connection(), f.derivation, &reports)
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

    insert_reported_hashes(&f.db.connection(), f.derivation, &reports)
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
    insert_reported_hashes(&connection, f.derivation, &reports)
        .await
        .unwrap();

    let pending = list_derivations_missing_output_hash_algorithms(&connection, &[f.sbom])
        .await
        .unwrap();

    assert_eq!(pending.len(), 1);
    assert!(pending[0].nar.is_empty());
    assert_eq!(
        pending[0].files,
        vec![
            HashAlgorithm::Blake3,
            HashAlgorithm::Sha512,
            HashAlgorithm::Md5,
            HashAlgorithm::Sha384
        ]
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_file_chunk_without_marker_leaves_files_missing() {
    let f = fixture().await;
    let connection = f.db.connection();
    let mut chunk = report(&f.store_path, &HashAlgorithm::ALL, &HashAlgorithm::ALL);
    chunk.complete_file_algorithms.clear();
    insert_reported_hashes(&connection, f.derivation, &[chunk])
        .await
        .unwrap();

    assert!(
        sbom_evaluation_has_missing_output_hash_algorithms(&connection, f.sbom, f.derivation)
            .await
            .unwrap()
    );
    f.db.finish().await;
}

#[tokio::test]
async fn path_without_regular_files_is_complete_after_marker() {
    let f = fixture().await;
    let connection = f.db.connection();
    let mut without_files = report(&f.store_path, &HashAlgorithm::ALL, &[]);
    without_files.complete_file_algorithms = HashAlgorithm::ALL.to_vec();

    insert_reported_hashes(&connection, f.derivation, &[without_files])
        .await
        .unwrap();

    assert!(
        list_derivations_missing_output_hash_algorithms(&connection, &[f.sbom])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !sbom_evaluation_has_missing_hashes(&connection, f.sbom)
            .await
            .unwrap()
    );
    assert!(
        !sbom_evaluation_has_missing_output_hash_algorithms(&connection, f.sbom, f.derivation)
            .await
            .unwrap()
    );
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

    let inserted = insert_reported_hashes(&f.db.connection(), DerivationId::now_v7(), &reports)
        .await
        .unwrap();

    assert_eq!(inserted, 0);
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
    insert_reported_hashes(&f.db.connection(), f.derivation, &reports)
        .await
        .unwrap();

    f.db.execute("DELETE FROM cached_path").await;

    for table in ["nar_extra_hash", "nar_file_hash", "nar_file_hash_complete"] {
        assert_eq!(count(&f.db, table).await, "0", "{table}");
    }
    f.db.finish().await;
}
