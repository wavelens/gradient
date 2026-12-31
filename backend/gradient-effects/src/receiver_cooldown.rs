/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gradient_db::deliveries::pending::Outcome;
use gradient_util::sync::Mutex;
use uuid::Uuid;

const MAX_CONSECUTIVE_FAILURES: u32 = 5;
const RETRY_INTERVAL: Duration = Duration::from_secs(300);

struct CooldownState {
    consecutive_failures: u32,
    next_attempt: Instant,
    last_error: String,
}

#[derive(Default)]
pub struct ReceiverCooldown(Mutex<HashMap<Uuid, CooldownState>>);

impl ReceiverCooldown {
    pub fn wait_before_delivery(&self, receiver: Uuid, now: Instant) -> Option<Outcome> {
        let mut receivers = self.0.lock();
        let state = receivers
            .get_mut(&receiver)
            .filter(|state| state.consecutive_failures >= MAX_CONSECUTIVE_FAILURES)?;
        let wait = state.next_attempt.saturating_duration_since(now);
        if wait.is_zero() {
            state.next_attempt = now + RETRY_INTERVAL;
            return None;
        }
        Some(Outcome::RetryAfterDelay(state.last_error.clone(), wait))
    }

    pub fn record_delivery_outcome(&self, receiver: Uuid, outcome: &Outcome, now: Instant) {
        let mut receivers = self.0.lock();
        match outcome {
            Outcome::Retry(error) | Outcome::RetryAfterDelay(error, _) => {
                let failures = receivers
                    .get(&receiver)
                    .map_or(0, |state| state.consecutive_failures);
                receivers.insert(
                    receiver,
                    CooldownState {
                        consecutive_failures: failures.saturating_add(1),
                        next_attempt: now + RETRY_INTERVAL,
                        last_error: error.clone(),
                    },
                );
            }
            Outcome::Delivered | Outcome::PermanentFailure(_) => {
                receivers.remove(&receiver);
            }
            Outcome::Waiting(_) | Outcome::WaitingForLockReader => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failing_receiver_gets_one_try_every_five_minutes_until_one_succeeds() {
        let cooldown = ReceiverCooldown::default();
        let (failing, healthy) = (Uuid::now_v7(), Uuid::now_v7());
        let start = Instant::now();
        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            assert_eq!(cooldown.wait_before_delivery(failing, start), None);
            cooldown.record_delivery_outcome(failing, &Outcome::Retry("502".into()), start);
        }

        assert_eq!(
            cooldown.wait_before_delivery(failing, start + Duration::from_secs(60)),
            Some(Outcome::RetryAfterDelay(
                "502".into(),
                Duration::from_secs(240)
            ))
        );
        assert_eq!(cooldown.wait_before_delivery(healthy, start), None);

        let later = start + RETRY_INTERVAL;
        assert_eq!(cooldown.wait_before_delivery(failing, later), None);
        assert!(
            cooldown.wait_before_delivery(failing, later).is_some(),
            "only one delivery tries the receiver again"
        );
        cooldown.record_delivery_outcome(failing, &Outcome::Delivered, later);
        assert_eq!(cooldown.wait_before_delivery(failing, later), None);
    }
}
