/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::os::fd::FromRawFd;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use futures::FutureExt;
use futures::future::OptionFuture;
use gradient_util::shutdown::Shutdown;
use gradient_wire::guest::{
    AGENT_VSOCK_PORT, AgentToWorker, GUEST_JOB_SECRETS_SINCE,
    GUEST_USAGE_WINDOW_MESSAGE_AGENT_TO_WORKER_SINCE, GuestConnection, GuestSender, RunJob,
    WorkerToAgent,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::task::AbortOnDropHandle;
use tokio_vsock::{VMADDR_CID_ANY, VsockAddr, VsockListener};

use crate::channels::AgentChannels;
use crate::exec_agent_location::ExecAgentLocation;
use crate::http::HttpState;
use crate::output::{OutputChunk, OutputReader, OutputReaders};
use crate::redaction::JobSecrets;
use crate::run::run;
use crate::setup::{JobSetupError, PreparedJob, prepare};
use crate::shell::ShellContext;
use crate::system_usage_sampler::sample_and_send_exec_metrics_windows_until_shutdown;
use crate::terminal::{ProgramTerminal, SERIAL_CONSOLE, resize_console};
use crate::vsock::accept_host_connection;

const ACCEPT_RETRY: Duration = Duration::from_millis(100);
const SETUP_TIMEOUT: Duration = Duration::from_secs(300);
const PROTOCOL_VERSION_AGREEMENT_TIMEOUT: Duration = Duration::from_secs(30);
const SYSTEMD_FIRST_FD: std::os::fd::RawFd = 3;

#[derive(Clone, Debug, Default)]
pub(crate) struct Progress {
    started: bool,
    pub(crate) outcome: Option<Outcome>,
}

#[derive(Clone, Debug)]
pub(crate) enum Outcome {
    Exited(i32),
    SetupFailed(JobSetupError),
    Lost,
}

struct Agent {
    http: Arc<HttpState>,
    readers: OutputReaders,
    job_claimed: AtomicBool,
    progress: watch::Sender<Progress>,
    shell: Mutex<Option<ShellContext>>,
    job_secrets: Mutex<Option<JobSecrets>>,
    next_resource_usage_window_sequence_number: Arc<AtomicU32>,
    tasks: Shutdown,
}

impl Agent {
    fn shell_context(&self) -> Option<ShellContext> {
        self.shell
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn keep_shell_context(&self, context: ShellContext) {
        *self
            .shell
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(context);
    }

    fn job_secrets_message(&self) -> Option<AgentToWorker> {
        let secrets = self
            .job_secrets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()?;
        Some(AgentToWorker::JobSecrets {
            secrets: secrets.secrets,
            token: secrets.token,
        })
    }

    fn keep_program_terminal(&self, terminal: ProgramTerminal) {
        if let Some(context) = self
            .shell
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_mut()
        {
            context.program = Some(terminal);
        }
    }
}

pub async fn listen(
    http: Arc<HttpState>,
    readers: OutputReaders,
    tasks: Shutdown,
    restarted: bool,
) -> Result<()> {
    let agent = Arc::new(Agent {
        http,
        readers,
        job_claimed: AtomicBool::new(restarted),
        progress: watch::Sender::new(initial_progress(restarted)),
        shell: Mutex::new(None),
        job_secrets: Mutex::new(None),
        next_resource_usage_window_sequence_number: Arc::new(AtomicU32::new(0)),
        tasks,
    });
    if ExecAgentLocation::current().is_on_host() {
        let listener = systemd_socket()?;
        tracing::info!("waiting for the worker on the socket from systemd");
        return accept_workers(agent, || async {
            listener
                .accept()
                .await
                .map(|(stream, _)| (stream, "systemd socket".to_owned()))
        })
        .await;
    }
    let listener = VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, AGENT_VSOCK_PORT))
        .context("listen on the agent vsock port")?;
    tracing::info!(port = AGENT_VSOCK_PORT, "waiting for the worker");
    accept_workers(agent, || async {
        accept_host_connection(&listener)
            .await
            .map(|stream| (stream, "host".to_owned()))
    })
    .await
}

#[expect(
    clippy::disallowed_methods,
    reason = "LISTEN_PID and LISTEN_FDS come from systemd"
)]
fn systemd_socket() -> Result<UnixListener> {
    let for_this_process = std::env::var("LISTEN_PID")
        .ok()
        .and_then(|pid| pid.parse::<u32>().ok())
        == Some(std::process::id());
    if !for_this_process || std::env::var("LISTEN_FDS").as_deref() != Ok("1") {
        anyhow::bail!("systemd did not pass exactly one socket to this process");
    }
    // SAFETY: systemd passes the listening socket as file descriptor 3 and nothing else owns it.
    let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(SYSTEMD_FIRST_FD) };
    listener.set_nonblocking(true)?;
    Ok(UnixListener::from_std(listener)?)
}

async fn accept_workers<S, Accept, Accepted>(agent: Arc<Agent>, mut accept: Accept) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    Accept: FnMut() -> Accepted,
    Accepted: Future<Output = std::io::Result<(S, String)>>,
{
    let mut current: Option<JoinHandle<()>> = None;
    loop {
        let (stream, peer) = match accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                tracing::warn!(error = %e, "cannot accept a worker connection");
                tokio::time::sleep(ACCEPT_RETRY).await;
                continue;
            }
        };
        tracing::info!(%peer, "worker connected");
        if let Some(previous) = current.take() {
            previous.abort();
        }
        let connection_agent = Arc::clone(&agent);
        current = Some(agent.tasks.spawn(async move {
            if let Err(e) = serve_connection(connection_agent, stream).await {
                tracing::warn!(error = %format!("{e:#}"), "worker connection ended");
            }
        }));
    }
}

fn initial_progress(restarted: bool) -> Progress {
    Progress {
        started: false,
        outcome: restarted.then_some(Outcome::Lost),
    }
}

async fn prepare_until_stopped(job: &RunJob, agent: &Agent) -> Result<PreparedJob, JobSetupError> {
    tokio::select! {
        prepared = prepare(job, &agent.tasks) => prepared,
        () = agent.http.program_stop.stopped() => Err(JobSetupError {
            message: "killed during setup".to_owned(),
            retryable: false,
        }),
        () = tokio::time::sleep(SETUP_TIMEOUT) => Err(JobSetupError {
            message: format!(
                "setup did not finish within {} s",
                SETUP_TIMEOUT.as_secs()
            ),
            retryable: true,
        }),
    }
}

async fn serve_connection<S>(agent: Arc<Agent>, stream: S) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut conn = tokio::time::timeout(
        PROTOCOL_VERSION_AGREEMENT_TIMEOUT,
        GuestConnection::agree(stream),
    )
    .await
    .context("agree on the protocol version")??;
    let sends_job_secrets = conn.version() >= GUEST_JOB_SECRETS_SINCE;
    conn.send(&AgentToWorker::Ready {
        agent_version: env!("CARGO_PKG_VERSION").to_owned(),
    })
    .await?;

    let version = conn.version();
    let (sender, mut receiver) = conn.split();
    let (outgoing, to_send) = mpsc::channel(16);
    let _writer = AbortOnDropHandle::new(agent.tasks.spawn(write_to_worker(sender, to_send)));
    let _linked = LinkedConnection {
        generation: agent.http.link.connect(outgoing.clone(), version),
        http: Arc::clone(&agent.http),
    };
    let mut channels = AgentChannels::new(outgoing.clone(), agent.tasks.clone());
    let mut _streamer = spawn_streamer(&agent, None, outgoing.clone(), version);
    while let Some(message) = receiver.recv::<WorkerToAgent>().await? {
        match message {
            WorkerToAgent::Attach { output_offset } => {
                if let Some(secrets) = agent.job_secrets_message().filter(|_| sends_job_secrets) {
                    outgoing.send(secrets).await?;
                }
                let reader = agent.readers.reader_from(output_offset);
                _streamer = spawn_streamer(&agent, Some(reader), outgoing.clone(), version);
            }
            WorkerToAgent::RunJob(job) => {
                if let Some(refused) = start_job(&agent, job) {
                    outgoing.send(refused).await?;
                }
            }
            WorkerToAgent::Kill => agent.http.program_stop.kill(),
            WorkerToAgent::StopAfterPhase => agent.http.program_stop.request_stop_after_phase(),
            WorkerToAgent::OpenChannel {
                channel_id,
                kind,
                max_unread_output_bytes,
            } => {
                let context = agent.shell_context();
                channels
                    .open(channel_id, kind, max_unread_output_bytes, context.as_ref())
                    .await;
            }
            WorkerToAgent::ChannelTotalOutputBytesRead { channel_id, total } => {
                channels.update_client_read_bytes(channel_id, total);
            }
            WorkerToAgent::ChannelData { channel_id, data } => {
                channels.data(channel_id, data).await;
            }
            WorkerToAgent::Resize {
                channel_id,
                cols,
                rows,
            } => channels.resize(channel_id, cols, rows),
            WorkerToAgent::ResizeConsole { cols, rows } => {
                if let Err(e) = resize_console(SERIAL_CONSOLE.as_ref(), cols, rows) {
                    tracing::debug!(error = %e, "cannot resize the serial console");
                }
            }
            WorkerToAgent::CloseChannel { channel_id } => channels.close(channel_id),
            WorkerToAgent::UploadSettled { upload_id, error } => {
                agent.http.uploads.settled(upload_id, error);
            }
        }
    }
    Ok(())
}

struct LinkedConnection {
    generation: u64,
    http: Arc<HttpState>,
}

impl Drop for LinkedConnection {
    fn drop(&mut self) {
        self.http.link.disconnect(self.generation);
        self.http.uploads.connection_lost(self.generation);
    }
}

async fn write_to_worker<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut sender: GuestSender<S>,
    mut to_send: mpsc::Receiver<AgentToWorker>,
) {
    while let Some(message) = to_send.recv().await {
        if let Err(e) = sender.send(&message).await {
            tracing::warn!(error = %format!("{e:#}"), "cannot send to the worker");
            return;
        }
    }
}

fn start_job(agent: &Arc<Agent>, job: Box<RunJob>) -> Option<AgentToWorker> {
    if agent.job_claimed.swap(true, Ordering::SeqCst) {
        return Some(AgentToWorker::SetupFailed {
            message: "this guest already ran a job".to_owned(),
            retryable: true,
        });
    }
    let secrets = JobSecrets::of(&job);
    agent.http.hold_redactor(secrets.redactor());
    *agent
        .job_secrets
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(secrets);
    agent
        .next_resource_usage_window_sequence_number
        .store(0, Ordering::SeqCst);

    let job_agent = Arc::clone(agent);
    agent.tasks.spawn(async move {
        let outcome = AssertUnwindSafe(prepare_and_run(&job, &job_agent))
            .catch_unwind()
            .await
            .unwrap_or(Outcome::Lost);
        tracing::info!(?outcome, "job ended");
        job_agent
            .progress
            .send_modify(|p| p.outcome = Some(outcome));
        job_agent.http.output.lock().await.close();
    });
    None
}

async fn prepare_and_run(job: &RunJob, agent: &Agent) -> Outcome {
    let prepared = match prepare_until_stopped(job, agent).await {
        Ok(prepared) => prepared,
        Err(error) => return Outcome::SetupFailed(error),
    };
    agent.keep_shell_context(ShellContext::of(
        &prepared.program,
        &job.groups,
        prepared.redactor.clone(),
        ExecAgentLocation::current().clone(),
    ));
    let (started, started_rx) = oneshot::channel();
    let mark_started = async {
        if let Ok(terminal) = started_rx.await {
            if let Some(terminal) = terminal {
                agent.keep_program_terminal(terminal);
            }
            agent.progress.send_modify(|p| p.started = true);
        }
    };
    let stop = agent.http.program_stop.token();
    let (code, ()) = tokio::join!(run(prepared, &agent.http, started, stop), mark_started);
    Outcome::Exited(code)
}

fn spawn_streamer(
    agent: &Agent,
    reader: Option<OutputReader>,
    outgoing: mpsc::Sender<AgentToWorker>,
    version: u16,
) -> AbortOnDropHandle<()> {
    let progress = agent.progress.subscribe();
    AbortOnDropHandle::new(agent.tasks.spawn(stream_to_worker(
        progress,
        reader,
        outgoing,
        agent.tasks.clone(),
        version >= GUEST_USAGE_WINDOW_MESSAGE_AGENT_TO_WORKER_SINCE,
        Arc::clone(&agent.next_resource_usage_window_sequence_number),
    )))
}

async fn stream_to_worker(
    mut progress: watch::Receiver<Progress>,
    mut reader: Option<OutputReader>,
    outgoing: mpsc::Sender<AgentToWorker>,
    tasks: Shutdown,
    sends_usage_windows: bool,
    next_resource_usage_window_sequence_number: Arc<AtomicU32>,
) {
    let mut sent_started = false;
    let mut output_done = reader.is_none();
    let mut resource_usage_sampler_task_handle = None;
    loop {
        let now = progress.borrow_and_update().clone();
        match now.outcome.clone() {
            Some(Outcome::SetupFailed(JobSetupError { message, retryable })) => {
                let _ = outgoing
                    .send(AgentToWorker::SetupFailed { message, retryable })
                    .await;
                return;
            }
            Some(Outcome::Lost) => {
                let _ = outgoing.send(AgentToWorker::JobLost).await;
                return;
            }
            Some(Outcome::Exited(_)) | None => {}
        }
        if reader.is_some() && now.started && !sent_started {
            sent_started = true;
            if outgoing.send(AgentToWorker::ProgramStarted).await.is_err() {
                return;
            }
            if sends_usage_windows {
                resource_usage_sampler_task_handle = Some(AbortOnDropHandle::new(tasks.spawn(
                    sample_and_send_exec_metrics_windows_until_shutdown(
                        progress.clone(),
                        outgoing.clone(),
                        Arc::clone(&next_resource_usage_window_sequence_number),
                    ),
                )));
            }
        }
        if let (Some(_), true, Some(Outcome::Exited(code))) = (&reader, output_done, &now.outcome) {
            OptionFuture::from(resource_usage_sampler_task_handle.take()).await;
            let _ = outgoing.send(AgentToWorker::Exited { code: *code }).await;
            return;
        }

        tokio::select! {
            chunk = next_chunk(reader.as_mut()), if !output_done => match chunk {
                Some(chunk) => {
                    if outgoing.send(chunk_message(chunk)).await.is_err() {
                        return;
                    }
                }
                None => output_done = true,
            },
            changed = progress.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

fn chunk_message(chunk: OutputChunk) -> AgentToWorker {
    match chunk {
        OutputChunk::Data(data) => AgentToWorker::Output { data },
        OutputChunk::Dropped(bytes) => AgentToWorker::OutputDropped { bytes },
    }
}

async fn next_chunk(reader: Option<&mut OutputReader>) -> Option<OutputChunk> {
    match reader {
        Some(reader) => reader.next().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;
    use std::time::Duration;

    use gradient_util::shutdown::Shutdown;
    use gradient_wire::guest::AgentToWorker;
    use tokio::sync::{mpsc, watch};
    use tokio_util::task::AbortOnDropHandle;

    use super::{Outcome, Progress, initial_progress, stream_to_worker};
    use crate::output::OutputLog;

    async fn collect_resource_usage_window_sequence_numbers(
        mut sent: mpsc::Receiver<AgentToWorker>,
    ) -> Vec<u32> {
        let mut sequence_numbers = Vec::new();
        while let Some(message) = sent.recv().await {
            if let AgentToWorker::ResourceUsageWindow(window) = message {
                sequence_numbers.push(window.sequence);
            }
        }
        sequence_numbers
    }

    #[tokio::test]
    async fn a_reattached_worker_continues_usage_window_sequence_numbers_instead_of_restarting_at_zero()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = OutputLog::create(&dir.path().join("output.log"), 1024)
            .await
            .expect("create");
        tokio::time::pause();
        let (progress, receiver) = watch::channel(Progress {
            started: true,
            outcome: None,
        });
        let next_resource_usage_window_sequence_number = Arc::new(AtomicU32::new(0));
        let tasks = Shutdown::new();

        let (outgoing, first_worker_connection_message_receiver) = mpsc::channel(16);
        let first_worker_connection_streamer_abort_on_drop_handle =
            AbortOnDropHandle::new(tasks.spawn(stream_to_worker(
                receiver.clone(),
                Some(log.readers().reader_from(0)),
                outgoing,
                tasks.clone(),
                true,
                Arc::clone(&next_resource_usage_window_sequence_number),
            )));
        tokio::time::sleep(Duration::from_millis(10_500)).await;
        drop(first_worker_connection_streamer_abort_on_drop_handle);

        let (outgoing, second_worker_receiver_after_reattach) = mpsc::channel(16);
        let streamer = tasks.spawn(stream_to_worker(
            receiver,
            Some(log.readers().reader_from(0)),
            outgoing,
            tasks.clone(),
            true,
            next_resource_usage_window_sequence_number,
        ));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        progress.send_modify(|p| p.outcome = Some(Outcome::Exited(0)));
        log.close();
        streamer.await.expect("streamer");

        assert_eq!(
            collect_resource_usage_window_sequence_numbers(
                first_worker_connection_message_receiver
            )
            .await,
            [0]
        );
        assert_eq!(
            collect_resource_usage_window_sequence_numbers(second_worker_receiver_after_reattach)
                .await,
            [1]
        );
    }

    async fn collect_worker_messages_until_program_exits(
        sends_usage_windows: bool,
    ) -> Vec<AgentToWorker> {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = OutputLog::create(&dir.path().join("output.log"), 1024)
            .await
            .expect("create");
        tokio::time::pause();
        let (progress, receiver) = watch::channel(Progress {
            started: true,
            outcome: None,
        });
        let (outgoing, mut sent) = mpsc::channel(16);

        let tasks = Shutdown::new();
        let streamer = tasks.spawn(stream_to_worker(
            receiver,
            Some(log.readers().reader_from(0)),
            outgoing,
            tasks.clone(),
            sends_usage_windows,
            Arc::new(AtomicU32::new(0)),
        ));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        progress.send_modify(|p| p.outcome = Some(Outcome::Exited(0)));
        log.close();
        streamer.await.expect("streamer");

        let mut messages = Vec::new();
        while let Some(message) = sent.recv().await {
            messages.push(message);
        }
        messages
    }

    #[tokio::test]
    async fn a_restarted_agent_reports_the_job_as_lost() {
        let (_progress, receiver) = watch::channel(initial_progress(true));
        let (outgoing, mut sent) = mpsc::channel(4);

        stream_to_worker(
            receiver,
            None,
            outgoing,
            Shutdown::new(),
            true,
            Arc::new(AtomicU32::new(0)),
        )
        .await;

        assert_eq!(sent.recv().await, Some(AgentToWorker::JobLost));
        assert_eq!(sent.recv().await, None);
    }

    #[tokio::test]
    async fn a_short_program_still_sends_its_partial_window() {
        let messages = collect_worker_messages_until_program_exits(true).await;

        assert!(
            matches!(
                messages.as_slice(),
                [
                    AgentToWorker::ProgramStarted,
                    AgentToWorker::ResourceUsageWindow(_),
                    AgentToWorker::Exited { code: 0 },
                ]
            ),
            "{messages:?}"
        );
    }

    #[tokio::test]
    async fn an_old_worker_gets_no_usage_windows() {
        let messages = collect_worker_messages_until_program_exits(false).await;

        assert_eq!(
            messages,
            [
                AgentToWorker::ProgramStarted,
                AgentToWorker::Exited { code: 0 },
            ]
        );
    }
}
