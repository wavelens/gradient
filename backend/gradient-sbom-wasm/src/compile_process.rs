/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#[cfg(test)]
mod tests;

use std::io::{self, Read as _, Write as _};
use std::os::unix::process::ExitStatusExt as _;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use gradient_sbom::LockFileReadError;
use nix::sys::resource::{Resource, setrlimit};
use nix::sys::signal::Signal;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tracing::info;

use crate::{FAST_COMPILE_ENGINE, MAX_PROGRAM_BYTES, ProjectRunPermit, error_text, shorten_error};

const COMPILE_WASM_FROM_STDIN: &str = "--compile-lock-file-reader";
const MAX_CPU_SECONDS: u64 = 20;
const MAX_ADDRESS_SPACE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_MACHINE_CODE_BYTES: usize = 64 * 1024 * 1024;
const COMPILE_WALL_TIME_LIMIT: Duration = Duration::from_secs(60);
const EXIT_CODE_LIMIT_FAILURE: i32 = 3;

const NEEDS_TOO_MUCH_TIME: &str = "The program needs more than 20 seconds to compile. Build it \
     with optimizations, remove unused code or split large functions.";
const NEEDS_TOO_MUCH_MEMORY: &str = "The program needs more than 1 GiB of memory to compile. \
     Build it with optimizations, remove unused code or split large functions.";
const MACHINE_CODE_IS_TOO_LARGE: &str = "The program exceeds 64 MiB after compilation. Enable \
     optimizations in the build or remove unused code.";
const COMPILER_DID_NOT_START: &str =
    "The server couldn't start the compiler. Try again or tell the server administrator";
const COMPILER_STOPPED_BY_SIGNAL: &str =
    "The system stopped the compiler before it finished. Try again in a few minutes.";
pub(crate) const NO_VALID_PROGRAM: &str = "The program is damaged or uses WebAssembly features that \
     the server does not support. Build it again and upload the new file.";
const SERVER_TOO_BUSY_TO_COMPILE: &str = "The server was too busy to compile the program within \
     60 seconds. Try again in a few minutes.";
const COMPILER_STOPPED: &str = "The compiler stopped with an error. Check that the file is a \
     valid WebAssembly program.";

/// Runs before the test program, so the server code can start it as the compiler.
#[cfg(all(target_os = "linux", any(test, feature = "testing")))]
#[used]
#[unsafe(link_section = ".init_array")]
static COMPILE_WASM_BEFORE_TESTS: extern "C" fn() = {
    extern "C" fn compile_wasm_before_tests() {
        compile_wasm_from_stdin();
    }
    compile_wasm_before_tests
};

pub struct CompiledProgramBytes(Vec<u8>);

impl AsRef<[u8]> for CompiledProgramBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

pub fn compile_wasm_from_stdin() {
    let argument = std::env::args_os().nth(1);
    if argument.is_none_or(|argument| argument != COMPILE_WASM_FROM_STDIN) {
        return;
    }
    let compiled = lower_child_limits().map(|()| compile_stdin_program());
    let (output, exit_code) = match compiled {
        Ok(Ok(machine_code)) => (machine_code, 0),
        Ok(Err(error)) => (error.into_bytes(), 1),
        Err(error) => (error.to_string().into_bytes(), EXIT_CODE_LIMIT_FAILURE),
    };
    let mut stdout = io::stdout().lock();
    let is_written = stdout.write_all(&output).and_then(|()| stdout.flush());
    std::process::exit(if is_written.is_ok() { exit_code } else { 2 });
}

fn compile_stdin_program() -> Result<Vec<u8>, String> {
    let mut program = Vec::new();
    io::stdin()
        .lock()
        .read_to_end(&mut program)
        .map_err(|error| error.to_string())?;
    let engine = FAST_COMPILE_ENGINE.as_ref().map_err(Clone::clone)?;
    engine
        .precompile_module(&program)
        .map_err(|error| error_text(&error))
}

fn lower_child_limits() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
        nix::sys::prctl::set_dumpable(false)?;
        if unsafe { libc::close_range(3, libc::c_uint::MAX, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    for (resource, limit) in [
        (Resource::RLIMIT_AS, MAX_ADDRESS_SPACE_BYTES),
        (Resource::RLIMIT_CPU, MAX_CPU_SECONDS),
        (Resource::RLIMIT_CORE, 0),
        (Resource::RLIMIT_NOFILE, 0),
    ] {
        let hard_limit = if limit == 0 { 0 } else { limit + 1 };
        setrlimit(resource, limit, hard_limit)?;
    }
    Ok(())
}

pub async fn compile_program(
    program: &[u8],
    _: &ProjectRunPermit,
) -> Result<CompiledProgramBytes, LockFileReadError> {
    if program.len() > MAX_PROGRAM_BYTES {
        return Err("The program is larger than 10 MiB.".to_owned().into());
    }
    let child = start_compile_process().map_err(compiler_process_error)?;
    compile_with_time_limit(child, program, COMPILE_WALL_TIME_LIMIT).await
}

async fn compile_with_time_limit(
    mut child: Child,
    program: &[u8],
    limit: Duration,
) -> Result<CompiledProgramBytes, LockFileReadError> {
    let compiled = timeout(limit, compile_in_child_process(&mut child, program)).await;
    let _ = child.kill().await;
    compiled.unwrap_or_else(|_| {
        Err(LockFileReadError::RunInterrupted(
            SERVER_TOO_BUSY_TO_COMPILE.to_owned(),
        ))
    })
}

fn compiler_process_error(error: impl std::fmt::Display) -> LockFileReadError {
    LockFileReadError::CompileStartFailed(format!("{COMPILER_DID_NOT_START}: {error}"))
}

fn start_compile_process() -> io::Result<Child> {
    Command::new(std::env::current_exe()?)
        .arg(COMPILE_WASM_FROM_STDIN)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
}

async fn compile_in_child_process(
    child: &mut Child,
    program: &[u8],
) -> Result<CompiledProgramBytes, LockFileReadError> {
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(COMPILER_STOPPED.to_owned().into());
    };
    let mut output = Vec::new();
    let mut limited_stdout = stdout.take(MAX_MACHINE_CODE_BYTES as u64 + 1);
    let (_, received) = tokio::join!(
        async move { stdin.write_all(program).await },
        limited_stdout.read_to_end(&mut output),
    );
    if output.len() > MAX_MACHINE_CODE_BYTES {
        return Err(MACHINE_CODE_IS_TOO_LARGE.to_owned().into());
    }
    received.map_err(compiler_process_error)?;
    let status = child.wait().await.map_err(compiler_process_error)?;
    if status.success() {
        return Ok(CompiledProgramBytes(output));
    }
    let output = String::from_utf8_lossy(&output);
    Err(exit_status_to_lock_error(status, shorten_error(&output)))
}

fn exit_status_to_lock_error(status: ExitStatus, output: String) -> LockFileReadError {
    let signal = status
        .signal()
        .and_then(|number| Signal::try_from(number).ok());
    match (signal, status.code()) {
        (Some(Signal::SIGXCPU), _) => LockFileReadError::TimedOut(NEEDS_TOO_MUCH_TIME.to_owned()),
        (Some(Signal::SIGABRT), _) => LockFileReadError::Failed(NEEDS_TOO_MUCH_MEMORY.to_owned()),
        (Some(Signal::SIGKILL | Signal::SIGTERM), _) => {
            LockFileReadError::RunInterrupted(COMPILER_STOPPED_BY_SIGNAL.to_owned())
        }
        (_, Some(1)) => {
            info!(error = %output, "The compiler refused an uploaded program that reads lock files.");
            LockFileReadError::Failed(NO_VALID_PROGRAM.to_owned())
        }
        (_, Some(EXIT_CODE_LIMIT_FAILURE)) => compiler_process_error(output),
        _ => LockFileReadError::Failed(COMPILER_STOPPED.to_owned()),
    }
}
