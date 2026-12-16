/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{Caller, ProjectItemAccessRequirement};
pub use gradient_api_types::{
    ComparedEvaluation, EvaluationFailureSummary, FailedAttributeReport, FailedBuildSummary,
};
mod analysis;

use crate::authorization::{MaybeApiKey, MaybeUser};
use crate::error::{WebError, WebResult};
use crate::extractors::Path;
use crate::helpers::ok_json;
use crate::store_paths::original_text;
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_db::evaluations::failed_attributes::{FailedAttribute, failed_attributes};
use gradient_db::lookup::{by_id, by_ids};
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::input::vec_to_hex;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr};
use std::collections::HashMap;
use std::sync::Arc;

pub use self::analysis::PackageCounts;
use self::analysis::{Baseline, EvaluationGraph, Failure, Package};
use super::EvalAccessContext;

const FAILURES_SHOWN: usize = 100;
const BLOCKED_SHOWN: usize = 20;
const FIXED_SHOWN: usize = 100;
const UNFINISHED_SHOWN: usize = 100;

fn failed_attribute_report_from_row_and_newly_failing_flag(
    failed: FailedAttribute,
    newly_failing: bool,
) -> FailedAttributeReport {
    FailedAttributeReport {
        attr: failed.attr,
        message: failed.message,
        newly_failing,
    }
}

struct LoadedEvaluation {
    graph: EvaluationGraph,
    build_jobs: HashMap<DerivationId, BuildJobId>,
    failed_attributes: Vec<FailedAttribute>,
}

#[utoipa::path(
    get,
    path = "/evals/{evaluation}/summary",
    operation_id = "getEvaluationSummary",
    tag = "evals",
    summary = "Summarise what went wrong in an evaluation",
    description = "Returns the builds that failed themselves, each with the packages it\nblocks, the attributes that failed to evaluate, and the packages fixed\nsince the previous evaluation. A build that only failed because a\ndependency failed is not listed; it is counted under the build that\ncaused it.\n\n`newly_failing` and `fixed` compare against the evaluation of `compared_with`. That evaluation is the most recent previous evaluation that wasn't aborted. `compared_with` is `null`, all `newly_failing` are `false` and `fixed` is empty when no such evaluation is present. Exec entry points don't count as packages. Exec jobs report them. Finished evaluations report each build with the status that build had at the end of the evaluation. That status doesn't change. Later evaluations that retry or rebuild the same shared build don't change that status. Builds that don't complete by that point count as cancelled and unfinished. Use `unfinished_attributes` to get up to 100 package names with a build that hasn't finished. Use `packages.unfinished` to get the total count.",
    params(("evaluation" = EvaluationId, Path)),
    responses((status = OK, description = "Failure summary of the evaluation.", body = EvaluationFailureSummary), WebError)
)]
pub async fn get_evaluation_summary(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Path(evaluation_id): Path<EvaluationId>,
) -> WebResult<Json<BaseResponse<EvaluationFailureSummary>>> {
    let ctx = EvalAccessContext::load(
        &state.web_db,
        evaluation_id,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
    )
    .await?;
    let db = &state.web_db;
    let loaded = LoadedEvaluation::load(db, &ctx.evaluation).await?;
    let compared = compared_evaluation(db, ctx.evaluation.previous).await?;
    let baseline = compared.as_ref().map(|(_, baseline)| baseline);
    let failures = analysis::failures(&loaded.graph, baseline);
    let fixed = baseline.map_or_else(Vec::new, |before| analysis::fixed(&loaded.graph, before));

    Ok(ok_json(EvaluationFailureSummary {
        packages: analysis::package_counts(&loaded.graph),
        failures_total: failures.len(),
        failures: failed_builds(
            db,
            &state.project_mapper(ctx.project_id).await?,
            &loaded,
            failures,
        )
        .await?,
        failed_attributes: failed_attribute_reports(loaded.failed_attributes, baseline),
        fixed_total: fixed.len(),
        fixed: fixed.into_iter().take(FIXED_SHOWN).collect(),
        compared_with: compared.map(|(evaluation, _)| evaluation),
        unfinished_attributes: analysis::unfinished_package_attributes(&loaded.graph)
            .into_iter()
            .take(UNFINISHED_SHOWN)
            .collect(),
    }))
}

impl LoadedEvaluation {
    async fn load<C: ConnectionTrait>(db: &C, evaluation: &MEvaluation) -> Result<Self, DbErr> {
        let jobs = gradient_db::build_jobs::of_evaluation(db, evaluation.id).await?;
        let shared = shared_builds(db, &jobs).await?;
        let statuses: HashMap<DerivationId, BuildStatus> = jobs
            .iter()
            .filter_map(|j| {
                let build = shared.get(&j.derivation_build)?;
                Some((
                    j.derivation,
                    gradient_db::build_jobs::build_status(j, build),
                ))
            })
            .collect();
        let evaluation = evaluation.id;
        let packages = gradient_db::entry_points::of_evaluation(db, evaluation)
            .await?
            .into_iter()
            .filter(|e| e.exec.is_none() && statuses.contains_key(&e.derivation))
            .map(|e| Package {
                attr: e.eval,
                derivation: e.derivation,
            })
            .collect();

        Ok(Self {
            graph: EvaluationGraph {
                statuses,
                edges: gradient_db::graph::layers::eval_dependency_edges(db, evaluation).await?,
                packages,
            },
            build_jobs: jobs.iter().map(|j| (j.derivation, j.id)).collect(),
            failed_attributes: failed_attributes(db, evaluation).await?,
        })
    }
}

async fn shared_builds<C: ConnectionTrait>(
    db: &C,
    jobs: &[MBuildJob],
) -> Result<HashMap<DerivationBuildId, MDerivationBuild>, DbErr> {
    let ids: Vec<DerivationBuildId> = jobs.iter().map(|j| j.derivation_build).collect();
    by_ids::<EDerivationBuild, _>(db, &ids).await
}

async fn compared_evaluation<C: ConnectionTrait>(
    db: &C,
    previous: Option<EvaluationId>,
) -> Result<Option<(ComparedEvaluation, Baseline)>, DbErr> {
    let mut next = previous;
    let evaluation = loop {
        let Some(id) = next else {
            return Ok(None);
        };
        let Some(evaluation) = by_id::<EEvaluation, _>(db, id).await? else {
            return Ok(None);
        };
        if evaluation.status != EvaluationStatus::Aborted {
            break evaluation;
        }
        next = evaluation.previous;
    };
    let previous = evaluation.id;
    let commit = by_id::<ECommit, _>(db, evaluation.commit)
        .await?
        .map(|c| vec_to_hex(&c.hash))
        .unwrap_or_default();
    let loaded = LoadedEvaluation::load(db, &evaluation).await?;
    let failed = loaded
        .failed_attributes
        .into_iter()
        .map(|f| f.attr)
        .collect();

    Ok(Some((
        ComparedEvaluation {
            id: previous,
            commit,
        },
        Baseline::of(&loaded.graph, failed),
    )))
}

async fn failed_builds<C: ConnectionTrait>(
    db: &C,
    mapper: &StorePathMapper,
    loaded: &LoadedEvaluation,
    failures: Vec<Failure>,
) -> Result<Vec<FailedBuildSummary>, DbErr> {
    let shown: Vec<Failure> = failures.into_iter().take(FAILURES_SHOWN).collect();
    let derivations: HashMap<DerivationId, MDerivation> =
        by_ids::<EDerivation, _>(db, &shown.iter().map(|f| f.derivation).collect::<Vec<_>>())
            .await?;

    Ok(shown
        .into_iter()
        .filter_map(|failure| {
            let derivation = derivations.get(&failure.derivation)?;

            Some(FailedBuildSummary {
                build_id: *loaded.build_jobs.get(&failure.derivation)?,
                name: derivation.name.clone(),
                derivation_path: original_text(mapper, derivation.drv_path()),
                architecture: derivation.architecture.clone(),
                status: failure.status,
                attributes: failure.attributes,
                blocked_total: failure.blocked.len(),
                blocked: failure.blocked.into_iter().take(BLOCKED_SHOWN).collect(),
                newly_failing: failure.newly_failing,
            })
        })
        .collect())
}

fn failed_attribute_reports(
    failed: Vec<FailedAttribute>,
    baseline: Option<&Baseline>,
) -> Vec<FailedAttributeReport> {
    failed
        .into_iter()
        .map(|f| {
            let newly_failing = baseline.is_some_and(|before| !before.broken.contains(&f.attr));
            failed_attribute_report_from_row_and_newly_failing_flag(f, newly_failing)
        })
        .collect()
}
