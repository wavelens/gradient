/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fs;
use std::io::PipeReader;
use std::os::fd::AsFd as _;
use std::time::Instant;

use nix::fcntl::{FcntlArg, FdFlag, fcntl};

use super::*;
use crate::compile_run_permission::tests::wait_for_permit;
use crate::{CancelSignal, LimitedWasmLockParser};

const EXPORTS: &str = r#"(memory (export "memory") 1)
    (func (export "alloc") (param i32) (result i32) (i32.const 0))
    (func (export "parse") (param i32 i32 i32 i32) (result i64) (i64.const 0))"#;

fn calls_with_many_results(calls: usize) -> Vec<u8> {
    let results = "i64 ".repeat(1000);
    let calls = "(call $many) ".repeat(calls);
    let text = format!(
        "(module {EXPORTS} (func $many (result {results}) unreachable) (func {calls} unreachable))"
    );
    wat::parse_str(text).unwrap()
}

fn unsigned_leb128(mut number: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    while number > 0x7f {
        bytes.push(u8::try_from(number & 0x7f).unwrap() | 0x80);
        number >>= 7;
    }
    bytes.push(u8::try_from(number).unwrap());
    bytes
}

fn functions_with_many_locals(functions: usize) -> Vec<u8> {
    let section = |id: u8, entries: Vec<u8>| {
        let content = [unsigned_leb128(functions), entries].concat();
        [vec![id], unsigned_leb128(content.len()), content].concat()
    };
    let i64_locals = [vec![1], unsigned_leb128(49_990), vec![0x7e, 0x0b]].concat();
    let body = [unsigned_leb128(i64_locals.len()), i64_locals].concat();
    [
        b"\0asm\x01\0\0\0".to_vec(),
        vec![1, 4, 1, 0x60, 0, 0],
        section(3, vec![0; functions]),
        section(10, body.repeat(functions)),
    ]
    .concat()
}

fn status_value(process: &str, name: &str) -> Option<String> {
    let status = fs::read_to_string(format!("/proc/{process}/status")).ok()?;
    let line = status.lines().find(|line| line.starts_with(name))?;
    Some(line.split_whitespace().nth(1)?.to_owned())
}

async fn wait_for(mut is_done: impl FnMut() -> bool, what: &str) {
    let started = Instant::now();
    while !is_done() {
        assert!(started.elapsed() < Duration::from_secs(30), "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn compile_processes() -> Vec<String> {
    let own = std::process::id().to_string();
    let processes = fs::read_dir("/proc").unwrap();
    let processes = processes.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
    processes
        .filter(|process| status_value(process, "PPid:").as_ref() == Some(&own))
        .collect()
}

#[tokio::test]
async fn a_small_program_that_is_expensive_to_compile_is_refused_at_a_limit() {
    let permit = wait_for_permit().await;
    for (program, name) in [
        (calls_with_many_results(80_000), "many results"),
        (functions_with_many_locals(10_000), "many locals"),
    ] {
        assert!(program.len() < 300_000, "{name}: {}", program.len());
        let started = Instant::now();
        let error = compile_program(&program, &permit).await.err().unwrap();
        assert!(
            [NEEDS_TOO_MUCH_TIME, NEEDS_TOO_MUCH_MEMORY].contains(&error.to_string().as_str()),
            "{name}: {error}"
        );
        assert!(started.elapsed() < Duration::from_secs(200), "{name}");
    }
    let peak: usize = status_value("self", "VmHWM:").unwrap().parse().unwrap();
    assert!(peak < 1024 * 1024, "the server used {peak} KiB");
}

#[test]
fn a_compiler_stopped_by_the_system_is_not_an_error_of_the_program() {
    let error = |status: i32| exit_status_to_lock_error(ExitStatus::from_raw(status), "a".into());
    for signal in [Signal::SIGKILL, Signal::SIGTERM] {
        assert!(matches!(
            error(signal as i32),
            LockFileReadError::RunInterrupted(_)
        ));
    }
    assert!(matches!(
        error(EXIT_CODE_LIMIT_FAILURE << 8),
        LockFileReadError::CompileStartFailed(_)
    ));
    assert!(matches!(
        error(Signal::SIGXCPU as i32),
        LockFileReadError::TimedOut(_)
    ));
    assert_eq!(
        error(1 << 8),
        LockFileReadError::Failed(NO_VALID_PROGRAM.into())
    );
}

#[tokio::test]
async fn a_dropped_compile_process_ends_while_its_input_is_still_open() {
    let mut child = start_compile_process().unwrap();
    let _open_input = child.stdin.take().unwrap();
    let process = child.id().unwrap().to_string();
    assert!(compile_processes().contains(&process));
    drop(child);
    let is_gone = || !compile_processes().contains(&process);
    wait_for(is_gone, "the process still exists").await;
}

fn pipe_that_children_inherit() -> (PipeReader, impl Sized) {
    let (reader, writer) = io::pipe().unwrap();
    fcntl(writer.as_fd(), FcntlArg::F_SETFD(FdFlag::empty())).unwrap();
    (reader, writer)
}

#[tokio::test]
async fn the_process_has_limits_and_nothing_of_the_server() {
    let (mut reader, writer) = pipe_that_children_inherit();
    let mut child = start_compile_process().unwrap();
    drop(writer);
    let process = child.id().unwrap();
    let open_files = || {
        let limits = fs::read_to_string(format!("/proc/{process}/limits")).unwrap();
        let limit = |name: &str| {
            let line = limits.lines().find_map(|line| line.strip_prefix(name));
            line.unwrap().split_whitespace().next().unwrap().to_owned()
        };
        [
            "Max address space",
            "Max cpu time",
            "Max core file size",
            "Max open files",
        ]
        .map(limit)
    };
    wait_for(
        || open_files() == ["1073741824", "20", "0", "0"],
        "the limits are not set",
    )
    .await;

    let end_of_pipe = tokio::task::spawn_blocking(move || reader.read(&mut [0]));
    let read = timeout(Duration::from_secs(10), end_of_pipe).await;
    assert_eq!(read.unwrap().unwrap().unwrap(), 0);
    assert!(
        child.try_wait().unwrap().is_none(),
        "it waits for its input"
    );
    let environment = fs::read(format!("/proc/{process}/environ"));
    assert!(environment.map_or(true, |variables| variables.is_empty()));
    child.kill().await.unwrap();
}

#[tokio::test]
async fn a_compiler_without_enough_time_on_a_busy_server_is_no_refusal() {
    let program = wat::parse_str(format!("(module {EXPORTS})")).unwrap();
    let child = start_compile_process().unwrap();
    let stopped = compile_with_time_limit(child, &program, Duration::ZERO).await;
    let error = stopped.err().unwrap();
    assert!(
        matches!(error, LockFileReadError::RunInterrupted(_)),
        "{error:?}"
    );
    assert!(error.is_server_cause());
}

#[tokio::test]
async fn a_program_works_after_it_was_compiled_in_the_process() {
    let program = wat::parse_str(format!("(module {EXPORTS})")).unwrap();
    let compiled = compile_program(&program, &wait_for_permit().await)
        .await
        .unwrap();
    let parser =
        LimitedWasmLockParser::from_child_process_wasm_bytes(&compiled, &CancelSignal::default())
            .unwrap();
    assert_eq!(parser.file_names(), [""; 0]);
    assert!(parser.machine_code_size() > 0);
}
