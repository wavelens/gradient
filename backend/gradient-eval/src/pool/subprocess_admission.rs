/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::sync::futures::Notified;
use tokio::time::Instant;

use super::live_thunks::LiveThunks;
use super::lock;

const SINGLE_EVALUATOR_HOLD_SECONDS: u64 = 10;

#[derive(Debug, Default)]
pub(super) struct EvaluatorStartOrder {
    entries: Mutex<Vec<EvaluationEntry>>,
    evaluator_place_freed: Notify,
}

#[derive(Debug)]
struct EvaluationEntry {
    evaluation: Weak<LiveThunks>,
    waiting_calls: usize,
    active_evaluators: usize,
    last_used_at: Instant,
    first_call_end_time: Option<Instant>,
}

impl EvaluationEntry {
    fn is_for(&self, evaluation: &Arc<LiveThunks>) -> bool {
        std::ptr::eq(self.evaluation.as_ptr(), Arc::as_ptr(evaluation))
    }

    fn is_turn_open(&self) -> bool {
        self.first_call_end_time
            .is_some_and(|end| end.elapsed() < Duration::from_secs(SINGLE_EVALUATOR_HOLD_SECONDS))
    }

    fn evaluator_start_key(&self) -> (usize, Option<(bool, Instant)>) {
        let without_evaluator =
            (self.active_evaluators == 0).then(|| (!self.is_turn_open(), self.last_used_at));
        (self.active_evaluators, without_evaluator)
    }
}

impl EvaluatorStartOrder {
    pub(super) fn wait_for_start(
        self: &Arc<Self>,
        evaluation: &Arc<LiveThunks>,
    ) -> WaitForStartGuard {
        let mut entries = lock(&self.entries);
        entries.retain(|entry| entry.evaluation.strong_count() > 0);
        match entries.iter_mut().find(|entry| entry.is_for(evaluation)) {
            Some(entry) => entry.waiting_calls += 1,
            None => entries.push(EvaluationEntry {
                evaluation: Arc::downgrade(evaluation),
                waiting_calls: 1,
                active_evaluators: 0,
                last_used_at: Instant::now(),
                first_call_end_time: None,
            }),
        }
        WaitForStartGuard {
            order: Arc::clone(self),
            evaluation: Arc::clone(evaluation),
        }
    }

    pub(super) fn evaluator_place_freed(&self) -> Notified<'_> {
        self.evaluator_place_freed.notified()
    }

    pub(super) fn in_use_count(&self) -> usize {
        lock(&self.entries)
            .iter()
            .map(|entry| entry.active_evaluators)
            .sum()
    }

    pub(super) fn has_in_use_or_waiting(&self) -> bool {
        lock(&self.entries)
            .iter()
            .any(|entry| entry.active_evaluators + entry.waiting_calls > 0)
    }

    fn change_entry(
        &self,
        evaluation: &Arc<LiveThunks>,
        change: impl FnOnce(&mut EvaluationEntry),
    ) {
        if let Some(entry) = lock(&self.entries)
            .iter_mut()
            .find(|entry| entry.is_for(evaluation))
        {
            change(entry);
        }
    }
}

pub(super) struct WaitForStartGuard {
    order: Arc<EvaluatorStartOrder>,
    evaluation: Arc<LiveThunks>,
}

impl WaitForStartGuard {
    pub(super) fn try_start_evaluator(&self, allowed: usize) -> Option<EvaluatorInUseGuard> {
        let mut entries = lock(&self.order.entries);
        let in_use: usize = entries.iter().map(|entry| entry.active_evaluators).sum();
        let own = entries
            .iter()
            .position(|entry| entry.is_for(&self.evaluation))?;
        let own_key = entries[own].evaluator_start_key();
        let other_goes_first = entries
            .iter()
            .any(|other| other.waiting_calls > 0 && other.evaluator_start_key() < own_key);
        if in_use >= allowed || other_goes_first {
            return None;
        }

        let own = &mut entries[own];
        if own.active_evaluators == 0 && !own.is_turn_open() {
            own.first_call_end_time = None;
        }
        own.active_evaluators += 1;
        drop(entries);
        if in_use + 1 < allowed {
            self.order.evaluator_place_freed.notify_waiters();
        }
        Some(EvaluatorInUseGuard {
            order: Arc::clone(&self.order),
            evaluation: Arc::clone(&self.evaluation),
        })
    }
}

impl Drop for WaitForStartGuard {
    fn drop(&mut self) {
        self.order
            .change_entry(&self.evaluation, |entry| entry.waiting_calls -= 1);
    }
}

pub(super) struct EvaluatorInUseGuard {
    order: Arc<EvaluatorStartOrder>,
    evaluation: Arc<LiveThunks>,
}

impl Drop for EvaluatorInUseGuard {
    fn drop(&mut self) {
        self.order.change_entry(&self.evaluation, |entry| {
            let now = Instant::now();
            entry.active_evaluators -= 1;
            entry.last_used_at = now;
            entry.first_call_end_time.get_or_insert(now);
        });
        self.order.evaluator_place_freed.notify_waiters();
    }
}
