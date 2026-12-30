/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use anyhow::Context;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::Response;
use gradient_core::ServerState;
use gradient_db::lookup::by_id;
use gradient_db::sbom::{SbomPurpose, load_release_inputs_with_permit, write_merged_sbom};
use gradient_sbom::{DocumentFields, SERVER_VERSION, write_cyclonedx_json};
use gradient_types::*;
use serde::Deserialize;

use super::BuildAccessContext;
use crate::access::{Caller, ProjectItemAccessRequirement};
use crate::api_spec::Binary;
use crate::authorization::{MaybeApiKey, MaybeUser};
use crate::error::{WebError, WebResult};
use crate::extractors::{DependencyClosurePermit, Path, Query};
use crate::resource::Resource;

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BuildSbomQuery {
    /// Add the packages that were only used to build the outputs. They have scope `excluded`. The default value is `false`.
    #[serde(default)]
    #[param(required = false)]
    pub build_dependencies: bool,
}

#[utoipa::path(
    get,
    path = "/builds/{build}/sbom",
    operation_id = "getBuildSbom",
    tag = "builds",
    summary = "Download the build's SBOM",
    description = "This endpoint can return the build's SBOM as CycloneDX 1.6 JSON. The document can list packages that the build outputs need at runtime and libraries compiled into them. Specify `build_dependencies=true` to also list build tools with scope `excluded`. The document can include property `gradient:complete`. The value can be `false` if Gradient can't determine everything about a package, for example because Gradient did not read a store path.",
    params(("build" = BuildJobId, Path), BuildSbomQuery),
    responses((status = OK, description = "CycloneDX SBOM", body = Binary, content_type = "application/vnd.cyclonedx+json"), WebError)
)]
pub async fn get_build_sbom(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(build): Path<BuildJobId>,
    Query(query): Query<BuildSbomQuery>,
    permit: DependencyClosurePermit,
) -> WebResult<Response> {
    let ctx = BuildAccessContext::load(
        &state.web_db,
        build,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let name = by_id::<EDerivation, _>(&state.web_db, ctx.build_job.derivation)
        .await?
        .map_or_else(|| build.to_string(), |derivation| derivation.name);
    let purpose = SbomPurpose::Build {
        build,
        include_build_dependencies: query.build_dependencies,
    };
    let mapping = &state.extensions.store_path_mapping;
    let permits = &state.memory.dependency_closure_permits;
    let acquire = async || DependencyClosurePermit::acquire(permits).await;
    let (input, _permit) =
        load_release_inputs_with_permit(&state.web_db, mapping, purpose, permit, acquire).await?;
    let input = input.ok_or_else(|| WebError::not_found(Resource::Build))?;
    let fields = DocumentFields {
        serial: build.into_inner(),
        document_version: 1,
        created: ctx.evaluation.created_at.and_utc(),
        draft: false,
        reason_for_missing: None,
        exchange_reason: None,
        server_version: SERVER_VERSION.into(),
    };
    let body = write_merged_sbom(input, move |bom| write_cyclonedx_json(bom, &fields)).await??;

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.cyclonedx+json")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}-sbom.cdx.json\""),
        )
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(body))
        .context("build response")
        .map_err(Into::<WebError>::into)
}
