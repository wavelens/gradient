/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::evaluation::EvaluationKind;
use gradient_entity::{product, product_release, task};
use gradient_types::*;
use sea_orm::prelude::{Expr, Uuid};
use sea_orm::sea_query::{ExprTrait, IntoCondition, LockType, Query, SelectStatement, SimpleExpr};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, JoinType,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, RelationTrait, TransactionTrait,
};
use thiserror::Error;

use crate::lookup::by_id_for_delete;
use crate::product_releases::of_products;
use crate::server_instance::is_delete_mark_server_running;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProductOwner {
    Task { task: TaskId, project: ProjectId },
    Project(ProjectId),
}

impl ProductOwner {
    fn task_belongs_to_owner(self) -> SimpleExpr {
        match self {
            Self::Task { task, project } => CTask::Id.eq(task).and(CTask::Project.eq(project)),
            Self::Project(project) => CTask::Project.eq(project),
        }
    }

    fn product_belongs_to_owner(self) -> SimpleExpr {
        CProduct::Task.in_subquery(
            Query::select()
                .column(CTask::Id)
                .from(task::Entity)
                .and_where(self.task_belongs_to_owner())
                .to_owned(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteRefusal {
    PublishedSbomsExist { count: u64 },
    DeleteInProgress,
    NotFoundOrNotInProject,
}

#[derive(Debug, Error)]
pub enum LockError {
    #[error("The task moved to another project in the meantime. Load the page again.")]
    TaskInOtherProject,
    #[error("Deletion is in progress for the task or its project.")]
    DeleteInProgress,
    #[error(transparent)]
    Database(#[from] DbErr),
}

pub async fn load_task_products<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<Vec<MProduct>, DbErr> {
    EProduct::find()
        .filter(CProduct::Task.eq(task))
        .order_by_asc(CProduct::Name)
        .order_by_asc(CProduct::Id)
        .all(db)
        .await
}

pub async fn load_project_products_with_task<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<(MProduct, MTask)>, DbErr> {
    let products = EProduct::find()
        .find_also_related(task::Entity)
        .filter(CTask::Project.eq(project))
        .filter(CTask::DeletingServerInstance.is_null())
        .order_by_asc(CTask::DisplayName)
        .order_by_asc(CTask::Name)
        .order_by_asc(CProduct::Name)
        .order_by_asc(CProduct::Id)
        .all(db)
        .await?;
    let with_task = products.into_iter();
    Ok(with_task
        .filter_map(|(product, task)| Some((product, task?)))
        .collect())
}

struct LockedIds {
    tasks: Vec<TaskId>,
    products: Vec<ProductId>,
}

pub async fn lock_project_rows<C: ConnectionTrait>(
    db: &C,
    projects: &[ProjectId],
) -> Result<(), LockError> {
    let deleting = try_lock_project_rows(db, projects).await?;
    if deleting.iter().any(Option::is_some) {
        return Err(LockError::DeleteInProgress);
    }
    Ok(())
}

async fn try_lock_project_rows<C: ConnectionTrait>(
    db: &C,
    projects: &[ProjectId],
) -> Result<Vec<Option<ServerInstanceId>>, DbErr> {
    EProject::find()
        .select_only()
        .column(CProject::DeletingServerInstance)
        .filter(CProject::Id.is_in(projects.iter().copied()))
        .order_by_asc(CProject::Id)
        .lock(LockType::NoKeyUpdate)
        .into_tuple()
        .all(db)
        .await
}

pub async fn lock_project_tasks_for_update<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    tasks: impl Into<Condition>,
) -> Result<Vec<TaskId>, LockError> {
    lock_project_rows(db, &[project]).await?;
    let locked: Vec<(TaskId, ProjectId, Option<ServerInstanceId>)> = ETask::find()
        .select_only()
        .column(CTask::Id)
        .column(CTask::Project)
        .column(CTask::DeletingServerInstance)
        .filter(tasks)
        .order_by_asc(CTask::Id)
        .lock(LockType::KeyShare)
        .into_tuple()
        .all(db)
        .await?;
    if locked.iter().any(|(_, current, _)| *current != project) {
        return Err(LockError::TaskInOtherProject);
    }
    if locked.iter().any(|(_, _, deleting)| deleting.is_some()) {
        return Err(LockError::DeleteInProgress);
    }
    Ok(locked.into_iter().map(|(task, ..)| task).collect())
}

pub async fn lock_products_by_condition<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    products: impl Into<Condition>,
) -> Result<Vec<MProduct>, LockError> {
    let products = products.into();
    let tasks = CTask::Id.in_subquery(tasks_of_products(products.clone()));
    lock_project_tasks_for_update(db, project, tasks).await?;
    Ok(lock_product_rows(db, products).await?)
}

pub async fn has_products<C: ConnectionTrait>(db: &C, project: ProjectId) -> Result<bool, DbErr> {
    let product: Option<ProductId> = EProduct::find()
        .select_only()
        .column(CProduct::Id)
        .filter(project_products_task_not_deleting(project))
        .limit(1)
        .into_tuple()
        .one(db)
        .await?;
    Ok(product.is_some())
}

pub fn project_products_task_not_deleting(project: ProjectId) -> SimpleExpr {
    let tasks = Query::select()
        .column(CTask::Id)
        .from(task::Entity)
        .and_where(CTask::Project.eq(project))
        .and_where(CTask::DeletingServerInstance.is_null())
        .to_owned();
    CProduct::Task.in_subquery(tasks)
}

/// The task can move to another project during the wait for its row. Release the lock and retry in that case. Locking the new project last can deadlock with the deletion of that project.
pub async fn lock_products_for_update(
    tx: &DatabaseTransaction,
    products: impl Into<Condition>,
) -> Result<Vec<MProduct>, DbErr> {
    let products = products.into();
    loop {
        let savepoint = tx.begin().await?;
        if lock_projects_and_tasks_for_products(&savepoint, products.clone()).await? {
            let locked = lock_product_rows(&savepoint, products).await?;
            savepoint.commit().await?;
            return Ok(locked);
        }
        savepoint.rollback().await?;
    }
}

async fn lock_product_rows<C: ConnectionTrait>(
    db: &C,
    products: Condition,
) -> Result<Vec<MProduct>, DbErr> {
    EProduct::find()
        .filter(products)
        .order_by_asc(CProduct::Id)
        .lock(LockType::NoKeyUpdate)
        .all(db)
        .await
}

fn tasks_of_products(products: Condition) -> SelectStatement {
    Query::select()
        .column(CProduct::Task)
        .from(product::Entity)
        .cond_where(products)
        .to_owned()
}

async fn lock_projects_and_tasks_for_products<C: ConnectionTrait>(
    db: &C,
    products: Condition,
) -> Result<bool, DbErr> {
    let tasks = tasks_of_products(products);
    let projects = Query::select()
        .column(CTask::Project)
        .from(task::Entity)
        .and_where(CTask::Id.in_subquery(tasks.clone()))
        .to_owned();
    let locked_projects = EProject::find()
        .select_only()
        .column(CProject::Id)
        .filter(CProject::Id.in_subquery(projects))
        .order_by_asc(CProject::Id)
        .lock(LockType::KeyShare)
        .into_tuple::<ProjectId>()
        .all(db)
        .await?;
    let current_projects = ETask::find()
        .select_only()
        .column(CTask::Project)
        .filter(CTask::Id.in_subquery(tasks))
        .order_by_asc(CTask::Id)
        .lock(LockType::KeyShare)
        .into_tuple::<ProjectId>()
        .all(db)
        .await?;
    Ok(current_projects
        .iter()
        .all(|project| locked_projects.contains(project)))
}

pub async fn count_published_sboms_for_task_or_project<C: ConnectionTrait>(
    db: &C,
    owner: ProductOwner,
) -> Result<u64, DbErr> {
    count_published_sboms(db, owner.product_belongs_to_owner()).await
}

pub async fn count_published_sboms<C: ConnectionTrait>(
    db: &C,
    products: SimpleExpr,
) -> Result<u64, DbErr> {
    EReleasedSbom::find()
        .select_only()
        .column(CReleasedSbom::Id)
        .join(
            JoinType::InnerJoin,
            gradient_entity::released_sbom::Relation::Release.def(),
        )
        .join(
            JoinType::InnerJoin,
            gradient_entity::product_release::Relation::Product.def(),
        )
        .filter(products)
        .count(db)
        .await
}

pub async fn begin_delete_task_or_project(
    tx: &DatabaseTransaction,
    owner: ProductOwner,
    confirmed_count: u64,
    server: ServerInstanceId,
    run: Uuid,
) -> Result<Result<(), DeleteRefusal>, DbErr> {
    if let Err(refusal) = lock_and_verify_delete_targets(tx, owner, confirmed_count).await? {
        return Ok(Err(refusal));
    }
    if let Err(refusal) = refuse_delete_in_progress(tx, owner, server).await? {
        return Ok(Err(refusal));
    }
    set_delete_fields(tx, owner, None, Some((server, run))).await?;
    Ok(Ok(()))
}

async fn refuse_delete_in_progress(
    tx: &DatabaseTransaction,
    owner: ProductOwner,
    this_server: ServerInstanceId,
) -> Result<Result<(), DeleteRefusal>, DbErr> {
    let marked: Option<Option<ServerInstanceId>> = match owner {
        ProductOwner::Task { task, .. } => {
            ETask::find_by_id(task)
                .select_only()
                .column(CTask::DeletingServerInstance)
                .into_tuple()
                .one(tx)
                .await?
        }
        ProductOwner::Project(project) => {
            EProject::find_by_id(project)
                .select_only()
                .column(CProject::DeletingServerInstance)
                .into_tuple()
                .one(tx)
                .await?
        }
    };
    let is_running = match marked.flatten() {
        Some(marked) => is_delete_mark_server_running(tx, marked, this_server).await?,
        None => false,
    };
    Ok(if is_running {
        Err(DeleteRefusal::DeleteInProgress)
    } else {
        Ok(())
    })
}

pub async fn clear_failed_delete_fields<C: ConnectionTrait>(
    db: &C,
    owner: ProductOwner,
    run: Uuid,
) -> Result<(), DbErr> {
    set_delete_fields(db, owner, Some(run), None).await
}

pub async fn clear_dead_instance_references<C: ConnectionTrait>(
    db: &C,
    server: ServerInstanceId,
) -> Result<u64, DbErr> {
    let none = || Expr::value(None::<Uuid>);
    let projects = EProject::update_many()
        .col_expr(CProject::DeletingServerInstance, none())
        .col_expr(CProject::DeletingRunId, none())
        .filter(CProject::DeletingServerInstance.eq(server))
        .exec(db)
        .await?;
    let tasks = ETask::update_many()
        .col_expr(CTask::DeletingServerInstance, none())
        .col_expr(CTask::DeletingRunId, none())
        .filter(CTask::DeletingServerInstance.eq(server))
        .exec(db)
        .await?;
    Ok(projects.rows_affected + tasks.rows_affected)
}

async fn set_delete_fields<C: ConnectionTrait>(
    db: &C,
    owner: ProductOwner,
    current_run: Option<Uuid>,
    new: Option<(ServerInstanceId, Uuid)>,
) -> Result<(), DbErr> {
    let server = Expr::value(new.map(|(server, _)| server));
    let run = Expr::value(new.map(|(_, run)| run));
    match owner {
        ProductOwner::Task { task, .. } => {
            let current = current_run.map(|current| CTask::DeletingRunId.eq(current));
            ETask::update_many()
                .col_expr(CTask::DeletingServerInstance, server)
                .col_expr(CTask::DeletingRunId, run)
                .filter(CTask::Id.eq(task))
                .filter(Condition::all().add_option(current))
                .exec(db)
                .await?
        }
        ProductOwner::Project(project) => {
            let current = current_run.map(|current| CProject::DeletingRunId.eq(current));
            EProject::update_many()
                .col_expr(CProject::DeletingServerInstance, server)
                .col_expr(CProject::DeletingRunId, run)
                .filter(CProject::Id.eq(project))
                .filter(Condition::all().add_option(current))
                .exec(db)
                .await?
        }
    };
    Ok(())
}

pub async fn delete_task_or_project_with_published_sboms(
    tx: &DatabaseTransaction,
    owner: ProductOwner,
    confirmed_count: u64,
) -> Result<Result<Vec<MProductRelease>, DeleteRefusal>, DbErr> {
    tx.execute_unprepared("SET LOCAL statement_timeout = 0")
        .await?;
    let locked = match lock_and_verify_delete_targets(tx, owner, confirmed_count).await? {
        Ok(locked) => locked,
        Err(refusal) => return Ok(Err(refusal)),
    };
    lock_task_evaluations(tx, locked.tasks).await?;
    let releases = of_products(tx, &locked.products).await?;
    let of_locked_products = Query::select()
        .column(CProductRelease::Id)
        .from(product_release::Entity)
        .and_where(CProductRelease::Product.is_in(locked.products.clone()))
        .to_owned();
    EReleasedSbom::delete_many()
        .filter(CReleasedSbom::Release.in_subquery(of_locked_products))
        .exec(tx)
        .await?;
    EProduct::delete_many()
        .filter(CProduct::Id.is_in(locked.products))
        .exec(tx)
        .await?;
    match owner {
        ProductOwner::Task { task, .. } => ETask::delete_by_id(task).exec(tx).await?,
        ProductOwner::Project(project) => EProject::delete_by_id(project).exec(tx).await?,
    };
    Ok(Ok(releases))
}

async fn lock_and_verify_delete_targets(
    tx: &DatabaseTransaction,
    owner: ProductOwner,
    confirmed_count: u64,
) -> Result<Result<LockedIds, DeleteRefusal>, DbErr> {
    let has_project = match owner {
        ProductOwner::Project(project) => by_id_for_delete::<EProject, _>(tx, project)
            .await?
            .is_some(),
        ProductOwner::Task { project, .. } => {
            !try_lock_project_rows(tx, &[project]).await?.is_empty()
        }
    };
    let tasks = lock_tasks_for_delete(tx, owner).await?;
    let is_task_missing = matches!(owner, ProductOwner::Task { .. }) && tasks.is_empty();
    if !has_project || is_task_missing {
        return Ok(Err(DeleteRefusal::NotFoundOrNotInProject));
    }
    let products = lock_product_rows(tx, owner.product_belongs_to_owner().into_condition()).await?;
    let count = count_published_sboms_for_task_or_project(tx, owner).await?;
    if count != confirmed_count {
        return Ok(Err(DeleteRefusal::PublishedSbomsExist { count }));
    }
    let products = products.iter().map(|product| product.id).collect();
    Ok(Ok(LockedIds { tasks, products }))
}

async fn lock_tasks_for_delete(
    tx: &DatabaseTransaction,
    owner: ProductOwner,
) -> Result<Vec<TaskId>, DbErr> {
    ETask::find()
        .select_only()
        .column(CTask::Id)
        .filter(owner.task_belongs_to_owner())
        .order_by_asc(CTask::Id)
        .lock(LockType::Update)
        .into_tuple()
        .all(tx)
        .await
}

async fn lock_task_evaluations(tx: &DatabaseTransaction, tasks: Vec<TaskId>) -> Result<(), DbErr> {
    EEvaluation::find()
        .select_only()
        .column(CEvaluation::Id)
        .filter(CEvaluation::Task.is_in(tasks))
        .order_by_asc(CEvaluation::Kind.eq(EvaluationKind::Sbom))
        .order_by_asc(CEvaluation::Id)
        .lock(LockType::Update)
        .into_tuple::<EvaluationId>()
        .all(tx)
        .await?;
    Ok(())
}
