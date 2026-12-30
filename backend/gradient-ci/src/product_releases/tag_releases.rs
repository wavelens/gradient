/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_db::deliveries::events::record_pending;
use gradient_db::evaluations::release_ready::is_release_ready;
use gradient_db::evaluations::sbom::lock_builds_for_reading;
use gradient_db::lookup::by_id;
use gradient_db::product_releases::of_products;
use gradient_db::products::{load_task_products, lock_products_for_update};
use gradient_db::sbom::answer_releases::answer_source_release;
use gradient_db::sbom::publish::{
    newest_sbom_has_tag, queue_tagged_sbom_uploads, tag_published_sboms,
};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_types::events::Event;
use gradient_types::events::release::{CollectionFinished, StateChanged};
use gradient_types::*;
use gradient_wildcard::version_from_tag;
use sea_orm::prelude::{Expr, Uuid};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel,
    QueryFilter, TransactionTrait,
};

use super::release_builds::{
    ReleaseBuildUpdate, ReleasePackages, start_sbom_evaluation_for_releases,
};
use super::{
    build_collection_finished_event, copy_answers_to_new_release, published_sbom_release_ids,
    tag_matches_patterns,
};
use crate::context::CiContext;

/// Two servers can run this at the same time. The product lock stops the second one from creating the same release.
pub async fn create_product_releases_on_tag_match(
    ctx: &CiContext,
    evaluation: &MEvaluation,
    status: EvaluationStatus,
) -> Result<()> {
    let (Some(task), Some(tag)) = (evaluation.task, branch_key::tag_name(&evaluation.branch))
    else {
        return Ok(());
    };
    if !matches!(
        status,
        EvaluationStatus::Completed | EvaluationStatus::Failed
    ) {
        return Ok(());
    }
    let db = &ctx.db.worker_db;
    let matching: Vec<ProductId> = load_task_products(db, task)
        .await?
        .into_iter()
        .filter(|product| tag_matches_patterns(tag, &product.tag_patterns))
        .map(|product| product.id)
        .collect();
    if matching.is_empty() {
        return Ok(());
    }
    let Some(commit) = by_id::<ECommit, _>(db, evaluation.commit).await? else {
        return Ok(());
    };
    if !is_release_ready(evaluation, &commit.hash) {
        return Ok(());
    }

    let packages = ReleasePackages::of_evaluation(db, evaluation.id).await?;
    let tx = db.begin().await?;
    let products = lock_products_for_update(&tx, CProduct::Id.is_in(matching)).await?;
    let product_ids: Vec<ProductId> = products.iter().map(|product| product.id).collect();
    let existing = of_products(&tx, &product_ids).await?;
    let build = TagBuild {
        evaluation,
        commit_hash: &commit.hash,
        tag,
        packages: &packages,
    };
    let mut changed: Vec<MProductRelease> = Vec::new();
    let mut newly_tagged: Vec<ProductReleaseId> = Vec::new();
    let mut release_ids_for_tag: Vec<ProductReleaseId> = Vec::new();
    for product in &products {
        if !tag_matches_patterns(tag, &product.tag_patterns) {
            continue;
        }
        let of_product: Vec<MProductRelease> = existing
            .iter()
            .filter(|release| release.product == product.id)
            .cloned()
            .collect();
        let version = version_from_tag(tag, &product.tag_patterns);
        match find_release_for_tag(&of_product, tag, &version) {
            Some(release) => {
                release_ids_for_tag.push(release.id);
                let decision = build.decide_release_tag_move(&tx, release).await?;
                if decision.moves_to_build {
                    changed.push(release.clone());
                }
                if decision.new_tag {
                    newly_tagged.push(release.id);
                }
            }
            None => {
                let release = insert_tag_release(&tx, product, &of_product, tag, &version).await?;
                changed.push(release);
            }
        }
    }
    let mut to_lock = release_ids_for_tag.clone();
    to_lock.extend(changed.iter().map(|release| release.id));
    lock_builds_for_reading(&tx, &[evaluation.id], &to_lock).await?;
    EProductRelease::update_many()
        .col_expr(CProductRelease::GitTagName, Expr::value(tag))
        .filter(CProductRelease::Id.is_in(newly_tagged.iter().copied()))
        .exec(&tx)
        .await?;
    newly_tagged.extend(tag_published_sboms(&tx, &release_ids_for_tag, tag, &commit.hash).await?);
    let mut release_ids_to_upload: Vec<ProductReleaseId> = Vec::new();
    for release in newly_tagged {
        if newest_sbom_has_tag(&tx, release, tag).await? {
            release_ids_to_upload.push(release);
        }
    }
    let queued_uploads = match by_id::<ETask, _>(&tx, task).await? {
        Some(task) => queue_tagged_sbom_uploads(&tx, task.project, &release_ids_to_upload).await?,
        None => Vec::new(),
    };
    let publish_states = |releases: Vec<ProductReleaseId>| {
        let states = (releases.into_iter()).map(|release| StateChanged { release, task });
        states.for_each(|state| ctx.db.events.publish(state));
    };
    if changed.is_empty() {
        tx.commit().await?;
        publish_states(queued_uploads);
        return Ok(());
    }

    let updates: Vec<ReleaseBuildUpdate<'_>> = changed
        .iter()
        .map(|release| ReleaseBuildUpdate {
            release,
            packages: release.packages.clone(),
            entry_points: packages.built_entry_points(&release.packages),
        })
        .collect();
    start_sbom_evaluation_for_releases(&tx, evaluation.id, &updates, None).await?;
    let mut events: Vec<Event> = Vec::new();
    for update in &updates {
        if let Err(error) = &update.entry_points {
            let finished = CollectionFinished {
                failed: true,
                error: Some(error.clone()),
                ..Default::default()
            };
            let event = build_collection_finished_event(ctx, &tx, update.release, finished).await?;
            events.extend(event.map(Event::from));
        }
    }
    record_pending(&tx, &events).await?;
    tx.commit().await?;

    publish_states(changed.iter().map(|release| release.id).collect());
    publish_states(queued_uploads);
    events
        .into_iter()
        .for_each(|event| ctx.db.events.publish(event));
    Ok(())
}

fn find_release_for_tag<'a>(
    existing: &'a [MProductRelease],
    tag: &str,
    version: &str,
) -> Option<&'a MProductRelease> {
    let with_tag = |release: &&MProductRelease| release.git_tag_name.as_deref() == Some(tag);
    let with_version = |release: &&MProductRelease| release.version.as_deref() == Some(version);
    existing
        .iter()
        .find(with_tag)
        .or_else(|| existing.iter().find(with_version))
}

async fn insert_tag_release<C: ConnectionTrait>(
    tx: &C,
    product: &MProduct,
    existing: &[MProductRelease],
    tag: &str,
    version: &str,
) -> Result<MProductRelease, DbErr> {
    let release = MProductRelease {
        id: ProductReleaseId::now_v7(),
        product: product.id,
        version: Some(version.to_owned()),
        git_tag_name: Some(tag.to_owned()),
        packages: product.packages.clone(),
        serial: Uuid::now_v7(),
        created_at: now(),
        ..Default::default()
    };
    let release = release.into_active_model().insert(tx).await?;
    if let Some(source) = answer_source_release(existing, Some(version)) {
        copy_answers_to_new_release(tx, source, &release).await?;
    }
    Ok(release)
}

struct TagBuild<'a> {
    evaluation: &'a MEvaluation,
    commit_hash: &'a [u8],
    tag: &'a str,
    packages: &'a ReleasePackages,
}

struct ReleaseBuildDecision {
    moves_to_build: bool,
    new_tag: bool,
}

impl TagBuild<'_> {
    async fn decide_release_tag_move<C: ConnectionTrait>(
        &self,
        tx: &C,
        release: &MProductRelease,
    ) -> Result<ReleaseBuildDecision, DbErr> {
        let current = match release.evaluation {
            Some(evaluation) => by_id::<EEvaluation, _>(tx, evaluation).await?,
            None => None,
        };
        let current_commit = match &current {
            Some(current) => by_id::<ECommit, _>(tx, current.commit).await?,
            None => None,
        };
        let has_same_commit = current_commit.is_some_and(|commit| commit.hash == self.commit_hash);
        let belongs_to_tag = match release.git_tag_name.as_deref() {
            Some(tag) => tag == self.tag,
            None => has_same_commit,
        };
        let new_tag = belongs_to_tag && release.git_tag_name.is_none();
        let published = published_sbom_release_ids(tx, &[release.id]).await?;
        let is_built = self.packages.built_entry_points(&release.packages).is_ok();
        let was_not_built = release.failure == Some(ReleaseReadFailure::NotBuilt);
        let is_better_build = match current {
            None => true,
            Some(current) if current.id == self.evaluation.id => was_not_built && is_built,
            Some(current) => {
                let is_newer = (self.evaluation.created_at, self.evaluation.id)
                    > (current.created_at, current.id);
                is_newer && (is_built || was_not_built || !has_same_commit)
            }
        };
        Ok(ReleaseBuildDecision {
            moves_to_build: belongs_to_tag && is_better_build && !published.contains(&release.id),
            new_tag,
        })
    }
}
