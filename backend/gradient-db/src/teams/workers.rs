/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::proxy_added_workers::{WorkerRegistrationError, reject_proxy_added_worker};
use gradient_types::*;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel,
    QueryFilter, QueryOrder,
};
use std::collections::HashMap;

pub async fn is_team_worker<C: ConnectionTrait>(db: &C, worker_id: &str) -> Result<bool, DbErr> {
    Ok(ETeamWorker::find()
        .filter(CTeamWorker::WorkerId.eq(worker_id))
        .one(db)
        .await?
        .is_some())
}

pub async fn projects_granted_with_workers<C: ConnectionTrait>(
    db: &C,
    team: TeamId,
) -> Result<Vec<ProjectId>, DbErr> {
    Ok(ETeamProject::find()
        .filter(CTeamProject::Team.eq(team))
        .filter(CTeamProject::IncludesWorkers.eq(true))
        .all(db)
        .await?
        .into_iter()
        .map(|grant| grant.project)
        .collect())
}

pub async fn team_id_to_projects_granted_with_workers<C: ConnectionTrait>(
    db: &C,
) -> Result<HashMap<TeamId, Vec<ProjectId>>, DbErr> {
    let mut projects: HashMap<TeamId, Vec<ProjectId>> = HashMap::new();
    for grant in ETeamProject::find()
        .filter(CTeamProject::IncludesWorkers.eq(true))
        .all(db)
        .await?
    {
        projects.entry(grant.team).or_default().push(grant.project);
    }
    Ok(projects)
}

pub async fn load_all_workers_with_team<C: ConnectionTrait>(
    db: &C,
) -> Result<Vec<(MTeamWorker, MTeam)>, DbErr> {
    let workers = ETeamWorker::find()
        .order_by_asc(CTeamWorker::CreatedAt)
        .all(db)
        .await?;
    let team_ids: Vec<TeamId> = workers.iter().map(|worker| worker.team).collect();
    let teams: HashMap<TeamId, MTeam> = ETeam::find()
        .filter(CTeam::Id.is_in(team_ids))
        .all(db)
        .await?
        .into_iter()
        .map(|team| (team.id, team))
        .collect();
    Ok(workers
        .into_iter()
        .filter_map(|worker| {
            let team = teams.get(&worker.team)?.clone();
            Some((worker, team))
        })
        .collect())
}

pub async fn teams_granting_workers<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<TeamId>, DbErr> {
    Ok(ETeamProject::find()
        .filter(CTeamProject::Project.eq(project))
        .filter(CTeamProject::IncludesWorkers.eq(true))
        .all(db)
        .await?
        .into_iter()
        .map(|grant| grant.team)
        .collect())
}

pub async fn team_workers_for_project<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<(MTeam, MTeamWorker)>, DbErr> {
    let teams = teams_granting_workers(db, project).await?;
    if teams.is_empty() {
        return Ok(Vec::new());
    }

    let granting: HashMap<TeamId, MTeam> = ETeam::find()
        .filter(CTeam::Id.is_in(teams.clone()))
        .all(db)
        .await?
        .into_iter()
        .map(|team| (team.id, team))
        .collect();

    Ok(ETeamWorker::find()
        .filter(CTeamWorker::Team.is_in(teams))
        .all(db)
        .await?
        .into_iter()
        .filter_map(|worker| {
            granting
                .get(&worker.team)
                .cloned()
                .map(|team| (team, worker))
        })
        .collect())
}

pub async fn team_worker_ids_for_project<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<String>, DbErr> {
    Ok(team_workers_for_project(db, project)
        .await?
        .into_iter()
        .map(|(_, worker)| worker.worker_id)
        .collect())
}

pub async fn worker_of_team<C: ConnectionTrait>(
    db: &C,
    team: TeamId,
    worker_id: &str,
) -> Result<Option<MTeamWorker>, DbErr> {
    ETeamWorker::find()
        .filter(CTeamWorker::Team.eq(team))
        .filter(CTeamWorker::WorkerId.eq(worker_id))
        .one(db)
        .await
}

pub async fn count_active_workers<C: ConnectionTrait>(
    db: &C,
    teams: &[TeamId],
) -> Result<HashMap<TeamId, usize>, DbErr> {
    let mut counts = HashMap::new();
    for worker in ETeamWorker::find()
        .filter(CTeamWorker::Team.is_in(teams.iter().copied()))
        .filter(CTeamWorker::Active.eq(true))
        .all(db)
        .await?
    {
        *counts.entry(worker.team).or_default() += 1;
    }
    Ok(counts)
}

pub async fn workers_of<C: ConnectionTrait>(
    db: &C,
    team: TeamId,
) -> Result<Vec<MTeamWorker>, DbErr> {
    ETeamWorker::find()
        .filter(CTeamWorker::Team.eq(team))
        .all(db)
        .await
}

pub async fn register<C: ConnectionTrait>(
    db: &C,
    worker: MTeamWorker,
) -> Result<MTeamWorker, WorkerRegistrationError> {
    reject_proxy_added_worker(db, &worker.worker_id).await?;
    Ok(worker.into_active_model().insert(db).await?)
}

pub async fn update<C: ConnectionTrait>(db: &C, worker: ATeamWorker) -> Result<MTeamWorker, DbErr> {
    worker.update(db).await
}

pub async fn unregister<C: ConnectionTrait>(db: &C, worker: MTeamWorker) -> Result<(), DbErr> {
    worker.into_active_model().delete(db).await?;
    Ok(())
}

pub async fn by_worker_id_or_gradient_ci_team<C: ConnectionTrait>(
    db: &C,
    worker_id: &str,
    team: Option<TeamId>,
) -> Result<Option<MTeamWorker>, DbErr> {
    let mut team_workers = Condition::any().add(CTeamWorker::WorkerId.eq(worker_id));
    if let Some(team) = team {
        team_workers = team_workers.add(
            Condition::all()
                .add(CTeamWorker::Team.eq(team))
                .add(CTeamWorker::GradientCi.eq(true)),
        );
    }

    ETeamWorker::find().filter(team_workers).one(db).await
}
