/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::git_credentials::Restore;
use super::git_network_limits::{CURRENT_THREAD_GIT_CANCEL_TOKEN, GIT_OPERATION_CANCELLED};
use crate::SourceError;
use gradient_types::ids::ProjectId;
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use tokio::sync::Semaphore;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

const MAX_GIT_NETWORK_OPERATIONS: usize = 64;
const MAX_GIT_NETWORK_OPERATIONS_PER_PROJECT: usize = 8;

static GIT_SEMAPHORE: Semaphore = Semaphore::const_new(MAX_GIT_NETWORK_OPERATIONS);
static PROJECT_GIT_SEMAPHORES: LazyLock<Mutex<HashMap<ProjectId, Weak<Semaphore>>>> =
    LazyLock::new(Mutex::default);

fn project_git_semaphore(project: ProjectId) -> Arc<Semaphore> {
    let mut semaphores = PROJECT_GIT_SEMAPHORES
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(semaphore) = semaphores.get(&project).and_then(Weak::upgrade) {
        return semaphore;
    }
    semaphores.retain(|_, semaphore| semaphore.strong_count() > 0);
    let semaphore = Arc::new(Semaphore::new(MAX_GIT_NETWORK_OPERATIONS_PER_PROJECT));
    semaphores.insert(project, Arc::downgrade(&semaphore));
    semaphore
}

pub(super) async fn run_limited_git_network<T: Send + 'static>(
    project: ProjectId,
    operation: impl FnOnce() -> Result<T, SourceError> + Send + 'static,
) -> Result<T, SourceError> {
    let project_semaphore = project_git_semaphore(project);
    let git_execution = |error: String| SourceError::GitExecution { error };
    let _project_slot = project_semaphore
        .acquire()
        .await
        .map_err(|e| git_execution(e.to_string()))?;
    let _slot = GIT_SEMAPHORE
        .acquire()
        .await
        .map_err(|e| git_execution(e.to_string()))?;
    run_cancellable_git_operation(operation)
        .await
        .map_err(|e| git_execution(e.to_string()))?
}

pub async fn run_cancellable_git_operation<T: Send + 'static>(
    operation: impl FnOnce() -> T + Send + 'static,
) -> Result<T, JoinError> {
    let cancellation_token = CancellationToken::new();
    let _cancel_when_dropped = cancellation_token.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        let previous = CURRENT_THREAD_GIT_CANCEL_TOKEN.replace(cancellation_token);
        let _restore = Restore(&CURRENT_THREAD_GIT_CANCEL_TOKEN, previous);
        operation()
    })
    .await
}

pub fn check_caller_waiting() -> io::Result<()> {
    match CURRENT_THREAD_GIT_CANCEL_TOKEN.with_borrow(CancellationToken::is_cancelled) {
        true => Err(io::Error::other(GIT_OPERATION_CANCELLED)),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::GitOperationCredentials;
    use crate::git::guarded_git_network_connections::set_guarded_git_client_to_allow_loopback_for_tests;
    use crate::git::remote::ls_remote_head;
    use crate::git::ssh::SshGitPrivateKeyKnownHostsAndObservations;
    use crate::git::ssh::tests::ed25519_pem;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread")]
    async fn waiting_git_operations_of_one_project_do_not_hold_up_another_project() {
        let (busy, other) = (ProjectId::now_v7(), ProjectId::now_v7());
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        let mut operations = tokio::task::JoinSet::new();
        for _ in 0..MAX_GIT_NETWORK_OPERATIONS_PER_PROJECT {
            let held = Arc::clone(&held);
            operations.spawn(run_limited_git_network(busy, move || {
                let _ = held.lock().unwrap().recv();
                Ok(())
            }));
        }
        let short = Duration::from_millis(300);
        tokio::time::sleep(short).await;

        let ninth = run_limited_git_network(busy, || Ok(()));
        assert!(tokio::time::timeout(short, ninth).await.is_err());
        run_limited_git_network(other, || Ok(())).await.unwrap();

        drop(release);
        operations.join_all().await;
        run_limited_git_network(busy, || Ok(())).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_caller_ends_the_wait_for_a_silent_git_server() {
        set_guarded_git_client_to_allow_loopback_for_tests();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        #[expect(clippy::disallowed_methods, reason = "the test aborts the task")]
        let accepted = tokio::spawn(async move {
            let mut silent_connections = Vec::new();
            loop {
                silent_connections.push(listener.accept().await.unwrap());
            }
        });

        for scheme in ["ssh", "git"] {
            let url = format!("{scheme}://git@127.0.0.1:{port}/repo")
                .parse()
                .unwrap();
            let credentials = GitOperationCredentials::from(Some(
                SshGitPrivateKeyKnownHostsAndObservations::new(ed25519_pem().into(), Vec::new()),
            ));
            let (ended, operation_ended) = tokio::sync::oneshot::channel();
            let operation = run_cancellable_git_operation(move || {
                let _ = ended.send(ls_remote_head(&url, &credentials, None).err());
            });

            let stopped = tokio::time::timeout(Duration::from_millis(500), operation).await;
            assert!(stopped.is_err(), "{scheme}");
            let error = tokio::time::timeout(Duration::from_secs(10), operation_ended)
                .await
                .expect("the blocking thread ends")
                .unwrap()
                .expect("no server answer")
                .to_string();
            assert!(error.contains("cancelled"), "{scheme}: {error}");
        }
        accepted.abort();
    }
}
