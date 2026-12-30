/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#[cfg(test)]
pub(crate) mod tests;

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::Duration;

use tokio::sync::{AcquireError, Mutex as AsyncMutex, OwnedMutexGuard, Semaphore, SemaphorePermit};
use tokio::task::{JoinError, spawn_blocking};
use tokio::time::timeout;
use uuid::Uuid;

use crate::{FAST_COMPILE_ENGINE, MAX_RUN_TIME};

const MAX_COMPILE_RUN_PERMISSION_WAIT: Duration = Duration::from_secs(60);
const MAX_RELEASE_READ_WAIT: Duration = Duration::from_secs(MAX_RUN_TIME.as_secs() + 5);

static UPLOADED_PROGRAMS: Semaphore = Semaphore::const_new(1);
static BUILT_IN_READERS: Semaphore = Semaphore::const_new(2);
static PROJECTS: LazyLock<Mutex<HashMap<Uuid, Weak<ProjectLocks>>>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct ProjectLocks {
    program: Arc<AsyncMutex<()>>,
    release_read: Arc<AsyncMutex<()>>,
    upload_check: Arc<AsyncMutex<()>>,
}

impl ProjectLocks {
    fn of(project: Uuid) -> Arc<Self> {
        let mut projects = PROJECTS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(locks) = projects.get(&project).and_then(Weak::upgrade) {
            return locks;
        }
        projects.retain(|_, locks| locks.strong_count() > 0);
        let locks = Arc::new(Self::default());
        projects.insert(project, Arc::downgrade(&locks));
        locks
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermitWaitTimeout;

impl fmt::Display for PermitWaitTimeout {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("The server is busy with other programs. Try again in a few minutes.")
    }
}

impl std::error::Error for PermitWaitTimeout {}

#[derive(Clone, Default)]
pub struct CancelSignal(Arc<AtomicBool>);

impl CancelSignal {
    pub(crate) fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
        if let Ok(engine) = FAST_COMPILE_ENGINE.as_ref() {
            engine.increment_epoch();
        }
    }
}

struct HeldLocks {
    _server: SemaphorePermit<'static>,
    _program: OwnedMutexGuard<()>,
    _project: Arc<ProjectLocks>,
}

pub struct ProjectRunPermit {
    locks: Arc<HeldLocks>,
    cancel: CancelSignal,
}

impl ProjectRunPermit {
    pub async fn acquire(project: Uuid) -> Result<Self, PermitWaitTimeout> {
        Self::acquire_within(project, MAX_COMPILE_RUN_PERMISSION_WAIT).await
    }

    async fn acquire_within(project: Uuid, limit: Duration) -> Result<Self, PermitWaitTimeout> {
        let locks = async {
            let project = ProjectLocks::of(project);
            let program = Arc::clone(&project.program).lock_owned().await;
            Ok::<_, AcquireError>(HeldLocks {
                _server: UPLOADED_PROGRAMS.acquire().await?,
                _program: program,
                _project: project,
            })
        };
        match timeout(limit, locks).await {
            Ok(Ok(locks)) => Ok(Self {
                locks: Arc::new(locks),
                cancel: CancelSignal::default(),
            }),
            _ => Err(PermitWaitTimeout),
        }
    }

    pub fn try_acquire(project: Uuid) -> Result<Self, PermitWaitTimeout> {
        let project = ProjectLocks::of(project);
        let program = Arc::clone(&project.program).try_lock_owned();
        let program = program.map_err(|_| PermitWaitTimeout)?;
        let server = UPLOADED_PROGRAMS.try_acquire();
        Ok(Self {
            locks: Arc::new(HeldLocks {
                _server: server.map_err(|_| PermitWaitTimeout)?,
                _program: program,
                _project: project,
            }),
            cancel: CancelSignal::default(),
        })
    }

    pub async fn run_uploaded_program_with_cancel<T: Send + 'static>(
        &self,
        work: impl FnOnce(&CancelSignal) -> T + Send + 'static,
    ) -> Result<T, JoinError> {
        let locks = Arc::clone(&self.locks);
        let cancel = self.cancel.clone();
        spawn_blocking(move || {
            let _locks = locks;
            work(&cancel)
        })
        .await
    }
}

impl Drop for ProjectRunPermit {
    fn drop(&mut self) {
        self.cancel.set();
    }
}

pub struct ReleaseReadGuard {
    _release_read: OwnedMutexGuard<()>,
    _project: Arc<ProjectLocks>,
}

impl ReleaseReadGuard {
    pub async fn acquire(project: Uuid) -> Result<Self, PermitWaitTimeout> {
        let project = ProjectLocks::of(project);
        let release_read = Arc::clone(&project.release_read).lock_owned();
        let release_read = timeout(MAX_RELEASE_READ_WAIT, release_read).await;
        Ok(Self {
            _release_read: release_read.map_err(|_| PermitWaitTimeout)?,
            _project: project,
        })
    }

    pub fn try_acquire(project: Uuid) -> Result<Self, PermitWaitTimeout> {
        let project = ProjectLocks::of(project);
        let release_read = Arc::clone(&project.release_read).try_lock_owned();
        Ok(Self {
            _release_read: release_read.map_err(|_| PermitWaitTimeout)?,
            _project: project,
        })
    }
}

pub struct SingleUploadCheckGuard {
    _upload_check: OwnedMutexGuard<()>,
    _project: Arc<ProjectLocks>,
}

impl SingleUploadCheckGuard {
    pub fn try_acquire(project: Uuid) -> Result<Self, PermitWaitTimeout> {
        let project = ProjectLocks::of(project);
        let upload_check = Arc::clone(&project.upload_check).try_lock_owned();
        Ok(Self {
            _upload_check: upload_check.map_err(|_| PermitWaitTimeout)?,
            _project: project,
        })
    }
}

pub async fn wait_for_builtin_reader_permit() -> Result<SemaphorePermit<'static>, AcquireError> {
    BUILT_IN_READERS.acquire().await
}
