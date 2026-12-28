/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::evaluations::sbom::start_sbom_evaluation;
use gradient_entity::evaluation::{self, EvaluationStatus};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::shape;
use gradient_graph::testing;
use gradient_scheduler::jobs::sbom_outputs_job_key;
use gradient_types::ids::{CacheId, EvaluationId};
use gradient_wire::types::{
    FileHash, HashAlgorithm, HashValue, Job, JobKind, JobUpdateKind, OutputPathHashes, StepResult,
};

use super::stored_paths::{
    eventually, start_worker_session_with_capabilities_for_test_database,
    stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database,
};

const A: &str = "d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0-a.drv";
const A_OUT: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";

fn hashes() -> Vec<HashValue> {
    HashAlgorithm::ALL
        .iter()
        .map(|algorithm| HashValue {
            algorithm: *algorithm,
            hex: "00".to_owned(),
        })
        .collect()
}

fn report(store_path: &str) -> OutputPathHashes {
    OutputPathHashes {
        store_path: store_path.to_owned(),
        nar_hash: "sha256:def".to_owned(),
        nar: Vec::new(),
        files: Vec::new(),
        complete_file_algorithms: Vec::new(),
        skipped_non_utf8_files: 0,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn hashes_reported_before_job_completed_complete_the_sbom_evaluation() {
    let source = EvaluationId::now_v7();
    let (secret, _) = testing::secret_file();
    let secret_path = secret.path().to_string_lossy().into_owned();
    let db = shape()
        .evaluation(source)
        .evaluation_status(EvaluationStatus::Completed)
        .into_cache(CacheId::now_v7())
        .derivation(A)
        .output(A_OUT)
        .job()
        .cached_output(A)
        .worker_registration("w1")
        .into_database()
        .await;
    let sbom = start_sbom_evaluation(&db.connection(), source)
        .await
        .expect("the sbom evaluation starts");
    let key = sbom_outputs_job_key(sbom, db.id_of(A).await);
    let mut setup =
        start_worker_session_with_capabilities_for_test_database(db, &[source], secret_path).await;

    let sbom_outputs_job = setup
        .worker
        .claim(JobKind::Build, |c| c.job_id == key)
        .await;
    let Job::Compute(job) = &sbom_outputs_job.job else {
        panic!("a compute job, got {:?}", sbom_outputs_job.job);
    };
    let store_path = job.build.outputs[0].path.clone();
    let nar = OutputPathHashes {
        nar: hashes(),
        ..report(&store_path)
    };
    let files = OutputPathHashes {
        files: vec![FileHash {
            path: "bin/a".to_owned(),
            hashes: hashes(),
        }],
        complete_file_algorithms: HashAlgorithm::ALL.to_vec(),
        ..report(&store_path)
    };
    for outputs in [vec![nar], vec![files]] {
        setup
            .worker
            .update(
                &sbom_outputs_job,
                JobUpdateKind::StepResult(StepResult::OutputHashes(outputs)),
            )
            .await;
    }
    setup.worker.complete(&sbom_outputs_job).await;

    let finished = async |db: &TestDatabase| {
        db.find::<evaluation::Entity>(sbom)
            .await
            .is_some_and(|row| !EvaluationStatus::ACTIVE.contains(&row.status))
    };
    eventually(&setup.db, finished).await;
    let status = setup
        .db
        .find::<evaluation::Entity>(sbom)
        .await
        .expect("the sbom evaluation")
        .status;
    assert_eq!(status, EvaluationStatus::Completed);
    stop_sessions_actor_wait_for_server_shutdown_and_drop_test_database(setup).await;
}
