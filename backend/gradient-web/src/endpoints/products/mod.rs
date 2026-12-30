/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use axum::extract::State;
use axum::{Extension, Json};
use gradient_api_types::{
    DeletedResponse, ProductReleasesResponse, ProductRequest, ProductResponse, ProjectProduct,
    ReleaseSummary, TagBuildsResponse, TagEvaluation, TaskProductsResponse,
};
use gradient_ci::product_releases::{
    self, any_trigger_builds_all_tag_patterns, any_trigger_builds_branch, tag_matches_patterns,
    uses_default_branch,
};
use gradient_core::ServerState;
use gradient_db::git_host_connection_repository_grants::connection_sends_events;
use gradient_db::lookup::by_id;
use gradient_db::product_releases::{
    ProductReleaseRow, changed_sbom_release_ids, newest_releases_by_product, older_release_ids,
    products_with_published_sbom, release_groups_by_product, running_tag_evaluations,
};
use gradient_db::products::{
    DeleteRefusal, LockError, ProductOwner, count_published_sboms_for_task_or_project,
    load_project_products_with_task, load_task_products,
};
use gradient_db::triggers::{default_branches_from_triggers, of_tasks};
use gradient_db::{DbContext, WebDb};
use gradient_scheduler::Scheduler;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::triggers::TriggerConfig;
use gradient_types::*;
use sea_orm::DbErr;
use serde::Deserialize;

use super::releases::release_summary::build_release_summaries;
use super::releases::{EDIT_PRODUCTS, READ};
use crate::access::{
    Caller, ProjectItemAccessRequirement, ProjectItemLocation, can_access_project_resource,
    can_view_project_people, require_permission,
};
use crate::api_spec::{ProjectPath, TaskPath};
use crate::audit::Audit;
use crate::authorization::{ApiKeyContext, MaybeApiKey, MaybeUser};
use crate::error::{WebError, WebResult};
use crate::extractors::{JsonBody, Path, Query};
use crate::helpers::{OptionExt, ok_json};
use crate::lookup::require;
use crate::permissions::Permission;
use crate::resource::Resource;
use crate::scope::{ProjectScope, Readable, Requires, TaskScope, can};

const RELEASES_PER_PAGE: usize = 50;

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DeletePublishedSbomsQuery {
    /// Number of published SBOMs that the user agreed to delete with the task or project. The default is 0. The response is `409` with the current number if the number is different.
    #[serde(default)]
    pub delete_published_sboms: u64,
}

impl DeletePublishedSbomsQuery {
    pub(crate) async fn check_count_and_permission(
        &self,
        db: &WebDb,
        user: &MUser,
        api_key: Option<&ApiKeyContext>,
        project: ProjectId,
        owner: ProductOwner,
    ) -> WebResult<()> {
        let count = count_published_sboms_for_task_or_project(db, owner).await?;
        if count > 0 {
            require_permission(db, user, api_key, project, Permission::EditProducts).await?;
        }
        if count != self.delete_published_sboms {
            return ensure_no_published_sboms(
                Err(DeleteRefusal::PublishedSbomsExist { count }),
                owner,
            );
        }
        Ok(())
    }
}

pub(crate) fn ensure_no_published_sboms(
    deleted: Result<(), DeleteRefusal>,
    owner: ProductOwner,
) -> WebResult<()> {
    let (owner, resource) = match owner {
        ProductOwner::Task { .. } => ("task", Resource::Task),
        ProductOwner::Project(_) => ("project", Resource::Project),
    };
    match deleted {
        Ok(()) => Ok(()),
        Err(DeleteRefusal::NotFoundOrNotInProject) => Err(WebError::not_found(resource)),
        Err(DeleteRefusal::DeleteInProgress) => Err(LockError::DeleteInProgress.into()),
        Err(DeleteRefusal::PublishedSbomsExist { count }) => {
            Err(WebError::PublishedSbomsExist { owner, count })
        }
    }
}

pub(crate) struct ProductAccessContext {
    pub product: MProduct,
    pub task: MTask,
    pub project: MProject,
    pub show_people: bool,
}

impl ProductAccessContext {
    pub(crate) async fn load(
        db: &WebDb,
        product: ProductId,
        caller: Caller<'_>,
        api_key: Option<&ApiKeyContext>,
        requirement: ProjectItemAccessRequirement,
        label: Resource,
    ) -> WebResult<Self> {
        let product = by_id::<EProduct, _>(db, product)
            .await?
            .or_not_found(label)?;
        let task = by_id::<ETask, _>(db, product.task)
            .await?
            .or_not_found(label)?;
        let project = by_id::<EProject, _>(db, task.project)
            .await?
            .or_not_found(label)?;
        let location = ProjectItemLocation::ItemInTask {
            task: task.id,
            parent_exec_job: None,
        };
        can_access_project_resource(db, caller, api_key, &project, location, requirement, label)
            .await?;
        let show_people = can_view_project_people(db, caller, api_key, project.id).await?;
        Ok(Self {
            product,
            task,
            project,
            show_people,
        })
    }
}

pub(crate) fn build_product_audit_metadata_json(product: &MProduct) -> serde_json::Value {
    serde_json::json!({
        "product_id": product.id.to_string(),
        "product_name": product.name,
    })
}

#[derive(Default)]
struct TaskTriggerState {
    triggers: Vec<TriggerConfig>,
    default_branch: Option<String>,
}

impl TaskTriggerState {
    async fn load(db: &WebDb, task: TaskId) -> Result<Self, DbErr> {
        let mut states = Self::load_by_task(db, &[task]).await?;
        Ok(states.remove(&task).unwrap_or_default())
    }

    async fn load_by_task(db: &WebDb, tasks: &[TaskId]) -> Result<HashMap<TaskId, Self>, DbErr> {
        let mut states: HashMap<TaskId, Self> = HashMap::new();
        let mut of_default_branch: Vec<TaskTriggerId> = Vec::new();
        for row in of_tasks(db, tasks).await?.iter().filter(|row| row.active) {
            let Ok(trigger) = TriggerConfig::parse_row(row.trigger_type, &row.config) else {
                continue;
            };
            if uses_default_branch(&trigger) {
                of_default_branch.push(row.id);
            }
            states.entry(row.task).or_default().triggers.push(trigger);
        }
        let branches = default_branches_from_triggers(db, tasks, &of_default_branch).await?;
        for (task, branch) in branches {
            states.entry(task).or_default().default_branch = Some(branch);
        }
        Ok(states)
    }

    fn builds_next_release_branch(&self, product: &MProduct) -> bool {
        let branch = product.next_release_branch.as_deref();
        branch.is_some_and(|branch| {
            any_trigger_builds_branch(branch, &self.triggers, self.default_branch.as_deref())
        })
    }
}

async fn build_product_responses(
    db: &DbContext,
    scheduler: &Scheduler,
    task: &MTask,
    products: Vec<MProduct>,
    show_people: bool,
) -> WebResult<Vec<ProductResponse>> {
    let ids: Vec<ProductId> = products.iter().map(|product| product.id).collect();
    let mut groups = release_groups_by_product(&db.web_db, &ids).await?;
    let releases: Vec<ProductReleaseId> = groups.values().flatten().map(|row| row.id).collect();
    let releases =
        build_release_summaries(db, scheduler, task.project, &releases, show_people).await?;
    let mut releases: HashMap<ProductReleaseId, ReleaseSummary> = releases
        .into_iter()
        .map(|release| (release.id, release))
        .collect();
    let state = TaskTriggerState::load(&db.web_db, task.id).await?;
    let receives_git_host_events = connection_sends_events(&db.web_db, task).await?;
    let published = products_with_published_sbom(&db.web_db, &ids).await?;
    let responses = products.into_iter().map(|product| {
        let rows: Vec<ProductReleaseRow> = groups.remove(&product.id).unwrap_or_default();
        ProductResponse {
            customer_url: frontend_page_urls::customer_page_url(
                &db.config.server.frontend_url,
                product.id,
            ),
            builds_tags: any_trigger_builds_all_tag_patterns(
                &product.tag_patterns,
                &state.triggers,
            ),
            builds_next_release_branch: state.builds_next_release_branch(&product),
            receives_git_host_events,
            more_releases: rows.first().is_some_and(|row| row.has_more),
            has_published_sbom: published.contains(&product.id),
            releases: rows
                .iter()
                .filter_map(|row| releases.remove(&row.id))
                .collect(),
            id: product.id,
            name: product.name,
            packages: product.packages,
            tag_patterns: product.tag_patterns,
            next_release_branch: product.next_release_branch,
            publish_only_when_complete: product.publish_only_when_complete,
            attach_to_git_host_release: product.attach_to_git_host_release,
            public_page: product.public_page,
            managed: product.managed,
        }
    });
    Ok(responses.collect())
}

async fn task_products_response(
    db: &DbContext,
    scheduler: &Scheduler,
    task: &MTask,
    show_people: bool,
) -> WebResult<TaskProductsResponse> {
    let products = load_task_products(&db.web_db, task.id).await?;
    let building_tags = running_tag_evaluations(&db.web_db, task.id)
        .await?
        .into_iter()
        .filter(|(tag, _)| {
            products
                .iter()
                .any(|product| tag_matches_patterns(tag, &product.tag_patterns))
        })
        .map(|(tag, evaluation)| TagEvaluation { tag, evaluation })
        .collect();
    Ok(TaskProductsResponse {
        building_tags,
        products: build_product_responses(db, scheduler, task, products, show_people).await?,
    })
}

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/products",
    operation_id = "listTaskProducts",
    tag = "releases",
    summary = "List products of a task",
    description = "List the products of a task and their latest 10 releases. This list also includes older releases without published SBOM that failed or have a deleted build, open questions, unknown packages, or a lockfile that the server hasn't loaded. Fetch other releases from `/products/{product}/releases`. Anyone with read access to the task can call this endpoint.",
    params(TaskPath),
    responses((status = OK, description = "Products and their releases", body = TaskProductsResponse), WebError)
)]
pub async fn list_task_products(
    scope: TaskScope<Readable>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<TaskProductsResponse>>> {
    let show_people = scope.can_view_people().await?;
    let TaskScope { task, db, .. } = scope;
    Ok(ok_json(
        task_products_response(&db, &scheduler, &task, show_people).await?,
    ))
}

#[utoipa::path(
    get,
    path = "/projects/{project}/products",
    operation_id = "listProjectProducts",
    tag = "releases",
    summary = "List products of a project",
    description = "List all products of a project with their task, the newest numbered release and the next release, ordered by task and product. Anyone with read access to the project can call this endpoint.",
    params(ProjectPath),
    responses((status = OK, description = "Products and their newest releases", body = Vec<ProjectProduct>), WebError)
)]
pub async fn list_project_products(
    scope: ProjectScope<Readable>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<Vec<ProjectProduct>>>> {
    let show_people = scope.can_view_people().await?;
    let ProjectScope { project, db, .. } = scope;
    let products = load_project_products_with_task(&db.web_db, project.id).await?;
    let ids: Vec<ProductId> = products.iter().map(|(product, _)| product.id).collect();
    let tasks: BTreeSet<TaskId> = products.iter().map(|(_, task)| task.id).collect();
    let tasks: Vec<TaskId> = tasks.into_iter().collect();
    let triggers = TaskTriggerState::load_by_task(&db.web_db, &tasks).await?;
    let newest = newest_releases_by_product(&db.web_db, &ids).await?;
    let releases: Vec<ProductReleaseId> = newest
        .values()
        .flat_map(|newest| [newest.newest_release, newest.next_release])
        .flatten()
        .collect();
    let releases =
        build_release_summaries(&db, &scheduler, project.id, &releases, show_people).await?;
    let mut releases: HashMap<ProductReleaseId, ReleaseSummary> = releases
        .into_iter()
        .map(|release| (release.id, release))
        .collect();
    let rows = products.into_iter().map(|(product, task)| {
        let newest = newest.get(&product.id);
        let triggers = triggers.get(&task.id);
        ProjectProduct {
            builds_next_release_branch: triggers
                .is_some_and(|triggers| triggers.builds_next_release_branch(&product)),
            newest_release: newest
                .and_then(|newest| newest.newest_release)
                .and_then(|release| releases.remove(&release)),
            next_release: newest
                .and_then(|newest| newest.next_release)
                .and_then(|release| releases.remove(&release)),
            older_releases_to_fix: newest.map_or(0, |newest| {
                u32::try_from(newest.older_releases_to_fix).unwrap_or(u32::MAX)
            }),
            id: product.id,
            name: product.name,
            task: task.name,
            task_display_name: task.display_name,
            next_release_branch: product.next_release_branch,
        }
    });
    Ok(ok_json(rows.collect()))
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(from = "Vec<(String, String)>")]
pub struct PatternQuery {
    /// Tag pattern such as `v*`. Patterns that start with `!` exclude tags. Repeat the parameter for several patterns.
    #[param(required = false)]
    pub pattern: Vec<String>,
}

impl From<Vec<(String, String)>> for PatternQuery {
    fn from(pairs: Vec<(String, String)>) -> Self {
        let patterns = pairs.into_iter().filter(|(name, _)| name == "pattern");
        Self {
            pattern: patterns.map(|(_, pattern)| pattern).collect(),
        }
    }
}

#[utoipa::path(
    get,
    path = "/tasks/{project}/{task}/tag-builds",
    operation_id = "getTagBuilds",
    tag = "releases",
    summary = "Check which tags a task builds",
    description = "Checks whether the triggers of the task build all tags that match the specified patterns. The response also includes a suggested branch for the next release of a new product. The server can query the repository for the default branch. The caller needs the `editProducts` permission.",
    params(TaskPath, PatternQuery),
    responses((status = OK, description = "Which tags the task builds", body = TagBuildsResponse), WebError)
)]
pub async fn get_tag_build_triggers(
    TaskScope { task, db, .. }: TaskScope<Requires<can::EditProducts>>,
    state: State<Arc<ServerState>>,
    Query(query): Query<PatternQuery>,
) -> WebResult<Json<BaseResponse<TagBuildsResponse>>> {
    let trigger_state = TaskTriggerState::load(&db.web_db, task.id).await?;
    let receives_git_host_events = connection_sends_events(&db.web_db, &task).await?;
    let initial_branch = product_releases::initial_branch(&state.ci(), &task).await?;
    Ok(ok_json(TagBuildsResponse {
        builds_tags: any_trigger_builds_all_tag_patterns(&query.pattern, &trigger_state.triggers),
        receives_git_host_events,
        initial_branch,
    }))
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ReleaseListQuery {
    /// The ID of the last release in the previous response. Releases in the response come after this ID.
    pub before: Option<ProductReleaseId>,
}

#[utoipa::path(
    get,
    path = "/products/{product}/releases",
    operation_id = "listProductReleases",
    tag = "releases",
    summary = "List older releases of a product",
    description = "Up to 50 numbered releases of a product can fit in one response, ordered newest to oldest. Set `before` to the id of the last release in the previous response to get the next releases. A `/tasks/{project}/{task}/products` response can also include some older releases, so the same release can appear in both responses.",
    params(("product" = ProductId, Path), ReleaseListQuery),
    responses((status = OK, description = "One page of releases", body = ProductReleasesResponse), WebError)
)]
pub async fn older_releases(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(product): Path<ProductId>,
    Query(query): Query<ReleaseListQuery>,
) -> WebResult<Json<BaseResponse<ProductReleasesResponse>>> {
    let (db, api_key) = (&state.web_db, api_key.as_ref());
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key);
    let ctx =
        ProductAccessContext::load(db, product, caller, api_key, READ, Resource::Product).await?;
    let before = match query.before {
        Some(before) => Some(
            by_id::<EProductRelease, _>(db, before)
                .await?
                .filter(|before| before.product == product)
                .or_not_found(Resource::Release)?,
        ),
        None => None,
    };
    let limit = RELEASES_PER_PAGE as u64 + 1;
    let mut ids = older_release_ids(db, product, before.as_ref(), limit).await?;
    let more_releases = ids.len() > RELEASES_PER_PAGE;
    ids.truncate(RELEASES_PER_PAGE);
    Ok(ok_json(ProductReleasesResponse {
        releases: build_release_summaries(
            &state.db(),
            &scheduler,
            ctx.project.id,
            &ids,
            ctx.show_people,
        )
        .await?,
        more_releases,
    }))
}

#[utoipa::path(
    get,
    path = "/products/{product}/changed-releases",
    operation_id = "listChangedReleases",
    tag = "releases",
    summary = "List releases changed after publishing",
    description = "Lists every release of a product whose content changed after its last published SBOM. The response has no limit.",
    params(("product" = ProductId, Path)),
    responses((status = OK, description = "List of releases", body = Vec<ReleaseSummary>), WebError)
)]
pub async fn list_changed_releases(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(product): Path<ProductId>,
) -> WebResult<Json<BaseResponse<Vec<ReleaseSummary>>>> {
    let (db, api_key) = (&state.web_db, api_key.as_ref());
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key);
    let ctx =
        ProductAccessContext::load(db, product, caller, api_key, READ, Resource::Product).await?;
    let ids = changed_sbom_release_ids(db, product).await?;
    let releases = build_release_summaries(
        &state.db(),
        &scheduler,
        ctx.project.id,
        &ids,
        ctx.show_people,
    )
    .await?;
    Ok(ok_json(releases))
}

#[utoipa::path(
    patch,
    path = "/tasks/{project}/{task}/products/{product}",
    operation_id = "updateProduct",
    tag = "releases",
    summary = "Update product",
    description = "Change the specified fields of a product. Changes to the packages or branch make the server read the next release again. Numbered releases keep their packages. This endpoint can't change products from server configuration. The response is `409` with code `release_changed_meanwhile` if the task moved to another project. The response is `409` with code `delete_in_progress` while a deletion by the server of the task or its project is in progress. Callers need `editProducts` permission.",
    params(TaskPath, ("product" = ProductId, Path)),
    request_body = ProductRequest,
    responses((status = OK, description = "The changed product", body = ProductResponse), WebError)
)]
pub async fn patch_task_product(
    scope: TaskScope<Requires<can::EditProducts>>,
    state: State<Arc<ServerState>>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
    JsonBody(body): JsonBody<ProductRequest>,
) -> WebResult<Json<BaseResponse<ProductResponse>>> {
    let show_people = scope.can_view_people().await?;
    let TaskScope {
        project,
        task,
        db,
        params,
        ..
    } = scope;
    let before = find_task_product(&db.web_db, &task, params.param("product")?).await?;
    let product = product_releases::update_product_and_reset_latest_release(
        &state.ci(),
        project.id,
        before.id,
        body,
    )
    .await?;
    if product != before {
        let mut metadata = build_product_audit_metadata_json(&product);
        metadata["packages"] = product.packages.clone().into();
        metadata["tag_patterns"] = product.tag_patterns.clone().into();
        metadata["next_release_branch"] = product.next_release_branch.clone().into();
        metadata["publish_only_when_complete"] = product.publish_only_when_complete.into();
        metadata["attach_to_git_host_release"] = product.attach_to_git_host_release.into();
        metadata["public_page"] = product.public_page.into();
        let owner = EventOwner::task(project.id, task.id);
        audit.write(Action::ProductUpdate, owner, metadata).await;
    }
    let response = build_product_responses(&db, &scheduler, &task, vec![product], show_people)
        .await?
        .pop()
        .or_not_found(Resource::Product)?;
    Ok(ok_json(response))
}

async fn find_task_product(db: &WebDb, task: &MTask, product: ProductId) -> WebResult<MProduct> {
    let product = require::<EProduct>(db, product).await?;
    Some(product)
        .filter(|product| product.task == task.id)
        .or_not_found(Resource::Product)
}

#[utoipa::path(
    delete,
    path = "/tasks/{project}/{task}/products/{product}",
    operation_id = "deleteProduct",
    tag = "releases",
    summary = "Delete product",
    description = "Delete a product along with all its releases and answers. Products that have a published SBOM stay and the response is `409`. The response is `409` with code `release_changed_meanwhile` if the task moved to another project. The response is `409` with code `delete_in_progress` while a deletion by the server of the task or its project is in progress. Callers need `editProducts` permission.",
    params(TaskPath, ("product" = ProductId, Path)),
    responses((status = OK, description = "Product deleted", body = DeletedResponse), WebError)
)]
pub async fn delete_product(
    TaskScope {
        project,
        task,
        db,
        params,
        ..
    }: TaskScope<Requires<can::EditProducts>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<DeletedResponse>>> {
    let product = find_task_product(&db.web_db, &task, params.param("product")?).await?;
    product_releases::delete_product_with_releases(&state.ci(), project.id, product.id).await?;
    let owner = EventOwner::task(project.id, task.id);
    let metadata = build_product_audit_metadata_json(&product);
    audit.write(Action::ProductDelete, owner, metadata).await;
    Ok(ok_json(DeletedResponse { deleted: true }))
}

#[utoipa::path(
    post,
    path = "/products/{product}/collect",
    operation_id = "collectProduct",
    tag = "releases",
    summary = "Read all releases again",
    description = "Read all packages of every release of a product again. Store paths that had no cache also get a retry. Releases keep their current numbers until the end of the new read. The response is `409` with code `release_changed_meanwhile` if the task moved to another project. The response is `409` with code `delete_in_progress` while a deletion by the server of the task or its project is in progress. Callers need the `editProducts` permission.",
    params(("product" = ProductId, Path)),
    responses((status = OK, description = "The product whose releases the server reads again", body = ProductResponse), WebError)
)]
pub async fn reread_product_packages(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
    Path(product): Path<ProductId>,
) -> WebResult<Json<BaseResponse<ProductResponse>>> {
    let (caller, label) = (Caller::User(&user), Resource::Product);
    let ProductAccessContext {
        product,
        task,
        project,
        show_people,
    } = ProductAccessContext::load(
        &state.web_db,
        product,
        caller,
        api_key.as_ref(),
        EDIT_PRODUCTS,
        label,
    )
    .await?;
    product_releases::reread_release_packages(&state.ci(), project.id, product.id, None, user.id)
        .await?;
    let owner = EventOwner::task(project.id, task.id);
    let metadata = build_product_audit_metadata_json(&product);
    audit.write(Action::ReleaseCollect, owner, metadata).await;
    let response =
        build_product_responses(&state.db(), &scheduler, &task, vec![product], show_people)
            .await?
            .pop()
            .or_not_found(label)?;
    Ok(ok_json(response))
}
