/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet};

use gradient_db::deliveries::release_sbom::{
    enqueue_recount_open_questions, enqueue_sign_release_sboms,
};
use gradient_db::evaluations::sbom::{
    EvaluationStartReuse, SbomEvaluationStart, lock_builds_for_reading, newest_sbom_evaluation,
    start_sbom_evaluations_for_builds,
};
use gradient_db::evaluations::sbom_store_paths::project_cannot_read_any_store_paths;
use gradient_db::product_releases::of_products;
use gradient_db::products::{
    LockError, ProductOwner, count_published_sboms_for_task_or_project, lock_products_by_condition,
    lock_project_rows, lock_project_tasks_for_update,
};
use gradient_db::sbom::copy_sbom_to_project::{
    MoveExceedsMaximumError, SbomCopyResult, copy_answers_to_project,
    copy_package_descriptions_to_project, move_product_answers_to_project, plan_sbom_copy,
    write_selected_licenses_readers_manufacturer,
};
use gradient_db::tasks::{move_to_project, task_has_active_evaluation_or_unfinished_exec_job};
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::prelude::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseTransaction, DbErr, EntityTrait, QueryFilter,
    QuerySelect,
};

use super::release_builds::ReleasePackages;
use super::release_commands::{
    build_for_read_again, packages_to_read_again_by_build, publish_state,
};
use super::store_sbom_evaluation_results::FILES_NOT_READABLE_ERROR;
use crate::context::CiContext;

#[derive(Debug, thiserror::Error)]
pub enum MoveTaskError {
    #[error("The task has running evaluations or exec jobs")]
    TaskIsRunning,
    #[error("Task not found")]
    TaskNotFound,
    #[error("The user cannot edit products in the project {0}.")]
    NotAllowedToEditProducts(ProjectId),
    #[error(transparent)]
    ExceedsMaximum(#[from] MoveExceedsMaximumError),
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Database(#[from] DbErr),
}

#[derive(Clone, Copy, Debug)]
pub struct EditProductsPermissions {
    pub can_edit_products_in_source_project: bool,
    pub can_edit_products_in_target_project: bool,
}

pub struct MovedTaskWithCopiedSbom {
    pub task: MTask,
    pub copied: SbomCopyResult,
    changed_releases: Vec<(MProduct, Vec<ProductReleaseId>)>,
}

impl MovedTaskWithCopiedSbom {
    pub fn publish_moved_task_state(&self, ctx: &CiContext) {
        for (product, releases) in &self.changed_releases {
            publish_state(&ctx.db, product, releases);
        }
    }
}

pub async fn move_with_sbom_answers_and_settings(
    tx: &DatabaseTransaction,
    task: MTask,
    to: ProjectId,
    user: UserId,
    permissions: EditProductsPermissions,
) -> Result<MovedTaskWithCopiedSbom, MoveTaskError> {
    let from = task.project;
    lock_project_rows(tx, &[from, to]).await?;
    let task = ETask::find_by_id(task.id)
        .lock_exclusive()
        .one(tx)
        .await?
        .filter(|current| current.project == from)
        .ok_or(MoveTaskError::TaskNotFound)?;
    lock_project_tasks_for_update(tx, from, CTask::Id.eq(task.id)).await?;
    let products = lock_products_by_condition(tx, from, CProduct::Task.eq(task.id)).await?;
    if task_has_active_evaluation_or_unfinished_exec_job(tx, task.id).await? {
        return Err(MoveTaskError::TaskIsRunning);
    }
    if !products.is_empty() && !permissions.can_edit_products_in_target_project {
        return Err(MoveTaskError::NotAllowedToEditProducts(to));
    }
    let owner = ProductOwner::Task {
        task: task.id,
        project: from,
    };
    if !permissions.can_edit_products_in_source_project
        && count_published_sboms_for_task_or_project(tx, owner).await? > 0
    {
        return Err(MoveTaskError::NotAllowedToEditProducts(from));
    }
    let mut copied = SbomCopyResult::default();
    if !products.is_empty() {
        copied = plan_sbom_copy(tx, from, to).await??;
    }
    let moved = move_to_project(tx, task, to)
        .await?
        .ok_or(MoveTaskError::TaskNotFound)?;

    let mut releases = Vec::new();
    if !products.is_empty() {
        let ids: Vec<ProductId> = products.iter().map(|product| product.id).collect();
        releases = of_products(tx, &ids).await?;
        let release_ids: Vec<ProductReleaseId> =
            releases.iter().map(|release| release.id).collect();
        move_product_answers_to_project(tx, &release_ids, to).await?;
        write_selected_licenses_readers_manufacturer(tx, &copied).await?;
        copy_answers_to_project(tx, from, to, &mut copied).await?;
        let recount = retry_sbom_on_readable_releases(tx, &releases, from, to, user).await?;
        enqueue_sign_release_sboms(tx, to).await?;
        enqueue_recount_open_questions(tx, recount).await?;
    }
    let with_releases = products.into_iter().map(|product| {
        let of_product = releases
            .iter()
            .filter(|release| release.product == product.id);
        let ids = of_product.map(|release| release.id).collect();
        (product, ids)
    });
    Ok(MovedTaskWithCopiedSbom {
        task: moved,
        copied,
        changed_releases: with_releases.collect(),
    })
}

async fn retry_sbom_on_readable_releases(
    tx: &DatabaseTransaction,
    releases: &[MProductRelease],
    from: ProjectId,
    to: ProjectId,
    user: UserId,
) -> Result<BTreeSet<EvaluationId>, DbErr> {
    let sources = packages_to_read_again_by_build(releases);
    let builds: Vec<EvaluationId> = sources.keys().copied().collect();
    let release_ids: Vec<ProductReleaseId> = releases.iter().map(|release| release.id).collect();
    let existing_builds = lock_builds_for_reading(tx, &builds, &release_ids).await?;
    let mut read_before = BTreeMap::new();
    for source in sources.keys() {
        if let Some(evaluation) = newest_sbom_evaluation(tx, *source).await? {
            read_before.insert(*source, evaluation.id);
        }
    }
    let sbom_evaluations: Vec<EvaluationId> = read_before.values().copied().collect();
    copy_package_descriptions_to_project(tx, &sbom_evaluations, from, to).await?;

    let mut to_start = BTreeMap::new();
    for (source, packages) in sources {
        let is_readable = match read_before.get(&source) {
            Some(evaluation) => !project_cannot_read_any_store_paths(tx, *evaluation).await?,
            None => true,
        };
        if is_readable {
            let built = ReleasePackages::of_evaluation(tx, source).await?;
            if let Ok(entry_points) = built.built_entry_points(&packages) {
                to_start.insert(source, entry_points);
            }
            continue;
        }
        let changed: Vec<&MProductRelease> = releases
            .iter()
            .filter(|release| build_for_read_again(release) == Some(source))
            .collect();
        let failure = ReleaseReadFailure::FilesNotReadable;
        EProductRelease::update_many()
            .col_expr(CProductRelease::Failure, Expr::value(failure))
            .col_expr(
                CProductRelease::Error,
                Expr::value(FILES_NOT_READABLE_ERROR),
            )
            .filter(CProductRelease::Id.is_in(changed.iter().map(|release| release.id)))
            .exec(tx)
            .await?;
        if existing_builds.contains_key(&source) {
            let next = changed.iter().filter(|release| release.version.is_none());
            clear_unreadable_build_sbom(tx, next.map(|release| release.id), source).await?;
        }
    }
    let reuse = EvaluationStartReuse::OnlyRunning;
    let started_by = Some(UserOrApiKey::User(user));
    let started =
        start_sbom_evaluations_for_builds(tx, &to_start, &release_ids, started_by, reuse).await?;
    Ok(SbomEvaluationStart::ids_to_recount(started.values()))
}

async fn clear_unreadable_build_sbom(
    tx: &DatabaseTransaction,
    next_releases: impl Iterator<Item = ProductReleaseId>,
    source: EvaluationId,
) -> Result<(), DbErr> {
    for id in next_releases {
        let release = AProductRelease {
            id: Set(id),
            next_release_build: Set(Some(source)),
            evaluation: Set(None),
            sbom_evaluation: Set(None),
            open_question_keys: Set(None),
            all_packages_known: Set(None),
            changed_since_published: Set(None),
            numbers_key: Set(None),
            ..Default::default()
        };
        release.update(tx).await?;
    }
    Ok(())
}
