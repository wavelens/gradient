/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;

use anyhow::Result;
use gradient_db::evaluations::newest_finished_build::{
    BranchBuildForRelease, load_branch_builds_for_release,
};
use gradient_db::evaluations::release_ready::is_release_ready;
use gradient_db::evaluations::sbom::newest_sbom_evaluation;
use gradient_db::lookup::by_id;
use gradient_db::product_releases::of_products;
use gradient_db::products::lock_products_for_update;
use gradient_db::sbom::answer_releases::answer_source_release;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_types::events::release::StateChanged;
use gradient_types::wildcard::Wildcard;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::prelude::Uuid;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
    IntoActiveModel, QueryFilter, TransactionTrait,
};

use super::copy_answers_to_new_release;
use super::release_builds::{
    ReleaseBuildUpdate, ReleasePackages, start_sbom_evaluation_for_releases,
};
use crate::context::CiContext;

pub async fn update_next_product_release_sbom(
    ctx: &CiContext,
    evaluation: &MEvaluation,
    status: EvaluationStatus,
) -> Result<()> {
    let (Some(task), Some(branch)) = (evaluation.task, branch_key::branch_name(&evaluation.branch))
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
    let products: Vec<ProductId> = EProduct::find()
        .filter(CProduct::Task.eq(task))
        .filter(CProduct::NextReleaseBranch.eq(branch))
        .all(db)
        .await?
        .into_iter()
        .map(|product| product.id)
        .collect();
    if products.is_empty() {
        return Ok(());
    }
    let commit = by_id::<ECommit, _>(db, evaluation.commit).await?;
    if commit.is_some_and(|commit| is_release_ready(evaluation, &commit.hash)) {
        start_next_release(ctx, &products).await?;
    }
    Ok(())
}

pub async fn start_next_release(ctx: &CiContext, products: &[ProductId]) -> Result<()> {
    let db = &ctx.db.worker_db;
    let products = EProduct::find()
        .filter(CProduct::Id.is_in(products.iter().copied()))
        .all(db)
        .await?;
    let mut products_by_build: BTreeMap<Option<EvaluationId>, Vec<ProductId>> = BTreeMap::new();
    for product in &products {
        if let Some(next) = NextRelease::load(db, product).await? {
            let build = next.build_to_read();
            products_by_build.entry(build).or_default().push(product.id);
        }
    }
    for (build, products) in products_by_build {
        start_next_release_build(ctx, build, &products).await?;
    }
    Ok(())
}

async fn start_next_release_build(
    ctx: &CiContext,
    build: Option<EvaluationId>,
    products: &[ProductId],
) -> Result<()> {
    let db = &ctx.db.worker_db;
    let packages = match build {
        Some(build) => Some(ReleasePackages::of_evaluation(db, build).await?),
        None => None,
    };
    let tx = db.begin().await?;
    let products =
        lock_products_for_update(&tx, CProduct::Id.is_in(products.iter().copied())).await?;
    let mut to_start: Vec<(&MProduct, MProductRelease)> = Vec::new();
    for product in &products {
        let Some(next) = NextRelease::load(&tx, product).await? else {
            continue;
        };
        if next.build_to_read() != build {
            continue;
        }
        let release = match &next.release {
            Some(release) => release.clone(),
            None => insert_next_release(&tx, product, &next.existing).await?,
        };
        let entry_points = packages
            .as_ref()
            .map(|packages| packages.built_entry_points(&product.packages));
        if let Some(entry_points) = entry_points
            && next.starts(&tx, build, entry_points.is_ok()).await?
        {
            to_start.push((product, release));
        }
    }
    let updates: Vec<ReleaseBuildUpdate<'_>> = to_start
        .iter()
        .zip(packages.iter().cycle())
        .map(|((product, release), packages)| ReleaseBuildUpdate {
            release,
            packages: product.packages.clone(),
            entry_points: packages.built_entry_points(&product.packages),
        })
        .collect();
    if let Some(build) = build.filter(|_| !updates.is_empty()) {
        start_sbom_evaluation_for_releases(&tx, build, &updates, None).await?;
    }
    tx.commit().await?;
    for (product, release) in &to_start {
        ctx.db.events.publish(StateChanged {
            release: release.id,
            task: product.task,
        });
    }
    Ok(())
}

pub(super) struct NextReleaseResult {
    pub(super) release: ProductReleaseId,
    pub(super) newest_build: Option<EvaluationId>,
}

pub(super) async fn sync_next_release(
    tx: &DatabaseTransaction,
    product: &MProduct,
) -> Result<Option<NextReleaseResult>, DbErr> {
    let existing = of_products(tx, &[product.id]).await?;
    let current = existing.iter().find(|release| release.version.is_none());
    let Some(branch) = &product.next_release_branch else {
        if let Some(release) = current {
            EProductRelease::delete_by_id(release.id).exec(tx).await?;
        }
        return Ok(current.map(|release| NextReleaseResult {
            release: release.id,
            newest_build: None,
        }));
    };
    let release = match current {
        Some(release) => {
            AProductRelease {
                id: Set(release.id),
                packages: Set(product.packages.clone()),
                next_release_build: Set(None),
                evaluation: Set(None),
                sbom_evaluation: Set(None),
                error: Set(None),
                failure: Set(None),
                open_question_keys: Set(None),
                all_packages_known: Set(None),
                changed_since_published: Set(None),
                numbers_key: Set(None),
                ..Default::default()
            }
            .update(tx)
            .await?
        }
        None => insert_next_release(tx, product, &existing).await?,
    };
    let builds = load_branch_builds_for_release(tx, product.task, branch).await?;
    Ok(Some(NextReleaseResult {
        release: release.id,
        newest_build: builds.first().map(|build| build.id),
    }))
}

async fn insert_next_release(
    tx: &DatabaseTransaction,
    product: &MProduct,
    existing: &[MProductRelease],
) -> Result<MProductRelease, DbErr> {
    let release = MProductRelease {
        id: ProductReleaseId::now_v7(),
        product: product.id,
        packages: product.packages.clone(),
        serial: Uuid::now_v7(),
        created_at: now(),
        ..Default::default()
    };
    let release = release.into_active_model().insert(tx).await?;
    if let Some(source) = answer_source_release(existing, None) {
        copy_answers_to_new_release(tx, source, &release).await?;
    }
    Ok(release)
}

struct NextRelease {
    release: Option<MProductRelease>,
    existing: Vec<MProductRelease>,
    current_build: Option<MEvaluation>,
    builds: Vec<BranchBuildForRelease>,
    packages: Vec<String>,
}

impl NextRelease {
    async fn load<C: ConnectionTrait>(db: &C, product: &MProduct) -> Result<Option<Self>, DbErr> {
        let Some(branch) = &product.next_release_branch else {
            return Ok(None);
        };
        let existing = of_products(db, &[product.id]).await?;
        let release = existing
            .iter()
            .find(|release| release.version.is_none())
            .cloned();
        let current_build = release
            .as_ref()
            .and_then(|release| release.next_release_build.or(release.evaluation));
        let current_build = match current_build {
            Some(build) => by_id::<EEvaluation, _>(db, build).await?,
            None => None,
        };
        Ok(Some(Self {
            release,
            existing,
            current_build,
            builds: load_branch_builds_for_release(db, product.task, branch).await?,
            packages: product.packages.clone(),
        }))
    }

    fn build_to_read(&self) -> Option<EvaluationId> {
        let current = self
            .current_build
            .as_ref()
            .map(|build| (build.id, build.created_at));
        pick_build_to_read(&self.builds, &self.packages, current)
    }

    async fn starts<C: ConnectionTrait>(
        &self,
        db: &C,
        build: Option<EvaluationId>,
        is_built: bool,
    ) -> Result<bool, DbErr> {
        let Some(release) = &self.release else {
            return Ok(true);
        };
        if release.next_release_build.is_some() && release.next_release_build == build {
            let was_not_built = release.failure == Some(ReleaseReadFailure::NotBuilt);
            return Ok(was_not_built && is_built);
        }
        if release.next_release_build.is_none() && release.evaluation == build {
            return Ok(false);
        }
        match release.next_release_build {
            Some(waiting) if release.failure.is_none() => {
                let reading = newest_sbom_evaluation(db, waiting).await?;
                Ok(reading.is_none_or(|reading| reading.status.is_terminal()))
            }
            _ => Ok(true),
        }
    }
}

fn pick_build_to_read(
    builds: &[BranchBuildForRelease],
    packages: &[String],
    current: Option<(EvaluationId, chrono::NaiveDateTime)>,
) -> Option<EvaluationId> {
    let covers_all_packages = |build: &BranchBuildForRelease| {
        build.wildcard.parse::<Wildcard>().map_or(true, |wildcard| {
            packages.iter().all(|package| wildcard.matches(package))
        })
    };
    let picked = builds.iter().position(covers_all_packages).unwrap_or(0);
    let build = builds.get(picked);
    let Some((current, current_created_at)) = current else {
        return build.map(|build| build.id);
    };
    let current_is_newer = match builds.iter().position(|build| build.id == current) {
        Some(at) => at < picked,
        None => build.is_none_or(|build| build.created_at < current_created_at),
    };
    if current_is_newer {
        return Some(current);
    }
    build.map(|build| build.id)
}
