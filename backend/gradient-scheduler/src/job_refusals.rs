/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::{NaiveDateTime, TimeDelta};
use gradient_entity::dispatched_job::JobRefusal;
use gradient_pool::score::ScoreBreakdown;
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};

const MAX_COUNTED_WORKERS_PER_REASON: usize = 64;
const MIN_READY_TIME_FOR_REFUSALS: TimeDelta = TimeDelta::seconds(1);

#[derive(Debug, Clone, Copy)]
pub(crate) enum RefusalReason<'a> {
    Rule(&'a str),
    KeptForWorker(&'a str),
}

impl RefusalReason<'_> {
    fn describes(self, refusal: &JobRefusal) -> bool {
        match self {
            Self::Rule(rule) => refusal.rule.as_deref() == Some(rule),
            Self::KeptForWorker(_) => refusal.kept_for_worker_id.is_some(),
        }
    }
}

#[derive(Debug)]
struct CountedRefusal {
    refusal: JobRefusal,
    counted_worker_hashes: Vec<u64>,
}

#[derive(Debug, Default)]
pub(crate) struct JobRefusals {
    by_job: HashMap<String, Vec<CountedRefusal>>,
    worker_id_hasher: RandomState,
}

pub(crate) fn refusing_rules(
    breakdown: &ScoreBreakdown,
) -> impl Iterator<Item = RefusalReason<'_>> {
    let lowest_rule = breakdown
        .rules
        .iter()
        .filter(|_| breakdown.vetoes.is_empty())
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(rule, _)| rule.as_ref());
    breakdown
        .vetoes
        .iter()
        .map(String::as_str)
        .chain(lowest_rule)
        .map(RefusalReason::Rule)
}

impl CountedRefusal {
    fn first(reason: RefusalReason<'_>, worker_id: &str, now: NaiveDateTime) -> Self {
        let (rule, kept_for_worker_id) = match reason {
            RefusalReason::Rule(rule) => (Some(rule.to_owned()), None),
            RefusalReason::KeptForWorker(better) => (None, Some(better.to_owned())),
        };
        Self {
            refusal: JobRefusal {
                rule,
                kept_for_worker_id,
                last_worker_id: worker_id.to_owned(),
                refusing_worker_count: 0,
                first_refused_at: now,
                last_refused_at: now,
            },
            counted_worker_hashes: Vec::new(),
        }
    }

    fn repeat(
        &mut self,
        reason: RefusalReason<'_>,
        worker_id: &str,
        worker_id_hash: u64,
        now: NaiveDateTime,
    ) {
        if let (RefusalReason::KeptForWorker(better), Some(last)) =
            (reason, &mut self.refusal.kept_for_worker_id)
        {
            better.clone_into(last);
        }
        worker_id.clone_into(&mut self.refusal.last_worker_id);
        self.refusal.last_refused_at = now;
        if self.counted_worker_hashes.len() < MAX_COUNTED_WORKERS_PER_REASON
            && !self.counted_worker_hashes.contains(&worker_id_hash)
        {
            self.counted_worker_hashes.push(worker_id_hash);
            self.refusal.refusing_worker_count += 1;
        }
    }
}

impl JobRefusals {
    pub(crate) fn record_refusal<'a>(
        &mut self,
        job_id: &str,
        worker_id: &str,
        reasons: impl IntoIterator<Item = RefusalReason<'a>>,
        now: NaiveDateTime,
        ready_at: impl FnOnce() -> Option<NaiveDateTime>,
    ) {
        let refusals = match self.by_job.get_mut(job_id) {
            Some(refusals) => refusals,
            None if ready_at().is_none_or(|at| now - at < MIN_READY_TIME_FOR_REFUSALS) => return,
            None => self.by_job.entry(job_id.to_owned()).or_default(),
        };
        let worker_id_hash = self.worker_id_hasher.hash_one(worker_id);
        for reason in reasons {
            let known = refusals
                .iter()
                .position(|known| reason.describes(&known.refusal))
                .unwrap_or_else(|| {
                    refusals.push(CountedRefusal::first(reason, worker_id, now));
                    refusals.len() - 1
                });
            refusals[known].repeat(reason, worker_id, worker_id_hash, now);
        }
    }

    pub(crate) fn take_job_refusals(&mut self, job_id: &str) -> Vec<JobRefusal> {
        self.by_job
            .remove(job_id)
            .unwrap_or_default()
            .into_iter()
            .map(|counted| counted.refusal)
            .collect()
    }

    pub(crate) fn forget(&mut self, job_id: &str) {
        self.by_job.remove(job_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> NaiveDateTime {
        chrono::DateTime::UNIX_EPOCH.naive_utc() + TimeDelta::seconds(secs)
    }

    fn vetoed_by(rules: &[&str]) -> ScoreBreakdown {
        ScoreBreakdown {
            vetoes: rules.iter().map(ToString::to_string).collect(),
            ..Default::default()
        }
    }

    fn refuse(refusals: &mut JobRefusals, worker_id: &str, breakdown: &ScoreBreakdown, secs: i64) {
        refusals.record_refusal(
            "job",
            worker_id,
            refusing_rules(breakdown),
            at(secs),
            || Some(at(-10)),
        );
    }

    fn summary(refusals: &[JobRefusal]) -> Vec<(&str, &str, u32, i64, i64)> {
        refusals
            .iter()
            .map(|refusal| {
                (
                    refusal.rule.as_deref().unwrap_or_default(),
                    refusal.last_worker_id.as_str(),
                    refusal.refusing_worker_count,
                    refusal.first_refused_at.and_utc().timestamp(),
                    refusal.last_refused_at.and_utc().timestamp(),
                )
            })
            .collect()
    }

    #[test]
    fn each_reason_has_one_entry_for_all_workers() {
        let mut refusals = JobRefusals::default();
        let (ram, cpu) = (vetoed_by(&["Ram"]), vetoed_by(&["Cpu"]));
        for (secs, breakdown) in [(2, &ram), (3, &ram), (4, &cpu), (5, &ram)] {
            refuse(&mut refusals, "w1", breakdown, secs);
        }
        refuse(&mut refusals, "w2", &vetoed_by(&["Ram", "Cpu"]), 6);

        let taken = refusals.take_job_refusals("job");
        assert_eq!(
            summary(&taken),
            [("Ram", "w2", 2, 2, 6), ("Cpu", "w2", 2, 4, 6)]
        );
        assert!(refusals.take_job_refusals("job").is_empty());
    }

    #[test]
    fn a_score_below_zero_names_the_rule_with_the_lowest_points() {
        let mut refusals = JobRefusals::default();
        let below_zero = ScoreBreakdown {
            rules: [("Wait".into(), 5.0), ("Transfer".into(), -90.0)].into(),
            total: -85.0,
            ..Default::default()
        };
        refuse(&mut refusals, "w1", &below_zero, 2);

        let taken = refusals.take_job_refusals("job");
        assert_eq!(summary(&taken), [("Transfer", "w1", 1, 2, 2)]);
    }

    #[test]
    fn twenty_refusing_workers_keep_the_first_refusal_time() {
        let mut refusals = JobRefusals::default();
        let (ram, both) = (vetoed_by(&["Ram"]), vetoed_by(&["Ram", "Cpu"]));
        for secs in 0..=600 {
            for worker in 0..20 {
                let breakdown = if (secs + worker) % 2 == 0 {
                    &ram
                } else {
                    &both
                };
                refuse(&mut refusals, &format!("w{worker}"), breakdown, secs);
            }
        }

        let taken = refusals.take_job_refusals("job");
        assert_eq!(
            summary(&taken),
            [("Ram", "w19", 20, 0, 600), ("Cpu", "w19", 20, 0, 600)]
        );
    }

    #[test]
    fn worker_count_stops_at_the_limit() {
        let mut refusals = JobRefusals::default();
        for worker in 0..100 {
            refuse(
                &mut refusals,
                &format!("w{worker}"),
                &vetoed_by(&["Ram"]),
                2,
            );
        }

        let taken = refusals.take_job_refusals("job");
        assert_eq!(summary(&taken), [("Ram", "w99", 64, 2, 2)]);
    }

    #[test]
    fn a_job_that_starts_at_once_has_no_refusals() {
        let mut refusals = JobRefusals::default();
        refusals.record_refusal("job", "w1", [RefusalReason::Rule("Ram")], at(0), || {
            Some(at(0))
        });

        assert!(refusals.take_job_refusals("job").is_empty());
    }
}
