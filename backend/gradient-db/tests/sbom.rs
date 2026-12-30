/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_api_types::HashAlgorithm;
use gradient_db::WorkerDb;
use gradient_db::evaluations::build_output_hash_pipeline::insert_reported_hashes;
use gradient_db::evaluations::compute_pipeline::{
    DerivationToCompute, RequestedResultsPresence, StorePathReadCounts, all_step_results_stored,
    any_missing_result, collect_pending_derivations, load_read_counts, record_uncached_path,
    store_compute_result,
};
use gradient_db::evaluations::dependency_descriptions::load_dependency_description_query;
use gradient_db::evaluations::derivation_meta::store_derivation_meta;
use gradient_db::evaluations::latest_evaluation_status_of_tasks;
use gradient_db::evaluations::sbom::{
    active_evaluation_ids, read_evaluation_entry_point_ids, start_new_sbom_evaluation,
    start_sbom_evaluation,
};
use gradient_db::evaluations::sbom_store_paths::StorePathRole;
use gradient_db::maintenance::gc::delete_unreferenced_file_text;
use gradient_db::scheduling::assignment_record::SbomJobKeyParts;
use gradient_entity::evaluation::{AbortReason, EvaluationStatus, RunOptions};
use gradient_entity::ids::CacheUpstreamId;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::{Shape, shape};
use gradient_types::*;
use gradient_wire::constants::{BUILT_IN_PATTERNS, BUILT_IN_PATTERNS_MARKER};
use gradient_wire::types::{
    ComputeStep, DependencyDescriptionQuery, DerivationMetaReport, DerivationOutput, FileHash,
    HashValue, LockOrLicenseFile, NixpkgsPackageQuery, OutputFile, OutputFileReport,
    OutputPathHashes, StepResult,
};
use sea_orm::{EntityTrait, TransactionTrait};
use std::collections::BTreeSet;
use std::time::Duration;

#[path = "sbom/detected_licenses.rs"]
mod detected_licenses;
#[path = "sbom/lock_file_read_limits.rs"]
mod lock_file_read_limits;
#[path = "sbom/project_scoped_reads.rs"]
mod project_scoped_reads;
#[path = "sbom/release_inputs.rs"]
mod release_inputs;
#[path = "sbom/release_values.rs"]
mod release_values;
#[path = "sbom/unknown_fact_tests.rs"]
mod unknown_fact_tests;

const A: &str = "d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0-a.drv";
const OTHER: &str = "f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0-glibc-2.40.drv";
const A_OUT: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";
const OTHER_VARIANT_PLACEHOLDER: &str = "b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";
const OTHER_NAR_HASH: &str = "sha256:other";
const SOURCE: &str = "h0h0h0h0h0h0h0h0h0h0h0h0h0h0h0h0";
const VENDOR: &str = "i0i0i0i0i0i0i0i0i0i0i0i0i0i0i0i0";
const SCRIPT: &str = "m0m0m0m0m0m0m0m0m0m0m0m0m0m0m0m0";
const FLAKE: &str = "n0n0n0n0n0n0n0n0n0n0n0n0n0n0n0n0";
const TOOL: &str = "g0g0g0g0g0g0g0g0g0g0g0g0g0g0g0g0";
const LIBC: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";

struct Fixture {
    db: TestDatabase,
    sbom: EvaluationId,
    derivation: DerivationId,
    store_path: String,
}

impl Fixture {
    fn database(&self) -> WorkerDb {
        WorkerDb::new(self.db.connection())
    }

    async fn pending(&self) -> Vec<DerivationToCompute> {
        collect_pending_derivations(&self.database(), self.sbom)
            .await
            .expect("the pending derivations are readable")
    }

    async fn pending_path(&self, hash: &str) -> Option<DerivationToCompute> {
        self.pending()
            .await
            .into_iter()
            .find(|path| path.store_hash == hash)
    }

    async fn any_missing_result(&self) -> bool {
        any_missing_result(&self.database(), self.sbom)
            .await
            .expect("the missing results are readable")
    }

    async fn all_step_results_stored(&self, steps: &[ComputeStep]) -> RequestedResultsPresence {
        let project = self.db.project_of(self.sbom).await;
        all_step_results_stored(&self.database(), project, A_OUT, steps)
            .await
            .expect("the stored results are readable")
    }

    fn job(&self, store_hash: &str) -> SbomJobKeyParts {
        SbomJobKeyParts {
            evaluation: self.sbom,
            derivation: self.derivation,
            store_hash: store_hash.to_owned(),
        }
    }

    async fn store(&self, store_hash: &str, result: StepResult) {
        store_compute_result(&self.db.connection(), &self.job(store_hash), result)
            .await
            .expect("the result is stored");
    }

    async fn store_files(&self, report: OutputFileReport) {
        let hash = report.store_path["/nix/store/".len()..][..32].to_owned();
        self.store(&hash, StepResult::OutputFiles(vec![report]))
            .await;
    }

    async fn store_hashes(&self, reports: &[OutputPathHashes]) {
        insert_reported_hashes(&self.db.connection(), self.sbom, self.derivation, reports)
            .await
            .expect("the hashes are stored");
    }

    async fn read_path(&self, hash: &str, package: &str, role: StorePathRole) {
        self.db
            .execute(&format!(
                "INSERT INTO package_read_paths (project, derivation, hash, package, role, source_attribute) \
                 SELECT project, derivation, '{hash}', '{package}', {}, 'src' \
                 FROM derivation_read_state WHERE derivation = '{}'",
                i16::from(role),
                self.derivation,
            ))
            .await;
    }
}

fn built_in_patterns() -> Vec<String> {
    BUILT_IN_PATTERNS.iter().map(|p| (*p).to_owned()).collect()
}

fn every_hash_step() -> Vec<ComputeStep> {
    let algorithms = HashAlgorithm::ALL.to_vec();
    vec![
        ComputeStep::HashNarOutputs(algorithms.clone()),
        ComputeStep::HashOutputFiles(algorithms),
    ]
}

fn read_step() -> ComputeStep {
    ComputeStep::ReadOutputFiles(built_in_patterns())
}

fn every_step() -> Vec<ComputeStep> {
    let mut steps = every_hash_step();
    steps.push(read_step());
    steps
}

fn files_of(store_path: &str) -> OutputFileReport {
    OutputFileReport {
        store_path: store_path.to_owned(),
        nar_hash: "sha256:def".to_owned(),
        complete_patterns: vec![BUILT_IN_PATTERNS_MARKER.to_owned()],
        ..Default::default()
    }
}

async fn start(db: &TestDatabase, source: EvaluationId) -> EvaluationId {
    let entry_points = db.entry_point_ids_of(source).await;
    start_sbom_evaluation(&db.connection(), source, &entry_points)
        .await
        .expect("the sbom evaluation starts")
}

async fn start_with_read_derivations(db: &TestDatabase, source: EvaluationId) -> EvaluationId {
    let sbom = start(db, source).await;
    db.set_evaluation_building_after_derivations_read(sbom)
        .await;
    sbom
}

async fn set_status(db: &TestDatabase, evaluation: EvaluationId, status: EvaluationStatus) {
    db.execute(&format!(
        "UPDATE evaluation SET status = {} WHERE id = '{evaluation}'",
        i32::from(status)
    ))
    .await;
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
        .entry_point("a")
        .cached_output(A);
    let db = extend(source_shape).into_database().await;
    let sbom = start_with_read_derivations(&db, source).await;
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
    let pending = f.pending().await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].derivation, f.derivation);
    assert_eq!(
        pending[0].output,
        DerivationOutput {
            name: "out".to_owned(),
            path: f.store_path.clone(),
        }
    );
    assert_eq!(pending[0].store_hash, A_OUT);
    assert!(pending[0].cached_path.is_some());
    assert_eq!(pending[0].steps, every_step());
    let counts = load_read_counts(&connection, f.sbom).await.unwrap();
    assert_eq!(counts, StorePathReadCounts { done: 0, total: 1 });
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

    let pending = f.pending().await;

    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].steps,
        vec![
            ComputeStep::HashOutputFiles(vec![
                HashAlgorithm::Blake3,
                HashAlgorithm::Sha512,
                HashAlgorithm::Md5,
                HashAlgorithm::Sha384
            ]),
            read_step()
        ]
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
    let second = start_sbom_evaluation(&connection, source, &[])
        .await
        .expect("a second sbom evaluation starts");

    let first_pending = f.pending().await;
    let second_pending = collect_pending_derivations(&f.database(), second)
        .await
        .expect("the pending derivations are readable");

    for (evaluation, pending) in [(f.sbom, first_pending), (second, second_pending)] {
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].evaluation, evaluation);
        assert_eq!(pending[0].derivation, f.derivation);
        assert_eq!(pending[0].steps, every_step());
    }
    f.db.finish().await;
}

#[tokio::test]
async fn a_file_chunk_without_marker_leaves_files_missing() {
    let f = fixture().await;
    let connection = f.db.connection();
    f.store_files(files_of(&f.store_path)).await;
    let mut chunk = report(&f.store_path, &HashAlgorithm::ALL, &HashAlgorithm::ALL);
    chunk.complete_file_algorithms.clear();
    insert_reported_hashes(&connection, f.sbom, f.derivation, &[chunk])
        .await
        .unwrap();

    assert!(!f.pending().await.is_empty());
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
    f.store_files(files_of(&f.store_path)).await;

    assert!(f.pending().await.is_empty());
    assert!(!f.any_missing_result().await);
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
    let pending = f.pending().await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].steps, every_step());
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

    f.store_files(files_of(&f.store_path)).await;

    assert!(stored.unmatched.is_empty());
    assert!(!f.any_missing_result().await);
    f.db.finish().await;
}

fn reading_all(path: &DerivationToCompute) -> bool {
    path.steps == vec![read_step()]
}

fn text(path: &str, text: &str) -> LockOrLicenseFile {
    LockOrLicenseFile {
        path: path.to_owned(),
        text: text.as_bytes().to_vec(),
    }
}

#[tokio::test]
async fn the_evaluation_does_not_complete_while_a_drv_was_not_read() {
    let f = fixture().await;
    f.store_hashes(&[report(
        &f.store_path,
        &HashAlgorithm::ALL,
        &HashAlgorithm::ALL,
    )])
    .await;
    f.store_files(files_of(&f.store_path)).await;
    assert!(!f.any_missing_result().await);

    f.db.execute("DELETE FROM derivation_read_state").await;
    assert!(f.any_missing_result().await);
    assert!(f.pending().await.is_empty());

    f.db.execute(
        "INSERT INTO derivation_read_state (project, derivation, readable, last_read_result_at) \
         SELECT p.id, d.id, false, now() AT TIME ZONE 'UTC' FROM project p, derivation d",
    )
    .await;
    assert!(!f.any_missing_result().await);
    f.db.finish().await;
}

#[tokio::test]
async fn each_store_path_has_its_own_job() {
    let f = fixture_from(|shape| {
        shape
            .cached_path(SOURCE, "source")
            .cached_path(VENDOR, "a-vendor")
    })
    .await;
    f.read_path(SOURCE, "source", StorePathRole::Source).await;
    f.read_path(VENDOR, "a-vendor", StorePathRole::Source).await;

    let pending = f.pending().await;

    let hashes: Vec<&str> = pending.iter().map(|p| p.store_hash.as_str()).collect();
    assert_eq!(hashes, [A_OUT, SOURCE, VENDOR]);
    assert!(pending.iter().all(|path| path.derivation == f.derivation));
    assert_eq!(
        pending[1].output.path,
        format!("/nix/store/{SOURCE}-source")
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_source_gets_no_file_hash_step() {
    let f = fixture_from(|shape| shape.cached_path(SOURCE, "source")).await;
    f.read_path(SOURCE, "source", StorePathRole::Source).await;

    let source = f.pending_path(SOURCE).await.expect("the source is pending");
    assert!(reading_all(&source), "{:?}", source.steps);
    let output = f.pending_path(A_OUT).await.expect("the output is pending");
    assert_eq!(output.steps, every_step());
    f.db.finish().await;
}

#[tokio::test]
async fn the_c_library_of_the_stdenv_gets_no_job() {
    let f = fixture_from(|shape| shape.cached_path(LIBC, "glibc-2.40")).await;
    f.read_path(LIBC, "glibc-2.40", StorePathRole::StaticallyLinkedPackage)
        .await;

    assert!(f.pending_path(LIBC).await.is_none());
    f.db.finish().await;
}

#[tokio::test]
async fn a_path_that_is_source_and_shipped_is_hashed() {
    let f = fixture_from(|shape| {
        shape
            .references(&[(SOURCE, "web-scripts")])
            .cached_path(SOURCE, "web-scripts")
    })
    .await;
    f.read_path(SOURCE, "web-scripts", StorePathRole::Source)
        .await;

    let source = f.pending_path(SOURCE).await.expect("the source is pending");
    assert_eq!(source.steps, every_step());
    f.db.finish().await;
}

#[tokio::test]
async fn a_shipped_flake_source_is_also_read_for_flake_lock() {
    let f = fixture_from(|shape| {
        shape
            .evaluation_option(|evaluation| {
                evaluation.flake_source = Some(format!("/nix/store/{FLAKE}-source"));
            })
            .references(&[(FLAKE, "source")])
            .cached_path(FLAKE, "source")
    })
    .await;
    let mut patterns = built_in_patterns();
    patterns.push("flake.lock".to_owned());

    let flake = f.pending_path(FLAKE).await.expect("the flake is pending");
    let mut steps = every_hash_step();
    steps.push(ComputeStep::ReadOutputFiles(patterns));
    assert_eq!(flake.steps, steps);
    f.db.finish().await;
}

#[tokio::test]
async fn a_shipped_script_without_derivation_is_hashed_and_read() {
    let f = fixture_from(|shape| {
        shape
            .references(&[(SCRIPT, "deploy.sh")])
            .cached_path(SCRIPT, "deploy.sh")
    })
    .await;
    let script = f.pending_path(SCRIPT).await.expect("the script is pending");
    assert_eq!(script.derivation, f.derivation);
    assert_eq!(script.steps, every_step());

    f.store(
        SCRIPT,
        StepResult::OutputHashes(vec![report(
            &script.output.path,
            &HashAlgorithm::ALL,
            &HashAlgorithm::ALL,
        )]),
    )
    .await;
    f.store_files(OutputFileReport {
        short_file_hashes: vec![1; 8],
        ..files_of(&script.output.path)
    })
    .await;

    assert!(f.pending_path(SCRIPT).await.is_none());
    assert_eq!(count(&f.db, "nar_extra_hash").await, "5");
    assert_eq!(count(&f.db, "short_file_hashes").await, "1");
    f.db.finish().await;
}

#[tokio::test]
async fn a_reference_without_cached_path_is_fetched_from_its_upstream_cache() {
    let upstream = CacheUpstreamId::now_v7();
    let f = fixture_from(|shape| {
        shape
            .references(&[(LIBC, "glibc-2.40")])
            .into_cache(gradient_entity::ids::CacheId::now_v7())
            .upstream(
                upstream,
                "https://cache.example.org",
                "cache.example.org-1:key",
                gradient_entity::cache_upstream::CacheUpstreamKind::Http,
                gradient_entity::project_cache::CacheSubscriptionMode::ReadWrite,
                true,
            )
            .derivation(OTHER)
            .named_output(LIBC, "bin")
            .verified_by(upstream)
    })
    .await;
    let glibc = f.pending_path(LIBC).await.expect("glibc is pending");

    assert_eq!(glibc.cached_path, None);
    assert_eq!(glibc.derivation, f.db.id_of(OTHER).await);
    assert_eq!(glibc.output.name, "bin");
    assert_eq!(
        glibc.cache_public_key.as_deref(),
        Some("cache.example.org-1:key")
    );
    assert_eq!(glibc.steps, every_step());
    f.db.finish().await;
}

#[tokio::test]
async fn a_path_no_cache_has_leaves_the_other_paths_of_the_package_alone() {
    let f = fixture().await;
    f.read_path(SOURCE, "source", StorePathRole::Source).await;
    assert!(f.pending_path(SOURCE).await.is_some());

    record_uncached_path(&f.db.connection(), f.sbom, SOURCE)
        .await
        .expect("the path is recorded");
    record_uncached_path(&f.db.connection(), f.sbom, SOURCE)
        .await
        .expect("the path is recorded again");

    let hashes: Vec<String> = f
        .pending()
        .await
        .into_iter()
        .map(|p| p.store_hash)
        .collect();
    assert_eq!(hashes, [A_OUT]);
    f.db.finish().await;
}

#[tokio::test]
async fn the_flake_source_is_also_read_for_flake_lock() {
    let f = fixture_from(|shape| {
        shape
            .evaluation_option(|evaluation| {
                evaluation.flake_source = Some(format!("/nix/store/{FLAKE}-source"));
            })
            .cached_path(FLAKE, "source")
    })
    .await;
    let mut patterns = built_in_patterns();
    patterns.push("flake.lock".to_owned());
    let flake = f.pending_path(FLAKE).await.expect("the flake is pending");
    assert_eq!(flake.steps, [ComputeStep::ReadOutputFiles(patterns)]);

    f.store_files(files_of(&flake.output.path)).await;
    let flake = f.pending_path(FLAKE).await.expect("flake.lock is missing");
    assert_eq!(
        flake.steps,
        [ComputeStep::ReadOutputFiles(vec!["flake.lock".to_owned()])]
    );

    f.store_files(OutputFileReport {
        complete_patterns: vec!["flake.lock".to_owned()],
        ..files_of(&flake.output.path)
    })
    .await;
    assert!(f.pending_path(FLAKE).await.is_none());
    f.db.finish().await;
}

#[tokio::test]
async fn a_second_project_without_access_does_not_reuse_the_files() {
    let other = EvaluationId::now_v7();
    let mut f = fixture_from(|shape| {
        shape
            .projects_isolated(true)
            .evaluation(other)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(A)
            .job()
            .entry_point("a")
    })
    .await;
    f.store_hashes(&[report(
        &f.store_path,
        &HashAlgorithm::ALL,
        &HashAlgorithm::ALL,
    )])
    .await;
    f.store_files(files_of(&f.store_path)).await;
    assert!(f.pending().await.is_empty());

    f.sbom = start_with_read_derivations(&f.db, other).await;
    let pending = f.pending().await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].cached_path, None);
    assert_eq!(pending[0].steps, every_step());

    f.db.execute(&format!(
        "INSERT INTO store_path_content_producer \
             (id, cached_path, kind, uploading_member_project_id, created_at) \
         SELECT gen_random_uuid(), id, 2, '{}', now() FROM cached_path",
        f.db.project_of(other).await
    ))
    .await;
    assert!(f.pending().await.is_empty());
    f.db.finish().await;
}

#[tokio::test]
async fn a_linked_path_is_in_the_next_release_without_reading_again() {
    let mut f = fixture_from(|shape| {
        shape
            .cached_path(VENDOR, "cargo-vendor-dir")
            .references(&[(SOURCE, "ring-0.17.8")])
            .cached_path(SOURCE, "ring-0.17.8")
    })
    .await;
    f.read_path(VENDOR, "cargo-vendor-dir", StorePathRole::Source)
        .await;
    assert!(f.pending_path(SOURCE).await.is_none());

    f.store_files(OutputFileReport {
        linked_store_paths: vec![format!("/nix/store/{SOURCE}-ring-0.17.8")],
        ..files_of(&format!("/nix/store/{VENDOR}-cargo-vendor-dir"))
    })
    .await;
    let ring = f.pending_path(SOURCE).await.expect("ring is pending");
    assert!(reading_all(&ring), "{:?}", ring.steps);

    let source =
        f.db.find::<gradient_entity::evaluation::Entity>(f.sbom)
            .await;
    let source = source.and_then(|sbom| sbom.previous).expect("the source");
    set_status(&f.db, f.sbom, EvaluationStatus::Failed).await;
    f.sbom = start_with_read_derivations(&f.db, source).await;
    assert!(f.pending_path(VENDOR).await.is_none());
    assert!(f.pending_path(SOURCE).await.is_some());
    f.db.finish().await;
}

#[tokio::test]
async fn a_report_for_a_path_the_job_does_not_own_is_dropped() {
    let f = fixture_from(|shape| {
        shape
            .cached_path(SOURCE, "source")
            .cached_path(VENDOR, "vendor")
    })
    .await;
    f.read_path(SOURCE, "source", StorePathRole::Source).await;
    let (source, vendor) = (
        format!("/nix/store/{SOURCE}-source"),
        format!("/nix/store/{VENDOR}-vendor"),
    );

    let files = |path: &str| StepResult::OutputFiles(vec![files_of(path)]);
    let hashes =
        |path: &str| StepResult::OutputHashes(vec![report(path, &[HashAlgorithm::Md5], &[])]);
    f.store(VENDOR, files(&vendor)).await;
    f.store(VENDOR, hashes(&vendor)).await;
    f.store(A_OUT, files(&source)).await;
    f.store(A_OUT, hashes(&source)).await;
    f.store(A_OUT, files("no store path")).await;

    assert_eq!(count(&f.db, "sbom_file_pattern_read").await, "0");
    assert_eq!(count(&f.db, "nar_extra_hash").await, "0");
    f.store(SOURCE, files(&source)).await;
    assert_eq!(count(&f.db, "sbom_file_pattern_read").await, "1");
    f.db.finish().await;
}

#[tokio::test]
async fn interpreter_and_compiler_survive_the_way_from_report_to_row() {
    let f = fixture().await;
    f.store_files(OutputFileReport {
        files: vec![
            OutputFile {
                path: "bin/a".to_owned(),
                size: 42,
                executable: true,
                structured: true,
                static_binary: true,
                compiled_program: true,
                python_packaged: true,
                compiler: Some("go1.25.3".to_owned()),
                ..Default::default()
            },
            OutputFile {
                path: "bin/run.sh".to_owned(),
                size: 7,
                executable: true,
                interpreter: Some(format!("/nix/store/{LIBC}-bash-5.3/bin/bash")),
                ..Default::default()
            },
            OutputFile {
                path: "lib/liba.a".to_owned(),
                archive: true,
                static_library: true,
                ..Default::default()
            },
        ],
        ..files_of(&f.store_path)
    })
    .await;

    let rows =
        f.db.texts(
            "SELECT concat_ws(' ', file_path, size, executable, archive, structured, \
                    static_library, static_binary, compiled_program, python_packaged, compiler, \
                    interpreter) \
             FROM nar_file_kind ORDER BY file_path",
        )
        .await;
    assert_eq!(
        rows,
        [
            "bin/a 42 t f t f t t t go1.25.3".to_owned(),
            format!("bin/run.sh 7 t f f f f f f /nix/store/{LIBC}-bash-5.3/bin/bash"),
            "lib/liba.a 0 f t f t f f f".to_owned(),
        ]
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_new_read_replaces_the_values_of_an_old_one() {
    let f = fixture_from(|shape| shape.cached_path(SOURCE, "source")).await;
    f.read_path(SOURCE, "source", StorePathRole::Source).await;
    let source = format!("/nix/store/{SOURCE}-source");
    let program = |python_packaged, compiler: Option<&str>, size| OutputFile {
        path: "bin/a".to_owned(),
        size,
        executable: true,
        compiled_program: true,
        python_packaged,
        compiler: compiler.map(str::to_owned),
        ..Default::default()
    };
    let old = OutputFileReport {
        files: vec![program(false, None, 41)],
        texts: vec![text("bin/a!/Cargo.lock", "old")],
        short_file_hashes: vec![1; 8],
        read_stopped_at_size_limit: true,
        ..files_of(&source)
    };
    let new_program = program(true, Some("go1.25.3"), 42);
    let new = OutputFileReport {
        files: vec![new_program.clone(), new_program],
        texts: vec![text("bin/a!/Cargo.lock", "newer")],
        short_file_hashes: vec![2; 8],
        ..files_of(&source)
    };
    for report in [old, new] {
        f.store(SOURCE, StepResult::OutputFiles(vec![report])).await;
    }

    for (query, expected) in [
        (
            "SELECT concat_ws(' ', file_path, size, python_packaged, compiler) FROM nar_file_kind",
            "bin/a 42 t go1.25.3",
        ),
        (
            "SELECT f.size || ' ' || convert_from(t.text, 'UTF8') \
             FROM sbom_file f JOIN sbom_file_text t USING (sha256)",
            "5 newer",
        ),
        (
            "SELECT encode(hashes, 'hex') FROM short_file_hashes",
            "0202020202020202",
        ),
        (
            "SELECT read_stopped_at_size_limit::text FROM sbom_file_pattern_read",
            "false",
        ),
    ] {
        assert_eq!(f.db.texts(query).await, [expected], "{query}");
    }
    f.db.finish().await;
}

#[tokio::test]
async fn a_skipped_file_has_a_row_without_text_and_a_cut_off_output_is_marked() {
    let f = fixture().await;
    f.store_files(OutputFileReport {
        files: vec![OutputFile {
            path: "share/big.zip".to_owned(),
            size: 99,
            archive: true,
            ..Default::default()
        }],
        texts: vec![text("Cargo.lock", "same"), text("LICENSE", "same")],
        complete_patterns: Vec::new(),
        ..files_of(&f.store_path)
    })
    .await;
    f.store_files(OutputFileReport {
        skipped: vec!["share/big.zip".to_owned(), "COPYING.gz".to_owned()],
        read_stopped_at_size_limit: true,
        short_file_hashes: vec![1; 8],
        ..files_of(&f.store_path)
    })
    .await;

    let rows =
        f.db.texts(
            "SELECT concat_ws(' ', f.file_path, f.size, convert_from(t.text, 'UTF8')) \
             FROM sbom_file f LEFT JOIN sbom_file_text t USING (sha256) \
             ORDER BY f.file_path COLLATE \"C\"",
        )
        .await;
    assert_eq!(
        rows,
        [
            "COPYING.gz",
            "Cargo.lock 4 same",
            "LICENSE 4 same",
            "share/big.zip 99"
        ]
    );
    assert_eq!(count(&f.db, "sbom_file_text").await, "1");
    assert_eq!(count(&f.db, "short_file_hashes").await, "0");
    assert_eq!(
        f.db.texts(
            "SELECT pattern || ' ' || read_stopped_at_size_limit FROM sbom_file_pattern_read"
        )
        .await,
        [format!("{BUILT_IN_PATTERNS_MARKER} true")]
    );

    f.store_files(OutputFileReport {
        texts: vec![text("COPYING.gz", "now read")],
        ..files_of(&f.store_path)
    })
    .await;
    assert_eq!(
        f.db.texts("SELECT size::text FROM sbom_file WHERE file_path = 'COPYING.gz'")
            .await,
        ["8"]
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_job_is_complete_when_the_steps_it_was_given_are_stored() {
    let f = fixture().await;
    let (all_stored, some_missing) = (
        RequestedResultsPresence::AllStored,
        RequestedResultsPresence::SomeMissing,
    );
    let nar = ComputeStep::HashNarOutputs(vec![HashAlgorithm::Md5]);
    let files = ComputeStep::HashOutputFiles(vec![HashAlgorithm::Md5]);
    let all = [nar.clone(), files.clone(), read_step()];
    assert_eq!(f.all_step_results_stored(&all).await, some_missing);

    f.store_hashes(&[report(&f.store_path, &[HashAlgorithm::Md5], &[])])
        .await;
    assert_eq!(f.all_step_results_stored(&[nar]).await, all_stored);
    assert_eq!(
        f.all_step_results_stored(std::slice::from_ref(&files))
            .await,
        some_missing
    );

    f.store_hashes(&[report(&f.store_path, &[], &[HashAlgorithm::Md5])])
        .await;
    assert_eq!(f.all_step_results_stored(&[files]).await, all_stored);
    assert_eq!(f.all_step_results_stored(&all).await, some_missing);

    f.store_files(files_of(&f.store_path)).await;
    assert_eq!(f.all_step_results_stored(&all).await, all_stored);

    f.db.execute("DELETE FROM cached_path").await;
    assert_eq!(
        f.all_step_results_stored(&[ComputeStep::Build]).await,
        RequestedResultsPresence::NoTrustedCopy
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_description_with_an_unknown_drv_path_is_dropped() {
    let f = fixture().await;
    let description = |drv_path: String, homepage: &str| DerivationMetaReport {
        drv_path,
        license_json: Some(r#"{"spdxId":"MIT"}"#.to_owned()),
        homepage: Some(homepage.to_owned()),
        source_urls: vec!["https://example.org/a.tar.gz".to_owned()],
        cpe: None,
        purls: vec!["pkg:cargo/a@1.0".to_owned()],
        ..Default::default()
    };
    let a =
        f.db.texts("SELECT '/nix/store/' || hash || '-' || name || '.drv' FROM derivation")
            .await
            .remove(0);
    let connection = f.db.connection();
    let store = async |reports: &[DerivationMetaReport]| {
        store_derivation_meta(&connection, f.sbom, reports)
            .await
            .expect("the descriptions are stored")
    };

    let unknown = format!("/nix/store/{SOURCE}-unknown.drv");
    assert_eq!(
        store(&[description(a.clone(), "old"), description(unknown, "x")]).await,
        1
    );
    assert_eq!(store(&[description(String::new(), "x")]).await, 0);
    assert_eq!(store(&[]).await, 0);
    assert_eq!(
        store(&[DerivationMetaReport {
            license_json: Some("not json".to_owned()),
            ..description(a, "new")
        }])
        .await,
        1
    );

    assert_eq!(
        f.db.texts(
            "SELECT concat_ws(' ', homepage, coalesce(license::text, '-'), source_urls[1], purls[1]) \
             FROM project_derivation_meta"
        )
        .await,
        ["new - https://example.org/a.tar.gz pkg:cargo/a@1.0"]
    );
    f.db.finish().await;
}

async fn packages_of_one_source() -> (TestDatabase, EvaluationId) {
    let evaluation = EvaluationId::now_v7();
    let source = format!("{VENDOR}-a.tar.gz.drv");
    let foreign = format!("{TOOL}-other-a-1.0.drv");
    let db = shape()
        .evaluation(EvaluationId::now_v7())
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(&source)
        .output(SOURCE)
        .derivation(&foreign)
        .pname("foreign-a")
        .depends_on(&source)
        .job()
        .entry_point("foreign")
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(A)
        .pname("bootstrap-a")
        .depends_on(&source)
        .job()
        .entry_point("a")
        .derivation(OTHER)
        .pname("glibc")
        .depends_on(&source)
        .job()
        .entry_point("glibc")
        .into_database()
        .await;
    let sbom = start(&db, evaluation).await;
    (db, sbom)
}

fn description_of_source(drv_path: String, pname: &str, homepage: &str) -> DerivationMetaReport {
    DerivationMetaReport {
        drv_path,
        license_json: Some(r#"{"spdxId":"MIT"}"#.to_owned()),
        homepage: Some(homepage.to_owned()),
        cpe: Some("cpe:2.3:a:a:a:1.0".to_owned()),
        pname: Some(pname.to_owned()),
        src_path: Some(format!("/nix/store/{SOURCE}-a.tar.gz")),
        ..Default::default()
    }
}

const DESCRIPTIONS_BY_PACKAGE: &str = "SELECT concat_ws(' ', d.pname, meta.homepage, meta.license->>'spdxId', \
            coalesce(meta.copied_from_pname, 'own'), meta.cpe) \
     FROM project_derivation_meta meta JOIN derivation d ON d.id = meta.derivation ORDER BY d.pname";

#[tokio::test]
async fn fallback_description_same_source() {
    let (db, evaluation) = packages_of_one_source().await;
    let of_attribute = format!("/nix/store/{SCRIPT}-a-1.0.drv");
    let stored = store_derivation_meta(
        &db.connection(),
        evaluation,
        &[
            description_of_source(of_attribute.clone(), "other", "wrong"),
            description_of_source(of_attribute, "a", "home"),
        ],
    )
    .await
    .expect("the descriptions are stored");

    assert_eq!(stored, 0);
    assert_eq!(
        db.texts(DESCRIPTIONS_BY_PACKAGE).await,
        ["bootstrap-a home MIT a"]
    );

    let same_name = "UPDATE derivation SET pname = 'a' WHERE pname = 'bootstrap-a'";
    let origin = |homepage| {
        let attribute = format!("/nix/store/{SCRIPT}-a-1.0.drv");
        description_of_source(attribute, "a", homepage)
    };
    let store = async |report| {
        store_derivation_meta(&db.connection(), evaluation, &[report])
            .await
            .expect("the description is stored")
    };
    store(origin("corrected")).await;
    assert_eq!(
        db.texts(DESCRIPTIONS_BY_PACKAGE).await,
        ["bootstrap-a corrected MIT a"]
    );
    db.execute(same_name).await;
    store(origin("same name")).await;
    assert_eq!(
        db.texts(DESCRIPTIONS_BY_PACKAGE).await,
        ["a same name MIT a cpe:2.3:a:a:a:1.0"]
    );
    db.finish().await;
}

#[tokio::test]
async fn a_failed_copy_keeps_the_own_descriptions() {
    let (db, evaluation) = packages_of_one_source().await;
    db.execute("ALTER TABLE sbom_evaluation_entry_point RENAME TO moved")
        .await;
    let own = description_of_source(format!("/nix/store/{A}"), "bootstrap-a", "own");
    let stored = store_derivation_meta(&db.connection(), evaluation, &[own])
        .await
        .expect("the own description is stored");
    assert_eq!(stored, 1);
    assert_eq!(
        db.texts(DESCRIPTIONS_BY_PACKAGE).await,
        ["bootstrap-a own MIT own cpe:2.3:a:a:a:1.0"]
    );
    db.finish().await;
}

#[tokio::test]
async fn other_name_same_source_uses_own_description() {
    let (db, evaluation) = packages_of_one_source().await;
    let connection = db.connection();
    let copied = description_of_source(format!("/nix/store/{SCRIPT}-a-1.0.drv"), "a", "copied");
    let own = description_of_source(format!("/nix/store/{A}"), "bootstrap-a", "own");
    for report in [&copied, &own, &copied] {
        store_derivation_meta(&connection, evaluation, std::slice::from_ref(report))
            .await
            .expect("the description is stored");
    }

    assert_eq!(
        db.texts(DESCRIPTIONS_BY_PACKAGE).await,
        ["bootstrap-a own MIT own cpe:2.3:a:a:a:1.0"]
    );
    db.finish().await;
}

#[tokio::test]
async fn texts_without_a_sbom_file_row_are_collected() {
    let f = fixture().await;
    f.store_files(OutputFileReport {
        texts: vec![text("Cargo.lock", "lock"), text("LICENSE", "license")],
        ..files_of(&f.store_path)
    })
    .await;
    let worker_db = f.database();
    assert_eq!(delete_unreferenced_file_text(&worker_db).await.unwrap(), 0);

    f.db.execute("DELETE FROM sbom_file WHERE file_path = 'LICENSE'")
        .await;
    assert_eq!(delete_unreferenced_file_text(&worker_db).await.unwrap(), 1);
    assert_eq!(
        f.db.texts("SELECT convert_from(text, 'UTF8') FROM sbom_file_text")
            .await,
        ["lock"]
    );
    f.db.finish().await;
}

async fn two_packages() -> (TestDatabase, EvaluationId, Vec<EntryPointId>) {
    let source = EvaluationId::now_v7();
    let db = shape()
        .evaluation(source)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(A)
        .job()
        .entry_point("a")
        .derivation(OTHER)
        .job()
        .entry_point("glibc")
        .into_database()
        .await;
    let entry_points = db.entry_point_ids_of(source).await;
    (db, source, entry_points)
}

async fn started(db: &TestDatabase, evaluation: EvaluationId) -> MEvaluation {
    db.find::<EEvaluation>(evaluation)
        .await
        .expect("the sbom evaluation exists")
}

async fn covered(db: &TestDatabase, evaluation: EvaluationId) -> BTreeSet<EntryPointId> {
    read_evaluation_entry_point_ids(&db.connection(), evaluation)
        .await
        .expect("the entry points are readable")
}

#[tokio::test]
async fn starting_twice_returns_the_same_evaluation() {
    let f = fixture().await;
    let source = started(&f.db, f.sbom).await.previous.expect("the source");

    let (first, second) = tokio::join!(start(&f.db, source), start(&f.db, source));
    assert_eq!((first, second), (f.sbom, f.sbom), "active");

    f.store_hashes(&[report(
        &f.store_path,
        &HashAlgorithm::ALL,
        &HashAlgorithm::ALL,
    )])
    .await;
    f.store_files(files_of(&f.store_path)).await;
    set_status(&f.db, f.sbom, EvaluationStatus::Completed).await;
    assert_eq!(start(&f.db, source).await, f.sbom, "completed");
    f.db.finish().await;
}

#[tokio::test]
async fn a_failed_sbom_evaluation_is_started_again() {
    let (db, source, entry_points) = two_packages().await;
    let first = start(&db, source).await;

    for status in [EvaluationStatus::Failed, EvaluationStatus::Aborted] {
        set_status(&db, first, status).await;
        let again = start_sbom_evaluation(&db.connection(), source, &entry_points[..1])
            .await
            .expect("the sbom evaluation starts again");
        assert_ne!(again, first);
        assert_eq!(started(&db, again).await.status, EvaluationStatus::Queued);
        assert_eq!(started(&db, first).await.status, status);
        assert_eq!(covered(&db, again).await.len(), 2, "{status:?}");
        db.execute(&format!("DELETE FROM evaluation WHERE id = '{again}'"))
            .await;
    }
    db.finish().await;
}

#[tokio::test]
async fn a_flake_in_a_subdirectory_keeps_its_directory_when_read_from_the_cached_source() {
    let source = EvaluationId::now_v7();
    let flake_source = format!("/nix/store/{FLAKE}-source");
    let db = shape()
        .evaluation(source)
        .repository("https://host/org/repo?dir=nix")
        .evaluation_option(|e| {
            e.flake_source = Some(flake_source.clone());
            e.flake_generated = true;
        })
        .into_database()
        .await;

    let sbom = started(&db, start(&db, source).await).await;

    assert_eq!(
        RepositoryLocation::of(&sbom.repository).flake_dir,
        Some("nix")
    );
    assert_eq!(sbom.flake_source, Some(flake_source));
    assert!(sbom.flake_generated);
    db.finish().await;
}

#[tokio::test]
async fn a_new_file_pattern_starts_a_new_evaluation_for_a_completed_one() {
    let f = fixture().await;
    let source = started(&f.db, f.sbom).await.previous.expect("the source");
    f.store_hashes(&[report(
        &f.store_path,
        &HashAlgorithm::ALL,
        &HashAlgorithm::ALL,
    )])
    .await;
    f.store_files(OutputFileReport {
        complete_patterns: vec!["built-in:0".to_owned()],
        ..files_of(&f.store_path)
    })
    .await;
    set_status(&f.db, f.sbom, EvaluationStatus::Completed).await;

    let newer = start(&f.db, source).await;

    assert_ne!(newer, f.sbom);
    assert_eq!(
        started(&f.db, f.sbom).await.status,
        EvaluationStatus::Completed
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_new_package_starts_an_evaluation_that_covers_old_and_new_packages() {
    let (db, source, entry_points) = two_packages().await;
    let connection = db.connection();
    let first = start_sbom_evaluation(&connection, source, &entry_points[..1])
        .await
        .expect("the first evaluation starts");

    let second = start_sbom_evaluation(&connection, source, &entry_points[1..])
        .await
        .expect("the second evaluation starts");

    assert_ne!(first, second);
    let replaced = started(&db, first).await;
    assert_eq!(replaced.status, EvaluationStatus::Aborted);
    assert_eq!(replaced.superseded_by, Some(second));
    assert_eq!(replaced.abort_reason, Some(AbortReason::Superseded));
    assert!(replaced.abort_pending && replaced.finished_at.is_some());
    assert_eq!(
        covered(&db, second).await,
        entry_points.iter().copied().collect()
    );
    assert_eq!(
        start_sbom_evaluation(&connection, source, &entry_points[..1])
            .await
            .expect("the first package is covered"),
        second
    );
    db.finish().await;
}

#[tokio::test]
async fn two_connections_starting_for_one_source_give_one_evaluation_that_covers_both() {
    let (db, source, entry_points) = two_packages().await;
    let connection = db.connection();
    let open = connection.begin().await.expect("a transaction");
    let first = start_sbom_evaluation(&open, source, &entry_points[..1])
        .await
        .expect("the first evaluation starts");

    let mut waiting = Box::pin(start_sbom_evaluation(
        &connection,
        source,
        &entry_points[1..],
    ));
    tokio::time::timeout(Duration::from_millis(500), &mut waiting)
        .await
        .expect_err("the second caller waits for the first");
    open.commit().await.expect("the first caller is done");
    let second = waiting.await.expect("the second evaluation starts");

    assert_eq!(
        covered(&db, second).await,
        entry_points.iter().copied().collect()
    );
    let active = EvaluationStatus::ACTIVE.map(|status| i32::from(status).to_string());
    assert_eq!(
        db.texts(&format!(
            "SELECT id::text FROM evaluation WHERE previous = '{source}' AND status IN ({})",
            active.join(", ")
        ))
        .await,
        [second.to_string()]
    );
    assert_eq!(started(&db, first).await.superseded_by, Some(second));
    db.finish().await;
}

#[tokio::test]
async fn input_overrides_channel_pins_run_options_and_the_credentials_flag_are_copied() {
    let source = EvaluationId::now_v7();
    let options = RunOptions {
        interactive: true,
        cpus: Some(4),
        labels: Some(vec!["big".to_owned()]),
        ..Default::default()
    };
    let db = shape()
        .evaluation(source)
        .evaluation_status(EvaluationStatus::Completed)
        .input_override("nixpkgs", "github:NixOS/nixpkgs/nixos-25.11")
        .evaluation_option(|e| {
            e.run_options = Some(options.clone());
            e.allows_project_credentials_and_privileged_actions = false;
            e.is_from_fork_pull_request = true;
            e.commit_was_branch_head = true;
        })
        .into_database()
        .await;
    let connection = db.connection();
    gradient_db::rows::insert::<EEvaluationChannelPin, _>(
        &connection,
        MEvaluationChannelPin {
            evaluation: source,
            name: "nixpkgs".to_owned(),
            url: "https://channels.example/nixpkgs".to_owned(),
            locked_url: "https://channels.example/nixpkgs-1.tar.xz".to_owned(),
            nar_hash: "sha256-pin".to_owned(),
            last_modified: 1,
        },
    )
    .await
    .expect("the pin is stored");

    let sbom = started(&db, start(&db, source).await).await;

    assert_eq!(sbom.status, EvaluationStatus::Queued);
    assert_eq!(sbom.building_started_at, None);
    assert_eq!(sbom.run_options, Some(options.unwatched_copy()));
    assert!(!sbom.allows_project_credentials_and_privileged_actions);
    assert!(sbom.is_from_fork_pull_request);
    assert!(sbom.commit_was_branch_head);
    assert!(sbom.excluded_from_task_status && sbom.concurrent);
    let pins = gradient_db::evaluation_channel_pins::list(&connection, sbom.id)
        .await
        .expect("the pins are readable");
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].nar_hash, "sha256-pin");
    assert_eq!(
        db.texts(&format!(
            "SELECT input_name || ' ' || url FROM evaluation_flake_input_override \
             WHERE evaluation = '{}'",
            sbom.id
        ))
        .await,
        ["nixpkgs github:NixOS/nixpkgs/nixos-25.11"]
    );
    db.finish().await;
}

#[tokio::test]
async fn the_description_query_lists_covered_attributes_and_closure_package_names_per_system() {
    let source = EvaluationId::now_v7();
    let db = shape()
        .evaluation(source)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(OTHER)
        .pname("glibc")
        .derivation(A)
        .pname("a")
        .depends_on(OTHER)
        .job()
        .entry_point("packages.x86_64-linux.a")
        .derivation("c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0-unused-1.0.drv")
        .pname("unused")
        .job()
        .entry_point("packages.x86_64-linux.unused")
        .into_database()
        .await;
    let entry_points = db.entry_point_ids_of(source).await;
    let sbom = start_sbom_evaluation(&db.connection(), source, &entry_points[..1])
        .await
        .expect("the sbom evaluation starts");

    let query = load_dependency_description_query(&db.connection(), sbom, Duration::from_secs(30))
        .await
        .expect("the packages are readable");

    assert_eq!(
        query,
        DependencyDescriptionQuery {
            attribute_paths: vec!["packages.x86_64-linux.a".to_owned()],
            packages: vec![NixpkgsPackageQuery {
                system: "x86_64-linux".to_owned(),
                names: vec!["a".to_owned(), "glibc".to_owned()],
            }],
        }
    );
    db.finish().await;
}

#[tokio::test]
async fn postgres_stops_a_description_query_that_never_ends() {
    let source = EvaluationId::now_v7();
    let db = shape()
        .evaluation(source)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(A)
        .job()
        .entry_point("packages.x86_64-linux.a")
        .into_database()
        .await;
    let sbom = start(&db, source).await;
    db.execute("ALTER TABLE sbom_evaluation_entry_point RENAME TO all_sbom_entry_points")
        .await;
    db.execute(
        "CREATE VIEW sbom_evaluation_entry_point AS \
         SELECT * FROM all_sbom_entry_points WHERE pg_sleep(20) IS NOT NULL",
    )
    .await;

    let stopped = tokio::time::timeout(
        Duration::from_secs(10),
        load_dependency_description_query(&db.connection(), sbom, Duration::from_millis(200)),
    )
    .await
    .expect("the query ends before the caller gives up");

    let error = stopped.expect_err("the query has no result").to_string();
    assert!(error.contains("statement timeout"), "{error}");
    db.finish().await;
}

#[tokio::test]
async fn a_replaced_sbom_evaluation_moves_all_releases_in_one_transaction() {
    let (db, source, entry_points) = two_packages().await;
    let connection = db.connection();
    let first = start_sbom_evaluation(&connection, source, &entry_points[..1])
        .await
        .expect("the first evaluation starts");
    let current = db.insert_release_for_evaluation(source, Some("1.0")).await;
    let failed = db.insert_release_for_evaluation(source, Some("1.1")).await;
    let not_built = db.insert_release_for_evaluation(source, Some("1.2")).await;
    let next = db.insert_release_for_evaluation(source, None).await;
    db.execute(&format!(
        "UPDATE product_release SET sbom_evaluation = '{first}' WHERE id IN ('{current}', '{failed}')"
    ))
    .await;
    db.execute(&format!(
        "UPDATE product_release SET failure = 2, error = 'no disk space' WHERE id = '{failed}'"
    ))
    .await;
    db.execute(&format!(
        "UPDATE product_release SET failure = 0, error = 'gateway was not built' WHERE id = '{not_built}'"
    ))
    .await;
    db.execute(&format!(
        "UPDATE product_release SET evaluation = NULL, next_release_build = '{source}' WHERE id = '{next}'"
    ))
    .await;

    let tx = connection.begin().await.expect("a transaction opens");
    let second = start_sbom_evaluation(&tx, source, &entry_points)
        .await
        .expect("the larger evaluation starts");
    assert_ne!(first, second);
    for release in [current, failed] {
        let before = db.find::<EProductRelease>(release).await.expect("release");
        assert_eq!(
            before.sbom_evaluation,
            Some(first),
            "moved before the commit"
        );
    }
    tx.commit().await.expect("commit");

    for release in [current, failed] {
        let moved = db.find::<EProductRelease>(release).await.expect("release");
        assert_eq!(moved.sbom_evaluation, Some(second));
        assert_eq!((moved.failure, moved.error), (None, None));
    }
    let not_built = db
        .find::<EProductRelease>(not_built)
        .await
        .expect("release");
    assert_eq!(not_built.sbom_evaluation, None);
    assert_eq!(not_built.error.as_deref(), Some("gateway was not built"));
    let next = db.find::<EProductRelease>(next).await.expect("release");
    assert_eq!((next.evaluation, next.sbom_evaluation), (None, None));
    db.finish().await;
}

#[tokio::test]
async fn reading_again_starts_a_new_evaluation_for_a_completed_one_only() {
    let f = fixture().await;
    let source = started(&f.db, f.sbom).await.previous.expect("the source");
    f.store_hashes(&[report(
        &f.store_path,
        &HashAlgorithm::ALL,
        &HashAlgorithm::ALL,
    )])
    .await;
    f.store_files(files_of(&f.store_path)).await;
    let entry_points = f.db.entry_point_ids_of(source).await;
    let connection = f.db.connection();
    let read_again = || start_new_sbom_evaluation(&connection, source, &entry_points, None);

    assert_eq!(read_again().await.expect("it starts"), f.sbom, "active");
    set_status(&f.db, f.sbom, EvaluationStatus::Completed).await;
    assert_ne!(read_again().await.expect("it starts"), f.sbom, "completed");
    f.db.finish().await;
}
