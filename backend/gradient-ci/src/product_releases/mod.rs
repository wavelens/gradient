/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod first_product_branch;
mod move_task_to_project;
mod next_release;
mod release_builds;
mod release_commands;
mod store_sbom_evaluation_results;
mod tag_releases;
#[cfg(test)]
mod tests;
mod upload_release_sbom;

use std::collections::{BTreeSet, HashMap, HashSet};

use gradient_db::chunked::insert_in_chunks;
use gradient_db::deliveries::release_sbom::enqueue_recount_open_questions;
use gradient_db::lookup::by_id;
use gradient_types::events::release::CollectionFinished;
use gradient_types::triggers::TriggerConfig;
use gradient_types::wildcard::glob_matches;
use gradient_types::*;
use sea_orm::prelude::Expr;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder,
    QuerySelect,
};

use crate::context::CiContext;

pub use self::first_product_branch::initial_branch;
pub use self::move_task_to_project::{
    EditProductsPermissions, MoveTaskError, MovedTaskWithCopiedSbom,
    move_with_sbom_answers_and_settings,
};
pub use self::next_release::{start_next_release, update_next_product_release_sbom};
pub use self::release_builds::ReleasePackages;
pub use self::release_commands::{
    CreatedRelease, RefusedChangeError, check_product_values, create_product_release,
    delete_product_unless_published_sbom, delete_product_with_releases,
    delete_release_unless_next_or_published_sbom, edit_release, publish_state,
    reread_project_release_store_paths_without_sbom, reread_release_packages, save_task_product,
    set_release_hidden_reason, update_product_and_reset_latest_release,
};
pub use self::store_sbom_evaluation_results::{
    DatabaseErrorAction, LockReadersBusy, apply_sbom_evaluation,
};
pub use self::tag_releases::create_product_releases_on_tag_match;
pub use self::upload_release_sbom::{
    UploadTemporaryErrorAction, queue_sbom_upload_after_release_created, upload_release_sbom,
};

const ROWS_PER_INSERT: usize = 1000;

pub fn tag_matches_patterns(tag: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| !pattern.starts_with('!')) && glob_matches(patterns, tag)
}

pub fn any_trigger_builds_all_tag_patterns(
    tag_patterns: &[String],
    triggers: &[TriggerConfig],
) -> bool {
    tag_patterns
        .iter()
        .filter(|pattern| !pattern.starts_with('!'))
        .map(|pattern| pattern.replace('*', "0"))
        .all(|tag| {
            triggers.iter().any(|trigger| {
                matches!(trigger, TriggerConfig::ReporterPush { tags, .. } if glob_matches(tags, &tag))
            })
        })
}

pub fn uses_default_branch(trigger: &TriggerConfig) -> bool {
    matches!(
        trigger,
        TriggerConfig::Polling { branch: None, .. }
            | TriggerConfig::Time { branch: None, .. }
            | TriggerConfig::PostRequest { branch: None, .. }
    )
}

pub fn any_trigger_builds_branch(
    branch: &str,
    triggers: &[TriggerConfig],
    default_branch: Option<&str>,
) -> bool {
    triggers.iter().any(|trigger| match trigger {
        TriggerConfig::ReporterPush {
            branches,
            releases_only,
            ..
        } => !releases_only && glob_matches(branches, branch),
        TriggerConfig::Polling { branch: polled, .. }
        | TriggerConfig::Time { branch: polled, .. }
        | TriggerConfig::PostRequest { branch: polled, .. } => {
            let built = polled.as_deref().or(default_branch);
            built.is_none_or(|built| built == branch)
        }
        _ => false,
    })
}

pub async fn published_sbom_release_ids<C: ConnectionTrait>(
    db: &C,
    releases: &[ProductReleaseId],
) -> Result<HashSet<ProductReleaseId>, DbErr> {
    let ids: Vec<ProductReleaseId> = EReleasedSbom::find()
        .select_only()
        .column(CReleasedSbom::Release)
        .filter(CReleasedSbom::Release.is_in(releases.iter().copied()))
        .into_tuple()
        .all(db)
        .await?;
    Ok(ids.into_iter().collect())
}

pub async fn queue_release_open_question_recount<C: ConnectionTrait>(
    db: &C,
    releases: &[MProductRelease],
) -> Result<(), DbErr> {
    let sbom_evaluations: BTreeSet<EvaluationId> = releases
        .iter()
        .filter_map(|release| release.sbom_evaluation)
        .collect();
    enqueue_recount_open_questions(db, sbom_evaluations).await
}

pub async fn requeue_question_count_after_reader_timeout<C: ConnectionTrait>(
    db: &C,
    release: &MProductRelease,
) -> Result<(), DbErr> {
    let no_hash: Option<String> = None;
    let cleared = EProductRelease::update_many()
        .col_expr(CProductRelease::NumbersKey, Expr::value(no_hash))
        .filter(CProductRelease::Id.eq(release.id))
        .filter(CProductRelease::NumbersKey.eq(release.numbers_key.clone()))
        .exec(db)
        .await?;
    if cleared.rows_affected == 0 {
        return Ok(());
    }
    queue_release_open_question_recount(db, std::slice::from_ref(release)).await
}

pub async fn copy_answers_to_new_release<C: ConnectionTrait>(
    db: &C,
    from: &MProductRelease,
    to: &MProductRelease,
) -> Result<(), DbErr> {
    let answers = EPackageFieldOverride::find()
        .filter(CPackageFieldOverride::Release.eq(from.id))
        .filter(CPackageFieldOverride::UndoneAt.is_null())
        .order_by_asc(CPackageFieldOverride::Id)
        .all(db)
        .await?;
    let not_undone: HashSet<PackageFieldOverrideId> =
        answers.iter().map(|answer| answer.id).collect();
    let mut groups = HashMap::new();
    let copies: Vec<APackageFieldOverride> = answers
        .iter()
        .filter(|answer| {
            answer
                .replaced_by
                .is_none_or(|newer| !not_undone.contains(&newer))
        })
        .map(|answer| {
            MPackageFieldOverride {
                id: PackageFieldOverrideId::now_v7(),
                release: Some(to.id),
                answer_group_id: *groups
                    .entry(answer.answer_group_id)
                    .or_insert_with(sea_orm::prelude::Uuid::now_v7),
                replaced_by: None,
                ..answer.clone()
            }
            .into_active_model()
        })
        .collect();
    insert_in_chunks(db, copies, ROWS_PER_INSERT, None).await
}

pub(crate) async fn build_collection_finished_event<C: ConnectionTrait>(
    ctx: &CiContext,
    db: &C,
    release: &MProductRelease,
    finished: CollectionFinished,
) -> Result<Option<CollectionFinished>, DbErr> {
    let Some(product) = by_id::<EProduct, _>(db, release.product).await? else {
        return Ok(None);
    };
    let Some(task) = by_id::<ETask, _>(db, product.task).await? else {
        return Ok(None);
    };
    let Some(project) = by_id::<EProject, _>(db, task.project).await? else {
        return Ok(None);
    };
    Ok(Some(CollectionFinished {
        release: release.id,
        product: product.id,
        version: release.version.clone(),
        project: project.id,
        task: task.id,
        link: frontend_page_urls::release_page_url(
            &ctx.db.config.server.frontend_url,
            &project.name,
            &task.name,
            product.id,
            release.id,
        ),
        ..finished
    }))
}
