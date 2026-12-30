/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::mpsc;

use gradient_sbom::{LockFileParser as _, LockFileReadError};

use super::*;
use crate::{LimitedWasmLockParser, compile_program};

const NO_TEST_WAITS_LONGER: Duration = Duration::from_secs(3600);

const ENDLESS_PARSE: &str = r#"(module
    (memory (export "memory") 1)
    (func (export "alloc") (param i32) (result i32) (i32.const 0))
    (func (export "parse") (param i32 i32 i32 i32) (result i64)
      (loop $again (br $again)) (i64.const 0)))"#;

async fn wait_for_project(project: Uuid) -> ProjectRunPermit {
    ProjectRunPermit::acquire_within(project, NO_TEST_WAITS_LONGER)
        .await
        .unwrap()
}

pub(crate) async fn wait_for_permit() -> ProjectRunPermit {
    wait_for_project(Uuid::now_v7()).await
}

#[tokio::test]
async fn a_project_has_only_one_place_in_the_queue() {
    let running = wait_for_permit().await;
    let (busy, other) = (Uuid::now_v7(), Uuid::now_v7());
    let served = Mutex::new(Vec::new());
    let wait = async |project: Uuid| {
        let _permit = wait_for_project(project).await;
        served.lock().unwrap().push(project);
    };
    tokio::join!(biased; wait(busy), wait(busy), wait(busy), wait(other), async {
        drop(running);
    });
    assert_eq!(*served.lock().unwrap(), [busy, other, busy, busy]);
}

#[tokio::test]
async fn a_wait_that_ends_frees_its_place() {
    let project = Uuid::now_v7();
    let running = wait_for_permit().await;
    let limit = Duration::from_millis(20);
    let refused = ProjectRunPermit::acquire_within(project, limit).await;
    assert_eq!(refused.err(), Some(PermitWaitTimeout));
    drop(running);
    drop(wait_for_project(project).await);
}

#[tokio::test]
async fn a_free_permit_goes_to_a_project_that_waits() {
    let (running, waiting) = (Uuid::now_v7(), Uuid::now_v7());
    let permit = wait_for_project(running).await;
    tokio::join!(
        biased;
        async {
            drop(wait_for_project(waiting).await);
        },
        async {
            drop(permit);
            let renewed = ProjectRunPermit::try_acquire(running);
            assert_eq!(renewed.err(), Some(PermitWaitTimeout));
        }
    );
}

#[tokio::test]
async fn a_cancelled_request_stops_its_program_and_frees_the_permit() {
    let project = Uuid::now_v7();
    let permit = wait_for_project(project).await;
    let program = wat::parse_str(ENDLESS_PARSE).unwrap();
    let compiled = compile_program(&program, &permit).await.unwrap();
    let (is_running, mut running) = tokio::sync::oneshot::channel();
    let (send_result, result) = mpsc::channel();
    let request = async move {
        let run = permit.run_uploaded_program_with_cancel(move |cancel| {
            let parser = LimitedWasmLockParser::from_child_process_wasm_bytes(&compiled, cancel);
            is_running.send(()).unwrap();
            let read = parser.unwrap().parse("own.lock", b"");
            send_result.send(read.unwrap_err()).unwrap();
        });
        run.await.unwrap();
    };
    tokio::select! {
        () = request => panic!("the program is endless"),
        started = &mut running => started.unwrap(),
    }
    drop(wait_for_project(project).await);
    let error = result.try_recv().unwrap();
    assert!(matches!(error, LockFileReadError::RunInterrupted(_)));
}

#[test]
fn a_second_upload_check_of_a_project_is_refused_at_once() {
    let project = Uuid::now_v7();
    let first = SingleUploadCheckGuard::try_acquire(project).unwrap();
    let second = SingleUploadCheckGuard::try_acquire(project);
    assert_eq!(second.err(), Some(PermitWaitTimeout));
    drop(SingleUploadCheckGuard::try_acquire(Uuid::now_v7()).unwrap());
    drop(first);
    drop(SingleUploadCheckGuard::try_acquire(project).unwrap());
}
