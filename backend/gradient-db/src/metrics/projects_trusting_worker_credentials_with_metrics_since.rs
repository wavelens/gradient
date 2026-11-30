/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use gradient_types::ids::{ProjectId, TeamWorkerId, WorkerRegistrationId};
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};

use crate::store_path_content_variant_trust::project_trusts_worker_credentials_sql;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkerCredentialKey {
    ProjectRegisteredWorker(WorkerRegistrationId),
    TeamWorkerId(TeamWorkerId),
}

crate::sql_fn! {
    SELECT_DISTINCT_DERIVATION_METRIC_WORKER_CREDENTIALS_SINCE_JOINED_WITH_TRUSTING_PROJECTS = || format!(
        "SELECT credential.worker_registration, credential.team_worker, trusting.id AS project \
         FROM (SELECT worker_registration, NULL::uuid AS team_worker FROM derivation_metric \
               WHERE created_at >= $1 AND worker_registration IS NOT NULL \
               UNION \
               SELECT NULL::uuid, team_worker FROM derivation_metric \
               WHERE created_at >= $1 AND team_worker IS NOT NULL) credential \
         JOIN project trusting ON {}",
        project_trusts_worker_credentials_sql(
            "credential.worker_registration",
            "credential.team_worker",
            "trusting.id",
        ),
    ),
        params = [Now];
}

#[derive(FromQueryResult)]
struct WorkerRegistrationTeamWorkerProjectIdRow {
    worker_registration: Option<WorkerRegistrationId>,
    team_worker: Option<TeamWorkerId>,
    project: ProjectId,
}

pub async fn load_project_ids_trusting_worker_credentials_from_derivation_metrics_since(
    db: &impl ConnectionTrait,
    since: NaiveDateTime,
) -> Result<HashMap<WorkerCredentialKey, HashSet<ProjectId>>, DbErr> {
    let rows = WorkerRegistrationTeamWorkerProjectIdRow::find_by_statement(
        SELECT_DISTINCT_DERIVATION_METRIC_WORKER_CREDENTIALS_SINCE_JOINED_WITH_TRUSTING_PROJECTS
            .bind([since.into()]),
    )
    .all(db)
    .await?;

    let mut trusting: HashMap<WorkerCredentialKey, HashSet<ProjectId>> = HashMap::new();
    for row in rows {
        let credential = match (row.worker_registration, row.team_worker) {
            (Some(registration), _) => WorkerCredentialKey::ProjectRegisteredWorker(registration),
            (None, Some(team_worker)) => WorkerCredentialKey::TeamWorkerId(team_worker),
            (None, None) => continue,
        };
        trusting.entry(credential).or_default().insert(row.project);
    }
    Ok(trusting)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::ids::DerivationMetricId;
    use gradient_entity::{
        derivation, derivation_metric, project, role, team, team_worker, user, worker_registration,
    };
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::ids::{project_id, user_id};
    use gradient_fixtures::{rows, test_date};
    use gradient_types::ids::DerivationId;

    #[tokio::test]
    async fn credential_to_trusting_projects_map_registers_own_project_team_workers_and_not_null_credentials_or_other_project()
     {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        crate::rows::insert::<user::Entity, _>(&conn, rows::user())
            .await
            .expect("the owner is written");
        crate::rows::insert::<project::Entity, _>(&conn, rows::project())
            .await
            .expect("the project is written");
        let second_project_with_own_worker_registration_and_user_team_grant =
            crate::rows::insert::<project::Entity, _>(
                &conn,
                rows::project_with_id(ProjectId::now_v7(), "second-project"),
            )
            .await
            .expect("the second project is written");
        let main_project_worker_registration =
            crate::rows::insert::<worker_registration::Entity, _>(
                &conn,
                worker_registration::Model {
                    id: WorkerRegistrationId::now_v7(),
                    peer_id: project_id(),
                    worker_id: "main-worker".into(),
                    created_by: Some(user_id()),
                    ..rows::worker_registration(true, false)
                },
            )
            .await
            .expect("the main registration is written");
        let worker_registration_from_second_project =
            crate::rows::insert::<worker_registration::Entity, _>(
                &conn,
                worker_registration::Model {
                    id: WorkerRegistrationId::now_v7(),
                    peer_id: second_project_with_own_worker_registration_and_user_team_grant.id,
                    worker_id: "second-worker".into(),
                    created_by: Some(user_id()),
                    ..rows::worker_registration(true, false)
                },
            )
            .await
            .expect("the second registration is written");
        let team = crate::rows::insert::<team::Entity, _>(&conn, rows::team())
            .await
            .expect("the team is written");
        let team_worker_row_of_team_granting_workers_to_main_project =
            crate::rows::insert::<team_worker::Entity, _>(
                &conn,
                team_worker::Model {
                    id: TeamWorkerId::now_v7(),
                    team: team.id,
                    worker_id: "team-worker".into(),
                    token_hash: "token".into(),
                    display_name: "Team".into(),
                    active: true,
                    created_by: Some(user_id()),
                    created_at: test_date(),
                    ..Default::default()
                },
            )
            .await
            .expect("the team worker is written");
        conn.execute_unprepared(&format!(
            "INSERT INTO team_project (id, team, project, includes_users, includes_workers, role, created_at) \
             VALUES (uuidv7(), '{team}', '{main}', false, true, NULL, now()), \
                    (uuidv7(), '{team}', '{second}', true, false, '{role}', now())",
            role = crate::rows::insert::<role::Entity, _>(&conn, rows::view_role())
                .await
                .expect("the role is written")
                .id,
            team = team.id,
            main = project_id(),
            second = second_project_with_own_worker_registration_and_user_team_grant.id,
        ))
        .await
        .expect("write the team grants");
        let derivation_id = DerivationId::now_v7();
        crate::rows::insert::<derivation::Entity, _>(
            &conn,
            rows::derivation_named(derivation_id, "sample"),
        )
        .await
        .expect("the derivation is written");
        let write_derivation_metric_row_with_optional_worker_registration_and_team_worker =
            async |worker_registration: Option<WorkerRegistrationId>,
                   team_worker: Option<TeamWorkerId>| {
                crate::rows::insert::<derivation_metric::Entity, _>(
                    &conn,
                    derivation_metric::Model {
                        id: DerivationMetricId::now_v7(),
                        derivation: derivation_id,
                        architecture: "x86_64-linux".into(),
                        peak_ram_mb: Some(512),
                        worker_id: "worker".into(),
                        worker_registration,
                        team_worker,
                        created_at: test_date(),
                        ..Default::default()
                    },
                )
                .await
                .expect("the metric row is written");
            };
        write_derivation_metric_row_with_optional_worker_registration_and_team_worker(
            Some(main_project_worker_registration.id),
            None,
        )
        .await;
        write_derivation_metric_row_with_optional_worker_registration_and_team_worker(
            Some(worker_registration_from_second_project.id),
            None,
        )
        .await;
        write_derivation_metric_row_with_optional_worker_registration_and_team_worker(
            None,
            Some(team_worker_row_of_team_granting_workers_to_main_project.id),
        )
        .await;
        write_derivation_metric_row_with_optional_worker_registration_and_team_worker(None, None)
            .await;

        let expected_trusting_project_ids_by_worker_credential = HashMap::from([
            (
                WorkerCredentialKey::ProjectRegisteredWorker(main_project_worker_registration.id),
                HashSet::from([project_id()]),
            ),
            (
                WorkerCredentialKey::ProjectRegisteredWorker(
                    worker_registration_from_second_project.id,
                ),
                HashSet::from([second_project_with_own_worker_registration_and_user_team_grant.id]),
            ),
            (
                WorkerCredentialKey::TeamWorkerId(
                    team_worker_row_of_team_granting_workers_to_main_project.id,
                ),
                HashSet::from([project_id()]),
            ),
        ]);
        assert_eq!(
            load_project_ids_trusting_worker_credentials_from_derivation_metrics_since(
                &conn,
                test_date() - chrono::Duration::days(1),
            )
            .await
            .expect("the trust map is loaded"),
            expected_trusting_project_ids_by_worker_credential,
            "Projects trust only their own worker registrations and the team workers of teams whose grant can include workers. No project can trust a metric row without credentials."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn an_old_metric_row_takes_the_project_and_credential_of_the_last_job_dispatched_for_its_build_to_its_worker()
     {
        use gradient_entity::dispatched_job::{DispatchedJobKind, DispatchedJobOutcome};
        use gradient_entity::ids::{DerivationBuildId, DispatchedJobId};
        use gradient_entity::{derivation_build, dispatched_job};
        use sea_orm::EntityTrait;

        let db = TestDatabase::create().await;
        let conn = db.connection();
        crate::rows::insert::<user::Entity, _>(&conn, rows::user())
            .await
            .expect("the owner is written");
        crate::rows::insert::<project::Entity, _>(&conn, rows::project())
            .await
            .expect("the project is written");
        let other_project = crate::rows::insert::<project::Entity, _>(
            &conn,
            rows::project_with_id(ProjectId::now_v7(), "other-project"),
        )
        .await
        .expect("the other project is written")
        .id;
        let deleted_project = ProjectId::now_v7();
        let mut registration_by_project_and_worker = HashMap::new();
        for (project, worker_id, active) in [
            (project_id(), "shared-worker", true),
            (other_project, "shared-worker", true),
            (project_id(), "inactive-registration-worker", false),
            (project_id(), "registered-and-team-worker", true),
            (other_project, "other-project-registration-worker", true),
        ] {
            let registration = crate::rows::insert::<worker_registration::Entity, _>(
                &conn,
                worker_registration::Model {
                    id: WorkerRegistrationId::now_v7(),
                    peer_id: project,
                    worker_id: worker_id.into(),
                    created_by: Some(user_id()),
                    ..rows::worker_registration(active, false)
                },
            )
            .await
            .expect("the registration is written");
            registration_by_project_and_worker.insert((project, worker_id), registration.id);
        }
        let team = crate::rows::insert::<team::Entity, _>(&conn, rows::team())
            .await
            .expect("the team is written");
        let mut team_worker_by_worker = HashMap::new();
        for (worker_id, active) in [
            ("team-worker", true),
            ("inactive-team-worker", false),
            ("registered-and-team-worker", true),
        ] {
            let team_worker = crate::rows::insert::<team_worker::Entity, _>(
                &conn,
                team_worker::Model {
                    id: TeamWorkerId::now_v7(),
                    team: team.id,
                    worker_id: worker_id.into(),
                    token_hash: format!("token-{worker_id}"),
                    display_name: worker_id.into(),
                    active,
                    created_by: Some(user_id()),
                    created_at: test_date(),
                    ..Default::default()
                },
            )
            .await
            .expect("the team worker is written");
            team_worker_by_worker.insert(worker_id, team_worker.id);
        }
        conn.execute_unprepared(&format!(
            "INSERT INTO team_project (id, team, project, includes_users, includes_workers, role, created_at) \
             VALUES (uuidv7(), '{}', '{}', false, true, NULL, now())",
            team.id,
            project_id(),
        ))
        .await
        .expect("write the team grant");

        let hour = chrono::Duration::hours(1);
        let mut metric_ids = Vec::new();
        for (name, worker_id, jobs) in [
            (
                "dispatched-to-both-projects",
                "shared-worker",
                vec![
                    (other_project, test_date() - hour * 2),
                    (project_id(), test_date() - hour),
                    (other_project, test_date() + hour),
                ],
            ),
            (
                "granted-team",
                "team-worker",
                vec![(project_id(), test_date() - hour)],
            ),
            (
                "team-without-grant",
                "team-worker",
                vec![(other_project, test_date() - hour)],
            ),
            ("never-dispatched", "never-dispatched-worker", vec![]),
            (
                "inactive-registration",
                "inactive-registration-worker",
                vec![(project_id(), test_date() - hour)],
            ),
            (
                "inactive-team-worker",
                "inactive-team-worker",
                vec![(project_id(), test_date() - hour)],
            ),
            (
                "registered-and-team-worker",
                "registered-and-team-worker",
                vec![(project_id(), test_date() - hour)],
            ),
            (
                "last-job-of-deleted-project",
                "shared-worker",
                vec![
                    (project_id(), test_date() - hour * 2),
                    (deleted_project, test_date() - hour),
                ],
            ),
            (
                "registered-only-in-other-project",
                "other-project-registration-worker",
                vec![(project_id(), test_date() - hour)],
            ),
        ] {
            let derivation_id = DerivationId::now_v7();
            crate::rows::insert::<derivation::Entity, _>(
                &conn,
                rows::derivation_named(derivation_id, name),
            )
            .await
            .expect("the derivation is written");
            let build = DerivationBuildId::now_v7();
            crate::rows::insert::<derivation_build::Entity, _>(
                &conn,
                derivation_build::Model {
                    id: build,
                    derivation: derivation_id,
                    created_at: test_date(),
                    updated_at: test_date(),
                    ..Default::default()
                },
            )
            .await
            .expect("the build is written");
            for (project, dispatched_at) in jobs {
                crate::rows::insert::<dispatched_job::Entity, _>(
                    &conn,
                    dispatched_job::Model {
                        id: DispatchedJobId::now_v7(),
                        kind: DispatchedJobKind::Build,
                        project,
                        job_id: Some(format!("build:{build}")),
                        worker_id: worker_id.into(),
                        outcome: Some(DispatchedJobOutcome::Completed),
                        queued_at: dispatched_at,
                        dispatched_at,
                        finished_at: Some(dispatched_at + chrono::Duration::minutes(10)),
                        created_at: dispatched_at,
                        ..Default::default()
                    },
                )
                .await
                .expect("the job is written");
            }
            let metric = crate::rows::insert::<derivation_metric::Entity, _>(
                &conn,
                derivation_metric::Model {
                    id: DerivationMetricId::now_v7(),
                    derivation: derivation_id,
                    architecture: "x86_64-linux".into(),
                    worker_id: worker_id.into(),
                    created_at: test_date(),
                    ..Default::default()
                },
            )
            .await
            .expect("the metric row is written");
            metric_ids.push(metric.id);
        }

        conn.execute_unprepared(
            gradient_migration::FILL_PROJECT_AND_WORKER_CREDENTIAL_OF_OLD_DERIVATION_METRICS_SQL,
        )
        .await
        .expect("the old metric rows are filled");
        let rows_updated_by_second_run = conn
            .execute_unprepared(
                gradient_migration::FILL_PROJECT_AND_WORKER_CREDENTIAL_OF_OLD_DERIVATION_METRICS_SQL,
            )
            .await
            .expect("the fill runs a second time")
            .rows_affected();
        assert_eq!(
            rows_updated_by_second_run, 0,
            "A second run finds no row left to fill."
        );

        let mut filled = Vec::new();
        for id in metric_ids {
            let row = derivation_metric::Entity::find_by_id(id)
                .one(&conn)
                .await
                .expect("the metric row is read")
                .expect("the metric row exists");
            filled.push((row.project, row.worker_registration, row.team_worker));
        }
        assert_eq!(
            filled,
            vec![
                (
                    Some(project_id()),
                    Some(registration_by_project_and_worker[&(project_id(), "shared-worker")]),
                    None
                ),
                (
                    Some(project_id()),
                    None,
                    Some(team_worker_by_worker["team-worker"])
                ),
                (
                    Some(other_project),
                    None,
                    Some(team_worker_by_worker["team-worker"])
                ),
                (None, None, None),
                (Some(project_id()), None, None),
                (Some(project_id()), None, None),
                (Some(project_id()), None, None),
                (None, None, None),
                (Some(project_id()), None, None),
            ],
            "A row takes the project of the last job dispatched for its build to its worker before the row, if that project still exists and the credential that a new row of that job would record."
        );
        db.finish().await;
    }
}
