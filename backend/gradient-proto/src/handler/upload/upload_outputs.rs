/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use bytes::Bytes;
use gradient_storage::{
    ServerComputedNarAndCompressedFileHashesAndSizes,
    verify_zstd_nar_stream_sha256_and_sizes_against_claims,
};
use gradient_types::StorePathMapper;
use gradient_types::checked_uploader_stated_store_path_metadata::CheckedUploadedStorePathReferencesDeriverAndContentAddress;
use gradient_types::ids::ProjectId;
use gradient_wire::messages::{MAX_NAR_SIZE_IN_MULTI_NAR, MAX_PROTO_BATCH_BYTES};
use gradient_wire::types::{UploadMetadata, UploadOutcome, UploadedNar};

use super::super::SessionHandles;
use super::super::inbound::ActiveJobs;
use super::super::nar::NarUploadWorkerSession;
use super::super::store_paths::unmapped_project;
use super::commit::{
    CommittedUpload, borrow_client_claimed_nar_upload_fields,
    check_nar_upload_metadata_and_map_to_stored_form, ensure_nar_fits_free_storage, record_nar,
    rejected, upload_outcome_for_nar_verification_error,
};
use super::nar_key;

pub(super) struct UploadTask {
    pub handles: SessionHandles,
    pub active: ActiveJobs,
    pub peer_id: String,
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
        job_id: &str,
        nars: Vec<UploadedNar>,
    ) -> Vec<(String, String)> {
        let Some(project) = self.active.session_project(job_id) else {
            return reject_outputs_with_reason(
                &nars,
                &format!("This session does not run job {job_id}."),
            );
        };
        let mapper = match self.handles.db.project_mapper(project).await {
            Ok(mapper) => mapper,
            Err(e) => return reject_outputs_with_reason(&nars, &unmapped_project(&e)),
        };
        let mut rejected = Vec::new();
        let mut checked = Vec::with_capacity(nars.len());
        for nar in nars {
            let store_path = nar.store_path.clone();
            match self.verify_nar(job_id, project, &mapper, nar).await {
                Ok(nar) => checked.push(nar),
                Err(outcome) => {
                    rejected.extend(rejection_reason(outcome).map(|reason| (store_path, reason)));
                }
            }
        }
        let stored = self.store_missing_nars(checked, &mut rejected).await;
        let worker = NarUploadWorkerSession {
            worker_id: &self.peer_id,
            project,
            dispatched_job: self.active.assignment_id(job_id),
        };
        for nar in stored {
            let outcome = record_nar(
                &self.handles,
                &worker,
                &nar.store_path,
                &nar.stated,
                &nar.verified,
            )
            .await;
            rejected.extend(rejection_reason(outcome).map(|reason| (nar.store_path, reason)));
        }
        rejected
    }

    async fn verify_nar(
        &self,
        job_id: &str,
        project: ProjectId,
        mapper: &StorePathMapper,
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
            check_nar_upload_metadata_and_map_to_stored_form(mapper, &object, &sent)?;
        let stated =
            stated.ok_or_else(|| rejected("metadata does not match the upload object".into()))?;
        ensure_nar_fits_free_storage(&self.handles.db, project, &sent).await?;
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

    async fn store_missing_nars(
        &self,
        nars: Vec<CheckedNar>,
        rejected: &mut Vec<(String, String)>,
    ) -> Vec<CheckedNar> {
        let storage = &self.handles.db.storage.nar_storage;
        let mut missing_keys = HashSet::new();
        let mut missing = Vec::new();
        for nar in &nars {
            if !matches!(storage.exists(&nar.key).await, Ok(true))
                && missing_keys.insert(nar.key.clone())
            {
                missing.push((nar.key.clone(), nar.data.clone()));
            }
        }
        if missing.is_empty() {
            return nars;
        }
        if let Err(e) = storage.write_batch_and_sync(missing.clone()).await {
            let reason = format!("writing the bundled outputs to storage failed: {e:#}");
            let (failed, stored): (Vec<_>, Vec<_>) = nars
                .into_iter()
                .partition(|nar| missing_keys.contains(&nar.key));
            rejected.extend(
                failed
                    .into_iter()
                    .map(|nar| (nar.store_path, reason.clone())),
            );
            return stored;
        }
        for (key, data) in missing {
            storage.hot().insert(&key, data);
        }
        nars
    }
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
        | UploadOutcome::CacheFull { reason } => Some(reason),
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
    use super::*;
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
