/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gradient_pool::score::weights::SMALL_TRANSFER_BYTES;
use gradient_pool::score::{ExpectedUpload, InstanceContext, StorageBacklog};
use gradient_wire::types::BuildStage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TransferCountChange {
    upload: bool,
    large: bool,
}

#[derive(Debug, Default)]
pub(crate) struct RunningTransferCounts {
    by_worker: HashMap<String, HashMap<String, TransferCountChange>>,
    pub(crate) downloads: u32,
    pub(crate) large_downloads: u32,
    pub(crate) uploads: u32,
    pub(crate) large_uploads: u32,
}

impl RunningTransferCounts {
    pub(crate) fn set_job_stage_count(
        &mut self,
        worker: &str,
        job_id: &str,
        stage: BuildStage,
        large: bool,
    ) {
        self.remove_job(worker, job_id);
        let upload = match stage {
            BuildStage::Prefetch => false,
            BuildStage::Upload => true,
            BuildStage::Build => return,
        };
        let change = TransferCountChange { upload, large };
        self.apply(change, true);
        self.by_worker
            .entry(worker.to_owned())
            .or_default()
            .insert(job_id.to_owned(), change);
    }

    pub(crate) fn remove_job(&mut self, worker: &str, job_id: &str) {
        let Some(jobs) = self.by_worker.get_mut(worker) else {
            return;
        };
        if let Some(change) = jobs.remove(job_id) {
            if jobs.is_empty() {
                self.by_worker.remove(worker);
            }
            self.apply(change, false);
        }
    }

    pub(crate) fn remove_worker_transfers(&mut self, worker: &str) {
        let removed = self.by_worker.remove(worker).unwrap_or_default();
        for change in removed.into_values() {
            self.apply(change, false);
        }
    }

    fn apply(&mut self, change: TransferCountChange, add: bool) {
        let (count, large_count) = if change.upload {
            (&mut self.uploads, &mut self.large_uploads)
        } else {
            (&mut self.downloads, &mut self.large_downloads)
        };
        let step = |value: &mut u32| {
            *value = if add {
                value.saturating_add(1)
            } else {
                value.saturating_sub(1)
            };
        };
        step(count);
        if change.large {
            step(large_count);
        }
    }
}

pub(crate) struct BuildTransfer {
    pub(crate) stage: Option<BuildStage>,
    pub(crate) substitute: bool,
    pub(crate) missing_nar_size: Option<u64>,
    pub(crate) output_nar_bytes: Option<u64>,
    pub(crate) upload_expected_at: Option<Instant>,
}

pub(crate) struct StorageBacklogInputs {
    now: Instant,
    limit: Duration,
    download_bytes: u64,
    expected_uploads: Vec<ExpectedUpload>,
}

impl StorageBacklogInputs {
    pub(crate) fn new(
        now: Instant,
        limit: Duration,
        builds: impl IntoIterator<Item = BuildTransfer>,
    ) -> Self {
        let mut inputs = Self {
            now,
            limit,
            download_bytes: 0,
            expected_uploads: Vec::new(),
        };
        for build in builds {
            if let Some(upload) = inputs.count_download_and_expected_upload(&build) {
                inputs.expected_uploads.push(upload);
            }
        }
        inputs
            .expected_uploads
            .sort_by(|a, b| a.starts_in_secs.total_cmp(&b.starts_in_secs));
        inputs
    }

    pub(crate) fn add_build_transfer(&mut self, build: &BuildTransfer) {
        if let Some(upload) = self.count_download_and_expected_upload(build) {
            let at = self
                .expected_uploads
                .partition_point(|u| u.starts_in_secs <= upload.starts_in_secs);
            self.expected_uploads.insert(at, upload);
        }
    }

    pub(crate) fn storage_backlog(&self, instance: &InstanceContext) -> StorageBacklog {
        let mut backlog = StorageBacklog {
            download_secs: instance.download_storage_secs(self.download_bytes),
            expected_uploads: self.expected_uploads.clone(),
            ..StorageBacklog::default()
        };
        backlog.upload_secs = instance
            .upload_storage_secs(backlog.upload_bytes_starting_near(0.0, self.limit.as_secs_f64()));
        backlog
    }

    fn count_download_and_expected_upload(
        &mut self,
        build: &BuildTransfer,
    ) -> Option<ExpectedUpload> {
        let large_bytes = |bytes: Option<u64>| bytes.filter(|b| *b > SMALL_TRANSFER_BYTES);
        let downloading = matches!(build.stage, None | Some(BuildStage::Prefetch));
        if downloading && !build.substitute {
            self.download_bytes = self
                .download_bytes
                .saturating_add(large_bytes(build.missing_nar_size).unwrap_or(0));
        }
        let starts_in_secs = if build.stage == Some(BuildStage::Upload) {
            Some(0.0)
        } else {
            build
                .upload_expected_at
                .and_then(|at| self.seconds_until(at))
        }?;
        large_bytes(build.output_nar_bytes).map(|nar_bytes| ExpectedUpload {
            starts_in_secs,
            nar_bytes,
        })
    }

    fn seconds_until(&self, at: Instant) -> Option<f64> {
        match at.checked_duration_since(self.now) {
            Some(ahead) => Some(ahead.as_secs_f64()),
            None => (self.now.duration_since(at) <= self.limit).then_some(0.0),
        }
    }
}
