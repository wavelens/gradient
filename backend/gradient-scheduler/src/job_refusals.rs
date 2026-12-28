/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::{NaiveDateTime, TimeDelta};
use gradient_pool::score::ScoreBreakdown;
use gradient_pool::score::rules::CoreSaturationRule;
use std::collections::HashMap;

const MAX_REFUSALS_PER_JOB: usize = 16;
const MIN_READY_TIME_FOR_REFUSALS: TimeDelta = TimeDelta::seconds(1);

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct JobRefusal {
    pub worker_id: String,
    pub refusal_reasons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept_for_worker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    pub first_refused_at: NaiveDateTime,
    pub last_refused_at: NaiveDateTime,
}

/// Workers with a full CPU receive no build scoring at all. Schedulers store those refusals once
/// per worker and add them to the job at job start.
#[derive(Debug)]
struct CpuFullRefusalPeriod {
    first_refused_at: NaiveDateTime,
    last_refused_at: NaiveDateTime,
    cpu_full: bool,
}

#[derive(Debug, Default)]
pub(crate) struct JobRefusals {
    by_job: HashMap<String, Vec<JobRefusal>>,
    cpu_full_by_worker: HashMap<String, CpuFullRefusalPeriod>,
}

fn refusal_reasons(breakdown: &ScoreBreakdown) -> impl Iterator<Item = &str> {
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
}

impl JobRefusals {
    pub(crate) fn record_refusal(
        &mut self,
        job_id: &str,
        worker_id: &str,
        breakdown: &ScoreBreakdown,
        kept_for_worker_id: Option<&str>,
        now: NaiveDateTime,
        ready_at: impl FnOnce() -> Option<NaiveDateTime>,
    ) {
        let reasons = || refusal_reasons(breakdown).filter(|_| kept_for_worker_id.is_none());
        if let Some(known) = self.by_job.get_mut(job_id).and_then(|refusals| {
            refusals.iter_mut().find(|refusal| {
                refusal.worker_id == worker_id
                    && refusal.kept_for_worker_id.as_deref() == kept_for_worker_id
                    && refusal.refusal_reasons.iter().eq(reasons())
            })
        }) {
            known.last_refused_at = now;
            known.score = Some(breakdown.total);
            return;
        }
        if ready_at().is_none_or(|ready_at| now - ready_at < MIN_READY_TIME_FOR_REFUSALS) {
            return;
        }
        let refusals = self.by_job.entry(job_id.to_owned()).or_default();
        if refusals.len() == MAX_REFUSALS_PER_JOB
            && let Some((oldest, _)) = refusals
                .iter()
                .enumerate()
                .min_by_key(|(_, refusal)| refusal.last_refused_at)
        {
            refusals.remove(oldest);
        }
        refusals.push(JobRefusal {
            worker_id: worker_id.to_owned(),
            refusal_reasons: reasons().map(str::to_owned).collect(),
            kept_for_worker_id: kept_for_worker_id.map(str::to_owned),
            score: Some(breakdown.total),
            first_refused_at: now,
            last_refused_at: now,
        });
    }

    pub(crate) fn note_cpu_full(&mut self, worker_id: &str, cpu_full: bool, now: NaiveDateTime) {
        match self.cpu_full_by_worker.get_mut(worker_id) {
            Some(period) if period.cpu_full => {
                period.last_refused_at = now;
                period.cpu_full = cpu_full;
            }
            _ if cpu_full => {
                self.cpu_full_by_worker.insert(
                    worker_id.to_owned(),
                    CpuFullRefusalPeriod {
                        first_refused_at: now,
                        last_refused_at: now,
                        cpu_full,
                    },
                );
            }
            _ => {}
        }
    }

    pub(crate) fn take_job_refusals(
        &mut self,
        job_id: &str,
        ready_at: NaiveDateTime,
        now: NaiveDateTime,
        can_build_job: impl Fn(&str) -> bool,
    ) -> Vec<JobRefusal> {
        let mut refusals = self.by_job.remove(job_id).unwrap_or_default();
        if now - ready_at >= MIN_READY_TIME_FOR_REFUSALS {
            refusals.extend(
                self.cpu_full_by_worker
                    .iter()
                    .filter(|(worker_id, period)| {
                        period.last_refused_at > ready_at && can_build_job(worker_id)
                    })
                    .map(|(worker_id, period)| JobRefusal {
                        worker_id: worker_id.clone(),
                        refusal_reasons: vec![CoreSaturationRule::NAME.to_owned()],
                        kept_for_worker_id: None,
                        score: None,
                        first_refused_at: period.first_refused_at.max(ready_at),
                        last_refused_at: period.last_refused_at,
                    }),
            );
        }
        refusals.sort_by_key(|refusal| refusal.first_refused_at);
        refusals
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
        refusals.record_refusal("job", worker_id, breakdown, None, at(secs), || Some(at(0)));
    }

    fn summary(refusals: &[JobRefusal]) -> Vec<(&str, &[String], i64, i64)> {
        refusals
            .iter()
            .map(|refusal| {
                (
                    refusal.worker_id.as_str(),
                    refusal.refusal_reasons.as_slice(),
                    refusal.first_refused_at.and_utc().timestamp(),
                    refusal.last_refused_at.and_utc().timestamp(),
                )
            })
            .collect()
    }

    #[test]
    fn a_repeated_reason_only_moves_the_last_time() {
        let mut refusals = JobRefusals::default();
        let (ram, cpu) = (vetoed_by(&["Ram"]), vetoed_by(&["Cpu"]));
        for (secs, breakdown) in [(2, &ram), (3, &ram), (4, &cpu), (5, &ram)] {
            refuse(&mut refusals, "w1", breakdown, secs);
        }
        refuse(&mut refusals, "w2", &ram, 6);

        let taken = refusals.take_job_refusals("job", at(0), at(9), |_| true);
        assert_eq!(
            summary(&taken),
            [
                ("w1", &["Ram".to_owned()][..], 2, 5),
                ("w1", &["Cpu".to_owned()][..], 4, 4),
                ("w2", &["Ram".to_owned()][..], 6, 6),
            ]
        );
        assert!(
            refusals
                .take_job_refusals("job", at(0), at(9), |_| true)
                .is_empty()
        );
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

        let taken = refusals.take_job_refusals("job", at(0), at(9), |_| true);
        assert_eq!(taken[0].refusal_reasons, ["Transfer"]);
        assert_eq!(taken[0].score, Some(-85.0));
    }

    #[test]
    fn a_job_keeps_the_latest_sixteen_reasons() {
        let mut refusals = JobRefusals::default();
        for worker in 0..20 {
            refuse(
                &mut refusals,
                &format!("w{worker}"),
                &vetoed_by(&["Ram"]),
                2 + worker,
            );
        }

        let taken = refusals.take_job_refusals("job", at(0), at(30), |_| true);
        assert_eq!(taken.len(), MAX_REFUSALS_PER_JOB);
        assert_eq!(taken[0].worker_id, "w4");
    }

    #[test]
    fn a_job_that_starts_at_once_has_no_refusals() {
        let mut refusals = JobRefusals::default();
        refusals.record_refusal("job", "w1", &vetoed_by(&["Ram"]), None, at(0), || {
            Some(at(0))
        });
        refusals.note_cpu_full("w1", true, at(0));

        assert!(
            refusals
                .take_job_refusals("job", at(0), at(0), |_| true)
                .is_empty()
        );
    }

    #[test]
    fn a_full_cpu_counts_for_the_jobs_that_waited_meanwhile() {
        let mut refusals = JobRefusals::default();
        for (secs, cpu_full) in [(2, true), (5, true), (8, false), (9, false)] {
            refusals.note_cpu_full("w1", cpu_full, at(secs));
        }
        let mut taken_by = |ready_at: i64, can_build: bool| {
            let taken = refusals.take_job_refusals("job", at(ready_at), at(20), |_| can_build);
            summary(&taken)
                .iter()
                .map(|(_, _, first, last)| (*first, *last))
                .collect::<Vec<_>>()
        };

        assert_eq!(taken_by(0, true), [(2, 8)]);
        assert_eq!(taken_by(4, true), [(4, 8)]);
        assert_eq!(taken_by(10, true), []);
        assert_eq!(taken_by(0, false), []);
    }
}
