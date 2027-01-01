/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use gradient_db::store_path_content_variant_trust::find_worker_credentials_for_project_job;
use gradient_scheduler::Scheduler;
use gradient_storage::{
    NarStore, ServerComputedNarAndCompressedFileHashesAndSizes,
    verify_zstd_nar_stream_sha256_and_sizes_against_claims,
};
use gradient_types::StorePathMapper;
use gradient_types::checked_uploader_stated_store_path_metadata::CheckedUploadedStorePathReferencesDeriverAndContentAddress;
use gradient_types::ids::{DispatchedJobId, ProjectId};
use gradient_wire::messages::{MAX_NAR_SIZE_IN_MULTI_NAR, MAX_PROTO_BATCH_BYTES};
use gradient_wire::types::{UploadMetadata, UploadOutcome, UploadedNar};

use super::super::SessionHandles;
use super::super::inbound::{ActiveJobs, UploadAssignment};
use super::super::nar::NarUploadWorkerSession;
use gradient_scheduler::early_build_result::OutputSaveState;

use super::super::nar::announce_stored_nar;
use super::commit::{
    CommittedUpload, borrow_client_claimed_nar_upload_fields, cache_index_record_failed_outcome,
    check_nar_upload_metadata_and_map_to_stored_form, ensure_nar_fits_free_storage,
    record_nar_with_credentials, rejected, remove_orphan_nars, unrecorded_output,
    upload_outcome_for_nar_verification_error,
};
use super::nar_key;

pub(super) struct UploadTask {
    pub scheduler: Arc<Scheduler>,
    pub handles: SessionHandles,
    pub active: ActiveJobs,
    pub peer_id: String,
    pub project: ProjectId,
    pub mapper: StorePathMapper,
}

struct CheckedNar {
    store_path: String,
    key: String,
    data: Bytes,
    stated: CheckedUploadedStorePathReferencesDeriverAndContentAddress,
    verified: ServerComputedNarAndCompressedFileHashesAndSizes,
}

impl UploadTask {
    pub(super) async fn verify_and_store_nars(
        &self,
        assignment: UploadAssignment,
        nars: Vec<UploadedNar>,
    ) -> Vec<(String, String)> {
        let mut rejected = Vec::new();
        let mut checked = Vec::with_capacity(nars.len());
        for nar in nars {
            let store_path = nar.store_path.clone();
            match self.verify_nar(&assignment.job_id, nar).await {
                Ok(nar) => checked.push(nar),
                Err(outcome) => {
                    rejected.extend(rejection_reason(outcome).map(|reason| (store_path, reason)));
                }
            }
        }
        let storage = &self.handles.db.storage.nar_storage;
        let stored = store_bundle_nars(storage, checked, &mut rejected).await;
        let UploadAssignment {
            job_id,
            id,
            outputs_reported,
            ..
        } = assignment;
        let unrecorded = stored
            .iter()
            .map(|nar| unrecorded_output(&nar.store_path, &nar.stated, &nar.verified))
            .collect();
        if let (Some(result), Some(id)) = (outputs_reported.add_stored_outputs(unrecorded), id) {
            self.scheduler
                .outputs_saved_before_inputs(&self.peer_id, &job_id, id, result)
                .await;
        }
        match outputs_reported.wait_until_write_allowed().await {
            Ok(save_state) => {
                rejected.extend(
                    self.index_bundle_nars(&job_id, id, stored, &save_state)
                        .await,
                );
            }
            Err(reason) => {
                let keys = stored.iter().map(|nar| nar.key.clone()).collect();
                remove_orphan_nars(&self.handles.graph, keys).await;
                rejected.extend(
                    stored
                        .into_iter()
                        .map(|nar| (nar.store_path, reason.clone())),
                );
            }
        }
        rejected
    }

    async fn index_bundle_nars(
        &self,
        job_id: &str,
        assignment_id: Option<DispatchedJobId>,
        stored: Vec<CheckedNar>,
        save_state: &OutputSaveState,
    ) -> Vec<(String, String)> {
        let worker = NarUploadWorkerSession {
            scheduler: &self.scheduler,
            worker_id: &self.peer_id,
            project: self.project,
            dispatched_job: assignment_id,
            fork_evaluation_id: self.active.unapproved_fork_evaluation_id(job_id),
        };
        let mut rejected = Vec::new();
        let mut unrecorded = Vec::with_capacity(stored.len());
        for nar in stored {
            let Some(signed) = save_state.signed_caches(&nar.store_path) else {
                unrecorded.push(nar);
                continue;
            };
            let announced =
                announce_stored_nar(&self.handles.db, &worker, &nar.store_path, signed).await;
            if let Err(error) = announced {
                let outcome = cache_index_record_failed_outcome(&nar.store_path, error);
                rejected.extend(rejection_reason(outcome).map(|reason| (nar.store_path, reason)));
            }
        }
        if unrecorded.is_empty() {
            return rejected;
        }
        let credentials = match find_worker_credentials_for_project_job(
            &self.handles.db.worker_db,
            worker.worker_id,
            worker.project,
        )
        .await
        {
            Ok(credentials) => credentials,
            Err(e) => {
                rejected.extend(unrecorded.into_iter().filter_map(|nar| {
                    let outcome = cache_index_record_failed_outcome(&nar.store_path, &e);
                    rejection_reason(outcome).map(|reason| (nar.store_path, reason))
                }));
                return rejected;
            }
        };
        let records = unrecorded.iter().map(|nar| {
            let (worker, credentials) = (&worker, credentials.clone());
            async move {
                let outcome = record_nar_with_credentials(
                    &self.handles,
                    worker,
                    credentials,
                    &nar.store_path,
                    &nar.stated,
                    &nar.verified,
                )
                .await;
                rejection_reason(outcome).map(|reason| (nar.store_path.clone(), reason))
            }
        });
        let refused = futures::future::join_all(records).await;
        rejected.extend(refused.into_iter().flatten());
        rejected
    }

    async fn verify_nar(
        &self,
        job_id: &str,
        nar: UploadedNar,
    ) -> Result<CheckedNar, UploadOutcome> {
        let Some(hash) = nar_key(&nar.store_path) else {
            return Err(rejected(format!("malformed store path {}", nar.store_path)));
        };
        let object = CommittedUpload::Nar {
            deriver_decision: self
                .active
                .deriver_decision_for_job_upload(job_id, &nar.store_path),
            store_path: nar.store_path.clone(),
        };
        let sent = UploadMetadata::Nar(Box::new(nar.metadata.clone()));
        let (stated, client_original_store_path) =
            check_nar_upload_metadata_and_map_to_stored_form(&self.mapper, &object, &sent)?;
        let stated =
            stated.ok_or_else(|| rejected("metadata does not match the upload object".into()))?;
        ensure_nar_fits_free_storage(&self.handles.db, self.project, &sent).await?;
        let verified = verify_zstd_nar_stream_sha256_and_sizes_against_claims(
            &nar.data[..],
            &borrow_client_claimed_nar_upload_fields(&client_original_store_path, &nar.metadata),
        )
        .await
        .map_err(upload_outcome_for_nar_verification_error)?;
        Ok(CheckedNar {
            key: verified.object_storage_key_for_store_path_hash_and_compressed_file_sha256(&hash),
            store_path: nar.store_path,
            data: nar.data,
            stated,
            verified,
        })
    }
}

async fn store_bundle_nars(
    storage: &NarStore,
    mut nars: Vec<CheckedNar>,
    rejected: &mut Vec<(String, String)>,
) -> Vec<CheckedNar> {
    let objects: HashMap<String, Bytes> = nars
        .iter()
        .map(|nar| (nar.key.clone(), nar.data.clone()))
        .collect();
    if let Err(e) = storage
        .write_batch_and_sync(objects.into_iter().collect())
        .await
    {
        let reason = format!("writing the bundled outputs to storage failed: {e:#}");
        rejected.extend(nars.into_iter().map(|nar| (nar.store_path, reason.clone())));
        return Vec::new();
    }
    for nar in &mut nars {
        storage
            .hot()
            .insert(&nar.key, std::mem::take(&mut nar.data));
    }
    nars
}

pub(super) fn select_nars_by_size(
    nars: Vec<UploadedNar>,
) -> (Vec<UploadedNar>, Vec<(String, String)>) {
    let total: usize = nars.iter().map(|nar| nar.data.len()).sum();
    if total > MAX_PROTO_BATCH_BYTES {
        let reason = format!(
            "the bundled outputs hold {total} bytes, more than the limit of {MAX_PROTO_BATCH_BYTES} bytes per message"
        );
        return (Vec::new(), reject_outputs_with_reason(&nars, &reason));
    }
    let (accepted, oversized): (Vec<_>, Vec<_>) = nars.into_iter().partition(|nar| {
        nar.data.len() as u64 <= MAX_NAR_SIZE_IN_MULTI_NAR
            && nar.metadata.nar_size <= MAX_NAR_SIZE_IN_MULTI_NAR
    });
    let reason = format!(
        "output larger than the {MAX_NAR_SIZE_IN_MULTI_NAR} byte limit for a bundle of outputs"
    );
    (accepted, reject_outputs_with_reason(&oversized, &reason))
}

pub(super) fn rejection_reason(outcome: UploadOutcome) -> Option<String> {
    match outcome {
        UploadOutcome::Ok => None,
        UploadOutcome::Retry { reason }
        | UploadOutcome::Rejected { reason }
        | UploadOutcome::CacheFull { reason }
        | UploadOutcome::EarlyUploadLimitReached { reason } => Some(reason),
    }
}

pub(in crate::handler) fn reject_outputs_with_reason(
    nars: &[UploadedNar],
    reason: &str,
) -> Vec<(String, String)> {
    nars.iter()
        .map(|nar| (nar.store_path.clone(), reason.to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::super::store_paths::check_nar_upload_metadata;
    use super::*;
    use gradient_types::IdentityMapping;
    use gradient_types::ids::CacheId;
    use gradient_wire::types::NarUploadMetadata;

    fn nar_of(store_path: &str, bytes: usize) -> UploadedNar {
        UploadedNar {
            store_path: store_path.into(),
            data: Bytes::from(vec![0; bytes]),
            metadata: NarUploadMetadata {
                file_hash: String::new(),
                file_size: bytes as u64,
                nar_size: bytes as u64,
                nar_hash: String::new(),
                references: Vec::new(),
                deriver: None,
                ca: None,
                multipart: None,
            },
        }
    }

    async fn checked_nar_of_letter(name: &str) -> CheckedNar {
        let store_path = format!("/nix/store/{}-{name}", name.repeat(32));
        let data = zstd::encode_all(name.as_bytes(), 1).unwrap();
        let metadata = NarUploadMetadata {
            file_hash: gradient_storage::file_hash_sri(&data),
            nar_size: name.len() as u64,
            nar_hash: gradient_storage::file_hash_sri(name.as_bytes()),
            ..nar_of(&store_path, data.len()).metadata
        };
        let verified = verify_zstd_nar_stream_sha256_and_sizes_against_claims(
            &data[..],
            &borrow_client_claimed_nar_upload_fields(&store_path, &metadata),
        )
        .await
        .unwrap();
        let mapper = StorePathMapper::for_cache(Arc::new(IdentityMapping), CacheId::nil());
        let sent = UploadMetadata::Nar(Box::new(metadata));
        CheckedNar {
            key: verified.object_storage_key_for_store_path_hash_and_compressed_file_sha256(
                &name.repeat(32),
            ),
            store_path,
            data: Bytes::from(data),
            stated: check_nar_upload_metadata(&sent, &mapper).unwrap().unwrap(),
            verified,
        }
    }

    #[tokio::test]
    async fn a_bundle_of_an_early_build_is_saved_only_after_the_output_report() {
        use super::super::commit::tests::{
            build_upload_metadata_with_matching_nar_hash_and_size,
            state_with_project_and_running_graph,
        };
        use crate::handler::inbound::fixture::{JOB, current_assignment, job_waiting_for_output};
        use sea_orm::EntityTrait as _;

        let (db, state, project, _secret) = state_with_project_and_running_graph(|s| s).await;
        let assignment = DispatchedJobId::now_v7();
        let active = job_waiting_for_output(assignment);
        let task = UploadTask {
            scheduler: Arc::new(Scheduler::new(Arc::clone(&state))),
            handles: SessionHandles::from_state(&state),
            active: active.clone(),
            peer_id: "w1".into(),
            project,
            mapper: StorePathMapper::for_cache(Arc::new(IdentityMapping), CacheId::nil()),
        };
        let bundled_nar = |letter: &str| {
            let nar = gradient_util::nar::single_file_nar(letter.as_bytes(), false);
            let (data, metadata) = build_upload_metadata_with_matching_nar_hash_and_size(&nar);
            let UploadMetadata::Nar(metadata) = metadata else {
                panic!("{metadata:?}")
            };
            UploadedNar {
                store_path: format!("/nix/store/{}-p", letter.repeat(32)),
                data: data.into(),
                metadata: *metadata,
            }
        };
        let saved = async || {
            gradient_entity::cached_path::Entity::find()
                .all(&state.db().worker_db)
                .await
                .unwrap()
                .len()
        };
        let stored = async |letter: &str| {
            while state
                .nar_storage
                .list_shard(&letter.repeat(2))
                .await
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        };

        let mut upload = std::pin::pin!(
            task.verify_and_store_nars(current_assignment(&active, JOB), vec![bundled_nar("c")])
        );
        tokio::select! {
            rejected = &mut upload => panic!("no output was reported yet: {rejected:?}"),
            () = stored("c") => assert_eq!(saved().await, 0),
        }
        active.record_waiting_uploads(JOB, assignment);
        assert_eq!((upload.await, saved().await), (Vec::new(), 1));

        active.insert(
            JOB.into(),
            job_waiting_for_output(assignment).remove(JOB).unwrap(),
        );
        let mut ended = std::pin::pin!(
            task.verify_and_store_nars(current_assignment(&active, JOB), vec![bundled_nar("d")])
        );
        tokio::select! {
            rejected = &mut ended => panic!("no output was reported yet: {rejected:?}"),
            () = stored("d") => drop(active.remove(JOB)),
        }
        assert_eq!((ended.await.len(), saved().await), (1, 1));
        let left = state.nar_storage.list_shard("dd").await.unwrap();
        assert_eq!(left.len(), 0, "the refused upload is deleted");
        db.finish().await;
    }

    async fn upload_nars_to_fake_s3_with_status(put_status: u16) -> (Vec<String>, usize, usize) {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(put_status).insert_header("ETag", "\"1\""))
            .mount(&server)
            .await;
        let storage = NarStore::s3(
            "bucket",
            "us-east-1",
            Some(&server.uri()),
            Some("key"),
            Some("secret"),
            "",
            false,
            gradient_storage::S3Timeouts::default(),
        )
        .unwrap();
        let mut rejected = Vec::new();
        let nars = vec![
            checked_nar_of_letter("a").await,
            checked_nar_of_letter("b").await,
        ];
        let stored = store_bundle_nars(&storage, nars, &mut rejected).await;
        let requests = server.received_requests().await.unwrap();
        let methods = requests.iter().map(|r| r.method.to_string()).collect();
        (methods, stored.len(), rejected.len())
    }

    #[tokio::test]
    async fn a_bundled_nar_needs_one_request_to_s3() {
        let (requests, stored, rejected) = upload_nars_to_fake_s3_with_status(200).await;
        assert_eq!(requests, ["PUT", "PUT"]);
        assert_eq!((stored, rejected), (2, 0));
    }

    #[tokio::test]
    async fn a_bundle_the_storage_refuses_is_rejected() {
        let (_, stored, rejected) = upload_nars_to_fake_s3_with_status(403).await;
        assert_eq!((stored, rejected), (0, 2));
    }

    fn paths(rejected: &[(String, String)]) -> Vec<&str> {
        rejected.iter().map(|r| r.0.as_str()).collect()
    }

    #[test]
    fn a_nar_over_the_bundle_limit_is_rejected_and_the_others_kept() {
        let limit = usize::try_from(MAX_NAR_SIZE_IN_MULTI_NAR).unwrap();
        let (accepted, rejected) = select_nars_by_size(vec![
            nar_of("/nix/store/a", limit),
            nar_of("/nix/store/b", limit + 1),
        ]);

        assert_eq!(paths(&rejected), vec!["/nix/store/b"]);
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].store_path, "/nix/store/a");
    }

    #[test]
    fn a_message_over_the_byte_budget_is_rejected_whole() {
        let nars = (0..5)
            .map(|i| nar_of(&format!("/nix/store/{i}"), MAX_PROTO_BATCH_BYTES / 4))
            .collect();

        let (accepted, rejected) = select_nars_by_size(nars);

        assert!(accepted.is_empty());
        assert_eq!(rejected.len(), 5);
    }
}
