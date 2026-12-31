/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::ProjectItemLocation;
use crate::authorization::MaybeUser;
use crate::permissions::{
    Permission, PermissionMask, mask_grants, server_wide_mask, superuser_permission_for_http_method,
};
use axum::http::{Extensions, Method};
pub use gradient_db::api_keys::ApiKeyTargetMasks;
use gradient_db::exec_jobs::tokens::ResolvedJobToken;
use gradient_types::ids::CacheId;
use gradient_types::{
    ApiId, ApiKeyOwner, ExecJobAttemptId, ExecJobId, MApi, MSession, MUser, ProjectId, TaskId,
    UserId,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiKeyContext {
    pub all_projects_mask: PermissionMask,
    pub all_caches_mask: PermissionMask,
    pub targets: ApiKeyTargetMasks,
    pub allowed_ips: Vec<String>,
    pub job_binding: Option<JobTokenTaskAndExecJobIds>,
    pub api_key_id: Option<ApiId>,
    pub project_or_cache_key_id: Option<ApiId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobTokenTaskAndExecJobIds {
    pub task: TaskId,
    pub exec_job: ExecJobId,
}

impl JobTokenTaskAndExecJobIds {
    pub fn allows_resource(&self, resource: ProjectItemLocation) -> bool {
        match resource {
            ProjectItemLocation::ProjectAsWhole => true,
            ProjectItemLocation::ItemInTask {
                task,
                parent_exec_job,
            } => task == self.task || parent_exec_job == Some(self.exec_job),
        }
    }
}

impl ApiKeyContext {
    pub fn from_stored_key(key: &MApi, targets: ApiKeyTargetMasks) -> Self {
        Self {
            all_projects_mask: key.permission,
            all_caches_mask: key.cache_permission,
            targets,
            allowed_ips: key.allowed_ips.clone().unwrap_or_default(),
            job_binding: None,
            api_key_id: Some(key.id),
            project_or_cache_key_id: key
                .owner()
                .filter(|owner| owner.user().is_none())
                .map(|_| key.id),
        }
    }

    pub fn project_mask(&self, project: ProjectId) -> PermissionMask {
        (self.all_projects_mask & !server_wide_mask())
            | self.targets.projects.get(&project).copied().unwrap_or(0)
    }

    pub fn cache_mask(&self, cache: CacheId) -> PermissionMask {
        self.all_caches_mask | self.targets.caches.get(&cache).copied().unwrap_or(0)
    }

    pub fn reaches_all_projects(&self) -> bool {
        self.all_projects_mask & !server_wide_mask() != 0
    }

    pub fn reaches_any_project(&self) -> bool {
        self.reaches_all_projects() || self.targets.projects.values().any(|mask| *mask != 0)
    }

    pub fn only_cache_permissions(&self) -> bool {
        !self.reaches_any_project() && !self.targets.caches.is_empty()
    }

    pub fn single_project(&self) -> Option<ProjectId> {
        match self.targets.projects.keys().collect::<Vec<_>>().as_slice() {
            [project] if !self.reaches_all_projects() => Some(**project),
            _ => None,
        }
    }

    pub fn visible_project_ids(&self) -> Option<Vec<ProjectId>> {
        (!mask_grants(self.all_projects_mask, Permission::ViewProject)).then(|| {
            self.targets
                .projects
                .iter()
                .filter(|(_, mask)| mask_grants(**mask, Permission::ViewProject))
                .map(|(project, _)| *project)
                .collect()
        })
    }

    pub fn may_use_owner_superuser_rights_for_method(&self, method: &Method) -> bool {
        self.grants_server_wide(superuser_permission_for_http_method(method))
    }

    pub fn may_create_projects(&self) -> bool {
        self.grants_server_wide(Permission::CreateProject)
    }

    fn grants_server_wide(&self, permission: Permission) -> bool {
        self.targets.is_empty() && mask_grants(self.all_projects_mask, permission)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaybeApiKey(pub Option<ApiKeyContext>);

impl From<&DecodedRequest> for MaybeApiKey {
    fn from(decoded: &DecodedRequest) -> Self {
        decoded
            .api_key_context()
            .cloned()
            .map_or_else(MaybeApiKey::none, MaybeApiKey::from)
    }
}

impl From<ApiKeyContext> for MaybeApiKey {
    fn from(ctx: ApiKeyContext) -> Self {
        Self(Some(ctx))
    }
}

impl MaybeApiKey {
    pub fn none() -> Self {
        Self(None)
    }
    pub fn as_ref(&self) -> Option<&ApiKeyContext> {
        self.0.as_ref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobPrincipal {
    pub job: ExecJobId,
    pub attempt: ExecJobAttemptId,
    pub project: ProjectId,
    pub task: TaskId,
    pub allows_project_credentials_and_privileged_actions: bool,
    pub is_from_fork_pull_request: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Principal {
    User(UserId),
    Job(JobPrincipal),
}

impl Principal {
    pub fn job(&self) -> Option<&JobPrincipal> {
        match self {
            Principal::Job(job) => Some(job),
            Principal::User(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateLimitBucketOwner {
    User(UserId),
    ApiKey(ApiId),
    Job(ExecJobId),
}

impl RateLimitBucketOwner {
    pub fn uuid(self) -> uuid::Uuid {
        match self {
            Self::User(user) => user.into_inner(),
            Self::ApiKey(key) => key.into_inner(),
            Self::Job(job) => job.into_inner(),
        }
    }

    pub fn from_request_extensions(extensions: &Extensions) -> Option<Self> {
        extensions
            .get::<MUser>()
            .or_else(|| extensions.get::<MaybeUser>()?.0.as_ref())
            .map(|user| Self::User(user.id))
            .or_else(|| extensions.get::<Self>().copied())
    }
}

#[derive(Debug, Clone)]
pub enum DecodedRequest {
    Session {
        session: MSession,
    },
    ApiKey {
        owner: ApiKeyOwner,
        key: ApiId,
        context: ApiKeyContext,
    },
    Job {
        context: ApiKeyContext,
        job: ResolvedJobToken,
    },
}

impl DecodedRequest {
    pub fn user_id(&self) -> Option<UserId> {
        match self {
            DecodedRequest::Session { session } => Some(session.user_id),
            DecodedRequest::ApiKey { owner, .. } => owner.user(),
            DecodedRequest::Job { .. } => None,
        }
    }

    pub fn api_key_context(&self) -> Option<&ApiKeyContext> {
        match self {
            DecodedRequest::Session { .. } => None,
            DecodedRequest::ApiKey { context, .. } | DecodedRequest::Job { context, .. } => {
                Some(context)
            }
        }
    }

    pub fn job(&self) -> Option<&ResolvedJobToken> {
        match self {
            DecodedRequest::Job { job, .. } => Some(job),
            DecodedRequest::Session { .. } | DecodedRequest::ApiKey { .. } => None,
        }
    }

    pub fn user_with_superuser_allowed_for_credential(
        &self,
        mut user: MUser,
        method: &Method,
    ) -> MUser {
        user.superuser &= match self {
            DecodedRequest::Session { session } => session.may_use_superuser(),
            DecodedRequest::ApiKey { context, .. } => {
                context.may_use_owner_superuser_rights_for_method(method)
            }
            DecodedRequest::Job { .. } => false,
        };
        user
    }

    pub fn rate_limit_bucket(&self) -> RateLimitBucketOwner {
        match self {
            DecodedRequest::Session { session } => RateLimitBucketOwner::User(session.user_id),
            DecodedRequest::ApiKey { key, .. } => RateLimitBucketOwner::ApiKey(*key),
            DecodedRequest::Job { job, .. } => RateLimitBucketOwner::Job(job.job),
        }
    }

    pub fn principal(&self) -> Option<Principal> {
        match self.job() {
            Some(job) => Some(Principal::Job(JobPrincipal {
                job: job.job,
                attempt: job.attempt,
                project: job.project,
                task: job.task,
                allows_project_credentials_and_privileged_actions: job
                    .allows_project_credentials_and_privileged_actions,
                is_from_fork_pull_request: job.is_from_fork_pull_request,
            })),
            None => self.user_id().map(Principal::User),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::{CachePermission, admin_mask, mask_from};

    fn superuser() -> MUser {
        MUser {
            superuser: true,
            ..Default::default()
        }
    }

    fn full_key() -> ApiKeyContext {
        ApiKeyContext {
            all_projects_mask: mask_from(Permission::ALL),
            all_caches_mask: 0,
            targets: ApiKeyTargetMasks::default(),
            allowed_ips: Vec::new(),
            job_binding: None,
            api_key_id: None,
            project_or_cache_key_id: None,
        }
    }

    #[test]
    fn a_job_token_never_acts_as_superuser() {
        let job = DecodedRequest::Job {
            context: full_key(),
            job: ResolvedJobToken {
                job: ExecJobId::now_v7(),
                attempt: ExecJobAttemptId::now_v7(),
                project: ProjectId::now_v7(),
                task: TaskId::now_v7(),
                project_name: "infra".into(),
                task_name: "master".into(),
                allows_project_credentials_and_privileged_actions: true,
                is_from_fork_pull_request: false,
                abort_requested: false,
            },
        };

        for method in [Method::GET, Method::POST] {
            assert!(
                !job.user_with_superuser_allowed_for_credential(superuser(), &method)
                    .superuser
            );
        }
    }

    fn keeps_superuser(key: ApiKeyContext, method: Method) -> bool {
        DecodedRequest::ApiKey {
            key: ApiId::now_v7(),
            owner: ApiKeyOwner::User(UserId::now_v7()),
            context: key,
        }
        .user_with_superuser_allowed_for_credential(superuser(), &method)
        .superuser
    }

    fn key_with(permission: Permission) -> ApiKeyContext {
        ApiKeyContext {
            all_projects_mask: permission.bit() | Permission::ViewProject.bit(),
            ..full_key()
        }
    }

    #[test]
    fn read_only_superuser_api_key_keeps_superuser_on_get_and_head_but_loses_it_on_post_and_delete()
    {
        let key = key_with(Permission::ReadSuperuser);
        assert!(keeps_superuser(key.clone(), Method::GET));
        assert!(keeps_superuser(key.clone(), Method::HEAD));
        assert!(!keeps_superuser(key.clone(), Method::POST));
        assert!(!keeps_superuser(key, Method::DELETE));
    }

    #[test]
    fn api_key_with_only_write_superuser_permission_keeps_superuser_on_post_and_delete_but_not_get()
    {
        let key = key_with(Permission::WriteSuperuser);
        assert!(keeps_superuser(key.clone(), Method::POST));
        assert!(keeps_superuser(key.clone(), Method::DELETE));
        assert!(!keeps_superuser(key, Method::GET));
    }

    #[test]
    fn api_key_with_all_project_permissions_without_superuser_rights_loses_owner_superuser_flag() {
        let key = ApiKeyContext {
            all_projects_mask: admin_mask() | Permission::CreateProject.bit(),
            ..full_key()
        };
        assert!(!keeps_superuser(key.clone(), Method::GET));
        assert!(!keeps_superuser(key, Method::POST));
    }

    #[test]
    fn key_with_project_or_cache_rows_loses_superuser_even_with_use_superuser_rights() {
        for method in [Method::GET, Method::POST] {
            let mut with_cache_row = full_key();
            with_cache_row
                .targets
                .caches
                .insert(CacheId::now_v7(), CachePermission::ViewCache.bit());
            assert!(!keeps_superuser(with_cache_row, method.clone()));
            let mut with_project_row = full_key();
            with_project_row
                .targets
                .projects
                .insert(ProjectId::now_v7(), Permission::ViewProject.bit());
            assert!(!keeps_superuser(with_project_row, method));
        }
    }

    fn key_with_project_rows(rows: &[(ProjectId, PermissionMask)]) -> ApiKeyContext {
        ApiKeyContext {
            all_projects_mask: 0,
            targets: ApiKeyTargetMasks {
                projects: rows.iter().copied().collect(),
                caches: Default::default(),
            },
            ..full_key()
        }
    }

    #[test]
    fn a_key_with_two_project_rows_has_each_mask_only_on_its_project() {
        let (first, second, other) = (
            ProjectId::now_v7(),
            ProjectId::now_v7(),
            ProjectId::now_v7(),
        );
        let key = key_with_project_rows(&[
            (first, Permission::ViewProject.bit()),
            (second, admin_mask()),
        ]);
        assert_eq!(key.project_mask(first), Permission::ViewProject.bit());
        assert_eq!(key.project_mask(second), admin_mask());
        assert_eq!(key.project_mask(other), 0);
        assert!(key.reaches_any_project());
        assert!(!key.reaches_all_projects());
        assert_eq!(key.visible_project_ids(), Some(vec![first, second]));
    }

    #[test]
    fn a_key_with_all_projects_and_one_row_unions_masks() {
        let (pinned, other) = (ProjectId::now_v7(), ProjectId::now_v7());
        let key = ApiKeyContext {
            all_projects_mask: Permission::ViewProject.bit() | Permission::CreateProject.bit(),
            ..key_with_project_rows(&[(pinned, Permission::ManageProjectSettings.bit())])
        };
        assert_eq!(
            key.project_mask(pinned),
            Permission::ViewProject.bit() | Permission::ManageProjectSettings.bit()
        );
        assert_eq!(key.project_mask(other), Permission::ViewProject.bit());
        assert!(key.reaches_all_projects());
        assert_eq!(key.visible_project_ids(), None);
        assert_eq!(key.single_project(), None);
    }

    #[test]
    fn a_key_with_two_project_rows_has_no_single_project() {
        let only = ProjectId::now_v7();
        let single = key_with_project_rows(&[(only, Permission::ViewProject.bit())]);
        assert_eq!(single.single_project(), Some(only));
        let two = key_with_project_rows(&[
            (only, Permission::ViewProject.bit()),
            (ProjectId::now_v7(), Permission::ViewProject.bit()),
        ]);
        assert_eq!(two.single_project(), None);
    }

    #[test]
    fn a_key_with_only_cache_rows_has_only_cache_permissions() {
        let cache = CacheId::now_v7();
        let key = ApiKeyContext {
            all_projects_mask: 0,
            all_caches_mask: 0,
            targets: ApiKeyTargetMasks {
                projects: Default::default(),
                caches: [(cache, CachePermission::ViewCache.bit())].into(),
            },
            ..full_key()
        };
        assert!(key.only_cache_permissions());
        assert_eq!(key.cache_mask(cache), CachePermission::ViewCache.bit());
        assert_eq!(key.cache_mask(CacheId::now_v7()), 0);
        assert!(!full_key().only_cache_permissions());
    }

    #[test]
    fn a_key_with_only_server_wide_bits_reaches_no_project() {
        let key = ApiKeyContext {
            all_projects_mask: Permission::CreateProject.bit(),
            ..full_key()
        };
        assert!(!key.reaches_any_project());
        assert_eq!(key.project_mask(ProjectId::now_v7()), 0);
    }
}
