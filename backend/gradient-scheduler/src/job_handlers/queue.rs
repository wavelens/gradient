/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use crate::Scheduler;
use crate::actor::{EnqueueManyEntry, SchedulerMsg};
use crate::cluster::Route;
use crate::jobs::{PendingComputeJob, PendingEvalJob, PendingJob};
use gradient_entity::store_path_mapping::StorePathMapper;
use gradient_types::ids::ProjectId;
use gradient_wire::types::GradientCapabilities;
use tracing::warn;

impl Scheduler {
    pub async fn resolve_project_store_path_mapping(
        &self,
        project: ProjectId,
    ) -> Option<StorePathMapper> {
        self.db
            .project_mapper(project)
            .await
            .inspect_err(|error| warn!(%project, %error, "The scheduler can't map the store paths for the project. Its pending jobs keep the unmapped probe words for scoring."))
            .ok()
    }

    pub async fn resolve_store_path_mappers_for_projects(
        &self,
        projects: impl IntoIterator<Item = ProjectId>,
    ) -> HashMap<ProjectId, StorePathMapper> {
        let mut mappers = HashMap::new();
        for project in projects {
            if mappers.contains_key(&project) {
                continue;
            }
            if let Some(mapper) = self.resolve_project_store_path_mapping(project).await {
                mappers.insert(project, mapper);
            }
        }
        mappers
    }

    pub async fn enqueue_eval_job(
        &self,
        job_id: String,
        job: PendingEvalJob,
    ) -> anyhow::Result<()> {
        self.call(|reply| SchedulerMsg::Enqueue {
            job_id,
            job: PendingJob::Eval(job),
            reply,
        })
        .await
    }

    pub(crate) async fn enqueue_routed(
        &self,
        route: Route,
        key: String,
        job: PendingJob,
    ) -> anyhow::Result<()> {
        self.enqueue_many_routed(vec![(route, key, job)]).await
    }

    pub(crate) async fn enqueue_many_routed(
        &self,
        routed: Vec<(Route, String, PendingJob)>,
    ) -> anyhow::Result<()> {
        let mut entries = Vec::new();
        let mut withdraw_job_ids = Vec::new();
        let mut dead_jobs = Vec::new();
        for (route, key, job) in routed {
            if matches!(route, Route::Held | Route::Dead) && matches!(job, PendingJob::Compute(_)) {
                withdraw_job_ids.push(key.clone());
            }
            match route {
                Route::Single => entries.push(EnqueueManyEntry {
                    key,
                    job,
                    member_of: None,
                }),
                Route::Member(of) => entries.push(EnqueueManyEntry {
                    key,
                    job,
                    member_of: Some(*of),
                }),
                Route::Held => {}
                Route::Dead => dead_jobs.push((key, job)),
            }
        }
        if !entries.is_empty() || !withdraw_job_ids.is_empty() {
            self.call(|reply| SchedulerMsg::EnqueueMany {
                entries,
                withdraw_job_ids,
                reply,
            })
            .await?;
        }
        let failure = crate::cluster::Failure {
            error: "its cluster job failed or was aborted".into(),
            kind: gradient_wire::types::BuildFailureKind::Aborted,
            missing_paths: Vec::new(),
        };
        for (key, job) in dead_jobs {
            if let Err(error) = self.settle_failed(job, &failure, None).await {
                warn!(%key, %error, "The scheduler did not settle a job. The cluster job for that job had failed or aborted.");
            }
        }
        Ok(())
    }

    pub async fn cluster_snapshot(&self) -> crate::cluster::ClusterSnapshot {
        self.call(|reply| SchedulerMsg::ClusterSnapshot { reply })
            .await
            .unwrap_or_default()
    }

    pub async fn enqueue_build_job(
        &self,
        job_id: String,
        job: PendingComputeJob,
    ) -> anyhow::Result<()> {
        self.call(|reply| SchedulerMsg::Enqueue {
            job_id,
            job: PendingJob::Compute(job),
            reply,
        })
        .await
    }

    pub async fn worker_gradient_caps(&self, worker_id: &str) -> Option<GradientCapabilities> {
        let worker = worker_id.to_owned();
        self.call(|reply| SchedulerMsg::WorkerCaps { worker, reply })
            .await
            .ok()
            .flatten()
    }

    pub async fn has_idle_eval_only_worker(&self, fetch_needs_secrets: bool) -> bool {
        self.call(|reply| SchedulerMsg::HasIdleEvalOnlyWorker {
            fetch_needs_secrets,
            reply,
        })
        .await
        .unwrap_or(false)
    }
}
