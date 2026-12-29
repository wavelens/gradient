/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::api_spec::TeamPath;
use crate::audit::Audit;
use crate::endpoints::admin::workers::start_or_cancel_worker_admin_drain;
use crate::endpoints::projects::workers::{
    PatchWorkerRequest, RegisterWorkerRequest, WorkerConnection, WorkerLiveInfo,
    check_max_added_workers, encrypt_for_dialing, live_workers, patch_changes_worker_fields,
    patch_edits_managed_fields, worker_connection,
};
use crate::endpoints::proxy_workers::{
    find_added_worker_in_team, insert_workers_after_proxies,
    reject_non_draining_added_worker_change,
};
use crate::endpoints::worker_setup::WorkerRegistrationResponse;
use crate::endpoints::worker_setup::make_new_worker_registration_response_with_nixos_config;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::{OptionExt, ok_json};
use crate::password_hashing_and_wrong_sign_in_attempts::compute_argon2_hash_for_new_password_on_blocking_pool_with_limited_semaphore_permit;
use crate::refusal::SharedRefusal;
use crate::resource::Resource;
use crate::scope::{Admin, Member, TeamScope};
use axum::extract::State;
use axum::{Extension, Json};
pub use gradient_api_types::{ProxyWorker, TeamWorkerEntry};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_pool::WorkerInfo;
use gradient_scheduler::Scheduler;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

fn team_worker_entry_from_worker_row_connection_state_live_info_and_admin_request(
    worker: MTeamWorker,
    connection: WorkerConnection,
    live: Option<WorkerLiveInfo>,
    requested_by_admin: bool,
) -> TeamWorkerEntry {
    TeamWorkerEntry {
        worker_id: worker.worker_id,
        display_name: worker.display_name,
        registered_at: worker.created_at,
        active: worker.active,
        managed: worker.managed,
        url: worker.url,
        gradient_ci: worker.gradient_ci,
        enable_network: worker.enable_network,
        enable_secrets: worker.enable_secrets,
        enable_exec: worker.enable_exec,
        enable_eval: worker.enable_eval,
        enable_build: worker.enable_build,
        can_manage_workers: worker.can_manage_workers,
        max_added_workers: worker.max_added_workers,
        connection,
        live,
        requested_by_admin,
        via: None,
    }
}

fn worker_entry_from_proxy_row(
    proxy: &TeamWorkerEntry,
    worker: MProxyAddedWorkers,
    connection: WorkerConnection,
    live: Option<WorkerLiveInfo>,
    requested_by_admin: bool,
) -> TeamWorkerEntry {
    TeamWorkerEntry {
        worker_id: worker.worker_id,
        display_name: worker.display_name,
        registered_at: worker.added_at,
        active: proxy.active,
        managed: proxy.managed,
        url: None,
        gradient_ci: proxy.gradient_ci,
        enable_network: proxy.enable_network,
        enable_secrets: proxy.enable_secrets,
        enable_exec: proxy.enable_exec,
        enable_eval: proxy.enable_eval,
        enable_build: proxy.enable_build,
        can_manage_workers: false,
        max_added_workers: 0,
        connection,
        live,
        requested_by_admin,
        via: Some(ProxyWorker {
            worker_id: proxy.worker_id.clone(),
            display_name: proxy.display_name.clone(),
        }),
    }
}

fn team_worker_live(live: &HashMap<String, WorkerInfo>, worker_id: &str) -> Option<WorkerLiveInfo> {
    live.get(worker_id).map(WorkerLiveInfo::from)
}

pub async fn reauth_team_workers(scheduler: &Scheduler, workers: &[String]) {
    for worker_id in workers {
        scheduler.request_reauth(worker_id).await;
    }
}

async fn granted_projects(db: &WebDb, team: TeamId) -> WebResult<HashSet<ProjectId>> {
    Ok(
        gradient_db::teams::workers::projects_granted_with_workers(db, team)
            .await?
            .into_iter()
            .collect(),
    )
}

async fn team_admin_set_worker_drain(
    db: &WebDb,
    scheduler: &Scheduler,
    team: TeamId,
    worker_id: &str,
    body: &PatchWorkerRequest,
) -> WebResult<()> {
    let added = find_added_worker_in_team(db, team, worker_id)
        .await?
        .or_not_found(Resource::TeamWorker)?;
    reject_non_draining_added_worker_change(&added.proxy_name, body)?;
    match body.draining {
        Some(draining) => start_or_cancel_worker_admin_drain(scheduler, worker_id, draining).await,
        None => Ok(()),
    }
}

#[utoipa::path(
    get,
    path = "/teams/{team}/workers",
    operation_id = "listTeamWorkers",
    tag = "teams",
    summary = "List team workers",
    description = "A team worker serves every project that grants the team its workers. `last_error` is shown to team Admins. Entries of added workers follow the entry of their proxy, even while they wait to reconnect. Each has `via` with the worker ID and display name of the proxy and has the permissions of the proxy. Workers with their own drain make `requested_by_admin` true. Proxy drains only set `live.draining` on workers that proxies add.",
    params(TeamPath),
    responses((status = OK, description = "OK", body = Vec<TeamWorkerEntry>), WebError)
)]
pub async fn get_team_workers(
    TeamScope {
        team,
        role,
        user,
        db,
        ..
    }: TeamScope<Member>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<Vec<TeamWorkerEntry>>>> {
    let failures = (user.superuser || role == Some(TeamRole::Admin))
        .then_some(&*scheduler.connection_failures);
    let live_workers = live_workers(scheduler.all_connected_workers().await.unwrap_or_default());
    let rows = gradient_db::teams::workers::workers_of(&db.web_db, team.id).await?;

    let mut entries = Vec::with_capacity(rows.len());
    for worker in rows {
        let connection = worker_connection(&live_workers, failures, &worker.worker_id);
        let live = team_worker_live(&live_workers, &worker.worker_id);
        let requested_by_admin = scheduler.drained_workers.contains(&worker.worker_id);
        entries.push(
            team_worker_entry_from_worker_row_connection_state_live_info_and_admin_request(
                worker,
                connection,
                live,
                requested_by_admin,
            ),
        );
    }
    let entries = insert_workers_after_proxies(
        &db.web_db,
        entries,
        |entry| &entry.worker_id,
        |proxy, worker| {
            let connection = worker_connection(&live_workers, failures, &worker.worker_id);
            let live = team_worker_live(&live_workers, &worker.worker_id);
            let requested_by_admin = scheduler.drained_workers.contains(&worker.worker_id);
            worker_entry_from_proxy_row(proxy, worker, connection, live, requested_by_admin)
        },
    )
    .await?;

    Ok(ok_json(entries))
}

#[utoipa::path(
    post,
    path = "/teams/{team}/workers",
    operation_id = "registerTeamWorker",
    tag = "teams",
    summary = "Register team worker",
    description = "Requests need admin permissions for the team. The server can generate a worker ID and a one-time token, then send back NixOS configuration for the worker machine. The worker can answer the challenge from the server with `<team id>:<token>` in the peer file.",
    params(TeamPath),
    request_body = RegisterWorkerRequest,
    responses((status = OK, description = "OK", body = WorkerRegistrationResponse), WebError)
)]
pub async fn post_team_worker(
    TeamScope { team, user, .. }: TeamScope<Admin>,
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    JsonBody(body): JsonBody<RegisterWorkerRequest>,
) -> WebResult<Json<BaseResponse<WorkerRegistrationResponse>>> {
    check_max_added_workers(Some(body.max_added_workers))?;
    let token = crate::endpoints::worker_tokens::issue();
    let registration = make_new_worker_registration_response_with_nixos_config(
        &state.config.server.serve_url,
        &body,
        frontend_page_urls::team(&state.config.server.frontend_url, &team.name),
        team.id,
        token.clone(),
    );
    let worker_id = registration.id.clone();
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

    gradient_db::teams::workers::register(
        &state.web_db,
        MTeamWorker {
            id: TeamWorkerId::now_v7(),
            team: team.id,
            worker_id: worker_id.clone(),
            token_hash,
            token_encrypted,
            url: body.url,
            display_name: body.display_name.trim().to_string(),
            gradient_ci: false,
            can_manage_workers: body.can_manage_workers,
            max_added_workers: body.max_added_workers,
            enable_network: body.enable_network,
            enable_secrets: body.enable_secrets,
            enable_exec: body.enable_exec,
            enable_eval: body.enable_eval,
            enable_build: body.enable_build,
            active: true,
            managed: false,
            created_by: Some(user.id),
            created_at: gradient_types::now(),
            host_name: None,
        },
    )
    .await?;

    scheduler.request_reauth(&worker_id).await;
    for project in granted_projects(&state.web_db, team.id).await? {
        if let Err(e) = gradient_ci::unpark_no_workers_for_project(&state.web_db, project).await {
            tracing::warn!(error = %e, project_id = %project, "failed to unpark evaluations after a team worker registration");
        }
    }

    audit
        .write(
            Action::TeamWorkerCreate,
            EventOwner::team(team.id),
            serde_json::json!({ "team_id": team.id.to_string(), "worker_id": worker_id }),
        )
        .await;

    Ok(ok_json(registration))
}

#[utoipa::path(
    patch,
    path = "/teams/{team}/workers/{worker_id}",
    operation_id = "patchTeamWorker",
    tag = "teams",
    summary = "Change team worker",
    description = "Requests require admin permission for the team. Disabling a worker can abort jobs of that worker that run in granted projects. `draining` can start a drain or cancel a drain. The worker can accept no new jobs and can finish jobs in progress. Workers added by a proxy accept only `draining` and return `409` for other fields.",
    params(TeamPath, ("worker_id" = String, Path)),
    request_body = PatchWorkerRequest,
    responses((status = OK, description = "OK", body = String, content_type = "application/json"), WebError)
)]
pub async fn patch_team_worker(
    TeamScope {
        team, db, params, ..
    }: TeamScope<Admin>,
    audit: Audit,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    JsonBody(body): JsonBody<PatchWorkerRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let worker_id: String = params.param("worker_id")?;
    let fields = patch_changes_worker_fields(&body);

    let Some(worker) =
        gradient_db::teams::workers::worker_of_team(&db.web_db, team.id, &worker_id).await?
    else {
        team_admin_set_worker_drain(&db.web_db, &scheduler, team.id, &worker_id, &body).await?;
        if body.draining.is_some() {
            audit
                .write(
                    Action::TeamWorkerUpdate,
                    EventOwner::team(team.id),
                    serde_json::json!({
                        "team_id": team.id.to_string(),
                        "worker_id": worker_id,
                        "fields": fields["fields"],
                    }),
                )
                .await;
        }
        return Ok(ok_json("ok".to_string()));
    };
    check_max_added_workers(body.max_added_workers)?;
    if worker.managed && patch_edits_managed_fields(&body) {
        return Err(SharedRefusal::WorkerManagedByState.into());
    }

    let mut active: ATeamWorker = worker.into();
    if let Some(value) = body.active {
        active.active = Set(value);
    }
    if let Some(name) = body.display_name {
        active.display_name = Set(name.trim().to_string());
    }
    if let Some(value) = body.enable_network {
        active.enable_network = Set(value);
    }
    if let Some(value) = body.enable_secrets {
        active.enable_secrets = Set(value);
    }
    if let Some(value) = body.enable_exec {
        active.enable_exec = Set(value);
    }
    if let Some(value) = body.enable_eval {
        active.enable_eval = Set(value);
    }
    if let Some(value) = body.enable_build {
        active.enable_build = Set(value);
    }
    if let Some(value) = body.can_manage_workers {
        active.can_manage_workers = Set(value);
    }
    if let Some(value) = body.max_added_workers {
        active.max_added_workers = Set(value);
    }
    gradient_db::teams::workers::update(&db.web_db, active).await?;

    reauth_team_workers(&scheduler, std::slice::from_ref(&worker_id)).await;
    if let Some(draining) = body.draining {
        start_or_cancel_worker_admin_drain(&scheduler, &worker_id, draining).await?;
    }

    audit
        .write(
            Action::TeamWorkerUpdate,
            EventOwner::team(team.id),
            serde_json::json!({
                "team_id": team.id.to_string(),
                "worker_id": worker_id,
                "fields": fields["fields"],
            }),
        )
        .await;

    Ok(ok_json("ok".to_string()))
}

#[utoipa::path(
    delete,
    path = "/teams/{team}/workers/{worker_id}",
    operation_id = "deleteTeamWorker",
    tag = "teams",
    summary = "Delete team worker",
    description = "Needs Admin in the team. A worker added by a proxy returns `409`. Remove it on the proxy.",
    params(TeamPath, ("worker_id" = String, Path)),
    responses((status = OK, description = "OK", body = String, content_type = "application/json"), WebError)
)]
pub async fn delete_team_worker(
    TeamScope {
        team, db, params, ..
    }: TeamScope<Admin>,
    audit: Audit,
    Extension(scheduler): Extension<Arc<Scheduler>>,
) -> WebResult<Json<BaseResponse<String>>> {
    let worker_id: String = params.param("worker_id")?;

    let Some(worker) =
        gradient_db::teams::workers::worker_of_team(&db.web_db, team.id, &worker_id).await?
    else {
        let added = find_added_worker_in_team(&db.web_db, team.id, &worker_id)
            .await?
            .or_not_found(Resource::TeamWorker)?;
        return Err(SharedRefusal::WorkerManagedByProxy {
            proxy: added.proxy_name,
        }
        .into());
    };
    if worker.managed && worker.host_name.is_none() {
        return Err(SharedRefusal::WorkerManagedByState.into());
    }

    gradient_db::teams::workers::unregister(&db.web_db, worker).await?;
    reauth_team_workers(&scheduler, std::slice::from_ref(&worker_id)).await;
    scheduler.connection_failures.clear(&worker_id);

    audit
        .write(
            Action::TeamWorkerDelete,
            EventOwner::team(team.id),
            serde_json::json!({ "team_id": team.id.to_string(), "worker_id": worker_id }),
        )
        .await;

    Ok(ok_json(format!("worker '{}' unregistered", worker_id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connected(id: &str) -> WorkerInfo {
        WorkerInfo {
            id: id.into(),
            capabilities: Default::default(),
            architectures: vec!["x86_64-linux".into()],
            system_features: vec!["kvm".into()],
            max_concurrent_builds: 4,
            assigned_job_count: 0,
            assigned_build_count: 0,
            protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
            draining: false,
            project_access: gradient_pool::ProjectAccess::AllProjects,
            cpu_usage_pct: None,
            ram_free_mb: None,
            ram_without_jobs_mb: None,
            ram_without_jobs_mb_with_only_builds: None,
            disk_space: None,
            ram_total_mb: 16384,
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
    fn connected_team_worker_lists_live_capabilities() {
        let live = live_workers(vec![connected("w1")]);
        let info = team_worker_live(&live, "w1").expect("connected worker has live details");
        let json = serde_json::to_value(&info).expect("serializes");
        assert_eq!(json["architectures"], serde_json::json!(["x86_64-linux"]));
        assert_eq!(json["system_features"], serde_json::json!(["kvm"]));
        assert_eq!(json["max_concurrent_builds"], 4);
        assert_eq!(json["ram_total_mb"], 16384);
    }

    #[test]
    fn disconnected_team_worker_has_no_live() {
        let live = live_workers(vec![connected("w1")]);
        assert!(team_worker_live(&live, "w2").is_none());
    }
}
