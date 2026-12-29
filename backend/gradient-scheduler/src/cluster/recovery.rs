/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use anyhow::Result;
use gradient_db::eval_reports::{drop_eval_reports, drop_reported_eval_stats};
use gradient_db::eval_shards::{delete_eval_plan, load_twice_lost_shards};
use gradient_db::status::BuildRefusal;
use gradient_graph::Transition;
use gradient_pool::session_port::SessionSignal;
use gradient_types::ids::{ClusterAttemptId, ClusterJobId, DispatchedJobId, EvaluationId};
use gradient_wire::types::BuildFailureKind;
use sea_orm::{DbErr, TransactionTrait};
use tracing::warn;

use super::settlement::*;
use crate::Scheduler;
use crate::actor::{Released, SchedulerMsg};
use crate::build::set_active_evaluation_waiting;
use crate::jobs::{PendingJob, parse_eval_job_key};

impl Scheduler {
    pub(crate) async fn on_cluster_member_closed(
        &self,
        job_id: &str,
        report: MemberReport,
    ) -> Result<()> {
        let planned = self.split_member_closed(job_id, &report).await;
        let recorded = self.cluster.book.record(job_id, report, planned).await;
        match recorded {
            Recorded::Held | Recorded::Deferred => Ok(()),
            Recorded::NotMember(report) => self.settle_single(report).await,
            Recorded::Preparing {
                attempt,
                worker,
                assignment_id,
                report,
            } => {
                if let MemberReport::Completed { job, .. }
                | MemberReport::Failed { job, .. }
                | MemberReport::Lost { job, .. } = report
                    && !matches!(job, PendingJob::Exec(_))
                {
                    self.return_member(&worker, job_id, assignment_id, job, attempt)
                        .await;
                }
                self.fail_prepare(attempt).await;
                Ok(())
            }
            Recorded::Decided(attempt, fate) => self.resolve_attempt(attempt, fate).await,
            Recorded::Late(resolution, report)
                if matches!(report.job(), Some(PendingJob::Exec(_))) =>
            {
                self.send_late_report_exec_node_attempt_close_transition(resolution, report)
                    .await;
                Ok(())
            }
            Recorded::Late(resolution, report) => {
                self.apply(vec![dispose(resolution, report)]).await;
                Ok(())
            }
        }
    }

    /// A failed database write is leaving the verdict in the book. The cluster-dispatch pass is
    /// retrying it.
    pub(crate) async fn resolve_attempt(
        &self,
        attempt: ClusterAttemptId,
        fate: Fate,
    ) -> Result<()> {
        let Some(cluster) = self.cluster.book.begin_resolving(attempt).await else {
            return Ok(());
        };
        self.write_queued_job_timelines().await;
        let resolution = match self
            .close_attempt_in_transaction(attempt, cluster, fate)
            .await
        {
            Ok(resolution) => resolution,
            Err(e) => {
                self.cluster.book.abort_resolving(attempt).await;
                return Err(e.into());
            }
        };
        let exec = self.cluster.book.is_exec(attempt).await;
        let (mut reports, survivors) = self.cluster.book.drain(attempt, resolution).await;
        if exec {
            let survivors = self.abort_survivors(attempt, &survivors).await;
            self.apply_exec_cluster(resolution, reports, survivors)
                .await;
            return Ok(());
        }
        if resolution.split && resolution.fate == Fate::Fail {
            reports.sort_by_key(|report| !report.is_permanent_failure());
        }
        let completion = split_completion(resolution, &reports);
        let mut dispositions: Vec<Disposition> = reports
            .into_iter()
            .map(|r| dispose(resolution, r))
            .chain(completion)
            .collect();
        for job in self.abort_survivors(attempt, &survivors).await {
            dispositions.push(dispose(
                resolution,
                MemberReport::Aborted { job: Some(job) },
            ));
        }
        if resolution.fate == Fate::RequeueWhole {
            self.cluster.book.take(attempt).await;
        }
        self.apply(dispositions).await;
        self.build_kick.kick();

        Ok(())
    }

    async fn close_attempt_in_transaction(
        &self,
        attempt: ClusterAttemptId,
        cluster: ClusterJobId,
        fate: Fate,
    ) -> Result<Resolution, DbErr> {
        let fate = self.correct_split_fate(attempt, fate).await?;
        let split_plan_deleted = fate == Fate::Retry
            && self
                .delete_split_plan_after_dropped_first_result(attempt)
                .await?;
        let split = self.cluster.book.split(attempt).await;
        let reports = self.cluster.book.member_reports(attempt).await;

        let txn = Arc::new(self.db.worker_db.begin().await?);
        let requeued = gradient_db::scheduling::cluster::resolve_cluster_attempt(
            txn.as_ref(),
            cluster,
            attempt,
            fate.into(),
            super::requeue_for(fate),
            fate.into(),
        )
        .await?;
        let fate = if split && fate == Fate::Retry && !requeued && !batch_save_failed(&reports) {
            Fate::RequeueWhole
        } else {
            fate
        };
        if split && let Some(evaluation) = evaluation_of(&reports) {
            match fate {
                Fate::Retry => drop_eval_reports(txn.as_ref(), evaluation).await?,
                Fate::RequeueWhole => drop_reported_eval_stats(txn.as_ref(), evaluation).await?,
                _ => {}
            }
            if requeued || fate == Fate::RequeueWhole {
                let db = self.db.in_transaction(Arc::clone(&txn));
                set_active_evaluation_waiting(&db, evaluation).await?;
            }
        }
        Arc::into_inner(txn)
            .ok_or_else(|| DbErr::Custom("the transaction is still in use".into()))?
            .commit()
            .await?;

        let requeue_whole = fate == Fate::RequeueWhole;
        if (split_plan_deleted || requeue_whole)
            && let Some(primary) = self.cluster.book.primary_job_id(attempt).await
        {
            self.shards_taken_after_drop.clear_job_results(&primary);
        }

        Ok(Resolution {
            fate,
            requeued: requeued || requeue_whole,
            split,
        })
    }

    async fn correct_split_fate(
        &self,
        attempt: ClusterAttemptId,
        fate: Fate,
    ) -> Result<Fate, DbErr> {
        let Some(primary) = self.cluster.book.primary_job_id(attempt).await else {
            return Ok(fate);
        };
        let results_lost = self.shards_taken_after_drop.has_dropped_for_job(&primary);
        let fate = if fate == Fate::Complete && results_lost {
            Fate::Retry
        } else {
            fate
        };
        let reports = self.cluster.book.member_reports(attempt).await;
        let first_job_failed_permanently = reports.iter().any(|report| {
            report.is_permanent_failure()
                && matches!(report.job(), Some(PendingJob::Eval(job)) if job.eval_index == 0)
        });
        match fate {
            Fate::Retry if first_job_failed_permanently => return Ok(Fate::Fail),
            Fate::Complete => {}
            _ => return Ok(fate),
        }

        let Some((evaluation, _)) = parse_eval_job_key(&primary) else {
            return Ok(fate);
        };
        let failed = load_twice_lost_shards(&self.db.worker_db, evaluation).await?;
        if failed.is_empty() {
            return Ok(fate);
        }
        if first_job_failed_permanently || batch_save_failed(&reports) {
            self.record_failed_shards(&primary, &failed).await;
            return Ok(fate);
        }

        Ok(Fate::RequeueWhole)
    }

    async fn delete_split_plan_after_dropped_first_result(
        &self,
        attempt: ClusterAttemptId,
    ) -> Result<bool, DbErr> {
        let Some(primary) = self.cluster.book.primary_job_id(attempt).await else {
            return Ok(false);
        };
        let Some((evaluation, _)) = parse_eval_job_key(&primary) else {
            return Ok(false);
        };
        if !self.shards_taken_after_drop.has_dropped_for_job(&primary) {
            return Ok(false);
        }
        delete_eval_plan(&self.db.worker_db, evaluation).await?;

        Ok(true)
    }

    async fn abort_survivors(
        &self,
        attempt: ClusterAttemptId,
        survivors: &[Survivor],
    ) -> Vec<PendingJob> {
        let mut workers: Vec<String> = survivors.iter().map(|s| s.worker.clone()).collect();
        workers.sort();
        workers.dedup();
        let signals = workers
            .into_iter()
            .map(|w| {
                let abort = SessionSignal::AbortCluster {
                    attempt: attempt.to_string(),
                    reason: "cluster attempt settled".into(),
                };
                (w, abort)
            })
            .collect();
        self.signal_workers(signals).await;

        let mut jobs = Vec::new();
        for survivor in survivors {
            let (worker, job_id) = (survivor.worker.clone(), survivor.job_id.clone());
            let released = self
                .call(|reply| SchedulerMsg::Release {
                    worker,
                    job_id,
                    reply,
                })
                .await;
            if let Ok(Released { job: Some(job), .. }) = released {
                self.cluster.book.settle(attempt, &survivor.job_id).await;
                jobs.push(job);
            }
        }

        jobs
    }

    async fn apply(&self, dispositions: Vec<Disposition>) {
        let mut requeue = Vec::new();
        for disposition in dispositions {
            let settled = match disposition {
                Disposition::Complete(job, job_completion) => {
                    self.settle_completed(job, job_completion, false).await
                }
                Disposition::Fail(job, failure) if failure.kind == BuildFailureKind::Aborted => {
                    self.abort_survivor(job, &failure, &mut requeue).await
                }
                Disposition::Fail(job, failure) => self.settle_failed(job, &failure, None).await,
                Disposition::Requeue(job) => {
                    requeue.push(job);
                    Ok(())
                }
                Disposition::Nothing => Ok(()),
            };
            if let Err(e) = settled {
                warn!(error = %e, "settling a cluster member failed");
            }
        }
        crate::build::requeue_cluster_members(&self.db, &self.graph, &requeue).await;
    }

    /// A survivor's build is aborted for its own evaluation, as the build abort of the API does,
    /// and goes back to the queue while another evaluation still wants it.
    async fn abort_survivor(
        &self,
        job: PendingJob,
        failure: &Failure,
        requeue: &mut Vec<PendingJob>,
    ) -> Result<()> {
        let Some(shared_build) = job.derivation_build() else {
            return self.settle_failed(job, failure, None).await;
        };
        let report = self
            .graph
            .transition(Transition::AbortBuild {
                evaluation: job.evaluation_id(),
                shared_build,
            })
            .await?;
        match report.refusal {
            None => Ok(()),
            Some(BuildRefusal::NeededByOtherEvaluation | BuildRefusal::DependentCannotFail) => {
                requeue.push(job);
                Ok(())
            }
            Some(_) => self.settle_failed(job, failure, None).await,
        }
    }

    async fn settle_single(&self, report: MemberReport) -> Result<()> {
        match report {
            MemberReport::Completed {
                job,
                job_completion,
            } => self.settle_completed(job, job_completion, false).await,
            MemberReport::Failed { job, failure } => self.settle_failed(job, &failure, None).await,
            MemberReport::Lost { assignment_id, .. } => {
                crate::build::close_dispatch_rows_and_requeue_jobs(
                    &self.db,
                    &self.graph,
                    &[assignment_id],
                    &Default::default(),
                    gradient_graph::OrphanCause::WorkerLost,
                )
                .await;
                Ok(())
            }
            MemberReport::Aborted { .. } => Ok(()),
        }
    }

    pub(crate) async fn return_member(
        &self,
        worker: &str,
        key: &str,
        assignment_id: DispatchedJobId,
        job: PendingJob,
        attempt: ClusterAttemptId,
    ) {
        let (worker, key) = (worker.to_owned(), key.to_owned());
        let _ = self
            .call(|reply| SchedulerMsg::ReturnMember {
                worker,
                key,
                assignment_id,
                job,
                attempt,
                reply,
            })
            .await;
    }
}

fn evaluation_of(reports: &[MemberReport]) -> Option<EvaluationId> {
    reports
        .iter()
        .find_map(MemberReport::job)
        .map(PendingJob::evaluation_id)
}

fn batch_save_failed(reports: &[MemberReport]) -> bool {
    reports
        .iter()
        .filter_map(MemberReport::job)
        .any(|job| job.evaluation_id_with_batch_save_failure().is_some())
}

fn split_completion(resolution: Resolution, reports: &[MemberReport]) -> Option<Disposition> {
    if !resolution.split || resolution.fate != Fate::Complete {
        return None;
    }

    let (completed, job_completion) = reports.iter().find_map(|report| match report {
        MemberReport::Completed {
            job,
            job_completion,
        } => Some((job, *job_completion)),
        _ => None,
    })?;
    let job = reports
        .iter()
        .filter_map(MemberReport::job)
        .find(|job| job.evaluation_id_with_batch_save_failure().is_some())
        .unwrap_or(completed);

    Some(Disposition::Complete(job.clone(), job_completion))
}
