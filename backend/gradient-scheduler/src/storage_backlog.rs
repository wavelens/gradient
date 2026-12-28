/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use gradient_pool::score::weights::{SMALL_TRANSFER_BYTES, UPLOAD_TIME_MARGIN_SECS};
use gradient_pool::score::{ExpectedUpload, InstanceContext, StorageBacklog};
use gradient_wire::types::BuildStage;

#[derive(Clone, Copy, Debug)]
pub(crate) struct BuildTransfer {
    pub(crate) substitute: bool,
    pub(crate) is_chain_step: bool,
    pub(crate) prioritized: bool,
    pub(crate) missing_nar_size: Option<u64>,
    pub(crate) expected_upload_bytes: Option<u64>,
    pub(crate) upload_expected_at: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Default)]
struct AssignedJobTransfer {
    stage: Option<BuildStage>,
    build: Option<BuildTransfer>,
}

type ExpectedUploadKey = (Option<Instant>, String, String);

#[derive(Clone, Copy, Debug)]
struct ExpectedUploadEntry {
    compressed_bytes: u64,
    is_chain_step: bool,
    prioritized: bool,
}

#[derive(Debug, Default)]
pub(crate) struct AssignedJobTransfers {
    by_worker: HashMap<String, HashMap<String, AssignedJobTransfer>>,
    download_bytes: u64,
    expected_downloads: u32,
    prioritized_downloads: u32,
    expected_uploads: BTreeMap<ExpectedUploadKey, ExpectedUploadEntry>,
}

impl AssignedJobTransfers {
    pub(crate) fn set_job_transfer_data(
        &mut self,
        worker: &str,
        job_id: &str,
        build: Option<BuildTransfer>,
    ) {
        self.replace(
            worker,
            job_id,
            AssignedJobTransfer {
                build,
                ..AssignedJobTransfer::default()
            },
        );
    }

    pub(crate) fn replace_build_transfer(
        &mut self,
        worker: &str,
        job_id: &str,
        build: Option<BuildTransfer>,
    ) {
        let entry = self.entry(worker, job_id).unwrap_or_default();
        self.replace(worker, job_id, AssignedJobTransfer { build, ..entry });
    }

    pub(crate) fn set_job_stage(&mut self, worker: &str, job_id: &str, stage: BuildStage) {
        let entry = self.entry(worker, job_id).unwrap_or_default();
        self.replace(
            worker,
            job_id,
            AssignedJobTransfer {
                stage: Some(stage),
                ..entry
            },
        );
    }

    pub(crate) fn remove_job(&mut self, worker: &str, job_id: &str) {
        let Some(jobs) = self.by_worker.get_mut(worker) else {
            return;
        };
        if let Some(entry) = jobs.remove(job_id) {
            if jobs.is_empty() {
                self.by_worker.remove(worker);
            }
            self.apply(worker, job_id, &entry, false);
        }
    }

    pub(crate) fn remove_worker_transfers(&mut self, worker: &str) {
        let removed = self.by_worker.remove(worker).unwrap_or_default();
        for (job_id, entry) in removed {
            self.apply(worker, &job_id, &entry, false);
        }
    }

    pub(crate) fn fill_backlog(
        &self,
        backlog: &mut StorageBacklog,
        now: Instant,
        instance: &InstanceContext,
    ) {
        backlog.download_secs = instance.download_storage_secs(self.download_bytes);
        backlog.expected_downloads = self.expected_downloads;
        backlog.prioritized_downloads = self.prioritized_downloads;
        backlog.expected_uploads.clear();
        backlog
            .expected_uploads
            .extend(
                self.expected_uploads
                    .iter()
                    .filter_map(|((starts_at, _, _), upload)| {
                        let starts_in_secs = match starts_at {
                            None => 0.0,
                            Some(at) => seconds_until(*at, now)?,
                        };
                        Some(ExpectedUpload {
                            starts_in_secs,
                            stored_in_secs: starts_in_secs,
                            compressed_bytes: upload.compressed_bytes,
                            is_chain_step: upload.is_chain_step,
                            prioritized: upload.prioritized,
                        })
                    }),
            );
        instance.compute_upload_end_times(&mut backlog.expected_uploads);
        backlog.upload_secs = instance.upload_storage_secs(backlog.uploads_active_near(0.0));
    }

    fn entry(&self, worker: &str, job_id: &str) -> Option<AssignedJobTransfer> {
        self.by_worker.get(worker)?.get(job_id).copied()
    }

    fn replace(&mut self, worker: &str, job_id: &str, entry: AssignedJobTransfer) {
        self.remove_job(worker, job_id);
        self.apply(worker, job_id, &entry, true);
        self.by_worker
            .entry(worker.to_owned())
            .or_default()
            .insert(job_id.to_owned(), entry);
    }

    fn apply(&mut self, worker: &str, job_id: &str, entry: &AssignedJobTransfer, add: bool) {
        let Some(build) = entry.build else {
            return;
        };
        let downloading = matches!(entry.stage, None | Some(BuildStage::Prefetch));
        if let Some(bytes) =
            large_bytes(build.missing_nar_size).filter(|_| downloading && !build.substitute)
        {
            let downloads = u32::from(!build.is_chain_step);
            let prioritized = u32::from(!build.is_chain_step && build.prioritized);
            if add {
                self.download_bytes = self.download_bytes.saturating_add(bytes);
                self.expected_downloads = self.expected_downloads.saturating_add(downloads);
                self.prioritized_downloads = self.prioritized_downloads.saturating_add(prioritized);
            } else {
                debug_assert!(
                    self.download_bytes >= bytes
                        && self.expected_downloads >= downloads
                        && self.prioritized_downloads >= prioritized,
                    "due downloads drifted below zero"
                );
                self.download_bytes = self.download_bytes.saturating_sub(bytes);
                self.expected_downloads = self.expected_downloads.saturating_sub(downloads);
                self.prioritized_downloads = self.prioritized_downloads.saturating_sub(prioritized);
            }
        }
        let starts_at = if entry.stage == Some(BuildStage::Upload) {
            None
        } else {
            match build.upload_expected_at {
                Some(at) => Some(at),
                None => return,
            }
        };
        let Some(compressed_bytes) = large_bytes(build.expected_upload_bytes) else {
            return;
        };
        let key = (starts_at, worker.to_owned(), job_id.to_owned());
        if add {
            self.expected_uploads.insert(
                key,
                ExpectedUploadEntry {
                    compressed_bytes,
                    is_chain_step: build.is_chain_step,
                    prioritized: build.prioritized,
                },
            );
        } else {
            self.expected_uploads.remove(&key);
        }
    }
}

fn large_bytes(bytes: Option<u64>) -> Option<u64> {
    bytes.filter(|b| *b > SMALL_TRANSFER_BYTES)
}

fn seconds_until(at: Instant, now: Instant) -> Option<f64> {
    match at.checked_duration_since(now) {
        Some(ahead) => Some(ahead.as_secs_f64()),
        None => (now.duration_since(at).as_secs_f64() <= UPLOAD_TIME_MARGIN_SECS).then_some(0.0),
    }
}
