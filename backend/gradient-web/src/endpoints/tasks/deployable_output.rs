/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::api_spec::TaskPath;
use crate::error::{WebError, WebResult};
use crate::extractors::Query;
use crate::helpers::ok_json;
use crate::scope::{Readable, TaskScope};
use axum::Json;
use gradient_api_types::{CommitAttributeEvaluation, DeployableOutput};
use gradient_db::evaluations::newest_finished_build::{BranchCommitEvaluation, load_branch_runs};
use gradient_entity::build::BuildStatus;
use gradient_types::input::vec_to_hex;
use gradient_types::{BaseResponse, StorePathMapper};
use serde::Deserialize;

#[derive(Deserialize, Debug, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DeployableBuildsQuery {
    /// An attribute path without wildcards (e.g. `nixosConfigurations.web.config.system.build.toplevel`). Quote segments that contain dots.
    pub attribute: String,
    /// Branch name without `refs/heads/`, for example `main`.
    pub branch: String,
}

fn commit_attribute_evaluation(
    mapper: &StorePathMapper,
    run: BranchCommitEvaluation,
) -> CommitAttributeEvaluation {
    CommitAttributeEvaluation {
        store_path: run.store_path().map(|path| mapper.outbound(&path).full()),
        evaluation: run.evaluation,
        evaluation_status: run.evaluation_status,
        commit: vec_to_hex(&run.commit),
        build_status: run.build_status.map(BuildStatus::for_api),
    }
}

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/deployable-builds",
    operation_id = "getLatestDeployableOutput",
    tag = "tasks",
    summary = "Get the newest output to deploy",
    description = "For one attribute, return the latest run on the branch and the latest run where the build of this attribute completed. Runs from pull requests, tags, other branches or pinned commits never count. Failed or incomplete new runs never hide an older completed build. `newer_run_in_progress` is true while a commit newer than the deployable one has no finished evaluation or build. Machines that use pull deployment read this field.",
    params(TaskPath, DeployableBuildsQuery),
    responses((status = OK, description = "Newest run and newest deployable output", body = DeployableOutput), WebError)
)]
pub async fn get_latest_deployable_output(
    TaskScope { task, db, .. }: TaskScope<Readable>,
    Query(params): Query<DeployableBuildsQuery>,
) -> WebResult<Json<BaseResponse<DeployableOutput>>> {
    let found = load_branch_runs(&db.web_db, task.id, &params.branch, &params.attribute).await?;
    let mapper = db.project_mapper(task.project).await?;

    Ok(ok_json(DeployableOutput {
        newest: found
            .newest
            .map(|run| commit_attribute_evaluation(&mapper, run)),
        deployable: found
            .deployable
            .map(|run| commit_attribute_evaluation(&mapper, run)),
        newer_run_in_progress: found.newer_run_in_progress,
    }))
}
