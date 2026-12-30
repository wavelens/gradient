/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap};

use gradient_db::build_jobs::evaluation_build_statuses;
use gradient_db::deliveries::release_sbom::enqueue_finish_release_sbom;
use gradient_db::entry_points;
use gradient_db::evaluations::sbom::{
    EvaluationStartReuse, lock_builds_for_reading, start_sbom_evaluations_for_builds,
};
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::sea_query::LockType;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect,
};

pub struct ReleasePackages {
    built_entry_point_by_package: HashMap<String, Option<EntryPointId>>,
}

impl ReleasePackages {
    pub async fn of_evaluation<C: ConnectionTrait>(
        db: &C,
        evaluation: EvaluationId,
    ) -> Result<Self, DbErr> {
        let entry_points = entry_points::of_evaluation(db, evaluation).await?;
        let derivations: Vec<DerivationId> = entry_points
            .iter()
            .map(|entry_point| entry_point.derivation)
            .collect();
        let statuses = evaluation_build_statuses(db, evaluation, &derivations).await?;
        let built_entry_point_by_package = entry_points
            .into_iter()
            .map(|entry_point| {
                let is_built = statuses
                    .get(&entry_point.derivation)
                    .is_some_and(|status| status.is_terminal_success());
                (entry_point.eval, is_built.then_some(entry_point.id))
            })
            .collect();
        Ok(Self {
            built_entry_point_by_package,
        })
    }

    pub fn contains(&self, package: &str) -> bool {
        self.built_entry_point_by_package.contains_key(package)
    }

    pub fn built_entry_points(&self, packages: &[String]) -> Result<Vec<EntryPointId>, String> {
        let mut built = Vec::with_capacity(packages.len());
        let mut not_built = Vec::new();
        for package in packages {
            match self.built_entry_point_by_package.get(package) {
                Some(Some(entry_point)) => built.push(*entry_point),
                _ => not_built.push(shorten_attr_path_for_message(package)),
            }
        }
        match not_built.as_slice() {
            [] => Ok(built),
            [package] => Err(format!("{package} was not built")),
            packages => Err(format!("{} were not built", packages.join(", "))),
        }
    }
}

fn shorten_attr_path_for_message(attr_path: &str) -> &str {
    let Some(name) = attr_path.splitn(3, '.').nth(2) else {
        return attr_path;
    };
    match name
        .strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'))
    {
        Some(quoted) if !quoted.contains('"') => quoted,
        _ if name.contains('.') => attr_path,
        _ => name,
    }
}

pub(crate) struct ReleaseBuildUpdate<'a> {
    pub(crate) release: &'a MProductRelease,
    pub(crate) packages: Vec<String>,
    pub(crate) entry_points: Result<Vec<EntryPointId>, String>,
}

pub(crate) async fn start_sbom_evaluation_for_releases(
    tx: &DatabaseTransaction,
    build: EvaluationId,
    updates: &[ReleaseBuildUpdate<'_>],
    started_by: Option<UserOrApiKey>,
) -> Result<(), DbErr> {
    let covered: BTreeSet<EntryPointId> = updates
        .iter()
        .filter_map(|update| update.entry_points.as_ref().ok())
        .flatten()
        .copied()
        .collect();
    let releases: Vec<ProductReleaseId> = updates.iter().map(|update| update.release.id).collect();
    let build_is_deleted = || DbErr::RecordNotFound(format!("evaluation {build}"));
    let sbom_evaluation = if covered.is_empty() {
        let locked = lock_builds_for_reading(tx, &[build], &releases).await?;
        locked.get(&build).ok_or_else(build_is_deleted)?;
        None
    } else {
        let entry_points = BTreeMap::from([(build, covered.into_iter().collect())]);
        let reuse = EvaluationStartReuse::FinishedOrRunning;
        let started =
            start_sbom_evaluations_for_builds(tx, &entry_points, &releases, started_by, reuse)
                .await?;
        let start = started.get(&build).ok_or_else(build_is_deleted)?;
        Some(start.evaluation)
    };

    for update in updates {
        let error = update.entry_points.as_ref().err().cloned();
        let failure = error.as_ref().map(|_| ReleaseReadFailure::NotBuilt);
        let mut release = AProductRelease {
            id: Set(update.release.id),
            packages: Set(update.packages.clone()),
            error: Set(error),
            failure: Set(failure),
            ..Default::default()
        };
        if update.release.version.is_none() {
            release.next_release_build = Set(Some(build));
        } else {
            release.evaluation = Set(Some(build));
            release.sbom_evaluation = Set(sbom_evaluation.filter(|_| failure.is_none()));
            release.open_question_keys = Set(None);
            release.all_packages_known = Set(None);
            release.changed_since_published = Set(None);
            release.numbers_key = Set(None);
        }
        release.update(tx).await?;
    }
    if let Some(sbom_evaluation) = sbom_evaluation {
        enqueue_finish_release_sbom(tx, sbom_evaluation).await?;
    }
    Ok(())
}

pub(super) async fn lock_existing_evaluations(
    tx: &DatabaseTransaction,
    evaluations: &[EvaluationId],
) -> Result<Vec<EvaluationId>, DbErr> {
    EEvaluation::find()
        .select_only()
        .column(CEvaluation::Id)
        .filter(CEvaluation::Id.is_in(evaluations.iter().copied()))
        .order_by_asc(CEvaluation::Id)
        .lock(LockType::KeyShare)
        .into_tuple()
        .all(tx)
        .await
}
