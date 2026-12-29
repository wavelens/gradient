/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use gradient_util::sync::Mutex;
use gradient_wire::messages::TRANSFER_TIMEOUT;
use gradient_wire::types::EvalShardOutcome;
use gradient_worker_client::connection::Unresponsive;
use tokio::sync::oneshot;

#[derive(Clone, Debug, Default)]
pub struct EvalShardReplies(Arc<Mutex<HashMap<String, oneshot::Sender<EvalShardOutcome>>>>);

impl EvalShardReplies {
    pub fn register(&self, job_id: &str) -> oneshot::Receiver<EvalShardOutcome> {
        let (reply, replied) = oneshot::channel();
        self.0.lock().insert(job_id.to_owned(), reply);
        replied
    }

    pub fn deliver(&self, job_id: &str, outcome: EvalShardOutcome) -> bool {
        match self.0.lock().remove(job_id) {
            Some(reply) => reply.send(outcome).is_ok(),
            None => false,
        }
    }

    pub fn forget_job(&self, job_id: &str) {
        self.0.lock().remove(job_id);
    }

    pub async fn wait(
        &self,
        job_id: &str,
        replied: oneshot::Receiver<EvalShardOutcome>,
    ) -> Result<EvalShardOutcome> {
        match tokio::time::timeout(TRANSFER_TIMEOUT, replied).await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(_)) => Err(anyhow::Error::new(Unresponsive).context(format!(
                "eval shard reply waiter dropped (job_id={job_id}) - connection closed?"
            ))),
            Err(_) => {
                self.forget_job(job_id);
                Err(anyhow::Error::new(Unresponsive)
                    .context(format!("eval shard reply for job_id={job_id} timed out")))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::failure::classify_job_failure;
    use gradient_wire::messages::BuildFailureKind;

    #[tokio::test(start_paused = true)]
    async fn missing_shard_reply_is_a_transient_failure() {
        for connection_closed in [true, false] {
            let replies = EvalShardReplies::default();
            let replied = replies.register("eval:1");
            if connection_closed {
                replies.forget_job("eval:1");
            }

            let error = replies.wait("eval:1", replied).await.unwrap_err();
            assert_eq!(
                classify_job_failure(&error),
                Some((BuildFailureKind::Transient, Vec::new())),
                "connection closed: {connection_closed}"
            );
        }
    }
}
