/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_types::DerivationBuildId;
use gradient_types::ids::DispatchedJobId;
use sea_orm::{ConnectionTrait, DbErr, Value};

use crate::scheduling::assignment_record::{build_job_key_sql, no_open_assignment_predicate};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LostBuildCompletion {
    pub shared_build: DerivationBuildId,
    pub closed_dispatch: DispatchedJobId,
    pub outcome: DispatchedJobOutcome,
}

/// Worker reports close the dispatch row before the graph transition can write to the build. A
/// failed transition can leave the build in Building with no open state left. Members of a running
/// cluster attempt stay Building on purpose for the whole attempt. The grace period can stop a
/// second drive of transitions that are still in progress.
fn lost_build_completions_sql(grace_secs: i64, one_build: bool) -> String {
    format!(
        "SELECT db.id AS shared_build, latest.id AS closed_dispatch, latest.outcome AS outcome \
         FROM derivation_build db \
         JOIN LATERAL ( \
           SELECT dj.id, dj.outcome, dj.finished_at, dj.cluster_attempt FROM build_attempt ba \
           JOIN dispatched_job dj ON dj.id = ba.dispatched_job \
           WHERE ba.derivation_build = db.id \
           ORDER BY ba.created_at DESC LIMIT 1 \
         ) latest ON TRUE \
         WHERE db.status = {building} \
           AND latest.outcome IS NOT NULL \
           AND latest.finished_at < {cutoff} \
           AND db.updated_at < {cutoff} \
           AND {no_open_dispatch} \
           AND (latest.outcome = {abandoned} OR NOT EXISTS ( \
             SELECT 1 FROM cluster_attempt ca WHERE ca.id = latest.cluster_attempt \
             AND (ca.finished_at IS NULL OR ca.finished_at >= {cutoff}))) \
         {filter}",
        building = crate::sql::status::build(BuildStatus::Building),
        abandoned = i16::from(DispatchedJobOutcome::Abandoned),
        cutoff = format!("(now() AT TIME ZONE 'UTC') - make_interval(secs => {grace_secs})"),
        no_open_dispatch = no_open_assignment_predicate(&build_job_key_sql("db.id")),
        filter = if one_build {
            "AND db.id = $1 AND latest.id = $2"
        } else {
            "ORDER BY latest.finished_at"
        },
    )
}

crate::sql_fn! {
    LOST_BUILD_COMPLETIONS = || lost_build_completions_sql(900, false),
        params = [],
        tier = Sweep;
    LOST_BUILD_COMPLETION = || lost_build_completions_sql(0, true),
        params = [SharedBuildId, NewUuid];
}

pub async fn lost_build_completions<C: ConnectionTrait>(
    db: &C,
    grace_secs: i64,
) -> Result<Vec<LostBuildCompletion>, DbErr> {
    let rows = db
        .query_all_raw(
            LOST_BUILD_COMPLETIONS.bind_built(lost_build_completions_sql(grace_secs, false), []),
        )
        .await?;

    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let shared_build = r.try_get::<uuid::Uuid>("", "shared_build").ok()?;
            let closed_dispatch = r.try_get::<uuid::Uuid>("", "closed_dispatch").ok()?;
            let outcome =
                DispatchedJobOutcome::try_from(r.try_get::<i16>("", "outcome").ok()?).ok()?;
            Some(LostBuildCompletion {
                shared_build: DerivationBuildId::new(shared_build),
                closed_dispatch: DispatchedJobId::new(closed_dispatch),
                outcome,
            })
        })
        .collect())
}

pub async fn build_completion_is_lost<C: ConnectionTrait>(
    db: &C,
    shared_build: DerivationBuildId,
    closed_dispatch: DispatchedJobId,
) -> Result<bool, DbErr> {
    let row = db
        .query_one_raw(LOST_BUILD_COMPLETION.bind_built(
            lost_build_completions_sql(0, true),
            [
                Value::from(shared_build.into_inner()),
                Value::from(closed_dispatch.into_inner()),
            ],
        ))
        .await?;
    Ok(row.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::build_attempt::AttemptOutcome;
    use gradient_entity::cluster_job::ClusterJobStatus;
    use gradient_entity::dispatched_job::DispatchedJobKind;
    use gradient_entity::ids::{ClusterAttemptId, ClusterJobId};
    use gradient_fixtures::shape::{Shape, shape};
    use gradient_types::EvaluationId;

    fn closed_building(
        seed: Shape,
        id: DerivationBuildId,
        path: &str,
        outcome: DispatchedJobOutcome,
        finished_at: chrono::NaiveDateTime,
    ) -> Shape {
        let long_ago = gradient_types::now() - chrono::Duration::hours(1);
        seed.derivation(path)
            .shared_build_option(|b| {
                b.id = id;
                b.updated_at = long_ago;
            })
            .inputs_recorded()
            .job()
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment()
            .closed(outcome, finished_at)
    }

    #[tokio::test]
    async fn a_building_build_behind_any_closed_dispatch_is_lost_unless_recent_reopened_or_held_by_a_running_cluster()
     {
        let now = gradient_types::now();
        let long_ago = now - chrono::Duration::hours(1);
        let path = |c: &str| format!("/nix/store/{}-lost.drv", c.repeat(32));
        let ids: Vec<DerivationBuildId> = (0..6).map(|_| DerivationBuildId::now_v7()).collect();
        let [
            failed,
            completed,
            abandoned,
            recent,
            redispatched,
            cluster_member,
        ] = ids[..]
        else {
            unreachable!()
        };
        let (cluster, cluster_attempt) = (ClusterJobId::now_v7(), ClusterAttemptId::now_v7());
        let seed = shape().evaluation(EvaluationId::now_v7()).cluster(
            cluster,
            false,
            1,
            ClusterJobStatus::Running,
            1,
            long_ago,
        );
        let seed = [
            (failed, "1", DispatchedJobOutcome::Failed, long_ago),
            (completed, "2", DispatchedJobOutcome::Completed, long_ago),
            (abandoned, "3", DispatchedJobOutcome::Abandoned, long_ago),
            (recent, "4", DispatchedJobOutcome::Failed, now),
            (redispatched, "5", DispatchedJobOutcome::Completed, long_ago),
            (
                cluster_member,
                "6",
                DispatchedJobOutcome::Completed,
                long_ago,
            ),
        ]
        .into_iter()
        .fold(seed, |seed, (id, hash, outcome, finished_at)| {
            closed_building(seed, id, &path(hash), outcome, finished_at)
        });
        let db = seed
            .assignment_option(|a| a.cluster_attempt = Some(cluster_attempt))
            .cluster_attempt(cluster, cluster_attempt, Some(long_ago), None, None)
            .eval_assignment()
            .assignment_option(|a| {
                a.kind = DispatchedJobKind::Compute;
                a.job_id = Some(format!("build:{redispatched}"));
            })
            .into_database()
            .await;

        let lost = lost_build_completions(&db.connection(), 900)
            .await
            .expect("the watchdog query runs");
        let failed_dispatch = lost
            .iter()
            .find(|l| l.shared_build == failed)
            .expect("the failed build is lost")
            .closed_dispatch;
        let rechecks = (
            build_completion_is_lost(&db.connection(), failed, failed_dispatch).await,
            build_completion_is_lost(&db.connection(), completed, failed_dispatch).await,
        );

        db.finish().await;
        let mut found: Vec<_> = lost.iter().map(|l| (l.shared_build, l.outcome)).collect();
        found.sort_by_key(|(id, _)| *id);
        let mut expected = vec![
            (failed, DispatchedJobOutcome::Failed),
            (completed, DispatchedJobOutcome::Completed),
            (abandoned, DispatchedJobOutcome::Abandoned),
        ];
        expected.sort_by_key(|(id, _)| *id);
        assert_eq!(found, expected);
        assert!(
            matches!(rechecks, (Ok(true), Ok(false))),
            "A recheck confirms the lost build only together with its own closed dispatch: {rechecks:?}"
        );
    }
}
