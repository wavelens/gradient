/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use gradient_wire::types::{JobSizeTotals, JobTotals};

use crate::actor::should_send_demand;

const MIN_RECALC_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProxyWorkTotals {
    pub queued: Vec<(String, JobTotals)>,
    pub running: Vec<(String, JobTotals)>,
    pub queued_by_job_size: Vec<JobSizeTotals>,
}

#[derive(Debug, Default)]
pub(crate) struct ProxyWorkTotalsLastCalculationAndSend {
    calculated_at: Option<Instant>,
    sent: Option<ProxyWorkTotals>,
    waiting_for_other_server_states: bool,
}

impl ProxyWorkTotalsLastCalculationAndSend {
    pub fn new_waiting_for_worker_states() -> Self {
        Self {
            waiting_for_other_server_states: true,
            ..Self::default()
        }
    }

    pub fn clear_wait_for_worker_states(&mut self) {
        self.waiting_for_other_server_states = false;
    }

    pub fn can_recalculate(&self, now: Instant) -> bool {
        !self.waiting_for_other_server_states
            && self
                .calculated_at
                .is_none_or(|at| now.saturating_duration_since(at) >= MIN_RECALC_INTERVAL)
    }

    pub fn update_sent_totals(
        &mut self,
        totals: ProxyWorkTotals,
        now: Instant,
    ) -> Option<ProxyWorkTotals> {
        self.calculated_at = Some(now);
        let send = self.sent.as_ref().is_none_or(|sent| {
            has_totals_to_send(by_name(&sent.queued), by_name(&totals.queued))
                || has_totals_to_send(by_name(&sent.running), by_name(&totals.running))
                || has_totals_to_send(
                    by_job_size(&sent.queued_by_job_size),
                    by_job_size(&totals.queued_by_job_size),
                )
        });
        send.then(|| self.sent.insert(totals).clone())
    }
}

fn by_name(totals: &[(String, JobTotals)]) -> impl Iterator<Item = (&str, JobTotals)> {
    totals.iter().map(|(name, totals)| (name.as_str(), *totals))
}

fn by_job_size(totals: &[JobSizeTotals]) -> impl Iterator<Item = ((&str, u32, u64), JobTotals)> {
    totals.iter().map(|size| {
        let key = (
            size.architecture.as_str(),
            size.max_job_cores,
            size.job_ram_mb,
        );
        (key, size.totals)
    })
}

fn has_totals_to_send<K: Ord>(
    sent: impl Iterator<Item = (K, JobTotals)>,
    current: impl Iterator<Item = (K, JobTotals)>,
) -> bool {
    let mut by_key: BTreeMap<K, (JobTotals, JobTotals)> = BTreeMap::new();
    for (key, totals) in sent {
        by_key.entry(key).or_default().0 = totals;
    }
    for (key, totals) in current {
        by_key.entry(key).or_default().1 = totals;
    }
    by_key.values().any(|(sent, current)| {
        amounts(sent)
            .into_iter()
            .zip(amounts(current))
            .any(|(sent, current)| should_send_demand(sent, current))
    })
}

fn amounts(totals: &JobTotals) -> [u64; 5] {
    [
        totals.jobs.into(),
        totals.exec_jobs.into(),
        totals.core_seconds,
        totals.millicores,
        totals.ram_mb,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_session_gets_no_totals_before_the_worker_states_of_the_other_servers_are_loaded() {
        let now = Instant::now();
        let mut last = ProxyWorkTotalsLastCalculationAndSend::new_waiting_for_worker_states();
        assert!(!last.can_recalculate(now));

        last.clear_wait_for_worker_states();
        assert!(last.can_recalculate(now));
    }

    #[test]
    fn sends_quarter_change_new_key_and_removed_key_but_not_small_change_or_within_one_second() {
        let of = |key: &str, core_seconds| {
            let totals = JobTotals {
                jobs: 1,
                core_seconds,
                ..JobTotals::default()
            };
            vec![(key.to_owned(), totals)]
        };
        let start = Instant::now();
        let mut last = ProxyWorkTotalsLastCalculationAndSend::default();
        let mut sends = |queued, running| {
            let totals = ProxyWorkTotals {
                queued,
                running,
                ..ProxyWorkTotals::default()
            };
            last.update_sent_totals(totals, start).is_some()
        };

        assert!(sends(vec![], vec![]), "a new session gets the totals once");
        assert!(!sends(vec![], vec![]));
        assert!(sends(of("x86_64-linux", 400), vec![]), "new key");
        assert!(
            !sends(of("x86_64-linux", 301), vec![]),
            "less than a quarter"
        );
        assert!(sends(of("x86_64-linux", 300), vec![]), "a quarter");
        assert!(sends(vec![], of("w1", 300)), "queued key removed");
        assert!(sends(vec![], of("w2", 300)), "other worker");
        assert!(sends(vec![], vec![]), "running key removed");

        assert!(!last.can_recalculate(start + Duration::from_millis(999)));
        assert!(last.can_recalculate(start + Duration::from_secs(1)));
    }

    #[test]
    fn sends_when_queued_jobs_move_to_another_size_with_equal_totals() {
        let totals = JobTotals {
            jobs: 1,
            ..JobTotals::default()
        };
        let report = |job_ram_mb| ProxyWorkTotals {
            queued: vec![("x86_64-linux".into(), totals)],
            running: vec![],
            queued_by_job_size: vec![JobSizeTotals {
                architecture: "x86_64-linux".into(),
                max_job_cores: 1,
                job_ram_mb,
                totals,
            }],
        };
        let now = Instant::now();
        let mut last = ProxyWorkTotalsLastCalculationAndSend::default();

        assert!(last.update_sent_totals(report(2_048), now).is_some());
        assert!(last.update_sent_totals(report(2_048), now).is_none());
        assert_eq!(
            last.update_sent_totals(report(65_536), now),
            Some(report(65_536))
        );
    }
}
