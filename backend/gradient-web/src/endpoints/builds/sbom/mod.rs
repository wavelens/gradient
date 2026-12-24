/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{Caller, ProjectItemAccessRequirement};
mod document;

use crate::extractors::{DependencyClosurePermit, Path};
use anyhow::Context;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::Response;
use gradient_core::ServerState;
use gradient_db::graph::runtime_closure::runtime_closure_reachable;
use gradient_db::graph::sbom::{
    add_extra_cached_paths_with_references, build_outputs, derivation_names,
    load_derivation_dependencies, with_referenced_paths,
};
use gradient_db::lookup::by_id;
use gradient_db::store_path_content_variant_reader_choice::StorePathContentVariantReader;
use gradient_types::input::vec_to_hex;
use gradient_types::*;
use std::collections::HashSet;
use std::sync::Arc;

use self::document::{SbomInput, component_hashes, cyclonedx, with_original_hashes};
use super::BuildAccessContext;
use crate::api_spec::Binary;
use crate::authorization::{MaybeApiKey, MaybeUser};
use crate::error::{WebError, WebResult};
use crate::lookup::require;

#[utoipa::path(
    get,
    path = "/builds/{build}/sbom",
    operation_id = "getBuildSbom",
    tag = "builds",
    summary = "Download the build's SBOM",
    description = "The endpoint can return CycloneDX 1.6 JSON for the build outputs and all store paths\nneeded to build them. Paths outside the runtime closure of the outputs carry scope\n`excluded`. Licenses come from `meta.license`. They're known only for entry points.\nDerivations without a known output path appear under their `.drv` path. Gradient can\nmark the document with `incomplete` when a runtime path is absent from the cache or\nGradient did not record the derivation inputs.",
    params(("build" = BuildJobId, Path)),
    responses((status = OK, description = "CycloneDX SBOM", body = Binary, content_type = "application/vnd.cyclonedx+json"), WebError)
)]
pub async fn get_build_sbom(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(build_id): Path<BuildJobId>,
    _permit: DependencyClosurePermit,
) -> WebResult<Response> {
    let ctx = BuildAccessContext::load(
        &state.web_db,
        build_id,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let job = &ctx.build_job;
    let evaluation = require::<EEvaluation>(&state.web_db, job.evaluation).await?;
    let name = by_id::<EDerivation, _>(&state.web_db, job.derivation)
        .await?
        .map_or_else(|| build_id.to_string(), |d| d.name);
    let commit = by_id::<ECommit, _>(&state.web_db, evaluation.commit)
        .await?
        .map(|c| vec_to_hex(&c.hash));

    let roots = build_outputs(&state.web_db, evaluation.id, job.derivation).await?;
    let seeds: Vec<String> = roots.iter().map(|root| root.hash.clone()).collect();
    let reader = StorePathContentVariantReader::Project(ctx.project.id);
    let runtime = runtime_closure_reachable(&state.web_db, reader.clone(), &seeds).await?;
    let runtime = with_referenced_paths(&state.web_db, reader.clone(), runtime).await?;
    let runtime_path_hashes = component_hashes(&roots, &runtime).into_iter().collect();
    let graph = load_derivation_dependencies(&state.web_db, job.derivation).await?;
    let reached = add_extra_cached_paths_with_references(
        &state.web_db,
        reader,
        runtime,
        &graph.output_hashes(),
    )
    .await?;
    let named_by_graph: HashSet<String> = graph.output_hashes().into_iter().collect();
    let unnamed: Vec<String> = component_hashes(&roots, &reached)
        .into_iter()
        .filter(|hash| !named_by_graph.contains(hash))
        .collect();
    let names = derivation_names(&state.web_db, &unnamed).await?;

    let input = SbomInput {
        subject: name.clone(),
        serial: build_id,
        commit,
        created_at: evaluation.created_at,
        roots,
        reached,
        names,
        runtime_path_hashes,
        graph,
    };
    let mapper = state.project_mapper(ctx.project.id).await?;
    let body = serde_json::to_vec_pretty(&cyclonedx(&with_original_hashes(input, &mapper)))
        .context("serialize sbom")?;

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
