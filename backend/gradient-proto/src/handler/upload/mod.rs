/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod commit;
mod output_bytes;
mod table;
mod upload_outputs;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gradient_db::DbContext;
use gradient_db::caches::capacity::{FreeBytesForUploads, estimate_stored_bytes};
use gradient_db::open_multipart_upload_queries::{
    delete_multipart_upload_record, record_nar_upload_grant,
};
use gradient_db::scheduling::assignment_record::exec_job_of_key;
use gradient_db::store_path_content_variant_reader_choice::trusted_content_variants_for_project_by_store_path_hash_best_ranked_first_up_to_count_per_hash;
use gradient_storage::admission::{AdmissionSession, Admitted, ObjectKey, UploadPermit};
use gradient_storage::eval_cache_segment::{
    CheckedEvalCacheFingerprint, SEGMENT_MAX_BYTES, eval_cache_segment_key,
};
use gradient_storage::{PartialStore, PartialWriter, StorageTarget, exec_output_key, upload_lease};
use gradient_types::exec::{ContinueFileError, MAX_CONTINUE_FILE_BYTES};
use gradient_types::ids::{CacheId, DispatchedJobId, ProjectId, WorkerConnectionId};
use gradient_types::{StorePath, StorePathMapper};
use gradient_wire::messages::ServerMessage;
use gradient_wire::types::{
    CONTINUE_OUTPUT, GrantTarget, UploadMetadata, UploadObject, UploadOutcome, UploadedNar,
    check_output_path,
};
use sha2::{Digest, Sha256};
use tracing::warn;
use uuid::Uuid;

use super::SessionHandles;
use super::inbound::{InboundContext, UploadAssignment};
use super::socket::{ProtoWriter, send_server_msg};
use super::store_paths::outbound_message;
use output_bytes::{InFlightOutputBytes, OutputByteReservation};
pub(super) use table::{
    Granted, Lease, Queued, TemporaryNarUploadObject, Transfer, UploadTable,
    UploadedStorePathDeriverChoice,
};
pub(super) use upload_outputs::reject_outputs_with_reason;

const EARLY_UPLOAD_LIMIT_REACHED: &str = "The server already has too many uploads of builds with uncommitted inputs. Send outputs after the build output report.";

pub(super) struct UploadSession {
    pub admission: AdmissionSession,
    pub table: UploadTable,
    pub partials: PartialStore,
    pub retain_up_to: u64,
    pub idle_lease: Duration,
    pub upload_storage_by_job_id: HashMap<String, FreeBytesForUploads>,
    pub in_flight_output_bytes_by_job_id: InFlightOutputBytes,
}

pub(super) fn nar_key(store_path: &str) -> Option<String> {
    StorePath::parse_stored(store_path)
        .ok()
        .map(|path| path.hash().to_owned())
}

fn max_passthrough_upload_bytes_for_declared_size(size: u64) -> u64 {
    size.saturating_add(size / 128).saturating_add(1024 * 1024)
}

fn partial_token(key: &ObjectKey) -> String {
    match key {
        ObjectKey::Nar(s) | ObjectKey::EvalCache(s) => s.clone(),
        ObjectKey::Rest(s) => hex::encode(Sha256::digest(s.as_bytes())),
    }
}

impl InboundContext<'_> {
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn on_assigned_upload_request(
        &mut self,
        assignment: UploadAssignment,
        request_id: u64,
        object: UploadObject,
        size: u64,
        uploads: &mut UploadSession,
    ) {
        let (job_id, project) = (assignment.job_id.clone(), assignment.project);
        let mut output_byte_reservation = None;
        let (key, segment_cache) = match &object {
            UploadObject::Nar { store_path } => match nar_key(store_path) {
                Some(hash) => (ObjectKey::Nar(hash), None),
                None => {
                    return self
                        .settle(
                            request_id,
                            UploadOutcome::Rejected {
                                reason: format!("malformed upload object {object:?}"),
                            },
                        )
                        .await;
                }
            },
            UploadObject::EvalCache { .. } => {
                return self
                    .settle(
                        request_id,
                        UploadOutcome::Rejected {
                            reason: "whole eval cache blobs are no longer accepted".into(),
                        },
                    )
                    .await;
            }
            UploadObject::ExecOutput { job, path } => {
                match self.exec_output_object(&job_id, job, path, size) {
                    Ok(key) => {
                        match self
                            .admit_exec_output_upload_by_declared_size(
                                &job_id,
                                path,
                                size,
                                &uploads.in_flight_output_bytes_by_job_id,
                            )
                            .await
                        {
                            Ok(reservation) => output_byte_reservation = reservation,
                            Err(refusal) => return self.settle(request_id, refusal).await,
                        }
                        (ObjectKey::Rest(key), None)
                    }
                    Err(reason) => {
                        return self
                            .settle(request_id, UploadOutcome::Rejected { reason })
                            .await;
                    }
                }
            }
            UploadObject::EvalCacheSegment { .. } if size > SEGMENT_MAX_BYTES as u64 => {
                return self
                    .settle(
                        request_id,
                        UploadOutcome::Rejected {
                            reason: format!(
                                "eval cache segment of {size} bytes exceeds {SEGMENT_MAX_BYTES}"
                            ),
                        },
                    )
                    .await;
            }
            UploadObject::EvalCacheSegment { fingerprint } => {
                match self.parse_fingerprint_for_active_evaluation_job(&job_id, fingerprint) {
                    Ok(_)
                        if !self
                            .active
                            .allows_project_credentials_and_privileged_actions(&job_id) =>
                    {
                        return self.grant(request_id, GrantTarget::Skip).await;
                    }
                    Ok(fingerprint) => match self.eval_cache_target(project, &fingerprint).await {
                        Some((cache, key)) => (ObjectKey::EvalCache(key), Some(cache)),
                        None => return self.grant(request_id, GrantTarget::Skip).await,
                    },
                    Err(reason) => {
                        return self
                            .settle(request_id, UploadOutcome::Rejected { reason })
                            .await;
                    }
                }
            }
        };
        let early_upload = if assignment.outputs_reported.must_wait() {
            let Some(reservation) = uploads.admission.reserve_early_upload(1, size) else {
                let reason = EARLY_UPLOAD_LIMIT_REACHED.to_owned();
                let refusal = UploadOutcome::EarlyUploadLimitReached { reason };
                return self.settle(request_id, refusal).await;
            };
            Some(reservation)
        } else {
            None
        };
        let stored = estimate_stored_bytes(self.handles.db.config.nar_store_kind, size);
        if matches!(key, ObjectKey::Nar(_))
            && let Some(outcome) = self
                .admit_nar_upload_by_declared_size(&job_id, project, stored, uploads)
                .await
        {
            return self.settle(request_id, outcome).await;
        }
        let priority = gradient_wire::messages::is_small_upload(size);
        let queued = Queued {
            assignment,
            object,
            segment_cache,
            size,
            output_byte_reservation,
            early_upload,
        };
        let queued = uploads.table.queue(request_id, queued);
        if !queued || !uploads.admission.request(request_id, key, size, priority) {
            if queued {
                uploads.table.remove(request_id);
            }
            return self
                .settle(
                    request_id,
                    UploadOutcome::Rejected {
                        reason: format!("request {request_id} is already open"),
                    },
                )
                .await;
        }
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn on_upload_admitted(
        &mut self,
        admitted: Admitted,
        uploads: &mut UploadSession,
    ) -> Option<impl Future<Output = TransferReply> + Send + 'static> {
        let Admitted {
            id,
            object: key,
            permit,
        } = admitted;
        let queued = uploads.table.queued(id)?;
        if self.project_trusts_uploaded_derivation_file(queued).await {
            uploads.table.remove(id);
            drop(permit);
            self.grant(id, GrantTarget::Skip).await;
            return None;
        }
        let opener = UploadTransferOpener {
            handles: self.handles.clone(),
            worker_connection: self.scheduler.current_worker_connection_id(self.peer_id),
            peer_id: self.peer_id.to_owned(),
            partials: uploads.partials.clone(),
            retain_up_to: uploads.retain_up_to,
            idle_lease: uploads.idle_lease,
        };
        let size = queued.size;
        Some(async move {
            TransferReply {
                opened: opener.open(&key, size, &permit).await,
                id,
                key,
                permit,
            }
        })
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn on_upload_admission_result(
        &mut self,
        reply: TransferReply,
        uploads: &mut UploadSession,
    ) {
        let Some(queued) = uploads.table.take_queued(reply.id) else {
            return reply.abandon(&self.handles.db).await;
        };
        let TransferReply {
            id,
            key,
            permit,
            opened,
        } = reply;
        match opened {
            Ok((target, transfer, lease)) => {
                uploads.table.grant(
                    id,
                    Granted {
                        key,
                        segment_cache: queued.segment_cache,
                        assignment: queued.assignment,
                        object: queued.object,
                        size: queued.size,
                        permit,
                        output_byte_reservation: queued.output_byte_reservation,
                        early_upload: queued.early_upload,
                        transfer,
                        lease,
                        finished: None,
                        final_seen: false,
                    },
                );
                self.grant(id, target).await;
            }
            Err(e) => {
                warn!(peer_id = %self.peer_id, request_id = id, error = %e, "upload target failed");
                drop(permit);
                self.settle(
                    id,
                    UploadOutcome::Retry {
                        reason: format!("{e:#}"),
                    },
                )
                .await;
            }
        }
    }

    #[cfg(test)]
    async fn admit_upload_and_wait(&mut self, admitted: Admitted, uploads: &mut UploadSession) {
        if let Some(opening) = self.on_upload_admitted(admitted, uploads).await {
            let reply = opening.await;
            self.on_upload_admission_result(reply, uploads).await;
        }
    }

    fn exec_output_object(
        &self,
        job_id: &str,
        job: &str,
        path: &str,
        size: u64,
    ) -> Result<String, String> {
        if self.active.exec_attempt(job_id).is_none() {
            return Err(format!("job {job_id} has no running exec attempt"));
        }
        let Some(exec_job) = exec_job_of_key(job_id).filter(|id| id.to_string() == job) else {
            return Err(format!(
                "an output of job {job} does not belong to {job_id}"
            ));
        };
        check_output_path(path).map_err(|e| e.to_string())?;
        if path == CONTINUE_OUTPUT && size > MAX_CONTINUE_FILE_BYTES as u64 {
            return Err(
                ContinueFileError::TooLarge(usize::try_from(size).unwrap_or(usize::MAX))
                    .to_string(),
            );
        }

        Ok(exec_output_key(exec_job.into_inner(), path))
    }

    fn parse_fingerprint_for_active_evaluation_job(
        &self,
        job_id: &str,
        fingerprint: &str,
    ) -> Result<CheckedEvalCacheFingerprint, String> {
        if self.active.eval(job_id).is_none() {
            return Err(format!(
                "Job {job_id} is not an evaluation. Only evaluations can upload segments of the eval cache."
            ));
        }
        CheckedEvalCacheFingerprint::parse(fingerprint).map_err(|e| format!("{e:#}"))
    }

    async fn eval_cache_target(
        &self,
        project: ProjectId,
        fingerprint: &CheckedEvalCacheFingerprint,
    ) -> Option<(CacheId, String)> {
        let db = &self.handles.db.worker_db;
        let writable = gradient_db::cache_paths::project_write_caches(db, project)
            .await
            .unwrap_or_else(|e| {
                warn!(peer_id = %self.peer_id, %project, error = %e, "writable caches lookup failed");
                Vec::new()
            });
        let &target = writable.first()?;
        Some((
            target,
            eval_cache_segment_key(target, project, fingerprint, Uuid::now_v7()),
        ))
    }

    async fn project_trusts_uploaded_derivation_file(&self, queued: &Queued) -> bool {
        let UploadObject::Nar { store_path } = &queued.object else {
            return false;
        };
        if self
            .active
            .unapproved_fork_evaluation_id(&queued.assignment.job_id)
            .is_some()
        {
            return false;
        }
        let Some(stored) = StorePath::parse_stored(store_path)
            .ok()
            .filter(StorePath::is_derivation)
        else {
            return false;
        };
        let trusted: Vec<gradient_types::MCachedPath> =
            trusted_content_variants_for_project_by_store_path_hash_best_ranked_first_up_to_count_per_hash(
                &self.handles.db.worker_db,
                queued.assignment.project,
                &[stored.hash().to_owned()],
                1,
            )
            .await
            .inspect_err(|error| {
                warn!(peer_id = %self.peer_id, project = %queued.assignment.project, %store_path, error = format!("{error:#}"), "trusted derivation file lookup failed");
            })
            .map(|variants| variants.into_values().flatten().collect())
            .unwrap_or_default();
        if trusted.is_empty() {
            return false;
        }
        self.handles
            .db
            .queue_store_path_hashes_for_unsigned_signature_placeholder_insertion(
                queued.assignment.project,
                [stored.hash().to_owned()],
            );
        super::nar::commit_existing_paths(
            self.handles,
            self.peer_id,
            queued.assignment.project,
            trusted,
        );
        true
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn on_upload_chunk(
        &mut self,
        request_id: u64,
        offset: u64,
        data: &[u8],
        is_final: bool,
        uploads: &mut UploadSession,
    ) {
        let reject = |reason| UploadOutcome::Rejected { reason };
        let verdict = match uploads.table.granted_mut(request_id) {
            Some(Granted {
                transfer: Transfer::Passthrough(writer),
                size,
                lease,
                final_seen,
                ..
            }) => {
                let bound = max_passthrough_upload_bytes_for_declared_size(*size);
                if offset != writer.len() {
                    let received = writer.len();
                    Err(reject(format!(
                        "chunk at offset {offset} follows {received} bytes"
                    )))
                } else if offset + data.len() as u64 > bound {
                    Err(reject(format!("upload exceeds {bound} bytes")))
                } else {
                    lease.touch(Instant::now());
                    *final_seen |= is_final;
                    let appended = writer.append(offset, data).await;
                    appended.map_err(|e| UploadOutcome::Retry {
                        reason: format!("staging failed: {e:#}"),
                    })
                }
            }
            _ => Err(reject(format!(
                "request {request_id} holds no passthrough grant"
            ))),
        };
        if let Err(outcome) = verdict {
            let outcome = match uploads.table.remove(request_id) {
                Some(Granted {
                    transfer: Transfer::Passthrough(writer),
                    ..
                }) => {
                    let resumed = writer.resumed();
                    discard_received_bytes(*writer).await;
                    match outcome {
                        UploadOutcome::Rejected { reason } if resumed => {
                            UploadOutcome::Retry { reason }
                        }
                        outcome => outcome,
                    }
                }
                removed => {
                    uploads.admission.cancel(request_id);
                    if let Some(granted) = removed {
                        abandon_transfer(&self.handles.db, &granted.key, granted.transfer).await;
                    }
                    outcome
                }
            };
            return self.settle(request_id, outcome).await;
        }
        if is_final && let Some(granted) = uploads.table.take_granted(request_id) {
            match granted.finished {
                Some(_) => self.commit(request_id, granted),
                None => uploads.table.grant(request_id, granted),
            }
        }
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn on_upload_finished(
        &mut self,
        request_id: u64,
        metadata: UploadMetadata,
        uploads: &mut UploadSession,
    ) {
        let Some(mut granted) = uploads.table.take_granted(request_id) else {
            return self
                .settle(
                    request_id,
                    UploadOutcome::Rejected {
                        reason: format!("request {request_id} holds no grant"),
                    },
                )
                .await;
        };
        granted.finished = Some(metadata);
        if matches!(granted.transfer, Transfer::Passthrough(_)) && !granted.final_seen {
            return uploads.table.grant(request_id, granted);
        }
        self.commit(request_id, granted);
    }

    fn commit(&self, request_id: u64, granted: Granted) {
        let Some(metadata) = granted.finished else {
            return;
        };
        let UploadAssignment {
            job_id,
            project,
            id,
            outputs_reported,
        } = granted.assignment;
        let c = commit::Commit {
            scheduler: Arc::clone(self.scheduler),
            writer: self.writer.clone(),
            handles: self.handles.clone(),
            peer_id: self.peer_id.to_owned(),
            request_id,
            project,
            dispatched_job: id,
            fork_evaluation_id: self.active.unapproved_fork_evaluation_id(&job_id),
            active: self.active.clone(),
            key: granted.key,
            segment_cache: granted.segment_cache,
            object: match granted.object {
                UploadObject::Nar { store_path } => commit::CommittedUpload::Nar {
                    deriver_decision: self
                        .active
                        .deriver_decision_for_job_upload(&job_id, &store_path),
                    store_path,
                },
                other => commit::CommittedUpload::Other(other),
            },
            transfer: granted.transfer,
            metadata,
            server_granted_upload_size_bytes: granted.size,
            permit: granted.permit,
            output_byte_reservation: granted.output_byte_reservation,
            early_upload: granted.early_upload,
            outputs_reported,
            job_id,
        };
        self.handles.db.shutdown.spawn(commit::run(c));
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn on_upload_outputs(
        &mut self,
        assignment: Result<UploadAssignment, UploadOutcome>,
        request_id: u64,
        nars: Vec<UploadedNar>,
        mapper: StorePathMapper,
        uploads: &mut UploadSession,
    ) {
        let writer = self.writer.clone();
        let assignment = match assignment {
            Ok(assignment) => assignment,
            Err(refusal) => {
                let reason = upload_outputs::rejection_reason(refusal).unwrap_or_default();
                let rejected = reject_outputs_with_reason(&nars, &reason);
                return send_upload_path_results(&writer, request_id, rejected, &mapper).await;
            }
        };
        let (job_id, project) = (&assignment.job_id, assignment.project);
        let bytes = nars.iter().map(|nar| nar.data.len() as u64).sum();
        let early_upload = assignment
            .outputs_reported
            .must_wait()
            .then(|| uploads.admission.reserve_early_upload(nars.len(), bytes));
        if matches!(early_upload, Some(None)) {
            let rejected = reject_outputs_with_reason(&nars, EARLY_UPLOAD_LIMIT_REACHED);
            return send_upload_path_results(&writer, request_id, rejected, &mapper).await;
        }
        let (nars, mut rejected) = upload_outputs::select_nars_by_size(nars);
        let mut admitted = Vec::with_capacity(nars.len());
        for nar in nars {
            let size = nar.data.len() as u64;
            match self
                .admit_nar_upload_by_declared_size(job_id, project, size, uploads)
                .await
            {
                Some(refusal) => rejected.extend(
                    upload_outputs::rejection_reason(refusal)
                        .map(|reason| (nar.store_path, reason)),
                ),
                None => admitted.push(nar),
            }
        }
        let task = upload_outputs::UploadTask {
            scheduler: Arc::clone(self.scheduler),
            handles: self.handles.clone(),
            active: self.active.clone(),
            peer_id: self.peer_id.to_owned(),
            project,
            mapper,
        };
        self.handles.db.shutdown.spawn(async move {
            let refused = task.verify_and_store_nars(assignment, admitted);
            rejected.extend(refused.await);
            drop(early_upload);
            send_upload_path_results(&writer, request_id, rejected, &task.mapper).await;
        });
    }

    pub(super) async fn on_upload_cancel(&mut self, request_id: u64, uploads: &mut UploadSession) {
        uploads.admission.cancel(request_id);
        if let Some(granted) = uploads.table.remove(request_id) {
            abandon_transfer(&self.handles.db, &granted.key, granted.transfer).await;
        }
    }

    async fn admit_nar_upload_by_declared_size(
        &self,
        job_id: &str,
        project: ProjectId,
        size: u64,
        uploads: &mut UploadSession,
    ) -> Option<UploadOutcome> {
        let db = &self.handles.db;
        let admitted = uploads
            .upload_storage_by_job_id
            .entry(job_id.to_owned())
            .or_default()
            .admit_upload_to_project_writable_caches(
                &db.worker_db,
                &db.wake,
                project,
                db.config.cache.max_storage_gb,
                size,
            )
            .await;
        match admitted {
            Ok(refusal) => refusal.map(|reason| {
                if let Some(assignment_id) = self.active.assignment_id(job_id) {
                    self.active.mark_cache_full(job_id, assignment_id);
                }
                UploadOutcome::CacheFull { reason }
            }),
            Err(e) => {
                warn!(peer_id = %self.peer_id, %project, error = %e, "Storage limit check failed");
                Some(UploadOutcome::Retry {
                    reason: "Failed to check the storage limit for the project caches. Retry the upload.".into(),
                })
            }
        }
    }

    async fn admit_exec_output_upload_by_declared_size(
        &self,
        job_id: &str,
        path: &str,
        size: u64,
        in_flight_output_bytes: &InFlightOutputBytes,
    ) -> Result<Option<OutputByteReservation>, UploadOutcome> {
        let db = &self.handles.db;
        let cap = db.config.exec.max_output_bytes_per_job;
        let Some(exec_job) = exec_job_of_key(job_id).filter(|_| cap > 0) else {
            return Ok(None);
        };
        // Read in-flight bytes before the database total. Uploads that finish during the gap appear in both counts instead of zero counts.
        let in_flight = in_flight_output_bytes.reserved_bytes(exec_job);
        let stored = gradient_db::exec_jobs::outputs::other_output_bytes(
            &db.worker_db,
            exec_job,
            path,
        )
        .await
        .map_err(|e| {
            warn!(peer_id = %self.peer_id, job_id, error = %e, "exec output size check failed");
            UploadOutcome::Retry {
                reason: "Failed to check the output limit of the exec job. Retry the upload."
                    .into(),
            }
        })?;
        if stored.saturating_add(in_flight).saturating_add(size) > cap {
            return Err(UploadOutcome::Rejected {
                reason: format!(
                    "The output at {path} is {size} bytes, over the {cap}-byte cap for each exec job. The server already saved {stored} bytes. Other uploads for the job are still in progress and hold {in_flight} bytes."
                ),
            });
        }
        Ok(Some(in_flight_output_bytes.reserve_bytes(exec_job, size)))
    }

    pub(super) async fn forget_uploads(
        &mut self,
        job_id: &str,
        assignment_id: Option<DispatchedJobId>,
        uploads: &mut UploadSession,
    ) {
        uploads.upload_storage_by_job_id.remove(job_id);
        for (id, granted) in uploads.table.forget_job(job_id, assignment_id) {
            uploads.admission.cancel(id);
            if let Some(granted) = granted {
                abandon_transfer(&self.handles.db, &granted.key, granted.transfer).await;
            }
        }
    }

    pub(super) async fn sweep_uploads(&mut self, uploads: &mut UploadSession) {
        for (id, granted) in uploads.table.expired(Instant::now()) {
            abandon_transfer(&self.handles.db, &granted.key, granted.transfer).await;
            self.settle(
                id,
                UploadOutcome::Retry {
                    reason: "upload lease expired".into(),
                },
            )
            .await;
        }
    }
}

struct UploadTransferOpener {
    handles: SessionHandles,
    worker_connection: Option<WorkerConnectionId>,
    peer_id: String,
    partials: PartialStore,
    retain_up_to: u64,
    idle_lease: Duration,
}

impl UploadTransferOpener {
    #[tracing::instrument(level = "debug", skip_all)]
    async fn open(
        &self,
        key: &ObjectKey,
        size: u64,
        permit: &UploadPermit,
    ) -> anyhow::Result<(GrantTarget, Transfer, Lease)> {
        let target = self
            .handles
            .db
            .storage
            .nar_storage
            .upload_target(key, size)
            .await?;
        let now = Instant::now();
        let ttl = upload_lease(&target, size);
        let lease = match ttl {
            Some(ttl) => Lease::Until(now + ttl),
            None => Lease::Idle {
                last: now,
                idle: self.idle_lease,
            },
        };
        Ok(match target {
            StorageTarget::Passthrough => {
                let token = partial_token(key);
                let partial = format!("{}/{token}", self.peer_id);
                let received = match key {
                    ObjectKey::Nar(_) => self.partials.received_len(&partial, &token).await?,
                    ObjectKey::EvalCache(_) | ObjectKey::Rest(_) => 0,
                };
                let received = if received > max_passthrough_upload_bytes_for_declared_size(size) {
                    0
                } else {
                    received
                };
                let saved_on_local_disk =
                    self.handles.db.storage.nar_storage.local_base().is_some();
                let retain_up_to = if saved_on_local_disk {
                    self.retain_up_to
                } else {
                    0
                };
                let mut writer = self
                    .partials
                    .open_writer(&partial, &token, received, retain_up_to)
                    .await?;
                if saved_on_local_disk
                    && matches!(key, ObjectKey::Nar(_))
                    && let Some(slot) = permit.try_acquire_slot()
                {
                    writer.start_check(size, slot).await?;
                }
                (
                    GrantTarget::Passthrough {
                        resume_offset: received,
                    },
                    Transfer::Passthrough(Box::new(writer)),
                    lease,
                )
            }
            StorageTarget::Put { url } => (GrantTarget::Put { url }, Transfer::Put, lease),
            StorageTarget::PresignedPutToTemporaryUploadObject {
                url,
                temporary_nar_storage_key,
            } => (
                GrantTarget::Put { url },
                Transfer::PutToTemporaryUploadObject {
                    temporary_nar_storage_key,
                },
                lease,
            ),
            StorageTarget::Multipart {
                grant,
                temporary_nar_storage_key,
            } => {
                let upload_id = grant.upload_id.clone();
                let recorded = record_nar_upload_grant(
                    &self.handles.db.worker_db,
                    &temporary_nar_storage_key,
                    &upload_id,
                    self.worker_connection,
                    chrono::Utc::now().naive_utc()
                        + chrono::TimeDelta::from_std(ttl.unwrap_or_default())?,
                )
                .await;
                if let Err(error) = recorded {
                    abort_upload_and_delete_record(
                        &self.handles.db,
                        &temporary_nar_storage_key,
                        &upload_id,
                    )
                    .await;
                    return Err(error.into());
                }
                (
                    GrantTarget::Multipart(grant),
                    Transfer::Multipart {
                        upload_id,
                        temporary_nar_storage_key,
                    },
                    lease,
                )
            }
        })
    }
}

pub struct TransferReply {
    id: u64,
    key: ObjectKey,
    permit: UploadPermit,
    opened: anyhow::Result<(GrantTarget, Transfer, Lease)>,
}

impl TransferReply {
    pub(super) async fn abandon(self, db: &DbContext) {
        if let Ok((_, transfer, _)) = self.opened {
            abandon_transfer(db, &self.key, transfer).await;
        }
        drop(self.permit);
    }
}

async fn send_upload_path_results(
    writer: &ProtoWriter,
    request_id: u64,
    rejected: Vec<(String, String)>,
    mapper: &StorePathMapper,
) {
    let results = ServerMessage::UploadPathResults {
        request_id,
        rejected,
    };
    let _ = send_server_msg(writer, &outbound_message(results, mapper)).await;
}

pub(super) async fn abandon_transfer(db: &DbContext, key: &ObjectKey, transfer: Transfer) {
    if let Some(upload) = transfer.to_temporary_nar_upload_object() {
        let context = db.clone();
        db.shutdown.spawn(async move {
            abort_multipart_upload_and_delete_nar_upload_object(&context, upload).await;
        });
    }
    if let Transfer::Passthrough(writer) = transfer
        && !(matches!(key, ObjectKey::Nar(_)) && db.storage.nar_storage.local_base().is_some())
    {
        discard_received_bytes(*writer).await;
    }
}

async fn discard_received_bytes(writer: PartialWriter) {
    if let Err(error) = writer.discard().await {
        warn!(
            error = format!("{error:#}"),
            "Failed to delete the received bytes of an upload"
        );
    }
}

async fn abort_multipart_upload_and_delete_nar_upload_object(
    db: &DbContext,
    upload: TemporaryNarUploadObject,
) {
    let key = upload.temporary_nar_storage_key;
    if let Some(upload_id) = upload.multipart_upload_id {
        abort_upload_and_delete_record(db, &key, &upload_id).await;
    }
    if let Err(error) = db
        .storage
        .nar_storage
        .delete_temporary_nar_upload(&key)
        .await
    {
        warn!(%key, %error, "Failed to delete temporary NAR upload");
    }
}

async fn abort_upload_and_delete_record(db: &DbContext, key: &str, upload_id: &str) {
    match db.storage.nar_storage.abort_multipart(key, upload_id).await {
        Ok(()) => {
            if let Err(error) = delete_multipart_upload_record(&db.worker_db, key).await {
                warn!(%key, %error, "multipart upload record delete failed");
            }
        }
        Err(error) => {
            warn!(%key, upload_id, error = format!("{error:#}"), "multipart upload abort failed");
        }
    }
}

impl InboundContext<'_> {
    async fn grant(&self, request_id: u64, target: GrantTarget) {
        let _ = send_server_msg(
            self.writer,
            &ServerMessage::UploadGrant { request_id, target },
        )
        .await;
    }

    pub(super) async fn settle(&self, request_id: u64, outcome: UploadOutcome) {
        let _ = send_server_msg(
            self.writer,
            &ServerMessage::UploadCommitted {
                request_id,
                outcome,
            },
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handler::inbound::fixture::{
        JOB, TestSession, current_assignment, decode, job_waiting_for_output, pending_build,
        pending_build_job_for_project_with_output_store_paths, pending_exec,
    };
    use crate::handler::inbound::{ActiveJob, ActiveJobs, UPLOAD_FROM_EARLIER_ASSIGNMENT};
    use gradient_fixtures::mock::{empty_db, mock_db};
    use gradient_scheduler::jobs::PendingJob;
    use gradient_test_support::state::test_state;
    use gradient_types::MCachedPath;
    use gradient_types::exec::MAX_CONTINUE_FILE_BYTES;
    use gradient_types::ids::ExecJobAttemptId;
    use gradient_wire::messages::{ClientMessage, SMALL_UPLOAD_BYTES};
    use gradient_wire::types::CONTINUE_OUTPUT;

    impl InboundContext<'_> {
        async fn on_upload_request(
            &mut self,
            job_id: String,
            request_id: u64,
            object: UploadObject,
            size: u64,
            uploads: &mut UploadSession,
        ) {
            let assignment_id = self.active.assignment_id(&job_id);
            let request = ClientMessage::UploadRequest {
                job_id,
                assignment_id: assignment_id.map(|id| id.to_string()).unwrap_or_default(),
                built_before_input_confirmation: false,
                request_id,
                object,
                size,
            };
            self.handle(request, uploads).await;
        }
    }

    fn nar(c: char) -> UploadObject {
        UploadObject::Nar {
            store_path: format!("/nix/store/{}-p", c.to_string().repeat(32)),
        }
    }

    fn mock_database_with_no_project_cache_subscriptions() -> sea_orm::MockDatabase {
        mock_db().append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
    }

    fn unknown_path() -> sea_orm::DatabaseConnection {
        mock_database_with_no_project_cache_subscriptions()
            .append_query_results([Vec::<MCachedPath>::new()])
            .into_connection()
    }

    #[tokio::test]
    async fn test_worker_job_admits_first_nar_upload_reads_project_cache_free_storage_once_and_rejects_second_upload()
     {
        use gradient_entity::project_cache::CacheSubscriptionMode;
        let full = gradient_entity::cache::Model {
            max_storage_gb: 1,
            ..gradient_fixtures::rows::cache()
        };
        let small = i64::try_from(SMALL_UPLOAD_BYTES).unwrap();
        let free = gradient_db::caches::capacity::STORAGE_HEADROOM_BYTES + small / 2;
        let used = 1024 * 1024 * 1024 - free;
        let db = mock_db()
            .append_query_results([vec![gradient_fixtures::rows::project_cache_link(
                gradient_types::ids::ProjectCacheId::now_v7(),
                ProjectId::now_v7(),
                full.id,
                CacheSubscriptionMode::ReadWrite,
            )]])
            .append_query_results([vec![full.clone()]])
            .append_query_results([[std::collections::BTreeMap::from([(
                "total".to_owned(),
                sea_orm::Value::BigInt(Some(used)),
            )])]])
            .into_connection();
        let state = test_state(db.clone());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();

        ctx.on_upload_request(JOB.into(), 1, nar('a'), SMALL_UPLOAD_BYTES, uploads)
            .await;
        ctx.on_upload_request(JOB.into(), 2, nar('b'), SMALL_UPLOAD_BYTES, uploads)
            .await;

        let ServerMessage::UploadCommitted {
            request_id: 2,
            outcome: UploadOutcome::CacheFull { reason },
        } = decode(sent.try_recv().unwrap())
        else {
            panic!("only request 2 is refused as a full cache");
        };
        assert!(reason.contains(&full.name), "{reason}");
        assert_eq!(state.memory.upload_admission.in_flight(), 1);
        assert!(
            ctx.active
                .remove(JOB)
                .is_some_and(|job| job.cache_full_refusal),
            "the job keeps the full-cache refusal for its failure report"
        );
        let log = db.into_transaction_log();
        assert_eq!(log.len(), 3, "{log:?}");
    }

    #[tokio::test]
    async fn an_early_upload_over_the_limit_is_refused_until_the_output_report() {
        use gradient_wire::types::NarUploadMetadata;

        let state = test_state(unknown_path());
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let assignment = DispatchedJobId::now_v7();
        session.active = job_waiting_for_output(assignment);
        let (mut ctx, uploads) = session.split();
        let most_bytes_of_a_session = u64::MAX / 2;

        ctx.on_upload_request(JOB.into(), 1, nar('a'), most_bytes_of_a_session, uploads)
            .await;
        assert_eq!(admitted.try_recv().unwrap().id, 1);

        ctx.on_upload_request(JOB.into(), 2, nar('b'), 8, uploads)
            .await;
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadCommitted {
                request_id: 2,
                outcome: UploadOutcome::EarlyUploadLimitReached { .. }
            }
        ));
        let bundled = UploadedNar {
            store_path: format!("/nix/store/{}-p", "c".repeat(32)),
            data: bytes::Bytes::from_static(b"nar"),
            metadata: NarUploadMetadata {
                file_hash: String::new(),
                file_size: 3,
                nar_size: 3,
                nar_hash: String::new(),
                references: Vec::new(),
                deriver: None,
                ca: None,
                multipart: None,
            },
        };
        let mapper =
            StorePathMapper::for_cache(Arc::new(gradient_types::IdentityMapping), CacheId::nil());
        ctx.on_upload_outputs(
            Ok(current_assignment(ctx.active, JOB)),
            3,
            vec![bundled],
            mapper,
            uploads,
        )
        .await;
        let ServerMessage::UploadPathResults { rejected, .. } = decode(sent.try_recv().unwrap())
        else {
            panic!("the bundle gets its answer")
        };
        assert_eq!(rejected[0].1, EARLY_UPLOAD_LIMIT_REACHED);
        assert!(admitted.try_recv().is_err());

        ctx.active.record_waiting_uploads(JOB, assignment);
        ctx.on_upload_request(JOB.into(), 4, nar('b'), 8, uploads)
            .await;
        assert_eq!(admitted.try_recv().unwrap().id, 4);

        let (other, _admitted) = state.memory.upload_admission.open_session("other");
        assert!(other.reserve_early_upload(1, u64::MAX / 2 + 2).is_none());
        ctx.forget_uploads(JOB, Some(assignment), uploads).await;
        assert!(other.reserve_early_upload(1, u64::MAX / 2 + 2).is_some());
    }

    fn upload_request(assignment_id: &str, early: bool, request_id: u64) -> ClientMessage {
        ClientMessage::UploadRequest {
            job_id: JOB.into(),
            assignment_id: assignment_id.to_owned(),
            built_before_input_confirmation: early,
            request_id,
            object: nar('f'),
            size: 64,
        }
    }

    fn assigned_build(
        assignment_id: DispatchedJobId,
        project: ProjectId,
        waits_for_output_report: bool,
    ) -> ActiveJob {
        let mut job = job_waiting_for_output(assignment_id).remove(JOB).unwrap();
        let UploadObject::Nar { store_path } = nar('f') else {
            unreachable!()
        };
        job.pending =
            pending_build_job_for_project_with_output_store_paths(project, &[&store_path]);
        job.early_build_result = job.early_build_result.filter(|_| waits_for_output_report);
        job
    }

    #[tokio::test]
    async fn an_early_upload_is_never_recorded_for_the_next_assignment_of_its_job() {
        use super::commit::tests::{
            build_upload_metadata_with_matching_nar_hash_and_size,
            state_with_project_and_running_graph,
        };
        use sea_orm::EntityTrait as _;

        let (db, state, project, _secret) = state_with_project_and_running_graph(|s| s).await;
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let withdrawn = DispatchedJobId::now_v7();
        let early = assigned_build(withdrawn, project, true);
        session.active.insert(JOB.into(), early);
        let (mut ctx, uploads) = session.split();
        let nar_bytes = gradient_util::nar::single_file_nar(b"early", false);
        let (data, metadata) = build_upload_metadata_with_matching_nar_hash_and_size(&nar_bytes);
        ctx.handle(upload_request(&withdrawn.to_string(), true, 1), uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        let _grant = sent.try_recv().unwrap();

        let next = assigned_build(DispatchedJobId::now_v7(), project, false);
        ctx.active.insert(JOB.into(), next);
        ctx.on_upload_chunk(1, 0, &data, true, uploads).await;
        let finished = ClientMessage::UploadFinished {
            request_id: 1,
            metadata: metadata.clone(),
        };
        ctx.handle(finished, uploads).await;
        let UploadMetadata::Nar(metadata) = metadata else {
            unreachable!()
        };
        let bundle = ClientMessage::UploadOutputs {
            job_id: JOB.into(),
            assignment_id: withdrawn.to_string(),
            built_before_input_confirmation: true,
            request_id: 2,
            nars: vec![UploadedNar {
                store_path: format!("/nix/store/{}-p", "f".repeat(32)),
                data: data.into(),
                metadata: *metadata,
            }],
        };
        ctx.handle(bundle, uploads).await;

        for _ in 0..2 {
            let answer = tokio::time::timeout(Duration::from_secs(60), sent.recv());
            match decode(answer.await.expect("the server answers").unwrap()) {
                ServerMessage::UploadCommitted {
                    request_id: 1,
                    outcome: UploadOutcome::Rejected { .. },
                } => {}
                ServerMessage::UploadPathResults {
                    request_id: 2,
                    rejected,
                } => assert_eq!(rejected[0].1, UPLOAD_FROM_EARLIER_ASSIGNMENT),
                other => panic!("{other:?}"),
            }
        }
        let recorded = gradient_entity::cached_path::Entity::find()
            .all(&state.db().worker_db)
            .await
            .unwrap();
        assert_eq!(recorded.len(), 0);
        db.finish().await;
    }

    #[tokio::test]
    async fn only_upload_requests_of_the_current_assignment_are_accepted() {
        enum Answer {
            Admitted,
            Retry,
            UploadAfterOutputReport,
        }
        let current = DispatchedJobId::now_v7();
        let (current_id, earlier_id) = (current.to_string(), DispatchedJobId::now_v7().to_string());
        let requests = [
            (current_id.as_str(), false, false, Answer::Admitted),
            (current_id.as_str(), true, true, Answer::Admitted),
            (earlier_id.as_str(), true, false, Answer::Retry),
            (earlier_id.as_str(), true, true, Answer::Retry),
            (earlier_id.as_str(), false, false, Answer::Retry),
            ("", false, false, Answer::Admitted),
            ("", false, true, Answer::Retry),
            ("", true, true, Answer::Retry),
            (
                current_id.as_str(),
                true,
                false,
                Answer::UploadAfterOutputReport,
            ),
        ];
        for (stated, early, waits_for_output_report, expected) in requests {
            let state = test_state(unknown_path());
            let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
            let job = assigned_build(current, ProjectId::now_v7(), waits_for_output_report);
            session.active.insert(JOB.into(), job);
            let (mut ctx, uploads) = session.split();

            ctx.handle(upload_request(stated, early, 1), uploads).await;

            let refusal = sent.try_recv().ok().map(decode);
            let as_expected = match (&refusal, expected) {
                (None, Answer::Admitted) => admitted.try_recv().is_ok(),
                (
                    Some(ServerMessage::UploadCommitted {
                        outcome: UploadOutcome::Retry { reason },
                        ..
                    }),
                    Answer::Retry,
                ) => reason == UPLOAD_FROM_EARLIER_ASSIGNMENT,
                (
                    Some(ServerMessage::UploadCommitted {
                        outcome: UploadOutcome::EarlyUploadLimitReached { .. },
                        ..
                    }),
                    Answer::UploadAfterOutputReport,
                ) => true,
                _ => false,
            };
            assert!(
                as_expected,
                "{stated:?} early={early} waits={waits_for_output_report}: {refusal:?}"
            );
        }
    }

    async fn open_passthrough_for_nar_of_size(
        state: &Arc<gradient_core::ServerState>,
        size: u64,
    ) -> PartialWriter {
        let (session, mut admitted) = state.memory.upload_admission.open_session("test");
        let key = ObjectKey::Nar("a".repeat(32));
        session.request(1, key.clone(), size, size <= SMALL_UPLOAD_BYTES);
        let permit = admitted.recv().await.unwrap().permit;
        let dir = tempfile::TempDir::new().unwrap();
        let opener = UploadTransferOpener {
            handles: SessionHandles::from_state(state),
            worker_connection: None,
            peer_id: "w1".into(),
            partials: PartialStore::new(dir.path()).unwrap(),
            retain_up_to: SMALL_UPLOAD_BYTES,
            idle_lease: Duration::from_secs(60),
        };
        match opener.open(&key, size, &permit).await.unwrap() {
            (_, Transfer::Passthrough(writer), _) => *writer,
            _ => panic!("a passthrough upload"),
        }
    }

    #[tokio::test]
    async fn a_large_nar_for_the_local_disk_is_checked_while_it_arrives() {
        let state = test_state(empty_db());
        for (size, checked) in [
            (SMALL_UPLOAD_BYTES, false),
            (SMALL_UPLOAD_BYTES + 1, true),
            (1 << 30, true),
        ] {
            let mut writer = open_passthrough_for_nar_of_size(&state, size).await;
            assert_eq!(writer.take_check().is_some(), checked, "{size}");
        }
    }

    fn server_state_with_s3_storage(
        db: sea_orm::DatabaseConnection,
    ) -> Arc<gradient_core::ServerState> {
        let s3 = gradient_storage::NarStore::s3(
            "bucket",
            "us-east-1",
            Some("http://127.0.0.1:1"),
            Some("key"),
            Some("secret"),
            "",
            false,
            gradient_storage::S3Timeouts::default(),
        )
        .unwrap();
        gradient_test_support::state::TestState::new()
            .worker_db(db)
            .nar_storage(s3)
            .build()
    }

    #[tokio::test]
    async fn only_the_local_disk_keeps_the_bytes_of_an_interrupted_nar() {
        let bytes_and_token = 2;
        for (state, files) in [
            (test_state(unknown_path()), bytes_and_token),
            (server_state_with_s3_storage(unknown_path()), 0),
        ] {
            let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
            let (mut ctx, uploads) = session.split();
            ctx.on_upload_request(JOB.into(), 1, nar('i'), 8, uploads)
                .await;
            ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
                .await;
            assert!(matches!(
                decode(sent.try_recv().unwrap()),
                ServerMessage::UploadGrant { .. }
            ));
            ctx.on_upload_chunk(1, 0, b"nar", false, uploads).await;

            ctx.on_upload_cancel(1, uploads).await;

            let left = std::fs::read_dir(uploads.partials.root()).unwrap().count();
            assert_eq!(left, files);
            assert_eq!(state.memory.upload_admission.in_flight(), 0);
        }
    }

    #[tokio::test]
    async fn received_bytes_stay_in_memory_only_for_the_local_disk() {
        for (state, kept) in [
            (test_state(empty_db()), true),
            (server_state_with_s3_storage(empty_db()), false),
        ] {
            let mut writer = open_passthrough_for_nar_of_size(&state, 2 << 20).await;
            assert_eq!(writer.take_check().is_some(), kept);
            let staged = writer.finish_without_fsync().await.unwrap();
            assert_eq!(staged.bytes.is_some(), kept);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn received_bytes_that_the_disk_refuses_are_sent_again() {
        use nix::fcntl::{FcntlArg, SealFlag, fcntl};
        use nix::sys::memfd::{MFdFlags, memfd_create};
        use std::os::fd::AsRawFd as _;

        let state = test_state(unknown_path());
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        let full = memfd_create(c"full", MFdFlags::MFD_ALLOW_SEALING).unwrap();
        fcntl(&full, FcntlArg::F_ADD_SEALS(SealFlag::F_SEAL_GROW)).unwrap();
        let received = uploads
            .partials
            .path(&format!("{}/{}", ctx.peer_id, "n".repeat(32)));
        std::os::unix::fs::symlink(format!("/proc/self/fd/{}", full.as_raw_fd()), &received)
            .unwrap();
        ctx.on_upload_request(JOB.into(), 1, nar('n'), 2 << 20, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadGrant { .. }
        ));

        ctx.on_upload_chunk(1, 0, b"nar", false, uploads).await;

        let answer = decode(sent.try_recv().unwrap());
        assert!(
            matches!(
                answer,
                ServerMessage::UploadCommitted {
                    request_id: 1,
                    outcome: UploadOutcome::Retry { .. }
                }
            ),
            "{answer:?}"
        );
        assert!(std::fs::symlink_metadata(&received).is_err());
    }

    #[tokio::test]
    async fn worker_upload_request_for_nar_of_already_stored_path_gets_transfer_grant() {
        let stored = MCachedPath {
            hash: "h".repeat(32),
            nar_object_storage_key: "h".repeat(32),
            file_hash: Some("sha256:stored".into()),
            nar_hash: "sha256:stored-nar".into(),
            nar_size: 1,
            server_computed_hashes_and_sizes: true,
            ..Default::default()
        };
        let state = test_state(
            mock_database_with_no_project_cache_subscriptions()
                .append_query_results([vec![stored]])
                .into_connection(),
        );
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        ctx.on_upload_request(JOB.into(), 1, nar('h'), SMALL_UPLOAD_BYTES + 1, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadGrant {
                request_id: 1,
                target: GrantTarget::Passthrough { resume_offset: 0 }
            }
        ));
    }

    async fn grant_for_derivation_file_upload_with_trusted_variants(
        trusted: Vec<MCachedPath>,
    ) -> GrantTarget {
        let state = test_state(
            mock_database_with_no_project_cache_subscriptions()
                .append_query_results([trusted])
                .into_connection(),
        );
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        let drv = UploadObject::Nar {
            store_path: format!("/nix/store/{}-p.drv", "d".repeat(32)),
        };
        ctx.on_upload_request(JOB.into(), 1, drv, SMALL_UPLOAD_BYTES, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        let ServerMessage::UploadGrant {
            request_id: 1,
            target,
        } = decode(sent.try_recv().unwrap())
        else {
            panic!("request 1 is granted");
        };
        assert_eq!(
            state.memory.upload_admission.in_flight(),
            usize::from(!matches!(target, GrantTarget::Skip))
        );
        target
    }

    #[tokio::test]
    async fn derivation_file_upload_the_project_already_trusts_is_skipped() {
        let trusted = MCachedPath {
            hash: "d".repeat(32),
            nar_object_storage_key: "d".repeat(32),
            ..Default::default()
        };
        assert_eq!(
            grant_for_derivation_file_upload_with_trusted_variants(vec![trusted]).await,
            GrantTarget::Skip
        );
    }

    #[tokio::test]
    async fn derivation_file_upload_without_trusted_variant_gets_transfer_grant() {
        assert_eq!(
            grant_for_derivation_file_upload_with_trusted_variants(Vec::new()).await,
            GrantTarget::Passthrough { resume_offset: 0 }
        );
    }

    #[tokio::test]
    async fn a_small_request_is_granted_without_a_cache_index_lookup() {
        let state =
            test_state(mock_database_with_no_project_cache_subscriptions().into_connection());
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        ctx.on_upload_request(JOB.into(), 1, nar('s'), SMALL_UPLOAD_BYTES, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadGrant {
                request_id: 1,
                target: GrantTarget::Passthrough { resume_offset: 0 }
            }
        ));
    }

    #[tokio::test]
    async fn nar_upload_request_with_line_feed_in_store_path_name_is_rejected() {
        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        let object = UploadObject::Nar {
            store_path: format!("/nix/store/{}-p\nInjected: 1", "l".repeat(32)),
        };
        ctx.on_upload_request(JOB.into(), 1, object, SMALL_UPLOAD_BYTES, uploads)
            .await;
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadCommitted {
                request_id: 1,
                outcome: UploadOutcome::Rejected { .. }
            }
        ));
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
    }

    #[tokio::test]
    async fn a_request_for_a_job_this_session_does_not_run_is_rejected() {
        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        ctx.on_upload_request("build:unknown".into(), 1, nar('a'), 1, uploads)
            .await;
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadCommitted {
                request_id: 1,
                outcome: UploadOutcome::Rejected { .. }
            }
        ));
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
    }

    #[tokio::test]
    async fn test_worker_session_without_job_rejects_nar_upload_request() {
        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        session.active.remove(JOB);
        let (mut ctx, uploads) = session.split();
        ctx.on_upload_request(JOB.into(), 1, nar('a'), SMALL_UPLOAD_BYTES, uploads)
            .await;
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadCommitted {
                request_id: 1,
                outcome: UploadOutcome::Rejected { .. }
            }
        ));
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
    }

    #[test]
    fn an_upload_gets_an_assignment_only_for_a_running_job_or_fetch() {
        let active = ActiveJobs::default();
        let project = ProjectId::now_v7();
        active.insert_fetch("fetch:1".into(), project);
        let assignment = |job_id: &str, early| active.for_assignment(job_id.into(), "", early);

        assert!(assignment("fetch:1", false).is_ok_and(|found| found.project == project));
        for (job_id, early) in [("fetch:1", true), (JOB, true), (JOB, false)] {
            assert!(matches!(
                assignment(job_id, early),
                Err(UploadOutcome::Rejected { .. })
            ));
        }
    }

    #[tokio::test]
    async fn test_build_job_upload_of_other_derivation_output_path_is_allowed() {
        let state =
            test_state(mock_database_with_no_project_cache_subscriptions().into_connection());
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let own = format!("/nix/store/{}-own", "a".repeat(32));
        let other = format!("/nix/store/{}-other", "b".repeat(32));
        session.active.insert(
            "build:own".into(),
            ActiveJob {
                assignment_id: gradient_types::ids::DispatchedJobId::now_v7(),
                pending: pending_build_job_for_project_with_output_store_paths(
                    ProjectId::now_v7(),
                    &[&own],
                ),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        );
        let (mut ctx, uploads) = session.split();
        let object = UploadObject::Nar { store_path: other };
        ctx.on_upload_request("build:own".into(), 1, object, SMALL_UPLOAD_BYTES, uploads)
            .await;
        assert!(sent.try_recv().is_err());
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadGrant { request_id: 1, .. }
        ));
    }

    #[tokio::test]
    async fn build_job_upload_requests_for_its_own_derivation_output_paths_are_granted() {
        let state =
            test_state(mock_database_with_no_project_cache_subscriptions().into_connection());
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let out = format!("/nix/store/{}-out", "a".repeat(32));
        let dev = format!("/nix/store/{}-dev", "d".repeat(32));
        session.active.insert(
            "build:own".into(),
            ActiveJob {
                assignment_id: gradient_types::ids::DispatchedJobId::now_v7(),
                pending: pending_build_job_for_project_with_output_store_paths(
                    ProjectId::now_v7(),
                    &[&out, &dev],
                ),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        );
        let (mut ctx, uploads) = session.split();
        for (request_id, store_path) in [(1, out), (2, dev)] {
            let object = UploadObject::Nar { store_path };
            ctx.on_upload_request(
                "build:own".into(),
                request_id,
                object,
                SMALL_UPLOAD_BYTES,
                uploads,
            )
            .await;
            ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
                .await;
            assert!(matches!(
                decode(sent.try_recv().unwrap()),
                ServerMessage::UploadGrant { request_id: granted, .. } if granted == request_id
            ));
        }
    }

    #[tokio::test]
    async fn a_request_on_the_local_backend_is_granted_a_passthrough() {
        let state = test_state(unknown_path());
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        ctx.on_upload_request(JOB.into(), 1, nar('b'), 1024, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadGrant {
                request_id: 1,
                target: GrantTarget::Passthrough { resume_offset: 0 }
            }
        ));
        assert_eq!(state.memory.upload_admission.in_flight(), 1);
    }

    #[tokio::test]
    async fn a_chunk_before_its_grant_is_rejected_and_not_staged() {
        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        ctx.on_upload_chunk(9, 0, b"bytes", false, uploads).await;
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadCommitted {
                request_id: 9,
                outcome: UploadOutcome::Rejected { .. }
            }
        ));
    }

    #[tokio::test]
    async fn a_granted_passthrough_accepts_contiguous_chunks_and_rejects_a_gap() {
        let state = test_state(unknown_path());
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        ctx.on_upload_request(JOB.into(), 1, nar('c'), 1024, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        let _grant = sent.try_recv().unwrap();

        ctx.on_upload_chunk(1, 0, &[0u8; 16], false, uploads).await;
        assert!(
            sent.try_recv().is_err(),
            "a contiguous chunk is accepted silently"
        );
        ctx.on_upload_chunk(1, 32, &[0u8; 16], false, uploads).await;
        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadCommitted {
                request_id: 1,
                outcome: UploadOutcome::Rejected { .. }
            }
        ));
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
    }

    #[tokio::test]
    async fn an_expired_grant_is_told_to_retry_and_frees_its_permit() {
        let state = test_state(unknown_path());
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        uploads.idle_lease = Duration::ZERO;
        ctx.on_upload_request(JOB.into(), 1, nar('d'), 8, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        let _grant = sent.try_recv().unwrap();

        tokio::time::sleep(Duration::from_millis(5)).await;
        ctx.sweep_uploads(uploads).await;

        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadCommitted {
                request_id: 1,
                outcome: UploadOutcome::Retry { .. }
            }
        ));
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
    }

    /// The worker's writer is draining the control lane first, and `UploadFinished` can overtake
    /// the last chunks. The commit must wait for them.
    #[tokio::test]
    async fn a_finish_that_overtakes_the_final_chunk_waits_for_it() {
        let state = test_state(unknown_path());
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let UploadObject::Nar { store_path } = nar('f') else {
            unreachable!()
        };
        session.active.insert(
            "build:f".into(),
            ActiveJob {
                assignment_id: gradient_types::ids::DispatchedJobId::now_v7(),
                pending: pending_build_job_for_project_with_output_store_paths(
                    ProjectId::now_v7(),
                    &[&store_path],
                ),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        );
        let (mut ctx, uploads) = session.split();
        let uncompressed_nar_bytes = b"uncompressed nar bytes";
        let body = zstd::encode_all(&uncompressed_nar_bytes[..], 3).unwrap();
        ctx.on_upload_request("build:f".into(), 1, nar('f'), 64, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        let _grant = sent.try_recv().unwrap();

        ctx.on_upload_chunk(1, 0, &body[..8], false, uploads).await;
        ctx.on_upload_finished(
            1,
            UploadMetadata::Nar(Box::new(gradient_wire::types::NarUploadMetadata {
                file_hash: gradient_storage::file_hash_sri(&body),
                file_size: body.len() as u64,
                nar_size: uncompressed_nar_bytes.len() as u64,
                nar_hash: format!(
                    "sha256:{}",
                    hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
                        uncompressed_nar_bytes
                    ))
                ),
                references: Vec::new(),
                deriver: None,
                ca: None,
                multipart: None,
            })),
            uploads,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            sent.try_recv().is_err(),
            "nothing is committed before the final chunk"
        );

        ctx.on_upload_chunk(1, 8, &body[8..], false, uploads).await;
        ctx.on_upload_chunk(1, body.len() as u64, &[], true, uploads)
            .await;
        let committed = tokio::time::timeout(Duration::from_secs(60), sent.recv())
            .await
            .expect("the commit answers")
            .unwrap();
        assert!(
            !matches!(
                decode(committed),
                ServerMessage::UploadCommitted {
                    outcome: UploadOutcome::Rejected { .. },
                    ..
                }
            ),
            "the complete passthrough is not rejected"
        );
    }

    #[tokio::test]
    async fn a_failed_job_releases_its_granted_and_queued_uploads() {
        let state = test_state(unknown_path());
        let (mut session, _sent, mut admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        ctx.on_upload_request(JOB.into(), 1, nar('f'), 8, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        ctx.on_upload_request(JOB.into(), 2, nar('g'), 8, uploads)
            .await;
        assert_eq!(state.memory.upload_admission.in_flight(), 2);

        let failed = ClientMessage::JobFailed {
            job_id: JOB.into(),
            assignment_id: "not-this-dispatch".into(),
            error: "boom".into(),
            kind: gradient_wire::messages::BuildFailureKind::Transient,
            missing_paths: Vec::new(),
            spans: Vec::new(),
            elapsed_ms: 0,
            metrics: None,
        };
        ctx.handle(failed, uploads).await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;

        assert_eq!(state.memory.upload_admission.in_flight(), 0);
        assert!(uploads.table.is_empty());
    }

    #[tokio::test]
    async fn withdraw_assignment_removes_queued_and_granted_uploads() {
        let state = test_state(unknown_path());
        let (mut session, _sent, mut admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        ctx.on_upload_request(JOB.into(), 1, nar('f'), 8, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        ctx.on_upload_request(JOB.into(), 2, nar('g'), 8, uploads)
            .await;
        assert_eq!(state.memory.upload_admission.in_flight(), 2);

        let refused = ClientMessage::AssignJobResponse {
            job_id: JOB.into(),
            accepted: false,
            reason: None,
            endpoint: None,
            job_limit_exceeded: false,
        };
        ctx.handle(refused, uploads).await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;

        assert_eq!(state.memory.upload_admission.in_flight(), 0);
        assert!(uploads.table.is_empty());
    }

    #[tokio::test]
    async fn refuses_nar_upload_commit_and_stores_no_object_when_job_assignment_is_withdrawn() {
        let state = test_state(unknown_path());
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let UploadObject::Nar { store_path } = nar('w') else {
            unreachable!()
        };
        let nar_object_key = nar_key(&store_path).unwrap();
        session.active.insert(
            "build:w".into(),
            ActiveJob {
                assignment_id: gradient_types::ids::DispatchedJobId::now_v7(),
                pending: pending_build_job_for_project_with_output_store_paths(
                    ProjectId::now_v7(),
                    &[&store_path],
                ),
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        );
        let (mut ctx, uploads) = session.split();
        let uncompressed_nar_bytes = b"uncompressed nar bytes";
        let body = zstd::encode_all(&uncompressed_nar_bytes[..], 3).unwrap();
        ctx.on_upload_request("build:w".into(), 1, nar('w'), 64, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        let _grant = sent.try_recv().unwrap();
        ctx.on_upload_chunk(1, 0, &body, false, uploads).await;
        ctx.on_upload_chunk(1, body.len() as u64, &[], true, uploads)
            .await;

        ctx.active.remove("build:w");
        ctx.on_upload_finished(
            1,
            UploadMetadata::Nar(Box::new(gradient_wire::types::NarUploadMetadata {
                file_hash: gradient_storage::file_hash_sri(&body),
                file_size: body.len() as u64,
                nar_size: uncompressed_nar_bytes.len() as u64,
                nar_hash: format!(
                    "sha256:{}",
                    hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
                        uncompressed_nar_bytes
                    ))
                ),
                references: Vec::new(),
                deriver: None,
                ca: None,
                multipart: None,
            })),
            uploads,
        )
        .await;
        let committed = tokio::time::timeout(Duration::from_secs(60), sent.recv())
            .await
            .expect("the commit answers")
            .unwrap();

        assert!(
            matches!(
                decode(committed),
                ServerMessage::UploadCommitted {
                    outcome: UploadOutcome::Rejected { .. },
                    ..
                }
            ),
            "Commits for withdrawn jobs fail with a rejection."
        );
        assert!(
            state
                .nar_storage
                .get(&nar_object_key)
                .await
                .unwrap()
                .is_none()
        );
    }

    fn running_exec_job(session: &TestSession) -> (String, String) {
        let pending = pending_exec(ExecJobAttemptId::now_v7());
        let key = pending.job_key();
        let PendingJob::Exec(exec) = &pending else {
            unreachable!("pending_exec is an exec job")
        };
        let job = exec.exec_job.to_string();
        session.active.insert(
            key.clone(),
            ActiveJob {
                assignment_id: gradient_types::ids::DispatchedJobId::now_v7(),
                pending,
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        );
        (key, job)
    }

    fn exec_output(job: &str, path: &str) -> UploadObject {
        UploadObject::ExecOutput {
            job: job.into(),
            path: path.into(),
        }
    }

    fn rejection(bytes: bytes::Bytes) -> String {
        match decode(bytes) {
            ServerMessage::UploadCommitted {
                outcome: UploadOutcome::Rejected { reason },
                ..
            } => reason,
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    fn mock_database_with_exec_output_byte_sum(total: i64) -> sea_orm::DatabaseConnection {
        mock_db()
            .append_query_results([[std::collections::BTreeMap::from([(
                "total".to_owned(),
                sea_orm::Value::BigInt(Some(total)),
            )])]])
            .into_connection()
    }

    async fn first_answer_to_exec_output_upload_with_900_bytes_stored_and_cap_1000(
        size: u64,
    ) -> Option<ServerMessage> {
        let state = gradient_test_support::state::TestState::new()
            .worker_db(mock_database_with_exec_output_byte_sum(900))
            .config(|config| config.exec.max_output_bytes_per_job = 1000)
            .build();
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (key, job) = running_exec_job(&session);
        let (mut ctx, uploads) = session.split();

        ctx.on_upload_request(key, 1, exec_output(&job, "model/w.bin"), size, uploads)
            .await;

        sent.try_recv().ok().map(decode)
    }

    #[tokio::test]
    async fn an_exec_output_beyond_the_job_output_limit_is_rejected() {
        let answer =
            first_answer_to_exec_output_upload_with_900_bytes_stored_and_cap_1000(200).await;

        assert!(
            matches!(
                answer,
                Some(ServerMessage::UploadCommitted {
                    outcome: UploadOutcome::Rejected { .. },
                    ..
                })
            ),
            "{answer:?}"
        );
    }

    #[tokio::test]
    async fn an_exec_output_within_the_job_output_limit_is_not_rejected() {
        let answer =
            first_answer_to_exec_output_upload_with_900_bytes_stored_and_cap_1000(100).await;

        assert!(answer.is_none(), "{answer:?}");
    }

    #[tokio::test]
    async fn parallel_exec_output_uploads_count_against_the_job_output_limit_until_they_end() {
        let state = gradient_test_support::state::TestState::new()
            .worker_db(
                mock_db()
                    .append_query_results([0, 0, 0].map(|total| {
                        [std::collections::BTreeMap::from([(
                            "total".to_owned(),
                            sea_orm::Value::BigInt(Some(total)),
                        )])]
                    }))
                    .into_connection(),
            )
            .config(|config| config.exec.max_output_bytes_per_job = 1000)
            .build();
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (key, job) = running_exec_job(&session);
        let (mut ctx, uploads) = session.split();

        ctx.on_upload_request(key.clone(), 1, exec_output(&job, "a.bin"), 600, uploads)
            .await;
        assert!(sent.try_recv().is_err(), "the first upload is queued");
        ctx.on_upload_request(key.clone(), 2, exec_output(&job, "b.bin"), 600, uploads)
            .await;
        let reason = rejection(sent.try_recv().unwrap());
        assert!(reason.contains("1000"), "{reason}");

        ctx.on_upload_cancel(1, uploads).await;
        ctx.on_upload_request(key, 3, exec_output(&job, "b.bin"), 600, uploads)
            .await;
        assert!(
            sent.try_recv().is_err(),
            "the cancelled upload no longer counts"
        );
    }

    #[tokio::test]
    async fn an_exec_output_for_another_job_is_rejected() {
        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (key, _) = running_exec_job(&session);
        let (mut ctx, uploads) = session.split();
        let other = gradient_types::ids::ExecJobId::now_v7().to_string();

        ctx.on_upload_request(key, 1, exec_output(&other, "model/w.bin"), 3, uploads)
            .await;

        rejection(sent.try_recv().unwrap());
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
    }

    #[tokio::test]
    async fn an_output_path_outside_the_job_is_rejected() {
        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (key, job) = running_exec_job(&session);
        let (mut ctx, uploads) = session.split();

        ctx.on_upload_request(key, 1, exec_output(&job, "../x"), 3, uploads)
            .await;

        let reason = rejection(sent.try_recv().unwrap());
        assert!(reason.contains("../x"), "{reason}");
    }

    #[tokio::test]
    async fn an_oversized_continue_file_is_rejected_before_the_grant() {
        let state = test_state(empty_db());
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (key, job) = running_exec_job(&session);
        let (mut ctx, uploads) = session.split();
        let size = MAX_CONTINUE_FILE_BYTES as u64 + 1;

        ctx.on_upload_request(key, 1, exec_output(&job, CONTINUE_OUTPUT), size, uploads)
            .await;

        rejection(sent.try_recv().unwrap());
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
    }

    #[tokio::test]
    async fn upload_with_size_near_u64_max_does_not_wrap_passthrough_chunk_limit() {
        let state = gradient_test_support::state::TestState::new()
            .worker_db(empty_db())
            .config(|config| config.exec.max_output_bytes_per_job = 0)
            .build();
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (key, job) = running_exec_job(&session);
        let (mut ctx, uploads) = session.split();
        let chunk = vec![0u8; 2 * 1024 * 1024];

        for (request_id, size) in [(1, u64::MAX), (2, u64::MAX - 1), (3, u64::MAX / 129 * 128)] {
            let object = exec_output(&job, &format!("model/w{request_id}.bin"));
            ctx.on_upload_request(key.clone(), request_id, object, size, uploads)
                .await;
            ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
                .await;
            assert!(matches!(
                decode(sent.try_recv().unwrap()),
                ServerMessage::UploadGrant {
                    target: GrantTarget::Passthrough { resume_offset: 0 },
                    ..
                }
            ));

            ctx.on_upload_chunk(request_id, 0, &chunk, false, uploads)
                .await;
            assert!(
                sent.try_recv().is_err(),
                "the chunk of size {size} is staged"
            );
            ctx.on_upload_cancel(request_id, uploads).await;
            assert_eq!(state.memory.upload_admission.in_flight(), 0);
        }
    }

    #[tokio::test]
    async fn a_partly_received_exec_output_starts_again_at_zero() {
        let state = gradient_test_support::state::TestState::new()
            .worker_db(empty_db())
            .config(|config| config.exec.max_output_bytes_per_job = 0)
            .build();
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (key, job) = running_exec_job(&session);
        let (mut ctx, uploads) = session.split();

        for request_id in [1, 2] {
            let object = exec_output(&job, "model/w.bin");
            ctx.on_upload_request(key.clone(), request_id, object, 64, uploads)
                .await;
            ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
                .await;
            assert!(matches!(
                decode(sent.try_recv().unwrap()),
                ServerMessage::UploadGrant {
                    target: GrantTarget::Passthrough { resume_offset: 0 },
                    ..
                }
            ));
            ctx.on_upload_chunk(request_id, 0, &[1u8; 16], false, uploads)
                .await;
            ctx.on_upload_cancel(request_id, uploads).await;
        }
    }

    #[tokio::test]
    async fn upload_cancelled_while_opening_frees_slot_and_leaves_no_file() {
        let state = gradient_test_support::state::TestState::new()
            .worker_db(empty_db())
            .config(|config| config.exec.max_output_bytes_per_job = 0)
            .build();
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (key, job) = running_exec_job(&session);
        let (mut ctx, uploads) = session.split();
        ctx.on_upload_request(key, 1, exec_output(&job, "w.bin"), 64, uploads)
            .await;

        let opening = ctx
            .on_upload_admitted(admitted.recv().await.unwrap(), uploads)
            .await
            .unwrap();
        ctx.on_upload_cancel(1, uploads).await;
        let reply = opening.await;
        ctx.on_upload_admission_result(reply, uploads).await;

        assert!(sent.try_recv().is_err(), "no grant for a cancelled upload");
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
        let left = std::fs::read_dir(uploads.partials.root()).unwrap().count();
        assert_eq!(left, 0);
    }

    async fn resume_offset_of_second_nar_request(second_size: u64) -> u64 {
        let state = test_state(
            mock_db()
                .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
                .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
                .into_connection(),
        );
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        let received = vec![0u8; 2 * 1024 * 1024];
        ctx.on_upload_request(JOB.into(), 1, nar('c'), received.len() as u64, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        let _grant = sent.try_recv().unwrap();
        ctx.on_upload_chunk(1, 0, &received, false, uploads).await;
        ctx.on_upload_cancel(1, uploads).await;

        ctx.on_upload_request(JOB.into(), 2, nar('c'), second_size, uploads)
            .await;
        ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
            .await;
        match decode(sent.try_recv().unwrap()) {
            ServerMessage::UploadGrant {
                target: GrantTarget::Passthrough { resume_offset },
                ..
            } => resume_offset,
            other => panic!("expected a passthrough grant, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn received_bytes_over_the_limit_of_a_smaller_nar_are_not_resumed() {
        assert_eq!(
            resume_offset_of_second_nar_request(2 * 1024 * 1024).await,
            2 * 1024 * 1024
        );
        assert_eq!(resume_offset_of_second_nar_request(1024).await, 0);
    }

    #[tokio::test]
    async fn a_refused_chunk_of_a_resumed_nar_deletes_the_received_bytes_and_asks_for_a_retry() {
        let state = test_state(
            mock_db()
                .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
                .append_query_results([Vec::<gradient_entity::project_cache::Model>::new()])
                .into_connection(),
        );
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();
        for request_id in [1, 2] {
            ctx.on_upload_request(JOB.into(), request_id, nar('c'), 8, uploads)
                .await;
            ctx.admit_upload_and_wait(admitted.recv().await.unwrap(), uploads)
                .await;
            let _grant = sent.try_recv().unwrap();
            if request_id == 1 {
                ctx.on_upload_chunk(1, 0, &[0u8; 8], false, uploads).await;
                ctx.on_upload_cancel(1, uploads).await;
            }
        }

        let too_much = vec![0u8; 2 * 1024 * 1024];
        ctx.on_upload_chunk(2, 8, &too_much, false, uploads).await;

        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadCommitted {
                request_id: 2,
                outcome: UploadOutcome::Retry { .. }
            }
        ));
        let token = "c".repeat(32);
        let partial = format!("{}/{token}", ctx.peer_id);
        assert_eq!(
            uploads
                .partials
                .received_len(&partial, &token)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn a_request_ended_by_an_early_chunk_leaves_the_admission_queue() {
        let state = test_state(unknown_path());
        let (mut session, mut sent, mut admitted) = TestSession::new(&state).await;
        let (key, job) = running_exec_job(&session);
        let (mut ctx, uploads) = session.split();
        let object = exec_output(&job, "model/w.bin");
        ctx.on_upload_request(key.clone(), 1, object.clone(), 8, uploads)
            .await;
        let first = admitted.recv().await.unwrap();
        ctx.on_upload_request(key, 2, object, 8, uploads).await;

        ctx.on_upload_chunk(2, 0, b"early", false, uploads).await;
        assert!(rejection(sent.try_recv().unwrap()).contains("request 2"));
        drop(first);

        assert!(admitted.try_recv().is_err(), "request 2 is not granted");
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
    }

    const FINGERPRINT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn segment(fingerprint: &str) -> UploadObject {
        UploadObject::EvalCacheSegment {
            fingerprint: fingerprint.into(),
        }
    }

    fn writable_cache(project: ProjectId, cache: CacheId) -> sea_orm::DatabaseConnection {
        mock_db()
            .append_query_results([vec![gradient_types::MProjectCache {
                project,
                cache,
                ..Default::default()
            }]])
            .append_query_results([vec![gradient_types::MCache {
                id: cache,
                active: true,
                ..Default::default()
            }]])
            .into_connection()
    }

    #[tokio::test]
    async fn a_segment_with_an_empty_fingerprint_is_rejected() {
        let cache = CacheId::now_v7();
        let state = test_state(writable_cache(ProjectId::now_v7(), cache));
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (mut ctx, uploads) = session.split();

        ctx.on_upload_request(JOB.into(), 1, segment(""), 3, uploads)
            .await;

        rejection(sent.try_recv().unwrap());
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
    }

    #[tokio::test]
    async fn a_segment_from_a_build_job_is_rejected_and_not_stored() {
        let pending = pending_build(gradient_types::ids::DerivationBuildId::now_v7());
        let state = test_state(writable_cache(pending.project_id(), CacheId::now_v7()));
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let key = pending.job_key();
        session.active.insert(
            key.clone(),
            ActiveJob {
                assignment_id: gradient_types::ids::DispatchedJobId::now_v7(),
                pending,
                cluster: None,
                input_closure_set: Default::default(),
                drv_probe_words: Vec::new(),
                cache_full_refusal: false,
                early_build_result: None,
            },
        );
        let (mut ctx, uploads) = session.split();

        ctx.on_upload_request(key, 1, segment(FINGERPRINT), 3, uploads)
            .await;

        let reason = rejection(sent.try_recv().unwrap());
        assert!(reason.contains("not an evaluation"), "{reason}");
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
        assert!(uploads.table.is_empty());
    }

    #[tokio::test]
    async fn an_evaluation_cache_segment_uploaded_by_a_program_run_job_is_rejected_and_not_stored()
    {
        let state = test_state(writable_cache(ProjectId::now_v7(), CacheId::now_v7()));
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let (key, _job) = running_exec_job(&session);
        let (mut ctx, uploads) = session.split();

        ctx.on_upload_request(key, 1, segment(FINGERPRINT), 3, uploads)
            .await;

        let reason = rejection(sent.try_recv().unwrap());
        assert!(reason.contains("not an evaluation"), "{reason}");
        assert_eq!(state.memory.upload_admission.in_flight(), 0);
        assert!(uploads.table.is_empty());
    }

    #[tokio::test]
    async fn a_segment_of_an_evaluation_lands_under_the_key_of_its_project() {
        let cache = CacheId::now_v7();
        let state = test_state(writable_cache(ProjectId::now_v7(), cache));
        let (mut session, _sent, mut admitted) = TestSession::new(&state).await;
        let project = session
            .active
            .project(JOB)
            .expect("the session runs an evaluation");
        let (mut ctx, uploads) = session.split();

        ctx.on_upload_request(JOB.into(), 1, segment(FINGERPRINT), 3, uploads)
            .await;

        let ObjectKey::EvalCache(key) = admitted.recv().await.unwrap().object else {
            panic!("an eval cache segment is admitted as an eval cache object")
        };
        let fingerprint = CheckedEvalCacheFingerprint::parse(FINGERPRINT).unwrap();
        let prefix = gradient_storage::eval_cache_segment::eval_cache_segment_prefix(
            cache,
            project,
            &fingerprint,
        );
        assert!(key.starts_with(&format!("{prefix}/")), "{key}");
        assert!(key.contains(&project.to_string()), "{key}");
    }

    #[tokio::test]
    async fn a_segment_of_an_unapproved_fork_evaluation_is_skipped() {
        let state = test_state(writable_cache(ProjectId::now_v7(), CacheId::now_v7()));
        let (mut session, mut sent, _admitted) = TestSession::new(&state).await;
        let mut job = session.active.remove(JOB).expect("an active evaluation");
        let PendingJob::Eval(pending) = &mut job.pending else {
            unreachable!("the session starts with an evaluation")
        };
        pending.allows_project_credentials_and_privileged_actions = false;
        session.active.insert(JOB.into(), job);
        let (mut ctx, uploads) = session.split();

        ctx.on_upload_request(JOB.into(), 1, segment(FINGERPRINT), 3, uploads)
            .await;

        assert!(matches!(
            decode(sent.try_recv().unwrap()),
            ServerMessage::UploadGrant {
                target: GrantTarget::Skip,
                ..
            }
        ));
        assert!(uploads.table.is_empty());
    }
}
