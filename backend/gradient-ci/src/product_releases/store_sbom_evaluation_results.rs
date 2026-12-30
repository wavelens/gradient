/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::panic::AssertUnwindSafe;

use anyhow::{Result, anyhow};
use futures::FutureExt;
use gradient_db::deliveries::events::record_pending;
use gradient_db::deliveries::release_sbom::enqueue_finish_release_sbom;
use gradient_db::evaluations::newest_finished_build::load_branch_builds_for_release;
use gradient_db::evaluations::sbom::{
    evaluation_error_text, newest_sbom_evaluation, read_evaluation_entry_point_ids,
};
use gradient_db::evaluations::sbom_store_paths::project_cannot_read_any_store_paths;
use gradient_db::lookup::by_id;
use gradient_db::sbom::release_values::{
    StoredSbomValues, hash_release_dependencies, is_counted_with_rules_of,
    keep_counted_rule_versions, merge_release_sbom, open_questions_can_change,
};
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_types::events::Event;
use gradient_types::events::release::{CollectionFinished, StateChanged};
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::sea_query::LockType;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, TransactionTrait,
};
use tracing::{debug, warn};

use super::release_builds::{ReleasePackages, lock_existing_evaluations};
use super::release_commands::packages_not_built_in_build;
use super::{build_collection_finished_event, start_next_release};
use crate::context::CiContext;

pub(super) const FILES_NOT_READABLE_ERROR: &str = "This project cannot read the files of the build";
const MERGE_ERROR: &str = "An internal error stopped SBOM creation. Read the packages again. Administrators can check the server logs for details after another failure.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabaseErrorAction {
    ReturnError,
    StoreFailure,
}

struct MergedSbomEvaluation {
    build: EvaluationId,
    sbom_evaluation: EvaluationId,
    values: StoredSbomValues,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "The server was busy with other programs and couldn't read every lock file. The job can count the open questions of the release again later."
)]
pub struct LockReadersBusy;

enum SbomEvaluationResult {
    Read(StoredSbomValues),
    Failed(ReleaseReadFailure, String),
}

pub async fn apply_sbom_evaluation(
    ctx: &CiContext,
    evaluation: EvaluationId,
    on_database_error: DatabaseErrorAction,
) -> Result<()> {
    let db = &ctx.db.worker_db;
    let Some(evaluation) = by_id::<EEvaluation, _>(db, evaluation).await? else {
        return Ok(());
    };
    let (EvaluationKind::Sbom, Some(build), Some(task)) =
        (evaluation.kind, evaluation.previous, evaluation.task)
    else {
        return Ok(());
    };
    if !evaluation.status.is_terminal() {
        return Ok(());
    }
    let releases = load_releases_for_evaluation(db, &evaluation, build).await?;
    if releases.is_empty() {
        return Ok(());
    }

    let mut first_error = None;
    let mut busy_server_unread = false;
    for release in &releases {
        let store = finish_package_merge(ctx, &evaluation, build, release, &mut busy_server_unread);
        let stored = AssertUnwindSafe(store).catch_unwind().await;
        let stored = match stored.unwrap_or_else(|_| Err(anyhow!("a panic during the merge"))) {
            Err(error)
                if on_database_error == DatabaseErrorAction::StoreFailure
                    || !is_database_connection_error(&error) =>
            {
                warn!(error = format!("{error:#}"), release = %release.id, "Failed to create the SBOM of the release. The release shows the failure.");
                let failure = ReleaseReadFailure::ReadingError;
                let result = SbomEvaluationResult::Failed(failure, MERGE_ERROR.to_owned());
                store_result(ctx, &evaluation, build, release, result).await
            }
            stored => stored,
        };
        match stored {
            Ok(true) => ctx.db.events.publish(StateChanged {
                release: release.id,
                task,
            }),
            Ok(false) => {}
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    let next_releases: Vec<ProductId> = releases
        .iter()
        .filter(|release| release.version.is_none())
        .map(|release| release.product)
        .collect();
    if !next_releases.is_empty() {
        start_next_release(ctx, &next_releases).await?;
    }
    let error = first_error.or_else(|| busy_server_unread.then(|| LockReadersBusy.into()));
    error.map_or(Ok(()), Err)
}

fn is_database_connection_error(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<DbErr>(),
        Some(DbErr::ConnectionAcquire(_) | DbErr::Conn(_) | DbErr::Exec(_) | DbErr::Query(_))
    )
}

async fn finish_package_merge(
    ctx: &CiContext,
    evaluation: &MEvaluation,
    build: EvaluationId,
    release: &MProductRelease,
    busy_server_unread: &mut bool,
) -> Result<bool> {
    match load_failure(&ctx.db.worker_db, evaluation).await? {
        Some((failure, error)) => {
            let result = SbomEvaluationResult::Failed(failure, error);
            store_result(ctx, evaluation, build, release, result).await
        }
        None => merge_and_store_values(ctx, evaluation, build, release, busy_server_unread).await,
    }
}

async fn load_releases_for_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluation: &MEvaluation,
    build: EvaluationId,
) -> Result<Vec<MProductRelease>, DbErr> {
    let is_newest = newest_sbom_evaluation(db, build)
        .await?
        .is_some_and(|newest| newest.id == evaluation.id);
    let shows_its_values = Condition::all()
        .add(CProductRelease::SbomEvaluation.eq(evaluation.id))
        .add(CProductRelease::Evaluation.eq(build));
    let releases = EProductRelease::find()
        .filter(
            Condition::any()
                .add(shows_its_values)
                .add_option(is_newest.then(|| CProductRelease::NextReleaseBuild.eq(build))),
        )
        .order_by_asc(CProductRelease::Id)
        .all(db)
        .await?;
    Ok(releases
        .into_iter()
        .filter(|release| packages_not_built_in_build(release) != Some(build))
        .collect())
}

async fn load_failure<C: ConnectionTrait>(
    db: &C,
    evaluation: &MEvaluation,
) -> Result<Option<(ReleaseReadFailure, String)>, DbErr> {
    if project_cannot_read_any_store_paths(db, evaluation.id).await? {
        let error = FILES_NOT_READABLE_ERROR.to_owned();
        return Ok(Some((ReleaseReadFailure::FilesNotReadable, error)));
    }
    let error = evaluation_error_text(db, evaluation).await?;
    Ok(error.map(|error| (ReleaseReadFailure::ReadingError, error)))
}

async fn merge_and_store_values(
    ctx: &CiContext,
    evaluation: &MEvaluation,
    build: EvaluationId,
    release: &MProductRelease,
    busy_server_unread: &mut bool,
) -> Result<bool> {
    let db = &ctx.db.worker_db;
    let read = MProductRelease {
        evaluation: Some(build),
        sbom_evaluation: Some(evaluation.id),
        ..release.clone()
    };
    let has_values = release.next_release_build != Some(build)
        && release.failure.is_none()
        && release.open_question_keys.is_some();
    if has_values && release.numbers_key.is_some() {
        let hashes = hash_release_dependencies(db, std::slice::from_ref(&read)).await?;
        let hash = hashes.get(&release.id);
        if hash.is_some_and(|hash| is_counted_with_rules_of(release.numbers_key.as_deref(), hash)) {
            return Ok(false);
        }
    }
    match merge_release_sbom(db, &ctx.db.store_path_mapping, &read).await? {
        Some(values) => {
            *busy_server_unread |= values.busy_server_unread;
            let result = SbomEvaluationResult::Read(values);
            store_result(ctx, evaluation, build, release, result).await
        }
        None => Ok(false),
    }
}

async fn find_previous_complete_sbom_build(
    ctx: &CiContext,
    failed_build: EvaluationId,
    release: &MProductRelease,
) -> Result<Option<MergedSbomEvaluation>> {
    let db = &ctx.db.worker_db;
    let product = by_id::<EProduct, _>(db, release.product).await?;
    let Some((task, branch)) =
        product.and_then(|product| Some((product.task, product.next_release_branch?)))
    else {
        return Ok(None);
    };
    let builds = load_branch_builds_for_release(db, task, &branch).await?;
    let failed_at = builds.iter().position(|build| build.id == failed_build);
    for build in &builds[failed_at.map_or(0, |at| at + 1)..] {
        let Some(evaluation) = newest_sbom_evaluation(db, build.id).await? else {
            continue;
        };
        if evaluation.status != EvaluationStatus::Completed
            || load_failure(db, &evaluation).await?.is_some()
        {
            continue;
        }
        let built = ReleasePackages::of_evaluation(db, build.id).await?;
        let Ok(entry_points) = built.built_entry_points(&release.packages) else {
            continue;
        };
        let read = read_evaluation_entry_point_ids(db, evaluation.id).await?;
        if !entry_points.iter().all(|id| read.contains(id)) {
            continue;
        }
        let shown = MProductRelease {
            evaluation: Some(build.id),
            sbom_evaluation: Some(evaluation.id),
            ..release.clone()
        };
        let merge = merge_release_sbom(db, &ctx.db.store_path_mapping, &shown);
        match AssertUnwindSafe(merge).catch_unwind().await {
            Ok(Ok(Some(values))) => {
                return Ok(Some(MergedSbomEvaluation {
                    build: build.id,
                    sbom_evaluation: evaluation.id,
                    values,
                }));
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                let error = anyhow::Error::from(error);
                if is_database_connection_error(&error) {
                    return Err(error);
                }
                debug!(error = format!("{error:#}"), build = %build.id, "older build is not mergeable");
            }
            Err(_) => debug!(build = %build.id, "merge of an older build panicked"),
        }
    }
    Ok(None)
}

async fn store_result(
    ctx: &CiContext,
    evaluation: &MEvaluation,
    build: EvaluationId,
    release: &MProductRelease,
    result: SbomEvaluationResult,
) -> Result<bool> {
    let failed_build_empties_next_release = |release: &MProductRelease| {
        let shows_its_values =
            release.evaluation == Some(build) && release.sbom_evaluation == Some(evaluation.id);
        release.version.is_none() && (release.evaluation.is_none() || shows_its_values)
    };
    let has_failed = matches!(result, SbomEvaluationResult::Failed(..));
    let previous = if has_failed && failed_build_empties_next_release(release) {
        find_previous_complete_sbom_build(ctx, build, release).await?
    } else {
        None
    };
    let tx = ctx.db.worker_db.begin().await?;
    let mut ids = vec![build, evaluation.id];
    ids.extend(
        previous
            .iter()
            .flat_map(|previous| [previous.build, previous.sbom_evaluation]),
    );
    let locked = lock_existing_evaluations(&tx, &ids).await?;
    if !ids[..2].iter().all(|id| locked.contains(id)) {
        return Ok(false);
    }
    let previous = previous.filter(|_| locked.len() == ids.len());
    let current = EProductRelease::find_by_id(release.id)
        .lock(LockType::NoKeyUpdate)
        .one(&tx)
        .await?;
    let Some(current) = current else {
        return Ok(false);
    };
    let newest = newest_sbom_evaluation(&tx, build).await?;
    let waits_for_it = current.next_release_build == Some(build)
        && newest.is_some_and(|newest| newest.id == evaluation.id);
    let shows_its_values =
        current.evaluation == Some(build) && current.sbom_evaluation == Some(evaluation.id);
    if !(waits_for_it || shows_its_values)
        || packages_not_built_in_build(&current) == Some(build)
        || current.packages != release.packages
    {
        return Ok(false);
    }

    let mut change = AProductRelease {
        id: Set(current.id),
        ..Default::default()
    };
    let finished = match result {
        SbomEvaluationResult::Read(values) => {
            let can_change = open_questions_can_change(values.numbers_key.as_deref());
            let changed_since_published = match values.unread_lock_files_without_questions {
                true => current.changed_since_published,
                false => values.changed_since_published,
            };
            let is_known = current.open_question_keys.as_ref() == Some(&values.open_question_keys)
                && current.all_packages_known == Some(values.all_packages_known)
                && current.changed_since_published == changed_since_published
                && current.numbers_key == values.numbers_key;
            if can_change && is_known && !waits_for_it && current.failure.is_none() {
                return Ok(false);
            }
            let open_questions = values.open_question_keys.len();
            change.open_question_keys = Set(Some(values.open_question_keys));
            change.all_packages_known = Set(Some(values.all_packages_known));
            change.changed_since_published = Set(changed_since_published);
            change.numbers_key = Set(values
                .numbers_key
                .map(|key| keep_counted_rule_versions(key, current.numbers_key.as_deref())));
            if waits_for_it {
                change.evaluation = Set(Some(build));
                change.sbom_evaluation = Set(Some(evaluation.id));
                change.next_release_build = Set(None);
            }
            if waits_for_it || current.next_release_build.is_none() {
                change.failure = Set(None);
                change.error = Set(None);
            }
            let is_first = current.open_question_keys.is_none();
            is_first.then_some(CollectionFinished {
                open_questions: u32::try_from(open_questions).unwrap_or(u32::MAX),
                open_questions_can_change: can_change,
                all_packages_known: values.all_packages_known,
                ..Default::default()
            })
        }
        SbomEvaluationResult::Failed(failure, error) => {
            let reads_newer_build = !waits_for_it && current.next_release_build.is_some();
            let keeps_failure = current.failure.is_some() || reads_newer_build;
            let previous = previous.filter(|_| failed_build_empties_next_release(&current));
            if keeps_failure && previous.is_none() {
                return Ok(false);
            }
            if !keeps_failure {
                change.failure = Set(Some(failure));
                change.error = Set(Some(error.clone()));
            }
            if let Some(previous) = previous {
                enqueue_finish_release_sbom(&tx, previous.sbom_evaluation).await?;
                change.evaluation = Set(Some(previous.build));
                change.sbom_evaluation = Set(Some(previous.sbom_evaluation));
                change.open_question_keys = Set(Some(previous.values.open_question_keys));
                change.all_packages_known = Set(Some(previous.values.all_packages_known));
                change.changed_since_published = Set(previous.values.changed_since_published);
                change.numbers_key = Set(previous.values.numbers_key);
                change.next_release_build = Set(current.next_release_build.or(Some(build)));
            }
            Some(CollectionFinished {
                failed: true,
                error: Some(error),
                ..Default::default()
            })
        }
    };
    change.update(&tx).await?;
    let mut event: Option<Event> = None;
    if current.version.is_some()
        && let Some(finished) = finished
    {
        event = build_collection_finished_event(ctx, &tx, &current, finished)
            .await?
            .map(Event::from);
    }
    record_pending(&tx, event.as_slice()).await?;
    tx.commit().await?;
    if let Some(event) = event {
        ctx.db.events.publish(event);
    }
    Ok(true)
}
