/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use chrono::NaiveDateTime;
use gradient_storage::ServerComputedNarAndCompressedFileHashesAndSizes;
use gradient_types::CacheId;
use gradient_types::ids::DerivationId;
use gradient_util::sync::Mutex;
use gradient_wire::types::{BuildMetrics, BuildOutput, WorkerBuildInput};
use tokio::sync::watch;

use crate::jobs::Assignment;
use crate::uncommitted_job_assignments::WorkerUncommittedBuilds;

#[derive(Debug, Clone)]
pub struct WorkerBuildReport {
    pub outputs: Vec<BuildOutput>,
    pub metrics: Option<BuildMetrics>,
    pub inputs: Vec<WorkerBuildInput>,
    pub received_at: NaiveDateTime,
}

#[derive(Debug, Clone)]
pub struct UnrecordedOutput {
    pub store_path: String,
    pub verified: ServerComputedNarAndCompressedFileHashesAndSizes,
    pub references: Vec<String>,
    pub deriver: Option<String>,
    pub ca: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub enum OutputSaveState {
    #[default]
    Undecided,
    RecordedByUpload,
    SavedWithBuild(Arc<HashMap<String, Vec<CacheId>>>),
}

impl OutputSaveState {
    pub fn is_undecided(&self) -> bool {
        matches!(self, Self::Undecided)
    }

    pub fn signed_caches(&self, store_path: &str) -> Option<&[CacheId]> {
        match self {
            Self::SavedWithBuild(signed) => signed.get(store_path).map(Vec::as_slice),
            Self::Undecided | Self::RecordedByUpload => None,
        }
    }
}

#[derive(Debug, Default)]
struct ReceivedResult {
    report: Option<WorkerBuildReport>,
    stored_outputs: HashMap<String, UnrecordedOutput>,
    completed: bool,
}

impl ReceivedResult {
    fn complete_once(&mut self) -> bool {
        let all_outputs_stored = self.report.as_ref().is_some_and(|report| {
            !report.outputs.is_empty()
                && report
                    .outputs
                    .iter()
                    .all(|output| self.stored_outputs.contains_key(&output.store_path))
        });
        all_outputs_stored && !std::mem::replace(&mut self.completed, true)
    }
}

#[derive(Debug, Default)]
pub struct EarlyBuildResult {
    save_state: watch::Sender<OutputSaveState>,
    received: Mutex<ReceivedResult>,
}

impl EarlyBuildResult {
    pub fn add_report(&self, report: WorkerBuildReport) -> bool {
        let mut received = self.received.lock();
        received.report.get_or_insert(report);
        received.complete_once()
    }

    pub fn add_outputs(&self, outputs: impl IntoIterator<Item = UnrecordedOutput>) -> bool {
        let mut received = self.received.lock();
        for output in outputs {
            received
                .stored_outputs
                .entry(output.store_path.clone())
                .or_insert(output);
        }
        received.complete_once()
    }

    pub fn subscribe(&self) -> watch::Receiver<OutputSaveState> {
        self.save_state.subscribe()
    }

    pub fn record_by_upload(&self) {
        self.decide(OutputSaveState::RecordedByUpload);
    }

    pub fn is_saved_with_build(&self) -> bool {
        matches!(
            *self.save_state.borrow(),
            OutputSaveState::SavedWithBuild(_)
        )
    }

    pub(crate) fn set_saved_with_build(&self, signed_caches: HashMap<String, Vec<CacheId>>) {
        self.decide(OutputSaveState::SavedWithBuild(Arc::new(signed_caches)));
    }

    fn decide(&self, decision: OutputSaveState) {
        self.save_state.send_if_modified(|state| {
            let undecided = state.is_undecided();
            if undecided {
                *state = decision;
            }
            undecided
        });
    }

    pub(crate) fn used_exactly(&self, input_paths: &[String]) -> bool {
        let received = self.received.lock();
        let Some(report) = &received.report else {
            return false;
        };
        let used: BTreeSet<&str> = report
            .inputs
            .iter()
            .map(|input| input.store_path.as_str())
            .collect();
        used == input_paths.iter().map(String::as_str).collect()
    }

    pub(crate) fn report_with_stored_outputs(
        &self,
    ) -> Option<(WorkerBuildReport, Vec<UnrecordedOutput>)> {
        let received = self.received.lock();
        let report = received.report.clone()?;
        let paths: BTreeSet<&String> = report
            .outputs
            .iter()
            .map(|output| &output.store_path)
            .collect();
        let outputs = paths
            .into_iter()
            .map(|path| received.stored_outputs.get(path).cloned())
            .collect::<Option<Vec<_>>>()?;
        Some((report, outputs))
    }
}

pub struct FinishedEarlyBuild {
    pub assignment: Assignment,
    pub derivation: DerivationId,
    pub pending_inputs: Vec<DerivationId>,
    pub result: Arc<EarlyBuildResult>,
    pub strong_ref: Arc<()>,
}

pub struct WorkerEarlyBuilds {
    pub worker: String,
    pub builds: Vec<FinishedEarlyBuild>,
    pub worker_builds: WorkerUncommittedBuilds,
}
