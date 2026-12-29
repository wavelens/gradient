/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::git_credentials::{
    CURRENT_THREAD_GIT_CREDENTIALS, Restore, run_blocking_libgit2_operation_with_git_credentials,
};
use super::git_network_limits::{
    CURRENT_THREAD_GIT_CANCEL_TOKEN, GIT_OPERATION_CANCELLED,
    current_thread_blocking_libgit2_fetch_time_and_byte_limits_or_ordinary_fetch_limits,
};
use crate::SourceError;
use gradient_types::ids::ProjectId;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use tokio::sync::Semaphore;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

const MAX_GIT_NETWORK_OPERATIONS: usize = 64;
const MAX_GIT_NETWORK_OPERATIONS_PER_PROJECT: usize = 8;
const MAX_PARALLEL_FETCHES: usize = 8;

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

pub(super) fn run_on_threads<T: Sync, R: Send>(
    items: &[T],
    operation: impl Fn(&T) -> anyhow::Result<R> + Sync,
) -> anyhow::Result<Vec<R>> {
    let credentials = CURRENT_THREAD_GIT_CREDENTIALS.with_borrow(Clone::clone);
    let mut limits =
        current_thread_blocking_libgit2_fetch_time_and_byte_limits_or_ordinary_fetch_limits();
    limits.cancellation_token = limits.cancellation_token.child_token();
    let next = AtomicUsize::new(0);
    let finished = Mutex::new(Ok(Vec::with_capacity(items.len())));
    let work = || {
        while !limits.cancellation_token.is_cancelled()
            && let index = next.fetch_add(1, Ordering::Relaxed)
            && let Some(item) = items.get(index)
        {
            let result = run_blocking_libgit2_operation_with_git_credentials(
                &credentials,
                limits.clone(),
                || operation(item),
            );
            let mut finished = finished.lock().unwrap_or_else(PoisonError::into_inner);
            match (&mut *finished, result) {
                (Ok(results), Ok(result)) => results.push((index, result)),
                (Ok(_), Err(error)) => {
                    limits.cancellation_token.cancel();
                    *finished = Err(error);
                }
                (Err(_), _) => {}
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..items.len().min(MAX_PARALLEL_FETCHES) {
            scope.spawn(work);
        }
    });

    let mut results = finished
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)?;
    anyhow::ensure!(results.len() == items.len(), GIT_OPERATION_CANCELLED);
    results.sort_unstable_by_key(|(index, _)| *index);
    Ok(results.into_iter().map(|(_, result)| result).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::git_credentials::{GitOperationCredentials, HttpsGitCredential};
    use crate::git::git_network_limits::BlockingGitFetchOperationLimits;
    use crate::git::guarded_git_network_connections::set_guarded_git_client_to_allow_loopback_for_tests;
    use crate::git::remote::fetch_branch_head;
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

    fn https_credentials_for(host: &str) -> GitOperationCredentials {
        GitOperationCredentials::from_ssh_key_known_hosts_and_https_credentials(
            None,
            vec![HttpsGitCredential {
                host: host.to_owned(),
                username: "ada".to_owned(),
                password: "token".into(),
            }],
        )
    }

    #[test]
    fn run_on_threads_shares_bytes_credentials_and_order() {
        let items: Vec<usize> = (0..50).collect();
        let limits = BlockingGitFetchOperationLimits::ordinary_fetch_operation_limits();
        let received = Arc::clone(&limits.shared_received_bytes);

        let results = run_blocking_libgit2_operation_with_git_credentials(
            &https_credentials_for("git.example.com"),
            limits,
            || {
                run_on_threads(&items, |item| {
                    current_thread_blocking_libgit2_fetch_time_and_byte_limits_or_ordinary_fetch_limits()
                        .shared_received_bytes
                        .fetch_add(*item, Ordering::Relaxed);
                    let host = CURRENT_THREAD_GIT_CREDENTIALS
                        .with_borrow(|used| used.https_git_credentials[0].host.clone());
                    Ok((*item, host))
                })
            },
        )
        .unwrap();

        let expected: Vec<_> = items
            .iter()
            .map(|item| (*item, "git.example.com".to_owned()))
            .collect();
        assert_eq!(results, expected);
        assert_eq!(
            received.load(Ordering::Relaxed),
            items.iter().sum::<usize>()
        );
    }

    #[test]
    fn error_stops_other_threads_and_is_returned() {
        let started = AtomicUsize::new(0);
        let items: Vec<usize> = (0..50).collect();

        let error = run_on_threads(&items, |item| {
            started.fetch_add(1, Ordering::Relaxed);
            anyhow::ensure!(*item != 0, "item {item} failed");
            let limits =
                current_thread_blocking_libgit2_fetch_time_and_byte_limits_or_ordinary_fetch_limits(
                );
            while !limits.cancellation_token.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            anyhow::bail!("stopped")
        })
        .map(|_: Vec<()>| ())
        .unwrap_err();

        assert_eq!(error.to_string(), "item 0 failed");
        assert!(started.load(Ordering::Relaxed) <= MAX_PARALLEL_FETCHES);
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
                let _ = ended.send(fetch_branch_head(&url, &credentials, None).err());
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
