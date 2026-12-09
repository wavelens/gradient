/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use gradient_vm::{VmStateChange, VmStates};
use gradient_wire::messages::{ClientMessage, VmStateKind};
use gradient_worker_client::connection::ProtoWriter;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;

use super::jobs::WorkerJobs;

pub(super) fn spawn_vm_report(
    states: &VmStates,
    jobs: Arc<WorkerJobs>,
    writer: ProtoWriter,
) -> AbortOnDropHandle<()> {
    let mut changes = states.subscribe();
    let live = states.live();
    let send = async move |change| {
        let report = {
            let registry = jobs.registry.lock();
            report_for_session(change, |job| registry.runs(job))
        };
        if let Some(report) = report
            && let Err(e) = writer.send(report).await
        {
            debug!(error = %e, "VmState send failed");
        }
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "Sessions abort the task when they drop the handle."
    )]
    let task = tokio::spawn(async move {
        for change in live {
            send(change).await;
        }
        loop {
            match changes.recv().await {
                Ok(change) => send(change).await,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            }
        }
    });
    AbortOnDropHandle::new(task)
}

pub(super) fn report_for_session(
    change: VmStateChange,
    runs: impl Fn(&str) -> bool,
) -> Option<ClientMessage> {
    let owned = change.job_id.as_deref().is_some_and(&runs);
    if change.state == VmStateKind::Running && !owned {
        return None;
    }
    Some(ClientMessage::VmState {
        vm: change.vm.to_string(),
        state: change.state,
        job_id: change.job_id.filter(|_| owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_vm::GuestId;

    fn change(state: VmStateKind, job_id: Option<&str>) -> VmStateChange {
        VmStateChange {
            vm: GuestId::new(),
            state,
            job_id: job_id.map(str::to_owned),
        }
    }

    fn job_of(report: Option<ClientMessage>) -> Option<Option<String>> {
        match report? {
            ClientMessage::VmState { job_id, .. } => Some(job_id),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_warm_vm_reaches_every_session() {
        assert_eq!(
            job_of(report_for_session(change(VmStateKind::Warm, None), |_| {
                false
            })),
            Some(None)
        );
    }

    #[test]
    fn a_running_vm_reaches_only_the_session_running_its_job() {
        let running = || change(VmStateKind::Running, Some("exec:j1"));
        assert_eq!(
            job_of(report_for_session(running(), |job| job == "exec:j1")),
            Some(Some("exec:j1".into()))
        );
        assert_eq!(job_of(report_for_session(running(), |_| false)), None);
    }

    #[test]
    fn a_stop_reaches_every_session_but_names_the_job_only_to_its_owner() {
        let stopped = || change(VmStateKind::Stopped, Some("exec:j1"));
        assert_eq!(job_of(report_for_session(stopped(), |_| false)), Some(None));
        assert_eq!(
            job_of(report_for_session(stopped(), |job| job == "exec:j1")),
            Some(Some("exec:j1".into()))
        );
    }
}
