/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

use gradient_db::evaluations::compute_pipeline::{any_missing_result, store_compute_result};
use gradient_db::evaluations::sbom::start_sbom_evaluation;
use gradient_db::scheduling::assignment_record::sbom_outputs_job_of_key;
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::AttemptFailureReason;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::evaluation_message::MessageLevel;
use gradient_entity::ids::{CacheId, EvaluationId};
use gradient_entity::worker_connection::ConnectionCloseReason;
use gradient_fixtures::shape::{Shape, shape};
use gradient_graph::Transition;
use gradient_graph::policy::MAX_JOB_ASSIGN_ATTEMPTS;
use gradient_types::triggers::ConcurrencyPolicy;
use gradient_wire::constants::{BUILT_IN_PATTERNS, BUILT_IN_PATTERNS_MARKER};
use gradient_wire::types::{
    BuildFailureKind, BuildSpecKind, ComputeJob, ComputeStep, DependencyDescriptionQuery,
    DerivationMetaReport, FileHash, FlakeSource, FlakeStep, HashAlgorithm, HashValue, Job, JobKind,
    NixpkgsPackageQuery, OutputFileReport, OutputPathHashes, StepResult,
};
use gradient_wire::{JOB_COMPUTE_SINCE, SBOM_COLLECTION_SINCE};
use sea_orm::{ConnectionTrait, TransactionTrait};

use super::{
    A, A_OUT, B, B_OUT, CaseShapes, REPOSITORY, SchedulerCase, X86, eval_key, failure, w_all,
    w_eval, w_network,
};
use crate::jobs::{Assignment, sbom_outputs_job_key};
use crate::waiting_state::tests::TestLogEventRecorder;

const W1: &str = "w1";
const W2: &str = "w2";
const BRANCH: &str = "refs/heads/main";
const DEV_OUT: &str = "d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0";
const LIBRARIES: [&str; 5] = [
    "f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1",
    "f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2",
    "f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3f3",
    "f4f4f4f4f4f4f4f4f4f4f4f4f4f4f4f4",
    "f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5",
];

fn source_shape(source: EvaluationId) -> Shape {
    shape()
        .evaluation(source)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(A)
        .inputs_recorded()
        .probed()
        .drv_cached()
        .job()
        .entry_point("a")
        .output(A_OUT)
        .build_status(BuildStatus::Completed)
        .cached_output(A)
}

struct Sbom {
    case: SchedulerCase,
    source: EvaluationId,
    evaluation: EvaluationId,
    key: String,
}

async fn start_queued_evaluation(case: &SchedulerCase, source: EvaluationId) -> EvaluationId {
    let entry_points = case.db.entry_point_ids_of(source).await;
    start_sbom_evaluation(&case.db.connection(), source, &entry_points)
        .await
        .expect("the sbom evaluation starts")
}

async fn start_with_read_derivations(case: &SchedulerCase, source: EvaluationId) -> EvaluationId {
    let evaluation = start_queued_evaluation(case, source).await;
    case.db
        .set_evaluation_building_after_derivations_read(evaluation)
        .await;
    evaluation
}

impl Sbom {
    async fn start(shape: Shape, source: EvaluationId) -> Self {
        let case = SchedulerCase::start(shape).await;
        let evaluation = start_with_read_derivations(&case, source).await;
        let derivation = case.db.find_derivation(A).await.expect("derivation a").id;
        Self {
            case,
            source,
            evaluation,
            key: sbom_outputs_job_key(evaluation, derivation, A_OUT),
        }
    }

    async fn dispatch(&self, worker: &str) -> Assignment {
        self.case.assign_sbom_outputs_jobs().await;
        self.case
            .request_job(worker, JobKind::Build)
            .await
            .expect("an SBOM job")
    }

    async fn report(&self, files: Vec<FileHash>) {
        self.report_results(&self.key, files).await;
    }

    async fn report_results(&self, key: &str, files: Vec<FileHash>) {
        let job = sbom_outputs_job_of_key(key).expect("an SBOM job key");
        let row = self
            .case
            .db
            .texts(&format!(
                "SELECT '/nix/store/' || hash || '-' || package || ' ' || nar_hash \
                 FROM cached_path WHERE hash = '{}'",
                job.store_hash
            ))
            .await
            .concat();
        let (store_path, nar_hash) = row.split_once(' ').expect("path and nar hash");
        let all = HashAlgorithm::ALL.to_vec();
        let results = [
            StepResult::OutputHashes(vec![OutputPathHashes {
                store_path: store_path.to_owned(),
                nar_hash: nar_hash.to_owned(),
                nar: hashes(&all),
                files,
                complete_file_algorithms: all,
                skipped_non_utf8_files: 0,
            }]),
            StepResult::OutputFiles(vec![OutputFileReport {
                store_path: store_path.to_owned(),
                nar_hash: nar_hash.to_owned(),
                complete_patterns: vec![BUILT_IN_PATTERNS_MARKER.to_owned()],
                ..Default::default()
            }]),
        ];
        for result in results {
            store_compute_result(&self.case.db.connection(), &job, result)
                .await
                .expect("the result is stored");
        }
    }

    async fn upload(&self, hash: &str, package: &str, references: &str) {
        self.case
            .db
            .execute(&format!(
                "INSERT INTO cached_path \
                 SELECT (jsonb_populate_record(output, jsonb_build_object( \
                   'id', gen_random_uuid(), 'hash', '{hash}', 'package', '{package}', \
                   'references', '{references}', 'nar_object_storage_key', '{hash}'))).* \
                 FROM cached_path output WHERE output.hash = '{A_OUT}'; \
                 INSERT INTO store_path_content_producer \
                   (id, cached_path, kind, uploading_member_project_id, created_at) \
                 SELECT gen_random_uuid(), cp.id, 2, t.project, now() \
                 FROM cached_path cp, evaluation e JOIN task t ON t.id = e.task \
                 WHERE cp.hash = '{hash}' AND e.id = '{evaluation}'",
                evaluation = self.evaluation
            ))
            .await;
    }

    async fn reference_from_output(&self, hash: &str, package: &str) {
        self.case
            .db
            .execute(&format!(
                "UPDATE cached_path SET \"references\" = '{hash}-{package}' WHERE hash = '{A_OUT}'"
            ))
            .await;
    }

    async fn complete(&self, worker: &str, assignment: &Assignment) {
        self.case
            .complete(
                worker,
                assignment.job_id(),
                assignment.assignment_id(),
                Vec::new(),
                1,
            )
            .await;
    }

    async fn uncached_paths(&self) -> Vec<String> {
        self.case
            .db
            .texts(&format!(
                "SELECT hash FROM sbom_uncached_paths WHERE evaluation = '{}'",
                self.evaluation
            ))
            .await
    }

    async fn any_missing_result(&self) -> bool {
        any_missing_result(&self.case.ctx.worker_db, self.evaluation)
            .await
            .expect("the missing results are readable")
    }

    async fn hash_once(&self, worker: &str) {
        let assignment = self.dispatch(worker).await;
        self.report(regular_files()).await;
        self.case
            .complete(worker, &self.key, assignment.assignment_id(), Vec::new(), 1)
            .await;
        self.case.assign_sbom_outputs_jobs().await;
    }

    async fn status(&self, evaluation: EvaluationId) -> EvaluationStatus {
        self.case.evaluation(evaluation).await.status
    }

    async fn sbom_outputs_dispatches(&self) -> i64 {
        self.case
            .count("SELECT count(*) FROM dispatched_job WHERE job_id LIKE 'sbom-outputs:%'")
            .await
    }

    async fn hash_rows(&self) -> [i64; 3] {
        [
            self.case.count("SELECT count(*) FROM nar_extra_hash").await,
            self.case.count("SELECT count(*) FROM nar_file_hash").await,
            self.case
                .count("SELECT count(*) FROM nar_file_hash_complete")
                .await,
        ]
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

fn built_in_patterns() -> Vec<String> {
    BUILT_IN_PATTERNS.iter().map(|p| (*p).to_owned()).collect()
}

fn hash_and_read_steps() -> Vec<ComputeStep> {
    let all = HashAlgorithm::ALL.to_vec();
    vec![
        ComputeStep::HashNarOutputs(all.clone()),
        ComputeStep::HashOutputFiles(all),
        ComputeStep::ReadOutputFiles(built_in_patterns()),
    ]
}

fn compute_job(assignment: &Assignment) -> &ComputeJob {
    let Job::Compute(job) = &assignment.job else {
        panic!("a compute job, got {:?}", assignment.job);
    };
    job
}

fn regular_files() -> Vec<FileHash> {
    vec![FileHash {
        path: "bin/a".to_owned(),
        hashes: hashes(&HashAlgorithm::ALL),
    }]
}

#[tokio::test]
async fn sbom_evaluation_hashes_each_output_once_and_completes() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    sbom.case.connect(W1, w_all()).await;

    let assignment = sbom.dispatch(W1).await;
    assert_eq!(assignment.job_id(), sbom.key, "after 1: the job key");
    let job = compute_job(&assignment);
    assert_eq!(
        job.steps,
        hash_and_read_steps(),
        "after 1: hash and read steps"
    );
    assert_eq!(
        (
            job.build.kind,
            job.requirement.architecture.as_str(),
            job.build.outputs.len()
        ),
        (BuildSpecKind::Download, gradient_types::BUILTIN_ARCH, 1),
        "after 1: the build spec"
    );
    let build_config = &sbom.case.scheduler.db.config.build;
    assert_eq!(
        job.build.timeout_secs,
        Some(build_config.default_timeout_secs),
        "after 1: the time limit of a build"
    );
    sbom.case.assign_sbom_outputs_jobs().await;
    assert!(
        !sbom.case.pending(&sbom.key).await,
        "after 1: a running SBOM job is not queued twice"
    );
    sbom.case.check("step 1").await;

    sbom.report(regular_files()).await;
    sbom.case
        .complete(W1, &sbom.key, assignment.assignment_id(), Vec::new(), 1)
        .await;
    sbom.case.assign_sbom_outputs_jobs().await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Completed,
        "after 2: the sbom evaluation"
    );
    assert_eq!(sbom.hash_rows().await, [5, 5, 5], "after 2: the hash rows");
    assert_eq!(
        sbom.sbom_outputs_dispatches().await,
        1,
        "after 2: one SBOM job"
    );
    assert_eq!(
        sbom.status(sbom.source).await,
        EvaluationStatus::Completed,
        "after 2: the source evaluation"
    );
    sbom.case.check("step 2").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn second_sbom_evaluation_adds_no_rows() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    sbom.case.connect(W1, w_all()).await;
    sbom.hash_once(W1).await;
    let rows = sbom.hash_rows().await;

    sbom.case
        .db
        .execute(&format!(
            "UPDATE evaluation SET status = {failed} WHERE id = '{first}'",
            failed = i32::from(EvaluationStatus::Failed),
            first = sbom.evaluation,
        ))
        .await;
    let second = start_with_read_derivations(&sbom.case, source).await;
    sbom.case.assign_sbom_outputs_jobs().await;

    assert_eq!(
        sbom.status(second).await,
        EvaluationStatus::Completed,
        "after 1: the second sbom evaluation"
    );
    assert_eq!(sbom.hash_rows().await, rows, "after 1: the hash rows");
    assert_eq!(
        sbom.sbom_outputs_dispatches().await,
        1,
        "after 1: no new SBOM job"
    );
    sbom.case.check("step 1").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn outputs_without_regular_files_complete() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    sbom.case.connect(W1, w_all()).await;

    let assignment = sbom.dispatch(W1).await;
    sbom.report(Vec::new()).await;
    sbom.case
        .complete(W1, &sbom.key, assignment.assignment_id(), Vec::new(), 1)
        .await;
    sbom.case.assign_sbom_outputs_jobs().await;

    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Completed,
        "after 1: the sbom evaluation"
    );
    assert_eq!(sbom.hash_rows().await, [5, 0, 5], "after 1: the hash rows");
    sbom.case.check("step 1").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn old_worker_gets_build_job_and_no_sbom_outputs_job() {
    let (source, building) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let sbom = Sbom::start(source_shape(source).one(building, B, B_OUT), source).await;
    sbom.case
        .connect_old_protocol(W1, w_all().slots(2), JOB_COMPUTE_SINCE - 1)
        .await;
    let b = sbom.case.key(B).await;

    sbom.case.assign_sbom_outputs_jobs().await;
    sbom.case.admit_startable_moves().await;
    let assignment = sbom
        .case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: the old worker gets build:B");
    assert_eq!(assignment.job_id(), b, "after 1: the job key");
    assert!(
        matches!(assignment.job, Job::Build(_)),
        "after 1: a build job, got {:?}",
        assignment.job
    );
    assert!(
        sbom.case.request_job(W1, JobKind::Build).await.is_none(),
        "after 1: no SBOM job for the old worker"
    );
    assert!(
        sbom.case.pending(&sbom.key).await,
        "after 1: the SBOM job waits"
    );
    sbom.case.check("step 1").await;

    sbom.case.connect(W2, w_all()).await;
    let assignment = sbom
        .case
        .request_job(W2, JobKind::Build)
        .await
        .expect("after 2: the new worker gets the SBOM job");
    assert_eq!(assignment.job_id(), sbom.key, "after 2: the job key");
    assert!(
        matches!(assignment.job, Job::Compute(_)),
        "after 2: a compute job, got {:?}",
        assignment.job
    );
    sbom.case.check("step 2").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn a_hash_only_sbom_job_is_not_given_to_a_version_79_worker() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    sbom.case
        .connect_old_protocol(W1, w_all(), SBOM_COLLECTION_SINCE - 1)
        .await;

    sbom.case.assign_sbom_outputs_jobs().await;
    assert!(
        sbom.case.request_job(W1, JobKind::Build).await.is_none(),
        "after 1: no SBOM job for the version 79 worker"
    );
    assert!(
        sbom.case.pending(&sbom.key).await,
        "after 1: the SBOM job waits"
    );
    sbom.case.check("step 1").await;

    sbom.case
        .connect_old_protocol(W2, w_all(), SBOM_COLLECTION_SINCE)
        .await;
    let assignment = sbom
        .case
        .request_job(W2, JobKind::Build)
        .await
        .expect("after 2: the version 80 worker gets the SBOM job");
    assert_eq!(assignment.job_id(), sbom.key, "after 2: the job key");
    sbom.case.check("step 2").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn three_completed_jobs_with_missing_hashes_fail_evaluation() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    sbom.case.connect(W1, w_all()).await;

    for attempt in 1..=3 {
        let assignment = sbom.dispatch(W1).await;
        sbom.complete(W1, &assignment).await;
        let expected = if attempt < 3 {
            EvaluationStatus::Building
        } else {
            EvaluationStatus::Failed
        };
        assert_eq!(
            sbom.status(sbom.evaluation).await,
            expected,
            "after {attempt}: the sbom evaluation"
        );
        sbom.case.check(&format!("step {attempt}")).await;
    }

    sbom.case.assign_sbom_outputs_jobs().await;
    assert!(
        !sbom.case.pending(&sbom.key).await,
        "after 3: no SBOM job queued again"
    );

    sbom.case.finish().await;
}

#[tokio::test]
async fn a_late_failure_of_the_flake_job_leaves_an_sbom_evaluation_in_building() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;

    for kind in [
        BuildFailureKind::Permanent,
        BuildFailureKind::Transient,
        BuildFailureKind::Canceled,
    ] {
        sbom.case
            .scheduler
            .graph
            .transition(Transition::EvalFailed {
                evaluation: sbom.evaluation,
                error: "late".to_owned(),
                kind,
                missing_paths: Vec::new(),
            })
            .await
            .expect("the failure is handled");
        assert_eq!(
            sbom.status(sbom.evaluation).await,
            EvaluationStatus::Building,
            "{kind:?}"
        );
    }

    sbom.case.finish().await;
}

#[tokio::test]
async fn an_sbom_evaluation_fetches_the_flake_after_its_job_with_the_stored_source_failed() {
    let flake_source = format!("/nix/store/{DEV_OUT}-source");
    for kind in [
        BuildFailureKind::Permanent,
        BuildFailureKind::InputsUnavailable,
        BuildFailureKind::Transient,
    ] {
        let source = EvaluationId::now_v7();
        let shape = queued_shape(source, Some(&flake_source)).cached_path(DEV_OUT, "source");
        let sbom = start_queued(shape, source).await;
        sbom.case.connect(W1, w_all()).await;
        let key = eval_key(sbom.evaluation);

        let assignment = sbom.case.evalrun(W1, sbom.evaluation).await;
        sbom.case.fail(W1, &key, assignment, failure(kind)).await;
        assert_eq!(
            sbom.status(sbom.evaluation).await,
            EvaluationStatus::Queued,
            "{kind:?}, after 1: the evaluation waits for another job"
        );
        sbom.case.check("step 1").await;

        sbom.case.assign_queued_evals().await;
        assert_eq!(
            pending_flake_steps(&sbom.case, sbom.evaluation).await,
            vec![FlakeStep::FetchFlake, description_step()],
            "{kind:?}, after 2: the steps"
        );
        sbom.case.connect(W2, w_all()).await;
        let assignment = sbom.case.evalrun(W2, sbom.evaluation).await;
        sbom.case
            .fail(W2, &key, assignment, failure(BuildFailureKind::Permanent))
            .await;
        assert_eq!(
            sbom.status(sbom.evaluation).await,
            EvaluationStatus::Failed,
            "{kind:?}, after 2: the fetch failed too"
        );
        sbom.case.check("step 2").await;

        let restarted = start_queued_evaluation(&sbom.case, source).await;
        sbom.case.assign_queued_evals().await;
        assert_eq!(
            pending_flake_steps(&sbom.case, restarted).await,
            vec![description_step()],
            "{kind:?}, after 3: a new evaluation reads the stored source first"
        );
        sbom.case.check("step 3").await;

        sbom.case.finish().await;
    }
}

#[tokio::test]
async fn three_failed_sbom_outputs_jobs_fail_evaluation() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    sbom.case.connect(W1, w_all()).await;

    for attempt in 1..=3 {
        let assignment = sbom.dispatch(W1).await;
        sbom.case
            .fail(
                W1,
                &sbom.key,
                assignment.assignment_id(),
                failure(BuildFailureKind::Transient),
            )
            .await;
        let expected = if attempt < 3 {
            EvaluationStatus::Building
        } else {
            EvaluationStatus::Failed
        };
        assert_eq!(
            sbom.status(sbom.evaluation).await,
            expected,
            "after {attempt}: the sbom evaluation"
        );
        sbom.case.check(&format!("step {attempt}")).await;
    }

    sbom.case.assign_sbom_outputs_jobs().await;
    assert!(
        !sbom.case.pending(&sbom.key).await,
        "after 3: no SBOM job queued again"
    );
    assert_eq!(
        sbom.sbom_outputs_dispatches().await,
        3,
        "after 3: three SBOM jobs"
    );

    sbom.case.finish().await;
}

#[tokio::test]
async fn an_sbom_outputs_job_over_its_time_limit_fails_the_evaluation_at_once() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    sbom.case.connect(W1, w_all()).await;

    let assignment = sbom.dispatch(W1).await;
    sbom.case
        .fail(
            W1,
            &sbom.key,
            assignment.assignment_id(),
            failure(BuildFailureKind::Timeout),
        )
        .await;

    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Failed,
        "after 1: the sbom evaluation"
    );
    sbom.case.check("step 1").await;
    sbom.case.finish().await;
}

#[tokio::test]
async fn three_lost_workers_fail_the_evaluation_and_a_new_one_starts_at_zero() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;

    for lost in 1..=3 {
        sbom.case.connect(W1, w_all()).await;
        sbom.dispatch(W1).await;
        sbom.case.disconnect(W1).await;
        let expected = if lost < 3 {
            EvaluationStatus::Building
        } else {
            EvaluationStatus::Failed
        };
        assert_eq!(
            sbom.status(sbom.evaluation).await,
            expected,
            "after {lost} lost workers"
        );
        sbom.case.check(&format!("step {lost}")).await;
    }
    let messages = sbom.case.messages(sbom.evaluation).await;
    assert!(
        matches!(messages.as_slice(), [m] if m.level == MessageLevel::Error
            && m.message.starts_with("Workers lost their connection 3 times while reading the files of ")),
        "{messages:?}"
    );
    sbom.case.assign_sbom_outputs_jobs().await;
    assert!(
        !sbom.case.pending(&sbom.key).await,
        "a failed evaluation queues no job"
    );

    let again = start_with_read_derivations(&sbom.case, sbom.source).await;
    sbom.case.connect(W1, w_all()).await;
    sbom.dispatch(W1).await;
    sbom.case.disconnect(W1).await;
    assert_eq!(
        sbom.status(again).await,
        EvaluationStatus::Building,
        "one lost worker of the new evaluation"
    );
    sbom.case.check("the new evaluation").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn an_sbom_job_that_kills_its_workers_does_not_fail_the_build_beside_it() {
    let (source, other) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let sbom = Sbom::start(source_shape(source).one(other, B, B_OUT), source).await;
    let build = sbom.case.key(B).await;

    for lost in 1..=MAX_JOB_ASSIGN_ATTEMPTS {
        sbom.case.connect(W1, w_all().slots(2)).await;
        sbom.case.admit_startable_moves().await;
        sbom.case.assign_sbom_outputs_jobs().await;
        let mut jobs = Vec::new();
        while let Some(job) = sbom.case.request_job(W1, JobKind::Build).await {
            jobs.push(job.job_id().to_owned());
        }
        jobs.sort();
        if jobs == [build.clone()] {
            break;
        }
        assert_eq!(jobs, [build.clone(), sbom.key.clone()], "worker {lost}");
        sbom.case.report_building(W1, &build).await;
        sbom.case.disconnect(W1).await;
        sbom.case.check(&format!("step {lost}")).await;
    }

    assert_eq!(
        sbom.case
            .attempts(B)
            .await
            .iter()
            .filter_map(|attempt| attempt.reason)
            .collect::<Vec<_>>(),
        vec![AttemptFailureReason::WorkerLost; 3],
        "the build lost only the workers that the SBOM job killed"
    );
    assert_eq!(sbom.status(sbom.evaluation).await, EvaluationStatus::Failed);
    assert_eq!(sbom.status(other).await, EvaluationStatus::Building);
    assert_eq!(sbom.case.sb(B).await.status, BuildStatus::Building);
    sbom.case.check("the build runs alone").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn nine_rejections_and_one_lost_connection_do_not_fail_the_evaluation() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    sbom.case.connect(W1, w_all()).await;

    for _ in 0..9 {
        sbom.dispatch(W1).await;
        sbom.case.reject(W1, &sbom.key).await;
    }
    sbom.dispatch(W1).await;
    sbom.case.disconnect(W1).await;

    assert_eq!(sbom.sbom_outputs_dispatches().await, 10);
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Building
    );
    sbom.case.check("the last step").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn workers_lost_by_a_server_stop_or_a_proxy_do_not_count() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    for reason in [
        ConnectionCloseReason::ServerEnded,
        ConnectionCloseReason::ProxyRemovedWorker,
    ] {
        for _ in 0..MAX_JOB_ASSIGN_ATTEMPTS {
            sbom.case.connect(W1, w_all()).await;
            sbom.dispatch(W1).await;
            sbom.case.disconnect(W1).await;
            sbom.case
                .db
                .execute(&format!(
                    "UPDATE worker_connection SET reason = {} WHERE reason = {}",
                    i16::from(reason),
                    i16::from(ConnectionCloseReason::Disconnected),
                ))
                .await;
        }
        assert_eq!(
            sbom.status(sbom.evaluation).await,
            EvaluationStatus::Building,
            "{reason:?}"
        );
    }
    sbom.case.check("the last step").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn a_stopping_server_closes_connections_as_ended_by_the_server() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    sbom.case.connect(W1, w_all()).await;

    sbom.case.scheduler.db.shutdown.cancel();
    sbom.case.disconnect(W1).await;

    let connections = sbom.case.connections(W1).await;
    assert_eq!(
        connections.iter().map(|row| row.reason).collect::<Vec<_>>(),
        vec![Some(ConnectionCloseReason::ServerEnded)]
    );
    sbom.case.finish().await;
}

#[tokio::test]
async fn push_during_sbom_evaluation_supersedes_nothing() {
    let (source, pushed) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let shape = source_shape(source)
        .task_option(|task| task.concurrency = ConcurrencyPolicy::Auto)
        .evaluation(pushed)
        .same_task_as(source)
        .evaluation_status(EvaluationStatus::Building)
        .startable(B, B_OUT);
    let sbom = Sbom::start(shape, source).await;
    sbom.case
        .db
        .execute(&format!("UPDATE evaluation SET branch = '{BRANCH}'"))
        .await;
    sbom.case
        .db
        .execute(&format!(
            "UPDATE evaluation SET created_at = created_at - interval '1 day' WHERE id = '{}'",
            sbom.evaluation
        ))
        .await;

    sbom.case
        .scheduler
        .abort_superseded_evaluations(pushed)
        .await;

    let evaluation = sbom.case.evaluation(sbom.evaluation).await;
    assert_eq!(
        (evaluation.status, evaluation.abort_reason),
        (EvaluationStatus::Building, None),
        "after 1: the sbom evaluation"
    );
    assert_eq!(
        sbom.status(pushed).await,
        EvaluationStatus::Building,
        "after 1: the pushed evaluation"
    );
    sbom.case.check("step 1").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn a_reference_without_cached_path_gives_a_substitute_job() {
    let source = EvaluationId::now_v7();
    let shape = source_shape(source).references(&[(LIBRARIES[0], "zlib")]);
    let sbom = Sbom::start(shape, source).await;
    sbom.case.connect(W1, w_all()).await;
    sbom.hash_once(W1).await;

    let assignment = sbom.dispatch(W1).await;
    let job = compute_job(&assignment);
    let mut steps = vec![ComputeStep::Build, ComputeStep::Upload];
    steps.extend(hash_and_read_steps());
    assert_eq!(job.steps, steps, "after 1: fetch, hash and read steps");
    assert_eq!(job.build.kind, BuildSpecKind::Substitute);
    assert_eq!(job.build.build_id, assignment.job_id());
    assert_eq!(
        job.build.outputs[0].path,
        format!("/nix/store/{}-zlib", LIBRARIES[0])
    );
    sbom.case.check("step 1").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn a_chain_of_five_paths_that_only_upstream_has_is_complete_after_five_passes() {
    let source = EvaluationId::now_v7();
    let shape = source_shape(source).references(&[(LIBRARIES[0], "library")]);
    let sbom = Sbom::start(shape, source).await;
    sbom.case.connect(W1, w_all()).await;

    for (pass, hash) in LIBRARIES.iter().enumerate() {
        sbom.case.assign_sbom_outputs_jobs().await;
        assert_eq!(
            sbom.status(sbom.evaluation).await,
            EvaluationStatus::Building,
            "in pass {pass}: the sbom evaluation"
        );
        let references = LIBRARIES
            .get(pass + 1)
            .map(|next| format!("{next}-library"))
            .unwrap_or_default();
        let mut fetched = Vec::new();
        while let Some(assignment) = sbom.case.request_job(W1, JobKind::Build).await {
            if compute_job(&assignment).build.kind == BuildSpecKind::Substitute {
                sbom.upload(hash, "library", &references).await;
                fetched.push(assignment.job_id().to_owned());
            }
            sbom.report_results(assignment.job_id(), regular_files())
                .await;
            sbom.complete(W1, &assignment).await;
        }
        assert_eq!(fetched.len(), 1, "in pass {pass}: {fetched:?}");
        assert!(fetched[0].ends_with(hash), "in pass {pass}: {fetched:?}");
    }

    sbom.case.assign_sbom_outputs_jobs().await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Completed
    );
    assert!(sbom.uncached_paths().await.is_empty());
    sbom.case.check("the last pass").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn a_second_output_found_later_does_not_fail_the_evaluation() {
    let source = EvaluationId::now_v7();
    let shape = source_shape(source).unneeded_output(DEV_OUT, "dev");
    let sbom = Sbom::start(shape, source).await;
    sbom.case.connect(W1, w_all()).await;
    let first = sbom.dispatch(W1).await;
    assert_eq!(first.job_id(), sbom.key, "after 1: the first output");

    let dev = sbom
        .case
        .db
        .texts(&format!(
            "SELECT package FROM derivation_output WHERE hash = '{DEV_OUT}'"
        ))
        .await
        .concat();
    sbom.reference_from_output(DEV_OUT, &dev).await;
    sbom.report(regular_files()).await;
    sbom.complete(W1, &first).await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Building,
        "after 2: the sbom evaluation"
    );

    let second = sbom.dispatch(W1).await;
    let (first, second) = (
        sbom_outputs_job_of_key(first.job_id()).expect("the first key"),
        sbom_outputs_job_of_key(second.job_id()).expect("the second key"),
    );
    assert_eq!(second.derivation, first.derivation);
    assert_eq!(second.store_hash, DEV_OUT);
    sbom.case.check("step 2").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn a_path_no_cache_has_is_recorded_and_does_not_block() {
    for kind in [
        BuildFailureKind::InputsUnavailable,
        BuildFailureKind::SubstituteUnavailable,
    ] {
        let source = EvaluationId::now_v7();
        let shape = source_shape(source).references(&[(LIBRARIES[0], "library")]);
        let sbom = Sbom::start(shape, source).await;
        sbom.case.connect(W1, w_all()).await;
        sbom.hash_once(W1).await;

        for attempt in 1..=3 {
            assert!(
                sbom.any_missing_result().await,
                "before {attempt}: {kind:?}"
            );
            assert!(sbom.uncached_paths().await.is_empty());
            let assignment = sbom.dispatch(W1).await;
            sbom.case
                .fail(
                    W1,
                    assignment.job_id(),
                    assignment.assignment_id(),
                    failure(kind),
                )
                .await;
        }

        assert_eq!(sbom.uncached_paths().await, [LIBRARIES[0]], "{kind:?}");
        assert!(!sbom.any_missing_result().await, "after 3: {kind:?}");
        sbom.case.assign_sbom_outputs_jobs().await;
        assert_eq!(
            sbom.status(sbom.evaluation).await,
            EvaluationStatus::Completed,
            "after 3: {kind:?}"
        );
        sbom.case.check("step 3").await;
        sbom.case.finish().await;
    }
}

#[tokio::test]
async fn a_stored_file_removed_between_queue_and_fetch_is_recorded_and_does_not_fail_the_evaluation()
 {
    let source = EvaluationId::now_v7();
    let removed = LIBRARIES[0];
    let shape = source_shape(source)
        .references(&[(removed, "library")])
        .cached_path(removed, "library");
    let sbom = Sbom::start(shape, source).await;
    sbom.case.connect(W1, w_all()).await;

    let mut kinds = Vec::new();
    for _ in 1..=4 {
        let assignment = sbom.dispatch(W1).await;
        if assignment.job_id() == sbom.key {
            sbom.report(regular_files()).await;
            sbom.complete(W1, &assignment).await;
            continue;
        }
        kinds.push(compute_job(&assignment).build.kind);
        sbom.case
            .db
            .execute(&format!("DELETE FROM cached_path WHERE hash = '{removed}'"))
            .await;
        sbom.case
            .fail(
                W1,
                assignment.job_id(),
                assignment.assignment_id(),
                failure(BuildFailureKind::InputsUnavailable),
            )
            .await;
    }

    assert_eq!(
        kinds,
        [
            BuildSpecKind::Download,
            BuildSpecKind::Substitute,
            BuildSpecKind::Substitute
        ]
    );
    assert_eq!(sbom.uncached_paths().await, [removed]);
    sbom.case.assign_sbom_outputs_jobs().await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Completed
    );

    sbom.case.finish().await;
}

#[tokio::test]
async fn build_reports_of_an_sbom_job_are_ignored_without_a_warning() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    sbom.case.connect(W1, w_all()).await;
    let assignment = sbom.dispatch(W1).await;

    let events = TestLogEventRecorder::default();
    {
        let _recording = tracing::subscriber::set_default(events.clone());
        let scheduler = &sbom.case.scheduler;
        scheduler
            .handle_build_status_update(assignment.job_id(), W1)
            .await;
        scheduler
            .handle_build_output(W1, assignment.job_id(), Vec::new(), None, true, false)
            .await
            .expect("the report is ignored");
    }

    for warning in [
        "invalid derivation_build in Building update",
        "Ignoring a second report for a dispatch, or build output when this worker has no active dispatch.",
    ] {
        assert_eq!(events.count(tracing::Level::WARN, warning), 0, "{warning}");
    }

    sbom.case.finish().await;
}

async fn first_store_path_of_the_library(sbom: &Sbom, library: &str) -> Assignment {
    loop {
        let assignment = sbom.dispatch(W1).await;
        if assignment.job_id().ends_with(library) {
            return assignment;
        }
        sbom.report_results(assignment.job_id(), regular_files())
            .await;
        sbom.complete(W1, &assignment).await;
    }
}

#[tokio::test]
async fn a_package_with_a_smaller_id_that_is_found_during_the_job_does_not_fail_the_evaluation() {
    let source = EvaluationId::now_v7();
    let script = LIBRARIES[0];
    let shape = source_shape(source)
        .references(&[(B_OUT, "b")])
        .derivation(B)
        .job()
        .output(B_OUT)
        .build_status(BuildStatus::Completed)
        .cached_output(B)
        .references(&[(script, "script")])
        .cached_path(script, "script");
    let sbom = Sbom::start(shape, source).await;
    sbom.case.connect(W1, w_all()).await;
    let assignment = first_store_path_of_the_library(&sbom, script).await;
    let b = sbom.case.db.find_derivation(B).await.expect("b").id;
    let key = sbom_outputs_job_of_key(assignment.job_id()).expect("an SBOM job key");
    assert_eq!(key.derivation, b, "after 1: only b names the script");

    sbom.reference_from_output(script, "script").await;
    sbom.report_results(assignment.job_id(), regular_files())
        .await;
    sbom.complete(W1, &assignment).await;

    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Building,
        "after 2: the sbom evaluation"
    );
    assert!(!sbom.any_missing_result().await, "after 2: every result");
    sbom.case.assign_sbom_outputs_jobs().await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Completed,
        "after 3: the sbom evaluation"
    );

    sbom.case.finish().await;
}

#[tokio::test]
async fn a_stored_copy_removed_during_the_job_is_fetched_again_within_the_attempt_limit() {
    let source = EvaluationId::now_v7();
    let removed = LIBRARIES[0];
    let shape = source_shape(source)
        .references(&[(removed, "library")])
        .cached_path(removed, "library");
    let sbom = Sbom::start(shape, source).await;
    sbom.case.connect(W1, w_all()).await;

    let mut kinds = Vec::new();
    for attempt in 1..=3 {
        let assignment = first_store_path_of_the_library(&sbom, removed).await;
        kinds.push(compute_job(&assignment).build.kind);
        sbom.case
            .db
            .execute(&format!("DELETE FROM cached_path WHERE hash = '{removed}'"))
            .await;
        sbom.complete(W1, &assignment).await;
        assert_eq!(
            sbom.status(sbom.evaluation).await,
            EvaluationStatus::Building,
            "after {attempt}: the sbom evaluation"
        );
    }

    assert_eq!(
        kinds,
        [
            BuildSpecKind::Download,
            BuildSpecKind::Substitute,
            BuildSpecKind::Substitute
        ]
    );
    assert_eq!(sbom.uncached_paths().await, [removed]);
    sbom.case.assign_sbom_outputs_jobs().await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Completed
    );

    sbom.case.finish().await;
}

#[tokio::test]
async fn a_stored_copy_replaced_during_the_job_is_read_again() {
    let source = EvaluationId::now_v7();
    let replaced = LIBRARIES[0];
    let shape = source_shape(source)
        .references(&[(replaced, "library")])
        .cached_path(replaced, "library");
    let sbom = Sbom::start(shape, source).await;
    sbom.case.connect(W1, w_all()).await;

    let assignment = first_store_path_of_the_library(&sbom, replaced).await;
    sbom.case
        .db
        .execute(&format!(
            "DELETE FROM cached_path WHERE hash = '{replaced}'"
        ))
        .await;
    sbom.upload(replaced, "library", "").await;
    sbom.complete(W1, &assignment).await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Building,
        "after 1: the sbom evaluation"
    );

    while sbom.any_missing_result().await {
        let assignment = sbom.dispatch(W1).await;
        sbom.report_results(assignment.job_id(), regular_files())
            .await;
        sbom.complete(W1, &assignment).await;
    }
    sbom.case.assign_sbom_outputs_jobs().await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Completed,
        "after 2: the sbom evaluation"
    );

    sbom.case.finish().await;
}

async fn first_evaluation_with_unread_drv_and_second_evaluation() -> (Sbom, String) {
    let (source, second_source) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let shape = source_shape(source)
        .evaluation(second_source)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(B)
        .job()
        .entry_point("b")
        .output(B_OUT)
        .build_status(BuildStatus::Completed)
        .cached_output(B);
    let sbom = Sbom::start(shape, source).await;
    let second = start_with_read_derivations(&sbom.case, second_source).await;
    let (a, b) = (
        sbom.case.db.find_derivation(A).await.expect("a").id,
        sbom.case.db.find_derivation(B).await.expect("b").id,
    );
    sbom.case
        .db
        .execute(&format!(
            "DELETE FROM derivation_read_state WHERE derivation = '{a}'"
        ))
        .await;
    (sbom, sbom_outputs_job_key(second, b, B_OUT))
}

#[tokio::test]
async fn a_storage_error_of_one_evaluation_does_not_delay_the_others() {
    let (sbom, second_key) = first_evaluation_with_unread_drv_and_second_evaluation().await;
    let key = sbom
        .case
        .db
        .texts(&format!(
            "SELECT cp.nar_object_storage_key FROM cached_path cp JOIN derivation d ON d.hash = cp.hash \
             JOIN derivation_output o ON o.derivation = d.id WHERE o.hash = '{A_OUT}'"
        ))
        .await
        .concat();
    let store = &sbom.case.ctx.storage.nar_storage;
    let directory = store
        .local_base()
        .expect("the test store is local")
        .join("nars")
        .join(&key[..2])
        .join(format!("{}.nar.zst", &key[2..]));
    std::fs::create_dir_all(&directory).expect("a directory replaces the stored NAR");

    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        sbom.case.assign_sbom_outputs_jobs(),
    )
    .await
    .expect("the pass does not wait for the storage");

    assert!(sbom.case.pending(&second_key).await);
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Building
    );
    sbom.case.finish().await;
}

#[tokio::test]
async fn an_evaluation_that_waits_does_not_delay_the_others() {
    let (sbom, second_key) = first_evaluation_with_unread_drv_and_second_evaluation().await;
    let connection = sbom.case.db.connection();
    let blocking = connection.begin().await.expect("a transaction");
    blocking
        .execute_unprepared(&format!(
            "SELECT 1 FROM derivation d JOIN derivation_output o ON o.derivation = d.id \
             WHERE o.hash = '{A_OUT}' FOR UPDATE OF d"
        ))
        .await
        .expect("the derivation row is locked");

    let second_is_queued = async {
        while !sbom.case.pending(&second_key).await {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        () = sbom.case.assign_sbom_outputs_jobs() => panic!("the first evaluation waits for the lock"),
        queued = tokio::time::timeout(std::time::Duration::from_secs(20), second_is_queued) => {
            queued.expect("the second evaluation gets its job");
        }
    }

    blocking.rollback().await.expect("the lock is released");
    sbom.case.finish().await;
}

fn description_step() -> FlakeStep {
    FlakeStep::EvaluateDependencyDescriptions(DependencyDescriptionQuery {
        attribute_paths: vec!["a".to_owned()],
        packages: vec![NixpkgsPackageQuery {
            system: X86.to_owned(),
            names: vec!["hello".to_owned()],
        }],
    })
}

fn queued_shape(source: EvaluationId, flake_source: Option<&str>) -> Shape {
    source_shape(source)
        .pname("hello")
        .evaluation_option(|e| {
            e.repository = REPOSITORY.into();
            e.flake_source = flake_source.map(str::to_owned);
        })
        .into_cache(CacheId::now_v7())
}

async fn start_queued(shape: Shape, source: EvaluationId) -> Sbom {
    let case = SchedulerCase::start(shape).await;
    let evaluation = start_queued_evaluation(&case, source).await;
    let derivation = case.db.find_derivation(A).await.expect("derivation a").id;
    Sbom {
        case,
        source,
        evaluation,
        key: sbom_outputs_job_key(evaluation, derivation, A_OUT),
    }
}

async fn pending_flake_steps(case: &SchedulerCase, evaluation: EvaluationId) -> Vec<FlakeStep> {
    case.pending_flake_job(&eval_key(evaluation))
        .await
        .expect("a pending job")
        .steps
}

async fn read_descriptions(sbom: &Sbom, worker: &str) {
    let key = eval_key(sbom.evaluation);
    let assignment = sbom.case.evalrun(worker, sbom.evaluation).await;
    sbom.case
        .advance_evaluation(worker, &key, EvaluationStatus::EvaluatingFlake)
        .await;
    sbom.case
        .complete(worker, &key, assignment, Vec::new(), 1)
        .await;
}

#[tokio::test]
async fn an_sbom_evaluation_reads_descriptions_first() {
    let flake_source = format!("/nix/store/{DEV_OUT}-source");
    for (step, flake_source, stored) in [
        ("a stored source", Some(flake_source.as_str()), true),
        ("a removed source", Some(flake_source.as_str()), false),
        ("no source", None, false),
    ] {
        let source = EvaluationId::now_v7();
        let mut shape = queued_shape(source, flake_source);
        if stored {
            shape = shape.cached_path(DEV_OUT, "source");
        }
        let sbom = start_queued(shape, source).await;
        sbom.case.connect(W1, w_all()).await;

        sbom.case.assign_queued_evals().await;

        let job = sbom
            .case
            .pending_flake_job(&eval_key(sbom.evaluation))
            .await
            .expect("a pending job");
        match stored {
            true => {
                assert_eq!(job.steps, vec![description_step()], "{step}");
                assert!(
                    matches!(&job.source, FlakeSource::Cached { store_path, .. }
                        if Some(store_path.as_str()) == flake_source),
                    "{step}: {:?}",
                    job.source
                );
            }
            false => {
                assert_eq!(
                    job.steps,
                    vec![FlakeStep::FetchFlake, description_step()],
                    "{step}"
                );
                assert!(
                    matches!(&job.source, FlakeSource::Repository { url, .. } if url == REPOSITORY),
                    "{step}: {:?}",
                    job.source
                );
            }
        }
        sbom.case.check(step).await;
        sbom.case.finish().await;
    }
}

#[tokio::test]
async fn a_fetch_only_worker_leaves_the_descriptions_to_a_second_job() {
    let source = EvaluationId::now_v7();
    let sbom = start_queued(queued_shape(source, None), source).await;
    sbom.case.connect(W1, w_network()).await;
    sbom.case.connect(W2, w_eval()).await;
    let key = eval_key(sbom.evaluation);

    let fetch = sbom.case.evalrun(W1, sbom.evaluation).await;
    sbom.case
        .advance_evaluation(W1, &key, EvaluationStatus::Fetching)
        .await;
    sbom.case
        .report_flake_source(W1, &key, &format!("/nix/store/{DEV_OUT}-source"))
        .await;
    sbom.case.complete(W1, &key, fetch, Vec::new(), 1).await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Queued,
        "after 1: the fetch is done"
    );

    sbom.case.assign_queued_evals().await;
    let job = sbom.case.pending_flake_job(&key).await.expect("a job");
    assert_eq!(job.steps, vec![description_step()], "after 2: the steps");
    sbom.case.check("step 2").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn no_compute_job_starts_before_the_descriptions_arrived() {
    let source = EvaluationId::now_v7();
    let sbom = start_queued(queued_shape(source, None), source).await;
    sbom.case.connect(W1, w_all()).await;
    let key = eval_key(sbom.evaluation);

    sbom.case.assign_sbom_outputs_jobs().await;
    assert!(!sbom.case.pending(&sbom.key).await, "after 1: queued");

    let assignment = sbom.case.evalrun(W1, sbom.evaluation).await;
    sbom.case
        .advance_evaluation(W1, &key, EvaluationStatus::EvaluatingFlake)
        .await;
    sbom.case.assign_sbom_outputs_jobs().await;
    assert!(!sbom.case.pending(&sbom.key).await, "after 2: evaluating");
    sbom.case.check("step 2").await;

    sbom.case
        .complete(W1, &key, assignment, Vec::new(), 1)
        .await;
    sbom.case.assign_sbom_outputs_jobs().await;
    assert!(sbom.case.pending(&sbom.key).await, "after 3: building");
    sbom.case.check("step 3").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn after_the_flake_job_the_evaluation_is_building_and_then_completed() {
    let source = EvaluationId::now_v7();
    let sbom = start_queued(queued_shape(source, None), source).await;
    sbom.case.connect(W1, w_all()).await;

    read_descriptions(&sbom, W1).await;
    let building = sbom.case.evaluation(sbom.evaluation).await;
    assert_eq!(
        (building.status, building.building_started_at.is_some()),
        (EvaluationStatus::Building, true),
        "after 1: the sbom evaluation"
    );
    assert_eq!(
        sbom.case
            .count("SELECT count(*) FROM evaluation_message")
            .await,
        0,
        "after 1: no message about unmatched packages"
    );
    assert_eq!(
        sbom.case.count("SELECT count(*) FROM exec_job").await,
        0,
        "after 1: no exec job"
    );
    sbom.case.check("step 1").await;

    sbom.hash_once(W1).await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Completed,
        "after 2: the sbom evaluation"
    );
    sbom.case.check("step 2").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn a_finished_sbom_evaluation_aborts_no_older_evaluation() {
    let (source, older) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let shape = queued_shape(source, None)
        .task_option(|task| task.concurrency = ConcurrencyPolicy::Auto)
        .branch(BRANCH)
        .evaluation(older)
        .same_task_as(source)
        .branch(BRANCH)
        .evaluation_status(EvaluationStatus::Building)
        .startable(B, B_OUT);
    let sbom = start_queued(shape, source).await;
    sbom.case.connect(W1, w_all()).await;

    read_descriptions(&sbom, W1).await;

    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Building
    );
    assert_eq!(
        sbom.status(older).await,
        EvaluationStatus::Building,
        "the older evaluation"
    );
    sbom.case.check("step 1").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn an_sbom_evaluation_is_never_split_over_a_cluster() {
    let (source, build) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let shape = queued_shape(source, None)
        .task_option(|task| task.multi_node_evaluation = true)
        .evaluation(build)
        .same_task_as(source)
        .evaluation_status(EvaluationStatus::Queued);
    let sbom = start_queued(shape, source).await;
    sbom.case
        .db
        .execute(&format!(
            "INSERT INTO eval_set_cost (id, task, path, startup_ms, peak_rss_mb, max_peak_rss_mb, samples, updated_at) \
             SELECT uuidv7(), task, ARRAY['packages'], 3000, 1024, 1024, 5, now() FROM evaluation WHERE id = '{build}'; \
             INSERT INTO eval_subtree_cost (id, task, path, attrs, ms_per_attr, samples, updated_at) \
             SELECT uuidv7(), task, ARRAY['packages', name::text], 1, 1000, 5, now() \
             FROM evaluation, generate_series(1, 400) name WHERE id = '{build}'; \
             INSERT INTO eval_task_cost \
                 (task, worker_count, recent_eval_ms, evaluations_since_chosen) \
             SELECT task, 1, ARRAY[400000]::float8[], 0 FROM evaluation WHERE id = '{build}'"
        ))
        .await;
    for worker in [W1, W2] {
        sbom.case.connect(worker, w_eval()).await;
        sbom.case.job_limit(worker, JobKind::Flake, 1).await;
    }

    let decide = async |evaluation: EvaluationId| {
        let evaluation = sbom.case.evaluation(evaluation).await;
        sbom.case
            .scheduler
            .decide_split(&evaluation)
            .await
            .expect("a decision")
    };
    assert_eq!(decide(sbom.evaluation).await, None, "the sbom evaluation");
    assert!(
        decide(build).await.is_some(),
        "the build with the same costs"
    );

    sbom.case.finish().await;
}

#[tokio::test]
async fn a_worker_lost_while_reading_descriptions_puts_the_evaluation_back_in_the_queue() {
    let source = EvaluationId::now_v7();
    let sbom = start_queued(queued_shape(source, None), source).await;
    let key = eval_key(sbom.evaluation);
    sbom.case.evalrun(W1, sbom.evaluation).await;
    sbom.case
        .advance_evaluation(W1, &key, EvaluationStatus::EvaluatingFlake)
        .await;

    sbom.case.disconnect(W1).await;
    sbom.case.refresh_waiting_state().await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Waiting,
        "after 1: no worker"
    );
    sbom.case.check("step 1").await;

    sbom.case.connect(W2, w_all()).await;
    sbom.case.refresh_waiting_state().await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Queued,
        "after 2: a new worker"
    );
    sbom.case.check("step 2").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn full_caches_put_a_queued_sbom_evaluation_on_hold_until_there_is_space() {
    let source = EvaluationId::now_v7();
    let sbom = start_queued(queued_shape(source, None).full(), source).await;
    sbom.case.connect(W1, w_all()).await;

    sbom.case.assign_queued_evals().await;
    sbom.case.refresh_waiting_state().await;
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Waiting,
        "after 1: full"
    );
    sbom.case.check("step 1").await;

    sbom.case
        .db
        .execute("UPDATE cache SET max_storage_gb = 1000")
        .await;
    gradient_ci::unpark_storage_full_all(&sbom.case.db.connection(), 0)
        .await
        .expect("the evaluations go on");
    assert_eq!(
        sbom.status(sbom.evaluation).await,
        EvaluationStatus::Queued,
        "after 2: space"
    );
    sbom.case.check("step 2").await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn an_sbom_evaluation_in_building_is_still_left_alone_by_the_waiting_refresh() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;

    sbom.case.refresh_waiting_state().await;
    let evaluation = sbom.case.evaluation(sbom.evaluation).await;
    assert_eq!(
        (evaluation.status, evaluation.waiting_reason),
        (EvaluationStatus::Building, None),
        "without a worker"
    );
    sbom.case.check("step 1").await;

    sbom.case.finish().await;
}

fn queued_shape_with_sources(sources: &[EvaluationId], build: EvaluationId) -> Shape {
    let mut shape = queued_shape(sources[0], None);
    for &source in &sources[1..] {
        shape = shape
            .evaluation(source)
            .same_task_as(sources[0])
            .evaluation_status(EvaluationStatus::Completed)
            .evaluation_option(|e| e.repository = REPOSITORY.into())
            .derivation(A)
            .job()
            .entry_point("a");
    }
    shape
        .evaluation(build)
        .same_task_as(sources[0])
        .evaluation_status(EvaluationStatus::Completed)
        .evaluation_option(|e| e.repository = REPOSITORY.into())
}

async fn make_descriptions_unreadable(case: &SchedulerCase, sources: &[EvaluationId]) {
    case.db
        .execute("ALTER TABLE entry_point ALTER COLUMN eval DROP NOT NULL")
        .await;
    for source in sources {
        case.db
            .execute(&format!(
                "UPDATE entry_point SET eval = NULL WHERE evaluation = '{source}'"
            ))
            .await;
    }
}

async fn queue_build(case: &SchedulerCase, build: EvaluationId) {
    case.db
        .execute(&format!(
            "UPDATE evaluation SET status = {queued}, updated_at = '{now}' WHERE id = '{build}'",
            queued = i32::from(EvaluationStatus::Queued),
            now = gradient_types::now(),
        ))
        .await;
}

#[tokio::test]
async fn an_sbom_evaluation_with_a_failing_query_delays_no_other_evaluation() {
    let sources = [EvaluationId::now_v7(), EvaluationId::now_v7()];
    let build = EvaluationId::now_v7();
    let case = SchedulerCase::start(queued_shape_with_sources(&sources, build)).await;
    let failing = start_queued_evaluation(&case, sources[0]).await;
    let working = start_queued_evaluation(&case, sources[1]).await;
    make_descriptions_unreadable(&case, &sources[..1]).await;
    queue_build(&case, build).await;
    case.connect(W1, w_all()).await;

    case.assign_queued_evals().await;

    assert!(case.pending(&eval_key(build)).await, "the build");
    assert!(
        case.pending(&eval_key(working)).await,
        "the other sbom evaluation"
    );
    assert!(
        !case.pending(&eval_key(failing)).await,
        "no job without the packages to read"
    );
    assert_eq!(
        case.evaluation(failing).await.status,
        EvaluationStatus::Queued,
        "a later pass tries it again"
    );
    case.check("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn every_queued_sbom_evaluation_gets_its_turn_and_a_new_build_waits_for_few_of_them() {
    let sources: Vec<EvaluationId> = (0..14).map(|_| EvaluationId::now_v7()).collect();
    let (failing_sources, working_sources) = sources.split_at(9);
    let build = EvaluationId::now_v7();
    let case = SchedulerCase::start(queued_shape_with_sources(&sources, build)).await;
    for &source in failing_sources {
        start_queued_evaluation(&case, source).await;
    }
    let mut working = Vec::new();
    for &source in working_sources {
        working.push(eval_key(start_queued_evaluation(&case, source).await));
    }
    make_descriptions_unreadable(&case, failing_sources).await;
    case.db
        .execute("UPDATE evaluation SET updated_at = updated_at - interval '1 hour'")
        .await;
    case.connect(W1, w_all()).await;

    let mut is_build_queued = false;
    let mut started = Vec::new();
    let mut started_before_the_build = None;
    for _ in 0..20 {
        case.assign_queued_evals().await;
        let mut pending = 0;
        for key in &working {
            pending += usize::from(case.pending(key).await);
        }
        assert!(pending <= 2, "{pending} sbom evaluations wait for a worker");
        if pending == 0 {
            continue;
        }
        if !is_build_queued {
            is_build_queued = true;
            queue_build(&case, build).await;
            case.assign_queued_evals().await;
        }
        let assignment = case
            .request_job(W1, JobKind::Flake)
            .await
            .expect("a flake job");
        if assignment.job_id() == eval_key(build) {
            started_before_the_build = Some(started.len());
        } else {
            started.push(assignment.job_id().to_owned());
        }
    }

    started.sort();
    working.sort();
    assert_eq!(started, working, "all sbom evaluations that can start");
    assert!(
        started_before_the_build.is_some_and(|before| before <= 2),
        "sbom evaluations before the build: {started_before_the_build:?}"
    );
    case.finish().await;
}

async fn delay_sbom_package_queries(case: &SchedulerCase, evaluations: &[EvaluationId]) {
    let delayed: Vec<String> = evaluations.iter().map(|id| format!("'{id}'")).collect();
    case.db
        .execute("ALTER TABLE sbom_evaluation_entry_point RENAME TO all_sbom_entry_points")
        .await;
    case.db
        .execute(&format!(
            "CREATE VIEW sbom_evaluation_entry_point AS SELECT * FROM all_sbom_entry_points \
             WHERE evaluation NOT IN ({}) OR pg_sleep(600) IS NOT NULL",
            delayed.join(", ")
        ))
        .await;
}

async fn cancel_sleeping_test_queries(case: &SchedulerCase) {
    case.db
        .execute(
            "SELECT pg_cancel_backend(pid) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event = 'PgSleep'",
        )
        .await;
}

#[tokio::test]
async fn queries_that_never_end_hold_back_no_other_sbom_evaluation() {
    let sources: Vec<EvaluationId> = (0..5).map(|_| EvaluationId::now_v7()).collect();
    let build = EvaluationId::now_v7();
    let (first_project, second_project) = sources.split_at(3);
    let shape = queued_shape_with_sources(first_project, build)
        .evaluation(second_project[0])
        .evaluation_status(EvaluationStatus::Completed)
        .evaluation_option(|e| e.repository = REPOSITORY.into())
        .derivation(A)
        .job()
        .entry_point("a")
        .evaluation(second_project[1])
        .same_task_as(second_project[0])
        .evaluation_status(EvaluationStatus::Completed)
        .evaluation_option(|e| e.repository = REPOSITORY.into())
        .derivation(A)
        .job()
        .entry_point("a");
    let case = SchedulerCase::start(shape).await;
    let mut evaluations = Vec::new();
    for &source in &sources {
        evaluations.push(start_queued_evaluation(&case, source).await);
    }
    delay_sbom_package_queries(&case, &[evaluations[0], evaluations[1], evaluations[3]]).await;

    for (pass, evaluation) in [(1, evaluations[4]), (2, evaluations[2])] {
        let stopped_by_its_budget =
            tokio::time::timeout(Duration::from_secs(5), case.assign_queued_evals()).await;
        assert!(stopped_by_its_budget.is_err(), "pass {pass} never ends");
        assert!(
            case.pending(&eval_key(evaluation)).await,
            "after pass {pass}"
        );
    }

    cancel_sleeping_test_queries(&case).await;
    case.finish().await;
}

#[tokio::test]
async fn a_flake_job_of_an_sbom_evaluation_stays_pending_until_the_evaluation_leaves_the_queue() {
    let source = EvaluationId::now_v7();
    let sbom = start_queued(queued_shape(source, None), source).await;
    let key = eval_key(sbom.evaluation);
    sbom.case.assign_queued_evals().await;
    assert!(sbom.case.pending(&key).await, "after 1: queued");

    crate::loops::assign_queued_evals(&sbom.case.scheduler)
        .await
        .expect("the pass for the other evaluations runs");
    assert!(sbom.case.pending(&key).await, "after 2: still queued");

    sbom.case
        .db
        .execute(&format!(
            "UPDATE evaluation SET status = {}, finished_at = now() WHERE id = '{}'",
            i32::from(EvaluationStatus::Aborted),
            sbom.evaluation
        ))
        .await;
    sbom.case.assign_queued_evals().await;
    assert!(!sbom.case.pending(&key).await, "after 3: aborted");

    sbom.case.finish().await;
}

async fn send_package_description(case: &SchedulerCase, worker: &str, key: &str) -> bool {
    let description = DerivationMetaReport {
        drv_path: format!("/nix/store/{A}"),
        homepage: Some("https://example.org/hello".to_owned()),
        ..Default::default()
    };
    case.scheduler
        .persist_derivation_meta_reports(worker, key, &[description])
        .await
        .is_ok()
}

async fn stored_homepages(case: &SchedulerCase) -> Vec<String> {
    case.db
        .texts("SELECT homepage FROM project_derivation_meta")
        .await
}

#[tokio::test]
async fn package_descriptions_count_only_from_the_worker_that_has_the_job() {
    let source = EvaluationId::now_v7();
    let sbom = start_queued(queued_shape(source, None), source).await;
    let key = eval_key(sbom.evaluation);
    sbom.case.connect(W2, w_all()).await;
    let assignment = sbom.case.evalrun(W1, sbom.evaluation).await;

    assert!(send_package_description(&sbom.case, W2, &key).await);
    assert!(stored_homepages(&sbom.case).await.is_empty(), "after 1");

    sbom.case.stop_core().await;
    assert!(send_package_description(&sbom.case, W1, &key).await);
    assert_eq!(
        stored_homepages(&sbom.case).await,
        ["https://example.org/hello"],
        "after 2: the core restarts"
    );
    sbom.case.start_core().await;
    sbom.case.reattach(W1, &[(&key, assignment)]).await;

    sbom.case.finish().await;
}

#[tokio::test]
async fn descriptions_not_saved_after_core_restart_and_database_error_are_saved_when_sent_again() {
    let source = EvaluationId::now_v7();
    let sbom = start_queued(queued_shape(source, None), source).await;
    let key = eval_key(sbom.evaluation);
    let assignment = sbom.case.evalrun(W1, sbom.evaluation).await;
    sbom.case
        .advance_evaluation(W1, &key, EvaluationStatus::EvaluatingFlake)
        .await;

    sbom.case.stop_core().await;
    sbom.case
        .db
        .execute("ALTER TABLE dispatched_job RENAME TO hidden_dispatched_job")
        .await;
    assert!(!send_package_description(&sbom.case, W1, &key).await);
    sbom.case
        .db
        .execute("ALTER TABLE hidden_dispatched_job RENAME TO dispatched_job")
        .await;
    sbom.case.start_core().await;
    sbom.case.reattach(W1, &[(&key, assignment)]).await;

    assert!(send_package_description(&sbom.case, W1, &key).await);

    assert_eq!(
        stored_homepages(&sbom.case).await,
        ["https://example.org/hello"]
    );
    sbom.case.finish().await;
}
