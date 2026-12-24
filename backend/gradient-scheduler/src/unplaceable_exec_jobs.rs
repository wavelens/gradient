/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::NaiveDateTime;
use gradient_types::{EvalCapability, ExecJobId, WaitingReason};
use gradient_util::sync::Mutex;

use crate::exec_secrets::SecretResolutionError;
use crate::unbuildable::UNBUILDABLE_GRACE_SECS;

#[derive(Debug, Default, Clone)]
pub(crate) struct UnplaceableExecJobs(Arc<Mutex<HashMap<ExecJobId, Unplaceable>>>);

#[derive(Debug)]
struct Unplaceable {
    missing: String,
    since: NaiveDateTime,
}

impl UnplaceableExecJobs {
    pub(crate) fn overdue(
        &self,
        job: ExecJobId,
        missing: Option<String>,
        now: NaiveDateTime,
    ) -> Option<String> {
        let mut jobs = self.0.lock();
        let Some(missing) = missing else {
            jobs.remove(&job);
            return None;
        };
        let entry = jobs.entry(job).or_insert_with(|| Unplaceable {
            missing: missing.clone(),
            since: now,
        });
        if entry.missing != missing {
            *entry = Unplaceable {
                missing,
                since: now,
            };
        }

        ((now - entry.since).num_seconds() >= UNBUILDABLE_GRACE_SECS).then(|| entry.missing.clone())
    }

    pub(crate) fn retain(&self, queued: &HashSet<ExecJobId>) {
        self.0.lock().retain(|job, _| queued.contains(job));
    }

    #[cfg(test)]
    pub(crate) fn backdate(&self, by: chrono::Duration) {
        for entry in self.0.lock().values_mut() {
            entry.since -= by;
        }
    }
}

pub(crate) fn unplaceable_job_message(
    secret_refusal: Option<&SecretResolutionError>,
    reason: Option<&WaitingReason>,
    waits_for_workers: bool,
) -> Option<String> {
    if waits_for_workers {
        return None;
    }
    if let Some(refusal) = secret_refusal {
        return Some(refusal.to_string());
    }
    let missing = missing_workers(reason?)?;
    Some(format!(
        "{missing}. Enable waiting for workers on the task to wait instead."
    ))
}

fn missing_workers(reason: &WaitingReason) -> Option<String> {
    match reason {
        WaitingReason::EvalWorkers {
            capability: EvalCapability::Exec,
            ..
        } => Some("No connected worker runs exec jobs".to_owned()),
        WaitingReason::ExecWorkers { unmet, .. } if unmet.zone_workers_across_servers => Some(
            "Enough workers match, but they connect to different server instances. All workers of a multi-node job need a connection to the same server instance"
                .to_owned(),
        ),
        WaitingReason::ExecWorkers { unmet, .. } if !unmet.is_empty() => {
            let mut without_names = unmet.clone();
            without_names.secrets.clear();
            let missing = [
                (!without_names.is_empty()).then(|| without_names.to_string()),
                (!unmet.secrets.is_empty()).then(|| "secrets".to_owned()),
            ];
            Some(format!(
                "No connected worker offers {}",
                missing.into_iter().flatten().collect::<Vec<_>>().join(",")
            ))
        }
        WaitingReason::ExecWorkers {
            matching_workers: 0,
            ..
        } => Some("No connected worker offers every requirement at once".to_owned()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use gradient_types::ExecUnmet;

    fn waiting(unmet: ExecUnmet, matching_workers: u32) -> WaitingReason {
        WaitingReason::ExecWorkers {
            unmet,
            connected_workers: 2,
            matching_workers,
        }
    }

    fn ssh() -> WaitingReason {
        waiting(
            ExecUnmet {
                ssh: true,
                ..ExecUnmet::default()
            },
            0,
        )
    }

    fn after(secs: i64) -> NaiveDateTime {
        NaiveDateTime::default() + Duration::seconds(secs)
    }

    #[test]
    fn a_job_no_worker_can_run_is_overdue_after_the_grace() {
        let jobs = UnplaceableExecJobs::default();
        let job = ExecJobId::now_v7();
        assert_eq!(
            jobs.overdue(
                job,
                unplaceable_job_message(None, Some(&ssh()), false),
                after(0)
            ),
            None
        );
        assert_eq!(
            jobs.overdue(job, unplaceable_job_message(None, Some(&ssh()), false), after(UNBUILDABLE_GRACE_SECS)),
            Some(
                "No connected worker offers ssh. Enable waiting for workers on the task to wait instead."
                    .to_owned()
            )
        );
    }

    #[test]
    fn unrunnable_job_error_omits_secret_names() {
        for (ssh, offers) in [(false, "secrets"), (true, "ssh,secrets")] {
            let unmet = ExecUnmet {
                ssh,
                secrets: vec!["deploy-password".into()],
                ..ExecUnmet::default()
            };
            assert_eq!(
                missing_workers(&waiting(unmet, 0)).unwrap(),
                format!("No connected worker offers {offers}")
            );
        }
    }

    #[test]
    fn a_task_waiting_for_workers_keeps_the_job() {
        let jobs = UnplaceableExecJobs::default();
        let job = ExecJobId::now_v7();
        jobs.overdue(
            job,
            unplaceable_job_message(None, Some(&ssh()), true),
            after(0),
        );
        assert_eq!(
            jobs.overdue(
                job,
                unplaceable_job_message(None, Some(&ssh()), true),
                after(UNBUILDABLE_GRACE_SECS * 10)
            ),
            None
        );
    }

    #[test]
    fn busy_matching_workers_never_end_the_job() {
        let jobs = UnplaceableExecJobs::default();
        let job = ExecJobId::now_v7();
        let busy = waiting(ExecUnmet::default(), 1);
        jobs.overdue(
            job,
            unplaceable_job_message(None, Some(&busy), false),
            after(0),
        );
        assert_eq!(
            jobs.overdue(
                job,
                unplaceable_job_message(None, Some(&busy), false),
                after(UNBUILDABLE_GRACE_SECS * 10)
            ),
            None
        );
    }

    #[test]
    fn a_changed_or_cleared_gap_restarts_the_grace() {
        let jobs = UnplaceableExecJobs::default();
        let job = ExecJobId::now_v7();
        let no_exec_worker = WaitingReason::eval_workers(EvalCapability::Exec, 0);
        jobs.overdue(
            job,
            unplaceable_job_message(None, Some(&no_exec_worker), false),
            after(0),
        );
        assert_eq!(
            jobs.overdue(
                job,
                unplaceable_job_message(None, Some(&ssh()), false),
                after(UNBUILDABLE_GRACE_SECS)
            ),
            None,
            "the missing permission changed"
        );
        jobs.overdue(job, None, after(UNBUILDABLE_GRACE_SECS + 1));
        assert_eq!(
            jobs.overdue(
                job,
                unplaceable_job_message(None, Some(&ssh()), false),
                after(UNBUILDABLE_GRACE_SECS * 2)
            ),
            None,
            "a worker fitted in between"
        );
    }

    #[test]
    fn workers_that_fit_only_apart_still_count_as_missing() {
        let jobs = UnplaceableExecJobs::default();
        let job = ExecJobId::now_v7();
        let apart = waiting(ExecUnmet::default(), 0);
        jobs.overdue(
            job,
            unplaceable_job_message(None, Some(&apart), false),
            after(0),
        );
        assert!(
            jobs.overdue(
                job,
                unplaceable_job_message(None, Some(&apart), false),
                after(UNBUILDABLE_GRACE_SECS)
            )
            .is_some()
        );
    }
}
