/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gradient_db::WorkerDb;
use gradient_db::exec_jobs::dispatch::{self, ExecDispatchRow};
use gradient_db::exec_jobs::program_closure;
use gradient_entity::{derivation, derivation_output};
use gradient_graph::Transition;
use gradient_pool::{WorkerCaps, WorkerInfo};
use gradient_types::exec::{ExecDefaults, ExecSpec};
use gradient_types::ids::DerivationId;
use gradient_types::{ExecJobId, ProjectId};
use gradient_util::supervision::{Pass, PassError};
use gradient_wire::types::{JobKind, RequiredPath};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use tracing::{debug, error, warn};

use crate::Scheduler;
use crate::buildability::exec_waiting_reason;
use crate::cluster::Membership;
use crate::exec_secrets::{SecretResolutionError, resolve_secret_names, secret_refusal};
use crate::jobs::{ExecAssignment, PendingExecJob, PendingJob, exec_job_key};
use crate::missing_download_paths::build_pending_job_shared_inputs_from_stored_path_and_cache_info_pairs_with_optional_project_store_path_mapping;
use crate::unplaceable_exec_jobs::unplaceable_job_message;
use gradient_entity::store_path_mapping::StorePathMapper;

pub(crate) struct ExecDispatch {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for ExecDispatch {
    const NAME: &'static str = "exec-dispatch";
    const BUDGET: Duration = super::ASSIGN_BUDGET;

    fn period(&self) -> Duration {
        super::ASSIGN_TICK
    }

    async fn run(&self) -> Result<(), PassError> {
        assign_exec_jobs(&self.scheduler).await.map_err(Into::into)
    }
}

#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn assign_exec_jobs(scheduler: &Scheduler) -> anyhow::Result<()> {
    if scheduler.draining.is_draining().await {
        return Ok(());
    }

    scheduler
        .graph
        .transition(Transition::SettleExecJobs)
        .await?;
    let rows = dispatch::queued_untracked(&scheduler.db.worker_db).await?;
    let queued: HashSet<ExecJobId> = rows.iter().map(|row| row.job.id).collect();
    scheduler.unplaceable_exec_jobs.retain(&queued);
    scheduler
        .remove_matching_pending_jobs(
            JobKind::Exec,
            move |job| matches!(job, PendingJob::Exec(exec) if !queued.contains(&exec.exec_job)),
        )
        .await;
    let keys: Vec<String> = rows.iter().map(|row| exec_job_key(row.job.id)).collect();
    let untracked: HashSet<String> = scheduler.untracked(keys).await.into_iter().collect();
    let workers_by_instance = scheduler.workers_by_instance().await?;
    let api_url = scheduler.db.config.server.serve_url.clone();
    let program_outputs = DerivationPathAndOutputPathsByDerivationId::load(
        &scheduler.db.worker_db,
        rows.iter()
            .filter(|row| untracked.contains(&exec_job_key(row.job.id))),
    )
    .await?;
    let new_rows: Vec<&ExecDispatchRow> = rows
        .iter()
        .filter(|row| untracked.contains(&exec_job_key(row.job.id)))
        .filter(|row| program_outputs.refusal(row, None).is_none())
        .collect();
    let closures = ProgramClosures::load(&scheduler.db.worker_db, new_rows.iter().copied()).await?;
    let new_ids: Vec<ExecJobId> = new_rows.iter().map(|row| row.job.id).collect();
    let membership = Membership::load(&scheduler.db.worker_db, &[], &[], &new_ids).await?;
    let now = gradient_types::now();

    for row in rows {
        let key = exec_job_key(row.job.id);
        let tracked = !untracked.contains(&key);
        if !tracked && program_outputs.refusal(&row, None).is_some() {
            let mapper = scheduler
                .resolve_project_store_path_mapping(row.project)
                .await;
            if let Some(refusal) = program_outputs.refusal(&row, mapper.as_ref()) {
                fail_queued_job(scheduler, &row, &key, false, refusal).await?;
                continue;
            }
        }
        let Some(pending) = queued_job(scheduler, &row, &key, tracked, &api_url, &closures).await?
        else {
            continue;
        };
        let project_workers: Vec<WorkerInfo> = workers_by_instance
            .iter()
            .flatten()
            .filter(|w| serves_project(w, row.project))
            .cloned()
            .collect();
        let requirement = pending
            .spec
            .requirement_on(&pending.architecture, &ExecDefaults::default());
        let secret_refusal = secret_refusal(
            &requirement,
            &pending.secrets,
            &project_workers,
            row.project,
        );
        if let Some(refusal @ SecretResolutionError::TwoSources { .. }) = &secret_refusal {
            fail_queued_job(scheduler, &row, &key, tracked, refusal.to_string()).await?;
            continue;
        }

        let caps_by_instance: Vec<Vec<WorkerCaps>> = workers_by_instance
            .iter()
            .map(|workers| {
                workers
                    .iter()
                    .filter(|w| serves_project(w, row.project))
                    .map(caps_of)
                    .collect()
            })
            .collect();
        let reason = exec_waiting_reason(&pending, &caps_by_instance);
        if let Some(message) = scheduler.unplaceable_exec_jobs.overdue(
            row.job.id,
            unplaceable_job_message(
                secret_refusal.as_ref(),
                reason.as_ref(),
                row.wait_for_workers,
            ),
            now,
        ) {
            fail_queued_job(scheduler, &row, &key, tracked, message).await?;
            continue;
        }
        dispatch::set_waiting_reason(&scheduler.db.worker_db, row.job.id, reason.as_ref()).await?;

        if tracked {
            continue;
        }
        if let Err(e) = scheduler
            .enqueue_routed(
                membership.route(&key),
                key.clone(),
                PendingJob::Exec(Box::new(pending)),
            )
            .await
        {
            error!(error = %e, %key, "enqueueing an exec job failed");
            continue;
        }
        debug!(%key, "exec job enqueued");
    }

    scheduler.refresh_pre_warm().await;
    Ok(())
}

pub(crate) fn caps_of(worker: &WorkerInfo) -> WorkerCaps {
    WorkerCaps {
        architectures: worker.architectures.clone(),
        system_features: worker.system_features.clone(),
        capabilities: worker.capabilities.clone(),
        exec: worker.exec.clone(),
        zone: worker.zone.clone(),
        proxy_worker_id: worker.proxy_worker_id.clone(),
        manages_workers: worker.manages_workers,
        ..WorkerCaps::default()
    }
}

pub(crate) fn serves_project(worker: &WorkerInfo, project: ProjectId) -> bool {
    !worker.draining && worker.project_access.contains(&project)
}

struct DerivationPathAndOutputPathsByDerivationId(HashMap<DerivationId, (String, Vec<String>)>);

impl DerivationPathAndOutputPathsByDerivationId {
    async fn load<'a>(
        db: &WorkerDb,
        rows: impl Iterator<Item = &'a ExecDispatchRow>,
    ) -> anyhow::Result<Self> {
        let ids: Vec<DerivationId> = rows
            .map(|row| row.job.program_derivation)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if ids.is_empty() {
            return Ok(Self(HashMap::new()));
        }

        let mut by_derivation: HashMap<DerivationId, (String, Vec<String>)> =
            derivation::Entity::find()
                .filter(derivation::Column::Id.is_in(ids.clone()))
                .all(db)
                .await?
                .into_iter()
                .map(|d| (d.id, (d.store_path(), Vec::new())))
                .collect();
        let outputs = derivation_output::Entity::find()
            .filter(derivation_output::Column::Derivation.is_in(ids))
            .all(db)
            .await?;
        for output in outputs {
            if let (Some(path), Some((_, paths))) = (
                output.store_path(),
                by_derivation.get_mut(&output.derivation),
            ) {
                paths.push(path.full());
            }
        }

        Ok(Self(by_derivation))
    }

    fn refusal(&self, row: &ExecDispatchRow, mapper: Option<&StorePathMapper>) -> Option<String> {
        let program = serde_json::from_value::<ExecSpec>(row.job.spec.clone())
            .ok()?
            .program;
        let (derivation, outputs) = self.0.get(&row.job.program_derivation)?;
        let root = store_root(&program);
        let bound = outputs
            .iter()
            .any(|output| root.as_deref() == Some(output.as_str()));
        (!bound).then(|| match mapper {
            Some(mapper) => format!(
                "program {} is not inside an output of derivation {}",
                mapper.outbound_if_store_path(&program),
                mapper.outbound_if_store_path(derivation),
            ),
            None => {
                "the program for this exec job is not inside an output of its derivation".into()
            }
        })
    }
}

#[derive(Default)]
pub(crate) struct ProgramClosures(HashMap<String, Vec<RequiredPath>>);

impl ProgramClosures {
    async fn load<'a>(
        db: &WorkerDb,
        rows: impl Iterator<Item = &'a ExecDispatchRow>,
    ) -> anyhow::Result<Self> {
        let mut closures = HashMap::new();
        let roots: HashSet<String> = rows.flat_map(row_roots).collect();
        for root in roots {
            let paths = program_closure(db, std::slice::from_ref(&root)).await?;
            closures.insert(root, paths);
        }

        Ok(Self(closures))
    }

    fn required_paths(&self, roots: Vec<String>) -> Vec<RequiredPath> {
        let mut seen = HashSet::new();
        roots
            .into_iter()
            .flat_map(|root| match self.0.get(&root) {
                Some(closure) => closure.clone(),
                None => vec![RequiredPath {
                    path: root,
                    cache_info: None,
                }],
            })
            .filter(|path| seen.insert(path.path.clone()))
            .collect()
    }
}

async fn queued_job(
    scheduler: &Scheduler,
    row: &ExecDispatchRow,
    key: &str,
    tracked: bool,
    api_url: &str,
    closures: &ProgramClosures,
) -> anyhow::Result<Option<PendingExecJob>> {
    if tracked {
        return Ok(match scheduler.pending_job(key).await {
            Some(PendingJob::Exec(pending)) => Some(*pending),
            _ => None,
        });
    }

    let mapper = scheduler
        .resolve_project_store_path_mapping(row.project)
        .await;
    let Some(mut pending) = pending_exec_job(row, api_url, closures, mapper.as_ref()) else {
        return Ok(None);
    };
    let db = &scheduler.db;
    if !pending.allows_project_credentials_and_privileged_actions
        && pending.spec.requests_worker_customization()
    {
        let refusal = SecretResolutionError::ProjectHostMountsDevicesAndImagesNotAllowedForUnapprovedForkPullRequest;
        fail_queued_job(scheduler, row, key, false, refusal.to_string()).await?;
        return Ok(None);
    }
    match resolve_secret_names(
        &db.worker_db,
        &db.config,
        row.project,
        &pending.spec,
        pending.allows_project_credentials_and_privileged_actions,
    )
    .await
    {
        Ok(names) => {
            pending.secrets = names;
            Ok(Some(pending))
        }
        Err(SecretResolutionError::Database(error)) => {
            warn!(%error, %key, "secret names of an exec job not read; the next pass reads them again");
            Ok(None)
        }
        Err(refusal) => {
            fail_queued_job(scheduler, row, key, false, refusal.to_string()).await?;
            Ok(None)
        }
    }
}

async fn fail_queued_job(
    scheduler: &Scheduler,
    row: &ExecDispatchRow,
    key: &str,
    tracked: bool,
    message: String,
) -> anyhow::Result<()> {
    debug!(%key, %message, "exec job fails before dispatch");
    scheduler
        .graph
        .transition(Transition::FailExecJob {
            exec_job: row.job.id,
            message,
        })
        .await?;
    if tracked {
        scheduler
            .cancel_jobs(row.job.evaluation, vec![key.to_owned()])
            .await;
    }

    Ok(())
}

fn row_roots(row: &ExecDispatchRow) -> Vec<String> {
    serde_json::from_value::<ExecSpec>(row.job.spec.clone())
        .map(|spec| exec_roots(&spec, row))
        .unwrap_or_default()
}

fn exec_roots(spec: &ExecSpec, row: &ExecDispatchRow) -> Vec<String> {
    store_root(&spec.program)
        .into_iter()
        .chain(row.image_path.clone())
        .chain(store_root(&row.repository))
        .collect()
}

pub(crate) fn pending_exec_job(
    row: &ExecDispatchRow,
    api_url: &str,
    closures: &ProgramClosures,
    mapper: Option<&StorePathMapper>,
) -> Option<PendingExecJob> {
    let spec: ExecSpec = match serde_json::from_value(row.job.spec.clone()) {
        Ok(spec) => spec,
        Err(e) => {
            warn!(error = %e, exec_job = %row.job.id, "exec spec does not decode; job skipped");
            return None;
        }
    };
    let required_paths = closures.required_paths(exec_roots(&spec, row));
    let inputs = build_pending_job_shared_inputs_from_stored_path_and_cache_info_pairs_with_optional_project_store_path_mapping(
        mapper,
        required_paths.iter().map(|required| {
            (
                required.path.as_str(),
                required.cache_info.as_ref(),
            )
        }),
    );
    let now = gradient_types::now();
    Some(PendingExecJob {
        exec_job: row.job.id,
        node_index: row.node_index,
        evaluation_id: row.job.evaluation,
        project_id: row.project,
        task_id: row.task,
        project_name: row.project_name.clone(),
        task_name: row.task_name.clone(),
        parent_job: row.parent_job,
        entry_point: row.entry_point.clone(),
        repository: row.repository.clone(),
        commit: row.commit.clone(),
        source_repository_commit: row.source_repository_commit.clone(),
        architecture: row.architecture.clone(),
        image_path: row.image_path.clone(),
        retries_left: u32::try_from(row.job.retries_left).unwrap_or(0),
        keep_vm_running: row.job.keep_vm_running,
        attempts_done: u32::try_from(row.attempts_done).unwrap_or(0),
        last_phase: row.last_phase.clone(),
        shared_direct_input_store_paths_with_probe_words_and_nar_sizes: inputs,
        queued_at: row.job.created_at,
        ready_at: now,
        rescore_count: 0,
        api_url: api_url.to_owned(),
        assignment: row.open_attempt.map(|open| ExecAssignment {
            exec_job: row.job.id,
            attempt: open.id,
            number: u32::try_from(open.number).unwrap_or(0),
            retries_cap: u32::try_from(row.job.retries_left).unwrap_or(0),
            token_hash: String::new(),
            token_expires_at: chrono::NaiveDateTime::default(),
            master_port: None,
        }),
        secrets: Default::default(),
        allows_project_credentials_and_privileged_actions: row
            .allows_project_credentials_and_privileged_actions,
        spec,
    })
}

fn store_root(path: &str) -> Option<String> {
    let name = path.strip_prefix("/nix/store/")?.split('/').next()?;
    Some(format!("/nix/store/{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_requires_its_store_path() {
        assert_eq!(
            store_root("/nix/store/aaaa-train/bin/train").as_deref(),
            Some("/nix/store/aaaa-train")
        );
        assert_eq!(store_root("/bin/sh"), None);
    }

    #[test]
    fn test_exec_job_program_outside_derivation_outputs_failure_names_original_paths_with_rotated_mapping()
     {
        use gradient_entity::RotatedHashMapping;
        use gradient_entity::exec_job::{self, ExecJobStatus};
        use gradient_entity::{EXAMPLE_ORIGINAL_HASH as O, EXAMPLE_STORED_HASH as S};
        use gradient_types::ids::{CacheId, EntryPointId, EvaluationId, TaskId};

        let derivation = DerivationId::now_v7();
        let outputs = DerivationPathAndOutputPathsByDerivationId(HashMap::from([(
            derivation,
            (
                format!("/nix/store/{S}-app.drv"),
                vec![format!("/nix/store/{S}-app")],
            ),
        )]));
        let spec = ExecSpec {
            program: format!("/nix/store/{S}-other/bin/app"),
            ..Default::default()
        };
        let row = ExecDispatchRow {
            job: exec_job::Model {
                id: ExecJobId::now_v7(),
                evaluation: EvaluationId::now_v7(),
                entry_point: EntryPointId::now_v7(),
                program_derivation: derivation,
                image_derivation: None,
                requirement: serde_json::Value::Null,
                spec: serde_json::to_value(spec).unwrap(),
                retries_left: 0,
                status: ExecJobStatus::Queued,
                waiting_reason: None,
                message: None,
                created_at: gradient_types::now(),
                started_at: None,
                finished_at: None,
                node_index: 0,
                keep_vm_running: false,
                abort_requested_at: None,
                attempts_before_run: 0,
                program_exit_code: None,
                waits_for_manual_start: false,
                waits_for_entry_points: Vec::new(),
            },
            node_index: 0,
            entry_point: "app".into(),
            task: TaskId::now_v7(),
            wait_for_workers: false,
            source_repository_commit: None,
            project: ProjectId::now_v7(),
            project_name: "p".into(),
            task_name: "t".into(),
            parent_job: None,
            repository: String::new(),
            commit: String::new(),
            architecture: "x86_64-linux".into(),
            image_path: None,
            attempts_done: 0,
            last_phase: None,
            open_attempt: None,
            allows_project_credentials_and_privileged_actions: false,
        };
        let mapper = StorePathMapper::for_cache(Arc::new(RotatedHashMapping), CacheId::nil());

        let refusal = outputs.refusal(&row, Some(&mapper)).unwrap();

        assert_eq!(refusal.matches(O).count(), 2, "{refusal}");
        assert!(!refusal.contains(S), "{refusal}");
    }
}
