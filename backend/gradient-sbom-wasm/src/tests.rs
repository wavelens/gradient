/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use gradient_lockfile_reader::{KNOWN_LOCK_FILES, MAX_PACKAGES_PER_FILE, TOO_MANY_PACKAGES};
use gradient_sbom::{LockFileParser as _, LockFileReadError, LockFileReadResult};

use crate::compile_process::NO_VALID_PROGRAM;
use crate::compile_run_permission::tests::wait_for_permit;
use crate::{
    CancelSignal, LimitedWasmLockParser, MAX_PROGRAM_BYTES, RUN_CANCELLED_ERROR, RUN_TIME_ERROR,
    compile_program,
};

const MEMORY: &str = r#"(memory (export "memory") 1)"#;
const ALLOC: &str = r#"(func (export "alloc") (param i32) (result i32) (i32.const 0))"#;
const PARSE: &str = r#"(func (export "parse") (param i32 i32 i32 i32) (result i64) (i64.const 0))"#;
const ENDLESS_LOOP: &str = "(loop $again (br $again))";

fn compile_bytes(program: &[u8]) -> Result<LimitedWasmLockParser, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let compile = async { compile_program(program, &wait_for_permit().await).await };
    let compiled = runtime
        .block_on(compile)
        .map_err(|error| error.to_string())?;
    LimitedWasmLockParser::from_child_process_wasm_bytes(&compiled, &CancelSignal::default())
        .map_err(|error| error.to_string())
}

fn compile(parts: &[&str]) -> Result<LimitedWasmLockParser, String> {
    compile_fixture(&format!("(module {})", parts.join("\n")))
}

fn compile_fixture(text: &str) -> Result<LimitedWasmLockParser, String> {
    compile_bytes(&wat::parse_str(text).unwrap())
}

fn parse_with(body: &str) -> String {
    format!(r#"(func (export "parse") (param i32 i32 i32 i32) (result i64) {body})"#)
}

fn read_output(output: &str) -> Result<LockFileReadResult, String> {
    let echo = compile_fixture(include_str!("../fixtures/echo.wat")).unwrap();
    let read = echo.parse("custom.lock", output.as_bytes());
    read.map_err(|error| error.to_string())
}

fn compile_error(parts: &[&str]) -> String {
    compile(parts).err().unwrap()
}

fn read_error(parts: &[&str]) -> String {
    let parser = compile(parts).unwrap();
    let read = parser.parse("custom.lock", b"text");
    read.unwrap_err().to_string()
}

#[test]
fn a_reader_returns_packages() {
    let output = r#"{"packages":[{"name":"ring","version":"0.17.8","license":"ISC",
        "author":"Brian Smith <brian@example.org>","source":"https://example.org/ring",
        "checksum":"sha256:0123","dependencies":["cc"]}],"unread_lines":[12, 3, 12]}"#;
    let read = read_output(output).unwrap();
    assert_eq!(read.unread_lines, [3, 12]);
    let [ring] = read.packages.as_slice() else {
        panic!("{:?}", read.packages);
    };
    assert_eq!(
        (ring.name.as_str(), ring.version.as_str()),
        ("ring", "0.17.8")
    );
    assert_eq!(ring.license.as_deref(), Some("ISC"));
    assert_eq!(
        ring.author.as_deref(),
        Some("Brian Smith <brian@example.org>")
    );
    assert_eq!(ring.checksum.as_deref(), Some("sha256:0123"));
    assert_eq!(ring.dependencies, ["cc"]);
}

#[test]
fn a_reader_gets_the_file_name() {
    let echo = compile_fixture(include_str!("../fixtures/echo.wat")).unwrap();
    let read = echo.parse(r#"{"packages":[{"name":"from-the-file-name"}]}"#, b"");
    assert_eq!(read.unwrap().packages[0].name, "from-the-file-name");
}

#[test]
fn a_reader_reads_a_file_of_many_mib() {
    let packages: Vec<String> = (0..100_000)
        .map(|number| format!(r#"{{"name":"package-{number}","version":"1.0.{number}"}}"#))
        .collect();
    let output = format!(r#"{{"packages":[{}]}}"#, packages.join(","));
    assert_eq!(read_output(&output).unwrap().packages.len(), 100_000);
}

#[test]
fn an_error_text_of_the_reader_is_returned() {
    let echo = compile_fixture(include_str!("../fixtures/echo.wat")).unwrap();
    for text in [
        "line 3: a version is missing",
        RUN_CANCELLED_ERROR,
        RUN_TIME_ERROR,
    ] {
        let read = echo.parse("custom.lock", format!(r#"{{"error":"{text}"}}"#).as_bytes());
        assert_eq!(read, Err(LockFileReadError::Failed(text.into())));
    }
    let long = format!(r#"{{"error":"{}"}}"#, "a".repeat(5000));
    assert_eq!(read_output(&long).unwrap_err().len(), 1000);
}

#[test]
fn a_package_without_a_name_is_refused() {
    let error = read_output(r#"{"packages":[{"name":" ","version":"1"}]}"#).unwrap_err();
    assert_eq!(error, "The program returned a package without a name.");
}

#[test]
fn invalid_json_names_the_position() {
    let error = read_output("{\"packages\":[\n{\"name\" \"ring\"}]}").unwrap_err();
    assert!(error.contains("not valid JSON"), "{error}");
    assert!(error.contains("line 2 column 9"), "{error}");
}

#[test]
fn an_output_with_too_many_values_is_refused() {
    let output = format!("[{}0]", "0,".repeat(2_000_001));
    let error = read_output(&output).unwrap_err();
    assert_eq!(error, "The output of the program has too many values.");
}

#[test]
fn an_endless_loop_stops_after_the_time_limit() {
    let in_start = format!("(func $start {ENDLESS_LOOP}) (start $start)");
    let in_file_names =
        format!(r#"(func (export "file_names") (result i64) {ENDLESS_LOOP} (i64.const 0))"#);
    let in_alloc =
        format!(r#"(func (export "alloc") (param i32) (result i32) {ENDLESS_LOOP} (i32.const 0))"#);
    let in_parse = parse_with(&format!("{ENDLESS_LOOP} (i64.const 0)"));
    let start = Instant::now();
    let errors = std::thread::scope(|threads| {
        let runs = [
            threads.spawn(|| compile_error(&[MEMORY, ALLOC, PARSE, &in_start])),
            threads.spawn(|| compile_error(&[MEMORY, ALLOC, PARSE, &in_file_names])),
            threads.spawn(|| read_error(&[MEMORY, &in_alloc, PARSE])),
            threads.spawn(|| read_error(&[MEMORY, ALLOC, &in_parse])),
        ];
        runs.map(|run| run.join().unwrap())
    });
    for error in errors {
        assert_eq!(error, RUN_TIME_ERROR);
    }
    assert!(start.elapsed() >= Duration::from_secs(10));
}

#[test]
fn memory_above_256_mib_is_refused() {
    let error = "The program needs more than 256 MiB of memory.";
    let declared = r#"(memory (export "memory") 4097)"#;
    assert_eq!(compile_error(&[declared, ALLOC, PARSE]), error);

    let growing =
        parse_with("(loop $again (drop (memory.grow (i32.const 256))) (br $again)) (i64.const 0)");
    assert_eq!(read_error(&[MEMORY, ALLOC, &growing]), error);
}

#[test]
fn a_huge_table_is_refused() {
    let error = "The program has a function table that is too large.";
    let declared = "(table 1000001 funcref)";
    assert_eq!(compile_error(&[MEMORY, ALLOC, PARSE, declared]), error);

    let table = "(table $table 1 funcref)";
    let growing =
        parse_with("(drop (table.grow $table (ref.null func) (i32.const 1000000))) (i64.const 0)");
    assert_eq!(read_error(&[MEMORY, ALLOC, table, &growing]), error);
}

#[test]
fn a_program_with_an_import_is_refused_at_upload_and_the_import_is_named() {
    let error = compile_fixture(include_str!("../fixtures/import.wat"))
        .err()
        .unwrap();
    assert!(
        error.contains("`wasi_snapshot_preview1.fd_write`"),
        "{error}"
    );
}

#[test]
fn a_long_import_name_is_cut_in_the_error() {
    let name = "x".repeat(5000);
    let import = format!(r#"(import "env" "{name}" (func))"#);
    let error = compile_error(&[&import, MEMORY, ALLOC, PARSE]);
    assert!(error.starts_with("The program imports `env.xxx"), "{error}");
    assert_eq!(error.chars().count(), 1000);
}

#[test]
fn a_long_error_of_the_compiler_is_cut() {
    let error = crate::error_text(&wasmtime::Error::msg("ä".repeat(5000)));
    assert_eq!(error, "ä".repeat(1000));
}

#[test]
fn a_missing_export_is_named_at_upload() {
    assert!(compile_error(&[ALLOC, PARSE]).contains("memory"));
    assert!(compile_error(&[MEMORY, PARSE]).contains("alloc"));
    assert!(compile_error(&[MEMORY, ALLOC]).contains("parse"));
}

#[test]
fn a_file_that_is_no_program_is_refused() {
    let mut damaged = wat::parse_str("(module)").unwrap();
    damaged.extend([1, 200, 3]);
    let wrong_files: [&[u8]; 3] = [b"", b"(module)", &damaged];
    for wrong_file in wrong_files {
        assert_eq!(compile_bytes(wrong_file).err().unwrap(), NO_VALID_PROGRAM);
    }
    let too_large = vec![0; MAX_PROGRAM_BYTES + 1];
    let error = compile_bytes(&too_large).err().unwrap();
    assert_eq!(error, "The program is larger than 10 MiB.");
}

#[test]
fn a_pointer_outside_memory_is_an_error() {
    let outside = "The program returned an address outside of its memory.";
    for address in ["65533", "65536", "0xffffffff"] {
        let alloc =
            format!(r#"(func (export "alloc") (param i32) (result i32) (i32.const {address}))"#);
        assert_eq!(read_error(&[MEMORY, &alloc, PARSE]), outside);
    }
    for output in [
        "0x0000ffff_00000002",
        "0xffffffff_00000001",
        "0x00000000_00010001",
    ] {
        let parse = parse_with(&format!("(i64.const {output})"));
        assert_eq!(read_error(&[MEMORY, ALLOC, &parse]), outside);
    }
    let too_long = parse_with("(i64.const 0x00000000_ffffffff)");
    assert_eq!(
        read_error(&[MEMORY, ALLOC, &too_long]),
        "The output of the program is larger than 64 MiB."
    );
}

#[test]
fn a_trap_and_endless_recursion_are_errors() {
    let trap = read_error(&[MEMORY, ALLOC, &parse_with("unreachable")]);
    assert!(
        trap.starts_with("The program stopped with an error:"),
        "{trap}"
    );
    let recursion = "(func $again (call $again))";
    let parse = parse_with("(call $again) (i64.const 0)");
    let overflow = read_error(&[MEMORY, ALLOC, recursion, &parse]);
    assert!(
        overflow.starts_with("The program stopped with an error:"),
        "{overflow}"
    );
}

#[test]
fn nothing_of_one_call_is_visible_to_the_next_call() {
    let counter = compile_fixture(include_str!("../fixtures/call_counter.wat")).unwrap();
    for _ in 0..3 {
        let read = counter.parse("custom.lock", b"text").unwrap();
        assert_eq!(read.packages[0].version, "11");
    }
}

#[test]
fn many_exports_do_not_slow_down_a_reader() {
    let mut exports = String::from("(func $empty)");
    for number in 0..100_000 {
        write!(exports, r#"(export "export-{number}" (func $empty))"#).unwrap();
    }
    let parse = parse_with("(i64.const 2)");
    let data = r#"(data (i32.const 0) "{}")"#;
    let parser = compile(&[
        MEMORY,
        r#"(func (export "alloc") (param i32) (result i32) (i32.const 8))"#,
        &parse,
        data,
        &exports,
    ])
    .unwrap();
    assert_eq!(parser.parse("custom.lock", b"text").unwrap().packages, []);
}

#[test]
fn a_file_with_too_many_packages_is_refused() {
    let output = |count: usize| {
        let packages = vec![r#"{"name":"a"}"#; count].join(",");
        read_output(&format!(r#"{{"packages":[{packages}]}}"#))
    };
    assert_eq!(output(MAX_PACKAGES_PER_FILE).unwrap().packages.len(), 1);
    let error = output(MAX_PACKAGES_PER_FILE + 1).unwrap_err();
    assert_eq!(error, TOO_MANY_PACKAGES);
}

#[test]
fn a_package_with_a_null_version_has_no_version() {
    let read = read_output(r#"{"packages":[{"name":"ring","version":null}]}"#).unwrap();
    assert_eq!(read.packages[0].version, "");
}

#[test]
fn a_huge_list_of_file_names_is_refused() {
    let file_names = r#"(func (export "file_names") (result i64) (i64.const 0x00100001))"#;
    let memory = r#"(memory (export "memory") 32)"#;
    let error = compile_error(&[memory, ALLOC, PARSE, file_names]);
    assert!(error.contains("1 MiB of file names"), "{error}");
}

#[test]
fn the_program_of_the_server_names_all_known_lock_files() {
    let readers = LimitedWasmLockParser::server_readers_wasm().unwrap();
    let known: Vec<&str> = KNOWN_LOCK_FILES
        .iter()
        .map(|(pattern, _)| *pattern)
        .collect();
    assert_eq!(readers.file_names(), known);
}
