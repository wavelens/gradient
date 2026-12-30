/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub(crate) mod answers;
pub(crate) mod lock_file_preview;
pub(crate) mod multipart_upload;
mod package_origins;
pub(crate) mod published;
pub(crate) mod release_summary;
pub(crate) mod sbom;
pub(crate) mod sbom_page;

use std::sync::Arc;

use axum::extract::State;
use axum::{Extension, Json};
use gradient_api_types::{
    DeletedResponse, ReleasePatchRequest, ReleaseRequest, ReleaseSummary, UnlistedReasonRequest,
};
use gradient_ci::product_releases::{self, RefusedChangeError};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::product_releases::{created_release_ids, release_ids_for_build_job_package};
use gradient_scheduler::Scheduler;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;

use self::release_summary::{build_release_summaries, build_release_summary};
use super::builds::BuildAccessContext;
use super::evals::EvalAccessContext;
use super::products::{ProductAccessContext, build_product_audit_metadata_json};
use crate::access::{Caller, ProjectItemAccessRequirement, can_view_project_people};
use crate::api_spec::TaskPath;
use crate::audit::Audit;
use crate::authorization::{ApiKeyContext, MaybeApiKey, MaybeUser};
use crate::error::{ErrorCode, WebError, WebResult};
use crate::extractors::{JsonBody, Path};
use crate::helpers::ok_json;
use crate::lookup::require;
use crate::permissions::Permission;
use crate::refusal::{Change, SharedRefusal};
use crate::resource::Resource;
use crate::scope::{RequiresOrJobToken, TaskScope, can};

pub(crate) const EDIT_PRODUCTS: ProjectItemAccessRequirement =
    ProjectItemAccessRequirement::IncludesPermission(Permission::EditProducts);
pub(crate) const READ: ProjectItemAccessRequirement =
    ProjectItemAccessRequirement::PublicProjectOrCanViewProject;

impl From<RefusedChangeError> for WebError {
    fn from(refusal: RefusedChangeError) -> Self {
        use RefusedChangeError::*;
        let message = refusal.to_string();
        match refusal {
            BuildRequestTask
            | EmptyField(_)
            | TooManyEntries(_)
            | InvalidText(_)
            | InvalidProductName
            | InvalidVersion
            | MergeQueueBranch
            | PackageNotInEvaluation(_)
            | ReasonRequired
            | ReasonWithoutBuildChange => Self::BadRequest(ErrorCode::INPUT_VALIDATION, message),
            ProductNotFound => Self::not_found(Resource::Product),
            ReleaseNotFound => Self::not_found(Resource::Release),
            EvaluationNotFound => Self::not_found(Resource::Evaluation),
            ManagedProduct => SharedRefusal::StateManaged(Change::Modify, Resource::Product).into(),
            ExistingVersion { release, .. } => Self::ExistingRelease(message, release),
            ExistingProductName(_) => Self::Conflict(ErrorCode::ALREADY_EXISTS, message),
            EvaluationNotReleaseReady
            | EvaluationNotFinished
            | PackagesNotBuilt(_)
            | NextReleaseFollowsBranch
            | NextReleaseNeedsBranchChange
            | VersionOfPublishedSbom
            | PublishedSbomExists
            | NoPublishedSbom
            | BuildRemoved
            | NoBuildToRead => Self::Conflict(ErrorCode::CONFLICT, message),
            Lock(error) => error.into(),
            Database(error) => error.into(),
        }
    }
}

pub(crate) struct ReleaseAccessContext {
    pub release: MProductRelease,
    pub product: MProduct,
    pub task: MTask,
    pub project: MProject,
    pub show_people: bool,
}

impl ReleaseAccessContext {
    pub(crate) async fn load(
        db: &WebDb,
        release: ProductReleaseId,
        caller: Caller<'_>,
        api_key: Option<&ApiKeyContext>,
        requirement: ProjectItemAccessRequirement,
    ) -> WebResult<Self> {
        let release = require::<EProductRelease>(db, release).await?;
        let access = ProductAccessContext::load(
            db,
            release.product,
            caller,
            api_key,
            requirement,
            Resource::Release,
        )
        .await?;
        Ok(Self {
            release,
            product: access.product,
            task: access.task,
            project: access.project,
            show_people: access.show_people,
        })
    }

    pub(super) fn owner(&self) -> EventOwner {
        EventOwner::task(self.project.id, self.task.id)
    }
}

pub(crate) fn build_product_release_audit_log_json(
    product: &MProduct,
    release: &MProductRelease,
) -> serde_json::Value {
    let mut metadata = build_product_audit_metadata_json(product);
    metadata["release_id"] = release.id.to_string().into();
    metadata["version"] = release.version.clone().into();
    metadata["evaluation_id"] = release.evaluation.map(|id| id.to_string()).into();
    metadata["packages"] = release.packages.clone().into();
    metadata
}

#[utoipa::path(
    post,
    path = "/tasks/{project}/{task}/releases",
    operation_id = "createRelease",
    tag = "releases",
    summary = "Create release",
    description = "Creates a release from the packages of a completed evaluation. `product` is an existing product or the settings of a new one. The server creates both or neither. If the product already has this version, the response is `409` with the id of that release in `existing_release`. Evaluations of pull requests, automatic updates of flake inputs and evaluations without builds can't become a release. The response is `409` with code `release_changed_meanwhile` if the task moved to another project. The response is `409` with code `delete_in_progress` while a deletion by the server of the task or its project is in progress. The caller needs the `editProducts` permission.",
    params(TaskPath),
    request_body = ReleaseRequest,
    responses((status = OK, description = "The new release", body = ReleaseSummary), WebError)
)]
pub async fn create_product_release(
    scope: TaskScope<RequiresOrJobToken<can::EditProducts>>,
    state: State<Arc<ServerState>>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
    JsonBody(body): JsonBody<ReleaseRequest>,
) -> WebResult<Json<BaseResponse<ReleaseSummary>>> {
    let show_people = scope.can_view_people().await?;
    let TaskScope {
        project,
        task,
        user,
        db,
        ..
    } = scope;
    let started_by = user.started_by(&state.web_db).await?;
    let created =
        product_releases::create_product_release(&state.ci(), &task, started_by, body).await?;
    let owner = || EventOwner::task(project.id, task.id);
    if created.is_new_product {
        let metadata = build_product_audit_metadata_json(&created.product);
        audit.write(Action::ProductCreate, owner(), metadata).await;
    }
    let mut metadata = build_product_release_audit_log_json(&created.product, &created.release);
    if let Some(key) = created.release.created_by_api_key_id {
        let names = published::api_key_names_by_id(&state.web_db, [Some(key)]).await;
        metadata["api_key_name"] = names.get(&key).cloned().into();
    }
    audit.write(Action::ReleaseCreate, owner(), metadata).await;
    let summary =
        build_release_summary(&db, &scheduler, project.id, created.release.id, show_people).await?;
    Ok(ok_json(summary))
}

#[utoipa::path(
    get,
    path = "/releases/{release}",
    operation_id = "getRelease",
    tag = "releases",
    summary = "Get release",
    description = "Shows a release with its state, its packages and its newest published SBOM. Everyone with read access to the task can call this endpoint.",
    params(("release" = ProductReleaseId, Path)),
    responses((status = OK, description = "Release details", body = ReleaseSummary), WebError)
)]
pub async fn get_release_summary(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(release): Path<ProductReleaseId>,
) -> WebResult<Json<BaseResponse<ReleaseSummary>>> {
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&state.web_db, release, caller, api_key.as_ref(), READ).await?;
    let summary = build_release_summary(
        &state.db(),
        &scheduler,
        ctx.project.id,
        release,
        ctx.show_people,
    )
    .await?;
    Ok(ok_json(summary))
}

#[utoipa::path(
    delete,
    path = "/releases/{release}",
    operation_id = "deleteRelease",
    tag = "releases",
    summary = "Delete release",
    description = "Delete a release. The response is `409` if the release has a published SBOM. The response is also `409` for the next release. To delete the next release, clear the branch in the product. The response is `409` with code `release_changed_meanwhile` if the task moved to another project. The response is `409` with code `delete_in_progress` while a deletion by the server of the task or its project is in progress. Callers need the `editProducts` permission.",
    params(("release" = ProductReleaseId, Path)),
    responses((status = OK, description = "Release deleted", body = DeletedResponse), WebError)
)]
pub async fn delete_release_without_sbom(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    audit: Audit,
    Path(release): Path<ProductReleaseId>,
) -> WebResult<Json<BaseResponse<DeletedResponse>>> {
    let (caller, api_key) = (Caller::User(&user), api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&state.web_db, release, caller, api_key, EDIT_PRODUCTS).await?;
    product_releases::delete_release_unless_next_or_published_sbom(
        &state.ci(),
        ctx.project.id,
        release,
    )
    .await?;
    let metadata = build_product_release_audit_log_json(&ctx.product, &ctx.release);
    audit
        .write(Action::ReleaseDelete, ctx.owner(), metadata)
        .await;
    Ok(ok_json(DeletedResponse { deleted: true }))
}

#[utoipa::path(
    patch,
    path = "/releases/{release}",
    operation_id = "updateRelease",
    tag = "releases",
    summary = "Update release",
    description = "Changes the version, the build or the packages of a release. The version can change only before the first published SBOM. After that, another build needs a `reason` and published files stay unchanged. The next release always follows its branch, so the response for it is `409`. The response is `409` with code `release_changed_meanwhile` if the task moved to another project. The response is `409` with code `delete_in_progress` while a deletion by the server of the task or its project is in progress. The caller needs the `editProducts` permission.",
    params(("release" = ProductReleaseId, Path)),
    request_body = ReleasePatchRequest,
    responses((status = OK, description = "The changed release", body = ReleaseSummary), WebError)
)]
pub async fn change_release_build(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
    Path(release): Path<ProductReleaseId>,
    JsonBody(body): JsonBody<ReleasePatchRequest>,
) -> WebResult<Json<BaseResponse<ReleaseSummary>>> {
    let (caller, api_key) = (Caller::User(&user), api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&state.web_db, release, caller, api_key, EDIT_PRODUCTS).await?;
    let changed =
        product_releases::edit_release(&state.ci(), ctx.project.id, release, user.id, body).await?;
    if changed != ctx.release {
        let mut metadata = build_product_release_audit_log_json(&ctx.product, &changed);
        metadata["reason"] = changed.exchange_reason.clone().into();
        metadata["before"] = build_product_release_audit_log_json(&ctx.product, &ctx.release);
        audit
            .write(Action::ReleaseUpdate, ctx.owner(), metadata)
            .await;
    }
    let summary = build_release_summary(
        &state.db(),
        &scheduler,
        ctx.project.id,
        release,
        ctx.show_people,
    )
    .await?;
    Ok(ok_json(summary))
}

#[utoipa::path(
    put,
    path = "/releases/{release}/unlisted-reason",
    operation_id = "setReleaseUnlistedReason",
    tag = "releases",
    summary = "Hide release from customers",
    description = "Hide a release that has a published SBOM from the customer page. To show the release again, send `null`. The response is `409` with code `release_changed_meanwhile` if the task moved to another project. The response is `409` with code `delete_in_progress` while a deletion by the server of the task or its project is in progress. Callers need the `editProducts` permission.",
    params(("release" = ProductReleaseId, Path)),
    request_body = UnlistedReasonRequest,
    responses((status = OK, description = "The changed release", body = ReleaseSummary), WebError)
)]
pub async fn set_release_unlisted_reason(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
    Path(release): Path<ProductReleaseId>,
    JsonBody(body): JsonBody<UnlistedReasonRequest>,
) -> WebResult<Json<BaseResponse<ReleaseSummary>>> {
    let (caller, api_key) = (Caller::User(&user), api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&state.web_db, release, caller, api_key, EDIT_PRODUCTS).await?;
    let changed = product_releases::set_release_hidden_reason(
        &state.ci(),
        ctx.project.id,
        release,
        body.reason,
    )
    .await?;
    if changed.unlisted_reason != ctx.release.unlisted_reason {
        let action = match changed.unlisted_reason {
            Some(_) => Action::ReleaseHide,
            None => Action::ReleaseShow,
        };
        let mut metadata = build_product_release_audit_log_json(&ctx.product, &changed);
        metadata["reason"] = changed.unlisted_reason.into();
        audit.write(action, ctx.owner(), metadata).await;
    }
    let summary = build_release_summary(
        &state.db(),
        &scheduler,
        ctx.project.id,
        release,
        ctx.show_people,
    )
    .await?;
    Ok(ok_json(summary))
}

#[utoipa::path(
    post,
    path = "/releases/{release}/collect",
    operation_id = "collectRelease",
    tag = "releases",
    summary = "Read release again",
    description = "Read release packages again, even after a full read. The server can also retry store paths that were in no cache before. The response is `409` with code `release_changed_meanwhile` if the task moved to another project. The response is `409` with code `delete_in_progress` while a deletion by the server of the task or its project is in progress. Callers need the `editProducts` permission.",
    params(("release" = ProductReleaseId, Path)),
    responses((status = OK, description = "The release that the server reads again", body = ReleaseSummary), WebError)
)]
pub async fn collect_release_packages(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
    Path(release): Path<ProductReleaseId>,
) -> WebResult<Json<BaseResponse<ReleaseSummary>>> {
    let (caller, api_key) = (Caller::User(&user), api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&state.web_db, release, caller, api_key, EDIT_PRODUCTS).await?;
    let (ci, product) = (state.ci(), ctx.product.id);
    product_releases::reread_release_packages(&ci, ctx.project.id, product, Some(release), user.id)
        .await?;
    let metadata = build_product_release_audit_log_json(&ctx.product, &ctx.release);
    audit
        .write(Action::ReleaseCollect, ctx.owner(), metadata)
        .await;
    let summary = build_release_summary(
        &state.db(),
        &scheduler,
        ctx.project.id,
        release,
        ctx.show_people,
    )
    .await?;
    Ok(ok_json(summary))
}

#[utoipa::path(
    get,
    path = "/evals/{evaluation}/releases",
    operation_id = "listEvaluationReleases",
    tag = "releases",
    summary = "List releases of an evaluation",
    description = "List the releases that use the evaluation, starting with the next release. Anyone with read access to the evaluation can call this endpoint.",
    params(("evaluation" = EvaluationId, Path)),
    responses((status = OK, description = "List of releases", body = Vec<ReleaseSummary>), WebError)
)]
pub async fn list_evaluation_releases(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(evaluation): Path<EvaluationId>,
) -> WebResult<Json<BaseResponse<Vec<ReleaseSummary>>>> {
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx =
        EvalAccessContext::load(&state.web_db, evaluation, caller, api_key.as_ref(), READ).await?;
    let ids = created_release_ids(&state.web_db, evaluation).await?;
    let show_people =
        can_view_project_people(&state.web_db, caller, api_key.as_ref(), ctx.project_id).await?;
    let releases =
        build_release_summaries(&state.db(), &scheduler, ctx.project_id, &ids, show_people).await?;
    Ok(ok_json(releases))
}

#[utoipa::path(
    get,
    path = "/builds/{build}/releases",
    operation_id = "listBuildReleases",
    tag = "releases",
    summary = "List releases of a build",
    description = "List releases that contain packages of the build, with the next release first. Anyone with read access to the build can call this endpoint.",
    params(("build" = BuildJobId, Path)),
    responses((status = OK, description = "List of releases", body = Vec<ReleaseSummary>), WebError)
)]
pub async fn list_releases_for_build(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(build): Path<BuildJobId>,
) -> WebResult<Json<BaseResponse<Vec<ReleaseSummary>>>> {
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx =
        BuildAccessContext::load(&state.web_db, build, caller, api_key.as_ref(), READ).await?;
    let ids = release_ids_for_build_job_package(&state.web_db, &ctx.build_job).await?;
    let show_people =
        can_view_project_people(&state.web_db, caller, api_key.as_ref(), ctx.project.id).await?;
    let releases =
        build_release_summaries(&state.db(), &scheduler, ctx.project.id, &ids, show_people).await?;
    Ok(ok_json(releases))
}
