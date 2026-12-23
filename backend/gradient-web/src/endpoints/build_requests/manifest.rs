/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::caller::BuildCaller;
use super::refusal::BuildRequestRefusal;
use crate::access::{ProjectAccess, load_project};
use crate::authorization::MaybeApiKey;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::ok_json;
use crate::permissions::Permission;
use crate::scope::{RequestUser as _, WorkCaller};
use anyhow::Context;
use axum::Extension;
use axum::extract::{Json, State};
use chrono::Duration;
pub use gradient_api_types::{ManifestRequest, ManifestResponse};
use gradient_core::ServerState;
use gradient_types::constants::UPLOAD_SESSION_TTL;
use gradient_types::ids::UploadSessionId;
use gradient_types::input::{check_manifest_path, decode_blake3_hex};
use gradient_types::{BaseResponse, MUploadSession, now};
use std::collections::HashSet;
use std::sync::Arc;

#[utoipa::path(
    post,
    path = "/build-requests/manifest",
    operation_id = "postBuildRequestManifest",
    tag = "build-requests",
    summary = "Submit a build-request file manifest",
    description = "Step 1 of the `gradient build` flow. Posts the list of git-tracked files\nin the working tree, each addressed by BLAKE3 content hash. The server\nreturns an `UploadSession` plus the subset of hashes it does not yet\nhave on disk; the client uploads those via `POST\n/build-requests/{session}/blobs` and then finalises with `POST\n/build-requests/{session}/dispatch`.\n\nThe combined `size` of all files must not exceed `MAX_BUILD_REQUEST_SIZE`\n(20 MiB). Paths must be relative, free of `.`/`..` components, free of\nnull bytes, and unique within the manifest.",
    request_body = ManifestRequest,
    responses((status = OK, description = "Session created", body = ManifestResponse), WebError)
)]
pub async fn post_manifest(
    state: State<Arc<ServerState>>,
    sender: WorkCaller,
    Extension(api_key): Extension<MaybeApiKey>,
    JsonBody(body): JsonBody<ManifestRequest>,
) -> WebResult<Json<BaseResponse<ManifestResponse>>> {
    let project = load_project(
        &state.0.db(),
        sender.caller(api_key.as_ref()),
        api_key.as_ref(),
        body.project.clone(),
        ProjectAccess::Require {
            permission: Permission::TriggerEvaluation,
            reject_managed: false,
        },
    )
    .await?;

    if body.files.is_empty() {
        return Err(BuildRequestRefusal::ManifestEmpty.into());
    }

    let max_source_upload_size = state.0.config.http.max_source_upload_size.get();
    let mut total: i64 = 0;
    let mut seen_paths: HashSet<&str> = HashSet::with_capacity(body.files.len());
    let mut hashes: Vec<Vec<u8>> = Vec::with_capacity(body.files.len());

    for entry in &body.files {
        check_manifest_path(&entry.path)?;
        if !seen_paths.insert(entry.path.as_str()) {
            return Err(BuildRequestRefusal::DuplicateManifestPath {
                path: entry.path.clone(),
            }
            .into());
        }

        if entry.size < 0 {
            return Err(BuildRequestRefusal::NegativeFileSize {
                path: entry.path.clone(),
            }
            .into());
        }

        total = total
            .checked_add(entry.size)
            .ok_or(BuildRequestRefusal::ManifestSizeOverflow)?;

        if (total as u128) > max_source_upload_size as u128 {
            return Err(BuildRequestRefusal::ManifestTooLarge {
                limit: max_source_upload_size,
            }
            .into());
        }

        hashes.push(decode_blake3_hex(&entry.hash)?);
    }

    let unique_hashes: Vec<Vec<u8>> = {
        let mut seen = HashSet::new();
        hashes
            .iter()
            .filter(|h| seen.insert((*h).clone()))
            .cloned()
            .collect()
    };

    let now_ts = now();
    let existing_set: HashSet<Vec<u8>> = gradient_db::build_request_blobs::mark_stored_as_used(
        &state.web_db,
        project.id,
        unique_hashes.clone(),
        now_ts,
    )
    .await?
    .into_iter()
    .collect();

    let missing_hex: Vec<String> = unique_hashes
        .iter()
        .filter(|h| {
            !caller.allows_project_credentials_and_privileged_actions()
                || !existing_set.contains(*h)
        })
        .map(hex::encode)
        .collect();

    let manifest_value = serde_json::to_value(&body.files).context("serialise manifest")?;

    let missing_value = serde_json::to_value(&missing_hex).context("serialise missing list")?;

    let session_id = UploadSessionId::now_v7();
    let expires_at =
        now_ts + Duration::from_std(UPLOAD_SESSION_TTL).context("invalid UPLOAD_SESSION_TTL")?;

    gradient_db::upload_sessions::insert(
        &state.web_db,
        MUploadSession {
            id: session_id,
            project: project.id,
            manifest: manifest_value,
            missing: missing_value,
            total_size: total,
            created_at: now_ts,
            expires_at,
            ..Default::default()
        },
    )
    .await?;

    Ok(ok_json(ManifestResponse {
        session: session_id,
        missing: missing_hex,
    }))
}
