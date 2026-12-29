/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The assessment of the build phase for an evaluation can remain valid. The counters of the
//! evaluation, the connected pool, and one build that the evaluation found unfinished must all stay
//! unchanged. All other inputs, such as passthrough inversion and feature edges, reload after
//! [`AssessmentMemo::TTL`].

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use gradient_db::evaluations::counters::EvalCounters;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::*;

use crate::buildability::BuildWorkerCaps;

pub(crate) type Caps = [BuildWorkerCaps];

struct Entry {
    key: (EvalCounters, u64),
    at: Instant,
    unfinished_build_id: DerivationBuildId,
    target: EvaluationStatus,
    reason: Option<WaitingReason>,
}

#[derive(Default)]
pub(crate) struct AssessmentMemo {
    entries: HashMap<EvaluationId, Entry>,
}

impl AssessmentMemo {
    pub(crate) const TTL: Duration = Duration::from_secs(60);

    pub(crate) fn get(
        &self,
        evaluation: EvaluationId,
        counters: EvalCounters,
        caps: &Caps,
        now: Instant,
    ) -> Option<(EvaluationStatus, Option<WaitingReason>)> {
        let entry = self.entries.get(&evaluation)?;
        let fresh = now.saturating_duration_since(entry.at) < Self::TTL;
        (fresh && entry.key == (counters, caps_fingerprint(caps)))
            .then(|| (entry.target, entry.reason.clone()))
    }

    pub(crate) fn put(
        &mut self,
        evaluation: EvaluationId,
        counters: EvalCounters,
        caps: &Caps,
        now: Instant,
        unfinished_build_id: DerivationBuildId,
        (target, reason): (EvaluationStatus, Option<WaitingReason>),
    ) {
        self.entries.insert(
            evaluation,
            Entry {
                key: (counters, caps_fingerprint(caps)),
                at: now,
                unfinished_build_id,
                target,
                reason,
            },
        );
    }

    pub(crate) fn retain(&mut self, live: &HashSet<EvaluationId>) {
        self.entries.retain(|e, _| live.contains(e));
    }

    pub(crate) fn build_ids(&self) -> Vec<DerivationBuildId> {
        let ids: HashSet<_> = self
            .entries
            .values()
            .map(|entry| entry.unfinished_build_id)
            .collect();
        ids.into_iter().collect()
    }

    pub(crate) fn retain_unfinished_builds(&mut self, unfinished: &HashSet<DerivationBuildId>) {
        self.entries
            .retain(|_, entry| unfinished.contains(&entry.unfinished_build_id));
    }
}

pub(crate) fn caps_fingerprint(caps: &Caps) -> u64 {
    let mut workers: Vec<(Vec<&str>, Vec<&str>, bool, bool)> = caps
        .iter()
        .map(|w| {
            let mut archs: Vec<&str> = w.architectures.iter().map(String::as_str).collect();
            let mut feats: Vec<&str> = w.features.iter().map(String::as_str).collect();
            archs.sort_unstable();
            feats.sort_unstable();
            (archs, feats, w.network, w.build)
        })
        .collect();
    workers.sort_unstable();

    let mut hasher = DefaultHasher::new();
    workers.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps() -> Vec<BuildWorkerCaps> {
        vec![BuildWorkerCaps {
            architectures: vec!["x86_64-linux".to_owned()],
            features: Vec::new(),
            network: true,
            build: true,
        }]
    }

    #[test]
    fn a_hit_needs_the_same_counters_and_pool_within_the_ttl() {
        let mut memo = AssessmentMemo::default();
        let e = EvaluationId::now_v7();
        let c = EvalCounters {
            named: 3,
            active: 2,
            queued: 1,
            ..Default::default()
        };
        let t0 = Instant::now();
        let build = DerivationBuildId::now_v7();
        memo.put(e, c, &caps(), t0, build, (EvaluationStatus::Waiting, None));

        assert!(
            memo.get(e, c, &caps(), t0 + Duration::from_secs(5))
                .is_some()
        );
        assert!(
            memo.get(e, EvalCounters { queued: 2, ..c }, &caps(), t0)
                .is_none(),
            "a counter move re-assesses"
        );
        assert!(
            memo.get(e, c, &[], t0).is_none(),
            "a pool change re-assesses"
        );
        assert!(
            memo.get(e, c, &caps(), t0 + AssessmentMemo::TTL).is_none(),
            "a flip no counter sees is re-read within the ttl"
        );
    }

    #[test]
    fn the_fingerprint_ignores_worker_order() {
        let worker = |arch: &str, features: Vec<String>, network: bool| BuildWorkerCaps {
            architectures: vec![arch.to_owned()],
            features,
            network,
            build: true,
        };
        let a = vec![
            worker("a", vec!["kvm".to_owned()], true),
            worker("b", vec![], false),
        ];
        let b = vec![a[1].clone(), a[0].clone()];
        assert_eq!(caps_fingerprint(&a), caps_fingerprint(&b));
        assert_ne!(caps_fingerprint(&a), caps_fingerprint(&a[..1]));
    }

    #[test]
    fn retain_drops_finished_evaluations() {
        let mut memo = AssessmentMemo::default();
        let e = EvaluationId::now_v7();
        let now = Instant::now();
        memo.put(
            e,
            EvalCounters::default(),
            &[],
            now,
            DerivationBuildId::now_v7(),
            (EvaluationStatus::Building, None),
        );
        memo.retain(&HashSet::new());
        assert!(memo.get(e, EvalCounters::default(), &[], now).is_none());
    }

    #[test]
    fn a_finished_build_drops_only_the_assessments_that_name_it() {
        let mut memo = AssessmentMemo::default();
        let now = Instant::now();
        let [(ended, ended_build), (open, open_build)] =
            [(); 2].map(|()| (EvaluationId::now_v7(), DerivationBuildId::now_v7()));
        for (evaluation, build) in [(ended, ended_build), (open, open_build)] {
            memo.put(
                evaluation,
                EvalCounters::default(),
                &[],
                now,
                build,
                (EvaluationStatus::Waiting, None),
            );
        }

        memo.retain_unfinished_builds(&HashSet::from([open_build]));

        let known = |e| memo.get(e, EvalCounters::default(), &[], now).is_some();
        assert_eq!((known(ended), known(open)), (false, true));
        assert_eq!(memo.build_ids(), vec![open_build]);
    }
}
