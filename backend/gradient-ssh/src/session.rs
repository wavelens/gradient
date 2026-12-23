/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::gateway_user::GatewayTarget;
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_db::caches::upload_capacity::UploadCapacity;
use gradient_db::metrics::cache_traffic::CacheTraffic;
use gradient_graph::Graph;
use gradient_scheduler::Scheduler;
use gradient_storage::admission::UploadAdmission;
use gradient_types::permissions::{Permission, PermissionMask, mask_grants};
use gradient_types::*;
use gradient_util::per_key_open_slot_limit::OpenSlotLimitPerKey;
use gradient_util::shutdown::CancellationToken;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::Semaphore;

#[derive(Clone)]
pub struct SshHandles {
    pub db: DbContext,
    pub graph: Arc<Graph>,
    pub upload_admission: Arc<UploadAdmission>,
    pub upload_capacity: Arc<UploadCapacity>,
    pub cache_traffic: Arc<CacheTraffic>,
    pub upload_places: Arc<Semaphore>,
    pub ssh_build_admission: Arc<OpenSlotLimitPerKey<uuid::Uuid>>,
    pub scheduler: Arc<Scheduler>,
}

impl SshHandles {
    pub fn from_state(state: &ServerState, scheduler: Arc<Scheduler>) -> Self {
        Self {
            db: state.db(),
            graph: Arc::clone(&state.graph),
            upload_admission: Arc::clone(&state.memory.upload_admission),
            upload_capacity: Arc::clone(&state.memory.upload_capacity),
            cache_traffic: Arc::clone(&state.memory.cache_traffic),
            upload_places: Arc::clone(&state.memory.upload_request_bodies),
            ssh_build_admission: Arc::clone(&state.memory.ssh_build_admission),
            scheduler,
        }
    }

    #[cfg(test)]
    pub fn for_tests(state: &Arc<ServerState>) -> Self {
        Self::from_state(state, Arc::new(Scheduler::new(Arc::clone(state))))
    }
}

pub enum SessionOwner {
    User(MUser),
    ProjectSshKey(MSshKey),
    ProjectApiKey(MApi),
    ExecJob(ExecJobId, Box<MEvaluation>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SessionIdentity {
    User(UserId),
    ProjectSshKey(SshKeyId),
    ProjectApiKey(ApiId),
    ExecJob(ExecJobId),
}

impl SessionOwner {
    pub fn identity(&self) -> SessionIdentity {
        match self {
            Self::User(user) => SessionIdentity::User(user.id),
            Self::ProjectSshKey(key) => SessionIdentity::ProjectSshKey(key.id),
            Self::ProjectApiKey(key) => SessionIdentity::ProjectApiKey(key.id),
            Self::ExecJob(job, _) => SessionIdentity::ExecJob(*job),
        }
    }

    pub fn user_id(&self) -> Option<UserId> {
        match self {
            Self::User(user) => Some(user.id),
            Self::ProjectSshKey(_) | Self::ProjectApiKey(_) | Self::ExecJob(..) => None,
        }
    }

    pub fn project_ssh_key_id(&self) -> Option<SshKeyId> {
        match self {
            Self::ProjectSshKey(key) => Some(key.id),
            Self::User(_) | Self::ProjectApiKey(_) | Self::ExecJob(..) => None,
        }
    }

    pub fn api_key_id(&self) -> Option<ApiId> {
        match self {
            Self::ProjectApiKey(key) => Some(key.id),
            Self::User(_) | Self::ProjectSshKey(_) | Self::ExecJob(..) => None,
        }
    }

    pub fn exec_job(&self) -> Option<(ExecJobId, &MEvaluation)> {
        match self {
            Self::ExecJob(job, evaluation) => Some((*job, evaluation)),
            Self::User(_) | Self::ProjectSshKey(_) | Self::ProjectApiKey(_) => None,
        }
    }

    pub fn author_name(&self) -> &str {
        match self {
            Self::User(user) => &user.name,
            Self::ProjectSshKey(key) => &key.name,
            Self::ProjectApiKey(key) => &key.name,
            Self::ExecJob(..) => "exec job",
        }
    }
}

impl From<MUser> for SessionOwner {
    fn from(user: MUser) -> Self {
        Self::User(user)
    }
}

impl SessionIdentity {
    pub fn uuid(self) -> uuid::Uuid {
        match self {
            Self::User(user) => user.into_inner(),
            Self::ProjectSshKey(key) => key.into_inner(),
            Self::ProjectApiKey(key) => key.into_inner(),
            Self::ExecJob(job) => job.into_inner(),
        }
    }
}

pub(crate) struct ProjectAccess {
    pub(crate) owner: SessionOwner,
    pub(crate) project: MProject,
    pub(crate) permissions: PermissionMask,
    pub(crate) caches: Vec<CacheId>,
}

pub struct Session {
    pub handles: SshHandles,
    pub owner: SessionOwner,
    pub project: MProject,
    pub permissions: PermissionMask,
    caches: Vec<CacheId>,
    pub mapper: StorePathMapper,
    pub closed: CancellationToken,
    pub target: Option<GatewayTarget>,
    pub allows_project_credentials_and_privileged_actions: bool,
}

impl Session {
    pub async fn open(
        handles: SshHandles,
        owner: impl Into<SessionOwner>,
        project: MProject,
        permissions: PermissionMask,
        caches: Vec<CacheId>,
        allows_project_credentials_and_privileged_actions: bool,
    ) -> Result<Self, MappingError> {
        let mapper = handles.db.project_mapper(project.id).await?;
        Ok(Self {
            closed: handles.db.shutdown.child_token(),
            handles,
            owner: owner.into(),
            project,
            permissions,
            caches,
            mapper,
            target: None,
            allows_project_credentials_and_privileged_actions,
        })
    }

    pub fn with_gateway_target(self, target: Option<GatewayTarget>) -> Self {
        Self { target, ..self }
    }

    pub fn readable_cache_ids_or_closed_error(&self) -> anyhow::Result<&[CacheId]> {
        if self.closed.is_cancelled() {
            anyhow::bail!("SSH session is closed. The cache list is no longer available.");
        }
        Ok(&self.caches)
    }

    pub(crate) fn still_matches_access(&self, access: &ProjectAccess) -> bool {
        access.owner.identity() == self.owner.identity()
            && access.project.id == self.project.id
            && access.permissions == self.permissions
            && self
                .readable_cache_ids_or_closed_error()
                .is_ok_and(|readable| cache_set(readable) == cache_set(&access.caches))
    }

    pub fn may(&self, permission: Permission) -> bool {
        mask_grants(self.permissions, permission)
    }
}

fn cache_set(caches: &[CacheId]) -> HashSet<CacheId> {
    caches.iter().copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_order_of_readable_caches_does_not_change_the_access() {
        let [first, second] = [(); 2].map(|_| CacheId::now_v7());
        let session = Session::open(
            SshHandles::for_tests(&gradient_test_support::state::TestState::new().build()),
            gradient_fixtures::rows::user(),
            gradient_fixtures::rows::project(),
            0,
            vec![first, second],
            true,
        )
        .await
        .unwrap();
        let same_access = |caches| {
            session.still_matches_access(&ProjectAccess {
                owner: gradient_fixtures::rows::user().into(),
                project: gradient_fixtures::rows::project(),
                permissions: 0,
                caches,
            })
        };

        assert!(same_access(vec![second, first]));
        assert!(!same_access(vec![first]));
    }
}
