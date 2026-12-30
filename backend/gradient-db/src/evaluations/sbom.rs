/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use gradient_api_types::PackageField;
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus, RunOptions};
use gradient_entity::evaluation_message::MessageLevel;
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_entity::sbom_evaluation_entry_point;
use gradient_types::*;
use sea_orm::sea_query::{Expr, LockType, Query, SimpleExpr};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
    IntoActiveModel, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};

use super::compute_pipeline::any_missing_result;
use super::flake_input_overrides::copy_evaluation_input_overrides;
use super::messages::of_evaluation_oldest_first;
use crate::DbContext;
use crate::build_jobs::evaluation_build_statuses;
use crate::deliveries::release_sbom::enqueue_finish_release_sbom;
use crate::evaluation_channel_pins::copy_channel_pins;
use crate::scheduling::assignment_record::newest_dispatch_outcome_sql;
use crate::status::{
    EvaluationAbortReasonWithUserIdAndReplacementId, change_evaluation_status,
    update_evaluation_status,
};
use crate::store_path_content_variant_trust::project_trusts_content_variant_exists_sql;

#[macro_export]
macro_rules! exclude_sbom_evaluations {
    ($evaluation:literal) => {
        concat!($evaluation, ".kind <> 5")
    };
}

const _: () = assert!(EvaluationKind::Sbom as i32 == 5);

pub fn not_sbom() -> SimpleExpr {
    CEvaluation::Kind.ne(EvaluationKind::Sbom)
}

crate::sql_fn! {
    ACTIVE_SBOM_EVALUATION_IDS_SQL = || format!(
        "SELECT id FROM evaluation WHERE kind = {sbom} AND status = {building}",
        sbom = i32::from(EvaluationKind::Sbom),
        building = crate::sql::status::eval(EvaluationStatus::Building),
    ),
        params = [];

    READABLE_FLAKE_SOURCE_SBOM_EVALUATION_IDS_SQL = || format!(
        "SELECT e.id FROM evaluation e JOIN task t ON t.id = e.task \
         WHERE e.id = ANY($1::uuid[]) AND e.kind = {sbom} \
           AND EXISTS (SELECT 1 FROM cached_path source \
                       WHERE source.hash = substr(e.flake_source, length('/nix/store/') + 1, 32) \
                         AND {readable}) \
           AND NOT {newest_job_failed}",
        sbom = i32::from(EvaluationKind::Sbom),
        newest_job_failed = newest_dispatch_outcome_sql("e.id", DispatchedJobOutcome::Failed),
        readable = project_trusts_content_variant_exists_sql("source.id", "t.project"),
    ),
        params = [EvaluationIds(64)];

    SBOM_ENTRY_POINTS_BY_STORED_ANSWER_SQL = || format!(
        "SELECT DISTINCT ep.id, ep.eval, ep.derivation \
         FROM evaluation e \
         JOIN task t ON t.id = e.task \
         JOIN package_field_override a ON a.project = t.project \
         JOIN entry_point ep ON ep.evaluation = e.id AND ep.eval = a.value ->> 'package' \
         WHERE e.id = $1 AND a.field = {contents} AND a.undone_at IS NULL",
        contents = i16::from(PackageField::Contents),
    ),
        params = [EvaluationId];

    SET_SBOM_EVALUATION_ON_RELEASES = || format!(
        "WITH moved AS MATERIALIZED ( \
             SELECT id FROM product_release WHERE evaluation = $1 OR next_release_build = $1 \
             ORDER BY id FOR NO KEY UPDATE) \
         UPDATE product_release r SET \
             sbom_evaluation = CASE WHEN r.evaluation = $1 THEN $2 ELSE r.sbom_evaluation END, \
             error = CASE WHEN coalesce(r.next_release_build, r.evaluation) = $1 THEN NULL ELSE r.error END, \
             failure = CASE WHEN coalesce(r.next_release_build, r.evaluation) = $1 THEN NULL ELSE r.failure END \
         FROM moved WHERE moved.id = r.id \
           AND (r.evaluation = $1 AND r.sbom_evaluation IS DISTINCT FROM $2 \
                OR coalesce(r.next_release_build, r.evaluation) = $1 AND r.failure IS NOT NULL) \
           AND NOT (coalesce(r.next_release_build, r.evaluation) = $1 AND r.failure IS NOT DISTINCT FROM {not_built})",
        not_built = i16::from(ReleaseReadFailure::NotBuilt),
    ),
        params = [EvaluationId, EvaluationId];
}

pub async fn sbom_evaluation_ids_with_stored_source<C: ConnectionTrait>(
    db: &C,
    evaluations: &[EvaluationId],
) -> Result<HashSet<EvaluationId>, DbErr> {
    let mut stored = HashSet::new();
    for chunk in evaluations.chunks(crate::IN_CHUNK_SIZE) {
        let ids: Vec<uuid::Uuid> = chunk.iter().map(|id| id.into_inner()).collect();
        let rows = db
            .query_all_raw(READABLE_FLAKE_SOURCE_SBOM_EVALUATION_IDS_SQL.bind([ids.into()]))
            .await?;
        for row in rows {
            stored.insert(EvaluationId::new(row.try_get("", "id")?));
        }
    }
    Ok(stored)
}

pub async fn evaluation_error_text<C: ConnectionTrait>(
    db: &C,
    evaluation: &MEvaluation,
) -> Result<Option<String>, DbErr> {
    let default_text = match evaluation.status {
        EvaluationStatus::Failed => "Failed to read the packages.",
        EvaluationStatus::Aborted => "Reading the packages was aborted.",
        _ => return Ok(None),
    };
    let stored_error = of_evaluation_oldest_first(db, evaluation.id)
        .await?
        .into_iter()
        .find(|message| message.level == MessageLevel::Error)
        .map(|message| message.message);
    Ok(Some(
        stored_error.unwrap_or_else(|| default_text.to_owned()),
    ))
}

pub async fn active_evaluation_ids<C: ConnectionTrait>(db: &C) -> Result<Vec<EvaluationId>, DbErr> {
    db.query_all_raw(ACTIVE_SBOM_EVALUATION_IDS_SQL.stmt())
        .await?
        .iter()
        .map(|row| row.try_get::<uuid::Uuid>("", "id").map(EvaluationId::new))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvaluationStartReuse {
    FinishedOrRunning,
    OnlyRunning,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SbomEvaluationStart {
    pub evaluation: EvaluationId,
    pub is_new: bool,
    pub recount_open_questions: bool,
}

impl SbomEvaluationStart {
    pub fn ids_to_recount<'a>(
        started: impl IntoIterator<Item = &'a Self>,
    ) -> BTreeSet<EvaluationId> {
        started
            .into_iter()
            .filter(|start| start.recount_open_questions)
            .map(|start| start.evaluation)
            .collect()
    }
}

pub async fn lock_builds_for_reading(
    tx: &DatabaseTransaction,
    builds: &[EvaluationId],
    releases: &[ProductReleaseId],
) -> Result<BTreeMap<EvaluationId, MEvaluation>, DbErr> {
    let builds = || builds.iter().copied();
    let tasks = Query::select()
        .column(CEvaluation::Task)
        .from(gradient_entity::evaluation::Entity)
        .and_where(CEvaluation::Id.is_in(builds()))
        .to_owned();
    ETask::find()
        .select_only()
        .column(CTask::Id)
        .filter(CTask::Id.in_subquery(tasks))
        .order_by_asc(CTask::Id)
        .lock(LockType::KeyShare)
        .into_tuple::<TaskId>()
        .all(tx)
        .await?;
    let locked = EEvaluation::find()
        .filter(CEvaluation::Id.is_in(builds()))
        .order_by_asc(CEvaluation::Id)
        .lock_exclusive()
        .all(tx)
        .await?;
    EEvaluation::find()
        .select_only()
        .column(CEvaluation::Id)
        .filter(CEvaluation::Previous.is_in(builds()))
        .filter(CEvaluation::Kind.eq(EvaluationKind::Sbom))
        .order_by_asc(CEvaluation::Id)
        .lock(LockType::NoKeyUpdate)
        .into_tuple::<EvaluationId>()
        .all(tx)
        .await?;
    EProductRelease::find()
        .select_only()
        .column(CProductRelease::Id)
        .filter(
            Condition::any()
                .add(CProductRelease::Id.is_in(releases.iter().copied()))
                .add(CProductRelease::Evaluation.is_in(builds()))
                .add(CProductRelease::NextReleaseBuild.is_in(builds())),
        )
        .order_by_asc(CProductRelease::Id)
        .lock(LockType::NoKeyUpdate)
        .into_tuple::<ProductReleaseId>()
        .all(tx)
        .await?;
    Ok(locked.into_iter().map(|build| (build.id, build)).collect())
}

pub async fn start_sbom_evaluations_for_builds(
    tx: &DatabaseTransaction,
    entry_points_by_build: &BTreeMap<EvaluationId, Vec<EntryPointId>>,
    releases: &[ProductReleaseId],
    started_by: Option<UserOrApiKey>,
    reuse: EvaluationStartReuse,
) -> Result<BTreeMap<EvaluationId, SbomEvaluationStart>, DbErr> {
    let builds: Vec<EvaluationId> = entry_points_by_build.keys().copied().collect();
    let locked = lock_builds_for_reading(tx, &builds, releases).await?;
    let mut started = BTreeMap::new();
    for (build, source) in locked {
        let entry_points = &entry_points_by_build[&build];
        let (evaluation, is_new) =
            reuse_or_start_evaluation(tx, source, entry_points, started_by, reuse).await?;
        let changed = set_sbom_evaluation_on_releases(tx, build, evaluation).await?;
        let start = SbomEvaluationStart {
            evaluation,
            is_new,
            recount_open_questions: changed > 0 && !is_new,
        };
        started.insert(build, start);
    }
    Ok(started)
}

/// Two concurrent callers get the same evaluation through the row lock of the source evaluation. `db` can also be an open transaction.
pub async fn start_sbom_evaluation<C>(
    db: &C,
    source: EvaluationId,
    entry_points: &[EntryPointId],
) -> Result<EvaluationId, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    start_sbom_evaluation_for_user(db, source, entry_points, None).await
}

pub async fn start_new_sbom_evaluation<C>(
    db: &C,
    source: EvaluationId,
    entry_points: &[EntryPointId],
    started_by: Option<UserOrApiKey>,
) -> Result<EvaluationId, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let reuse = EvaluationStartReuse::OnlyRunning;
    start_or_reuse_sbom_evaluation(db, source, entry_points, started_by, reuse).await
}

pub async fn start_sbom_evaluation_for_user<C>(
    db: &C,
    source: EvaluationId,
    entry_points: &[EntryPointId],
    started_by: Option<UserOrApiKey>,
) -> Result<EvaluationId, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let reuse = EvaluationStartReuse::FinishedOrRunning;
    start_or_reuse_sbom_evaluation(db, source, entry_points, started_by, reuse).await
}

async fn start_or_reuse_sbom_evaluation<C>(
    db: &C,
    source: EvaluationId,
    entry_points: &[EntryPointId],
    started_by: Option<UserOrApiKey>,
    reuse: EvaluationStartReuse,
) -> Result<EvaluationId, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let tx = db.begin().await?;
    let builds = BTreeMap::from([(source, entry_points.to_vec())]);
    let started = start_sbom_evaluations_for_builds(&tx, &builds, &[], started_by, reuse).await?;
    let started = started
        .get(&source)
        .ok_or_else(|| DbErr::RecordNotFound(format!("evaluation {source}")))?;
    if started.recount_open_questions {
        enqueue_finish_release_sbom(&tx, started.evaluation).await?;
    }
    tx.commit().await?;
    Ok(started.evaluation)
}

async fn reuse_or_start_evaluation(
    tx: &DatabaseTransaction,
    source: MEvaluation,
    entry_points: &[EntryPointId],
    started_by: Option<UserOrApiKey>,
    reuse: EvaluationStartReuse,
) -> Result<(EvaluationId, bool), DbErr> {
    let mut covered: BTreeSet<EntryPointId> = entry_points.iter().copied().collect();
    covered.extend(
        read_built_answer_entry_points(tx, source.id)
            .await?
            .into_values(),
    );
    if let Some(newest) = newest_sbom_evaluation(tx, source.id).await? {
        let recorded = read_evaluation_entry_point_ids(tx, newest.id).await?;
        if covered.is_subset(&recorded) && can_reuse_evaluation(tx, &newest, reuse).await? {
            return Ok((newest.id, false));
        }
        covered.extend(recorded);
    }

    let source_id = source.id;
    let now = gradient_types::now();
    let (started_by, started_by_api_key_id) = UserOrApiKey::split_into_ids(started_by);
    let evaluation = super::insert(
        tx,
        MEvaluation {
            id: EvaluationId::now_v7(),
            task: source.task,
            repository: source.repository,
            commit: source.commit,
            base_repository: source.base_repository,
            base_commit_hash: source.base_commit_hash,
            wildcard: source.wildcard,
            branch: source.branch,
            commit_was_branch_head: source.commit_was_branch_head,
            flake_source: source.flake_source,
            flake_generated: source.flake_generated,
            allows_project_credentials_and_privileged_actions: source
                .allows_project_credentials_and_privileged_actions,
            is_from_fork_pull_request: source.is_from_fork_pull_request,
            run_options: source.run_options.as_ref().map(RunOptions::unwatched_copy),
            status: EvaluationStatus::Queued,
            kind: EvaluationKind::Sbom,
            concurrent: true,
            excluded_from_task_status: true,
            previous: Some(source_id),
            started_by,
            started_by_api_key_id,
            created_at: now,
            updated_at: now,
            ..Default::default()
        },
    )
    .await?
    .id;
    copy_channel_pins(tx, source_id, evaluation).await?;
    copy_evaluation_input_overrides(tx, source_id, evaluation).await?;
    if !covered.is_empty() {
        let rows = covered.into_iter().map(|entry_point| {
            sbom_evaluation_entry_point::Model {
                evaluation,
                entry_point,
            }
            .into_active_model()
        });
        sbom_evaluation_entry_point::Entity::insert_many(rows)
            .exec(tx)
            .await?;
    }
    supersede_older_evaluations(tx, source_id, evaluation).await?;
    Ok((evaluation, true))
}

pub async fn finish_flake_evaluation(
    ctx: &DbContext,
    evaluation: &MEvaluation,
) -> Result<(), DbErr> {
    update_evaluation_status(ctx, evaluation.clone(), EvaluationStatus::Building)
        .await
        .map(|_| ())
}

pub async fn read_built_answer_entry_points<C: ConnectionTrait>(
    db: &C,
    source: EvaluationId,
) -> Result<HashMap<String, EntryPointId>, DbErr> {
    let rows = db
        .query_all_raw(SBOM_ENTRY_POINTS_BY_STORED_ANSWER_SQL.bind([source.into_inner().into()]))
        .await?;
    let mut named = Vec::with_capacity(rows.len());
    for row in rows {
        let derivation = DerivationId::new(row.try_get("", "derivation")?);
        let entry_point = EntryPointId::new(row.try_get("", "id")?);
        named.push((derivation, row.try_get::<String>("", "eval")?, entry_point));
    }
    let derivations: Vec<DerivationId> = named.iter().map(|(derivation, ..)| *derivation).collect();
    let statuses = evaluation_build_statuses(db, source, &derivations).await?;
    named.retain(|(derivation, ..)| {
        let status = statuses.get(derivation);
        status.is_some_and(|status| status.is_terminal_success())
    });
    Ok(named
        .into_iter()
        .map(|(_, name, entry_point)| (name, entry_point))
        .collect())
}

pub async fn read_evaluation_entry_point_ids<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<BTreeSet<EntryPointId>, DbErr> {
    let recorded = sbom_evaluation_entry_point::Entity::find()
        .filter(sbom_evaluation_entry_point::Column::Evaluation.eq(evaluation))
        .all(db)
        .await?;
    Ok(recorded.into_iter().map(|row| row.entry_point).collect())
}

pub async fn newest_sbom_evaluation<C: ConnectionTrait>(
    db: &C,
    source: EvaluationId,
) -> Result<Option<MEvaluation>, DbErr> {
    EEvaluation::find()
        .filter(CEvaluation::Previous.eq(source))
        .filter(CEvaluation::Kind.eq(EvaluationKind::Sbom))
        .order_by_desc(CEvaluation::CreatedAt)
        .order_by_desc(CEvaluation::Id)
        .lock(LockType::KeyShare)
        .one(db)
        .await
}

pub async fn newest_evaluations_by_source_without_row_lock<C: ConnectionTrait>(
    db: &C,
    sources: &[EvaluationId],
) -> Result<HashMap<EvaluationId, MEvaluation>, DbErr> {
    let evaluations = crate::fetch_in_chunks(sources, |chunk| async move {
        EEvaluation::find()
            .filter(CEvaluation::Previous.is_in(chunk))
            .filter(CEvaluation::Kind.eq(EvaluationKind::Sbom))
            .order_by_asc(CEvaluation::CreatedAt)
            .order_by_asc(CEvaluation::Id)
            .all(db)
            .await
    })
    .await?;
    Ok(evaluations
        .into_iter()
        .filter_map(|evaluation| Some((evaluation.previous?, evaluation)))
        .collect())
}

async fn can_reuse_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: &MEvaluation,
    reuse: EvaluationStartReuse,
) -> Result<bool, DbErr> {
    match evaluation.status {
        EvaluationStatus::Completed => Ok(reuse == EvaluationStartReuse::FinishedOrRunning
            && !any_missing_result(db, evaluation.id).await?),
        status => Ok(status.is_active()),
    }
}

async fn set_sbom_evaluation_on_releases<C: ConnectionTrait>(
    db: &C,
    source: EvaluationId,
    evaluation: EvaluationId,
) -> Result<u64, DbErr> {
    let changed = db
        .execute_raw(
            SET_SBOM_EVALUATION_ON_RELEASES
                .bind([source.into_inner().into(), evaluation.into_inner().into()]),
        )
        .await?;
    Ok(changed.rows_affected())
}

async fn supersede_older_evaluations<C: ConnectionTrait>(
    db: &C,
    source: EvaluationId,
    newer: EvaluationId,
) -> Result<(), DbErr> {
    let active_evaluations: Vec<EvaluationId> = EEvaluation::find()
        .select_only()
        .column(CEvaluation::Id)
        .filter(CEvaluation::Previous.eq(source))
        .filter(CEvaluation::Kind.eq(EvaluationKind::Sbom))
        .filter(CEvaluation::Status.is_in(EvaluationStatus::ACTIVE))
        .filter(CEvaluation::Id.ne(newer))
        .into_tuple()
        .all(db)
        .await?;
    for older in active_evaluations {
        change_evaluation_status(db, older, EvaluationStatus::ABORT, |update| {
            EvaluationAbortReasonWithUserIdAndReplacementId::superseded(Some(newer)).columns(
                update
                    .col_expr(CEvaluation::FinishedAt, Expr::value(gradient_types::now()))
                    .col_expr(
                        CEvaluation::WaitingReason,
                        Expr::value(None::<serde_json::Value>),
                    ),
            )
        })
        .await?;
    }
    Ok(())
}
