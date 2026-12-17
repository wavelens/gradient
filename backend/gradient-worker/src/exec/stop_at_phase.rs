/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_wire::guest::{GUEST_STOP_AFTER_PHASE_SINCE, WorkerToAgent};
use tokio::sync::watch;

use super::agent_client::AgentClient;

pub struct StopAtPhaseRequest {
    updates: watch::Receiver<bool>,
    forwarded: bool,
}

impl StopAtPhaseRequest {
    pub fn new(updates: watch::Receiver<bool>) -> Self {
        Self {
            updates,
            forwarded: false,
        }
    }

    #[cfg(test)]
    pub fn never() -> Self {
        Self::new(watch::channel(false).1)
    }

    pub async fn arrived(&mut self) {
        if self.forwarded || self.updates.wait_for(|stop| *stop).await.is_err() {
            return std::future::pending().await;
        }
        self.forwarded = true;
    }

    pub fn requested(&self) -> bool {
        *self.updates.borrow()
    }

    pub async fn forward(agent: &mut AgentClient) -> Result<()> {
        match agent.version() >= GUEST_STOP_AFTER_PHASE_SINCE {
            true => agent.send(&WorkerToAgent::StopAfterPhase).await,
            false => agent.kill().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn a_request_arrives_once() {
        let (switch, updates) = watch::channel(false);
        let mut request = StopAtPhaseRequest::new(updates);
        switch.send_replace(true);
        request.arrived().await;
        let again = tokio::time::timeout(Duration::from_millis(50), request.arrived()).await;
        assert!(again.is_err());
    }
}
