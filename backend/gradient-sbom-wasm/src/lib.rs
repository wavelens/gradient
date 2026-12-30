/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod compile_process;
mod compile_run_permission;
#[cfg(test)]
mod tests;

use std::sync::{Arc, LazyLock, mpsc};
use std::time::{Duration, Instant};

use gradient_lockfile_reader::package_list::{merge_package_entries, version_or_empty};
use gradient_lockfile_reader::{LockFileReadResult as WasmReadResult, TOO_MANY_PACKAGES};
use gradient_sbom::{LockFileParser, LockFileReadError, LockFileReadResult};
use harmonia_utils_hash::{Algorithm, HashView as _};
use serde::de::DeserializeOwned;
use wasmtime::{
    Config, Engine, Error, Instance, Memory, Module, OptLevel, RegallocAlgorithm, ResourceLimiter,
    Result as Wasm, Store, Trap, TypedFunc, UpdateDeadline, bail, format_err,
};

pub use compile_process::{CompiledProgramBytes, compile_program, compile_wasm_from_stdin};
pub use compile_run_permission::{
    CancelSignal, PermitWaitTimeout, ProjectRunPermit, ReleaseReadGuard, SingleUploadCheckGuard,
    wait_for_builtin_reader_permit,
};

pub const MAX_PROGRAM_BYTES: usize = 10 * 1024 * 1024;
const MAX_MEMORY_MIB: usize = 256;
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_FILE_NAME_BYTES: usize = 1024 * 1024;
const MAX_OUTPUT_VALUES: usize = 2_000_000;
const MAX_TABLE_ELEMENTS: usize = 1_000_000;
const MAX_TABLES: usize = 4;
const MAX_ERROR_CHARS: usize = 1000;
const OUTSIDE_OF_MEMORY: &str = "The program returned an address outside of its memory.";
const MAX_RUN_TIME: Duration = Duration::from_secs(10);
const RUN_TIME_ERROR: &str =
    "The program did not finish within 10 seconds. Try again or make the program faster.";
const RUN_CANCELLED_ERROR: &str = "The run was cancelled.";

static ENGINE: LazyLock<Result<Engine, String>> =
    LazyLock::new(|| create_engine(OptLevel::Speed, RegallocAlgorithm::Backtracking));
static FAST_COMPILE_ENGINE: LazyLock<Result<Engine, String>> =
    LazyLock::new(|| create_engine(OptLevel::None, RegallocAlgorithm::SinglePass));

static SERVER_READERS_WASM: &[u8] = include_bytes!(env!("BUILTIN_READERS_WASM_PATH"));
static SERVER_READERS_SHA256: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let digest = Algorithm::SHA256.digest(SERVER_READERS_WASM);
    digest.digest_bytes().to_vec()
});
type ServerReaders = Result<Arc<LimitedWasmLockParser>, LockFileReadError>;
static SERVER_READERS: LazyLock<ServerReaders> = LazyLock::new(|| {
    let engine = ENGINE.as_ref().map_err(Clone::clone)?;
    let module = Module::from_binary(engine, SERVER_READERS_WASM);
    let module = module.map_err(|error| error_text(&error))?;
    LimitedWasmLockParser::from_module(module, CancelSignal::default()).map(Arc::new)
});

fn create_engine(optimization: OptLevel, registers: RegallocAlgorithm) -> Result<Engine, String> {
    let mut config = Config::new();
    config
        .cranelift_opt_level(optimization)
        .cranelift_regalloc_algorithm(registers)
        .epoch_interruption(true)
        .wasm_backtrace_max_frames(None)
        .wasm_memory64(false)
        .wasm_multi_memory(false)
        .wasm_relaxed_simd(false)
        .wasm_tail_call(false);
    Engine::new(&config).map_err(|error| error.to_string())
}

struct RunLimits;

impl ResourceLimiter for RunLimits {
    fn memory_growing(&mut self, _: usize, desired: usize, _: Option<usize>) -> Wasm<bool> {
        if desired > MAX_MEMORY_MIB * 1024 * 1024 {
            bail!("The program needs more than {MAX_MEMORY_MIB} MiB of memory.");
        }
        Ok(true)
    }

    fn table_growing(&mut self, _: usize, desired: usize, _: Option<usize>) -> Wasm<bool> {
        if desired > MAX_TABLE_ELEMENTS {
            bail!("The program has a function table that is too large.");
        }
        Ok(true)
    }

    fn tables(&self) -> usize {
        MAX_TABLES
    }
}

pub fn program_and_readers_hash() -> &'static [u8] {
    &SERVER_READERS_SHA256
}

pub struct LimitedWasmLockParser {
    program: Module,
    file_names: Vec<String>,
    cancel: CancelSignal,
}

impl LimitedWasmLockParser {
    pub fn server_readers_wasm() -> ServerReaders {
        SERVER_READERS.clone()
    }

    pub fn from_child_process_wasm_bytes(
        program: &CompiledProgramBytes,
        cancel: &CancelSignal,
    ) -> Result<Self, LockFileReadError> {
        let engine = FAST_COMPILE_ENGINE.as_ref().map_err(Clone::clone)?;
        // SAFETY: These bytes come from our own child process, compiled with the same compiler version.
        let module = unsafe { Module::deserialize(engine, program) };
        Self::from_module(module.map_err(|error| error_text(&error))?, cancel.clone())
    }

    fn from_module(module: Module, cancel: CancelSignal) -> Result<Self, LockFileReadError> {
        if let Some(import) = module.imports().next() {
            return Err(LockFileReadError::Failed(shorten_error(&format!(
                "The program imports `{}.{}`. A reader cannot use functions of the server or the \
                 system.",
                import.module(),
                import.name()
            ))));
        }
        let mut parser = Self {
            program: module,
            file_names: Vec::new(),
            cancel,
        };
        parser.file_names = parser.run_with_limits(|store, instance| {
            let exports = ReaderExports::find(store, instance)?;
            if instance.get_export(&mut *store, "file_names").is_none() {
                return Ok(Vec::new());
            }
            let file_names = instance.get_typed_func::<(), u64>(&mut *store, "file_names")?;
            let output = file_names.call(&mut *store, ())?;
            if output & u64::from(u32::MAX) > MAX_FILE_NAME_BYTES as u64 {
                bail!(
                    "The program returned more than 1 MiB of file names. Return short patterns \
                     instead."
                );
            }
            read_json_output(store, exports.memory, output)
        })?;
        Ok(parser)
    }

    pub fn with_stop_signal(&self, cancel: &CancelSignal) -> Self {
        Self {
            program: self.program.clone(),
            file_names: self.file_names.clone(),
            cancel: cancel.clone(),
        }
    }

    pub fn file_names(&self) -> &[String] {
        &self.file_names
    }

    pub fn machine_code_size(&self) -> usize {
        let machine_code = self.program.image_range();
        machine_code.end.addr() - machine_code.start.addr()
    }

    fn run_with_limits<T>(
        &self,
        run: impl FnOnce(&mut Store<RunLimits>, &Instance) -> Wasm<T>,
    ) -> Result<T, LockFileReadError> {
        let cancelled = || LockFileReadError::RunInterrupted(RUN_CANCELLED_ERROR.to_owned());
        let engine = self.program.engine();
        let mut store = Store::new(engine, RunLimits);
        store.limiter(|limits| limits);
        store.set_epoch_deadline(1);
        let start = Instant::now();
        let cancel = self.cancel.clone();
        store.epoch_deadline_callback(move |_| {
            if cancel.is_set() {
                return Err(Error::new(cancelled()));
            }
            if start.elapsed() < MAX_RUN_TIME {
                return Ok(UpdateDeadline::Continue(1));
            }
            let timed_out = LockFileReadError::TimedOut(RUN_TIME_ERROR.to_owned());
            Err(Error::new(timed_out))
        });
        if self.cancel.is_set() {
            return Err(cancelled());
        }
        let (finished, is_finished) = mpsc::channel::<()>();
        std::thread::scope(|threads| {
            threads.spawn(move || {
                if is_finished.recv_timeout(MAX_RUN_TIME) == Err(mpsc::RecvTimeoutError::Timeout) {
                    engine.increment_epoch();
                }
            });
            let result = Instance::new(&mut store, &self.program, &[])
                .and_then(|instance| run(&mut store, &instance));
            drop(finished);
            result.map_err(|error| lock_read_error_from_wasm(&error))
        })
    }
}

impl LockFileParser for LimitedWasmLockParser {
    fn parse(
        &self,
        file_name: &str,
        bytes: &[u8],
    ) -> Result<LockFileReadResult, LockFileReadError> {
        let mut read: WasmReadResult = self.run_with_limits(|store, instance| {
            let exports = ReaderExports::find(store, instance)?;
            let (name, name_length) = exports.write_input(store, file_name.as_bytes())?;
            let (file, file_length) = exports.write_input(store, bytes)?;
            let input = (name, name_length, file, file_length);
            let output = exports.parse.call(&mut *store, input)?;
            read_json_output(store, exports.memory, output)
        })?;
        if let Some(error) = read.error {
            return Err(LockFileReadError::Failed(shorten_error(&error)));
        }
        for package in &mut read.packages {
            if package.name.trim().is_empty() {
                let error = "The program returned a package without a name.".to_owned();
                return Err(LockFileReadError::Failed(error));
            }
            if version_or_empty(&package.version).is_empty() {
                package.version.clear();
            }
        }
        read.packages = merge_package_entries(read.packages);
        read.unread_lines.sort_unstable();
        read.unread_lines.dedup();
        Ok(read.into())
    }
}

struct ReaderExports {
    memory: Memory,
    alloc: TypedFunc<u32, u32>,
    parse: TypedFunc<(u32, u32, u32, u32), u64>,
}

impl ReaderExports {
    fn find(store: &mut Store<RunLimits>, instance: &Instance) -> Wasm<Self> {
        Ok(Self {
            memory: instance
                .get_memory(&mut *store, "memory")
                .ok_or_else(|| format_err!("The program does not export its memory."))?,
            alloc: instance.get_typed_func(&mut *store, "alloc")?,
            parse: instance.get_typed_func(&mut *store, "parse")?,
        })
    }

    fn write_input(&self, store: &mut Store<RunLimits>, input: &[u8]) -> Wasm<(u32, u32)> {
        let length = u32::try_from(input.len())?;
        let address = self.alloc.call(&mut *store, length)?;
        let is_written = self.memory.write(&mut *store, address as usize, input);
        is_written.map_err(|_| format_err!("{OUTSIDE_OF_MEMORY}"))?;
        Ok((address, length))
    }
}

fn read_json_output<T: DeserializeOwned>(
    store: &Store<RunLimits>,
    memory: Memory,
    address_and_length: u64,
) -> Wasm<T> {
    let address = usize::try_from(address_and_length >> 32)?;
    let length = usize::try_from(address_and_length & u64::from(u32::MAX))?;
    if length > MAX_OUTPUT_BYTES {
        bail!("The output of the program is larger than 64 MiB.");
    }
    let output = memory.data(store).get(address..address + length);
    let output = output.ok_or_else(|| format_err!("{OUTSIDE_OF_MEMORY}"))?;
    let is_value_start = |byte: &&u8| matches!(byte, b',' | b'[' | b'{');
    if output.iter().filter(is_value_start).count() > MAX_OUTPUT_VALUES {
        bail!("The output of the program has too many values.");
    }
    serde_json::from_slice(output).map_err(|error| {
        let error = error.to_string();
        if error.starts_with(TOO_MANY_PACKAGES) {
            return format_err!("{TOO_MANY_PACKAGES}");
        }
        format_err!("The output of the program is not valid JSON: {error}")
    })
}

fn lock_read_error_from_wasm(error: &Error) -> LockFileReadError {
    match error.downcast_ref::<LockFileReadError>() {
        Some(error) => error.clone(),
        None => LockFileReadError::Failed(error_text(error)),
    }
}

fn error_text(error: &Error) -> String {
    match error.downcast_ref::<Trap>() {
        Some(trap) => format!("The program stopped with an error: {trap}"),
        None => shorten_error(&format!("{error:#}")),
    }
}

fn shorten_error(text: &str) -> String {
    text.chars().take(MAX_ERROR_CHARS).collect()
}
