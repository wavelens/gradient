/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Mutex;

use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub struct ProgramStopState {
    kill: CancellationToken,
    phase: Mutex<PhaseStop>,
}

#[derive(Default)]
struct PhaseStop {
    finish_on_abort: bool,
    stop_requested: bool,
}

impl ProgramStopState {
    pub fn kill(&self) {
        self.kill.cancel();
    }

    pub fn token(&self) -> CancellationToken {
        self.kill.clone()
    }

    pub async fn stopped(&self) {
        self.kill.cancelled().await;
    }

    pub fn request_stop_after_phase(&self) {
        let mut phase = self.lock();
        phase.stop_requested = true;
        if !phase.finish_on_abort {
            self.kill.cancel();
        }
    }

    pub fn record_program_phase(&self, finish_on_abort: bool) -> bool {
        let mut phase = self.lock();
        if phase.stop_requested {
            self.kill.cancel();
            return false;
        }
        phase.finish_on_abort = finish_on_abort;
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PhaseStop> {
        self.phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub fn phase_marker(name: &str) -> String {
    format!("::gradient-phase:: {name}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_after_a_plain_phase_kills_at_once() {
        let stop = ProgramStopState::default();
        assert!(stop.record_program_phase(false));
        stop.request_stop_after_phase();
        assert!(stop.token().is_cancelled());
    }

    #[test]
    fn a_stop_during_a_finishing_phase_waits_for_the_next_phase() {
        let stop = ProgramStopState::default();
        assert!(stop.record_program_phase(true));
        stop.request_stop_after_phase();
        assert!(!stop.token().is_cancelled());
        assert!(!stop.record_program_phase(true));
        assert!(stop.token().is_cancelled());
    }

    #[test]
    fn a_stop_before_any_phase_kills_at_once() {
        let stop = ProgramStopState::default();
        stop.request_stop_after_phase();
        assert!(stop.token().is_cancelled());
    }
}
