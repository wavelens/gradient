/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::NaiveDateTime;
use gradient_ci::{ApplyOutcome, EvaluationCodeTrust};
use gradient_db::deliveries::pending::{self, Outcome, PendingDeliveryKind};
use gradient_db::deliveries::trigger_fire::{TriggerFire, enqueue_trigger_fires};
use gradient_db::status::BuildRefusal;
use gradient_entity::StorePathMapping;
use gradient_entity::ids::{
    CacheUpstreamId, DerivationId, DispatchedJobId, EvaluationId, ProjectId, TaskTriggerId,
};
use gradient_entity::{dispatched_job, evaluation, pending_delivery, task};
use gradient_fixtures::shape::build_assignment;
use gradient_graph::read_derivation_from_trusted_nar::load_verified_trusted_derivation_record;
use gradient_graph::{
    Demotion, EvaluationBatchDerivation, NarCommit, NarCommitted, RecordBatch, RequeueScope,
    StoredContentProducer, Transition, TransitionReport, UpstreamHit,
};
use gradient_pool::score::InstanceContext;
use gradient_test_support::cache_fixture::zstd_compressed_nar_of_bytes;
use gradient_test_support::derivation_file_from_reported_facts::DerivationFileFromReportedFacts;
use gradient_types::RuntimeConfig;
use gradient_wire::types::DiscoveredDerivation;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder,
    QuerySelect,
};

use super::{SchedulerCase, aliases, lock};
use crate::Scheduler;
use crate::instance::{EvalHistory, InstanceCounts};
use crate::probe::ProbePlan;

const DELIVERY_BATCH: usize = 64;

impl SchedulerCase {
    pub async fn admit_startable_moves(&self) {
        crate::loops::admit_startable_moves(&self.scheduler)
            .await
            .expect("the admission runs");
    }

    pub async fn resync_startable_set(&self) {
        crate::loops::resync_startable_set(&self.scheduler)
            .await
            .expect("the resync runs");
    }

    pub async fn build_kick_pass(&self) {
        crate::loops::build_kick_pass(&self.scheduler).await;
        self.scheduler
            .counts()
            .await
            .expect("the scheduler core counts");
    }

    pub async fn build_timer_pass(&self, resync: bool) {
        crate::loops::build_timer_pass(&self.scheduler, resync).await;
        self.await_refresh_and_rerank().await;
        self.scheduler
            .counts()
            .await
            .expect("the scheduler core counts");
    }

    pub async fn await_refresh_and_rerank(&self) {
        let running = self
            .scheduler
            .critical_path_recompute_state
            .lock()
            .critical_path_task
            .take();
        if let Some(task) = running {
            task.await.expect("the critical path refresh finishes");
        }
        crate::loops::rerank_changed_evaluations(&self.scheduler).await;
    }

    pub async fn pending_rank(&self, key: &str) -> f64 {
        self.pending_build_job(key)
            .await
            .expect("the build is pending")
            .chain
            .priority
    }

    pub fn critical_path_recomputes(&self) -> usize {
        self.scheduler
            .critical_path_recompute_count
            .load(Ordering::Relaxed)
    }

    pub fn waiting_state_refreshes(&self) -> usize {
        self.scheduler
            .waiting_state_refresh_count
            .load(Ordering::Relaxed)
    }

    pub async fn assign_exec_jobs(&self) {
        crate::loops::assign_exec_jobs(&self.scheduler)
            .await
            .expect("the exec pass runs");
    }

    pub async fn assign_sbom_outputs_jobs(&self) {
        crate::loops::assign_sbom_outputs_jobs(&self.scheduler)
            .await
            .expect("the sbom hash pass runs");
    }

    pub fn backdate_unplaceable_exec_jobs(&self, secs: i64) {
        self.scheduler
            .unplaceable_exec_jobs
            .backdate(chrono::Duration::seconds(secs));
    }

    pub async fn assign_queued_evals(&self) {
        crate::loops::assign_queued_evals(&self.scheduler)
            .await
            .expect("the eval pass runs");
        crate::loops::assign_sbom_eval_flake_jobs(&self.scheduler)
            .await
            .expect("the sbom eval pass runs");
    }

    pub async fn refresh_waiting_state(&self) {
        self.scheduler
            .refresh_waiting_state()
            .await
            .expect("the waiting pass runs");
    }

    pub async fn recover_drv_stuck_evals(&self) {
        crate::waiting_state::recover_drv_stuck_evals(&self.scheduler)
            .await
            .expect("the drv recovery runs");
    }

    pub async fn reheal_graph_stuck_evals(&self) {
        crate::waiting_state::reheal_graph_stuck_evals(&self.scheduler.db.worker_db, &self.graph)
            .await
            .expect("the reheal runs");
    }

    pub async fn worker_liveness(&self, now: NaiveDateTime) {
        crate::loops::worker_liveness_pass(&self.scheduler, now)
            .await
            .expect("the liveness pass runs");
    }

    pub fn liveness_period(&self) -> Option<Duration> {
        crate::loops::liveness_period(&self.ctx.config)
    }

    pub async fn sample_workers(&self) {
        crate::loops::worker_sample_pass(&self.scheduler)
            .await
            .expect("the sampling pass runs");
    }

    pub async fn run_closed_worker_job_pass(&self) {
        crate::loops::closed_worker_job_pass(&self.scheduler)
            .await
            .expect("the closed worker job pass runs");
    }

    pub async fn run_dead_instance_pass(&self) {
        crate::loops::dead_instance_pass(
            &self.scheduler,
            &gradient_db::maintenance::recovery::FreeLockSince::new(std::time::Duration::ZERO),
        )
        .await
        .expect("the dead instance pass runs");
    }

    pub async fn write_stopped_instance_unlocked(&self) {
        gradient_entity::server_instance::Model {
            id: self.scheduler.db.server_instance_id,
            lock_number: i32::MAX,
            started_at: self.started_at.naive_utc(),
            host_name: "stopped".into(),
            version: "test".into(),
            ..Default::default()
        }
        .into_active_model()
        .insert(&self.scheduler.db.worker_db)
        .await
        .expect("the server instance row is written");
    }

    pub async fn expire_job_holds(&self) {
        gradient_entity::worker_connection::Entity::update_many()
            .col_expr(
                gradient_entity::worker_connection::Column::JobsHeldUntil,
                sea_orm::sea_query::Expr::value(
                    gradient_types::now() - chrono::Duration::seconds(1),
                ),
            )
            .filter(gradient_entity::worker_connection::Column::JobsHeldUntil.is_not_null())
            .exec(&self.scheduler.db.worker_db)
            .await
            .expect("the job holds expire");
    }

    pub async fn expire_rejection_holds(&self) {
        self.scheduler
            .call(|reply| crate::actor::SchedulerMsg::ExpireRejectionHolds { reply })
            .await
            .expect("the rejection holds expire");
    }

    pub async fn run_orphaned_dispatch_pass(&self) {
        crate::loops::orphaned_dispatch_pass(&self.scheduler)
            .await
            .expect("the orphaned dispatch pass runs");
    }

    pub async fn eval_completion_watchdog(&self) {
        self.eval_completion_watchdog_with(&mut Default::default())
            .await;
    }

    pub async fn eval_completion_watchdog_with(
        &self,
        failed_repair_count: &mut std::collections::HashMap<EvaluationId, u32>,
    ) {
        crate::loops::eval_completion_watchdog_pass(&self.scheduler, failed_repair_count)
            .await
            .expect("the completion watchdog runs");
    }

    pub async fn reap_overdue_aborts(&self, grace: Duration) -> Vec<String> {
        self.scheduler.reap_overdue_aborts(grace).await
    }

    pub async fn abort_evaluation(&self, evaluation: EvaluationId) {
        let row = self.evaluation(evaluation).await;
        self.scheduler.abort_evaluation(row, None).await;
        self.settled().await;
    }

    pub async fn abort_build(
        &self,
        evaluation: EvaluationId,
        path: &str,
    ) -> Result<(), BuildRefusal> {
        let shared_build = self.sb(path).await.id;
        self.scheduler
            .abort_build(evaluation, shared_build)
            .await
            .expect("the graph writer answers the abort")
    }

    pub async fn retry_build(
        &self,
        evaluation: EvaluationId,
        path: &str,
    ) -> Result<(), BuildRefusal> {
        let shared_build = self.sb(path).await.id;
        self.scheduler
            .retry_build(evaluation, shared_build)
            .await
            .expect("the graph writer answers the retry")
    }

    pub async fn cancel_evaluation_jobs(&self, evaluation: EvaluationId, paths: &[&str]) {
        let mut shared_builds = Vec::new();
        for path in paths {
            shared_builds.push(self.sb(path).await.id);
        }
        self.scheduler
            .cancel_evaluation_jobs(evaluation, &shared_builds)
            .await;
    }

    pub async fn prioritize_evaluation(&self, evaluation: EvaluationId) {
        self.scheduler
            .prioritize_evaluation(evaluation)
            .await
            .expect("the evaluation is prioritized");
    }

    pub async fn prioritize_build(&self, path: &str) {
        let shared_build = self.sb(path).await.id;
        self.scheduler
            .prioritize_build(shared_build)
            .await
            .expect("the build is prioritized");
    }

    pub async fn drain_server(&self, on: bool) {
        gradient_db::evaluations::draining::set_draining(&self.scheduler.db.worker_db, on, None)
            .await
            .expect("the draining state is stored");
        self.scheduler.draining.set(on).await;
    }

    pub async fn startup_recovery(&self) {
        let db = &self.scheduler.db.worker_db;
        self.scheduler.worker_connection_ids.lock().clear();
        let ended = gradient_db::maintenance::recovery::close_instance_connections_and_attempts(
            db,
            self.scheduler.db.server_instance_id,
            Duration::from_secs(self.scheduler.db.config.proto.assignment_reclaim_grace_secs),
        )
        .await
        .expect("the work of the previous server instance closes");
        crate::build::requeue_closed_keys(
            &self.scheduler.db,
            &self.scheduler.graph,
            &ended.clusters.job_keys_to_requeue,
            &Default::default(),
            gradient_graph::OrphanCause::ClusterAttemptEnded,
        )
        .await;
        self.run_dead_instance_pass().await;
        self.scheduler
            .draining
            .reload_from_postgres(db)
            .await
            .expect("the draining state loads");
    }

    pub async fn plan_clusters(&self) {
        self.scheduler
            .plan_clusters()
            .await
            .expect("the cluster planning pass runs");
        self.settled().await;
    }

    pub async fn fire_once(&self) {
        crate::trigger_firing::fire_once(&self.scheduler.db)
            .await
            .expect("the trigger pass runs");
    }

    pub async fn deliver_trigger_fires(&self) -> usize {
        let db = &self.scheduler.db.worker_db;
        let rows = self.claim_due_trigger_fires().await;
        let fired = rows.len();
        for row in rows {
            let outcome = match self.fire_payload(&row.payload, row.attempts).await {
                Ok(()) => Outcome::Delivered,
                Err(e) => Outcome::Retry(format!("{e:#}")),
            };
            pending::mark(db, &[(row, outcome)])
                .await
                .expect("the delivery is marked");
        }
        self.settled().await;
        fired
    }

    pub async fn deliver_trigger_fire_again(&self, row: &pending_delivery::Model) {
        self.fire_payload(&row.payload, row.attempts)
            .await
            .expect("the firing applies");
        self.settled().await;
    }

    async fn fire_payload(
        &self,
        payload: &serde_json::Value,
        failed_tries: i32,
    ) -> anyhow::Result<()> {
        let fire: TriggerFire =
            serde_json::from_value(payload.clone()).expect("a trigger fire payload");
        crate::trigger_firing::fire(&self.scheduler, &fire, failed_tries).await
    }

    async fn claim_due_trigger_fires(&self) -> Vec<pending::PendingDelivery> {
        let db = &self.scheduler.db.worker_db;
        let now = gradient_types::now();
        let due = pending_delivery::Entity::find()
            .filter(pending_delivery::Column::Kind.eq(PendingDeliveryKind::TriggerFire))
            .filter(pending_delivery::Column::DeliveredAt.is_null())
            .filter(pending_delivery::Column::FailedAt.is_null())
            .filter(pending_delivery::Column::NextAttemptAt.lte(now))
            .order_by_asc(pending_delivery::Column::NextAttemptAt)
            .order_by_asc(pending_delivery::Column::Id)
            .limit(DELIVERY_BATCH as u64)
            .all(db)
            .await
            .expect("the due trigger fires read");
        let leased = now + chrono::Duration::seconds(pending::CLAIM_LEASE_SECS);
        let mut claimed = Vec::with_capacity(due.len());
        for row in due {
            let delivery = pending::PendingDelivery {
                id: row.id,
                kind: row.kind,
                key: row.key.clone(),
                payload: row.payload.clone(),
                attempts: row.attempts,
                revision: row.revision,
            };
            pending_delivery::Model {
                next_attempt_at: leased,
                ..row
            }
            .into_active_model()
            .reset_all()
            .update(db)
            .await
            .expect("the trigger fire is leased");
            claimed.push(delivery);
        }
        claimed
    }

    pub async fn apply_trigger(
        &self,
        trigger: TaskTriggerId,
        branch: &str,
        commit: &[u8],
    ) -> ApplyOutcome {
        self.apply_trigger_to_task_at_branch_and_commit_with_code_trust(
            trigger,
            branch,
            commit,
            EvaluationCodeTrust::CodeWithProjectCredentials,
        )
        .await
    }

    pub async fn apply_trigger_to_task_at_branch_and_commit_with_code_trust(
        &self,
        trigger: TaskTriggerId,
        branch: &str,
        commit: &[u8],
        code_trust: EvaluationCodeTrust,
    ) -> ApplyOutcome {
        let row = self.trigger(trigger).await;
        let task = self
            .db
            .find::<task::Entity>(row.task)
            .await
            .expect("the task of the trigger");
        let input = aliases::trigger_input(trigger, row.trigger_type, branch, commit, code_trust);
        let outcome = gradient_ci::apply_trigger(
            &self.scheduler.db.worker_db,
            &self.scheduler.db.events,
            &task,
            input,
        )
        .await
        .expect("the trigger applies");
        if let ApplyOutcome::Created {
            aborted_evaluations,
            ..
        } = &outcome
        {
            for (aborted, hard_abort) in aborted_evaluations {
                self.scheduler
                    .stop_aborted_evaluation(*aborted, *hard_abort)
                    .await;
            }
        }
        self.settled().await;
        outcome
    }

    pub async fn enqueue_trigger_fire(
        &self,
        trigger: TaskTriggerId,
        last_fired_at: Option<NaiveDateTime>,
    ) {
        enqueue_trigger_fires(
            &self.scheduler.db.worker_db,
            &[TriggerFire {
                trigger,
                last_fired_at,
                requires_force_evaluation: false,
            }],
        )
        .await
        .expect("the trigger fire is queued");
    }

    pub async fn probe_round(&self, paths: &[&str]) {
        let ids = self.derivation_ids(paths).await;
        self.probe.round(ids).await.expect("the probe round runs");
    }

    pub async fn age_cache_info(&self, upstream: CacheUpstreamId, age: Duration) {
        self.db
            .execute(&format!(
                "UPDATE cache_upstream \
                 SET nix_cache_info_fetched_at = nix_cache_info_fetched_at - interval '{} milliseconds' \
                 WHERE id = '{upstream}'",
                age.as_millis()
            ))
            .await;
    }

    pub async fn probe_pass_requesting(&self, paths: &[&str]) {
        let ids = self.derivation_ids(paths).await;
        self.ctx.memory.probe_requests.send(ids);
        self.probe.probe_pass().await.expect("the probe pass runs");
    }

    pub async fn probe_round_mapped(&self, mapping: Arc<dyn StorePathMapping>, paths: &[&str]) {
        let mut ctx = self.ctx.clone();
        ctx.store_path_mapping = mapping;
        let probe =
            crate::probe::UpstreamProbe::new(&ctx, &self.graph, &self.scheduler.upstream_query);
        let ids = self.derivation_ids(paths).await;
        probe.round(ids).await.expect("the probe round runs");
    }

    pub async fn plan_probes(&self, paths: &[&str]) -> ProbePlan {
        let ids = self.derivation_ids(paths).await;
        crate::probe::planned_round(&self.scheduler.db.worker_db, &ids)
            .await
            .expect("the probe plan reads")
    }

    pub async fn probe_sweep(&self) {
        self.probe.sweep().await.expect("the probe sweep runs");
    }

    pub async fn unanswered_need_after(&self, after: Option<DerivationId>) -> Vec<DerivationId> {
        crate::probe::unanswered_need(&self.scheduler.db.worker_db, after)
            .await
            .expect("the unanswered need reads")
    }

    async fn derivation_ids(&self, paths: &[&str]) -> Vec<DerivationId> {
        let mut ids = Vec::new();
        for path in paths {
            ids.push(self.db.id_of(path).await);
        }
        ids
    }

    pub async fn instance_context(&self, now: NaiveDateTime) -> InstanceContext {
        let db = &self.scheduler.db.worker_db;
        let config = &self.scheduler.db.config;
        let fits = Self::long_window_fits(db, now).await;
        crate::instance::compute_instance_context(
            db,
            InstanceCounts {
                active_builds: 0,
                pending_builds: 0,
                total_workers: 0,
                idle_workers: 0,
                cpu_core_score_mean: None,
                upload_concurrency: config.upload.concurrency,
                max_concurrent_nar_downloads: config.nar.max_concurrent_downloads,
            },
            &fits,
            now,
        )
        .await
    }

    pub async fn refit_build_history(&self) {
        let scoring = &self.scheduler.scoring;
        scoring
            .refresh_build_history(&self.scheduler.db.worker_db)
            .await
            .expect("the build history reads the metric rows");
        scoring.build_history.refit().await;
    }

    pub async fn eval_history(&self, now: NaiveDateTime) -> EvalHistory {
        Self::long_window_fits(&self.scheduler.db.worker_db, now)
            .await
            .eval_history(None)
    }

    async fn long_window_fits(
        db: &impl sea_orm::ConnectionTrait,
        now: NaiveDateTime,
    ) -> crate::instance::LongWindowFits {
        let mut fits = crate::instance::LongWindowFits::default();
        fits.refresh_stale(db, now, std::time::Duration::ZERO).await;
        fits
    }

    pub async fn commit_nar(&self, commit: NarCommit) -> NarCommitted {
        let commit = self
            .replace_nar_commit_placeholder_producer_with_first_project_worker_producer(commit)
            .await;
        gradient_graph::testing::write_commit_compressed_object_to_object_storage(
            &self.ctx, &commit,
        )
        .await;
        let committed = self
            .graph
            .commit_nar(commit)
            .await
            .expect("the NAR is committed");
        self.settled().await;
        committed
    }

    async fn replace_nar_commit_placeholder_producer_with_first_project_worker_producer(
        &self,
        mut commit: NarCommit,
    ) -> NarCommit {
        if commit.producer != super::shapes::test_stand_in_nar_upload_commit_producer() {
            return commit;
        }
        let first_project = self
            .db
            .rows::<gradient_entity::project::Entity>()
            .await
            .into_iter()
            .map(|project| project.id)
            .min();
        if let Some(project) = first_project {
            commit.producer = self
                .build_worker_stored_content_producer_for_project_or_insert_inactive_registration(
                    project,
                )
                .await;
        }
        commit
    }

    pub async fn make_worker_producer_for_evaluation_project(
        &self,
        evaluation: EvaluationId,
    ) -> StoredContentProducer {
        self.build_worker_stored_content_producer_for_project_or_insert_inactive_registration(
            self.db.project_of(evaluation).await,
        )
        .await
    }

    async fn build_worker_stored_content_producer_for_project_or_insert_inactive_registration(
        &self,
        project: ProjectId,
    ) -> StoredContentProducer {
        StoredContentProducer::Worker {
            project,
            credentials: gradient_db::store_path_content_variant_trust::ProvenWorkerCredentialIds {
                worker_registrations: self
                    .db
                    .worker_registration_ids_for_project_or_insert_inactive(project)
                    .await,
                team_worker: None,
            },
            dispatched_job: None,
        }
    }

    pub async fn upload_reported_derivation_as_evaluation_project_worker(
        &self,
        project: ProjectId,
        reported: &DiscoveredDerivation,
    ) -> DiscoveredDerivation {
        self.upload_derivation_file_as_project_worker_content_variant(
            project,
            DerivationFileFromReportedFacts::from_reported_derivation_facts(reported),
        )
        .await
    }

    pub async fn upload_derivation_file_as_project_worker_content_variant(
        &self,
        project: ProjectId,
        file: DerivationFileFromReportedFacts,
    ) -> DiscoveredDerivation {
        let facts = gradient_storage::compress_nar_bytes_and_verify_stream(
            &file.uncompressed_nar_archive_bytes(),
        );
        let stored = gradient_entity::StorePath::parse_stored(&file.derivation.drv_path)
            .expect("a stored derivation path");
        self.ctx
            .storage
            .nar_storage
            .put(
                &facts.object_storage_key_for_store_path_hash_and_compressed_file_sha256(
                    stored.hash(),
                ),
                zstd_compressed_nar_of_bytes(&file.text).await,
            )
            .await
            .expect("the derivation file NAR is stored");
        let references = file
            .derivation
            .dependencies
            .iter()
            .chain(&file.derivation.input_sources)
            .map(|path| path.trim_start_matches("/nix/store/").to_owned())
            .collect();
        self.commit_nar(NarCommit {
            store_path: file.derivation.drv_path.clone(),
            content:
                gradient_graph::NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(
                    facts,
                ),
            references,
            deriver: None,
            ca: None,
            producer: self
                .build_worker_stored_content_producer_for_project_or_insert_inactive_registration(
                    project,
                )
                .await,
        })
        .await;
        file.derivation
    }

    pub async fn write_drv_nar_to_seeded_content_variant_object_key(
        &self,
        reported: &DiscoveredDerivation,
    ) {
        let file = DerivationFileFromReportedFacts::from_reported_derivation_facts(reported);
        let stored = gradient_entity::StorePath::parse_stored(&file.derivation.drv_path)
            .expect("a stored derivation path");
        let seeded = self
            .db
            .cached_path(stored.hash())
            .await
            .unwrap_or_else(|| panic!("the seed stores {}", file.derivation.drv_path));
        self.ctx
            .storage
            .nar_storage
            .put(
                &seeded.nar_object_storage_key,
                zstd_compressed_nar_of_bytes(&file.text).await,
            )
            .await
            .expect("the derivation file NAR is stored");
    }

    pub async fn walk_evaluation_derivations_and_wait(
        &self,
        evaluation: EvaluationId,
        derivations: Vec<DiscoveredDerivation>,
    ) {
        let project = self.db.project_of(evaluation).await;
        let mut verified = Vec::new();
        for reported in derivations {
            let uploaded = self
                .upload_reported_derivation_as_evaluation_project_worker(project, &reported)
                .await;
            let record = load_verified_trusted_derivation_record(
                &self.scheduler.db.worker_db,
                &self.ctx.storage.nar_storage,
                Arc::clone(&self.scheduler.db.store_path_mapping),
                project,
                &uploaded.drv_path,
            )
            .await
            .expect("the uploaded derivation file is read")
            .expect("the project trusts the uploaded derivation file");
            verified.push(EvaluationBatchDerivation {
                store_path_verified_derivation_record: record,
                attr: uploaded.attr,
                ifd: uploaded.ifd,
                licenses: uploaded.licenses,
                exec: uploaded.exec,
                closure_checked_hash_modulo: None,
                derivation_to_insert: None,
            });
        }
        let derivations = verified;
        self.graph
            .record(RecordBatch {
                evaluation,
                task: Some(self.db.task_of(evaluation).await),
                derivations,
                ..Default::default()
            })
            .await
            .expect("the batch is written");
        self.settled().await;
    }

    pub async fn upstream_hits(&self, hits: &[(&str, UpstreamHit)]) {
        let hits = hits
            .iter()
            .map(|(hash, hit)| ((*hash).to_owned(), hit.clone()))
            .collect();
        self.graph
            .upstream_hits(hits)
            .await
            .expect("the hits are written");
        self.settled().await;
    }

    pub async fn upstream_probed(&self, paths: &[&str]) {
        let ids = self.derivation_ids(paths).await;
        self.graph
            .upstream_probed(ids)
            .await
            .expect("the probe answer is written");
        self.settled().await;
    }

    pub async fn demote_path(&self, path: &str) {
        let hash = path.split_once('-').map_or(path, |(hash, _)| hash);
        let variants = gradient_db::store_path_content_variant_reader_choice::list_all_content_variant_rows_for_store_path_hashes(
            &self.ctx.worker_db,
            &[hash.to_owned()],
        )
        .await
        .expect("the content variants are listed");
        for variant in variants {
            self.demote(Demotion::MissingNarOfContentVariant {
                content_variant: variant.id,
            })
            .await;
        }
    }

    pub async fn demote(&self, demotion: Demotion) {
        self.graph
            .demote(demotion)
            .await
            .expect("the demotion runs");
        self.settled().await;
    }

    pub async fn transition(&self, transition: Transition) -> TransitionReport {
        let report = self
            .graph
            .transition(transition)
            .await
            .expect("the transition is written");
        self.settled().await;
        report
    }

    pub async fn requeue_transient_retries(&self) -> u64 {
        let requeued = self
            .graph
            .requeue(RequeueScope::TransientRetries)
            .await
            .expect("the requeue runs");
        self.settled().await;
        requeued
    }

    pub async fn backdate_shared_build(&self, path: &str, updated_at: NaiveDateTime) {
        let mut row = self.sb(path).await;
        row.updated_at = updated_at;
        row.into_active_model()
            .reset_all()
            .update(&self.db.connection())
            .await
            .expect("the shared build row is written");
    }

    pub async fn backdate_evaluation(&self, evaluation: EvaluationId, updated_at: NaiveDateTime) {
        let row = self.evaluation(evaluation).await;
        evaluation::Model { updated_at, ..row }
            .into_active_model()
            .reset_all()
            .update(&self.db.connection())
            .await
            .expect("the evaluation row is written");
    }

    pub async fn open_build_row(
        &self,
        evaluation: EvaluationId,
        path: &str,
        worker: &str,
        dispatched_at: NaiveDateTime,
    ) -> DispatchedJobId {
        let row = dispatched_job::Model {
            worker_id: worker.into(),
            ..build_assignment(
                evaluation,
                self.db.project_of(evaluation).await,
                self.db.task_of(evaluation).await,
                self.sb(path).await.id,
                dispatched_at,
            )
        };
        let id = row.id;
        row.into_active_model()
            .insert(&self.db.connection())
            .await
            .expect("the dispatched_job row is written");
        id
    }

    pub fn set_worker_heartbeat_timeout(&mut self, secs: u64) -> u64 {
        let mut scheduler = Scheduler::clone(&self.scheduler);
        let mut config = RuntimeConfig::clone(&scheduler.db.config);
        let previous = std::mem::replace(&mut config.proto.worker_heartbeat_timeout_secs, secs);
        scheduler.db.config = Arc::new(config);
        self.scheduler = Arc::new(scheduler);
        previous
    }

    pub async fn graph_writer_down(&self) {
        self.settled().await;
        let writer = lock(&self.writer).clone();
        writer
            .stop_and_wait(None, None)
            .await
            .expect("the graph writer stops");
    }

    pub async fn graph_writer_up(&self) {
        let writer = self
            .graph
            .spawn(self.ctx.clone(), None, None)
            .await
            .expect("the graph writer starts again");
        *lock(&self.writer) = writer;
    }

    pub async fn release_writer(&self) {
        self.graph_writer_up().await;
        self.settled().await;
    }
}
