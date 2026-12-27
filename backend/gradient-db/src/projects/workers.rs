/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::worker_connection::connected_worker_ids_for_proxies;
use gradient_types::ids::ProjectId;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};

pub async fn project_has_eval_capable_worker_registration<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<bool, sea_orm::DbErr> {
    Ok(!list_eval_capable_worker_ids(db, project).await?.is_empty())
}

pub async fn list_eval_capable_worker_ids<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<String>, sea_orm::DbErr> {
    let registered = registrations_of_project(db, project)
        .await?
        .into_iter()
        .filter(|registration| registration.active && registration.enable_eval)
        .map(|registration| registration.worker_id);
    let shared = crate::teams::workers::team_workers_for_project(db, project)
        .await?
        .into_iter()
        .filter(|(_, worker)| worker.active && worker.enable_eval)
        .map(|(_, worker)| worker.worker_id);

    Ok(registered.chain(shared).collect())
}

pub async fn registrations_of_project<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<gradient_entity::worker_registration::Model>, sea_orm::DbErr> {
    use gradient_entity::worker_registration::{Column as CWR, Entity as EWR};

    EWR::find().filter(CWR::PeerId.eq(project)).all(db).await
}

pub async fn worker_ids_for_project<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<String>, sea_orm::DbErr> {
    let mut workers = registered_and_shared_worker_ids(db, project).await?;
    let added = connected_worker_ids_for_proxies(db, &workers).await?;
    workers.extend(added);

    Ok(workers)
}

pub async fn registered_and_shared_worker_ids<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<String>, sea_orm::DbErr> {
    let mut workers: Vec<String> = registrations_of_project(db, project)
        .await?
        .into_iter()
        .map(|registration| registration.worker_id)
        .collect();
    workers.extend(crate::teams::workers::team_worker_ids_for_project(db, project).await?);

    Ok(workers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::mock_db;
    use gradient_fixtures::rows::worker_registration;

    #[tokio::test]
    async fn returns_true_when_eval_capable_registration_exists() {
        let db = mock_db()
            .append_query_results([vec![worker_registration(true, true)]])
            .append_query_results([Vec::<gradient_entity::team_project::Model>::new()])
            .into_connection();

        let out = project_has_eval_capable_worker_registration(&db, ProjectId::nil())
            .await
            .unwrap();
        assert!(out);
    }

    #[tokio::test]
    async fn returns_false_when_no_registrations_exist() {
        let db = mock_db()
            .append_query_results([Vec::<gradient_entity::worker_registration::Model>::new()])
            .append_query_results([Vec::<gradient_entity::team_project::Model>::new()])
            .into_connection();

        let out = project_has_eval_capable_worker_registration(&db, ProjectId::nil())
            .await
            .unwrap();
        assert!(!out);
    }

    #[tokio::test]
    async fn a_project_lists_its_registered_and_its_team_workers() {
        use gradient_entity::{team, team_project, team_worker};

        let team = gradient_types::ids::TeamId::now_v7();
        let registered = worker_registration(true, true);
        let db = mock_db()
            .append_query_results([vec![registered.clone()]])
            .append_query_results([vec![team_project::Model {
                team,
                includes_workers: true,
                ..Default::default()
            }]])
            .append_query_results([vec![team::Model {
                id: team,
                ..Default::default()
            }]])
            .append_query_results([vec![team_worker::Model {
                team,
                worker_id: "team-worker".into(),
                ..Default::default()
            }]])
            .append_query_results([vec![std::collections::BTreeMap::from([(
                "worker_id",
                sea_orm::Value::from("added-worker"),
            )])]])
            .into_connection();

        let workers = worker_ids_for_project(&db, ProjectId::nil()).await.unwrap();

        assert_eq!(
            workers,
            vec![
                registered.worker_id,
                "team-worker".to_string(),
                "added-worker".to_string()
            ]
        );
    }
}
