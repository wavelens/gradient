/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::evaluations::build_output_hash_pipeline::insert_reported_hashes;
use gradient_db::evaluations::sbom::start_sbom_evaluation;
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{DerivationId, EvaluationId};
use gradient_fixtures::shape::{Shape, shape};
use gradient_types::triggers::ConcurrencyPolicy;
use gradient_wire::JOB_COMPUTE_SINCE;
use gradient_wire::types::{
    BuildFailureKind, BuildSpecKind, ComputeStep, FileHash, HashAlgorithm, HashValue, Job, JobKind,
    OutputPathHashes,
};

use super::{A, A_OUT, B, B_OUT, CaseShapes, SchedulerCase, failure, w_all};
use crate::jobs::{Assignment, sbom_outputs_job_key};

const W1: &str = "w1";
const W2: &str = "w2";
const BRANCH: &str = "refs/heads/main";

fn source_shape(source: EvaluationId) -> Shape {
    shape()
        .evaluation(source)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(A)
        .inputs_recorded()
        .probed()
        .drv_cached()
        .job()
        .output(A_OUT)
        .build_status(BuildStatus::Completed)
        .cached_output(A)
}

struct Sbom {
    case: SchedulerCase,
    source: EvaluationId,
    evaluation: EvaluationId,
    derivation: DerivationId,
    key: String,
}

impl Sbom {
    async fn start(shape: Shape, source: EvaluationId) -> Self {
        let case = SchedulerCase::start(shape).await;
        let evaluation = start_sbom_evaluation(&case.db.connection(), source)
            .await
            .expect("the sbom evaluation starts");
        let derivation = case.db.find_derivation(A).await.expect("derivation a").id;
        Self {
            case,
            source,
            evaluation,
            derivation,
            key: sbom_outputs_job_key(evaluation, derivation),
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
        let all = HashAlgorithm::ALL.to_vec();
        let paths = self
            .case
            .db
            .texts(&format!(
                "SELECT '/nix/store/' || hash || '-' || package || ' ' || nar_hash \
                 FROM cached_path WHERE hash = '{A_OUT}'"
            ))
            .await;
        let reports: Vec<OutputPathHashes> = paths
            .iter()
            .map(|row| {
                let (store_path, nar_hash) = row.split_once(' ').expect("path and nar hash");
                OutputPathHashes {
                    store_path: store_path.to_owned(),
                    nar_hash: nar_hash.to_owned(),
                    nar: hashes(&all),
                    files: files.clone(),
                    complete_file_algorithms: all.clone(),
                    skipped_non_utf8_files: 0,
                }
            })
            .collect();
        insert_reported_hashes(
            &self.case.db.connection(),
            self.evaluation,
            self.derivation,
            &reports,
        )
        .await
        .expect("the hashes are stored");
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
    let Job::Compute(job) = &assignment.job else {
        panic!("after 1: a compute job, got {:?}", assignment.job);
    };
    let all = HashAlgorithm::ALL.to_vec();
    assert_eq!(
        job.steps,
        vec![
            ComputeStep::HashNarOutputs(all.clone()),
            ComputeStep::HashOutputFiles(all)
        ],
        "after 1: only hash steps"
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

    let second = start_sbom_evaluation(&sbom.case.db.connection(), source)
        .await
        .expect("the second sbom evaluation starts");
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
async fn completed_job_with_missing_hashes_fails_evaluation() {
    let source = EvaluationId::now_v7();
    let sbom = Sbom::start(source_shape(source), source).await;
    sbom.case.connect(W1, w_all()).await;

    let assignment = sbom.dispatch(W1).await;
    sbom.case
        .complete(W1, &sbom.key, assignment.assignment_id(), Vec::new(), 1)
        .await;
    sbom.case.assign_sbom_outputs_jobs().await;

    let evaluation = sbom.case.evaluation(sbom.evaluation).await;
    assert_eq!(
        evaluation.status,
        EvaluationStatus::Failed,
        "after 1: the sbom evaluation"
    );
    assert!(
        !sbom.case.pending(&sbom.key).await,
        "after 1: no SBOM job queued again"
    );
    assert_eq!(
        sbom.sbom_outputs_dispatches().await,
        1,
        "after 1: one SBOM job"
    );
    sbom.case.check("step 1").await;

    sbom.case.finish().await;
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
