/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::audit::Audit;
use crate::extractors::{JsonBody, Path};
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_pool::WorkerInfo;
use gradient_scheduler::Scheduler;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use serde::Deserialize;
use uuid::Uuid;

use crate::endpoints::board_subjects::{BoardProject, board_projects};
use crate::endpoints::projects::workers::worker_connection;
use crate::error::{WebError, WebResult};
use crate::helpers::ok_json;
use crate::resource::Resource;
pub use gradient_api_types::{
    AdminWorkerListEntry, ProxyWorker, UpdateWorkerRequest, WorkerOwningTeam,
    WorkerProjectRegistration,
};

#[derive(Deserialize, utoipa::ToSchema)]
pub struct UpdateAllWorkersRequest {
    pub draining: bool,
}

struct WorkerRows {
    team_workers: Vec<(MTeamWorker, MTeam)>,
    registrations: Vec<MWorkerRegistration>,
    added_workers: Vec<MProxyAddedWorkers>,
    team_projects: HashMap<TeamId, Vec<ProjectId>>,
    projects: HashMap<Uuid, BoardProject>,
}

fn build_admin_worker_list_entries_by_worker_id(
    rows: WorkerRows,
    live: HashMap<String, WorkerInfo>,
    scheduler: &Scheduler,
) -> Vec<AdminWorkerListEntry> {
    let project = |id: ProjectId| rows.projects.get(&id.into()).cloned();
    let worker_ids: BTreeSet<&str> = rows
        .team_workers
        .iter()
        .map(|(worker, _)| worker.worker_id.as_str())
        .chain(rows.registrations.iter().map(|row| row.worker_id.as_str()))
        .chain(rows.added_workers.iter().map(|row| row.worker_id.as_str()))
        .chain(live.keys().map(String::as_str))
        .collect();
    let mut entries: BTreeMap<String, AdminWorkerListEntry> = worker_ids
        .into_iter()
        .map(|worker_id| {
            let entry = AdminWorkerListEntry {
                worker_id: worker_id.to_owned(),
                display_name: None,
                team: None,
                registrations: Vec::new(),
                projects: Vec::new(),
                connection: worker_connection(
                    &live,
                    Some(&scheduler.connection_failures),
                    worker_id,
                ),
                live: live.get(worker_id).map(Into::into),
                requested_by_admin: scheduler.drained_workers.contains(worker_id),
                via: None,
            };
            (worker_id.to_owned(), entry)
        })
        .collect();

    for (worker, team) in &rows.team_workers {
        let served = rows.team_projects.get(&team.id).into_iter().flatten();
        let projects = served.copied().filter_map(project).collect();
        let Some(entry) = entries.get_mut(&worker.worker_id) else {
            continue;
        };
        entry.display_name = Some(worker.display_name.clone());
        entry.team = Some(WorkerOwningTeam {
            id: team.id,
            name: team.name.clone(),
            display_name: team.display_name.clone(),
            active: worker.active,
            managed: worker.managed,
        });
        entry.projects = projects;
    }
    for registration in &rows.registrations {
        let Some(project) = project(registration.peer_id) else {
            continue;
        };
        let Some(entry) = entries.get_mut(&registration.worker_id) else {
            continue;
        };
        entry
            .display_name
            .get_or_insert_with(|| registration.display_name.clone());
        if !entry.projects.iter().any(|served| served.id == project.id) {
            entry.projects.push(project.clone());
        }
        entry.registrations.push(WorkerProjectRegistration {
            project,
            display_name: registration.display_name.clone(),
            active: registration.active,
            managed: registration.managed,
        });
    }

    let mut worker_proxy_and_name_by_id: HashMap<String, (String, Option<String>)> = live
        .into_values()
        .filter_map(|worker| Some((worker.id, (worker.proxy_worker_id?, None))))
        .collect();
    for row in rows.added_workers {
        worker_proxy_and_name_by_id
            .insert(row.worker_id, (row.proxy_worker_id, Some(row.display_name)));
    }
    for (worker_id, (proxy_worker_id, display_name)) in worker_proxy_and_name_by_id {
        fill_worker_from_proxy(&mut entries, &worker_id, proxy_worker_id, display_name);
    }
    entries.into_values().collect()
}

fn fill_worker_from_proxy(
    entries: &mut BTreeMap<String, AdminWorkerListEntry>,
    worker_id: &str,
    proxy_worker_id: String,
    display_name: Option<String>,
) {
    let (team, registrations, projects, proxy_name) = entries
        .get(&proxy_worker_id)
        .map(|proxy| {
            (
                proxy.team.clone(),
                proxy.registrations.clone(),
                proxy.projects.clone(),
                proxy.display_name.clone(),
            )
        })
        .unwrap_or_default();
    let Some(entry) = entries.get_mut(worker_id) else {
        return;
    };
    entry.display_name = display_name;
    entry.team = team;
    entry.registrations = registrations;
    entry.projects = projects;
    entry.via = Some(ProxyWorker {
        display_name: proxy_name.unwrap_or_else(|| proxy_worker_id.clone()),
        worker_id: proxy_worker_id,
    });
}

async fn load_full_admin_worker_list(
    db: &WebDb,
    scheduler: &Scheduler,
) -> WebResult<Vec<AdminWorkerListEntry>> {
    let team_workers = gradient_db::teams::workers::load_all_workers_with_team(db).await?;
    let registrations = gradient_db::worker_registrations::all_worker_registrations(db).await?;
    let added_workers = gradient_db::proxy_added_workers::load_all_added_workers(db).await?;
    let team_projects =
        gradient_db::teams::workers::team_id_to_projects_granted_with_workers(db).await?;
    let project_ids: Vec<Uuid> = team_projects
        .values()
        .flatten()
        .copied()
        .chain(
            registrations
                .iter()
                .map(|registration| registration.peer_id),
        )
        .map(Into::into)
        .collect();
    let projects = board_projects(db, &project_ids).await?;
    let live = scheduler
        .all_connected_workers()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|worker| (worker.id.clone(), worker))
        .collect();

    Ok(build_admin_worker_list_entries_by_worker_id(
        WorkerRows {
            team_workers,
            registrations,
            added_workers,
            team_projects,
            projects,
        },
        live,
        scheduler,
    ))
}

pub(crate) async fn start_or_cancel_worker_admin_drain(
    scheduler: &Scheduler,
    worker_id: &str,
    draining: bool,
) -> WebResult<()> {
    if draining {
        scheduler.mark_worker_draining_by_admin(worker_id).await?;
    } else {
        scheduler.cancel_worker_admin_drain(worker_id).await?;
    }
    Ok(())
}

async fn find_admin_worker(
    db: &WebDb,
    scheduler: &Scheduler,
    worker_id: &str,
) -> WebResult<AdminWorkerListEntry> {
    load_full_admin_worker_list(db, scheduler)
        .await?
        .into_iter()
        .find(|entry| entry.worker_id == worker_id)
        .ok_or_else(|| WebError::not_found(Resource::Worker))
}

#[utoipa::path(
    get,
    path = "/workers",
    operation_id = "listWorkers",
    tag = "admin",
    summary = "List workers",
    description = "List all workers in the instance. Team workers, project registrations and workers that connect without registration all appear here. Entries include the owning team and the project registration. Entries also list the projects that belong to the worker, the connection status and live information for connected workers. Workers added by a proxy have `via` set to the proxy and take team, registrations and projects from it. Admin drains keep `requested_by_admin` true while active. A reconnect or server restart doesn't clear the drain. Only an admin can clear the drain. Requests need `superuser`.",
    responses((status = OK, description = "Worker List", body = Vec<AdminWorkerListEntry>), WebError)
)]
pub async fn get_workers(
    State(state): State<Arc<ServerState>>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<Vec<AdminWorkerListEntry>>>> {
    Ok(ok_json(
        load_full_admin_worker_list(&state.web_db, &scheduler).await?,
    ))
}

#[utoipa::path(
    patch,
    path = "/workers",
    operation_id = "setAllWorkersDraining",
    tag = "admin",
    summary = "Drain all workers or undrain them",
    description = "Start an admin drain on all workers of `listWorkers` that don't have an admin drain yet (`draining: true`). Include offline workers. These workers drain on connect. Proxy drains apply to the workers that the proxy added. Those workers don't get their own admin drain. Cancel all admin drains (`draining: false`). Workers that drain by themselves continue to drain. Repeated calls leave state unchanged. Treat an empty list as success. Return the full list as `listWorkers`. Require `superuser`.",
    request_body = UpdateAllWorkersRequest,
    responses((status = OK, description = "Worker List", body = Vec<AdminWorkerListEntry>), WebError)
)]
pub async fn set_all_workers_draining(
    State(state): State<Arc<ServerState>>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
    JsonBody(body): JsonBody<UpdateAllWorkersRequest>,
) -> WebResult<Json<BaseResponse<Vec<AdminWorkerListEntry>>>> {
    let workers = load_full_admin_worker_list(&state.web_db, &scheduler).await?;
    for worker in workers
        .iter()
        .filter(|worker| worker.requested_by_admin != body.draining)
        .filter(|worker| !(body.draining && worker.via.is_some()))
    {
        start_or_cancel_worker_admin_drain(&scheduler, &worker.worker_id, body.draining).await?;
    }
    audit
        .write(
            Action::WorkerDrainingChange,
            EventOwner::default(),
            serde_json::json!({ "all_workers": true, "draining": body.draining }),
        )
        .await;
    Ok(ok_json(
        load_full_admin_worker_list(&state.web_db, &scheduler).await?,
    ))
}

#[utoipa::path(
    get,
    path = "/workers/{worker}",
    operation_id = "getWorker",
    tag = "admin",
    summary = "Get worker",
    description = "Return one worker in the same format as `listWorkers`. Return 404 if the worker is neither registered nor connected. Require `superuser`.",
    params(("worker" = String, Path)),
    responses((status = OK, description = "Worker", body = AdminWorkerListEntry), WebError)
)]
pub async fn get_worker(
    State(state): State<Arc<ServerState>>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(worker): Path<String>,
) -> WebResult<Json<BaseResponse<AdminWorkerListEntry>>> {
    Ok(ok_json(
        find_admin_worker(&state.web_db, &scheduler, &worker).await?,
    ))
}

#[utoipa::path(
    patch,
    path = "/workers/{worker}",
    operation_id = "updateWorker",
    tag = "admin",
    summary = "Drain or undrain worker",
    description = "Start an admin drain (`draining: true`) or cancel the drain (`draining: false`). Drained workers take no new jobs. The worker can finish running jobs. The drain can persist across reconnects and server restarts. An admin can cancel it at any time. Return the worker as `listWorkers`. Callers supply `superuser`.",
    params(("worker" = String, Path)),
    request_body = UpdateWorkerRequest,
    responses((status = OK, description = "Worker", body = AdminWorkerListEntry), WebError)
)]
pub async fn update_worker(
    State(state): State<Arc<ServerState>>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    audit: Audit,
    Path(worker): Path<String>,
    JsonBody(body): JsonBody<UpdateWorkerRequest>,
) -> WebResult<Json<BaseResponse<AdminWorkerListEntry>>> {
    find_admin_worker(&state.web_db, &scheduler, &worker).await?;
    if let Some(draining) = body.draining {
        start_or_cancel_worker_admin_drain(&scheduler, &worker, draining).await?;
        audit
            .write(
                Action::WorkerDrainingChange,
                EventOwner::default(),
                serde_json::json!({ "worker_id": worker, "draining": draining }),
            )
            .await;
    }
    Ok(ok_json(
        find_admin_worker(&state.web_db, &scheduler, &worker).await?,
    ))
}
