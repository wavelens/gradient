/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use gradient_pool::score::weights::SMALL_TRANSFER_BYTES;
use gradient_pool::score::{ExpectedUpload, InstanceContext, StorageBacklog};
use gradient_wire::types::BuildStage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TransferCountChange {
    upload: bool,
    large: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BuildTransfer {
    pub(crate) substitute: bool,
    pub(crate) missing_nar_size: Option<u64>,
    pub(crate) output_nar_bytes: Option<u64>,
    pub(crate) upload_expected_at: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Default)]
struct AssignedJobTransfer {
    stage: Option<BuildStage>,
    count: Option<TransferCountChange>,
    build: Option<BuildTransfer>,
}

type ExpectedUploadKey = (Option<Instant>, String, String);

#[derive(Clone, Copy, Debug)]
pub(crate) struct TransferLoadSnapshot {
    downloads: u32,
    large_downloads: u32,
    uploads: u32,
    large_uploads: u32,
    download_bytes: u64,
    expected_uploads: usize,
}

impl TransferLoadSnapshot {
    pub(crate) fn any_value_decreased(self, after: Self) -> bool {
        after.downloads < self.downloads
            || after.large_downloads < self.large_downloads
            || after.uploads < self.uploads
            || after.large_uploads < self.large_uploads
            || after.download_bytes < self.download_bytes
            || after.expected_uploads < self.expected_uploads
    }
}

#[derive(Debug, Default)]
pub(crate) struct AssignedJobTransfers {
    by_worker: HashMap<String, HashMap<String, AssignedJobTransfer>>,
    pub(crate) downloads: u32,
    pub(crate) large_downloads: u32,
    pub(crate) uploads: u32,
    pub(crate) large_uploads: u32,
    download_bytes: u64,
    expected_uploads: BTreeMap<ExpectedUploadKey, u64>,
}

impl AssignedJobTransfers {
    pub(crate) fn transfer_load(&self) -> TransferLoadSnapshot {
        TransferLoadSnapshot {
            downloads: self.downloads,
            large_downloads: self.large_downloads,
            uploads: self.uploads,
            large_uploads: self.large_uploads,
            download_bytes: self.download_bytes,
            expected_uploads: self.expected_uploads.len(),
        }
    }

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

    pub(crate) fn set_job_stage_count(
        &mut self,
        worker: &str,
        job_id: &str,
        stage: BuildStage,
        large: bool,
    ) {
        let count = match stage {
            BuildStage::Prefetch => Some(TransferCountChange {
                upload: false,
                large,
            }),
            BuildStage::Upload => Some(TransferCountChange {
                upload: true,
                large,
            }),
            BuildStage::Build => None,
        };
        let entry = self.entry(worker, job_id).unwrap_or_default();
        self.replace(
            worker,
            job_id,
            AssignedJobTransfer {
                stage: Some(stage),
                count,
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
        limit: Duration,
        instance: &InstanceContext,
    ) {
        backlog.download_secs = instance.download_storage_secs(self.download_bytes);
        backlog.expected_uploads.clear();
        backlog
            .expected_uploads
            .extend(
                self.expected_uploads
                    .iter()
                    .filter_map(|((starts_at, _, _), nar_bytes)| {
                        let starts_in_secs = match starts_at {
                            None => 0.0,
                            Some(at) => seconds_until(*at, now, limit)?,
                        };
                        Some(ExpectedUpload {
                            starts_in_secs,
                            nar_bytes: *nar_bytes,
                        })
                    }),
            );
        backlog.upload_secs = instance
            .upload_storage_secs(backlog.upload_bytes_starting_near(0.0, limit.as_secs_f64()));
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
        if let Some(change) = entry.count {
            let (count, large_count) = if change.upload {
                (&mut self.uploads, &mut self.large_uploads)
            } else {
                (&mut self.downloads, &mut self.large_downloads)
            };
            step(count, add);
            if change.large {
                step(large_count, add);
            }
        }
        let Some(build) = entry.build else {
            return;
        };
        let downloading = matches!(entry.stage, None | Some(BuildStage::Prefetch));
        if downloading && !build.substitute {
            let bytes = large_bytes(build.missing_nar_size).unwrap_or(0);
            if add {
                self.download_bytes = self.download_bytes.saturating_add(bytes);
            } else {
                debug_assert!(
                    self.download_bytes >= bytes,
                    "download bytes drifted below zero"
                );
                self.download_bytes = self.download_bytes.saturating_sub(bytes);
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
        let Some(nar_bytes) = large_bytes(build.output_nar_bytes) else {
            return;
        };
        let key = (starts_at, worker.to_owned(), job_id.to_owned());
        if add {
            self.expected_uploads.insert(key, nar_bytes);
        } else {
            self.expected_uploads.remove(&key);
        }
    }
}

fn step(value: &mut u32, add: bool) {
    *value = if add {
        value.saturating_add(1)
    } else {
        debug_assert!(*value > 0, "transfer count drifted below zero");
        value.saturating_sub(1)
    };
}

fn large_bytes(bytes: Option<u64>) -> Option<u64> {
    bytes.filter(|b| *b > SMALL_TRANSFER_BYTES)
}

fn seconds_until(at: Instant, now: Instant, limit: Duration) -> Option<f64> {
    match at.checked_duration_since(now) {
        Some(ahead) => Some(ahead.as_secs_f64()),
        None => (now.duration_since(at) <= limit).then_some(0.0),
    }
}
