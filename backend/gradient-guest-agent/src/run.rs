/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;
use std::os::fd::OwnedFd;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use gradient_redact::{SecretRedactor, StreamRedactor};
use gradient_wire::guest::RunJob;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::context::{UnknownPlaceholder, resolve_placeholders};
use crate::exec_agent_location::ExecAgentLocation;
use crate::http::{AGENT_HTTP_SOCKET_ENV_VAR, AGENT_HTTP_SOCKET_PATH, HttpState};
use crate::output::OutputLog;
use crate::setup::{PROGRAM_USER, PreparedJob};
use crate::terminal::{
    DEFAULT_COLS, DEFAULT_ROWS, ProgramTerminal, PtyMaster, TERMINAL_TYPE, spawn_on_slave,
};
use crate::tree_patch::upload_tree_patch;

pub const WORK_DIR: &str = "/work";
pub const SYSTEM_PATH: &str = "/run/current-system/sw/bin";
const PRE_SCRIPT: &str = "/etc/gradient/pre-script";
const POST_SCRIPT: &str = "/etc/gradient/post-script";
const KILL_GRACE: Duration = Duration::from_secs(10);
const PIPE_DRAIN: Duration = Duration::from_secs(2);
const POST_SCRIPT_TIMEOUT: Duration = Duration::from_secs(300);
const SPAWN_FAILED: i32 = 127;
const KILLED: i32 = 128 + Signal::SIGTERM as i32;

pub fn program_command(
    job: &RunJob,
    env: &BTreeMap<String, String>,
    location: &ExecAgentLocation,
) -> Result<Command, UnknownPlaceholder> {
    let resolve = |text: &str| resolve_placeholders(text, &job.context, &job.secrets);
    let args = job
        .args
        .iter()
        .map(|arg| resolve(arg))
        .collect::<Result<Vec<_>, _>>()?;
    let app_env = job
        .env
        .iter()
        .map(|(name, value)| Ok((name.clone(), resolve(value)?)))
        .collect::<Result<BTreeMap<_, _>, UnknownPlaceholder>>()?;

    let mut command = as_program_user(&job.program, &job.groups, job.program_pty, location);
    command
        .args(args)
        .current_dir(Path::new(WORK_DIR).join(&job.flake_dir))
        .env_clear()
        .env("PATH", location.program_path())
        .env("HOME", format!("/home/{PROGRAM_USER}"))
        .envs(app_env)
        .envs(env);
    if location.is_on_host() {
        command.env(AGENT_HTTP_SOCKET_ENV_VAR, AGENT_HTTP_SOCKET_PATH);
    }
    if job.program_pty {
        command.env("TERM", TERMINAL_TYPE);
    }
    Ok(command)
}

pub fn as_program_user(
    program: &str,
    groups: &[String],
    terminal: bool,
    location: &ExecAgentLocation,
) -> Command {
    if location.is_on_host() {
        return in_own_session(program, terminal);
    }
    let mut command = in_own_session("setpriv", terminal);
    command
        .arg(format!("--reuid={PROGRAM_USER}"))
        .arg(format!("--regid={PROGRAM_USER}"))
        .arg(group_argument(groups))
        .arg("--")
        .arg(program);
    command
}

fn in_own_session(program: &str, terminal: bool) -> Command {
    if !terminal {
        return Command::new(program);
    }
    let mut session = Command::new("setsid");
    session.args(["--ctty", program]);
    session
}

fn group_argument(groups: &[String]) -> String {
    if groups.is_empty() {
        "--clear-groups".to_owned()
    } else {
        format!("--groups={}", groups.join(","))
    }
}

pub async fn run(
    prepared: PreparedJob,
    http: &HttpState,
    started: oneshot::Sender<Option<ProgramTerminal>>,
    kill: CancellationToken,
) -> i32 {
    let PreparedJob {
        program,
        env,
        terminal,
        wait_for_terminal,
        redactor,
        start_commit,
    } = prepared;
    let output = &http.output;
    let code = match run_script(PRE_SCRIPT, &env, output, &redactor, kill.cancelled()).await {
        0 if kill.is_cancelled() => {
            note(output, "killed before the program started").await;
            KILLED
        }
        0 if terminal => {
            run_program_on_terminal(
                program,
                wait_for_terminal,
                output,
                &redactor,
                started,
                &kill,
            )
            .await
        }
        0 => run_program(program, output, &redactor, started, &kill).await,
        code => {
            note(output, &format!("pre-script exited with code {code}")).await;
            code
        }
    };

    let deadline = tokio::time::sleep(POST_SCRIPT_TIMEOUT);
    let post = run_script(POST_SCRIPT, &env, output, &redactor, deadline).await;
    if post != 0 {
        note(output, &format!("post-script exited with code {post}")).await;
    }
    upload_tree_patch(Path::new(WORK_DIR), &start_commit, &redactor, http).await;
    code
}

async fn run_program(
    mut program: Command,
    output: &Mutex<OutputLog>,
    redactor: &SecretRedactor,
    started: oneshot::Sender<Option<ProgramTerminal>>,
    kill: &CancellationToken,
) -> i32 {
    match spawn_piped(&mut program) {
        Ok(child) => {
            let _ = started.send(None);
            exit_code(stream_until_exit(child, output, redactor, kill.cancelled()).await)
        }
        Err(e) => {
            note(output, &format!("cannot start the program: {e}")).await;
            SPAWN_FAILED
        }
    }
}

async fn run_program_on_terminal(
    program: Command,
    wait_for_terminal: bool,
    output: &Mutex<OutputLog>,
    redactor: &SecretRedactor,
    started: oneshot::Sender<Option<ProgramTerminal>>,
    kill: &CancellationToken,
) -> i32 {
    let (master, slave) = match open_program_pty() {
        Ok(opened) => opened,
        Err(e) => {
            note(output, &format!("cannot start the program: {e}")).await;
            return SPAWN_FAILED;
        }
    };
    let (exit, exit_watch) = watch::channel(None);
    let terminal = ProgramTerminal::new(master, output.lock().await.readers(), exit_watch);
    let _ = started.send(Some(terminal.clone()));
    if wait_for_terminal {
        tokio::select! {
            () = terminal.wait_until_attached() => {}
            () = kill.cancelled() => {
                note(output, "Forced termination before the terminal connected.").await;
                exit.send_replace(Some(KILLED));
                return KILLED;
            }
        }
    }

    let spawned = terminal
        .master()
        .stream()
        .and_then(|stream| Ok((spawn_on_slave(program, slave)?, stream)));
    let (child, terminal_output) = match spawned {
        Ok(spawned) => spawned,
        Err(e) => {
            note(output, &format!("cannot start the program: {e}")).await;
            exit.send_replace(Some(SPAWN_FAILED));
            return SPAWN_FAILED;
        }
    };
    let status = stream_streams_until_exit(
        child,
        Some(terminal_output),
        None::<File>,
        output,
        redactor,
        kill.cancelled(),
    )
    .await;
    let code = exit_code(status);
    exit.send_replace(Some(code));
    code
}

fn open_program_pty() -> std::io::Result<(Arc<PtyMaster>, OwnedFd)> {
    let (master, slave) = PtyMaster::open()?;
    master.resize(DEFAULT_COLS, DEFAULT_ROWS)?;
    Ok((master, slave))
}

async fn run_script(
    path: &str,
    env: &BTreeMap<String, String>,
    output: &Mutex<OutputLog>,
    redactor: &SecretRedactor,
    stop: impl Future<Output = ()>,
) -> i32 {
    if !Path::new(path).exists() {
        return 0;
    }

    let mut command = Command::new(path);
    command
        .current_dir(WORK_DIR)
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .env("HOME", "/root")
        .envs(env);
    match spawn_piped(&mut command) {
        Ok(child) => exit_code(stream_until_exit(child, output, redactor, stop).await),
        Err(e) => {
            note(output, &format!("cannot start {path}: {e}")).await;
            SPAWN_FAILED
        }
    }
}

fn spawn_piped(command: &mut Command) -> std::io::Result<Child> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
}

async fn stream_until_exit(
    mut child: Child,
    output: &Mutex<OutputLog>,
    redactor: &SecretRedactor,
    stop: impl Future<Output = ()>,
) -> std::io::Result<ExitStatus> {
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    stream_streams_until_exit(child, stdout, stderr, output, redactor, stop).await
}

async fn stream_streams_until_exit(
    mut child: Child,
    stdout: Option<impl AsyncRead + Unpin>,
    stderr: Option<impl AsyncRead + Unpin>,
    output: &Mutex<OutputLog>,
    redactor: &SecretRedactor,
    stop: impl Future<Output = ()>,
) -> std::io::Result<ExitStatus> {
    let group = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .map(Pid::from_raw);
    let pump = pump(
        stdout.map(|source| (source, redactor.stream())),
        stderr.map(|source| (source, redactor.stream())),
        output,
    );
    let exit = wait_or_stop(&mut child, group, stop);
    tokio::pin!(pump, exit);

    tokio::select! {
        () = &mut pump => exit.await,
        status = &mut exit => {
            if tokio::time::timeout(PIPE_DRAIN, &mut pump).await.is_err() {
                signal_group(group, Signal::SIGKILL);
            }
            status
        }
    }
}

async fn wait_or_stop(
    child: &mut Child,
    group: Option<Pid>,
    stop: impl Future<Output = ()>,
) -> std::io::Result<ExitStatus> {
    tokio::select! {
        status = child.wait() => return status,
        () = stop => signal_group(group, Signal::SIGTERM),
    }
    tokio::select! {
        status = child.wait() => status,
        () = tokio::time::sleep(KILL_GRACE) => {
            signal_group(group, Signal::SIGKILL);
            child.wait().await
        }
    }
}

type MaskedSource<P> = (P, StreamRedactor);

async fn pump(
    stdout: Option<MaskedSource<impl AsyncRead + Unpin>>,
    stderr: Option<MaskedSource<impl AsyncRead + Unpin>>,
    output: &Mutex<OutputLog>,
) {
    let (mut stdout, mut stderr) = (stdout, stderr);
    let mut out_buf = vec![0u8; 8192];
    let mut err_buf = vec![0u8; 8192];
    while stdout.is_some() || stderr.is_some() {
        tokio::select! {
            read = read_some(stdout.as_mut(), &mut out_buf) => keep(read, &out_buf, &mut stdout, output).await,
            read = read_some(stderr.as_mut(), &mut err_buf) => keep(read, &err_buf, &mut stderr, output).await,
        }
    }
}

async fn keep<P>(
    read: Option<usize>,
    buf: &[u8],
    source: &mut Option<MaskedSource<P>>,
    output: &Mutex<OutputLog>,
) {
    let Some((_, redactor)) = source.as_mut() else {
        return;
    };
    let masked = match read {
        Some(n) => redactor.push(&buf[..n]),
        None => {
            let rest = redactor.finish();
            *source = None;
            rest
        }
    };
    if !masked.is_empty()
        && let Err(e) = output.lock().await.append(&masked).await
    {
        tracing::warn!(error = %e, "cannot keep program output");
    }
}

async fn read_some<P: AsyncRead + Unpin>(
    source: Option<&mut MaskedSource<P>>,
    buf: &mut [u8],
) -> Option<usize> {
    match source {
        Some((pipe, _)) => match pipe.read(buf).await {
            Ok(0) | Err(_) => None,
            Ok(n) => Some(n),
        },
        None => std::future::pending().await,
    }
}

pub fn signal_group(group: Option<Pid>, signal: Signal) {
    if let Some(group) = group {
        let _ = killpg(group, signal);
    }
}

pub fn exit_code(status: std::io::Result<ExitStatus>) -> i32 {
    match status {
        Ok(status) => status
            .code()
            .or_else(|| status.signal().map(|n| 128 + n))
            .unwrap_or(SPAWN_FAILED),
        Err(_) => SPAWN_FAILED,
    }
}

pub async fn note(output: &Mutex<OutputLog>, line: &str) {
    if let Err(e) = output
        .lock()
        .await
        .append(format!("{line}\n").as_bytes())
        .await
    {
        tracing::warn!(error = %e, "cannot keep program output");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;

    use std::time::Duration;

    use gradient_redact::SecretRedactor;
    use gradient_wire::guest::{ContextLayers, RunJob};
    use tokio::io::AsyncWriteExt;
    use tokio::process::{Child, Command};
    use tokio::sync::{Mutex, oneshot};
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;

    use crate::exec_agent_location::ExecAgentLocation;
    use crate::http::{AGENT_HTTP_SOCKET_ENV_VAR, AGENT_HTTP_SOCKET_PATH};

    use super::{
        HttpState, KILLED, OutputLog, PreparedJob, exit_code, program_command, pump, run,
        run_program_on_terminal, spawn_piped, stream_until_exit,
    };

    fn job() -> RunJob {
        RunJob {
            program: "/nix/store/abc-train/bin/train".to_owned(),
            args: vec!["--commit=@gradient.job.commit@".to_owned()],
            env: BTreeMap::from([("GRADIENT_JOB".to_owned(), "x".to_owned())]),
            context: ContextLayers {
                job: BTreeMap::from([
                    ("commit".to_owned(), "abc".to_owned()),
                    ("job".to_owned(), "j1".to_owned()),
                ]),
                ..ContextLayers::default()
            },
            groups: vec!["kvm".to_owned(), "dialout".to_owned()],
            ..RunJob::default()
        }
    }

    #[test]
    fn the_program_runs_as_gradient_with_the_device_groups() {
        let command = program_command(&job(), &BTreeMap::new(), &ExecAgentLocation::WorkerVmGuest)
            .expect("command");
        let command = command.as_std();
        let argv = std::iter::once(command.get_program())
            .chain(command.get_args())
            .collect::<Vec<_>>();

        assert_eq!(
            argv,
            [
                "setpriv",
                "--reuid=gradient",
                "--regid=gradient",
                "--groups=kvm,dialout",
                "--",
                "/nix/store/abc-train/bin/train",
                "--commit=abc",
            ]
            .map(OsStr::new)
        );
    }

    #[test]
    fn on_a_host_the_program_runs_as_the_agent_user_with_the_unit_path() {
        let location = ExecAgentLocation::OnHost {
            path: "/nix/store/helpers/bin:/usr/bin".to_owned(),
        };
        let command = program_command(&job(), &BTreeMap::new(), &location).expect("command");
        let command = command.as_std();
        let argv = std::iter::once(command.get_program())
            .chain(command.get_args())
            .collect::<Vec<_>>();
        let env = |name: &str| {
            command
                .get_envs()
                .find(|(key, _)| *key == name)
                .and_then(|(_, value)| value.map(OsStr::to_owned))
        };

        assert_eq!(
            argv,
            ["/nix/store/abc-train/bin/train", "--commit=abc"].map(OsStr::new)
        );
        assert_eq!(
            env("PATH").as_deref(),
            Some(OsStr::new("/nix/store/helpers/bin:/usr/bin"))
        );
        assert_eq!(env("HOME").as_deref(), Some(OsStr::new("/home/gradient")));
        assert_eq!(
            env(AGENT_HTTP_SOCKET_ENV_VAR).as_deref(),
            Some(OsStr::new(AGENT_HTTP_SOCKET_PATH))
        );
    }

    #[test]
    fn the_program_starts_in_the_flake_directory() {
        let cwd = |flake_dir: &str| {
            let job = RunJob {
                flake_dir: flake_dir.to_owned(),
                ..job()
            };
            program_command(&job, &BTreeMap::new(), &ExecAgentLocation::WorkerVmGuest)
                .expect("command")
                .as_std()
                .get_current_dir()
                .map(std::path::Path::to_owned)
        };

        assert_eq!(
            cwd("nix").as_deref(),
            Some(std::path::Path::new("/work/nix"))
        );
        assert_eq!(cwd("").as_deref(), Some(std::path::Path::new("/work")));
    }

    #[test]
    fn a_terminal_program_gets_a_term() {
        let term = |program_pty| {
            let job = RunJob {
                program_pty,
                ..job()
            };
            program_command(&job, &BTreeMap::new(), &ExecAgentLocation::WorkerVmGuest)
                .expect("command")
                .as_std()
                .get_envs()
                .find(|(name, _)| *name == "TERM")
                .and_then(|(_, value)| value.map(OsStr::to_owned))
        };

        assert_eq!(term(true).as_deref(), Some(OsStr::new("xterm-256color")));
        assert_eq!(term(false), None);
    }

    #[test]
    fn gradient_variables_win_over_app_env() {
        let env = BTreeMap::from([("GRADIENT_JOB".to_owned(), "j1".to_owned())]);
        let command =
            program_command(&job(), &env, &ExecAgentLocation::WorkerVmGuest).expect("command");
        let job_var = command
            .as_std()
            .get_envs()
            .find(|(name, _)| *name == "GRADIENT_JOB")
            .and_then(|(_, value)| value);

        assert_eq!(job_var, Some(OsStr::new("j1")));
    }

    async fn output_log(dir: &tempfile::TempDir) -> Mutex<OutputLog> {
        let log = OutputLog::create(&dir.path().join("output.log"), 1024 * 1024)
            .await
            .expect("create");
        Mutex::new(log)
    }

    fn shell(script: &str) -> Child {
        spawn_piped(Command::new("sh").args(["-c", script])).expect("spawn sh")
    }

    #[tokio::test]
    async fn program_output_reaches_the_log_masked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = output_log(&dir).await;
        let (mut writer, reader) = tokio::io::duplex(64);
        let redactor = SecretRedactor::new([("wandb-token", b"s3cr3t-value".as_slice())]);
        let pumped = pump(
            Some((reader, redactor.stream())),
            None::<(tokio::io::DuplexStream, _)>,
            &output,
        );
        let write = async {
            writer.write_all(b"token=s3cr3t").await.unwrap();
            writer.write_all(b"-value\n").await.unwrap();
            drop(writer);
        };

        tokio::join!(pumped, write);

        assert_eq!(
            tokio::fs::read(dir.path().join("output.log"))
                .await
                .unwrap(),
            b"token=[secret:wandb-token]\n"
        );
    }

    #[tokio::test]
    async fn a_background_process_holding_the_pipes_does_not_hold_the_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = output_log(&dir).await;
        let child = shell("sleep 60 & echo done; exit 3");

        let status = timeout(
            Duration::from_secs(20),
            stream_until_exit(
                child,
                &output,
                &SecretRedactor::default(),
                std::future::pending(),
            ),
        )
        .await
        .expect("the exit is not held by the background sleep");

        assert_eq!(exit_code(status), 3);
    }

    #[tokio::test]
    async fn a_kill_stops_the_whole_process_group() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = output_log(&dir).await;
        let child = shell("sleep 60 & sleep 60");

        let status = timeout(
            Duration::from_secs(20),
            stream_until_exit(
                child,
                &output,
                &SecretRedactor::default(),
                tokio::time::sleep(Duration::from_millis(200)),
            ),
        )
        .await
        .expect("the kill ends the group");

        assert_eq!(exit_code(status), KILLED);
    }

    #[tokio::test]
    async fn a_kill_before_the_program_starts_is_a_sigterm_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = output_log(&dir).await;
        let kill = CancellationToken::new();
        kill.cancel();
        let (started, started_rx) = oneshot::channel();
        let prepared = PreparedJob {
            program: Command::new("true"),
            env: BTreeMap::new(),
            terminal: false,
            wait_for_terminal: false,
            redactor: SecretRedactor::default(),
            start_commit: String::new(),
        };
        let http = HttpState::new(output.into_inner());

        assert_eq!(run(prepared, &http, started, kill).await, KILLED);
        assert!(started_rx.await.is_err());
    }

    #[tokio::test]
    async fn a_terminal_program_waiting_for_an_attach_prints_nothing_before_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = output_log(&dir).await;
        let log = dir.path().join("output.log");
        let (started, started_rx) = oneshot::channel();
        let kill = CancellationToken::new();
        let mut program = Command::new("sh");
        program.args(["-c", "echo early"]);
        let redactor = SecretRedactor::default();

        let running = run_program_on_terminal(program, true, &output, &redactor, started, &kill);
        let attach = async {
            let terminal = started_rx.await.expect("started").expect("a terminal");
            tokio::time::sleep(Duration::from_millis(300)).await;
            let before = tokio::fs::read(&log).await.unwrap();
            terminal.mark_attached();
            before
        };
        let (code, before) = timeout(Duration::from_secs(20), async {
            tokio::join!(running, attach)
        })
        .await
        .expect("the program ends after the attach");

        assert_eq!(code, 0);
        assert!(before.is_empty());
        let after = tokio::fs::read(&log).await.unwrap();
        assert!(String::from_utf8_lossy(&after).contains("early"));
    }
}
