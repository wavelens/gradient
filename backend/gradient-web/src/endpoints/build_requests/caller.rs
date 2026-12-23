/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::BuildRequestRefusal;
use crate::authorization::{JobPrincipal, Principal};
use crate::error::WebResult;
use axum::Extension;
use axum::extract::FromRequestParts;
use axum::extract::rejection::ExtensionRejection;
use axum::http::request::Parts;
use gradient_types::input::check_flake_input_override;
use gradient_types::{ExecJobId, MUser};
use uuid::Uuid;

pub struct BuildCaller {
    pub user: MUser,
    job: Option<JobPrincipal>,
}

impl<S: Send + Sync> FromRequestParts<S> for BuildCaller {
    type Rejection = ExtensionRejection;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Extension(user) = Extension::<MUser>::from_request_parts(parts, state).await?;
        let job = parts
            .extensions
            .get::<Principal>()
            .and_then(Principal::job)
            .copied();
        Ok(Self { user, job })
    }
}

impl BuildCaller {
    pub(super) fn parent_exec_job(&self) -> Option<ExecJobId> {
        self.job.map(|job| job.job)
    }

    pub(super) fn allows_project_credentials_and_privileged_actions(&self) -> bool {
        self.job
            .is_none_or(|job| job.allows_project_credentials_and_privileged_actions)
    }

    pub(super) fn is_from_fork_pull_request(&self) -> bool {
        self.job.is_some_and(|job| job.is_from_fork_pull_request)
    }

    pub(super) fn partial_upload_id(&self) -> Uuid {
        match self.job {
            Some(job) if !job.allows_project_credentials_and_privileged_actions => {
                job.job.into_inner()
            }
            _ => self.user.id.into_inner(),
        }
    }

    pub(super) fn check_flake_input_replacements(
        &self,
        replacements: &[(String, String)],
    ) -> WebResult<()> {
        for (input_name, url) in replacements {
            check_flake_input_override(input_name, url)?;
            if !self.allows_project_credentials_and_privileged_actions() && url.starts_with("path:")
            {
                return Err(BuildRequestRefusal::StorePathFromUnapprovedFork {
                    input_name: input_name.clone(),
                }
                .into());
            }
        }
        Ok(())
    }
}
