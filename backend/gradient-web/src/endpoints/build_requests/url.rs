/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::caller::BuildCaller;
use super::dispatch::{
    BuildRequestSource, COMMIT_HASH_BYTES, DispatchResponse, InputOverrideBody,
    queue_build_request, refuse_when_caches_full,
};
use super::refusal::BuildRequestRefusal;
use crate::access::{Caller, ProjectAccess, load_project};
use crate::authorization::MaybeApiKey;
use crate::endpoints::tasks::flake_inputs::reject_unavailable_store_override;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::ok_json;
use crate::permissions::Permission;
use crate::refusal::SharedRefusal;
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_db::projects::load_project_allowed_hosts_and_repos;
use gradient_sources::resolve_remote_ref;
use gradient_types::input::{
    InputError, check_repository_url_is_ssh, check_url_has_no_login, hex_to_vec,
};
use gradient_types::{BaseResponse, RepositoryUrl, repository_url_is_allowed};
use sea_orm::TransactionTrait;
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize, Debug, utoipa::ToSchema)]
pub struct UrlRequest {
    pub project: String,
    pub url: String,
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub rev: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub input_overrides: Vec<InputOverrideBody>,
}

#[utoipa::path(
    post,
    path = "/build-requests/url",
    operation_id = "postBuildRequestUrl",
    tag = "build-requests",
    summary = "Queue a build request against a remote repository",
    description = "The no-upload build request: the source is already published at a URL, so\nonly the URL and a revision are posted and the worker fetches the flake\nitself. Use this to build one attribute of a repository on demand -\na deployment tool resolving a commit, for instance - without creating a\ntask for it.\n\nExecutes on the project's reserved `build-request` task, created lazily on\nfirst use and shared by every build request in the project, so no task is\ncreated per job. Evaluations queued here are `concurrent`: build requests\nare independent one-shot jobs and never queue behind or abort each other.\n\nSupply `rev` for an exact commit, `ref` for a branch or tag the server\nresolves first, or neither to take the repository's default branch. SSH\nURLs are authenticated with the project's deploy key. Local paths\n(`file://`) are rejected. Job tokens of unapproved fork pull requests\nmust supply `rev`.\n\nRequires the `TriggerEvaluation` permission on the project. This lets a\ncaller have Gradient fetch and evaluate an arbitrary remote flake on the\nbuild fleet - the same capability the source-upload flows already grant.",
    request_body = UrlRequest,
    responses((status = OK, description = "Evaluation queued", body = DispatchResponse), WebError)
)]
pub async fn post_url(
    state: State<Arc<ServerState>>,
    caller: BuildCaller,
    Extension(api_key): Extension<MaybeApiKey>,
    JsonBody(body): JsonBody<UrlRequest>,
) -> WebResult<Json<BaseResponse<DispatchResponse>>> {
    let project = load_project(
        &state.0.db(),
        Caller::User(&caller.user),
        api_key.as_ref(),
        body.project,
        ProjectAccess::Require {
            permission: Permission::TriggerEvaluation,
            reject_managed: false,
        },
    )
    .await?;

    if body.git_ref.is_some() && body.rev.is_some() {
        return Err(BuildRequestRefusal::RefAndRevTogether.into());
    }

    let url = body.url.trim();
    if url.is_empty() {
        return Err(SharedRefusal::EmptyField("url").into());
    }

    let input_overrides: Vec<(String, String)> = body
        .input_overrides
        .into_iter()
        .map(|o| (o.input_name, o.url))
        .collect();
    caller.check_flake_input_replacements(&input_overrides)?;
    reject_unavailable_store_override(
        &state.0.db(),
        project.id,
        input_overrides.iter().map(|(name, url)| (&**name, &**url)),
    )
    .await?;

    let repository_url_parse_error_to_invalid_repository_url_refusal =
        |e: InputError| BuildRequestRefusal::InvalidRepositoryUrl {
            reason: e.to_string(),
        };
    let repository_url: RepositoryUrl = check_url_has_no_login(url)
        .and_then(|()| url.parse())
        .map_err(repository_url_parse_error_to_invalid_repository_url_refusal)?;

    let scope = load_project_allowed_hosts_and_repos(&state.web_db, project.id).await?;
    let clone_url = repository_url.git_connection_url();
    if check_repository_url_is_ssh(clone_url) && !repository_url_is_allowed(&scope, clone_url) {
        return Err(BuildRequestRefusal::SshRepositoryNotAllowed.into());
    }

    let (commit_hash, label) = match body.rev.as_deref() {
        Some(rev) => {
            let hash = hex_to_vec(rev)
                .ok()
                .filter(|h| h.len() == COMMIT_HASH_BYTES)
                .ok_or(BuildRequestRefusal::InvalidRev)?;
            (hash, rev.to_string())
        }
        None if !caller.allows_project_credentials_and_privileged_actions() => {
            return Err(BuildRequestRefusal::RevRequired.into());
        }
        None => {
            let git_ref = body.git_ref.as_deref();
            let hash = resolve_remote_ref(
                &state.db(),
                &project,
                &repository_url,
                git_ref,
                Some(&scope),
            )
            .await
                .map_err(|e| {
                    tracing::warn!(project_id = %project.id, error = %e, "reject build request because of failure to resolve git ref of repository");
                    SharedRefusal::repository_state_fetch_failed_from_git_source_error(&e)
                })?;
            (hash, git_ref.unwrap_or("HEAD").to_string())
        }
    };

    refuse_when_caches_full(&state.web_db, &state.0.config, project.id).await?;

    let tx = state.web_db.inner().begin().await?;

    let response = queue_build_request(
        &tx,
        &state.0.config,
        &project,
        &caller,
        BuildRequestSource {
            repository: repository_url.to_string(),
            commit_hash,
            commit_message: format!("Build request {url}@{label}"),
            target: body.target,
            input_overrides,
            run_options: None,
            base: None,
        },
    )
    .await?;

    tx.commit().await?;

    Ok(ok_json(response))
}
