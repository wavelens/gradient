/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gradient_types::ids::EvaluationId;
use gradient_util::sync::Mutex;
use tokio::sync::Notify;

use crate::jobs::parse_eval_job_key;

type WakeupsByJob = Arc<Mutex<HashMap<String, Arc<Notify>>>>;

#[derive(Clone)]
pub struct WaitingRequestsByJob {
    wakeups: WakeupsByJob,
    pub max_recheck_wait: Duration,
}

pub struct WaitingRequest {
    wakeups: WakeupsByJob,
    job_id: String,
    pub wakeup: Arc<Notify>,
}

impl Default for WaitingRequestsByJob {
    fn default() -> Self {
        Self {
            wakeups: Arc::default(),
            max_recheck_wait: Duration::from_secs(1),
        }
    }
}

impl WaitingRequestsByJob {
    pub fn insert(&self, job_id: &str) -> WaitingRequest {
        let wakeup = Arc::new(Notify::new());
        let replaced = self
            .wakeups
            .lock()
            .insert(job_id.to_owned(), Arc::clone(&wakeup));
        if let Some(older) = replaced {
            older.notify_one();
        }

        WaitingRequest {
            wakeups: Arc::clone(&self.wakeups),
            job_id: job_id.to_owned(),
            wakeup,
        }
    }

    pub fn wake_for_evaluation(&self, evaluation: EvaluationId) {
        for (job_id, wakeup) in self.wakeups.lock().iter() {
            if parse_eval_job_key(job_id).is_some_and(|(of, _)| of == evaluation) {
                wakeup.notify_one();
            }
        }
    }
}

impl WaitingRequest {
    pub fn was_replaced(&self) -> bool {
        !self.is_latest(&self.wakeups.lock())
    }

    fn is_latest(&self, wakeups: &HashMap<String, Arc<Notify>>) -> bool {
        wakeups
            .get(&self.job_id)
            .is_some_and(|latest| Arc::ptr_eq(latest, &self.wakeup))
    }
}

impl Drop for WaitingRequest {
    fn drop(&mut self) {
        let mut wakeups = self.wakeups.lock();
        if self.is_latest(&wakeups) {
            wakeups.remove(&self.job_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::eval_job_key;

    #[tokio::test]
    async fn a_change_wakes_only_the_requests_of_its_evaluation() {
        let requests = WaitingRequestsByJob::default();
        let (changed, other) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let woken = [0, 1].map(|index| requests.insert(&eval_job_key(changed, index)));
        let asleep = requests.insert(&eval_job_key(other, 0));

        requests.wake_for_evaluation(changed);

        for request in &woken {
            request.wakeup.notified().await;
        }
        let wait = asleep.wakeup.notified();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), wait)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn the_latest_request_stays_after_the_end_of_the_replaced_request() {
        let requests = WaitingRequestsByJob::default();
        let job = eval_job_key(EvaluationId::now_v7(), 1);
        let first = requests.insert(&job);
        let second = requests.insert(&job);

        first.wakeup.notified().await;
        assert!(first.was_replaced());
        drop(first);
        assert!(!second.was_replaced());
        drop(second);
        assert!(requests.wakeups.lock().is_empty());
    }
}
