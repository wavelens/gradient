/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::NoticeRefusal;
use crate::access::{CacheAccess, Caller, ProjectAccess, load_cache, load_project};
use crate::authorization::MaybeApiKey;
use crate::error::{WebError, require_superuser};
use crate::permissions::{CachePermission, Permission, superuser_permission_for_http_method};
use crate::scope::PathParams;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use gradient_core::ServerState;
use gradient_db::notices::NoticeOwner;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
pub enum Verb {
    Create,
    Update,
    Delete,
}

#[derive(Clone, Debug)]
pub struct AuthorizedNoticeScope {
    pub filter: NoticeOwner,
    pub user: MUser,
    pub params: PathParams,
}

impl AuthorizedNoticeScope {
    pub fn event_owner(&self) -> EventOwner {
        match self.filter {
            NoticeOwner::Server => EventOwner::default(),
            NoticeOwner::Project(project) => EventOwner::project(project),
            NoticeOwner::Cache(cache) => EventOwner::cache(cache),
        }
    }

    pub fn action(&self, verb: Verb) -> Action {
        match (self.filter, verb) {
            (NoticeOwner::Server, Verb::Create) => Action::InstanceNoticeCreate,
            (NoticeOwner::Server, Verb::Update) => Action::InstanceNoticeUpdate,
            (NoticeOwner::Server, Verb::Delete) => Action::InstanceNoticeDelete,
            (NoticeOwner::Project(_), Verb::Create) => Action::ProjectNoticeCreate,
            (NoticeOwner::Project(_), Verb::Update) => Action::ProjectNoticeUpdate,
            (NoticeOwner::Project(_), Verb::Delete) => Action::ProjectNoticeDelete,
            (NoticeOwner::Cache(_), Verb::Create) => Action::CacheNoticeCreate,
            (NoticeOwner::Cache(_), Verb::Update) => Action::CacheNoticeUpdate,
            (NoticeOwner::Cache(_), Verb::Delete) => Action::CacheNoticeDelete,
        }
    }

    pub fn project(&self) -> Option<ProjectId> {
        match self.filter {
            NoticeOwner::Project(project) => Some(project),
            NoticeOwner::Server | NoticeOwner::Cache(_) => None,
        }
    }

    pub fn cache(&self) -> Option<CacheId> {
        match self.filter {
            NoticeOwner::Cache(cache) => Some(cache),
            NoticeOwner::Server | NoticeOwner::Project(_) => None,
        }
    }
}

impl FromRequestParts<Arc<ServerState>> for AuthorizedNoticeScope {
    type Rejection = WebError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> Result<Self, WebError> {
        let db = state.db();
        let user = parts
            .extensions
            .get::<MUser>()
            .cloned()
            .ok_or(NoticeRefusal::LoginRequired)?;
        let api_key = parts
            .extensions
            .get::<MaybeApiKey>()
            .and_then(|k| k.0.clone());
        let params = PathParams::from_parts(parts, state).await?;

        let filter = if params.contains("project") {
            let project = load_project(
                &db,
                Caller::User(&user),
                api_key.as_ref(),
                params.param("project")?,
                ProjectAccess::Require {
                    permission: Permission::ManageNotices,
                    reject_managed: false,
                },
            )
            .await?;
            NoticeOwner::Project(project.id)
        } else if params.contains("cache") {
            let cache = load_cache(
                &db,
                Caller::User(&user),
                api_key.as_ref(),
                params.param("cache")?,
                CacheAccess::Require {
                    permission: CachePermission::ManageCacheNotices,
                    reject_managed: false,
                },
            )
            .await?;
            NoticeOwner::Cache(cache.id)
        } else {
            require_superuser(&user, superuser_permission_for_http_method(&parts.method))?;
            NoticeOwner::Server
        };

        Ok(Self {
            filter,
            user,
            params,
        })
    }
}
