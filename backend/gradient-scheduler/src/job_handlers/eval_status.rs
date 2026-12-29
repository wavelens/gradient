/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use futures::{StreamExt as _, TryStreamExt as _};
use gradient_db::lookup::by_id;
use gradient_db::status::{EvaluationFailure, update_evaluation_status_with_error};
use gradient_db::store_path_content_variant_trust::find_worker_credentials_for_project_job;
use gradient_db::upload_reference_check::project_allowed_hashes;
use gradient_entity::cached_path::join_sorted_deduplicated_references_with_spaces;
use gradient_entity::evaluation::{EvaluationStatus, WalkMode};
use gradient_storage::{
    ServerComputedNarAndCompressedFileHashesAndSizes, UploadedStorePathAndContentAddress,
    compress_nar_and_compute_hashes_and_sizes, file_hash_sri,
};
use gradient_util::nix_hash::normalize_nar_hash;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use tracing::{debug, warn};

use gradient_graph::derivation_closure_input_addressed_output_verification::{
    DrvSource, load_stored_derivation_hash_modulo_text_by_store_path_for_chunk,
    read_transitive_input_derivations_checking_input_addressed_output_paths,
};
use gradient_graph::read_derivation_from_trusted_nar::{
    DerivationFileStorageReadError, StorePathVerifiedDerivationRecord,
    load_verified_trusted_derivation_records, map_verified_derivation_records_by_store_path,
    verify_inline_derivation_nar_against_store_path,
};
use gradient_graph::writer::derivation_save_failure_user_message;
use gradient_graph::{
    EvaluationBatchDerivation, NarCommit, NarCommitContent, RecordBatch, StoredContentProducer,
};
use gradient_types::*;
use gradient_wire::types::{DiscoveredDerivation, NixChannelInput, NixChannelInputPinned};

use crate::Scheduler;
use crate::actor::SchedulerMsg;
use crate::jobs::{PendingEvalJob, PendingJob};

const MAX_CONCURRENT_DERIVATION_FILES: usize = 16;

pub struct CheckedEvaluationReport {
    check_result: Result<(Vec<EvaluationBatchDerivation>, Vec<NarCommit>), String>,
    entry_points: Vec<DiscoveredDerivation>,
    warnings: Vec<String>,
    errors: Vec<String>,
}

impl CheckedEvaluationReport {
    pub fn merge_later(&mut self, later: Self) {
        self.entry_points.extend(later.entry_points);
        self.warnings.extend(later.warnings);
        self.errors.extend(later.errors);
        match (&mut self.check_result, later.check_result) {
            (Ok((derivations, commits)), Ok((later_derivations, later_commits))) => {
                derivations.extend(later_derivations);
                commits.extend(later_commits);
            }
            (Ok(_), Err(message)) => self.check_result = Err(message),
            (Err(_), _) => {}
        }
    }
}

enum InlineCommitSource {
    Existing(CachedPathId),
    Compressed {
        compressed: Vec<u8>,
        hashes: ServerComputedNarAndCompressedFileHashesAndSizes,
    },
}

fn verify_and_compress_drv_bytes(
    mapper: &StorePathMapper,
    verified_cached_paths_by_store_path_hash: &HashMap<String, Vec<MCachedPath>>,
    drv_path: &str,
    drv_bytes: &[u8],
) -> Result<(
    StorePathVerifiedDerivationRecord,
    StorePath,
    Vec<String>,
    String,
    InlineCommitSource,
)> {
    let (record, nar) =
        verify_inline_derivation_nar_against_store_path(mapper, drv_path, drv_bytes)?;
    let stored = StorePath::parse_stored(drv_path)?;
    let derivation = record.to_discovered_derivation();
    let stored_reference_paths = derivation
        .dependencies
        .iter()
        .chain(&derivation.input_sources)
        .map(|path| StorePath::parse_stored(path))
        .collect::<Result<Vec<_>, _>>()?;
    let mapped_stored_reference_basenames: Vec<String> =
        stored_reference_paths.iter().map(StorePath::base).collect();
    let content_address = record.text_content_address();
    let ca = content_address.to_string();
    let references_text =
        join_sorted_deduplicated_references_with_spaces(&mapped_stored_reference_basenames);
    let nar_hash = normalize_nar_hash(&file_hash_sri(&nar));
    let source = match verified_cached_paths_by_store_path_hash
        .get(stored.hash())
        .into_iter()
        .flatten()
        .find(|cached_path| {
            cached_path.is_server_verified_and_matches_nar_hash_references_text_and_content_address(
                &nar_hash,
                &references_text,
                Some(&ca),
            )
        }) {
        Some(cached_path) => InlineCommitSource::Existing(cached_path.id),
        None => {
            let client_ref_basenames: Vec<String> = stored_reference_paths
                .iter()
                .map(|path| mapper.outbound(path).base())
                .collect();
            let (compressed, hashes) = compress_nar_and_compute_hashes_and_sizes(
                &nar,
                &client_ref_basenames,
                UploadedStorePathAndContentAddress {
                    store_path: record.original_client_derivation_store_path(),
                    content_address: Some(content_address),
                },
            )?;
            InlineCommitSource::Compressed { compressed, hashes }
        }
    };
    Ok((
        record,
        stored,
        mapped_stored_reference_basenames,
        ca,
        source,
    ))
}

fn unmapped_store_paths_message(project: ProjectId, error: &impl std::fmt::Display) -> String {
    warn!(%project, %error, "The scheduler can't map the store path for a project. The evaluation can't finish.");
    "Evaluation can't continue because the server can't map this project's store paths.".to_owned()
}

fn not_uploaded_or_mismatching(path: &str) -> String {
    format!("derivation file {path} was not uploaded or does not match its path")
}

#[derive(Debug, thiserror::Error)]
#[error("The graph writer did not save the report batch for evaluation {evaluation_id}.")]
pub struct GraphWriterDidNotSaveReportBatchError {
    pub evaluation_id: EvaluationId,
    #[source]
    pub graph_writer_error: anyhow::Error,
}

impl Scheduler {
    pub async fn handle_eval_status_update(
        &self,
        worker_id: &str,
        job_id: &str,
        new_status: gradient_entity::evaluation::EvaluationStatus,
    ) {
        let Some(PendingJob::Eval(PendingEvalJob {
            evaluation_id,
            continuation: None,
            ..
        })) = self
            .get_job_for_reporting_worker(worker_id, job_id, "evaluation status")
            .await
        else {
            return;
        };
        match by_id::<EEvaluation, _>(&self.db.worker_db, evaluation_id).await {
            Ok(Some(eval)) => {
                if let Err(e) =
                    gradient_db::status::update_evaluation_status(&self.db, eval, new_status).await
                {
                    warn!(error = %e, %evaluation_id, "failed to update the evaluation status");
                }
            }
            Ok(None) => warn!(%evaluation_id, "evaluation not found for status update"),
            Err(e) => {
                warn!(error = %e, %evaluation_id, "failed to fetch evaluation for status update")
            }
        }
    }

    pub async fn persist_fetch_result(
        &self,
        worker_id: &str,
        job_id: &str,
        flake_source: Option<String>,
        flake_generated: bool,
        nix_channel_pins: Vec<NixChannelInputPinned>,
    ) {
        use sea_orm::Set;

        let Some(PendingJob::Eval(PendingEvalJob {
            evaluation_id,
            task_id,
            continuation: None,
            job,
            ..
        })) = self
            .get_job_for_reporting_worker(worker_id, job_id, "fetch result")
            .await
        else {
            return;
        };
        if let Some(task) = task_id
            && let Err(e) =
                gradient_db::tasks::record_fetch(&self.db.worker_db, task, now(), None).await
        {
            warn!(error = %e, %task, "failed to record repository fetch");
        }
        let Some(path) = flake_source else { return };
        let pins: Vec<AEvaluationChannelPin> = nix_channel_pins
            .into_iter()
            .filter(|pinned| {
                flake_generated
                    && worker_pin_matches_job_channel(job.nix_channels.as_deref(), pinned)
            })
            .map(|pinned| AEvaluationChannelPin {
                evaluation: Set(evaluation_id),
                name: Set(pinned.name),
                url: Set(pinned.url),
                locked_url: Set(pinned.pin.locked_url),
                nar_hash: Set(pinned.pin.nar_hash),
                last_modified: Set(pinned.pin.last_modified),
            })
            .collect();
        if let Err(e) = write_fetch_result(
            &self.db.worker_db,
            evaluation_id,
            path,
            flake_generated,
            pins,
        )
        .await
        {
            warn!(error = %e, %evaluation_id, "failed to persist flake_source and pins for nix channels");
        }
    }

    pub async fn persist_input_update_result(
        &self,
        worker_id: &str,
        job_id: &str,
        candidate_lock: String,
        bumped: Vec<gradient_wire::types::BumpedInputWire>,
    ) {
        use gradient_entity::evaluation_input_update as eiu;
        use sea_orm::{
            ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, Set,
        };

        let Some(PendingJob::Eval(j)) = self
            .get_job_for_reporting_worker(worker_id, job_id, "input update result")
            .await
        else {
            return;
        };
        let evaluation_id = j.evaluation_id;

        let bumped_json = serde_json::json!(
            bumped
                .iter()
                .map(|b| serde_json::json!({
                    "name": b.name,
                    "old_rev": b.old_rev,
                    "new_rev": b.new_rev,
                }))
                .collect::<Vec<_>>()
        );

        let sidecar = match eiu::Entity::find()
            .filter(eiu::Column::Evaluation.eq(evaluation_id))
            .one(&self.db.worker_db)
            .await
        {
            Ok(Some(s)) => s,
            Ok(None) => {
                warn!(%evaluation_id, "input_update sidecar missing for result");
                return;
            }
            Err(e) => {
                warn!(error = %e, %evaluation_id, "loading input_update sidecar");
                return;
            }
        };

        let mut am = sidecar.into_active_model();
        am.candidate_lock = Set(Some(candidate_lock));
        am.bumped_inputs = Set(Some(bumped_json));
        am.updated_at = Set(gradient_types::now());
        if let Err(e) = am.update(&self.db.worker_db).await {
            warn!(error = %e, %evaluation_id, "failed to persist input_update result");
        }
    }

    pub async fn persist_input_update_expansion(
        &self,
        worker_id: &str,
        job_id: &str,
        matched: Vec<String>,
    ) {
        use sea_orm::{ColumnTrait, QueryFilter};

        let Some(PendingJob::Eval(j)) = self
            .get_job_for_reporting_worker(worker_id, job_id, "input update expansion")
            .await
        else {
            return;
        };
        let evaluation_id = j.evaluation_id;
        let db = &self.db.worker_db;

        let eval = match by_id::<EEvaluation, _>(db, evaluation_id).await {
            Ok(Some(e)) => e,
            _ => {
                warn!(%evaluation_id, "input_update expansion: evaluation missing");
                return;
            }
        };
        let Some(task_id) = eval.task else {
            return;
        };
        let sidecar = match gradient_entity::evaluation_input_update::Entity::find()
            .filter(gradient_entity::evaluation_input_update::Column::Evaluation.eq(evaluation_id))
            .one(db)
            .await
        {
            Ok(Some(s)) => s,
            _ => {
                warn!(%evaluation_id, "input_update expansion: sidecar missing");
                return;
            }
        };
        let task = match by_id::<ETask, _>(db, task_id).await {
            Ok(Some(p)) => p,
            _ => {
                warn!(%task_id, "input_update expansion: task missing");
                return;
            }
        };

        use gradient_ci::StartedBy;
        match gradient_ci::trigger::fan_out_expansion(
            db,
            &task,
            gradient_ci::trigger::InputUpdateStart {
                commit: sidecar.base_commit,
                branch: sidecar.base_branch,
            },
            matched,
            eval.trigger,
            eval.started_by
                .map(StartedBy::User)
                .or(eval.started_by_api_key_id.map(StartedBy::ApiKey)),
        )
        .await
        {
            Ok(created) => {
                debug!(%evaluation_id, count = created.len(), "fanned out input_update expansion")
            }
            Err(e) => warn!(error = %e, %evaluation_id, "input_update fan-out failed"),
        }
    }

    #[tracing::instrument(level = "debug", skip_all, fields(%job_id, derivations = derivations.len()))]
    pub async fn handle_eval_result(
        &self,
        worker_id: &str,
        job_id: &str,
        derivations: Vec<DiscoveredDerivation>,
        warnings: Vec<String>,
        errors: Vec<String>,
    ) -> Result<()> {
        let Some(checked) = self
            .store_derivation_files(worker_id, job_id, derivations, warnings, errors)
            .await?
        else {
            return Ok(());
        };
        self.save_checked_report(worker_id, job_id, checked).await
    }

    async fn find_reported_eval_job(
        &self,
        worker_id: &str,
        job_id: &str,
    ) -> Result<Option<(PendingEvalJob, DispatchedJobId)>> {
        let found = self
            .get_job_and_assignment_id_for_reporting_worker(worker_id, job_id, "evaluation result")
            .await
            .inspect_err(|_| {
                self.shards_taken_after_drop
                    .record_dropped_result(worker_id, job_id);
            })?;
        match found {
            Some((PendingJob::Eval(job), assignment_id)) => Ok(Some((job, assignment_id))),
            Some(_) => anyhow::bail!("job {} is not an eval job", job_id),
            None => Ok(None),
        }
    }

    #[tracing::instrument(level = "debug", skip_all, fields(%job_id, derivations = derivations.len()))]
    pub async fn store_derivation_files(
        &self,
        worker_id: &str,
        job_id: &str,
        derivations: Vec<DiscoveredDerivation>,
        warnings: Vec<String>,
        errors: Vec<String>,
    ) -> Result<Option<CheckedEvaluationReport>> {
        let Some((job, assignment_id)) = self.find_reported_eval_job(worker_id, job_id).await?
        else {
            return Ok(None);
        };
        let (entry_points, derivations): (Vec<_>, Vec<_>) = derivations
            .into_iter()
            .partition(|derivation| derivation.already_stored);
        let entry_points = entry_points
            .into_iter()
            .map(|reported| DiscoveredDerivation {
                attr: reported.attr,
                drv_path: reported.drv_path,
                licenses: reported.licenses,
                exec: reported.exec,
                already_stored: true,
                ..Default::default()
            })
            .collect();
        let check_result = match self.db.project_mapper(job.project_id).await {
            Ok(mapper) => self
                .verify_and_store_evaluation_batch_derivations(
                    worker_id,
                    assignment_id,
                    job.project_id,
                    &mapper,
                    derivations,
                )
                .await
                .map_err(|message| mapper.rewrite_stored_store_paths_in_text_to_outbound(&message)),
            Err(error) => Err(unmapped_store_paths_message(job.project_id, &error)),
        };
        Ok(Some(CheckedEvaluationReport {
            check_result,
            entry_points,
            warnings,
            errors,
        }))
    }

    #[tracing::instrument(level = "debug", skip_all, fields(%job_id))]
    pub async fn save_checked_report(
        &self,
        worker_id: &str,
        job_id: &str,
        checked: CheckedEvaluationReport,
    ) -> Result<()> {
        let Some((job, _)) = self.find_reported_eval_job(worker_id, job_id).await? else {
            return Ok(());
        };
        let CheckedEvaluationReport {
            check_result,
            entry_points,
            warnings,
            errors,
        } = checked;
        let (mut derivations, inline_drv_nar_commits) = match check_result {
            Ok(checked) => checked,
            Err(message) => {
                self.mark_evaluation_failed_with_message(job.evaluation_id, &message)
                    .await;
                return Ok(());
            }
        };

        let project = job.project_id;
        let mapper = match self.db.project_mapper(project).await {
            Ok(mapper) => mapper,
            Err(error) => {
                let message = unmapped_store_paths_message(project, &error);
                self.mark_evaluation_failed_with_message(job.evaluation_id, &message)
                    .await;
                return Ok(());
            }
        };

        let reported = match map_verified_derivation_records_by_store_path(
            derivations
                .iter()
                .map(|batch_entry| &batch_entry.store_path_verified_derivation_record),
        ) {
            Ok(reported) => reported,
            Err(error) => {
                self.mark_evaluation_failed_with_message(
                    job.evaluation_id,
                    &mapper.rewrite_stored_store_paths_in_text_to_outbound(&format!("{error:#}")),
                )
                .await;
                return Ok(());
            }
        };
        if self.db.config.trust.isolate_projects {
            let message = match self.find_disallowed_input(project, &reported).await {
                Ok(None) => None,
                Ok(Some((drv, input))) => Some(format!(
                    "{drv} needs {input}, but the project did not store {input} and none of its caches contain it."
                )),
                Err(error) => {
                    warn!(%project, error = %error, "Failed to check which input derivations of the evaluation report the project stored");
                    Some("The server can't look up the stored derivation files in the database. The server log records the cause. Run the evaluation again.".to_owned())
                }
            };
            if let Some(message) = message {
                self.mark_evaluation_failed_with_message(
                    job.evaluation_id,
                    &mapper.rewrite_stored_store_paths_in_text_to_outbound(&message),
                )
                .await;
                return Ok(());
            }
        }
        let source = ReportedInputDerivationFileAndHashModuloSource {
            db: &self.db,
            reported,
        };
        let roots: Vec<String> = source.reported.keys().cloned().collect();
        let derivation_closure_check_read_derivations_and_verified_hash_modulos_for_equal_client_and_stored_paths = match read_transitive_input_derivations_checking_input_addressed_output_paths(
            &source, &roots,
        )
        .await
        {
            Ok(derivation_closure_check_read_derivations_and_verified_hash_modulos_for_equal_client_and_stored_paths) => derivation_closure_check_read_derivations_and_verified_hash_modulos_for_equal_client_and_stored_paths,
            Err(error) => {
                warn!(%project, error = %error, "The closure check failed for the derivation files that were reported.");
                self.mark_evaluation_failed_with_message(
                    job.evaluation_id,
                    &mapper.rewrite_stored_store_paths_in_text_to_outbound(&format!(
                        "The server rejected the derivation file that was reported: {error:#}"
                    )),
                )
                .await;
                return Ok(());
            }
        };
        for batch_entry in &mut derivations {
            batch_entry.closure_checked_hash_modulo = StorePath::parse_stored(
                batch_entry
                    .store_path_verified_derivation_record
                    .derivation_file_store_path(),
            )
            .ok()
            .and_then(|path| {
                derivation_closure_check_read_derivations_and_verified_hash_modulos_for_equal_client_and_stored_paths
                    .verified_hash_modulo_by_stored_derivation_path_for_equal_client_and_stored_paths
                    .get(&path.full())
                    .cloned()
            });
        }

        let entry_points = self
            .retain_allowed_entry_points(&job, &mapper, entry_points)
            .await;

        let report = match self
            .graph
            .record(RecordBatch {
                evaluation: job.evaluation_id,
                task: job.task_id,
                derivations,
                warnings,
                errors,
                continuation: job.continuation,
                inline_drv_nar_commits,
                entry_points,
            })
            .await
        {
            Ok(report) => report,
            Err(graph_writer_error) => {
                self.record_report_batch_save_failure_and_mark_evaluation_failed(
                    job_id,
                    job.evaluation_id,
                    &graph_writer_error,
                )
                .await;
                return Err(GraphWriterDidNotSaveReportBatchError {
                    evaluation_id: job.evaluation_id,
                    graph_writer_error,
                }
                .into());
            }
        };
        if report.exec_entry_points > 0 {
            self.refresh_pre_warm().await;
        }

        Ok(())
    }

    async fn retain_allowed_entry_points(
        &self,
        job: &PendingEvalJob,
        mapper: &StorePathMapper,
        entry_points: Vec<DiscoveredDerivation>,
    ) -> Vec<DiscoveredDerivation> {
        if entry_points.is_empty() || job.walk_mode != WalkMode::Pruned {
            return Vec::new();
        }
        let mut hash_and_entry_point: Vec<(String, DiscoveredDerivation)> = entry_points
            .into_iter()
            .filter_map(|entry_point| {
                let path = StorePath::parse_stored(&entry_point.drv_path).ok()?;
                let same_path_for_client = mapper.outbound(&path).full() == path.full();
                same_path_for_client.then(|| (path.hash().to_owned(), entry_point))
            })
            .collect();
        if self.db.config.trust.isolate_projects {
            let hashes: HashSet<String> = hash_and_entry_point
                .iter()
                .map(|(hash, _)| hash.clone())
                .collect();
            let allowed = project_allowed_hashes(
                &self.db.worker_db,
                job.project_id,
                hashes.into_iter().collect(),
            )
            .await
            .unwrap_or_else(|error| {
                warn!(project = %job.project_id, error = %error, "Failed to check which known entry points the project stored. The server left them out and the worker reports them again in full.");
                HashSet::new()
            });
            hash_and_entry_point.retain(|(hash, _)| allowed.contains(hash));
        }
        hash_and_entry_point
            .into_iter()
            .map(|(_, entry_point)| entry_point)
            .collect()
    }

    async fn verify_and_store_evaluation_batch_derivations(
        &self,
        worker_id: &str,
        assignment_id: DispatchedJobId,
        project: ProjectId,
        mapper: &StorePathMapper,
        derivations: Vec<DiscoveredDerivation>,
    ) -> Result<(Vec<EvaluationBatchDerivation>, Vec<NarCommit>), String> {
        let (inline_drv_derivations, uploaded_drv_derivations): (Vec<_>, Vec<_>) = derivations
            .into_iter()
            .partition(|derivation| derivation.drv_bytes.is_some());
        let mut verified = Vec::with_capacity(inline_drv_derivations.len());
        let mut commits = Vec::with_capacity(inline_drv_derivations.len());
        if !inline_drv_derivations.is_empty() {
            let evaluation_worker = self
                .evaluation_worker_producer(worker_id, assignment_id, project)
                .await
                .map_err(|error| {
                    warn!(%project, %worker_id, %assignment_id, error = format!("{error:#}"), "Failed to look up the worker that sent the derivation files of the evaluation");
                    "The server can't find the worker for this evaluation. Run the evaluation again."
                        .to_owned()
                })?;
            let evaluation_worker = &evaluation_worker;
            let verified_cached_paths_by_store_path_hash = Arc::new(
                self.load_cached_paths_by_hash(&inline_drv_derivations)
                    .await
                    .map_err(|error| {
                        warn!(%project, error = format!("{error:#}"), "Failed to look up the stored copies of the derivation files sent inside the evaluation result");
                        "The server can't look up the stored derivation files in the database. The server log records the cause. Run the evaluation again.".to_owned()
                    })?,
            );
            let verified_inline_drvs = futures::stream::iter(inline_drv_derivations)
                .map(|mut reported| {
                    let mapper = mapper.clone();
                    let verified_cached_paths_by_store_path_hash =
                        Arc::clone(&verified_cached_paths_by_store_path_hash);
                    async move {
                        let drv_bytes = reported.drv_bytes.take().unwrap_or_default();
                        match Self::verify_derivation_file_for_write(
                                mapper,
                                evaluation_worker,
                                verified_cached_paths_by_store_path_hash,
                                reported.drv_path.clone(),
                                drv_bytes,
                            )
                            .await
                        {
                            Ok((record, commit, unstored_nar)) => Ok((
                                EvaluationBatchDerivation {
                                    store_path_verified_derivation_record: record,
                                    attr: reported.attr,
                                    ifd: reported.ifd,
                                    licenses: reported.licenses,
                                    exec: reported.exec,
                                    closure_checked_hash_modulo: None,
                                },
                                commit,
                                unstored_nar,
                            )),
                            Err(error) => {
                                warn!(%project, drv_path = %reported.drv_path, error = format!("{error:#}"), "Failed to verify the derivation file sent inside the evaluation result");
                                Err(not_uploaded_or_mismatching(&reported.drv_path))
                            }
                        }
                    }
                })
                .buffered(MAX_CONCURRENT_DERIVATION_FILES)
                .try_collect::<Vec<_>>()
                .await?;
            let mut unstored_nars = Vec::new();
            for (derivation, commit, unstored_nar) in verified_inline_drvs {
                verified.push(derivation);
                commits.push(commit);
                unstored_nars.extend(unstored_nar.map(|(key, nar)| (key, nar.into())));
            }
            self.db
                .storage
                .nar_storage
                .write_batch_and_sync(unstored_nars)
                .await
                .map_err(|error| {
                    warn!(%project, error = format!("{error:#}"), "Failed to store the derivation files sent inside the evaluation result");
                    "The server can't write the derivation files of the evaluation to storage. The server log records the cause. Run the evaluation again.".to_owned()
                })?;
        }
        if !uploaded_drv_derivations.is_empty() {
            verified.extend(
                self.load_trusted_evaluation_batch_derivations(
                    project,
                    mapper,
                    uploaded_drv_derivations,
                )
                .await?,
            );
        }
        Ok((verified, commits))
    }

    async fn find_disallowed_input(
        &self,
        project: ProjectId,
        reported: &HashMap<String, StorePathVerifiedDerivationRecord>,
    ) -> Result<Option<(String, String)>> {
        let mut inputs = BTreeMap::new();
        for (drv, record) in reported {
            for input in record.to_discovered_derivation().dependencies {
                let input = StorePath::parse_stored(&input)?;
                if !reported.contains_key(&input.full()) {
                    inputs.insert(input.hash().to_owned(), (drv.clone(), input.full()));
                }
            }
        }
        let hashes: Vec<String> = inputs.keys().cloned().collect();
        let mut allowed = HashSet::new();
        for chunk in hashes.chunks(gradient_db::IN_CHUNK_SIZE) {
            allowed
                .extend(project_allowed_hashes(&self.db.worker_db, project, chunk.to_vec()).await?);
        }
        Ok(inputs
            .into_iter()
            .find(|(hash, _)| !allowed.contains(hash))
            .map(|(_, pair)| pair))
    }

    async fn evaluation_worker_producer(
        &self,
        worker_id: &str,
        assignment_id: DispatchedJobId,
        project: ProjectId,
    ) -> Result<StoredContentProducer> {
        let credentials =
            find_worker_credentials_for_project_job(&self.db.worker_db, worker_id, project).await?;
        Ok(StoredContentProducer::Worker {
            project,
            credentials,
            dispatched_job: Some(assignment_id),
        })
    }

    async fn verify_derivation_file_for_write(
        mapper: StorePathMapper,
        evaluation_worker: &StoredContentProducer,
        verified_cached_paths_by_store_path_hash: Arc<HashMap<String, Vec<MCachedPath>>>,
        drv_path: String,
        drv_bytes: Vec<u8>,
    ) -> Result<(
        StorePathVerifiedDerivationRecord,
        NarCommit,
        Option<(String, Vec<u8>)>,
    )> {
        let (record, stored, mapped_stored_reference_basenames, ca, source) =
            tokio::task::spawn_blocking(move || {
                verify_and_compress_drv_bytes(
                    &mapper,
                    &verified_cached_paths_by_store_path_hash,
                    &drv_path,
                    &drv_bytes,
                )
            })
            .await
            .context(
                "A background task failed before it returned a result. The failure happened during verification and compression of a derivation file that came inline.",
            )??;
        let (content, unstored_nar) = match source {
            InlineCommitSource::Existing(cached_path_id) => (
                NarCommitContent::ExistingServerVerifiedCachedPathId(cached_path_id),
                None,
            ),
            InlineCommitSource::Compressed { compressed, hashes } => {
                let key = hashes.object_storage_key_for_store_path_hash_and_compressed_file_sha256(
                    stored.hash(),
                );
                (
                    NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(hashes),
                    Some((key, compressed)),
                )
            }
        };
        let commit = NarCommit {
            store_path: stored.full(),
            content,
            references: mapped_stored_reference_basenames,
            deriver: None,
            ca: Some(ca),
            producer: evaluation_worker.clone(),
        };
        Ok((record, commit, unstored_nar))
    }

    async fn load_cached_paths_by_hash(
        &self,
        inline_drv_derivations: &[DiscoveredDerivation],
    ) -> Result<HashMap<String, Vec<MCachedPath>>> {
        let hashes = inline_drv_derivations
            .iter()
            .filter_map(|derivation| StorePath::parse_stored(&derivation.drv_path).ok())
            .map(|path| path.hash().to_owned())
            .collect::<Vec<_>>();
        let mut verified_cached_paths_by_store_path_hash: HashMap<String, Vec<MCachedPath>> =
            HashMap::new();
        for cached_path in ECachedPath::find()
            .filter(CCachedPath::Hash.is_in(hashes))
            .filter(CCachedPath::ServerComputedStorePath.eq(true))
            .all(&self.db.worker_db)
            .await?
        {
            verified_cached_paths_by_store_path_hash
                .entry(cached_path.hash.clone())
                .or_default()
                .push(cached_path);
        }
        Ok(verified_cached_paths_by_store_path_hash)
    }

    async fn load_trusted_evaluation_batch_derivations(
        &self,
        project: ProjectId,
        mapper: &StorePathMapper,
        reported: Vec<DiscoveredDerivation>,
    ) -> Result<Vec<EvaluationBatchDerivation>, String> {
        let stored_paths = reported
            .iter()
            .map(|reported| {
                StorePath::parse_stored(&reported.drv_path)
                    .map_err(|_| not_uploaded_or_mismatching(&reported.drv_path))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let bases = stored_paths.iter().map(StorePath::base).collect::<Vec<_>>();
        let reported_count = reported.len();
        let records = load_verified_trusted_derivation_records(
            &self.db.worker_db,
            &self.db.storage.nar_storage,
            mapper,
            project,
            &bases,
        )
        .await
        .map_err(|error| {
            warn!(%project, error = format!("{error:#}"), "Failed to look up the trusted copies of the reported derivation files");
            "The server can't look up the stored derivation files in the database. The server log records the cause. Run the evaluation again.".to_owned()
        })?;

        let verified = reported
            .into_iter()
            .zip(stored_paths.iter().zip(&bases))
            .zip(records)
            .map(|((reported, (stored_path, base)), record)| {
                let record = match record {
                    Ok(Some(record)) => record,
                    Ok(None) => return Err(not_uploaded_or_mismatching(&stored_path.full())),
                    Err(error) if error.is::<DerivationFileStorageReadError>() => {
                        warn!(%project, drv_path = %base, error = format!("{error:#}"), "Failed to read the derivation file from storage");
                        return Err(format!(
                            "{error}. The server log records the cause. Run the evaluation again."
                        ));
                    }
                    Err(error) => {
                        warn!(%project, drv_path = %base, error = format!("{error:#}"), "Failed to validate the derivation file");
                        return Err(not_uploaded_or_mismatching(&stored_path.full()));
                    }
                };
                Ok(EvaluationBatchDerivation {
                    store_path_verified_derivation_record: record,
                    attr: reported.attr,
                    ifd: reported.ifd,
                    licenses: reported.licenses,
                    exec: reported.exec,
                    closure_checked_hash_modulo: None,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if verified.len() < reported_count {
            warn!(%project, verified = verified.len(), reported = reported_count, "The read of the reported derivation files ended early without a failed file");
            return Err(
                "The server didn't read every reported derivation file. Run the evaluation again."
                    .to_owned(),
            );
        }
        Ok(verified)
    }

    pub(crate) async fn record_report_batch_save_failure_and_mark_evaluation_failed(
        &self,
        job_id: &str,
        evaluation_id: EvaluationId,
        graph_writer_error: &anyhow::Error,
    ) {
        let report_batch_not_saved_failure_message =
            derivation_save_failure_user_message(graph_writer_error);
        let marked_on_running_job = self
            .store_job_failure_message(
                job_id,
                evaluation_id,
                &report_batch_not_saved_failure_message,
            )
            .await;
        if !self
            .set_failed_with_graph_insert_error(
                evaluation_id,
                &report_batch_not_saved_failure_message,
            )
            .await
        {
            return;
        }
        // The graph writer can be down at this point. Evaluation jobs for this evaluation can still run, so the scheduler can abort the builds at the end of those jobs. No running jobs create a later point for the abort, so the abort can happen here.
        if marked_on_running_job {
            self.cancel_evaluation_jobs(evaluation_id, &[]).await;
        } else {
            self.abort_failed_evaluation(evaluation_id).await;
        }
    }

    async fn store_job_failure_message(
        &self,
        job_id: &str,
        evaluation_id: EvaluationId,
        message: &str,
    ) -> bool {
        let (job_id, message) = (job_id.to_owned(), message.to_owned());
        self.call(|reply| SchedulerMsg::MarkEvaluationJobReportBatchLost {
            job_id,
            evaluation_id,
            message,
            reply,
        })
        .await
        .unwrap_or_else(|error| {
            warn!(%evaluation_id, error = %error, "failed to record on the evaluation job that the scheduler did not save a report batch");
            false
        })
    }

    pub async fn mark_evaluation_failed_for_refused_message(
        &self,
        worker_id: &str,
        job_id: &str,
        message: &str,
    ) {
        match self
            .get_job_and_assignment_id_for_reporting_worker(
                worker_id,
                job_id,
                "rejected evaluation result",
            )
            .await
        {
            Ok(Some((PendingJob::Eval(job), _))) => {
                self.store_job_failure_message(job_id, job.evaluation_id, message)
                    .await;
                self.mark_evaluation_failed_with_message(job.evaluation_id, message)
                    .await;
            }
            Ok(_) => {}
            Err(_) => self
                .shards_taken_after_drop
                .record_dropped_result(worker_id, job_id),
        }
    }

    pub(crate) async fn mark_evaluation_failed_with_message(
        &self,
        evaluation_id: EvaluationId,
        message: &str,
    ) {
        if self
            .set_failed_with_graph_insert_error(evaluation_id, message)
            .await
        {
            self.abort_failed_evaluation(evaluation_id).await;
        }
    }

    async fn set_failed_with_graph_insert_error(
        &self,
        evaluation_id: EvaluationId,
        message: &str,
    ) -> bool {
        let eval = match by_id::<EEvaluation, _>(&self.db.worker_db, evaluation_id).await {
            Ok(Some(eval)) => eval,
            Ok(None) => {
                warn!(%evaluation_id, "evaluation not found for status update");
                return false;
            }
            Err(e) => {
                warn!(error = %e, %evaluation_id, "failed to fetch evaluation for status update");
                return false;
            }
        };
        match update_evaluation_status_with_error(
            &self.db,
            eval,
            EvaluationStatus::Failed,
            &EvaluationFailure::GraphInsert(message),
        )
        .await
        {
            Ok(_) => true,
            Err(e) => {
                warn!(error = %e, %evaluation_id, "failed to fail the evaluation");
                false
            }
        }
    }

    pub async fn record_eval_message(
        &self,
        worker_id: &str,
        job_id: &str,
        level: gradient_wire::types::EvalMessageLevel,
        source: String,
        message: String,
    ) -> Result<()> {
        let Some(evaluation_id) = self
            .get_job_for_reporting_worker(worker_id, job_id, "evaluation message")
            .await
            .map(|j| j.evaluation_id())
        else {
            return Ok(());
        };

        let entity_level = match level {
            gradient_wire::types::EvalMessageLevel::Error => {
                gradient_entity::evaluation_message::MessageLevel::Error
            }
            gradient_wire::types::EvalMessageLevel::Warning => {
                gradient_entity::evaluation_message::MessageLevel::Warning
            }
            gradient_wire::types::EvalMessageLevel::Notice => {
                gradient_entity::evaluation_message::MessageLevel::Notice
            }
        };

        gradient_db::status::insert_worker_message(
            &self.db.worker_db,
            evaluation_id,
            entity_level,
            message,
            source,
        )
        .await
        .map_err(Into::into)
    }
}

struct ReportedInputDerivationFileAndHashModuloSource<'a> {
    db: &'a gradient_db::DbContext,
    reported: HashMap<String, StorePathVerifiedDerivationRecord>,
}

impl DrvSource for ReportedInputDerivationFileAndHashModuloSource<'_> {
    type Drv = StorePathVerifiedDerivationRecord;

    async fn read(&self, drv_path: &str) -> anyhow::Result<Option<Self::Drv>> {
        Ok(self.reported.get(drv_path).cloned())
    }

    async fn read_stored_derivation_hash_modulo_text_for_drv_paths(
        &self,
        drv_paths: &[String],
    ) -> anyhow::Result<HashMap<String, String>> {
        load_stored_derivation_hash_modulo_text_by_store_path_for_chunk(
            &self.db.worker_db,
            drv_paths,
        )
        .await
    }

    fn error_for_input_derivation_without_readable_drv_or_stored_verified_hash(
        &self,
        input: &str,
        dependent: &str,
    ) -> anyhow::Error {
        anyhow::anyhow!(
            "{input} is an input derivation of {dependent}. The evaluation worker has not reported the `.drv` file for {input}. The database does not hold a verified hash modulo for {input}. Two causes are possible.\n\nEvaluation workers older than the server report dependent derivations first. Upgrade the evaluation worker together with the server.\n\nThe cleanup of old unreferenced derivation rows deleted the row for {input} during this evaluation. Run the evaluation again."
        )
    }
}

async fn write_fetch_result(
    db: &gradient_db::WorkerDb,
    evaluation_id: EvaluationId,
    flake_source: String,
    flake_generated: bool,
    pins: Vec<AEvaluationChannelPin>,
) -> Result<(), sea_orm::DbErr> {
    use sea_orm::{ColumnTrait, QueryFilter, Set, TransactionTrait};

    let txn = db.begin().await?;
    let updated = EEvaluation::update_many()
        .set(gradient_entity::evaluation::ActiveModel {
            flake_source: Set(Some(flake_source)),
            flake_generated: Set(flake_generated),
            ..Default::default()
        })
        .filter(CEvaluation::Id.eq(evaluation_id))
        .filter(CEvaluation::Status.is_not_in(EvaluationStatus::TERMINAL))
        .filter(CEvaluation::Status.ne(EvaluationStatus::Building))
        .exec(&txn)
        .await?;
    if updated.rows_affected == 0 {
        warn!(%evaluation_id, "The evaluation ended before the fetch result arrived. The server discarded the result.");
        return txn.rollback().await;
    }

    EEvaluationChannelPin::delete_many()
        .filter(CEvaluationChannelPin::Evaluation.eq(evaluation_id))
        .exec(&txn)
        .await?;
    if !pins.is_empty() {
        EEvaluationChannelPin::insert_many(pins).exec(&txn).await?;
    }
    txn.commit().await
}

fn worker_pin_matches_job_channel(
    channels: Option<&[NixChannelInput]>,
    pinned: &NixChannelInputPinned,
) -> bool {
    channels.into_iter().flatten().any(|channel| {
        channel.name == pinned.name
            && channel.url == pinned.url
            && channel.pin.as_ref().is_none_or(|pin| *pin == pinned.pin)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::types::NixChannelPin;

    #[test]
    fn worker_pin_requires_matching_job_channel() {
        let pin = |nar_hash: &str| NixChannelPin {
            locked_url: "https://example.com/nixexprs.tar.xz".into(),
            nar_hash: nar_hash.into(),
            last_modified: 1,
        };
        let pinned = NixChannelInputPinned {
            name: "nixpkgs".into(),
            url: "https://example.com/nixexprs.tar.xz".into(),
            pin: pin("sha256-a"),
        };
        let channel = |name: &str, pin: Option<NixChannelPin>| NixChannelInput {
            name: name.into(),
            url: pinned.url.clone(),
            pin,
        };

        assert!(worker_pin_matches_job_channel(
            Some(&[channel("nixpkgs", None)]),
            &pinned
        ));
        assert!(worker_pin_matches_job_channel(
            Some(&[channel("nixpkgs", Some(pin("sha256-a")))]),
            &pinned
        ));
        assert!(!worker_pin_matches_job_channel(
            Some(&[channel("nixpkgs", Some(pin("sha256-b")))]),
            &pinned
        ));
        assert!(!worker_pin_matches_job_channel(
            Some(&[channel("home-manager", None)]),
            &pinned
        ));
        assert!(!worker_pin_matches_job_channel(None, &pinned));
    }
}
