/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gradient_entity::build::BuildStatus;
use gradient_types::*;
use gradient_util::sync::Mutex;
use gradient_wire::types::ImportOutcome;

use crate::unbuildable::UNBUILDABLE_GRACE_SECS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedBuild {
    pub derivation: DerivationId,
    pub derivation_build: DerivationBuildId,
    pub build_id: BuildJobId,
    pub drv_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportWait {
    pub worker: String,
    pub job_id: String,
    pub request_id: String,
    pub evaluation: EvaluationId,
    pub builds: Vec<ImportedBuild>,
    pub unbuildable_since: Option<chrono::NaiveDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportAnswer {
    pub worker: String,
    pub job_id: String,
    pub request_id: String,
    pub derivations: Vec<DerivationId>,
    pub outcome: ImportOutcome,
}

impl ImportAnswer {
    fn to(wait: ImportWait, outcome: ImportOutcome) -> Self {
        Self {
            worker: wait.worker,
            job_id: wait.job_id,
            request_id: wait.request_id,
            derivations: wait.builds.iter().map(|b| b.derivation).collect(),
            outcome,
        }
    }
}

#[derive(Debug, Default)]
struct Waits {
    waits: Vec<ImportWait>,
}

impl Waits {
    pub fn is_empty(&self) -> bool {
        self.waits.is_empty()
    }

    pub fn register(&mut self, mut wait: ImportWait) {
        let earlier = self
            .waits
            .iter()
            .position(|w| w.job_id == wait.job_id && w.request_id == wait.request_id);
        if let Some(earlier) = earlier {
            wait.unbuildable_since = self.waits.remove(earlier).unbuildable_since;
        }
        self.waits.push(wait);
    }

    pub fn waited_builds(&self) -> Vec<DerivationBuildId> {
        self.waits
            .iter()
            .flat_map(|w| w.builds.iter().map(|b| b.derivation_build))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn waiting_evaluations(&self) -> Vec<EvaluationId> {
        self.waits
            .iter()
            .map(|w| w.evaluation)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn settle(
        &mut self,
        statuses: &HashMap<DerivationBuildId, BuildStatus>,
    ) -> Vec<ImportAnswer> {
        self.take_answered(|wait| outcome(wait, statuses))
    }

    pub fn answer_unbuildable(
        &mut self,
        unbuildable_reasons: &HashMap<EvaluationId, HashMap<DerivationBuildId, String>>,
        now: chrono::NaiveDateTime,
    ) -> Vec<ImportAnswer> {
        self.take_answered(|wait| {
            let unbuildable = unbuildable_reasons
                .get(&wait.evaluation)
                .and_then(|reasons| {
                    wait.builds
                        .iter()
                        .find_map(|build| Some((build, reasons.get(&build.derivation_build)?)))
                });
            let Some((build, reason)) = unbuildable else {
                wait.unbuildable_since = None;
                return None;
            };
            let since = *wait.unbuildable_since.get_or_insert(now);
            if (now - since).num_seconds() < UNBUILDABLE_GRACE_SECS {
                return None;
            }

            Some(ImportOutcome::Failed {
                drv_path: build.drv_path.clone(),
                build_id: build.build_id.to_string(),
                status: reason.clone(),
            })
        })
    }

    fn take_answered(
        &mut self,
        mut decide: impl FnMut(&mut ImportWait) -> Option<ImportOutcome>,
    ) -> Vec<ImportAnswer> {
        let (answered, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.waits)
            .into_iter()
            .map(|mut wait| (decide(&mut wait), wait))
            .partition(|(outcome, _)| outcome.is_some());
        self.waits = waiting.into_iter().map(|(_, wait)| wait).collect();

        answered
            .into_iter()
            .filter_map(|(outcome, wait)| outcome.map(|o| ImportAnswer::to(wait, o)))
            .collect()
    }

    pub fn drop_evaluations(&mut self, evaluations: &HashSet<EvaluationId>) -> usize {
        let before = self.waits.len();
        self.waits.retain(|w| !evaluations.contains(&w.evaluation));
        before - self.waits.len()
    }
}

#[derive(Clone, Debug, Default)]
pub struct ImportWaits(Arc<Mutex<Waits>>);

impl ImportWaits {
    pub async fn is_empty(&self) -> bool {
        self.0.lock().is_empty()
    }

    #[cfg(test)]
    pub fn waiting_requests(&self) -> usize {
        self.0.lock().waits.len()
    }

    pub async fn register_and_settle(
        &self,
        wait: ImportWait,
        statuses: &HashMap<DerivationBuildId, BuildStatus>,
    ) -> Vec<ImportAnswer> {
        let mut waits = self.0.lock();
        waits.register(wait);
        waits.settle(statuses)
    }

    pub async fn waited_builds(&self) -> Vec<DerivationBuildId> {
        self.0.lock().waited_builds()
    }

    pub async fn waited_builds_and_evaluations(
        &self,
    ) -> Option<(Vec<DerivationBuildId>, Vec<EvaluationId>)> {
        let waits = self.0.lock();
        if waits.is_empty() {
            return None;
        }

        Some((waits.waited_builds(), waits.waiting_evaluations()))
    }

    pub async fn drop_finished_and_settle(
        &self,
        finished: &HashSet<EvaluationId>,
        statuses: &HashMap<DerivationBuildId, BuildStatus>,
    ) -> Vec<ImportAnswer> {
        let mut waits = self.0.lock();
        waits.drop_evaluations(finished);
        waits.settle(statuses)
    }

    pub async fn answer_unbuildable(
        &self,
        unbuildable_reasons: &HashMap<EvaluationId, HashMap<DerivationBuildId, String>>,
        now: chrono::NaiveDateTime,
    ) -> Vec<ImportAnswer> {
        self.0.lock().answer_unbuildable(unbuildable_reasons, now)
    }

    pub async fn drop_evaluations(&self, evaluations: &HashSet<EvaluationId>) -> usize {
        self.0.lock().drop_evaluations(evaluations)
    }

    pub async fn release_import_waits_for_worker(&self, worker: &str) {
        self.0.lock().waits.retain(|w| w.worker != worker);
    }
}

pub(crate) fn import_failure_reason(status: BuildStatus) -> &'static str {
    match status {
        BuildStatus::FailedTimeout => "its build timed out",
        BuildStatus::DependencyFailed => "a dependency of the needed build failed",
        BuildStatus::Aborted | BuildStatus::Skipped => "the build did not complete",
        _ => "its build failed",
    }
}

fn outcome(
    wait: &ImportWait,
    statuses: &HashMap<DerivationBuildId, BuildStatus>,
) -> Option<ImportOutcome> {
    let mut failed = None;
    for build in &wait.builds {
        let status = *statuses.get(&build.derivation_build)?;
        if !status.is_terminal() {
            return None;
        }

        if failed.is_none() && !status.is_terminal_success() {
            failed = Some(ImportOutcome::Failed {
                drv_path: build.drv_path.clone(),
                build_id: build.build_id.to_string(),
                status: import_failure_reason(status).into(),
            });
        }
    }

    Some(failed.unwrap_or(ImportOutcome::Completed {
        realisations: Vec::new(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn imported(drv_path: &str) -> ImportedBuild {
        ImportedBuild {
            derivation: DerivationId::now_v7(),
            derivation_build: DerivationBuildId::now_v7(),
            build_id: BuildJobId::now_v7(),
            drv_path: drv_path.to_owned(),
        }
    }

    fn wait(evaluation: EvaluationId, builds: Vec<ImportedBuild>) -> ImportWait {
        ImportWait {
            worker: "w1".into(),
            job_id: format!("eval:{evaluation}"),
            request_id: "r1".into(),
            evaluation,
            builds,
            unbuildable_since: None,
        }
    }

    #[test]
    fn the_last_terminal_build_settles_the_request_with_the_first_failure() {
        let (a, b, c) = (imported("a.drv"), imported("b.drv"), imported("c.drv"));
        let mut waits = Waits::default();
        waits.register(wait(
            EvaluationId::now_v7(),
            vec![a.clone(), b.clone(), c.clone()],
        ));

        let mut statuses = HashMap::from([
            (a.derivation_build, BuildStatus::Completed),
            (b.derivation_build, BuildStatus::DependencyFailed),
            (c.derivation_build, BuildStatus::Building),
        ]);
        assert!(waits.settle(&statuses).is_empty(), "c is still building");

        statuses.insert(c.derivation_build, BuildStatus::FailedPermanent);
        let answers = waits.settle(&statuses);
        assert_eq!(answers.len(), 1);
        assert_eq!(
            answers[0].outcome,
            ImportOutcome::Failed {
                drv_path: "b.drv".into(),
                build_id: b.build_id.to_string(),
                status: "a dependency of the needed build failed".into(),
            }
        );
        assert!(waits.is_empty());
        assert!(waits.settle(&statuses).is_empty(), "a request answers once");
    }

    #[test]
    fn a_substituted_import_completes_and_a_retried_import_keeps_waiting() {
        let (a, b) = (imported("a.drv"), imported("b.drv"));
        let mut waits = Waits::default();
        waits.register(wait(EvaluationId::now_v7(), vec![a.clone(), b.clone()]));

        let mut statuses = HashMap::from([
            (a.derivation_build, BuildStatus::Substituted),
            (b.derivation_build, BuildStatus::FailedTransient),
        ]);
        assert!(waits.settle(&statuses).is_empty());

        statuses.insert(b.derivation_build, BuildStatus::Skipped);
        assert!(
            waits.settle(&statuses).is_empty(),
            "a skipped build can come back"
        );

        statuses.insert(b.derivation_build, BuildStatus::Completed);
        let answers = waits.settle(&statuses);
        assert_eq!(
            answers[0].outcome,
            ImportOutcome::Completed {
                realisations: Vec::new()
            }
        );
        assert_eq!(
            (answers[0].worker.as_str(), answers[0].request_id.as_str()),
            ("w1", "r1")
        );
    }

    #[test]
    fn an_aborted_evaluation_drops_its_waits() {
        let (aborted, live) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let (a, b) = (imported("a.drv"), imported("b.drv"));
        let mut waits = Waits::default();
        waits.register(wait(aborted, vec![a.clone()]));
        waits.register(wait(live, vec![b.clone()]));

        assert_eq!(waits.drop_evaluations(&HashSet::from([aborted])), 1);

        let answers = waits.settle(&HashMap::from([
            (a.derivation_build, BuildStatus::Aborted),
            (b.derivation_build, BuildStatus::Completed),
        ]));
        assert_eq!(answers.len(), 1, "no answer reaches the aborted job");
        assert_eq!(waits.waiting_evaluations(), Vec::<EvaluationId>::new());
    }

    #[test]
    fn an_import_unbuildable_for_the_whole_grace_fails_with_the_reason() {
        let (a, b) = (imported("a.drv"), imported("b.drv"));
        let (stuck, other) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let mut waits = Waits::default();
        waits.register(wait(stuck, vec![a.clone(), b.clone()]));
        waits.register(wait(other, vec![a, b.clone()]));

        let reason = "no connected worker provides aarch64-darwin".to_owned();
        let unbuildable =
            HashMap::from([(stuck, HashMap::from([(b.derivation_build, reason.clone())]))]);
        let start = gradient_types::now();
        let at = |seconds| start + chrono::Duration::seconds(seconds);

        assert!(waits.answer_unbuildable(&unbuildable, at(0)).is_empty());
        assert!(waits.answer_unbuildable(&unbuildable, at(299)).is_empty());
        assert!(
            waits
                .answer_unbuildable(&HashMap::new(), at(300))
                .is_empty()
        );
        assert!(
            waits.answer_unbuildable(&unbuildable, at(301)).is_empty(),
            "a worker that was back in between starts the grace again"
        );

        let answers = waits.answer_unbuildable(&unbuildable, at(601));
        assert_eq!(answers.len(), 1);
        assert_eq!(
            answers[0].outcome,
            ImportOutcome::Failed {
                drv_path: "b.drv".into(),
                build_id: b.build_id.to_string(),
                status: reason,
            }
        );
        assert_eq!(waits.waiting_evaluations(), vec![other]);
    }

    #[test]
    fn repeated_import_does_not_restart_fail_wait() {
        let build = imported("a.drv");
        let repeated = wait(EvaluationId::now_v7(), vec![build.clone()]);
        let unbuildable = HashMap::from([(
            repeated.evaluation,
            HashMap::from([(build.derivation_build, "no worker".to_owned())]),
        )]);
        let start = gradient_types::now();
        let mut waits = Waits::default();
        waits.register(repeated.clone());
        assert!(waits.answer_unbuildable(&unbuildable, start).is_empty());

        waits.register(repeated);

        let grace_end = start + chrono::Duration::seconds(UNBUILDABLE_GRACE_SECS);
        assert_eq!(waits.answer_unbuildable(&unbuildable, grace_end).len(), 1);
    }
}
