/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::time::Instant;

use super::live_thunks::LiveThunks;
use super::lock;

const MEMORY_WAIT_PRIORITY_AGE: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
pub(super) struct EvaluatorStartOrder(Mutex<Vec<EvaluationEntry>>);

#[derive(Debug)]
struct EvaluationEntry {
    evaluation: Weak<LiveThunks>,
    waiting_calls: usize,
    last_start: Instant,
}

impl EvaluationEntry {
    fn is_for(&self, evaluation: &Arc<LiveThunks>) -> bool {
        std::ptr::eq(self.evaluation.as_ptr(), Arc::as_ptr(evaluation))
    }
}

impl EvaluatorStartOrder {
    pub(super) fn wait_for_start<'a>(
        &'a self,
        evaluation: &'a Arc<LiveThunks>,
    ) -> WaitForStartGuard<'a> {
        let mut entries = lock(&self.0);
        entries.retain(|entry| entry.evaluation.strong_count() > 0);
        match entries.iter_mut().find(|entry| entry.is_for(evaluation)) {
            Some(entry) => entry.waiting_calls += 1,
            None => entries.push(EvaluationEntry {
                evaluation: Arc::downgrade(evaluation),
                waiting_calls: 1,
                last_start: Instant::now(),
            }),
        }
        WaitForStartGuard {
            order: self,
            evaluation,
        }
    }
}

pub(super) struct WaitForStartGuard<'a> {
    order: &'a EvaluatorStartOrder,
    evaluation: &'a Arc<LiveThunks>,
}

impl WaitForStartGuard<'_> {
    pub(super) fn must_let_other_start(&self) -> bool {
        let entries = lock(&self.order.0);
        entries
            .iter()
            .find(|entry| entry.is_for(self.evaluation))
            .is_some_and(|own| {
                entries.iter().any(|other| {
                    other.waiting_calls > 0
                        && other.last_start < own.last_start
                        && other.last_start.elapsed() >= MEMORY_WAIT_PRIORITY_AGE
                })
            })
    }

    pub(super) fn mark_evaluator_started(&self) {
        self.change_own_entry(|entry| entry.last_start = Instant::now());
    }

    fn change_own_entry(&self, change: impl FnOnce(&mut EvaluationEntry)) {
        if let Some(entry) = lock(&self.order.0)
            .iter_mut()
            .find(|entry| entry.is_for(self.evaluation))
        {
            change(entry);
        }
    }
}

impl Drop for WaitForStartGuard<'_> {
    fn drop(&mut self) {
        self.change_own_entry(|entry| entry.waiting_calls -= 1);
    }
}
