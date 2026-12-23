/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::task::Poll;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures::stream::poll_fn;
use futures::{Stream, StreamExt};
use gradient_vm::ReadyAgent;
use gradient_wire::guest::{AgentToWorker, GuestReceiver, GuestSender, RunJob, WorkerToAgent};
use tokio::net::UnixStream;
use tokio::sync::mpsc::error::SendTimeoutError;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::task::{JoinError, JoinSet};

pub const MESSAGE_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
const QUEUED_MESSAGES: usize = 64;

pub struct AgentClient {
    received: GuestReceiver<UnixStream>,
    queue: Sender<WorkerToAgent>,
    writer: JoinSet<Result<()>>,
    version: u16,
    agent_version: String,
}

impl From<ReadyAgent> for AgentClient {
    fn from(ready: ReadyAgent) -> Self {
        let version = ready.conn.version();
        let (sender, received) = ready.conn.split();
        let (queue, queued) = mpsc::channel(QUEUED_MESSAGES);
        let mut writer = JoinSet::new();
        writer.spawn(write_queued(sender, queued));
        Self {
            received,
            queue,
            writer,
            version,
            agent_version: ready.agent_version,
        }
    }
}

async fn write_queued(
    mut sender: GuestSender<UnixStream>,
    mut queued: Receiver<WorkerToAgent>,
) -> Result<()> {
    while let Some(message) = queued.recv().await {
        sender.send(&message).await?;
    }
    Ok(())
}

impl AgentClient {
    pub fn agent_version(&self) -> &str {
        &self.agent_version
    }

    pub fn version(&self) -> u16 {
        self.version
    }

    pub async fn attach(&mut self, output_offset: u64) -> Result<()> {
        self.send(WorkerToAgent::Attach { output_offset }).await
    }

    pub async fn run(&mut self, job: RunJob) -> Result<()> {
        self.send(WorkerToAgent::RunJob(Box::new(job))).await
    }

    pub async fn kill(&mut self) -> Result<()> {
        self.send(WorkerToAgent::Kill).await
    }

    pub async fn send(&mut self, message: WorkerToAgent) -> Result<()> {
        match self
            .queue
            .send_timeout(message, MESSAGE_ACCEPT_TIMEOUT)
            .await
        {
            Ok(()) => Ok(()),
            Err(SendTimeoutError::Timeout(_)) => {
                self.writer.abort_all();
                bail!(
                    "the guest agent accepted no message for {} s",
                    MESSAGE_ACCEPT_TIMEOUT.as_secs()
                )
            }
            Err(SendTimeoutError::Closed(_)) => bail!("lost the guest agent"),
        }
    }

    pub fn messages(&mut self) -> impl Stream<Item = Result<AgentToWorker>> + Unpin + '_ {
        let Self {
            received, writer, ..
        } = self;
        let mut incoming = received.incoming();
        poll_fn(move |cx| match incoming.poll_next_unpin(cx) {
            Poll::Pending => writer
                .poll_join_next(cx)
                .map(|ended| Some(Err(write_error(ended)))),
            message => message,
        })
    }
}

impl Drop for AgentClient {
    fn drop(&mut self) {
        self.writer.detach_all();
    }
}

fn write_error(ended: Option<Result<Result<()>, JoinError>>) -> anyhow::Error {
    match ended {
        Some(Ok(Err(e))) => e,
        _ => anyhow!("lost the guest agent"),
    }
}

#[cfg(test)]
mod tests {
    use gradient_wire::guest::GuestConnection;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_agent_that_stops_reading_counts_as_lost() {
        let (worker_end, agent_end) = UnixStream::pair().unwrap();
        let (worker, agent) = tokio::join!(
            GuestConnection::agree(worker_end),
            GuestConnection::agree(agent_end)
        );
        let _agent = agent.unwrap();
        let mut client = AgentClient::from(ReadyAgent {
            conn: worker.unwrap(),
            agent_version: "test".into(),
        });

        let refused = loop {
            let data = WorkerToAgent::ChannelData {
                channel_id: 1,
                data: vec![0; 256 * 1024],
            };
            if let Err(e) = client.send(data).await {
                break e;
            }
        };

        assert_eq!(
            refused.to_string(),
            "the guest agent accepted no message for 10 s"
        );
        let next = client.messages().next().await.expect("an error");
        assert!(next.is_err(), "{next:?}");
    }
}
