/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fmt;
use std::sync::Mutex;

use gradient_wire::types::MAX_PHASE_PAYLOAD;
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

const MAX_PHASE_NAME_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseRefusal {
    Name,
    TooLarge(usize),
}

impl fmt::Display for PhaseRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PhaseRefusal::Name => write!(
                f,
                "phase name must be 1 to {MAX_PHASE_NAME_BYTES} printable characters"
            ),
            PhaseRefusal::TooLarge(bytes) => write!(
                f,
                "phase payload is {bytes} bytes, the limit is {MAX_PHASE_PAYLOAD}"
            ),
        }
    }
}

impl std::error::Error for PhaseRefusal {}

pub fn check_phase(name: &str, payload: &[u8]) -> Result<(), PhaseRefusal> {
    if name.is_empty() || name.len() > MAX_PHASE_NAME_BYTES || name.chars().any(char::is_control) {
        return Err(PhaseRefusal::Name);
    }
    if payload.len() > MAX_PHASE_PAYLOAD {
        return Err(PhaseRefusal::TooLarge(payload.len()));
    }
    Ok(())
}

pub fn phase_marker(name: &str) -> String {
    format!("::gradient-phase:: {name}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phase_payload_above_the_limit_is_refused_with_its_size() {
        assert!(check_phase("epoch-3", &vec![0; MAX_PHASE_PAYLOAD]).is_ok());
        let refused = check_phase("epoch-3", &vec![0; MAX_PHASE_PAYLOAD + 1]).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "phase payload is 65537 bytes, the limit is 65536"
        );
        assert!(matches!(check_phase("", b""), Err(PhaseRefusal::Name)));
        assert!(matches!(check_phase("a\nb", b""), Err(PhaseRefusal::Name)));
    }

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
