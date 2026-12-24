/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! A report request reads the logs of every failed build. The request needs a login even where
//! anonymous viewing is on.

use crate::access::{Caller, ProjectItemAccessRequirement, can_view_project_people};
use crate::api_spec::Binary;
use crate::extractors::{Path, Query};
use anyhow::Context;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::{Extension, body::Body};
use gradient_core::ServerState;
use gradient_db::dashboard::{Viewer, readable_cache_ids};
use gradient_report::{ExportAccess, ReportContext, ReportOptions, generate_report};
use gradient_types::MUser;
use gradient_types::ids::EvaluationId;
use gradient_types::permissions::{Permission, mask_grants};
use serde::Deserialize;
use tokio_util::io::ReaderStream;

use super::EvalAccessContext;
use super::refusal::EvaluationRefusal;
use super::report_limits_and_permits::ReportLimit;
use crate::authorization::MaybeApiKey;
use crate::error::{WebError, WebResult};
use crate::resource::Resource;

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ReportQuery {
    anonymize_identities: Option<bool>,
    anonymize_packages: Option<bool>,
    include_logs: Option<bool>,
    include_instance: Option<bool>,
    include_exec: Option<bool>,
}

impl ReportQuery {
    fn options(&self) -> ReportOptions {
        ReportOptions {
            anonymize_identities: self.anonymize_identities.unwrap_or(true),
            anonymize_packages: self.anonymize_packages.unwrap_or(false),
            include_logs: self.include_logs.unwrap_or(true),
            include_instance: self.include_instance.unwrap_or(true),
            include_exec: self.include_exec.unwrap_or(false),
        }
    }
}

/// The worker and upstream cache sections cover more than the evaluation. They need the
/// `ManageWorkers` permission for worker settings.
pub(crate) fn report_requires_manage_workers(opts: &ReportOptions) -> bool {
    opts.include_instance
}

#[utoipa::path(
    get,
    path = "/evals/{evaluation}/report",
    operation_id = "getEvaluationReport",
    tag = "evals",
    summary = "Download an evaluation diagnostic report",
    description = "Exports the evaluation, the workers and caches that explain it and the\nlogs of its failed builds as a SQLite database for a bug report. Open it\nwith any SQLite client or with the `gradient-report` inspector.\n\nThe export has the direct dependencies of the evaluation's derivations\nand the paths of their outputs. `blocking_deps` and `missing_runtime_deps`\ncan be calculated again from the file alone.\n\nEven public projects require a login, because the report can read the logs\nof every failed build. The evaluation needs `ViewProject`. API keys need\n`ViewProject` for the project too, even when the project is public.\n\n`include_instance` also requires `ManageWorkers`. Members get the workers\nand upstream caches of their own project and signatures only of its caches\nand of caches that they can read. Data of the whole server is only for\nsuperusers: all registered workers, statistics for all upstream caches,\ntimings of graph messages and the scheduler's worker comparison. The table\n`report_manifest` lists the scope and the left out parts of each table.\n\nWith anonymisation, tokens take the place of names. Tokens differ per\nreport. IDs and Nix store hashes stay unchanged, so two reports of one\nevaluation still match. Build logs use the same tokens. Names under 3\ncharacters remain in the logs. Reports for\nusers who aren't members of the project always replace person names,\nworker names, addresses and secret names with tokens.\n\nA log keeps its last 2 MiB. The total size of all logs is at most 32 MiB.\nOne user can create one report at a time and one server two. Requests\nabove that limit return `429`.\n\nThe defaults below apply to omitted parameters. The web dialog always\nsends every option.",
    params(("evaluation" = EvaluationId, Path), ReportQuery),
    responses((status = OK, description = "SQLite report", body = Binary, content_type = "application/vnd.sqlite3"), WebError)
)]
pub async fn get_evaluation_report(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(report_limit): Extension<Arc<ReportLimit>>,
    Path(evaluation_id): Path<EvaluationId>,
    Query(query): Query<ReportQuery>,
) -> WebResult<Response> {
    let (user_id, superuser) = (user.id, user.superuser);
    let maybe_user = Some(user);
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx = EvalAccessContext::load(
        &state.web_db,
        evaluation_id,
        caller,
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    if api_key
        .as_ref()
        .is_some_and(|key| !mask_grants(key.project_mask(ctx.project_id), Permission::ViewProject))
    {
        return Err(WebError::not_found(Resource::Evaluation));
    }
    let mut opts = query.options();
    opts.anonymize_identities |=
        !can_view_project_people(&state.web_db, caller, api_key.as_ref(), ctx.project_id).await?;

    if report_requires_manage_workers(&opts) {
        let allowed = crate::access::has_permission(
            &state.web_db,
            user_id,
            ctx.project_id,
            Permission::ManageWorkers,
            api_key.as_ref(),
        )
        .await?;

        if !allowed {
            return Err(EvaluationRefusal::ManageWorkersRequired.into());
        }
    }

    let _permit = report_limit.try_take_permit(user_id)?;
    let readable_caches = match api_key.as_ref() {
        Some(_) => Vec::new(),
        None => {
            let viewer = Viewer {
                user: user_id,
                public_listing: state.config.server.public_listing,
            };
            readable_cache_ids(&state.web_db, viewer).await?
        }
    };
    let file = tempfile::NamedTempFile::new().context("create report file")?;

    let mapper = state.project_mapper(ctx.project_id).await?;
    let report_ctx = ReportContext {
        logs: state.log_storage.as_ref(),
        config: &state.config,
        mapper: &mapper,
    };

    generate_report(
        state.web_db.inner(),
        &report_ctx,
        ExportAccess {
            evaluation: evaluation_id.into_inner(),
            project: ctx.project_id.into_inner(),
            superuser,
            readable_caches: readable_caches.into_iter().map(Into::into).collect(),
        },
        opts,
        file.path(),
    )
    .await
    .context("generate report")?;

    let report = tokio::fs::File::from_std(file.reopen().context("open report file")?);
    let size = report.metadata().await.context("read report size")?.len();

    let filename = report_filename(evaluation_id);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.sqlite3")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_LENGTH, size)
        .body(Body::from_stream(ReaderStream::new(report)))
        .context("build response")
        .map_err(Into::into)
}

fn report_filename(evaluation: EvaluationId) -> String {
    let id = evaluation.to_string();
    let short = id.split('-').next().unwrap_or(&id);
    format!(
        "gradient-report-{short}-{}.db",
        gradient_types::now().format("%Y-%m-%d")
    )
}
