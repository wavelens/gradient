/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::WebResult;
use crate::refusal::SharedRefusal;
use gradient_api_types::PatchWorkerRequest;
use gradient_db::WebDb;
use gradient_db::proxy_added_workers::{find_added_worker_by_id, load_added_workers_for_proxies};
use gradient_db::teams::workers::{is_team_worker, team_workers_for_project, worker_of_team};
use gradient_db::worker_registrations::{by_project_and_worker_id, project_ids_for_worker};
use gradient_types::MProxyAddedWorkers;
use gradient_types::ids::{ProjectId, TeamId};
use std::collections::HashMap;

pub(crate) struct AddedWorkerWithProxyName {
    pub worker: MProxyAddedWorkers,
    pub proxy_name: String,
}

pub(crate) async fn insert_workers_after_proxies<E>(
    db: &WebDb,
    entries: Vec<E>,
    worker_id: impl Fn(&E) -> &String,
    added_worker_entry: impl Fn(&E, MProxyAddedWorkers) -> E,
) -> WebResult<Vec<E>> {
    let listed: Vec<String> = entries
        .iter()
        .map(|entry| worker_id(entry).clone())
        .collect();
    let mut added_workers: HashMap<String, Vec<MProxyAddedWorkers>> = HashMap::new();
    for worker in load_added_workers_for_proxies(db, &listed).await? {
        added_workers
            .entry(worker.proxy_worker_id.clone())
            .or_default()
            .push(worker);
    }

    let mut with_added_workers = Vec::with_capacity(entries.len());
    for entry in entries {
        let added: Vec<E> = added_workers
            .remove(worker_id(&entry))
            .unwrap_or_default()
            .into_iter()
            .map(|worker| added_worker_entry(&entry, worker))
            .collect();
        with_added_workers.push(entry);
        with_added_workers.extend(added);
    }
    Ok(with_added_workers)
}

pub(crate) async fn project_worker_display_name(
    db: &WebDb,
    project: ProjectId,
    worker_id: &str,
) -> WebResult<Option<String>> {
    if let Some(registration) = by_project_and_worker_id(db, project, worker_id).await? {
        return Ok(Some(registration.display_name));
    }
    Ok(team_workers_for_project(db, project)
        .await?
        .into_iter()
        .find(|(_, worker)| worker.worker_id == worker_id)
        .map(|(_, worker)| worker.display_name))
}

pub(crate) async fn find_added_worker_in_project(
    db: &WebDb,
    project: ProjectId,
    worker_id: &str,
) -> WebResult<Option<AddedWorkerWithProxyName>> {
    let Some(worker) = find_added_worker_by_id(db, worker_id).await? else {
        return Ok(None);
    };
    let proxy_name = project_worker_display_name(db, project, &worker.proxy_worker_id).await?;
    Ok(proxy_name.map(|proxy_name| AddedWorkerWithProxyName { worker, proxy_name }))
}

pub(crate) async fn find_added_worker_in_team(
    db: &WebDb,
    team: TeamId,
    worker_id: &str,
) -> WebResult<Option<AddedWorkerWithProxyName>> {
    let Some(worker) = find_added_worker_by_id(db, worker_id).await? else {
        return Ok(None);
    };
    let proxy = worker_of_team(db, team, &worker.proxy_worker_id).await?;
    Ok(proxy.map(|proxy| AddedWorkerWithProxyName {
        worker,
        proxy_name: proxy.display_name,
    }))
}

pub(crate) async fn is_project_only_worker(
    db: &WebDb,
    project: ProjectId,
    worker_id: &str,
) -> WebResult<bool> {
    let projects = project_ids_for_worker(db, worker_id).await?;
    Ok(projects == [project] && !is_team_worker(db, worker_id).await?)
}

pub(crate) fn reject_non_draining_added_worker_change(
    proxy_name: &str,
    body: &PatchWorkerRequest,
) -> WebResult<()> {
    let only_draining = PatchWorkerRequest {
        draining: body.draining,
        ..Default::default()
    };
    if *body == only_draining {
        return Ok(());
    }
    Err(SharedRefusal::WorkerManagedByProxy {
        proxy: proxy_name.to_owned(),
    }
    .into())
}
