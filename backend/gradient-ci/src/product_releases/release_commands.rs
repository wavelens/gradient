/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashSet};

use gradient_api_types::{ProductRequest, ReleasePatchRequest, ReleaseProduct, ReleaseRequest};
use gradient_db::DbContext;
use gradient_db::build_request_task::is_build_request_task;
use gradient_db::deliveries::release_sbom::{
    enqueue_create_releases, enqueue_recount_open_questions,
};
use gradient_db::evaluations::release_ready::is_release_ready;
use gradient_db::evaluations::sbom::{
    EvaluationStartReuse, SbomEvaluationStart, start_sbom_evaluations_for_builds,
};
use gradient_db::lookup::by_id;
use gradient_db::product_releases::of_products;
use gradient_db::products::{
    LockError, lock_products_by_condition, lock_project_tasks_for_update,
    project_products_task_not_deleting,
};
use gradient_db::rows::upsert_row;
use gradient_db::sbom::answer_releases::answer_source_release;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_types::events::release::StateChanged;
use gradient_types::*;
use gradient_wildcard::is_version_character;
use sea_orm::ActiveValue::Set;
use sea_orm::prelude::Uuid;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
    ExprTrait, IntoActiveModel, QueryFilter, QueryOrder, QuerySelect, SqlErr, TransactionTrait,
};
use tracing::warn;

use super::next_release::{NextReleaseResult, sync_next_release};
use super::release_builds::{
    ReleaseBuildUpdate, ReleasePackages, start_sbom_evaluation_for_releases,
};
use super::{
    copy_answers_to_new_release, published_sbom_release_ids, queue_release_open_question_recount,
    start_next_release,
};
use crate::context::CiContext;

const MAX_VERSION_LENGTH: usize = 128;
const MAX_NAME_LENGTH: usize = 200;
const MAX_TEXT_LENGTH: usize = 1000;
const MAX_LIST_LENGTH: usize = 500;

#[derive(Debug, thiserror::Error)]
pub enum RefusedChangeError {
    #[error("Build requests have no products. Select another task.")]
    BuildRequestTask,
    #[error("{0} can't be empty")]
    EmptyField(&'static str),
    #[error("{0} can have at most {MAX_LIST_LENGTH} entries")]
    TooManyEntries(&'static str),
    #[error(
        "{0} can have at most {MAX_TEXT_LENGTH} characters and no control characters such as line breaks"
    )]
    InvalidText(&'static str),
    #[error(
        "A product name can have at most {MAX_NAME_LENGTH} characters and no control characters such as line breaks"
    )]
    InvalidProductName,
    #[error(
        "A version can contain only letters, digits and the characters . _ + ~ - and at most {MAX_VERSION_LENGTH} characters."
    )]
    InvalidVersion,
    #[error("The branch of the next release can't be a branch of a merge queue")]
    MergeQueueBranch,
    #[error("The evaluation has no package {0}")]
    PackageNotInEvaluation(String),
    #[error("This release has a published SBOM. Give a reason for the other build.")]
    ReasonRequired,
    #[error(
        "A reason is only possible together with another build or other packages for the release."
    )]
    ReasonWithoutBuildChange,
    #[error("Product not found")]
    ProductNotFound,
    #[error("Release not found")]
    ReleaseNotFound,
    #[error("Evaluation not found")]
    EvaluationNotFound,
    #[error(
        "This evaluation doesn't qualify for a release. Releases don't accept evaluations of pull requests, updates to flake inputs, or runs without a build."
    )]
    EvaluationNotReleaseReady,
    #[error("The evaluation is incomplete. Wait for completion or select a completed evaluation.")]
    EvaluationNotFinished,
    #[error("{0}")]
    PackagesNotBuilt(String),
    #[error("This product already has the version {version}")]
    ExistingVersion {
        version: String,
        release: ProductReleaseId,
    },
    #[error("This task already has a product named {0}")]
    ExistingProductName(String),
    #[error("The server configuration is responsible for this product.")]
    ManagedProduct,
    #[error(
        "The next release always follows the branch of the product. Change the branch in the product settings instead."
    )]
    NextReleaseFollowsBranch,
    #[error(
        "The next release exists while the product has a branch for it. Clear the branch in the product settings instead."
    )]
    NextReleaseNeedsBranchChange,
    #[error("The version can't change after the first published SBOM.")]
    VersionOfPublishedSbom,
    #[error("No one can delete a published SBOM. Hide the release from customers instead.")]
    PublishedSbomExists,
    #[error("Only a release with a published SBOM can be hidden from customers.")]
    NoPublishedSbom,
    #[error("The build for this release was deleted. Please select another build.")]
    BuildRemoved,
    #[error("There is no build to read.")]
    NoBuildToRead,
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Database(#[from] DbErr),
}

pub struct CreatedRelease {
    pub product: MProduct,
    pub release: MProductRelease,
    pub is_new_product: bool,
}

pub async fn create_product_release(
    ctx: &CiContext,
    task: &MTask,
    started_by: Option<UserOrApiKey>,
    request: ReleaseRequest,
) -> Result<CreatedRelease, RefusedChangeError> {
    if is_build_request_task(task) {
        return Err(RefusedChangeError::BuildRequestTask);
    }
    let version = check_release_version(&request.version)?;
    let packages = check_packages(request.packages)?;
    let tx = ctx.db.worker_db.begin().await?;
    let project = task.project;
    lock_project_tasks_for_update(&tx, project, CTask::Id.eq(task.id)).await?;
    let build =
        SelectedEvaluation::load_for_release(&tx, task.id, request.evaluation, &packages).await?;
    let is_new_product = matches!(request.product, ReleaseProduct::New(_));
    let product = match request.product {
        ReleaseProduct::Existing(product) => {
            let in_task = CProduct::Id.eq(product).and(CProduct::Task.eq(task.id));
            let locked = lock_products_by_condition(&tx, project, in_task).await?;
            locked
                .into_iter()
                .next()
                .ok_or(RefusedChangeError::ProductNotFound)?
        }
        ReleaseProduct::New(request) => {
            let mut product = MProduct {
                id: ProductId::now_v7(),
                task: task.id,
                packages: packages.clone(),
                ..Default::default()
            };
            apply_product_request(&mut product, request)?;
            if product.name.is_empty() {
                return Err(RefusedChangeError::EmptyField("name"));
            }
            let inserted = product.clone().into_active_model().insert(&tx).await;
            inserted.map_err(|error| refuse_existing_product_name(error, &product))?
        }
    };
    let existing = of_products(&tx, &[product.id]).await?;
    refuse_existing_version(&existing, &version, None)?;

    let (created_by, created_by_api_key_id) = UserOrApiKey::split_into_ids(started_by);
    let release = MProductRelease {
        id: ProductReleaseId::now_v7(),
        product: product.id,
        git_tag_name: available_build_tag(&existing, &build.evaluation, None),
        packages: packages.clone(),
        serial: Uuid::now_v7(),
        created_at: now(),
        created_by,
        created_by_api_key_id,
        version: Some(version.clone()),
        ..Default::default()
    };
    let release = release.into_active_model().insert(&tx).await?;
    if let Some(source) = answer_source_release(&existing, Some(&version)) {
        copy_answers_to_new_release(&tx, source, &release).await?;
    }
    build
        .start_reading_for_release(&tx, &release, packages, started_by)
        .await?;
    let next_release = if is_new_product {
        sync_next_release(&tx, &product).await?
    } else {
        None
    };
    queue_next_release_build_read(&tx, next_release.as_ref()).await?;
    let release = by_id::<EProductRelease, _>(&tx, release.id)
        .await?
        .ok_or(RefusedChangeError::ReleaseNotFound)?;
    tx.commit().await?;
    publish_state(&ctx.db, &product, &[release.id]);
    publish_release_and_start_next_build(ctx, &product, next_release).await;
    Ok(CreatedRelease {
        product,
        release,
        is_new_product,
    })
}

pub async fn edit_release(
    ctx: &CiContext,
    project: ProjectId,
    release: ProductReleaseId,
    user: UserId,
    request: ReleasePatchRequest,
) -> Result<MProductRelease, RefusedChangeError> {
    let version = request.version.as_deref().map(check_release_version);
    let version = version.transpose()?;
    let packages = request.packages.map(check_packages).transpose()?;
    let reason = request
        .reason
        .map(|reason| check_and_clean_user_text("reason", &reason));
    let reason = reason.transpose()?;

    let tx = ctx.db.worker_db.begin().await?;
    let (product, existing, release) = lock_product_of_release(&tx, project, release).await?;
    if release.version.is_none() {
        return Err(RefusedChangeError::NextReleaseFollowsBranch);
    }
    let is_published = !published_sbom_release_ids(&tx, &[release.id])
        .await?
        .is_empty();

    let selects_build = request.evaluation.is_some() || packages.is_some();
    let was_not_built = release.failure == Some(ReleaseReadFailure::NotBuilt);
    let evaluation = request.evaluation.or(release.evaluation);
    let packages = packages.unwrap_or_else(|| release.packages.clone());
    let changes_build = selects_build
        && (evaluation != release.evaluation || packages != release.packages || was_not_built);
    if reason.is_some() && !changes_build {
        return Err(RefusedChangeError::ReasonWithoutBuildChange);
    }
    let version = version.filter(|version| release.version.as_ref() != Some(version));
    if let Some(version) = &version {
        if is_published {
            return Err(RefusedChangeError::VersionOfPublishedSbom);
        }
        refuse_existing_version(&existing, version, Some(release.id))?;
    }
    let mut change = AProductRelease {
        id: Set(release.id),
        ..Default::default()
    };
    let is_new_version = version.is_some();
    if let Some(version) = version {
        change.version = Set(Some(version));
    }
    let mut changed = release.clone();
    if changes_build {
        if is_published && reason.is_none() {
            return Err(RefusedChangeError::ReasonRequired);
        }
        let evaluation = evaluation.ok_or(RefusedChangeError::BuildRemoved)?;
        let build =
            SelectedEvaluation::load_for_release(&tx, product.task, evaluation, &packages).await?;
        let git_tag_name = build.tag_after_change(&tx, &existing, &release).await?;
        build
            .start_reading_for_release(&tx, &release, packages, Some(UserOrApiKey::User(user)))
            .await?;
        change.git_tag_name = Set(git_tag_name);
        if is_published {
            change.exchange_reason = Set(reason);
        }
        changed = change.update(&tx).await?;
    } else if is_new_version {
        changed = change.update(&tx).await?;
        queue_release_open_question_recount(&tx, std::slice::from_ref(&release)).await?;
    }
    tx.commit().await?;
    if changed != release {
        publish_state(&ctx.db, &product, &[release.id]);
    }
    Ok(changed)
}

pub async fn update_product_and_reset_latest_release(
    ctx: &CiContext,
    project: ProjectId,
    product: ProductId,
    request: ProductRequest,
) -> Result<MProduct, RefusedChangeError> {
    let tx = ctx.db.worker_db.begin().await?;
    let before = lock_unmanaged_product(&tx, project, product).await?;
    let mut product = before.clone();
    apply_product_request(&mut product, request)?;
    let next_release = save_product_and_reset_release(&tx, Some(&before), &product).await?;
    tx.commit().await?;
    publish_release_and_start_next_build(ctx, &product, next_release).await;
    Ok(product)
}

pub fn check_product_values(request: ProductRequest) -> Result<(), RefusedChangeError> {
    apply_product_request(&mut MProduct::default(), request)
}

pub async fn save_task_product(
    tx: &DatabaseTransaction,
    task: TaskId,
    before: Option<&MProduct>,
    request: ProductRequest,
) -> Result<(), RefusedChangeError> {
    let mut product = before.cloned().unwrap_or_else(|| MProduct {
        id: ProductId::now_v7(),
        task,
        ..Default::default()
    });
    apply_product_request(&mut product, request)?;
    product.managed = true;
    save_product_and_reset_release(tx, before, &product).await?;
    Ok(())
}

async fn save_product_and_reset_release(
    tx: &DatabaseTransaction,
    before: Option<&MProduct>,
    product: &MProduct,
) -> Result<Option<NextReleaseResult>, RefusedChangeError> {
    if before == Some(product) {
        return Ok(None);
    }
    upsert_row::<EProduct, _>(tx, product.clone())
        .await
        .map_err(|error| refuse_existing_product_name(error, product))?;
    let resets_next_release = before.is_none_or(|before| {
        product.packages != before.packages
            || product.next_release_branch != before.next_release_branch
    });
    let next_release = if resets_next_release {
        sync_next_release(tx, product).await?
    } else {
        None
    };
    if before.is_some_and(|before| product.name != before.name) {
        let releases = of_products(tx, &[product.id]).await?;
        queue_release_open_question_recount(tx, &releases).await?;
    }
    queue_next_release_build_read(tx, next_release.as_ref()).await?;
    Ok(next_release)
}

pub async fn delete_product_with_releases(
    ctx: &CiContext,
    project: ProjectId,
    product: ProductId,
) -> Result<(), RefusedChangeError> {
    let tx = ctx.db.worker_db.begin().await?;
    let product = lock_unmanaged_product(&tx, project, product).await?;
    let releases = delete_product_unless_published_sbom(&tx, product.id).await?;
    tx.commit().await?;
    publish_state(&ctx.db, &product, &releases);
    Ok(())
}

pub async fn delete_product_unless_published_sbom(
    tx: &DatabaseTransaction,
    product: ProductId,
) -> Result<Vec<ProductReleaseId>, RefusedChangeError> {
    let releases: Vec<ProductReleaseId> = EProductRelease::find()
        .select_only()
        .column(CProductRelease::Id)
        .filter(CProductRelease::Product.eq(product))
        .order_by_asc(CProductRelease::Id)
        .lock_exclusive()
        .into_tuple()
        .all(tx)
        .await?;
    if !published_sbom_release_ids(tx, &releases).await?.is_empty() {
        return Err(RefusedChangeError::PublishedSbomExists);
    }
    let deleted = EProduct::delete_by_id(product).exec(tx).await;
    deleted.map_err(refuse_delete_of_published_sbom)?;
    Ok(releases)
}

pub async fn delete_release_unless_next_or_published_sbom(
    ctx: &CiContext,
    project: ProjectId,
    release: ProductReleaseId,
) -> Result<(), RefusedChangeError> {
    let tx = ctx.db.worker_db.begin().await?;
    let (product, _, release) = lock_product_of_release(&tx, project, release).await?;
    if release.version.is_none() {
        return Err(RefusedChangeError::NextReleaseNeedsBranchChange);
    }
    if !published_sbom_release_ids(&tx, &[release.id])
        .await?
        .is_empty()
    {
        return Err(RefusedChangeError::PublishedSbomExists);
    }
    let deleted = EProductRelease::delete_by_id(release.id).exec(&tx).await;
    deleted.map_err(refuse_delete_of_published_sbom)?;
    tx.commit().await?;
    publish_state(&ctx.db, &product, &[release.id]);
    Ok(())
}

pub async fn set_release_hidden_reason(
    ctx: &CiContext,
    project: ProjectId,
    release: ProductReleaseId,
    reason: Option<String>,
) -> Result<MProductRelease, RefusedChangeError> {
    let reason = reason.map(|reason| check_and_clean_user_text("reason", &reason));
    let reason = reason.transpose()?;
    let tx = ctx.db.worker_db.begin().await?;
    let (product, _, release) = lock_product_of_release(&tx, project, release).await?;
    if published_sbom_release_ids(&tx, &[release.id])
        .await?
        .is_empty()
    {
        return Err(RefusedChangeError::NoPublishedSbom);
    }
    let release = AProductRelease {
        id: Set(release.id),
        unlisted_reason: Set(reason),
        ..Default::default()
    }
    .update(&tx)
    .await?;
    tx.commit().await?;
    publish_state(&ctx.db, &product, &[release.id]);
    Ok(release)
}

pub async fn reread_release_packages(
    ctx: &CiContext,
    project: ProjectId,
    product: ProductId,
    release: Option<ProductReleaseId>,
    user: UserId,
) -> Result<(), RefusedChangeError> {
    let tx = ctx.db.worker_db.begin().await?;
    let product = lock_product(&tx, project, product).await?;
    let mut releases = of_products(&tx, &[product.id]).await?;
    if let Some(wanted) = release {
        releases.retain(|release| release.id == wanted);
        let release = releases
            .first()
            .ok_or(RefusedChangeError::ReleaseNotFound)?;
        refuse_release_without_readable_build(release)?;
    }
    let mut sources = BTreeMap::new();
    for (source, packages) in packages_to_read_again_by_build(&releases) {
        let built = ReleasePackages::of_evaluation(&tx, source).await?;
        let entry_points = built
            .built_entry_points(&packages)
            .map_err(RefusedChangeError::PackagesNotBuilt)?;
        sources.insert(source, entry_points);
    }
    if sources.is_empty() {
        return Err(RefusedChangeError::NoBuildToRead);
    }
    let release_ids: Vec<ProductReleaseId> = releases.iter().map(|release| release.id).collect();
    let reuse = EvaluationStartReuse::OnlyRunning;
    let started_by = Some(UserOrApiKey::User(user));
    let started = start_sbom_evaluations_for_builds(&tx, &sources, &release_ids, started_by, reuse)
        .await
        .map_err(refuse_removed_evaluation)?;
    if started.len() < sources.len() {
        return Err(RefusedChangeError::EvaluationNotFound);
    }
    let recount = SbomEvaluationStart::ids_to_recount(started.values());
    enqueue_recount_open_questions(&tx, recount).await?;
    tx.commit().await?;
    publish_state(&ctx.db, &product, &release_ids);
    Ok(())
}

pub async fn reread_project_release_store_paths_without_sbom(
    tx: &DatabaseTransaction,
    project: ProjectId,
    started_by: Option<UserOrApiKey>,
    releases_with_new_answers: &[MProductRelease],
) -> Result<Vec<(MProduct, ProductReleaseId)>, LockError> {
    let of_project = project_products_task_not_deleting(project);
    let products = lock_products_by_condition(tx, project, of_project).await?;
    let ids: Vec<ProductId> = products.iter().map(|product| product.id).collect();
    let mut releases = of_products(tx, &ids).await?;
    let ids: Vec<ProductReleaseId> = releases.iter().map(|release| release.id).collect();
    let published = published_sbom_release_ids(tx, &ids).await?;
    releases.retain(|release| !published.contains(&release.id));

    let mut sources = BTreeMap::new();
    for (source, packages) in packages_to_read_again_by_build(&releases) {
        let built = ReleasePackages::of_evaluation(tx, source).await?;
        if let Ok(entry_points) = built.built_entry_points(&packages) {
            sources.insert(source, entry_points);
        }
    }
    let reuse = EvaluationStartReuse::FinishedOrRunning;
    let started = start_sbom_evaluations_for_builds(tx, &sources, &ids, started_by, reuse).await?;
    let starts_again = |source| started.get(&source).is_some_and(|start| start.is_new);
    releases.retain(|release| build_for_read_again(release).is_some_and(starts_again));
    let mut recount = SbomEvaluationStart::ids_to_recount(started.values());
    let with_new_answers = releases_with_new_answers.iter();
    recount.extend(with_new_answers.filter_map(|release| release.sbom_evaluation));
    enqueue_recount_open_questions(tx, recount).await?;
    let mut changed = Vec::new();
    for release in releases {
        let product = products
            .iter()
            .find(|product| product.id == release.product);
        changed.extend(product.map(|product| (product.clone(), release.id)));
    }
    Ok(changed)
}

fn refuse_release_without_readable_build(
    release: &MProductRelease,
) -> Result<(), RefusedChangeError> {
    if build_for_read_again(release).is_some() {
        return Ok(());
    }
    Err(
        match (packages_not_built_in_build(release), &release.error) {
            (Some(_), Some(error)) => RefusedChangeError::PackagesNotBuilt(error.clone()),
            _ if release.version.is_none() => RefusedChangeError::NoBuildToRead,
            _ => RefusedChangeError::BuildRemoved,
        },
    )
}

pub(super) fn build_for_read_again(release: &MProductRelease) -> Option<EvaluationId> {
    match packages_not_built_in_build(release) {
        Some(newest) => release.evaluation.filter(|shown| *shown != newest),
        None => release.next_release_build.or(release.evaluation),
    }
}

pub(super) fn packages_not_built_in_build(release: &MProductRelease) -> Option<EvaluationId> {
    let newest = release.next_release_build.or(release.evaluation);
    newest.filter(|_| release.failure == Some(ReleaseReadFailure::NotBuilt))
}

pub(super) fn packages_to_read_again_by_build(
    releases: &[MProductRelease],
) -> BTreeMap<EvaluationId, Vec<String>> {
    let mut sources: BTreeMap<EvaluationId, BTreeSet<&String>> = BTreeMap::new();
    for release in releases {
        if let Some(source) = build_for_read_again(release) {
            sources.entry(source).or_default().extend(&release.packages);
        }
    }
    sources
        .into_iter()
        .map(|(source, packages)| (source, packages.into_iter().cloned().collect()))
        .collect()
}

async fn queue_next_release_build_read(
    tx: &DatabaseTransaction,
    next_release: Option<&NextReleaseResult>,
) -> Result<(), DbErr> {
    match next_release.and_then(|next| next.newest_build) {
        Some(build) => enqueue_create_releases(tx, build).await,
        None => Ok(()),
    }
}

struct SelectedEvaluation {
    evaluation: MEvaluation,
    commit_hash: Vec<u8>,
    entry_points: Vec<EntryPointId>,
}

impl SelectedEvaluation {
    async fn load_for_release<C: ConnectionTrait>(
        db: &C,
        task: TaskId,
        evaluation: EvaluationId,
        packages: &[String],
    ) -> Result<Self, RefusedChangeError> {
        let evaluation = by_id::<EEvaluation, _>(db, evaluation)
            .await?
            .filter(|evaluation| {
                evaluation.task == Some(task) && evaluation.kind != EvaluationKind::Sbom
            })
            .ok_or(RefusedChangeError::EvaluationNotFound)?;
        let commit = by_id::<ECommit, _>(db, evaluation.commit)
            .await?
            .ok_or(RefusedChangeError::EvaluationNotFound)?;
        if !is_release_ready(&evaluation, &commit.hash) {
            return Err(RefusedChangeError::EvaluationNotReleaseReady);
        }
        if !matches!(
            evaluation.status,
            EvaluationStatus::Completed | EvaluationStatus::Failed
        ) {
            return Err(RefusedChangeError::EvaluationNotFinished);
        }
        let built = ReleasePackages::of_evaluation(db, evaluation.id).await?;
        if let Some(missing) = packages.iter().find(|package| !built.contains(package)) {
            return Err(RefusedChangeError::PackageNotInEvaluation(missing.clone()));
        }
        let entry_points = built
            .built_entry_points(packages)
            .map_err(RefusedChangeError::PackagesNotBuilt)?;
        Ok(Self {
            evaluation,
            commit_hash: commit.hash,
            entry_points,
        })
    }

    async fn tag_after_change<C: ConnectionTrait>(
        &self,
        db: &C,
        existing: &[MProductRelease],
        release: &MProductRelease,
    ) -> Result<Option<String>, DbErr> {
        if let Some(tag) = available_build_tag(existing, &self.evaluation, Some(release.id)) {
            return Ok(Some(tag));
        }
        let Some(before) = release.evaluation else {
            return Ok(None);
        };
        if before == self.evaluation.id {
            return Ok(release.git_tag_name.clone());
        }
        let Some(before) = by_id::<EEvaluation, _>(db, before).await? else {
            return Ok(None);
        };
        let commit = by_id::<ECommit, _>(db, before.commit).await?;
        let has_same_commit = commit.is_some_and(|commit| commit.hash == self.commit_hash);
        Ok(release.git_tag_name.clone().filter(|_| has_same_commit))
    }

    async fn start_reading_for_release(
        &self,
        tx: &DatabaseTransaction,
        release: &MProductRelease,
        packages: Vec<String>,
        started_by: Option<UserOrApiKey>,
    ) -> Result<(), RefusedChangeError> {
        let update = ReleaseBuildUpdate {
            release,
            packages,
            entry_points: Ok(self.entry_points.clone()),
        };
        start_sbom_evaluation_for_releases(tx, self.evaluation.id, &[update], started_by)
            .await
            .map_err(refuse_removed_evaluation)
    }
}

fn available_build_tag(
    existing: &[MProductRelease],
    evaluation: &MEvaluation,
    release: Option<ProductReleaseId>,
) -> Option<String> {
    let tag = branch_key::tag_name(&evaluation.branch)?;
    let is_used = existing
        .iter()
        .any(|other| Some(other.id) != release && other.git_tag_name.as_deref() == Some(tag));
    (!is_used).then(|| tag.to_owned())
}

fn refuse_existing_version(
    existing: &[MProductRelease],
    version: &str,
    release: Option<ProductReleaseId>,
) -> Result<(), RefusedChangeError> {
    let other = existing
        .iter()
        .find(|other| Some(other.id) != release && other.version.as_deref() == Some(version));
    match other {
        Some(other) => Err(RefusedChangeError::ExistingVersion {
            version: version.to_owned(),
            release: other.id,
        }),
        None => Ok(()),
    }
}

fn apply_product_request(
    product: &mut MProduct,
    request: ProductRequest,
) -> Result<(), RefusedChangeError> {
    if let Some(name) = request.name {
        product.name = check_product_name(&name)?;
    }
    if let Some(packages) = request.packages {
        product.packages = check_packages(packages)?;
    }
    if let Some(tag_patterns) = request.tag_patterns {
        product.tag_patterns = check_and_clean_user_texts("tag_patterns", tag_patterns)?;
    }
    if let Some(branch) = request.next_release_branch {
        let branch = branch.filter(|branch| !branch.trim().is_empty());
        let branch = branch.map(|branch| check_and_clean_user_text("next_release_branch", &branch));
        product.next_release_branch = branch.transpose()?;
        let branch = product.next_release_branch.as_deref();
        if branch.is_some_and(|branch| branch_key::is_unmerged_branch(&branch_key::branch(branch)))
        {
            return Err(RefusedChangeError::MergeQueueBranch);
        }
    }
    if let Some(publish_only_when_complete) = request.publish_only_when_complete {
        product.publish_only_when_complete = publish_only_when_complete;
    }
    if let Some(attach_to_git_host_release) = request.attach_to_git_host_release {
        product.attach_to_git_host_release = attach_to_git_host_release;
    }
    if let Some(public_page) = request.public_page {
        product.public_page = public_page;
    }
    Ok(())
}

fn check_product_name(name: &str) -> Result<String, RefusedChangeError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(RefusedChangeError::EmptyField("name"));
    }
    if name.chars().count() > MAX_NAME_LENGTH || name.chars().any(char::is_control) {
        return Err(RefusedChangeError::InvalidProductName);
    }
    Ok(name.to_owned())
}

fn check_release_version(version: &str) -> Result<String, RefusedChangeError> {
    let version = version.trim();
    if version.is_empty() {
        return Err(RefusedChangeError::EmptyField("version"));
    }
    if version.len() > MAX_VERSION_LENGTH || !version.chars().all(is_version_character) {
        return Err(RefusedChangeError::InvalidVersion);
    }
    Ok(version.to_owned())
}

fn check_packages(packages: Vec<String>) -> Result<Vec<String>, RefusedChangeError> {
    let packages = check_and_clean_user_texts("packages", packages)?;
    if packages.is_empty() {
        return Err(RefusedChangeError::EmptyField("packages"));
    }
    Ok(packages)
}

fn check_and_clean_user_texts(
    field: &'static str,
    texts: Vec<String>,
) -> Result<Vec<String>, RefusedChangeError> {
    if texts.len() > MAX_LIST_LENGTH {
        return Err(RefusedChangeError::TooManyEntries(field));
    }
    let mut seen = HashSet::new();
    let mut cleaned = Vec::with_capacity(texts.len());
    for text in texts {
        let text = check_and_clean_user_text(field, &text)?;
        if seen.insert(text.clone()) {
            cleaned.push(text);
        }
    }
    Ok(cleaned)
}

fn check_and_clean_user_text(
    field: &'static str,
    text: &str,
) -> Result<String, RefusedChangeError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(RefusedChangeError::EmptyField(field));
    }
    if text.chars().count() > MAX_TEXT_LENGTH || text.chars().any(char::is_control) {
        return Err(RefusedChangeError::InvalidText(field));
    }
    Ok(text.to_owned())
}

async fn lock_product(
    tx: &DatabaseTransaction,
    project: ProjectId,
    product: ProductId,
) -> Result<MProduct, RefusedChangeError> {
    let products = lock_products_by_condition(tx, project, CProduct::Id.eq(product)).await?;
    products
        .into_iter()
        .next()
        .ok_or(RefusedChangeError::ProductNotFound)
}

async fn lock_unmanaged_product(
    tx: &DatabaseTransaction,
    project: ProjectId,
    product: ProductId,
) -> Result<MProduct, RefusedChangeError> {
    let product = lock_product(tx, project, product).await?;
    if product.managed {
        return Err(RefusedChangeError::ManagedProduct);
    }
    Ok(product)
}

async fn lock_product_of_release(
    tx: &DatabaseTransaction,
    project: ProjectId,
    release: ProductReleaseId,
) -> Result<(MProduct, Vec<MProductRelease>, MProductRelease), RefusedChangeError> {
    let product = by_id::<EProductRelease, _>(tx, release)
        .await?
        .ok_or(RefusedChangeError::ReleaseNotFound)?
        .product;
    let product = lock_product(tx, project, product).await?;
    let existing = of_products(tx, &[product.id]).await?;
    let release = existing
        .iter()
        .find(|existing| existing.id == release)
        .cloned()
        .ok_or(RefusedChangeError::ReleaseNotFound)?;
    Ok((product, existing, release))
}

fn refuse_existing_product_name(error: DbErr, product: &MProduct) -> RefusedChangeError {
    match error.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => {
            RefusedChangeError::ExistingProductName(product.name.clone())
        }
        _ => error.into(),
    }
}

fn refuse_delete_of_published_sbom(error: DbErr) -> RefusedChangeError {
    match error.sql_err() {
        Some(SqlErr::ForeignKeyConstraintViolation(_)) => RefusedChangeError::PublishedSbomExists,
        _ => error.into(),
    }
}

fn refuse_removed_evaluation(error: DbErr) -> RefusedChangeError {
    let is_foreign_key = matches!(
        error.sql_err(),
        Some(SqlErr::ForeignKeyConstraintViolation(_))
    );
    if is_foreign_key || matches!(error, DbErr::RecordNotFound(_)) {
        return RefusedChangeError::EvaluationNotFound;
    }
    error.into()
}

pub fn publish_state(db: &DbContext, product: &MProduct, releases: &[ProductReleaseId]) {
    for release in releases {
        db.events.publish(StateChanged {
            release: *release,
            task: product.task,
        });
    }
}

async fn publish_release_and_start_next_build(
    ctx: &CiContext,
    product: &MProduct,
    next_release: Option<NextReleaseResult>,
) {
    let Some(next_release) = next_release else {
        return;
    };
    publish_state(&ctx.db, product, &[next_release.release]);
    if let Err(error) = start_next_release(ctx, &[product.id]).await {
        warn!(%error, product = %product.id, "Failed to start reading the latest build for the next release. It starts again with the next completed build.");
    }
}
