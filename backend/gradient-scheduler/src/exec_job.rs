/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use gradient_db::scheduling::assignment_record::EXEC_KEY_PREFIX;
use gradient_pool::score::ScoreBreakdown;
use gradient_pool::score::exec::{self, ExecCandidate};
use gradient_pool::{ProjectAccess, WorkerCaps};
use gradient_types::exec::{
    ExecDefaults, ExecInventory, ExecRequirement, ExecSpec, Phase, hash_job_token,
    job_token_expiry, mint_job_token,
};
use gradient_types::ids::{EvaluationId, ExecJobAttemptId, ExecJobId, ProjectId, TaskId};
use gradient_wire::types::ExecJob;

use crate::exec_secrets::ResolvedSecretNames;
use crate::pending_job_input_store_paths::PendingJobInputStorePath;

#[derive(Debug, Clone)]
pub struct PendingExecJob {
    pub exec_job: ExecJobId,
    pub node_index: u32,
    pub evaluation_id: EvaluationId,
    pub project_id: ProjectId,
    pub task_id: TaskId,
    pub project_name: String,
    pub task_name: String,
    pub parent_job: Option<ExecJobId>,
    pub entry_point: String,
    pub repository: String,
    pub commit: String,
    pub source_repository_commit: Option<gradient_types::exec::RepositoryCommit>,
    pub architecture: String,
    pub spec: ExecSpec,
    pub image_path: Option<String>,
    pub retries_left: u32,
    pub keep_vm_running: bool,
    pub attempts_done: u32,
    pub last_phase: Option<Phase>,
    pub shared_direct_input_store_paths_with_probe_words_and_nar_sizes:
        Arc<[PendingJobInputStorePath]>,
    pub queued_at: chrono::NaiveDateTime,
    pub ready_at: chrono::NaiveDateTime,
    pub rescore_count: u32,
    pub api_url: String,
    pub assignment: Option<ExecAssignment>,
    pub secrets: ResolvedSecretNames,
    pub allows_project_credentials_and_privileged_actions: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecAssignment {
    pub exec_job: ExecJobId,
    pub attempt: ExecJobAttemptId,
    pub number: u32,
    pub retries_cap: u32,
    pub token_hash: String,
    pub token_expires_at: chrono::NaiveDateTime,
    pub master_port: Option<u16>,
}

pub fn exec_job_key(job: ExecJobId) -> String {
    format!("{EXEC_KEY_PREFIX}{job}")
}

impl PendingExecJob {
    pub fn requirement_for(&self, caps: &WorkerCaps) -> Option<ExecRequirement> {
        let inventory = caps.exec.as_ref()?;
        inventory
            .accepts_exec_job(self.exec_job.into_inner())
            .then(|| self.requirement_with(&inventory.defaults))
    }

    fn requirement_with(&self, defaults: &ExecDefaults) -> ExecRequirement {
        let mut requirement = ExecRequirement {
            secrets: self.secrets.worker.clone(),
            server_secrets: self.secrets.server_names(),
            ..self.spec.requirement_on(&self.architecture, defaults)
        };
        if !self.allows_project_credentials_and_privileged_actions {
            requirement.mounts.clear();
        }
        requirement
    }

    pub fn fits(&self, caps: &WorkerCaps) -> bool {
        self.worker_trust_allows(caps)
            && self
                .requirement_for(caps)
                .is_some_and(|requirement| caps.can_run_exec(&requirement, self.project_id))
    }

    pub fn worker_trust_allows(&self, caps: &WorkerCaps) -> bool {
        self.allows_project_credentials_and_privileged_actions
            || caps.exec.as_ref().is_some_and(ExecInventory::runs_in_vm)
    }

    pub fn dispatch_on(
        &self,
        caps: &WorkerCaps,
        master_port: Option<u16>,
    ) -> Option<(ExecAssignment, ExecJob)> {
        let token = mint_job_token();
        let assignment = self.assignment_on(caps, &token, master_port)?;
        let job = self.exec_job_for(caps, &assignment, token);
        Some((assignment, job))
    }

    fn assignment_on(
        &self,
        caps: &WorkerCaps,
        token: &str,
        master_port: Option<u16>,
    ) -> Option<ExecAssignment> {
        let inventory = caps.exec.as_ref()?;
        let limits = self.spec.limits_on(&inventory.allow, &inventory.defaults);
        Some(ExecAssignment {
            exec_job: self.exec_job,
            attempt: ExecJobAttemptId::now_v7(),
            number: self.attempts_done.saturating_add(1),
            retries_cap: limits.retries,
            token_hash: hash_job_token(token),
            token_expires_at: job_token_expiry(gradient_types::now(), limits.timeout_secs),
            master_port,
        })
    }

    fn exec_job_for(
        &self,
        caps: &WorkerCaps,
        assignment: &ExecAssignment,
        token: String,
    ) -> ExecJob {
        let inventory = caps.exec.clone().unwrap_or_default();
        let limits = self.spec.limits_on(&inventory.allow, &inventory.defaults);
        ExecJob {
            program: self.spec.program.clone(),
            args: self.spec.args.clone(),
            env: self.spec.env.clone(),
            image: self.image_path.clone(),
            requirement: self.requirement_with(&inventory.defaults),
            context: gradient_wire::types::JobContext {
                job: self.exec_job.to_string(),
                attempt: assignment.attempt.to_string(),
                evaluation: self.evaluation_id.to_string(),
                task: self.task_id.to_string(),
                project: self.project_id.to_string(),
                repository: self.repository.clone(),
                commit: self.commit.clone(),
                entry_point: self.entry_point.clone(),
                last_phase: self.last_phase.clone(),
                api_url: self.api_url.clone(),
                token,
                parent_job: self.parent_job.map(|job| job.to_string()),
                project_name: self.project_name.clone(),
                task_name: self.task_name.clone(),
                master_port: assignment.master_port,
                source_repository_commit: self.source_repository_commit.clone(),
            },
            secrets: self.spec.secrets.clone(),
            keep_running: self.spec.keep_running,
            timeout_secs: limits.timeout_secs,
            max_silent_secs: limits.max_silent_secs,
            attempt: assignment.number,
            keep_vm_running: self.keep_vm_running,
            wait_for_terminal: self.spec.wait_for_terminal,
        }
    }

    pub fn score_on(
        &self,
        worker: Option<&ExecInventory>,
        missing_nar_size: u64,
        peers: &[ExecPeer],
        now: chrono::NaiveDateTime,
    ) -> ScoreBreakdown {
        let no_inventory = ExecInventory::default();
        let inventory = worker.unwrap_or(&no_inventory);
        let requirement = self.requirement_with(&inventory.defaults);
        let candidate = ExecCandidate {
            requirement: &requirement,
            missing_nar_size,
            waited_secs: (now - self.ready_at).num_seconds(),
            rescore_count: self.rescore_count,
            warm_guest_elsewhere: peers.iter().any(|peer| self.has_warm_guest_on(peer)),
        };
        exec::score(&candidate, inventory)
    }

    fn has_warm_guest_on(&self, peer: &ExecPeer) -> bool {
        let Some(inventory) = peer.caps.exec.as_ref() else {
            return false;
        };
        let Some(requirement) = self.requirement_for(&peer.caps) else {
            return false;
        };
        peer.authorized.contains(&self.project_id)
            && peer
                .caps
                .allowed_jobs
                .contains(gradient_pool::WorkerJob::Exec)
            && peer.caps.can_run_exec(&requirement, self.project_id)
            && exec::has_usable_warm_guest(&requirement, inventory)
    }
}

#[derive(Debug, Clone)]
pub struct ExecPeer {
    pub authorized: ProjectAccess,
    pub caps: WorkerCaps,
}

#[cfg(test)]
mod tests {
    use crate::test_jobs::{allow_all, exec_caps, exec_job};
    use gradient_types::exec::{ExecDefaults, ExecSpec};

    #[test]
    fn a_worker_pinned_to_one_exec_job_fits_only_that_job() {
        let pinned_job = exec_job(ExecSpec::default());
        let other_job = exec_job(ExecSpec::default());
        let mut pinned = exec_caps(allow_all(), ExecDefaults::default());
        if let Some(inventory) = pinned.exec.as_mut() {
            inventory.pinned_exec_id = Some(pinned_job.exec_job.into_inner());
        }
        let unpinned = exec_caps(allow_all(), ExecDefaults::default());

        assert!(pinned_job.fits(&pinned));
        assert!(!other_job.fits(&pinned));
        assert!(other_job.fits(&unpinned));
    }

    #[test]
    fn default_mounts_are_left_out_for_an_unapproved_fork_pull_request() {
        let defaults = ExecDefaults {
            mounts: vec!["data".into()],
            ..ExecDefaults::default()
        };
        let mut job = exec_job(ExecSpec::default());
        job.allows_project_credentials_and_privileged_actions = true;
        assert_eq!(job.requirement_with(&defaults).mounts, defaults.mounts);

        job.allows_project_credentials_and_privileged_actions = false;
        assert!(job.requirement_with(&defaults).mounts.is_empty());
    }
}
