/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{has_permission, require_permission};
use crate::api_spec::ProjectPath;
use crate::audit::{Audit, changed_fields};
use crate::extractors::JsonBody;
use crate::resource::Resource;
use anyhow::Context;
use axum::extract::State;
use axum::{Extension, Json};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::projects::workers::registered_and_shared_worker_ids;
use gradient_db::worker_names::load_visible_worker_names;
use gradient_entity::worker_registration::{
    ActiveModel as AWorkerRegistration, Entity as EWorkerRegistration, Model as MWorkerRegistration,
};
use gradient_pool::WorkerInfo;
use gradient_scheduler::Scheduler;
use gradient_scheduler::connection_failures::ConnectionFailures;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::frontend_page_urls;
use gradient_types::ids::*;
use gradient_types::permissions::Permission;
use gradient_types::{BaseResponse, MProxyAddedWorkers, MTeam, MTeamWorker};
use sea_orm::ActiveValue::Set;
use std::sync::Arc;

use super::refusal::ProjectRefusal;
use crate::endpoints::admin::workers::start_or_cancel_worker_admin_drain;
use crate::endpoints::proxy_workers::{
    find_added_worker_in_project, insert_workers_after_proxies, is_project_only_worker,
    project_worker_display_name, reject_non_draining_added_worker_change,
};
use crate::endpoints::worker_setup::WorkerRegistrationResponse;
use crate::endpoints::worker_setup::make_new_worker_registration_response_with_nixos_config;
use crate::error::{WebError, WebResult};
use crate::helpers::{OptionExt, ok_json};
use crate::password_hashing_and_wrong_sign_in_attempts::compute_argon2_hash_for_new_password_on_blocking_pool_with_limited_semaphore_permit;
use crate::refusal::SharedRefusal;
use crate::scope::{Member, ProjectScope, Requires, can};
use gradient_api_types::MAX_ADDED_WORKERS_RANGE;
pub use gradient_api_types::{
    PatchWorkerRequest, ProjectWorkerEntry, ProxyWorker, RegisterWorkerRequest, WorkerConnection,
    WorkerConnectionEntry, WorkerLiveInfo, WorkerMetricsResponse, WorkerSamplePoint,
    WorkerTestResponse,
};

fn project_worker_entry_from_team_worker_row_connection_state_and_live_status(
    team: MTeam,
    worker: MTeamWorker,
    connection: WorkerConnection,
    live: Option<WorkerLiveInfo>,
    requested_by_admin: bool,
) -> ProjectWorkerEntry {
    ProjectWorkerEntry {
        worker_id: worker.worker_id,
        display_name: worker.display_name,
        registered_at: worker.created_at,
        active: worker.active,
        url: worker.url,
        created_by: worker.created_by,
        enable_network: worker.enable_network,
        enable_secrets: worker.enable_secrets,
        enable_exec: worker.enable_exec,
        enable_eval: worker.enable_eval,
        enable_build: worker.enable_build,
        can_manage_workers: worker.can_manage_workers,
        max_added_workers: worker.max_added_workers,
        team: Some(team.name),
        team_display_name: Some(team.display_name),
        gradient_ci: worker.gradient_ci,
        connection,
        live,
        requested_by_admin,
        via: None,
    }
}

fn build_project_worker_entry_from_registration_row_connection_state_and_live_worker_process_details(
    registration: MWorkerRegistration,
    connection: WorkerConnection,
    live: Option<WorkerLiveInfo>,
    requested_by_admin: bool,
) -> ProjectWorkerEntry {
    ProjectWorkerEntry {
        worker_id: registration.worker_id,
        display_name: registration.display_name,
        registered_at: registration.created_at,
        active: registration.active,
        url: registration.url,
        created_by: registration.created_by,
        enable_network: registration.enable_network,
        enable_secrets: registration.enable_secrets,
        enable_exec: registration.enable_exec,
        enable_eval: registration.enable_eval,
        enable_build: registration.enable_build,
        can_manage_workers: registration.can_manage_workers,
        max_added_workers: registration.max_added_workers,
        team: None,
        team_display_name: None,
        gradient_ci: registration.gradient_ci,
        connection,
        live,
        requested_by_admin,
        via: None,
    }
}

fn worker_entry_from_proxy_row(
    proxy: &ProjectWorkerEntry,
    worker: MProxyAddedWorkers,
    connection: WorkerConnection,
    live: Option<WorkerLiveInfo>,
    requested_by_admin: bool,
) -> ProjectWorkerEntry {
    ProjectWorkerEntry {
        worker_id: worker.worker_id,
        display_name: worker.display_name,
        registered_at: worker.added_at,
        active: proxy.active,
        url: None,
        created_by: None,
        enable_network: proxy.enable_network,
        enable_secrets: proxy.enable_secrets,
        enable_exec: proxy.enable_exec,
        enable_eval: proxy.enable_eval,
        enable_build: proxy.enable_build,
        can_manage_workers: false,
        max_added_workers: 0,
        team: proxy.team.clone(),
        team_display_name: proxy.team_display_name.clone(),
        gradient_ci: proxy.gradient_ci,
        connection,
        live,
        requested_by_admin,
        via: Some(ProxyWorker {
            worker_id: proxy.worker_id.clone(),
            display_name: proxy.display_name.clone(),
        }),
    }
}

pub(crate) fn worker_connection(
    live: &std::collections::HashMap<String, WorkerInfo>,
    failures: Option<&ConnectionFailures>,
    worker_id: &str,
) -> WorkerConnection {
    WorkerConnection {
        connected: live.contains_key(worker_id),
        last_error: failures.and_then(|f| f.last(worker_id)),
    }
}

pub(crate) fn patch_changes_capabilities(body: &PatchWorkerRequest) -> bool {
    [
        body.enable_network,
        body.enable_secrets,
        body.enable_exec,
        body.enable_eval,
        body.enable_build,
        body.can_manage_workers,
    ]
    .iter()
    .any(Option::is_some)
        || body.max_added_workers.is_some()
}

pub(crate) fn patch_changes_worker_fields(body: &PatchWorkerRequest) -> serde_json::Value {
    changed_fields([
        ("active", body.active.is_some()),
        ("display_name", body.display_name.is_some()),
        ("enable_network", body.enable_network.is_some()),
        ("enable_secrets", body.enable_secrets.is_some()),
        ("enable_exec", body.enable_exec.is_some()),
        ("enable_eval", body.enable_eval.is_some()),
        ("enable_build", body.enable_build.is_some()),
        ("can_manage_workers", body.can_manage_workers.is_some()),
        ("max_added_workers", body.max_added_workers.is_some()),
        ("draining", body.draining.is_some()),
    ])
}

pub(crate) fn check_max_added_workers(max_added_workers: Option<i32>) -> WebResult<()> {
    match max_added_workers {
        Some(max) if !MAX_ADDED_WORKERS_RANGE.contains(&max) => {
            Err(SharedRefusal::MaxAddedWorkersOutOfRange.into())
        }
        _ => Ok(()),
    }
}

pub(crate) fn patch_edits_managed_fields(body: &PatchWorkerRequest) -> bool {
    body.display_name.is_some() || patch_changes_capabilities(body)
}

pub(crate) fn encrypt_token(crypt_file: &str, token: &str) -> WebResult<String> {
    gradient_sources::encrypt_secret(crypt_file, token)
        .context("encrypt the worker token")
        .map_err(Into::into)
}

pub(crate) fn encrypt_for_dialing(
    crypt_file: &str,
    url: Option<&str>,
    token: &str,
) -> WebResult<Option<String>> {
    url.filter(|u| !u.trim().is_empty())
        .map(|_| encrypt_token(crypt_file, token))
        .transpose()
}

pub(crate) async fn reauth_project_workers(db: &WebDb, scheduler: &Scheduler, project: ProjectId) {
    match gradient_db::projects::workers::worker_ids_for_project(db, project).await {
        Ok(workers) => {
            for worker_id in &workers {
                scheduler.request_reauth(worker_id).await;
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, project_id = %project, "failed to reauth the project's workers");
        }
    }
}

#[utoipa::path(
    post,
    path = "/projects/{project}/workers",
    operation_id = "registerProjectWorker",
    tag = "workers",
    summary = "Register a worker under a project",
    description = "Register a new worker under this project. A worker ID and a one-time token come from the server. Response data include a NixOS configuration for the worker machine. The token is visible only once.",
    params(ProjectPath),
    request_body = RegisterWorkerRequest,
    responses((status = OK, description = "Worker registered", body = WorkerRegistrationResponse), WebError)
)]
pub async fn post_project_worker(
    ProjectScope {
        project,
        user,
        api_key,
        ..
    }: ProjectScope<Requires<can::ManageWorkers>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    JsonBody(body): JsonBody<RegisterWorkerRequest>,
) -> WebResult<Json<BaseResponse<WorkerRegistrationResponse>>> {
    check_max_added_workers(Some(body.max_added_workers))?;
    if body.enable_secrets {
        require_permission(
            &state.web_db,
            &user,
            api_key.as_ref(),
            project.id,
            Permission::UseSecrets,
        )
        .await?;
    }
    if let Some(url) = body.url.as_deref().filter(|u| !u.trim().is_empty()) {
        gradient_util::http_validation::validate_worker_websocket_url(
            url,
            state.config.proto.allow_worker_urls_on_private_networks,
        )
        .map_err(|e| ProjectRefusal::InvalidWorkerUrl {
            reason: e.to_string(),
        })?;
    }

    let token = crate::endpoints::worker_tokens::issue();
    let registration = make_new_worker_registration_response_with_nixos_config(
        &state.config.server.serve_url,
        &body,
        frontend_page_urls::project_workers_page_url(
            &state.config.server.frontend_url,
            &project.name,
        ),
        project.id,
        token.clone(),
    );
    let worker_id_str = registration.id.clone();

    let token_hash =
        compute_argon2_hash_for_new_password_on_blocking_pool_with_limited_semaphore_permit(
            token.clone(),
        )
        .await?;
    let token_encrypted = encrypt_for_dialing(
        &state.config.secrets.crypt_file,
        body.url.as_deref(),
        &token,
    )?;
    let display_name = body.display_name.trim().to_string();

    gradient_db::worker_registrations::insert(
        &state.web_db,
        MWorkerRegistration {
            id: WorkerRegistrationId::now_v7(),
            peer_id: project.id,
            worker_id: worker_id_str.clone(),
            token_hash,
            token_encrypted,
            url: body.url,
            display_name: display_name.clone(),
            active: true,
            enable_network: body.enable_network,
            enable_secrets: body.enable_secrets,
            enable_exec: body.enable_exec,
            enable_eval: body.enable_eval,
            enable_build: body.enable_build,
            can_manage_workers: body.can_manage_workers,
            max_added_workers: body.max_added_workers,
            created_by: Some(user.id),
            created_at: gradient_types::now(),
            ..Default::default()
        },
    )
    .await?;

    scheduler.request_reauth(&worker_id_str).await;

    if let Err(e) = gradient_ci::unpark_no_workers_for_project(&state.web_db, project.id).await {
        tracing::warn!(
            error = %e,
            project_id = %project.id,
            "failed to unpark no-workers evaluations after worker registration",
        );
    }

    audit
        .write(
            Action::ProjectWorkerRegister,
            EventOwner::project(project.id),
            serde_json::json!({ "worker_id": worker_id_str, "display_name": display_name }),
        )
        .await;
    Ok(ok_json(registration))
}

fn worker_live_for_project(info: &WorkerInfo, project: ProjectId) -> bool {
    info.project_access.contains(&project)
}

pub(crate) fn live_workers(
    workers: Vec<WorkerInfo>,
) -> std::collections::HashMap<String, WorkerInfo> {
    workers.into_iter().map(|w| (w.id.clone(), w)).collect()
}

#[utoipa::path(
    get,
    path = "/projects/{project}/workers",
    operation_id = "listProjectWorkers",
    tag = "workers",
    summary = "List registered workers for a project",
    description = "Return all workers registered under this project (peer). Merge live status from the scheduler for workers that are connected now. Return workers for all teams that share workers with this project (with `team` set and read-only here). The list shows the workers that a proxy added right after the entry of that proxy, even while they wait to reconnect. Each of these entries has `via` with the worker ID and display name of the proxy. Permissions, team and `gradient_ci` come from the proxy. Workers with their own drain make `requested_by_admin` true. Proxy drains only set `live.draining` on workers that proxies add. Set `live` only on connected workers that presented a token for this project during the handshake. Connected workers without `live` accept no jobs for this project until those workers reconnect with a token. Set live fields (`architectures`, `system_features`, and so on) only on buildable workers that sent `WorkerCapabilities`.",
    params(ProjectPath),
    responses((status = OK, description = "Worker list", body = Vec<ProjectWorkerEntry>), WebError)
)]
pub async fn get_project_workers(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        ..
    }: ProjectScope<Member>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<Vec<ProjectWorkerEntry>>>> {
    let manages_workers = user.superuser
        || has_permission(
            &db.web_db,
            user.id,
            project.id,
            Permission::ManageWorkers,
            api_key.as_ref(),
        )
        .await?;

    let failures = manages_workers.then_some(&*scheduler.connection_failures);

    let registrations =
        gradient_db::worker_registrations::of_project(&db.web_db, project.id).await?;

    let live_workers = live_workers(scheduler.all_connected_workers().await.unwrap_or_default());

    let live_for = |worker_id: &str| {
        live_workers
            .get(worker_id)
            .filter(|w| worker_live_for_project(w, project.id))
            .map(WorkerLiveInfo::from)
    };
    let requested_by_admin = |worker_id: &str| scheduler.drained_workers.contains(worker_id);

    let mut entries: Vec<ProjectWorkerEntry> = registrations
        .into_iter()
        .map(|reg| {
            let live = live_for(&reg.worker_id);
            let connection = worker_connection(&live_workers, failures, &reg.worker_id);
            let drained = requested_by_admin(&reg.worker_id);
            build_project_worker_entry_from_registration_row_connection_state_and_live_worker_process_details(reg, connection, live, drained)
        })
        .collect();

    let team_workers =
        gradient_db::teams::workers::team_workers_for_project(&db.web_db, project.id).await?;
    entries.extend(team_workers.into_iter().map(|(team, worker)| {
        let live = live_for(&worker.worker_id);
        let connection = worker_connection(&live_workers, failures, &worker.worker_id);
        let drained = requested_by_admin(&worker.worker_id);
        project_worker_entry_from_team_worker_row_connection_state_and_live_status(
            team, worker, connection, live, drained,
        )
    }));
    let mut entries = insert_workers_after_proxies(
        &db.web_db,
        entries,
        |entry| &entry.worker_id,
        |proxy, worker| {
            let live = live_for(&worker.worker_id);
            let connection = worker_connection(&live_workers, failures, &worker.worker_id);
            let drained = requested_by_admin(&worker.worker_id);
            worker_entry_from_proxy_row(proxy, worker, connection, live, drained)
        },
    )
    .await?;
    if db.config.trust.restrict_listings && !manages_workers {
        for entry in &mut entries {
            entry.url = None;
        }
    }

    Ok(ok_json(entries))
}

#[utoipa::path(
    get,
    path = "/projects/{project}/workers/{worker_id}/metrics",
    operation_id = "getProjectWorkerMetrics",
    tag = "board",
    summary = "Per-worker metrics",
    description = "Live-metric sample time-series (CPU, RAM, disk, upload, download, load), connect/disconnect history, and total assigned-job count for one worker. Project members only, and only for a worker registered in the project or enabled for it as a base worker; the telemetry covers everything the worker did, not only this project's jobs. Also works for workers that a proxy added, even after their removal. Their samples and connection history cover only the time they were connected through a proxy of this project.",
    params(ProjectPath, ("worker_id" = String, Path)),
    responses((status = OK, description = "Worker statistics", body = WorkerMetricsResponse), WebError)
)]
pub async fn get_project_worker_metrics(
    ProjectScope {
        project, params, ..
    }: ProjectScope<Member>,
    state: State<Arc<ServerState>>,
) -> WebResult<Json<BaseResponse<WorkerMetricsResponse>>> {
    let worker_id: String = params.param("worker_id")?;

    let WorkerMetricsPage {
        display_name,
        history_through_proxies,
    } = visible_worker_metrics(&state.web_db, project.id, &worker_id)
        .await?
        .or_not_found(Resource::Worker)?;
    let history_through_proxies = history_through_proxies.as_deref();

    let samples = gradient_db::worker_registrations::latest_resource_samples_by_worker_id(
        &state.web_db,
        &worker_id,
        history_through_proxies,
        2000,
    )
    .await?
    .into_iter()
    .map(WorkerSamplePoint::from)
    .collect();

    let connections = gradient_db::worker_registrations::latest_connections(
        &state.web_db,
        &worker_id,
        history_through_proxies,
        100,
    )
    .await?
    .into_iter()
    .map(WorkerConnectionEntry::from)
    .collect();

    let jobs_dispatched = gradient_db::worker_registrations::dispatched_job_count(
        &state.web_db,
        &worker_id,
        project.id,
    )
    .await?;

    Ok(ok_json(WorkerMetricsResponse {
        display_name,
        worker_id,
        samples,
        connections,
        jobs_dispatched,
    }))
}

struct WorkerMetricsPage {
    display_name: String,
    history_through_proxies: Option<Vec<String>>,
}

async fn visible_worker_metrics(
    db: &WebDb,
    project: ProjectId,
    worker_id: &str,
) -> WebResult<Option<WorkerMetricsPage>> {
    if let Some(display_name) = project_worker_display_name(db, project, worker_id).await? {
        return Ok(Some(WorkerMetricsPage {
            display_name,
            history_through_proxies: None,
        }));
    }
    let display_name = match find_added_worker_in_project(db, project, worker_id).await? {
        Some(added) => Some(added.worker.display_name),
        None => load_visible_worker_names(db, &[worker_id.to_owned()], Some(&[project.into()]))
            .await?
            .remove(worker_id),
    };
    let Some(display_name) = display_name else {
        return Ok(None);
    };
    let proxies = registered_and_shared_worker_ids(db, project).await?;
    Ok(Some(WorkerMetricsPage {
        display_name,
        history_through_proxies: Some(proxies),
    }))
}

async fn usable_worker_name(
    db: &WebDb,
    project: ProjectId,
    worker_id: &str,
) -> WebResult<Option<String>> {
    if let Some(name) = project_worker_display_name(db, project, worker_id).await? {
        return Ok(Some(name));
    }
    Ok(find_added_worker_in_project(db, project, worker_id)
        .await?
        .map(|added| added.worker.display_name))
}

async fn set_added_worker_drain(
    db: &WebDb,
    scheduler: &Scheduler,
    project: ProjectId,
    worker_id: &str,
    body: &PatchWorkerRequest,
) -> WebResult<()> {
    let added = find_added_worker_in_project(db, project, worker_id)
        .await?
        .or_not_found(Resource::WorkerRegistration)?;
    reject_non_draining_added_worker_change(&added.proxy_name, body)?;
    if !is_project_only_worker(db, project, &added.worker.proxy_worker_id).await? {
        return Err(ProjectRefusal::ProjectCannotDrainWorkerOnSharedProxy {
            proxy: added.proxy_name,
        }
        .into());
    }
    match body.draining {
        Some(draining) => start_or_cancel_worker_admin_drain(scheduler, worker_id, draining).await,
        None => Ok(()),
    }
}

fn worker_test_result(connected: bool, authorized_for_project: bool) -> (bool, String) {
    if !connected {
        (false, "worker is not connected".to_string())
    } else if !authorized_for_project {
        (
            false,
            "worker is connected but not authorized for this project".to_string(),
        )
    } else {
        (true, "worker is connected and authorized".to_string())
    }
}

#[utoipa::path(
    post,
    path = "/projects/{project}/workers/{worker_id}/test",
    operation_id = "testProjectWorker",
    tag = "workers",
    summary = "Test worker connectivity and authorization",
    description = "Checks whether the worker is currently connected and whether it has\nsuccessfully authorized for the given project. Useful for\nverifying worker setup without waiting for a real job.",
    params(ProjectPath, ("worker_id" = String, Path)),
    responses((status = OK, description = "Test result", body = WorkerTestResponse), WebError)
)]
pub async fn post_project_worker_test(
    ProjectScope {
        project,
        params,
        db,
        ..
    }: ProjectScope<Requires<can::ManageWorkers>>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<WorkerTestResponse>>> {
    let worker_id: String = params.param("worker_id")?;
    usable_worker_name(&db.web_db, project.id, &worker_id)
        .await?
        .or_not_found(Resource::Worker)?;

    let connected = scheduler.is_worker_connected_anywhere(&worker_id).await?;
    let authorized_for_project = scheduler
        .all_connected_workers()
        .await?
        .iter()
        .any(|worker| worker.id == worker_id && worker.project_access.contains(&project.id));
    let (ok, message) = worker_test_result(connected, authorized_for_project);

    Ok(ok_json(WorkerTestResponse {
        ok,
        connected,
        authorized_for_project,
        message,
    }))
}

#[utoipa::path(
    patch,
    path = "/projects/{project}/workers/{worker_id}",
    operation_id = "patchProjectWorker",
    tag = "workers",
    summary = "Activate or deactivate a worker registration",
    description = "Sets the `active` flag on a worker registration. Deactivating a worker\ntriggers an immediate re-auth request, causing the worker to be disconnected\nif it is currently connected. Active jobs may be aborted.\nA state-managed worker accepts only `active` and answers `409` for other fields.\nThe next server start restores the declared value. A team worker answers `409`;\nit is changed on its team.\nProxy-added workers accept only `draining` and answer other fields with `409`. The admin can only drain one if its proxy is registered only in this project and isn't a team worker. Otherwise the request returns `409`.",
    params(ProjectPath, ("worker_id" = String, Path)),
    request_body = PatchWorkerRequest,
    responses((status = OK, description = "Worker updated", body = String, content_type = "application/json"), WebError)
)]
pub async fn patch_project_worker(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::ManageWorkers>>,
    audit: Audit,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    JsonBody(body): JsonBody<PatchWorkerRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let worker_id: String = params.param("worker_id")?;

    if gradient_db::teams::workers::is_team_worker(&db.web_db, &worker_id).await? {
        return Err(ProjectRefusal::TeamWorkerManagedOnTeamPage.into());
    }
    let Some(reg) = gradient_db::worker_registrations::by_project_and_worker_id(
        &db.web_db, project.id, &worker_id,
    )
    .await?
    else {
        set_added_worker_drain(&db.web_db, &scheduler, project.id, &worker_id, &body).await?;
        if body.draining.is_some() {
            audit
                .write(
                    Action::ProjectWorkerUpdate,
                    EventOwner::project(project.id),
                    serde_json::json!({ "worker_id": worker_id, "fields": ["draining"] }),
                )
                .await;
        }
        return Ok(ok_json(format!("worker '{}' updated", worker_id)));
    };
    if body.draining.is_some() {
        return Err(ProjectRefusal::ProjectWorkerPageCannotDrainWorkerOnSharedMachine.into());
    }

    check_max_added_workers(body.max_added_workers)?;
    if reg.managed && patch_edits_managed_fields(&body) {
        return Err(SharedRefusal::WorkerManagedByState.into());
    }
    if body.enable_secrets == Some(true) && !reg.enable_secrets {
        require_permission(
            &db.web_db,
            &user,
            api_key.as_ref(),
            project.id,
            Permission::UseSecrets,
        )
        .await?;
    }

    let fields = patch_changes_worker_fields(&body);
    let mut active_model: AWorkerRegistration = reg.into();

    if let Some(active) = body.active {
        active_model.active = Set(active);
    }
    if let Some(ref name) = body.display_name {
        active_model.display_name = Set(name.trim().to_string());
    }
    let caps_changed = patch_changes_capabilities(&body);
    if let Some(v) = body.enable_network {
        active_model.enable_network = Set(v);
    }
    if let Some(v) = body.enable_secrets {
        active_model.enable_secrets = Set(v);
    }
    if let Some(v) = body.enable_exec {
        active_model.enable_exec = Set(v);
    }
    if let Some(v) = body.enable_eval {
        active_model.enable_eval = Set(v);
    }
    if let Some(v) = body.enable_build {
        active_model.enable_build = Set(v);
    }
    if let Some(v) = body.can_manage_workers {
        active_model.can_manage_workers = Set(v);
    }
    if let Some(v) = body.max_added_workers {
        active_model.max_added_workers = Set(v);
    }
    gradient_db::rows::update::<EWorkerRegistration, _>(&db.web_db, active_model).await?;

    if body.active.is_some() || caps_changed {
        scheduler.request_reauth(&worker_id).await;
    }

    if (matches!(body.active, Some(true)) || matches!(body.enable_eval, Some(true)))
        && let Err(e) = gradient_ci::unpark_no_workers_for_project(&db.web_db, project.id).await
    {
        tracing::warn!(
            error = %e,
            project_id = %project.id,
            "failed to unpark no-workers evaluations after worker patch",
        );
    }

    audit
        .write(
            Action::ProjectWorkerUpdate,
            EventOwner::project(project.id),
            serde_json::json!({ "worker_id": worker_id, "fields": fields["fields"] }),
        )
        .await;
    Ok(ok_json(format!("worker '{}' updated", worker_id)))
}

#[utoipa::path(
    delete,
    path = "/projects/{project}/workers/{worker_id}",
    operation_id = "deleteProjectWorker",
    tag = "workers",
    summary = "Unregister a worker from a project",
    description = "Removes the worker registration. The worker may still be connected until\nit disconnects naturally - it will not be able to reconnect after that.\nA team worker or a state-managed worker returns `409`. Delete a team worker in its team.\nA worker added by a proxy returns `409`. Remove it on the proxy.",
    params(ProjectPath, ("worker_id" = String, Path)),
    responses((status = OK, description = "Worker unregistered", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_project_worker(
    ProjectScope {
        project,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::ManageWorkers>>,
    audit: Audit,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<String>>> {
    let worker_id: String = params.param("worker_id")?;

    let Some(registration) = gradient_db::worker_registrations::by_project_and_worker_id(
        &db.web_db, project.id, &worker_id,
    )
    .await?
    else {
        if gradient_db::teams::workers::is_team_worker(&db.web_db, &worker_id).await? {
            return Err(ProjectRefusal::TeamWorkerManagedOnTeamPage.into());
        }
        let added = find_added_worker_in_project(&db.web_db, project.id, &worker_id)
            .await?
            .or_not_found(Resource::WorkerRegistration)?;
        return Err(SharedRefusal::WorkerManagedByProxy {
            proxy: added.proxy_name,
        }
        .into());
    };
    if registration.managed {
        return Err(SharedRefusal::WorkerManagedByState.into());
    }

    gradient_db::worker_registrations::delete_by_project_and_worker_id(
        &db.web_db, project.id, &worker_id,
    )
    .await?;

    scheduler.request_reauth(&worker_id).await;
    scheduler.connection_failures.clear(&worker_id);

    audit
        .write(
            Action::ProjectWorkerRegistrationDelete,
            EventOwner::project(project.id),
            serde_json::json!({ "worker_id": worker_id, "display_name": registration.display_name }),
        )
        .await;
    Ok(ok_json(format!("worker '{}' unregistered", worker_id)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_pool::ProjectAccess;
    use gradient_scheduler::connection_failures::ConnectionDirection;
    use gradient_wire::types::GradientCapabilities;
    use std::collections::HashSet;

    fn worker(authorized: Option<Vec<ProjectId>>) -> WorkerInfo {
        WorkerInfo {
            id: "w1".into(),
            capabilities: GradientCapabilities::default(),
            architectures: vec![],
            system_features: vec![],
            max_concurrent_builds: 1,
            assigned_job_count: 0,
            assigned_build_count: 0,
            protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
            draining: false,
            project_access: authorized.map_or(ProjectAccess::AllProjects, |projects| {
                ProjectAccess::OnlyListedProjects(projects.into_iter().collect::<HashSet<_>>())
            }),
            cpu_usage_pct: None,
            ram_free_mb: None,
            ram_without_jobs_mb: None,
            ram_without_jobs_mb_with_only_builds: None,
            disk_space: None,
            ram_total_mb: 0,
            disk_speed_mbps: None,
            upload_speed_mbps: None,
            download_speed_mbps: None,
            zone: None,
            exec: None,
            proxy_worker_id: None,
            manages_workers: false,
            vm_kinds: Vec::new(),
        }
    }

    #[test]
    fn a_dialed_registration_keeps_its_token_readable_for_the_server() {
        let crypt = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(crypt.path(), "a-32-byte-crypt-key-for-the-test").unwrap();
        let path = crypt.path().to_string_lossy().into_owned();

        assert_eq!(encrypt_for_dialing(&path, None, "t1").unwrap(), None);
        let encrypted = encrypt_for_dialing(&path, Some("wss://w.example/proto"), "t1")
            .unwrap()
            .expect("encrypted");
        assert_eq!(
            gradient_sources::decrypt_secret(&path, &encrypted)
                .unwrap()
                .expose(),
            "t1"
        );
    }

    #[test]
    fn an_offline_worker_carries_its_last_failure() {
        let failures = ConnectionFailures::default();
        failures.record(
            "w1",
            ConnectionDirection::Outbound,
            false,
            "dial timed out after 10 s",
        );

        let connection =
            worker_connection(&std::collections::HashMap::new(), Some(&failures), "w1");

        assert!(!connection.connected);
        assert_eq!(
            connection.last_error.map(|e| e.reason),
            Some("dial timed out after 10 s".to_string())
        );
    }

    #[test]
    fn the_entry_flattens_its_connection_state() {
        let entry = ProjectWorkerEntry {
            worker_id: "w1".into(),
            display_name: "Worker 1".into(),
            registered_at: gradient_types::now(),
            active: true,
            url: None,
            created_by: None,
            enable_network: true,
            enable_secrets: true,
            enable_exec: true,
            enable_eval: true,
            enable_build: true,
            can_manage_workers: false,
            max_added_workers: 50,
            team: None,
            team_display_name: None,
            gradient_ci: false,
            connection: WorkerConnection {
                connected: false,
                last_error: None,
            },
            live: None,
            requested_by_admin: false,
            via: None,
        };

        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["connected"], false);
        assert_eq!(json["gradient_ci"], false);
        assert!(json.get("last_error").is_none());
        assert!(json.get("team").is_none());
        assert!(json.get("via").is_none());
    }

    #[test]
    fn restricted_worker_is_live_only_on_authorized_projects() {
        let project_a = ProjectId::now_v7();
        let project_b = ProjectId::now_v7();
        let w = worker(Some(vec![project_a]));
        assert!(worker_live_for_project(&w, project_a));
        assert!(!worker_live_for_project(&w, project_b));
    }

    #[test]
    fn open_worker_is_live_on_any_project() {
        let w = worker(None);
        assert!(worker_live_for_project(&w, ProjectId::now_v7()));
    }

    fn empty_patch() -> PatchWorkerRequest {
        PatchWorkerRequest {
            active: None,
            display_name: None,
            enable_network: None,
            enable_secrets: None,
            enable_exec: None,
            enable_eval: None,
            enable_build: None,
            can_manage_workers: None,
            max_added_workers: None,
            draining: None,
        }
    }

    #[test]
    fn active_only_patch_is_allowed_on_managed_worker() {
        let body = PatchWorkerRequest {
            active: Some(true),
            ..empty_patch()
        };
        assert!(!patch_edits_managed_fields(&body));
        assert!(!patch_edits_managed_fields(&empty_patch()));
    }

    #[test]
    fn editing_name_or_caps_is_rejected_on_managed_worker() {
        for body in [
            PatchWorkerRequest {
                display_name: Some("x".into()),
                ..empty_patch()
            },
            PatchWorkerRequest {
                enable_network: Some(false),
                ..empty_patch()
            },
            PatchWorkerRequest {
                enable_secrets: Some(false),
                ..empty_patch()
            },
            PatchWorkerRequest {
                enable_exec: Some(false),
                ..empty_patch()
            },
            PatchWorkerRequest {
                enable_eval: Some(true),
                ..empty_patch()
            },
            PatchWorkerRequest {
                enable_build: Some(false),
                ..empty_patch()
            },
            PatchWorkerRequest {
                can_manage_workers: Some(true),
                ..empty_patch()
            },
            PatchWorkerRequest {
                max_added_workers: Some(3),
                ..empty_patch()
            },
        ] {
            assert!(patch_edits_managed_fields(&body));
        }
    }

    #[test]
    fn patching_secrets_changes_the_capabilities() {
        let body = PatchWorkerRequest {
            enable_secrets: Some(false),
            ..empty_patch()
        };
        assert!(patch_changes_capabilities(&body));
        assert!(!patch_changes_capabilities(&PatchWorkerRequest {
            active: Some(false),
            display_name: Some("x".into()),
            ..empty_patch()
        }));
    }

    #[test]
    fn worker_test_result_covers_all_states() {
        let (ok, msg) = worker_test_result(false, false);
        assert!(!ok);
        assert_eq!(msg, "worker is not connected");

        let (ok, msg) = worker_test_result(false, true);
        assert!(!ok);
        assert_eq!(msg, "worker is not connected");

        let (ok, msg) = worker_test_result(true, false);
        assert!(!ok);
        assert_eq!(
            msg,
            "worker is connected but not authorized for this project"
        );

        let (ok, msg) = worker_test_result(true, true);
        assert!(ok);
        assert_eq!(msg, "worker is connected and authorized");
    }
}
