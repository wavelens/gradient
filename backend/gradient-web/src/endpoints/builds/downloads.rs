/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{
    Caller, ProjectItemAccessRequirement, ProjectItemLocation, can_access_project_resource,
};
use crate::api_spec::Binary;
use crate::authorization::{
    ApiKeyContext, MaybeApiKey, MaybeUser, decode_download_token, encode_download_token,
    load_api_key_access,
};
use crate::client_ip::ClientIp;
use crate::error::{WebError, WebResult};
use crate::extractors::{Path, Query};
use crate::helpers::ok_json;
use crate::resource::Resource;
use crate::store_paths::original_text;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::lookup::by_id;
use gradient_storage::NarStore;
use gradient_storage::nar_extract::{ExtractError, Extracted, extract_path_from_reader};
use gradient_types::*;
use gradient_util::download_limit::DownloadLimit;
use serde::Deserialize;
use std::net::IpAddr;
use std::sync::Arc;

use super::BuildAccessContext;
use crate::endpoints::{acquire_file_download_slot, archive_headers, build_product_headers};
pub use gradient_api_types::BuildProduct;

fn relative_in_output(full: &str, output_root: &str) -> String {
    let prefix = format!("{}/", output_root);
    full.strip_prefix(&prefix)
        .map(str::to_owned)
        .unwrap_or_else(|| full.trim_start_matches('/').to_owned())
}

async fn collect_build_products(
    db: &WebDb,
    build_outputs: Vec<MDerivationOutput>,
) -> WebResult<Vec<BuildProduct>> {
    let output_ids: Vec<DerivationOutputId> = build_outputs.iter().map(|o| o.id).collect();
    if output_ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows = gradient_db::build_products::of_outputs(db, &output_ids).await?;
    Ok(rows.into_iter().map(BuildProduct::from).collect())
}

/// Outputs of a task with signing off can come from unapproved changes. Only people with a role in
/// the project get them.
pub(crate) async fn downloadable_outputs(
    db: &WebDb,
    caller: Caller<'_>,
    api_key: Option<&ApiKeyContext>,
    project: &MProject,
    task: &MTask,
    derivation: DerivationId,
) -> WebResult<Vec<MDerivationOutput>> {
    let outputs = gradient_db::derivation_outputs::of_derivation(db, derivation).await?;
    if task.sign_outputs {
        return Ok(outputs);
    }
    match can_access_project_resource(
        db,
        caller,
        api_key,
        project,
        ProjectItemLocation::ItemInTask {
            task: task.id,
            parent_exec_job: None,
        },
        ProjectItemAccessRequirement::ProjectMemberOnlyViewProject,
        Resource::Build,
    )
    .await
    {
        Ok(()) => return Ok(outputs),
        Err(refusal) if refusal.status() == StatusCode::NOT_FOUND => {}
        Err(error) => return Err(error),
    }

    let hashes: Vec<String> = outputs.iter().filter_map(|o| o.hash.clone()).collect();
    let private = gradient_db::graph::reachability::private_output_hashes(db, &hashes).await?;
    Ok(outputs
        .into_iter()
        .filter(|o| o.hash.as_ref().is_some_and(|hash| !private.contains(hash)))
        .collect())
}

pub(crate) async fn find_and_serve_file(
    db: &WebDb,
    nar_storage: &NarStore,
    (file_downloads, client_ip): (&DownloadLimit, IpAddr),
    project: ProjectId,
    build_outputs: Vec<MDerivationOutput>,
    filename: &str,
) -> WebResult<Option<Response>> {
    let output_ids: Vec<DerivationOutputId> = build_outputs.iter().map(|o| o.id).collect();
    if output_ids.is_empty() {
        return Ok(None);
    }

    let rows = gradient_db::build_products::of_outputs(db, &output_ids).await?;
    let output_hashes: Vec<String> = build_outputs
        .iter()
        .filter_map(|o| o.hash.clone())
        .collect();
    let highest_ranked_trusted_content_variant_by_store_path_hash =
        gradient_db::store_path_content_variant_reader_choice::highest_ranked_trusted_content_variant_by_store_path_hash_for_project(
            db,
            project,
            &output_hashes,
        )
        .await?;

    for product in rows
        .into_iter()
        .filter(|product| is_named(product, filename))
    {
        let Some(output) = build_outputs
            .iter()
            .find(|o| o.id == product.derivation_output)
        else {
            tracing::warn!(%filename, "build_product references unknown output");
            continue;
        };
        let Some(variant) = output
            .hash
            .as_ref()
            .and_then(|h| highest_ranked_trusted_content_variant_by_store_path_hash.get(h))
        else {
            tracing::debug!(%filename, "The project doesn't trust any content variant of this output.");
            continue;
        };

        let response = product_response(
            nar_storage,
            (file_downloads, client_ip),
            &product,
            output,
            &variant.nar_object_storage_key,
            filename,
        )
        .await?;
        if response.is_some() {
            return Ok(response);
        }
    }

    Ok(None)
}

fn is_named(product: &MBuildProduct, filename: &str) -> bool {
    let path_basename = std::path::Path::new(&product.path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    product.name == filename || path_basename == filename
}

async fn product_response(
    nar_storage: &NarStore,
    (file_downloads, client_ip): (&DownloadLimit, IpAddr),
    product: &MBuildProduct,
    output: &MDerivationOutput,
    nar_object_storage_key: &str,
    filename: &str,
) -> WebResult<Option<Response>> {
    let derivation = output.derivation;
    tracing::debug!(%derivation, %filename, product_path = %product.path, "Found matching build_product, fetching from NAR");

    let Some(output_path) = output.store_path() else {
        return Ok(None);
    };
    let output_root = output_path.full();
    let rel = relative_in_output(&product.path, &output_root);

    let slot = acquire_file_download_slot(file_downloads, client_ip).await?;
    let reader = match nar_storage.open_uncompressed(nar_object_storage_key).await {
        Ok(Some(reader)) => reader,
        Ok(None) => {
            tracing::warn!(%derivation, %filename, nar_object_storage_key, "NAR not found in nar_storage");
            return Ok(None);
        }
        Err(e) => {
            tracing::error!(%derivation, %filename, nar_object_storage_key, error = %e, "Failed to fetch NAR");
            return Err(anyhow::anyhow!("Failed to fetch NAR").into());
        }
    };

    match extract_path_from_reader(reader, &rel, slot).await {
        Ok(Extracted::File { contents, size, .. }) => {
            tracing::info!(%derivation, %filename, file_size = size, "Found the file to download");
            let headers = build_product_headers(filename, &product.subtype);

            Ok(Some(
                (
                    StatusCode::OK,
                    headers,
                    [(header::CONTENT_LENGTH, size)],
                    Body::from_stream(contents),
                )
                    .into_response(),
            ))
        }
        Ok(Extracted::Directory { tar_zst }) => {
            tracing::info!(%derivation, %filename, "Found the directory to download");
            let headers = archive_headers(&format!("{}.tar.zst", filename));

            Ok(Some(
                (StatusCode::OK, headers, Body::from_stream(tar_zst)).into_response(),
            ))
        }
        Err(ExtractError::NotFound) => {
            tracing::debug!(%derivation, %filename, %rel, "Path not found in NAR, trying next product");
            Ok(None)
        }
        Err(e) => {
            tracing::error!(%derivation, %filename, %rel, error = %e, "Failed to extract path from NAR");
            Err(anyhow::anyhow!("Failed to extract path from NAR").into())
        }
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DownloadQuery {
    token: Option<String>,
}

#[utoipa::path(
    get,
    path = "/builds/{build}/downloads",
    operation_id = "getBuildDownloads",
    tag = "builds",
    summary = "List build artefacts",
    description = "Returns downloadable artefacts declared in the build's\n`nix-support/hydra-build-products` file. Each entry has a file type,\nfilename, Nix store path, and file size in bytes.\n\nAccessible without authentication when the owning project is public. Files of a task with signing off are only listed for callers with a role in the project.\n\n**Access:** Members of any project with a build of the same derivation can read this list, unless `trust.isolateProjects` is on. See `docs/src/concepts/overview.md#shared-builds`.",
    params(("build" = BuildJobId, Path)),
    responses((status = OK, description = "Build artefacts", body = Vec<BuildProduct>), WebError)
)]
pub async fn get_build_downloads(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(build_id): Path<BuildJobId>,
) -> WebResult<Json<BaseResponse<Vec<BuildProduct>>>> {
    let ctx = BuildAccessContext::load(
        &state.web_db,
        build_id,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;

    let build_outputs = downloadable_outputs(
        &state.web_db,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        &ctx.project,
        &ctx.task,
        ctx.build_job.derivation,
    )
    .await?;

    let mapper = state.project_mapper(ctx.project.id).await?;
    let products = collect_build_products(&state.web_db, build_outputs)
        .await?
        .into_iter()
        .map(|product| BuildProduct {
            path: original_text(&mapper, product.path),
            ..product
        })
        .collect::<Vec<_>>();

    Ok(ok_json(products))
}

#[utoipa::path(
    get,
    path = "/builds/{build}/download-token",
    operation_id = "getBuildDownloadToken",
    tag = "builds",
    summary = "Generate a short-lived download token",
    description = "Returns a signed JWT that is valid for **1 hour** and grants access to all\nartefact downloads for the specified build. Pass it as `?token=<value>` on\n`GET /builds/{build}/download/{filename}` to share a link without exposing\nlong-lived credentials.\n\nRequires a signed-in caller who can read the build. Each download checks\nagain that the creator of the token can still read the build.",
    params(("build" = BuildJobId, Path)),
    responses((status = OK, description = "Download token", body = String, content_type = "application/json"), WebError)
)]
pub async fn get_build_download_token(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(build_id): Path<BuildJobId>,
) -> WebResult<Json<BaseResponse<String>>> {
    let ctx = BuildAccessContext::load(
        &state.web_db,
        build_id,
        Caller::User(&user),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;

    let token = encode_download_token(
        &state.jwt_secret,
        ctx.build_job.derivation,
        ctx.build_job.evaluation,
        &user,
        api_key.as_ref().and_then(|key| key.api_key_id),
    )
    .map_err(|_| WebError::failed_to_generate_token())?;

    Ok(ok_json(token))
}

async fn load_build_from_token(
    db: &WebDb,
    jwt_secret: &SecretString,
    build_id: BuildJobId,
    token: &str,
) -> WebResult<(BuildAccessContext, MUser, Option<ApiKeyContext>)> {
    let refused = || WebError::not_found(Resource::Build);
    let claims = decode_download_token(jwt_secret, token).ok_or_else(refused)?;
    let mut user = by_id::<EUser, _>(db, claims.user_id)
        .await?
        .filter(|user| user.active)
        .ok_or_else(refused)?;
    let api_key = match claims.api_key_id {
        Some(id) => {
            let key = by_id::<EApi, _>(db, id)
                .await?
                .filter(|key| key.is_usable_at(gradient_types::now()))
                .ok_or_else(refused)?;
            let owner = key.owner().ok_or_else(refused)?;
            Some(load_api_key_access(db, &key, owner).await?)
        }
        None => None,
    };
    user.superuser &= claims.can_use_superuser
        && api_key
            .as_ref()
            .is_none_or(|key| key.may_use_owner_superuser_rights_for_method(&Method::GET));

    let ctx = BuildAccessContext::load(
        db,
        build_id,
        Caller::User(&user),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    if claims.derivation != ctx.build_job.derivation
        || claims.evaluation != ctx.build_job.evaluation
    {
        return Err(refused());
    }
    Ok((ctx, user, api_key))
}

#[utoipa::path(
    get,
    path = "/builds/{build}/download/{filename}",
    operation_id = "downloadBuildArtefact",
    tag = "builds",
    summary = "Download build artefact",
    description = "Streams a build artefact. When the build product is a regular file the\nresponse carries the file's contents and a `Content-Type` derived from\nthe extension. When the build product points to a directory inside the\noutput, the response is a zstd-compressed tar archive of the subtree;\n`Content-Type` is `application/zstd` and `Content-Disposition`'s\n`filename` ends in `.tar.zst`. Clients should rely on the\n`Content-Disposition` header for the suggested filename in either case.\n\nAccess is granted when **any** of the following is satisfied:\n1. The owning project is public - no credentials required.\n2. `?token=<download_token>` - a short-lived per-build token from\n   `GET /builds/{build}/download-token` (1 h validity, safe to embed in URLs).\n3. `jwt_token` cookie or `Authorization: Bearer` header and the caller is a\n   member of the owning project, or of any project with a build of the\n   same derivation unless `trust.isolateProjects` is on.\n\nFiles of a task with signing off require a role in the project.",
    params(("build" = BuildJobId, Path), ("filename" = String, Path), DownloadQuery),
    responses((status = OK, description = "File contents (regular file) or zstd-compressed tar archive (directory).", content((Binary = "application/octet-stream"), (Binary = "application/zstd"))), WebError)
)]
pub async fn get_build_download(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(ClientIp(client_ip)): Extension<ClientIp>,
    Path((build_id, filename)): Path<(BuildJobId, String)>,
    Query(query): Query<DownloadQuery>,
) -> Result<Response, WebError> {
    let (ctx, user, api_key) = match query.token {
        Some(token) => {
            let (ctx, user, api_key) =
                load_build_from_token(&state.web_db, &state.jwt_secret, build_id, &token).await?;
            (ctx, Some(user), api_key)
        }
        None => {
            let ctx = BuildAccessContext::load(
                &state.web_db,
                build_id,
                Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
                api_key.as_ref(),
                ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
            )
            .await?;
            (ctx, maybe_user, api_key.0)
        }
    };

    let build_outputs = downloadable_outputs(
        &state.web_db,
        Caller::from_user_and_api_key(&user, api_key.as_ref()),
        api_key.as_ref(),
        &ctx.project,
        &ctx.task,
        ctx.build_job.derivation,
    )
    .await?;

    find_and_serve_file(
        &state.web_db,
        &state.nar_storage,
        (&state.memory.file_downloads, client_ip),
        ctx.project.id,
        build_outputs,
        &filename,
    )
    .await?
    .ok_or_else(|| WebError::not_found(Resource::File))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_in_output_strips_prefix() {
        let full = "/nix/store/abc123-pkg/image.iso";
        let root = "/nix/store/abc123-pkg";
        assert_eq!(relative_in_output(full, root), "image.iso");
    }

    #[test]
    fn relative_in_output_fallback_on_no_prefix() {
        let full = "/other/path/image.iso";
        let root = "/nix/store/abc123-pkg";
        assert_eq!(relative_in_output(full, root), "other/path/image.iso");
    }
}
