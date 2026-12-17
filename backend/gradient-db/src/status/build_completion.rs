/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::effects::{TransitionChange, emit_transition_effects};
use super::eval_finalize::finalize_evals_for_derivations;
use super::logging::{PhaseSubjectKind, record_phase_events};
use crate::DbContext;
use crate::graph::can_start::{became_fetchable, lock_shared_builds};
use crate::graph::predicates::sql_condition_for_needed_output_without_cached_path;
use crate::sql::StatusWrite;
use crate::sql::status::{attempt_outcome, build};
use chrono::NaiveDateTime;
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::AttemptOutcome;
use gradient_entity::derivation::Model as MDerivation;
use gradient_entity::ids::{DerivationBuildId, DerivationId};
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, FromQueryResult, Value};
use std::collections::HashMap;
use uuid::Uuid;

fn building_to_finished_update_sql(to: BuildStatus) -> String {
    format!(
        "UPDATE derivation_build db SET status = {to}, updated_at = $2 \
         WHERE db.derivation = ANY($1::uuid[]) AND db.status = {building} \
           AND {substituted_negation_prefix}db.substituted \
           AND ($3 OR EXISTS (SELECT 1 FROM build_attempt a \
                              WHERE a.derivation_build = db.id AND a.outcome = {running} \
                                AND a.outputs_reported_at IS NOT NULL)) \
           AND NOT EXISTS (SELECT 1 FROM derivation_output o \
                           WHERE o.derivation = db.derivation AND {needed_without_cached_path}) \
         RETURNING db.id, db.derivation, db.cache_available",
        to = build(to),
        building = build(BuildStatus::Building),
        substituted_negation_prefix = if to == BuildStatus::Substituted {
            ""
        } else {
            "NOT "
        },
        running = attempt_outcome(AttemptOutcome::Running),
        needed_without_cached_path = sql_condition_for_needed_output_without_cached_path("o", "db"),
    )
}

fn close_finished_build_attempts_sql() -> String {
    format!(
        "UPDATE build_attempt a \
         SET outcome = CASE WHEN db.status = {substituted} THEN {attempt_substituted} ELSE {built} END, \
             build_finished_at = coalesce(a.build_finished_at, $2) \
         FROM derivation_build db \
         WHERE db.id = ANY($1::uuid[]) AND a.derivation_build = db.id \
           AND a.outcome NOT IN ({built}, {attempt_substituted}) \
           AND a.id = (SELECT l.id FROM build_attempt l WHERE l.derivation_build = db.id \
                       ORDER BY l.created_at DESC LIMIT 1)",
        substituted = build(BuildStatus::Substituted),
        attempt_substituted = attempt_outcome(AttemptOutcome::Substituted),
        built = attempt_outcome(AttemptOutcome::Built),
    )
}

crate::sql_fn! {
    COMPLETE_UNSUBSTITUTED_BUILDS = || building_to_finished_update_sql(BuildStatus::Completed),
        params = [DerivationIds(64), Now, Bool(false)],
        status_write = StatusWrite::build(BuildStatus::Completed.report());

    UPDATE_SUBSTITUTED_SHARED_BUILDS = || building_to_finished_update_sql(BuildStatus::Substituted),
        params = [DerivationIds(64), Now, Bool(false)],
        status_write = StatusWrite::build(BuildStatus::Substituted.report());

    COMPLETE_BUILDS_FINISH_ATTEMPTS = close_finished_build_attempts_sql,
        params = [SharedBuildIds(64), Now];

    BUILDING_DERIVATIONS_FOR_OUTPUT_PATH_HASHES = || format!(
        "SELECT DISTINCT o.hash, o.derivation FROM derivation_output o \
         JOIN derivation_build db ON db.derivation = o.derivation \
         WHERE o.hash = ANY($1::text[]) AND db.status = {building}",
        building = build(BuildStatus::Building),
    ),
        params = [CachedPathHashes(64)];

    FIND_NEEDED_OUTPUT_PATHS_MISSING_FROM_STORE_BY_BUILD = || format!(
        "SELECT db.id AS derivation_build, \
                coalesce('/nix/store/' || o.hash || '-' || o.package, o.name) AS store_path \
         FROM derivation_output o JOIN derivation_build db ON db.derivation = o.derivation \
         WHERE db.id = ANY($1::uuid[]) AND {needed_without_cached_path} \
         ORDER BY 1, 2",
        needed_without_cached_path = sql_condition_for_needed_output_without_cached_path("o", "db"),
    ),
        params = [SharedBuildIds(64)];
}

crate::sql! {
    COMPLETE_BUILDS_SUBSTITUTE_LOGS = "SELECT db.id AS shared_build, d.* \
         FROM derivation d JOIN derivation_build db ON db.derivation = d.id \
         WHERE d.id = ANY($1::uuid[])",
        params = [DerivationIds(64)];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionCheckBuildSet {
    BuildsWithReportedOutputs,
    JobReportedCompletion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubstituteLog {
    pub shared_build: DerivationBuildId,
    pub derivation: DerivationId,
    pub drv_path: String,
}

#[derive(Debug, Default)]
pub struct CompletedDerivationsStatusChangesAndSubstituteLogs {
    pub completed: Vec<DerivationId>,
    pub changes: Vec<TransitionChange>,
    pub substitute_logs: Vec<SubstituteLog>,
}

struct CompletedSharedBuild {
    id: DerivationBuildId,
    derivation: DerivationId,
    status: BuildStatus,
    cache_available: bool,
}

pub async fn complete_builds(
    ctx: &DbContext,
    txn: &DatabaseTransaction,
    derivations: &[DerivationId],
    set: CompletionCheckBuildSet,
) -> Result<CompletedDerivationsStatusChangesAndSubstituteLogs, DbErr> {
    if derivations.is_empty() {
        return Ok(Default::default());
    }

    let now = gradient_types::now();
    let _shared_build_lock = lock_shared_builds(txn, derivations).await?;
    let moved_shared_builds = finish_builds(txn, derivations, set, now).await?;
    if moved_shared_builds.is_empty() {
        return Ok(Default::default());
    }

    close_finished_build_attempts(txn, &moved_shared_builds, now).await?;
    let completed: Vec<DerivationId> = moved_shared_builds.iter().map(|b| b.derivation).collect();
    let mut changes: Vec<TransitionChange> = moved_shared_builds
        .iter()
        .map(|b| TransitionChange {
            derivation: b.derivation,
            from: BuildStatus::Building,
            to: b.status,
        })
        .collect();
    changes.extend(mark_fetchable_and_unblock_parents(ctx, txn, &completed).await?);
    emit_transition_effects(ctx, &changes).await?;
    write_shared_build_status_events(txn, &moved_shared_builds, now).await?;
    finalize_evals_for_derivations(ctx, &completed).await?;
    let substitute_logs = load_substitute_logs(txn, &moved_shared_builds).await?;

    Ok(CompletedDerivationsStatusChangesAndSubstituteLogs {
        completed,
        changes,
        substitute_logs,
    })
}

async fn finish_builds(
    txn: &DatabaseTransaction,
    derivations: &[DerivationId],
    set: CompletionCheckBuildSet,
    now: NaiveDateTime,
) -> Result<Vec<CompletedSharedBuild>, DbErr> {
    let is_job_reported_completion = set == CompletionCheckBuildSet::JobReportedCompletion;
    let mut moved_shared_builds = Vec::new();
    for (statement, status) in [
        (&COMPLETE_UNSUBSTITUTED_BUILDS, BuildStatus::Completed),
        (&UPDATE_SUBSTITUTED_SHARED_BUILDS, BuildStatus::Substituted),
    ] {
        let rows = txn
            .query_all_raw(statement.bind([
                uuid_array_value(derivations.iter().map(|d| d.into_inner())),
                now.into(),
                is_job_reported_completion.into(),
            ]))
            .await?;
        for row in rows {
            moved_shared_builds.push(CompletedSharedBuild {
                id: DerivationBuildId::new(row.try_get::<Uuid>("", "id")?),
                derivation: DerivationId::new(row.try_get::<Uuid>("", "derivation")?),
                status,
                cache_available: row.try_get::<bool>("", "cache_available")?,
            });
        }
    }

    Ok(moved_shared_builds)
}

async fn close_finished_build_attempts(
    txn: &DatabaseTransaction,
    moved_shared_builds: &[CompletedSharedBuild],
    now: NaiveDateTime,
) -> Result<(), DbErr> {
    txn.execute_raw(COMPLETE_BUILDS_FINISH_ATTEMPTS.bind([
        uuid_array_value(moved_shared_builds.iter().map(|b| b.id.into_inner())),
        now.into(),
    ]))
    .await?;

    Ok(())
}

async fn mark_fetchable_and_unblock_parents(
    ctx: &DbContext,
    txn: &DatabaseTransaction,
    completed: &[DerivationId],
) -> Result<Vec<TransitionChange>, DbErr> {
    let lock = lock_shared_builds(txn, completed).await?;
    let fetchable = became_fetchable(&lock).await?;
    ctx.request_parent_build_checks_for_dependency_derivations_with_fetchable_outputs(
        fetchable.marked,
        fetchable.parents_still_blocked,
    );

    Ok(fetchable.changes)
}

async fn write_shared_build_status_events(
    txn: &DatabaseTransaction,
    moved_shared_builds: &[CompletedSharedBuild],
    now: NaiveDateTime,
) -> Result<(), DbErr> {
    for status in BuildStatus::TERMINAL_SUCCESS {
        let ids: Vec<Uuid> = moved_shared_builds
            .iter()
            .filter(|b| b.status == status)
            .map(|b| b.id.into_inner())
            .collect();
        if !ids.is_empty() {
            record_phase_events(
                txn,
                PhaseSubjectKind::Build,
                &ids,
                i16::from(status),
                None,
                now,
            )
            .await?;
        }
    }

    Ok(())
}

async fn load_substitute_logs(
    txn: &DatabaseTransaction,
    moved_shared_builds: &[CompletedSharedBuild],
) -> Result<Vec<SubstituteLog>, DbErr> {
    let upstream_cached_derivation_ids: Vec<Uuid> = moved_shared_builds
        .iter()
        .filter(|b| b.cache_available)
        .map(|b| b.derivation.into_inner())
        .collect();
    if upstream_cached_derivation_ids.is_empty() {
        return Ok(Vec::new());
    }

    txn.query_all_raw(COMPLETE_BUILDS_SUBSTITUTE_LOGS.bind([upstream_cached_derivation_ids.into()]))
        .await?
        .iter()
        .map(|row| {
            let derivation = MDerivation::from_query_result(row, "")?;
            Ok(SubstituteLog {
                shared_build: DerivationBuildId::new(row.try_get::<Uuid>("", "shared_build")?),
                derivation: derivation.id,
                drv_path: derivation.drv_path(),
            })
        })
        .collect()
}

pub async fn building_derivations_for_output_path_hashes(
    db: &impl ConnectionTrait,
    hashes: &[String],
) -> Result<Vec<(String, DerivationId)>, DbErr> {
    if hashes.is_empty() {
        return Ok(Vec::new());
    }

    db.query_all_raw(BUILDING_DERIVATIONS_FOR_OUTPUT_PATH_HASHES.bind([hashes.to_vec().into()]))
        .await?
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<String>("", "hash")?,
                DerivationId::new(row.try_get::<Uuid>("", "derivation")?),
            ))
        })
        .collect()
}

pub async fn find_needed_output_paths_missing_from_store_by_build(
    db: &impl ConnectionTrait,
    builds: &[DerivationBuildId],
) -> Result<HashMap<DerivationBuildId, Vec<String>>, DbErr> {
    let mut missing_output_paths: HashMap<DerivationBuildId, Vec<String>> = HashMap::new();
    if builds.is_empty() {
        return Ok(missing_output_paths);
    }

    let rows = db
        .query_all_raw(
            FIND_NEEDED_OUTPUT_PATHS_MISSING_FROM_STORE_BY_BUILD
                .bind([uuid_array_value(builds.iter().map(|b| b.into_inner()))]),
        )
        .await?;
    for row in rows {
        missing_output_paths
            .entry(DerivationBuildId::new(
                row.try_get::<Uuid>("", "derivation_build")?,
            ))
            .or_default()
            .push(row.try_get::<String>("", "store_path")?);
    }

    Ok(missing_output_paths)
}

fn uuid_array_value(ids: impl Iterator<Item = Uuid>) -> Value {
    ids.collect::<Vec<Uuid>>().into()
}

#[cfg(test)]
mod tests {
    use super::CompletionCheckBuildSet::{BuildsWithReportedOutputs, JobReportedCompletion};
    use super::*;
    use crate::test_ctx::in_one_transaction;
    use gradient_entity::build::BuildStatus;
    use gradient_entity::build_attempt::{self, AttemptOutcome};
    use gradient_entity::derivation_build;
    use gradient_entity::evaluation::EvaluationStatus;
    use gradient_entity::ids::{DerivationId, EvaluationId};
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::{Shape, shape};

    const PARENT: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-parent.drv";
    const DEP: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-dep.drv";
    const DEP_OUT: &str = "cccccccccccccccccccccccccccccccc";
    const OTHER: &str = "/nix/store/dddddddddddddddddddddddddddddddd-other.drv";
    const OTHER_OUT: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

    async fn complete(
        db: &TestDatabase,
        derivations: &[DerivationId],
        set: CompletionCheckBuildSet,
    ) -> CompletedDerivationsStatusChangesAndSubstituteLogs {
        in_one_transaction(&db.connection(), async |ctx, txn| {
            complete_builds(ctx, txn, derivations, set)
                .await
                .expect("Run the completion check.")
        })
        .await
    }

    async fn sb(db: &TestDatabase, path: &str) -> derivation_build::Model {
        db.shared_build(path).await
    }

    async fn status(db: &TestDatabase, path: &str) -> BuildStatus {
        sb(db, path).await.status
    }

    async fn latest_attempt(db: &TestDatabase, path: &str) -> build_attempt::Model {
        crate::scheduling::build_attempt::latest_attempt(&db.connection(), sb(db, path).await.id)
            .await
            .expect("Read the latest attempt.")
            .expect("The build has an attempt.")
    }

    fn building_dep(fixture: Shape) -> Shape {
        fixture
            .derivation(DEP)
            .inputs_recorded()
            .job()
            .output(DEP_OUT)
            .shared_build_option(|b| b.wanted = true)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
    }

    async fn report_outputs(db: &TestDatabase) {
        db.execute("UPDATE build_attempt SET outputs_reported_at = now() AT TIME ZONE 'UTC'")
            .await;
    }

    #[tokio::test]
    async fn a_building_build_with_reported_and_stored_outputs_completes_and_promotes_its_parent() {
        let fixture = shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(PARENT)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .shared_build_option(|b| {
                b.wanted = true;
                b.blocking_deps = 1;
            })
            .depends_on(DEP);
        let db = building_dep(fixture)
            .cached_output(DEP)
            .into_database()
            .await;
        report_outputs(&db).await;
        let dep = db.id_of(DEP).await;

        let done = complete(&db, &[dep], BuildsWithReportedOutputs).await;

        assert_eq!(done.completed, vec![dep]);
        assert_eq!(status(&db, DEP).await, BuildStatus::Completed);
        assert!(sb(&db, DEP).await.fetchable);
        let parent = sb(&db, PARENT).await;
        assert_eq!(
            (parent.blocking_deps, parent.status),
            (0, BuildStatus::Queued)
        );
        let attempt = latest_attempt(&db, DEP).await;
        assert_eq!(attempt.outcome, AttemptOutcome::Built);
        assert!(attempt.build_finished_at.is_some());
        assert!(done.substitute_logs.is_empty());
        db.finish().await;
    }

    #[tokio::test]
    async fn outputs_not_reported_keep_the_build_building_unless_the_job_reported_completion() {
        let fixture = shape().evaluation(EvaluationId::now_v7());
        let db = building_dep(fixture)
            .cached_output(DEP)
            .into_database()
            .await;
        let dep = db.id_of(DEP).await;

        let unreported = complete(&db, &[dep], BuildsWithReportedOutputs).await;
        let still_building = status(&db, DEP).await;
        let reported_by_job = complete(&db, &[dep], JobReportedCompletion).await;

        assert!(unreported.completed.is_empty());
        assert_eq!(still_building, BuildStatus::Building);
        assert_eq!(reported_by_job.completed, vec![dep]);
        assert_eq!(status(&db, DEP).await, BuildStatus::Completed);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_needed_output_without_a_stored_copy_keeps_the_build_building() {
        let fixture = shape().evaluation(EvaluationId::now_v7());
        let db = building_dep(fixture).into_database().await;
        report_outputs(&db).await;
        let dep = db.id_of(DEP).await;

        let with_reported_outputs = complete(&db, &[dep], BuildsWithReportedOutputs).await;
        let with_job_completion = complete(&db, &[dep], JobReportedCompletion).await;

        assert!(with_reported_outputs.completed.is_empty());
        assert!(with_job_completion.completed.is_empty());
        assert_eq!(status(&db, DEP).await, BuildStatus::Building);
        assert_eq!(
            latest_attempt(&db, DEP).await.outcome,
            AttemptOutcome::Running
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_substituted_cached_build_completes_as_substituted_and_returns_its_substitute_log() {
        let fixture = shape().evaluation(EvaluationId::now_v7());
        let db = building_dep(fixture)
            .cache_available()
            .shared_build_option(|b| b.substituted = true)
            .cached_output(DEP)
            .into_database()
            .await;
        report_outputs(&db).await;
        let dep = db.id_of(DEP).await;

        let done = complete(&db, &[dep], BuildsWithReportedOutputs).await;

        assert_eq!(done.completed, vec![dep]);
        assert_eq!(status(&db, DEP).await, BuildStatus::Substituted);
        assert_eq!(
            latest_attempt(&db, DEP).await.outcome,
            AttemptOutcome::Substituted
        );
        assert_eq!(
            done.substitute_logs,
            vec![SubstituteLog {
                shared_build: sb(&db, DEP).await.id,
                derivation: dep,
                drv_path: db.derivation(DEP).await.drv_path(),
            }]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn the_last_build_of_an_evaluation_finishes_the_evaluation() {
        let evaluation = EvaluationId::now_v7();
        let fixture = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building);
        let db = building_dep(fixture)
            .entry_point("dep")
            .cached_output(DEP)
            .into_database()
            .await;
        let dep = db.id_of(DEP).await;

        complete(&db, &[dep], JobReportedCompletion).await;

        let finished = db
            .find::<gradient_entity::evaluation::Entity>(evaluation)
            .await
            .expect("The evaluation exists.");
        assert_eq!(finished.status, EvaluationStatus::Completed);
        db.finish().await;
    }

    #[tokio::test]
    async fn only_building_derivations_are_found_for_path_hashes() {
        let fixture = shape().evaluation(EvaluationId::now_v7());
        let db = building_dep(fixture)
            .derivation(OTHER)
            .output(OTHER_OUT)
            .build_status(BuildStatus::Completed)
            .into_database()
            .await;

        let building = building_derivations_for_output_path_hashes(
            &db.connection(),
            &[DEP_OUT.to_owned(), OTHER_OUT.to_owned()],
        )
        .await
        .expect("Run the lookup.");

        assert_eq!(building, vec![(DEP_OUT.to_owned(), db.id_of(DEP).await)]);
        db.finish().await;
    }
}
