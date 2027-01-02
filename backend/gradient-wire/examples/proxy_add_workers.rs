/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Test client for the NixOS VM test nix/tests/gradient/proxy-workers

use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use async_trait::async_trait;
use gradient_secret::SecretString;
use gradient_wire::client::dial;
use gradient_wire::messages::{
    ClientMessage, GradientCapabilities, JobTotals, ServerMessage, VmKind, WorkerAnswer,
    WorkerListEntry,
};
use gradient_wire::session::handshake::as_peer;
use gradient_wire::traits::{CapabilitiesProvider, PeerIdentity};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const CONFIG_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const VM_KINDS_RESEND_INTERVAL: Duration = Duration::from_secs(10);
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

struct WorkerSignIn {
    worker_id: String,
    token: SecretString,
}

#[async_trait]
impl PeerIdentity for WorkerSignIn {
    fn peer_id(&self) -> String {
        self.worker_id.clone()
    }

    async fn tokens_for(&self, _peers: &[String]) -> Result<Vec<(String, SecretString)>> {
        Ok(vec![("*".into(), self.token.clone())])
    }
}

#[async_trait]
impl CapabilitiesProvider for WorkerSignIn {
    async fn capabilities(&self) -> GradientCapabilities {
        GradientCapabilities {
            federate: true,
            ..Default::default()
        }
    }
}

#[derive(Clone, PartialEq, Deserialize)]
struct ProxyConfig {
    vm_kinds: Vec<VmKind>,
    workers: Vec<JsonWorker>,
}

#[derive(Clone, PartialEq, Deserialize)]
struct JsonWorker {
    worker_id: String,
    display_name: String,
    wants_signin: bool,
}

impl From<JsonWorker> for WorkerListEntry {
    fn from(worker: JsonWorker) -> Self {
        Self {
            worker_id: worker.worker_id,
            display_name: worker.display_name,
            wants_signin: worker.wants_signin,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [url, worker_id, token_file, config_file] = arguments.as_slice() else {
        bail!("usage: proxy_add_workers <server URL> <worker ID> <token file> <JSON file>");
    };
    let sign_in = WorkerSignIn {
        worker_id: worker_id.clone(),
        token: std::fs::read_to_string(token_file)?.trim().into(),
    };

    let mut socket = dial(url).await?;
    let handshake = as_peer(&mut socket, &sign_in, &sign_in).await?;
    ensure!(
        handshake.negotiated.federate,
        "the server did not let this proxy add workers"
    );
    println!("{}", json!({ "signed_in_at_version": handshake.version }));

    let (mut reader, writer, _writer_task) = socket.split_peer(SEND_TIMEOUT);
    let mut config_check = tokio::time::interval(CONFIG_CHECK_INTERVAL);
    let mut vm_kinds_resend_interval = tokio::time::interval(VM_KINDS_RESEND_INTERVAL);
    let mut sent_config: Option<ProxyConfig> = None;
    loop {
        tokio::select! {
            message = reader.recv() => {
                write_server_message_json_lines(message.context("the server closed the session")?);
            }
            _ = config_check.tick() => {
                let config: ProxyConfig = serde_json::from_slice(&std::fs::read(config_file)?)?;
                if sent_config.as_ref() == Some(&config) {
                    continue;
                }
                let ProxyConfig { vm_kinds, workers } = config.clone();
                writer
                    .send_msg(&ClientMessage::SupportedVmKinds { kinds: vm_kinds })
                    .await?;
                let workers = workers.into_iter().map(Into::into).collect();
                writer
                    .send_msg(&ClientMessage::AddedWorkers { workers })
                    .await?;
                sent_config = Some(config);
            }
            _ = vm_kinds_resend_interval.tick() => {
                if let Some(config) = &sent_config {
                    let kinds = config.vm_kinds.clone();
                    writer.send_msg(&ClientMessage::SupportedVmKinds { kinds }).await?;
                }
            }
        }
    }
}

fn write_server_message_json_lines(message: ServerMessage) {
    match message {
        ServerMessage::WorkerDecision { answers } => {
            for (worker_id, answer) in answers {
                let line = match answer {
                    WorkerAnswer::Accepted { sign_in_token } => json!({
                        "accepted": worker_id,
                        "sign_in_token": sign_in_token.as_ref().map(|token| token.expose()),
                    }),
                    WorkerAnswer::Refused { reason } => {
                        json!({ "refused": worker_id, "reason": reason })
                    }
                };
                println!("{line}");
            }
        }
        ServerMessage::QueuedAndRunningWork {
            queued, running, ..
        } => println!(
            "{}",
            json!({ "queued": totals_by_name(queued), "running": totals_by_name(running) })
        ),
        other => println!("{}", json!({ "ignored": other.variant_name() })),
    }
}

fn totals_by_name(totals: Vec<(String, JobTotals)>) -> Map<String, Value> {
    totals
        .into_iter()
        .map(|(name, totals)| (name, json!(totals)))
        .collect()
}
