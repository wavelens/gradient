/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap, HashSet};
use std::slice;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use futures::{StreamExt as _, TryStreamExt as _, stream};
use gradient_sbom::{
    CoveredEcosystems, LockFileAndProgram, LockFileParser, LockFileReadError, LockFileReadResult,
    MAX_FILES_ASKED_PER_PACKAGE, MAX_PACKAGES_PER_FILE, TOO_MANY_PACKAGES, TextLockFile,
    UnreadLockFileReason, detect_lockfile_ecosystem, is_license_or_manifest, is_non_product_folder,
    join_vendored_sources_to_packages, lock_files_to_read, strip_secrets_from_address,
};
use gradient_sbom_wasm::{
    LimitedWasmLockParser, PermitWaitTimeout, ProjectRunPermit, ReleaseReadGuard,
    SingleUploadCheckGuard, compile_program, wait_for_builtin_reader_permit,
};
use gradient_types::*;
use gradient_wildcard::matches_pattern_with_only_star_wildcard;
use gradient_wire::constants::{BUILT_IN_PATTERNS, MAX_REPORTED_FILE_SIZE};
use harmonia_utils_hash::{Algorithm, HashView as _};
use sea_orm::{ConnectionTrait, DbErr, EntityTrait, QueryOrder};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{error, warn};

use super::byte_lru_cache::ByteLruCache;
use super::merge_input_from_rows::hex_text;
use super::parsed_lock_file_cache::{
    LockFileKey, LockFileReaderIdAndRevision, ParsedLockFile, ParsedLockFileCache,
};
use super::release_read_limits::{ReleaseReadLimits, ReleaseReadUsage, reserve_file_text_memory};
use super::settings_reads::project_lock_reader_query_without_wasm;
use super::stored_fact_queries::load_file_texts_by_sha256;
use crate::deliveries::release_sbom::FAILED_READER_DURATION;

const MAX_VENDOR_TEXT_BATCH_BYTES: u64 = 128 * 1024 * 1024;
const LISTS_IN_PROGRAMS: [&str; 2] = ["!/.dep-v0", "!/.go.buildinfo"];
pub(super) const FLAKE_LOCK: &str = "flake.lock";
const GO_MODULE_LIST: &str = "modules.txt";
const VENDORED_GO_MODULE_LIST: &str = "vendor/modules.txt";
const TEXT_IS_GONE: &str = "The database lost the text of this file.";
const PROGRAM_IS_GONE: &str = "The database lost the program of this reader.";
const LOCK_FILE_GROUPS_READ_AT_ONCE: usize = 2;
const BATCH_PERMIT_HOLD_SECONDS: Duration = Duration::from_secs(2);
const MAX_COMPILED_PROGRAM_CACHE_BYTES: usize = 128 * 1024 * 1024;

type CompiledProgram = Result<Arc<LimitedWasmLockParser>, LockFileReadError>;
type CompiledProgramCache = ByteLruCache<LockFileReaderIdAndRevision, CompiledProgram>;

static COMPILED_PROGRAM_CACHE: LazyLock<Mutex<CompiledProgramCache>> =
    LazyLock::new(|| Mutex::new(ByteLruCache::new(MAX_COMPILED_PROGRAM_CACHE_BYTES)));

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendoredSourceFile {
    pub path: String,
    pub sha256: Vec<u8>,
    pub size: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct LockFileToRead {
    pub path: String,
    pub sha256: Vec<u8>,
    pub size: Option<i64>,
    pub program_drv_path: Option<String>,
    pub pname: String,
    pub task_repo_packages: Arc<Vec<(String, String)>>,
    pub vendored: Arc<Vec<VendoredSourceFile>>,
    pub in_subfolder: bool,
    pub asked_in_summary: bool,
    pub has_saved_answer: bool,
    pub unread_reason: Option<UnreadLockFileReason>,
}

pub type ReadLockFile = (
    LockFileAndProgram,
    Result<LockFileReadResult, UnreadLockFileReason>,
);

type ReaderParser = Result<Arc<dyn LockFileParser>, LockFileReadError>;

#[derive(Clone)]
enum LockfileReader {
    Columns {
        id: LockFileParserId,
        revision: i32,
        columns: Arc<TextLockFile>,
    },
    UploadedWasm {
        id: LockFileParserId,
        revision: i32,
    },
    BuiltIn,
}

impl LockfileReader {
    fn is_user_uploaded(&self) -> bool {
        matches!(self, Self::UploadedWasm { .. })
    }

    fn id_and_revision(&self) -> LockFileReaderIdAndRevision {
        match self {
            Self::Columns { id, revision, .. } | Self::UploadedWasm { id, revision } => {
                Some((*id, *revision))
            }
            Self::BuiltIn => None,
        }
    }
}

async fn get_or_compile_program<C: ConnectionTrait>(
    db: &C,
    id: LockFileParserId,
    revision: i32,
    permit: &ProjectRunPermit,
) -> Result<CompiledProgram, DbErr> {
    let key = Some((id, revision));
    if let Some(known) = lock_ignore_poison(&COMPILED_PROGRAM_CACHE).get(&key) {
        return Ok(known);
    }
    let reader = ELockFileParser::find_by_id(id).one(db).await?;
    let program = match reader.and_then(|reader| reader.wasm) {
        Some(program) => load_compiled_program(&program, permit, Arc::new).await?,
        None => Err(PROGRAM_IS_GONE.to_owned().into()),
    };
    Ok(cache_compiled_program(key, program))
}

fn cache_compiled_program(
    key: LockFileReaderIdAndRevision,
    program: CompiledProgram,
) -> CompiledProgram {
    if matches!(program, Err(LockFileReadError::CompileStartFailed(_))) {
        return program;
    }
    let mut programs = lock_ignore_poison(&COMPILED_PROGRAM_CACHE);
    let program = match program {
        Err(LockFileReadError::RunInterrupted(_)) => {
            get_cached_refusal_error(&mut programs, &key).map_or(program, Err)
        }
        _ => program,
    };
    let (bytes, expires) = match &program {
        Ok(program) => (program.machine_code_size(), None),
        Err(error) => (
            error.to_string().len(),
            Some(Instant::now() + FAILED_READER_DURATION),
        ),
    };
    programs.insert(key, program.clone(), bytes, expires);
    program
}

fn get_cached_refusal_error(
    programs: &mut CompiledProgramCache,
    key: &LockFileReaderIdAndRevision,
) -> Option<LockFileReadError> {
    let error = programs.get_ignoring_expiry(key)?.err()?;
    (!error.is_server_cause()).then_some(error)
}

pub fn compile_refusal_reason(id: LockFileParserId, revision: i32) -> Option<String> {
    let mut programs = lock_ignore_poison(&COMPILED_PROGRAM_CACHE);
    let refused = get_cached_refusal_error(&mut programs, &Some((id, revision)))?;
    Some(strip_secrets_from_address(&refused.to_string()))
}

async fn load_compiled_program<T: Send + 'static>(
    program: &[u8],
    permit: &ProjectRunPermit,
    use_program: impl FnOnce(LimitedWasmLockParser) -> T + Send + 'static,
) -> Result<Result<T, LockFileReadError>, DbErr> {
    let compiled = match compile_program(program, permit).await {
        Ok(compiled) => compiled,
        Err(error) => {
            if error.is_server_cause() {
                warn!(%error, "The server failed to compile the uploaded program. After an interrupted compilation, the server waits 5 minutes before the next attempt.");
            }
            return Ok(Err(error));
        }
    };
    let loaded = permit.run_uploaded_program_with_cancel(move |cancel| {
        LimitedWasmLockParser::from_child_process_wasm_bytes(&compiled, cancel).map(use_program)
    });
    loaded
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))
}

#[derive(Debug, thiserror::Error)]
pub enum UploadedProgramCheckError {
    #[error(transparent)]
    Busy(#[from] PermitWaitTimeout),
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    CompileStartFailed(String),
    #[error(transparent)]
    Database(#[from] DbErr),
}

impl UploadedProgramCheckError {
    pub fn is_server_cause(&self) -> bool {
        matches!(self, Self::Busy(_) | Self::CompileStartFailed(_))
    }
}

impl From<LockFileReadError> for UploadedProgramCheckError {
    fn from(error: LockFileReadError) -> Self {
        match error {
            LockFileReadError::RunInterrupted(_) => PermitWaitTimeout.into(),
            LockFileReadError::CompileStartFailed(reason) => Self::CompileStartFailed(reason),
            LockFileReadError::Failed(reason) | LockFileReadError::TimedOut(reason) => {
                Self::Refused(reason)
            }
        }
    }
}

pub async fn wait_and_compile_wasm_file_reads(
    project: ProjectId,
    program: &[u8],
) -> Result<Vec<String>, UploadedProgramCheckError> {
    let project = project.into_inner();
    let _only_check = SingleUploadCheckGuard::try_acquire(project)?;
    let permit = ProjectRunPermit::acquire(project).await?;
    let file_names = |program: LimitedWasmLockParser| program.file_names().to_vec();
    load_compiled_program(program, &permit, file_names)
        .await?
        .map_err(Into::into)
}

pub async fn run_wasm_file_read_on_sample(
    project: ProjectId,
    program: &[u8],
    file_name: String,
    file: impl AsRef<[u8]> + Send + 'static,
) -> Result<LockFileReadResult, UploadedProgramCheckError> {
    let project = project.into_inner();
    let _only_check = SingleUploadCheckGuard::try_acquire(project)?;
    let permit = ProjectRunPermit::acquire(project).await?;
    let read_sample = move |program| {
        let parser: ReaderParser = Ok(Arc::new(program));
        parse_lockfile_with_vendor_credits(&parser, &file_name, file.as_ref(), &[]).0
    };
    load_compiled_program(program, &permit, read_sample)
        .await?
        .and_then(|read| read)
        .map_err(Into::into)
}

fn lock_ignore_poison<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn compile_readers_in_background() {
    tokio::task::spawn_blocking(|| {
        if let Err(error) = LimitedWasmLockParser::server_readers_wasm() {
            error!(%error, "The built-in reader for lock files failed to compile.");
        }
    });
}

pub(super) fn last_path_part(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub(super) fn is_embedded_package_list(path: &str) -> bool {
    LISTS_IN_PROGRAMS.iter().any(|list| path.ends_with(list))
}

pub(super) fn is_lockfile_or_package_list(path: &str) -> bool {
    let name = last_path_part(path).to_lowercase();
    is_embedded_package_list(path)
        || !is_license_or_manifest(path)
            && BUILT_IN_PATTERNS.iter().any(|pattern| {
                matches_pattern_with_only_star_wildcard(&pattern.to_lowercase(), &name)
            })
}

pub(super) fn is_vendored_package_file(path: &str) -> bool {
    is_license_or_manifest(path) || last_path_part(path) == GO_MODULE_LIST
}

pub(super) fn retain_top_level_lockfiles(
    outputs: &[String],
    sources: &[String],
) -> BTreeSet<String> {
    let paths: Vec<&str> = outputs.iter().chain(sources).map(String::as_str).collect();
    let outputs: HashSet<&str> = outputs.iter().map(String::as_str).collect();
    lock_files_to_read(&paths)
        .into_iter()
        .filter(|path| last_path_part(path) != FLAKE_LOCK)
        .filter(|path| {
            is_source_root_file(path) || is_embedded_package_list(path) && outputs.contains(path)
        })
        .map(str::to_owned)
        .collect()
}

pub(super) fn is_source_root_file(path: &str) -> bool {
    let Some(end) = path.find(['/', '!']) else {
        return true;
    };
    let is_root = |file: &str| !file.contains('/') || file == VENDORED_GO_MODULE_LIST;
    match path[end..].strip_prefix("!/") {
        Some(in_archive) => {
            is_root(in_archive)
                || in_archive
                    .split_once('/')
                    .is_some_and(|(_, file)| is_root(file))
        }
        None => is_root(&path[end + 1..]),
    }
}

fn select_lock_file_reader<'r>(
    readers: &'r [MLockFileParser],
    pname: &str,
    path: &str,
) -> Option<&'r MLockFileParser> {
    let name = last_path_part(path).to_lowercase();
    readers
        .iter()
        .filter(|reader| reader.pname.as_deref().is_none_or(|only| only == pname))
        .filter(|reader| {
            matches_pattern_with_only_star_wildcard(&reader.file_pattern.to_lowercase(), &name)
        })
        .max_by_key(|reader| {
            (
                reader.pname.is_some(),
                reader.file_pattern.len(),
                std::cmp::Reverse(&reader.name),
            )
        })
}

fn pick_lock_file_reader(
    readers: &[MLockFileParser],
    pname: &str,
    path: &str,
) -> Option<LockfileReader> {
    let Some(own) = select_lock_file_reader(readers, pname, path) else {
        return detect_lockfile_ecosystem(path).map(|_| LockfileReader::BuiltIn);
    };
    if own.wasm.is_some() {
        return Some(LockfileReader::UploadedWasm {
            id: own.id,
            revision: own.revision,
        });
    }
    let columns = serde_json::from_value(own.text_settings.clone()?).ok()?;
    Some(LockfileReader::Columns {
        id: own.id,
        revision: own.revision,
        columns: Arc::new(columns),
    })
}

fn add_package_reader_entries(
    readers: &[MLockFileParser],
    files: Vec<LockFileToRead>,
) -> Vec<LockFileToRead> {
    let mut entries = Vec::with_capacity(files.len());
    for file in files {
        let packages = Arc::clone(&file.task_repo_packages);
        let with_own_reader = packages.iter().filter(|(pname, _)| {
            let reader = select_lock_file_reader(readers, pname, &file.path);
            reader.is_some_and(|reader| reader.pname.is_some())
        });
        let own: Vec<LockFileToRead> = with_own_reader
            .map(|(pname, program)| LockFileToRead {
                program_drv_path: Some(program.clone()),
                pname: pname.clone(),
                ..file.clone()
            })
            .collect();
        if own.is_empty() || own.len() < packages.len() {
            entries.push(file);
        }
        entries.extend(own);
    }
    entries
}

fn unread_lockfile_lines(bytes: &[u8], lines: &[u32]) -> String {
    let lines: HashSet<usize> = lines.iter().map(|line| *line as usize).collect();
    let text = String::from_utf8_lossy(bytes);
    let unread: Vec<&str> = text
        .lines()
        .enumerate()
        .filter(|(index, _)| lines.contains(&(index + 1)))
        .map(|(_, line)| line)
        .collect();
    unread.join("\n")
}

fn parse_lockfile_with_vendor_credits(
    parser: &ReaderParser,
    path: &str,
    bytes: &[u8],
    vendored: &[(String, Vec<u8>)],
) -> (Result<LockFileReadResult, LockFileReadError>, String) {
    let mut read = match parser {
        Ok(parser) => parser.parse(last_path_part(path), bytes),
        Err(error) => Err(error.clone()),
    };
    if read
        .as_ref()
        .is_ok_and(|read| read.packages.len() > MAX_PACKAGES_PER_FILE)
    {
        read = Err(TOO_MANY_PACKAGES.to_owned().into());
    }
    let mut unread_text = String::new();
    if let Ok(read) = &mut read {
        unread_text = unread_lockfile_lines(bytes, &read.unread_lines);
        join_vendored_sources_to_packages(&mut read.packages, vendored);
    }
    (read, unread_text)
}

fn stored_size(size: Option<i64>) -> u64 {
    size.and_then(|size| u64::try_from(size).ok())
        .unwrap_or(MAX_REPORTED_FILE_SIZE)
}

pub(super) fn batch_files_by_text_size<'f, T>(
    files: &'f [T],
    texts: impl Fn(&'f T) -> Vec<(&'f [u8], Option<i64>)>,
) -> Vec<&'f [T]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut in_batch: HashSet<&[u8]> = HashSet::new();
    let mut batch_bytes = 0;
    for (index, file) in files.iter().enumerate() {
        let texts = texts(file);
        let bytes_without = |known: &HashSet<&[u8]>| -> u64 {
            let mut counted = HashSet::new();
            texts
                .iter()
                .filter(|(sha256, _)| !known.contains(sha256) && counted.insert(*sha256))
                .map(|(_, size)| stored_size(*size))
                .sum()
        };
        let mut added = bytes_without(&in_batch);
        if index > start && batch_bytes + added > MAX_VENDOR_TEXT_BATCH_BYTES {
            batches.push(&files[start..index]);
            start = index;
            in_batch.clear();
            batch_bytes = 0;
            added = bytes_without(&in_batch);
        }
        batch_bytes += added;
        in_batch.extend(texts.iter().map(|(sha256, _)| sha256));
    }
    if start < files.len() {
        batches.push(&files[start..]);
    }
    batches
}

fn lock_file_text_checksums_and_sizes(uncached: &LockFileNotCached) -> Vec<(&[u8], Option<i64>)> {
    let vendored = uncached.file.vendored.iter();
    vendored
        .map(|file| (file.sha256.as_slice(), file.size))
        .chain([(uncached.file.sha256.as_slice(), uncached.file.size)])
        .collect()
}

fn vendored_files_checksum(vendored: &[VendoredSourceFile]) -> Vec<u8> {
    let mut listed = Vec::new();
    for file in vendored {
        listed.extend_from_slice(file.path.as_bytes());
        listed.push(0);
        listed.extend_from_slice(&file.sha256);
    }
    Algorithm::SHA256.digest(listed).digest_bytes().to_vec()
}

#[derive(Clone)]
struct LockFileNotCached {
    reader: usize,
    same_file_positions: Vec<usize>,
    key: LockFileKey,
    file: LockFileToRead,
    read_timeout_error: Option<String>,
}

impl LockFileNotCached {
    fn earlier_timeout_or(&self, reason: UnreadLockFileReason) -> UnreadLockFileReason {
        let earlier = self.read_timeout_error.clone();
        earlier.map_or(reason, UnreadLockFileReason::ReaderTimedOut)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UnreadLockFileChoice {
    RunUploadedPrograms,
    RunUploadedProgramsIfPermitNotNeeded,
    StopOnUnread,
    UseEarlierResultsOnly,
}

pub(super) type KeptLockFileReadOutcomes = HashMap<LockFileKey, Arc<ParsedLockFile>>;

fn take_ready_file_results(
    files: &[LockFileNotCached],
    usage: &Mutex<ReleaseReadUsage>,
) -> Vec<Arc<ParsedLockFile>> {
    let usage = lock_ignore_poison(usage);
    let ready = files.iter().map_while(|file| {
        let position = file.same_file_positions.first()?;
        let reason = usage.unread_file_reason(*position, file.key.reader)?;
        let is_time_used_up = reason == UnreadLockFileReason::ReleaseTimeUsedUp;
        let parsed = ParsedLockFile::without_packages(match is_time_used_up {
            true => file.earlier_timeout_or(reason),
            false => reason,
        });
        if is_time_used_up && file.key.reader.is_some() {
            let expires = Instant::now() + FAILED_READER_DURATION;
            ParsedLockFileCache::insert(file.key.clone(), Arc::clone(&parsed), Some(expires));
        }
        Some(parsed)
    });
    ready.collect()
}

fn parse_lock_files_not_in_cache(
    parser: &ReaderParser,
    files: &[LockFileNotCached],
    texts: &HashMap<Vec<u8>, Vec<u8>>,
    usage: &Mutex<ReleaseReadUsage>,
) -> Vec<Arc<ParsedLockFile>> {
    let mut vendored: Arc<Vec<VendoredSourceFile>> = Arc::default();
    let mut vendored_texts: Vec<(String, Vec<u8>)> = Vec::new();
    let mut outcomes = Vec::with_capacity(files.len());
    let start = Instant::now();
    for uncached in files {
        if start.elapsed() >= BATCH_PERMIT_HOLD_SECONDS {
            break;
        }
        if let Some(ready) = take_ready_file_results(slice::from_ref(uncached), usage).pop() {
            outcomes.push(ready);
            continue;
        }
        let file = &uncached.file;
        if !Arc::ptr_eq(&vendored, &file.vendored) {
            vendored = Arc::clone(&file.vendored);
            let with_texts = vendored.iter().filter_map(|vendored| {
                Some((vendored.path.clone(), texts.get(&vendored.sha256)?.clone()))
            });
            vendored_texts = with_texts.collect();
        }
        let Some(bytes) = texts.get(&file.sha256) else {
            let gone = UnreadLockFileReason::Failed(TEXT_IS_GONE.to_owned());
            outcomes.push(ParsedLockFile::without_packages(gone));
            continue;
        };
        let file_start = Instant::now();
        let (read, unread_text) =
            parse_lockfile_with_vendor_credits(parser, &file.path, bytes, &vendored_texts);
        let read_time = file_start.elapsed();
        let is_interrupted = read.as_ref().is_err_and(LockFileReadError::is_server_cause);
        let read = read.map_err(|error| match error {
            LockFileReadError::Failed(error) => UnreadLockFileReason::Failed(error),
            LockFileReadError::TimedOut(error) => UnreadLockFileReason::ReaderTimedOut(error),
            LockFileReadError::RunInterrupted(_) | LockFileReadError::CompileStartFailed(_) => {
                uncached.earlier_timeout_or(UnreadLockFileReason::ReaderBusy)
            }
        });
        let is_timed_out = matches!(read, Err(UnreadLockFileReason::ReaderTimedOut(_)));
        let expires =
            (parser.is_err() || is_timed_out).then(|| Instant::now() + FAILED_READER_DURATION);
        let has_all_texts = vendored_texts.len() == vendored.len();
        let parsed = ParsedLockFile::new(read, unread_text);
        {
            let mut usage = lock_ignore_poison(usage);
            usage.add_file_read_time(uncached.key.reader, read_time);
            for position in &uncached.same_file_positions {
                usage.store_file_size_at_position(*position, parsed.totals);
            }
        }
        if !is_interrupted {
            if has_all_texts || expires.is_some() {
                ParsedLockFileCache::insert(uncached.key.clone(), Arc::clone(&parsed), expires);
            } else {
                ParsedLockFileCache::remove(&uncached.key);
            }
        }
        outcomes.push(parsed);
    }
    outcomes
}

async fn load_group_texts_by_checksum<C: ConnectionTrait>(
    db: &C,
    files: &[LockFileNotCached],
) -> Result<HashMap<Vec<u8>, Vec<u8>>, DbErr> {
    let checksums: HashSet<&[u8]> = files
        .iter()
        .flat_map(lock_file_text_checksums_and_sizes)
        .map(|(sha256, _)| sha256)
        .collect();
    let checksums = checksums.into_iter().map(<[u8]>::to_vec).collect();
    load_file_texts_by_sha256(db, checksums).await
}

pub(super) async fn run_blocking_and_map_panic<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, DbErr> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| DbErr::Custom(error.to_string()))
}

pub async fn load_release_lock_packages<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    files: Vec<LockFileToRead>,
    limits: ReleaseReadLimits,
) -> Result<Vec<ReadLockFile>, DbErr> {
    let choice = UnreadLockFileChoice::RunUploadedPrograms;
    let mut reads = LockFileReadState::new(project, limits, choice, HashMap::new());
    let lock_packages = reads.load_release_lock_files(db, files).await?;
    Ok(lock_packages.unwrap_or_default())
}

fn drop_covered_and_mark_excess_lock_files(
    readers: &[MLockFileParser],
    read_lists: &[ReadLockFile],
    in_subfolders: Vec<LockFileToRead>,
) -> Vec<LockFileToRead> {
    let mut by_program: HashMap<String, (CoveredEcosystems, usize)> = HashMap::new();
    for lock_file in read_lists {
        if let Some(program) = lock_file.0.program_drv_path.clone() {
            by_program.entry(program).or_default().0.add(lock_file);
        }
    }
    let mut needed = Vec::with_capacity(in_subfolders.len());
    for mut file in in_subfolders {
        let program = file.program_drv_path.clone().unwrap_or_default();
        let (covered, asked) = by_program.entry(program).or_default();
        let own_reader = select_lock_file_reader(readers, &file.pname, &file.path);
        if !file.has_saved_answer && !covered.is_needed(&file.path, own_reader.is_some()) {
            continue;
        }
        if own_reader.is_none() {
            let is_asked = !file.asked_in_summary && !is_non_product_folder(&file.path);
            *asked += usize::from(is_asked);
            let is_above_limit = !is_asked || *asked > MAX_FILES_ASKED_PER_PACKAGE;
            if is_above_limit && !file.has_saved_answer {
                file.unread_reason = Some(UnreadLockFileReason::TooManyFiles);
            }
        }
        needed.push(file);
    }
    needed
}

fn group_lock_files_by_reader(files: &mut [LockFileNotCached]) -> Vec<&[LockFileNotCached]> {
    files.sort_by_key(|file| (file.reader, file.read_timeout_error.is_some()));
    let per_group = files.len().div_ceil(LOCK_FILE_GROUPS_READ_AT_ONCE);
    let same_reader = files.chunk_by(|file, next| file.reader == next.reader);
    same_reader
        .flat_map(|files| match files[0].key.reader {
            Some(_) => files.chunks(files.len()),
            None => files.chunks(per_group),
        })
        .flat_map(|files| batch_files_by_text_size(files, lock_file_text_checksums_and_sizes))
        .collect()
}

fn mark_lockfiles_over_limit(outcomes: &mut [Arc<ParsedLockFile>], usage: &mut ReleaseReadUsage) {
    for (position, outcome) in outcomes.iter_mut().enumerate() {
        let may_have_packages = !matches!(
            &outcome.read,
            Err(UnreadLockFileReason::NoReader
                | UnreadLockFileReason::TooLarge
                | UnreadLockFileReason::TooManyFiles
                | UnreadLockFileReason::TooManyPackages)
        );
        if may_have_packages && !usage.add_file_size_if_fits(position) {
            *outcome = ParsedLockFile::without_packages(UnreadLockFileReason::TooManyPackages);
        }
    }
}

pub(super) struct LockFileReadState {
    project: ProjectId,
    usage: Arc<Mutex<ReleaseReadUsage>>,
    choice: UnreadLockFileChoice,
    release_guard: Option<ReleaseReadGuard>,
    read_mutex: AsyncMutex<()>,
    outcomes: KeptLockFileReadOutcomes,
}

impl LockFileReadState {
    pub(super) fn new(
        project: ProjectId,
        limits: ReleaseReadLimits,
        choice: UnreadLockFileChoice,
        outcomes: KeptLockFileReadOutcomes,
    ) -> Self {
        Self {
            project,
            usage: Arc::new(Mutex::new(ReleaseReadUsage::new(limits))),
            choice,
            release_guard: None,
            read_mutex: AsyncMutex::default(),
            outcomes,
        }
    }

    pub(super) fn into_kept_reads_and_guard(
        self,
    ) -> (KeptLockFileReadOutcomes, Option<ReleaseReadGuard>) {
        (self.outcomes, self.release_guard)
    }

    pub(super) async fn load_release_lock_files<C: ConnectionTrait>(
        &mut self,
        db: &C,
        files: Vec<LockFileToRead>,
    ) -> Result<Option<Vec<ReadLockFile>>, DbErr> {
        if files.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let readers = project_lock_reader_query_without_wasm(self.project)
            .order_by_asc(CLockFileParser::Id)
            .all(db)
            .await?;
        let (in_subfolders, others): (Vec<_>, Vec<_>) =
            files.into_iter().partition(|file| file.in_subfolder);
        let others = add_package_reader_entries(&readers, others);
        let Some(mut lock_packages) = self.load_lock_packages(db, &readers, others).await? else {
            return Ok(None);
        };
        let needed =
            drop_covered_and_mark_excess_lock_files(&readers, &lock_packages, in_subfolders);
        let Some(in_subfolders) = self.load_lock_packages(db, &readers, needed).await? else {
            return Ok(None);
        };
        lock_packages.extend(in_subfolders);
        Ok(Some(lock_packages))
    }

    fn reuse_finished_read(
        &mut self,
        key: &LockFileKey,
        positions: &[usize],
    ) -> Option<Arc<ParsedLockFile>> {
        let kept = self.outcomes.get(key).cloned();
        let parsed = kept.or_else(|| ParsedLockFileCache::get(key))?;
        let mut usage = lock_ignore_poison(&self.usage);
        for position in positions {
            usage.store_file_size_at_position(*position, parsed.totals);
        }
        self.outcomes.insert(key.clone(), Arc::clone(&parsed));
        Some(parsed)
    }

    async fn wait_for_release_guard(&mut self) -> bool {
        if self.release_guard.is_none() {
            let project = self.project.into_inner();
            let guard = match self.choice {
                UnreadLockFileChoice::RunUploadedProgramsIfPermitNotNeeded => {
                    ReleaseReadGuard::try_acquire(project)
                }
                _ => ReleaseReadGuard::acquire(project).await,
            };
            self.release_guard = guard.ok();
        }
        self.release_guard.is_some()
    }

    async fn load_lock_packages<C: ConnectionTrait>(
        &mut self,
        db: &C,
        readers: &[MLockFileParser],
        files: Vec<LockFileToRead>,
    ) -> Result<Option<Vec<ReadLockFile>>, DbErr> {
        lock_ignore_poison(&self.usage).start_file_list();
        let mut keys: Vec<Result<LockFileKey, UnreadLockFileReason>> = Vec::new();
        let mut used_readers: Vec<LockfileReader> = Vec::new();
        let mut uncached: Vec<LockFileNotCached> = Vec::new();
        let mut uncached_index_by_key: HashMap<LockFileKey, usize> = HashMap::new();
        let mut checksums: HashMap<usize, Vec<u8>> = HashMap::new();
        for (position, file) in files.iter().enumerate() {
            if let Some(reason) = &file.unread_reason {
                keys.push(Err(reason.clone()));
                continue;
            }
            let Some(reader) = pick_lock_file_reader(readers, &file.pname, &file.path) else {
                keys.push(Err(UnreadLockFileReason::NoReader));
                continue;
            };
            let vendored_files = checksums
                .entry(Arc::as_ptr(&file.vendored).addr())
                .or_insert_with(|| vendored_files_checksum(&file.vendored));
            let key = LockFileKey {
                sha256: file.sha256.clone(),
                file_name: last_path_part(&file.path).to_owned(),
                reader: reader.id_and_revision(),
                vendored_files: vendored_files.clone(),
            };
            keys.push(Ok(key.clone()));
            if let Some(&same_file) = uncached_index_by_key.get(&key) {
                uncached[same_file].same_file_positions.push(position);
                continue;
            }
            if self.reuse_finished_read(&key, &[position]).is_some() {
                continue;
            }
            let same_reader = used_readers
                .iter()
                .position(|other| other.id_and_revision() == key.reader);
            let reader = same_reader.unwrap_or_else(|| {
                used_readers.push(reader);
                used_readers.len() - 1
            });
            uncached_index_by_key.insert(key.clone(), uncached.len());
            uncached.push(LockFileNotCached {
                reader,
                same_file_positions: vec![position],
                read_timeout_error: ParsedLockFileCache::read_timeout_error(&key),
                key,
                file: file.clone(),
            });
        }

        let needs_program = |file: &LockFileNotCached| used_readers[file.reader].is_user_uploaded();
        if uncached.iter().any(needs_program) {
            let may_run = match self.choice {
                UnreadLockFileChoice::StopOnUnread => return Ok(None),
                UnreadLockFileChoice::UseEarlierResultsOnly => false,
                UnreadLockFileChoice::RunUploadedPrograms
                | UnreadLockFileChoice::RunUploadedProgramsIfPermitNotNeeded => {
                    self.wait_for_release_guard().await
                }
            };
            uncached.retain(|file| {
                if !needs_program(file) {
                    return true;
                }
                let positions = &file.same_file_positions;
                if self.reuse_finished_read(&file.key, positions).is_some() {
                    return false;
                }
                if !may_run {
                    let reason = file.earlier_timeout_or(UnreadLockFileReason::ReaderBusy);
                    let unread = ParsedLockFile::without_packages(reason);
                    self.outcomes.insert(file.key.clone(), unread);
                }
                may_run
            });
        }

        let reads: Vec<_> = group_lock_files_by_reader(&mut uncached)
            .into_iter()
            .map(|group| self.read_lock_group(db, &used_readers[group[0].reader], group))
            .collect();
        let read: Vec<Vec<Arc<ParsedLockFile>>> = stream::iter(reads)
            .buffered(LOCK_FILE_GROUPS_READ_AT_ONCE)
            .try_collect()
            .await?;
        let read_keys = uncached.into_iter().map(|file| file.key);
        self.outcomes
            .extend(read_keys.zip(read.into_iter().flatten()));
        let mut parsed: Vec<Arc<ParsedLockFile>> = keys
            .into_iter()
            .map(|key| match key {
                Ok(key) => Arc::clone(&self.outcomes[&key]),
                Err(reason) => ParsedLockFile::without_packages(reason),
            })
            .collect();
        mark_lockfiles_over_limit(&mut parsed, &mut lock_ignore_poison(&self.usage));

        let lock_packages = files.into_iter().zip(parsed).map(|(file, parsed)| {
            let lock_file = LockFileAndProgram {
                in_subfolder: file.in_subfolder,
                reader_configured: select_lock_file_reader(readers, &file.pname, &file.path)
                    .is_some(),
                path: file.path,
                sha256: hex_text(&file.sha256),
                program_drv_path: file.program_drv_path,
                unread_lines_text: parsed.unread_lines_text.clone(),
            };
            (lock_file, parsed.read.clone())
        });
        Ok(Some(lock_packages.collect()))
    }

    async fn read_lock_group<C: ConnectionTrait>(
        &self,
        db: &C,
        reader: &LockfileReader,
        files: &[LockFileNotCached],
    ) -> Result<Vec<Arc<ParsedLockFile>>, DbErr> {
        let columns = match reader {
            LockfileReader::UploadedWasm { id, revision } => {
                let read = self.read_lock_group_with_uploaded_program(db, *id, *revision, files);
                return read.await;
            }
            LockfileReader::Columns { columns, .. } => Some(columns),
            LockfileReader::BuiltIn => None,
        };
        let sizes: HashMap<&[u8], u64> = files
            .iter()
            .flat_map(lock_file_text_checksums_and_sizes)
            .map(|(sha256, size)| (sha256, stored_size(size)))
            .collect();
        let memory = reserve_file_text_memory(sizes.values().sum()).await?;
        let texts = Arc::new((load_group_texts_by_checksum(db, files).await?, memory));
        let mut outcomes = Vec::with_capacity(files.len());
        loop {
            outcomes.extend(take_ready_file_results(
                &files[outcomes.len()..],
                &self.usage,
            ));
            let rest = files[outcomes.len()..].to_vec();
            if rest.is_empty() {
                return Ok(outcomes);
            }
            let texts = Arc::clone(&texts);
            let usage = Arc::clone(&self.usage);
            let columns = columns.cloned();
            let permit = wait_for_builtin_reader_permit().await;
            let permit = permit.map_err(|error| DbErr::Custom(error.to_string()))?;
            let read = run_blocking_and_map_panic(move || {
                let _permit = permit;
                let parser: ReaderParser = match columns {
                    Some(columns) => Ok(columns),
                    None => LimitedWasmLockParser::server_readers_wasm()
                        .map(|readers| readers as Arc<dyn LockFileParser>),
                };
                parse_lock_files_not_in_cache(&parser, &rest, &texts.0, &usage)
            });
            outcomes.extend(read.await?);
        }
    }

    async fn wait_for_run_permit(&self) -> Option<ProjectRunPermit> {
        let may_wait = self.choice == UnreadLockFileChoice::RunUploadedPrograms
            && !lock_ignore_poison(&self.usage).skip_remaining_program_files;
        let permit = match may_wait {
            true => ProjectRunPermit::acquire(self.project.into_inner())
                .await
                .ok(),
            false => None,
        };
        lock_ignore_poison(&self.usage).skip_remaining_program_files |= permit.is_none();
        permit
    }

    async fn read_lock_group_with_uploaded_program<C: ConnectionTrait>(
        &self,
        db: &C,
        id: LockFileParserId,
        revision: i32,
        files: &[LockFileNotCached],
    ) -> Result<Vec<Arc<ParsedLockFile>>, DbErr> {
        let _only_group = self.read_mutex.lock().await;
        let mut previous_compiled_program_and_texts = None;
        let mut texts_loaded_once = false;
        let mut outcomes = Vec::with_capacity(files.len());
        loop {
            outcomes.extend(take_ready_file_results(
                &files[outcomes.len()..],
                &self.usage,
            ));
            let rest = files[outcomes.len()..].to_vec();
            if rest.is_empty() {
                return Ok(outcomes);
            }
            let renewed = ProjectRunPermit::try_acquire(self.project.into_inner()).ok();
            let permit = match renewed {
                Some(permit) => Some(permit),
                None => {
                    previous_compiled_program_and_texts = None;
                    self.wait_for_run_permit().await
                }
            };
            let Some(permit) = permit else {
                outcomes.extend(rest.iter().map(|file| {
                    let reason = file.earlier_timeout_or(UnreadLockFileReason::ReaderBusy);
                    ParsedLockFile::without_packages(reason)
                }));
                return Ok(outcomes);
            };
            let usage = Arc::clone(&self.usage);
            let (compiled, texts) = match previous_compiled_program_and_texts.take() {
                Some(previous) => previous,
                None => {
                    let start = Instant::now();
                    let compiled = get_or_compile_program(db, id, revision, &permit).await?;
                    let texts = load_group_texts_by_checksum(db, &rest).await?;
                    if texts_loaded_once {
                        lock_ignore_poison(&usage)
                            .add_file_read_time(Some((id, revision)), start.elapsed());
                    }
                    texts_loaded_once = true;
                    (compiled, Arc::new(texts))
                }
            };
            previous_compiled_program_and_texts = Some((compiled.clone(), Arc::clone(&texts)));
            let read = permit.run_uploaded_program_with_cancel(move |cancel| {
                let parser: ReaderParser = compiled.map(|program| {
                    Arc::new(program.with_stop_signal(cancel)) as Arc<dyn LockFileParser>
                });
                parse_lock_files_not_in_cache(&parser, &rest, &texts, &usage)
            });
            let read = read
                .await
                .map_err(|error| DbErr::Custom(error.to_string()))?;
            outcomes.extend(read);
        }
    }
}

#[cfg(test)]
mod tests {
    use gradient_sbom::{KNOWN_LOCK_FILES, LockFilePackage};
    use sea_orm::DatabaseConnection;

    use super::*;

    fn reader(name: &str, file_pattern: &str, pname: Option<&str>) -> MLockFileParser {
        MLockFileParser {
            id: LockFileParserId::now_v7(),
            project: ProjectId::now_v7(),
            name: name.into(),
            file_pattern: file_pattern.into(),
            pname: pname.map(str::to_owned),
            revision: 1,
            text_settings: Some(serde_json::json!({
                "separator": "whitespace",
                "columns": ["name", "version"],
            })),
            wasm: None,
            managed: false,
        }
    }

    fn picked(readers: &[MLockFileParser], pname: &str, path: &str) -> Option<String> {
        match pick_lock_file_reader(readers, pname, path)? {
            LockfileReader::Columns { id, .. } => readers
                .iter()
                .find(|reader| reader.id == id)
                .map(|reader| reader.name.clone()),
            LockfileReader::UploadedWasm { .. } => Some("program".into()),
            LockfileReader::BuiltIn => Some("built in".into()),
        }
    }

    #[test]
    fn the_reader_of_the_package_wins_then_the_longest_pattern_then_the_name() {
        let readers = [
            reader("b", "*.lock", None),
            reader("a", "*.lock", None),
            reader("long", "Cargo.lock", None),
            reader("tool", "*.lock", Some("tool")),
        ];
        for (pname, path, expected) in [
            ("tool", "src/Cargo.lock", Some("tool")),
            ("other", "src/cargo.lock", Some("long")),
            ("other", "src/poetry.lock", Some("a")),
            ("other", "src/package-lock.json", Some("built in")),
            ("other", "src/deps.txt", None),
        ] {
            let found = picked(&readers, pname, path);
            assert_eq!(found.as_deref(), expected, "{pname} {path}");
        }
    }

    struct ReturnsText(Result<usize, LockFileReadError>);

    impl LockFileParser for ReturnsText {
        fn parse(&self, _: &str, _: &[u8]) -> Result<LockFileReadResult, LockFileReadError> {
            let packages = vec![LockFilePackage::default(); self.0.clone()?];
            Ok(LockFileReadResult {
                packages,
                ..Default::default()
            })
        }
    }

    fn uncached_file(reader: Option<LockFileParserId>, error: Option<&str>) -> LockFileNotCached {
        let sha256 = LockFileParserId::now_v7().to_string().into_bytes();
        LockFileNotCached {
            reader: 0,
            same_file_positions: vec![0],
            key: LockFileKey {
                sha256: sha256.clone(),
                file_name: "own.lock".into(),
                reader: reader.map(|id| (id, 1)),
                vendored_files: Vec::new(),
            },
            file: LockFileToRead {
                sha256,
                ..Default::default()
            },
            read_timeout_error: error.map(str::to_owned),
        }
    }

    fn read_once(outcome: Result<usize, LockFileReadError>) -> (Arc<ParsedLockFile>, bool) {
        let file = uncached_file(None, None);
        let key = file.key.clone();
        let usage = Mutex::new(ReleaseReadUsage::new(ReleaseReadLimits::default()));
        let texts = HashMap::from([(key.sha256.clone(), b"text".to_vec())]);
        let parser: ReaderParser = Ok(Arc::new(ReturnsText(outcome)));
        let mut outcomes = parse_lock_files_not_in_cache(&parser, &[file], &texts, &usage);
        (outcomes.remove(0), ParsedLockFileCache::get(&key).is_some())
    }

    #[test]
    fn files_that_timed_out_before_are_read_last_and_keep_their_error_without_a_new_run() {
        let reader = LockFileParserId::now_v7();
        let mut files = [
            uncached_file(Some(reader), Some("too long")),
            uncached_file(Some(reader), None),
        ];
        let groups = group_lock_files_by_reader(&mut files);
        let earlier_errors = groups.concat();
        let earlier_errors = earlier_errors
            .iter()
            .map(|file| file.read_timeout_error.as_deref());
        assert!(earlier_errors.eq([None, Some("too long")]));

        let mut usage = ReleaseReadUsage::new(ReleaseReadLimits::default());
        usage.add_file_read_time(
            Some((reader, 1)),
            ReleaseReadLimits::default().max_read_time,
        );
        let read = take_ready_file_results(&files, &Mutex::new(usage));
        let reasons: Vec<_> = read.iter().map(|file| file.read.clone()).collect();
        let timed_out = UnreadLockFileReason::ReaderTimedOut("too long".into());
        assert_eq!(
            reasons,
            [Err(UnreadLockFileReason::ReleaseTimeUsedUp), Err(timed_out)]
        );
    }

    #[test]
    fn only_an_interruption_or_a_failed_compiler_start_is_not_kept() {
        let text = || "The run was cancelled.".to_owned();
        for (error, expected, expected_kept) in [
            (
                LockFileReadError::RunInterrupted(text()),
                UnreadLockFileReason::ReaderBusy,
                false,
            ),
            (
                LockFileReadError::CompileStartFailed(text()),
                UnreadLockFileReason::ReaderBusy,
                false,
            ),
            (
                LockFileReadError::TimedOut(text()),
                UnreadLockFileReason::ReaderTimedOut(text()),
                true,
            ),
            (
                LockFileReadError::Failed(text()),
                UnreadLockFileReason::Failed(text()),
                true,
            ),
        ] {
            let (outcome, is_kept) = read_once(Err(error));
            assert_eq!(outcome.read, Err(expected));
            assert_eq!(is_kept, expected_kept);
        }
        assert!(read_once(Ok(2)).1);
    }

    #[test]
    fn an_interrupted_run_after_an_earlier_timeout_keeps_the_timeout() {
        for error in [
            LockFileReadError::RunInterrupted("stopped".into()),
            LockFileReadError::CompileStartFailed("not started".into()),
        ] {
            let file = uncached_file(None, Some("too long"));
            let key = file.key.clone();
            let usage = Mutex::new(ReleaseReadUsage::new(ReleaseReadLimits::default()));
            let texts = HashMap::from([(key.sha256.clone(), b"text".to_vec())]);
            let read = parse_lock_files_not_in_cache(&Err(error), &[file], &texts, &usage);
            let timed_out = UnreadLockFileReason::ReaderTimedOut("too long".into());
            assert_eq!(read[0].read, Err(timed_out));
            assert!(
                ParsedLockFileCache::get(&key).is_none(),
                "the next request reads it"
            );
        }
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_read_now_keeps_its_earlier_timeout() {
        let mut program = reader("endless", "own.lock", None);
        (program.text_settings, program.wasm) = (None, Some(Vec::new()));
        let project = program.project;
        let read = async |choice, earlier: Option<&str>| {
            let file = uncached_file(Some(program.id), None);
            if let Some(error) = earlier {
                let key = LockFileKey {
                    vendored_files: vendored_files_checksum(&[]),
                    ..file.key
                };
                let reason = UnreadLockFileReason::ReaderTimedOut(error.to_owned());
                let timed_out = ParsedLockFile::without_packages(reason);
                ParsedLockFileCache::insert(key, timed_out, Some(Instant::now()));
            }
            let file = LockFileToRead {
                path: "src/own.lock".into(),
                ..file.file
            };
            let limits = ReleaseReadLimits::default();
            let mut state = LockFileReadState::new(project, limits, choice, HashMap::new());
            let no_database = DatabaseConnection::default();
            let readers = slice::from_ref(&program);
            let files = state.load_lock_packages(&no_database, readers, vec![file]);
            let mut files = files.await.expect("no query").expect("a result");
            files.remove(0).1.expect_err("the file is not read")
        };
        let assert_kept = async |choice, name: &str| {
            let first = read(choice, None).await;
            assert_eq!(first, UnreadLockFileReason::ReaderBusy, "{name}");
            let timed_out = UnreadLockFileReason::ReaderTimedOut("too long".into());
            assert_eq!(read(choice, Some("too long")).await, timed_out, "{name}");
        };

        let earlier_results = UnreadLockFileChoice::UseEarlierResultsOnly;
        assert_kept(earlier_results, "the page after an undo").await;
        let do_not_wait = UnreadLockFileChoice::RunUploadedProgramsIfPermitNotNeeded;
        let other_release = ReleaseReadGuard::acquire(project.into_inner()).await;
        assert_kept(do_not_wait, "another release reads").await;
        drop(other_release);
        let other_program = ProjectRunPermit::acquire(ProjectId::now_v7().into_inner()).await;
        assert_kept(do_not_wait, "another program runs").await;
        drop(other_program);
    }

    #[test]
    fn an_interrupted_compile_is_kept_and_is_no_refusal_of_the_program() {
        let text = || "The reason.".to_owned();
        for (error, is_kept, is_refused) in [
            (LockFileReadError::RunInterrupted(text()), true, false),
            (LockFileReadError::CompileStartFailed(text()), false, false),
            (LockFileReadError::TimedOut(text()), true, true),
            (LockFileReadError::Failed(text()), true, true),
        ] {
            let id = LockFileParserId::now_v7();
            let kept_from = Instant::now() + FAILED_READER_DURATION;
            let used = cache_compiled_program(Some((id, 1)), Err(error.clone()));
            assert_eq!(used.err(), Some(error.clone()));
            let kept_until = Instant::now() + FAILED_READER_DURATION;
            let expires = {
                let mut programs = lock_ignore_poison(&COMPILED_PROGRAM_CACHE);
                let kept = programs.get(&Some((id, 1))).and_then(Result::err);
                assert_eq!(kept, is_kept.then(|| error.clone()));
                programs.get_expires_at(&Some((id, 1)))
            };
            let ends_in_time =
                expires.is_some_and(|expires| (kept_from..=kept_until).contains(&expires));
            assert_eq!(ends_in_time, is_kept, "{error:?}");
            let refused = compile_refusal_reason(id, 1);
            assert_eq!(refused, is_refused.then(text), "{error:?}");
        }
    }

    #[test]
    fn an_interrupted_compile_keeps_the_known_refusal_of_the_same_revision() {
        let interrupted = || LockFileReadError::RunInterrupted("stopped".into());
        for refusal in [
            LockFileReadError::Failed("no function \"parse\"".into()),
            LockFileReadError::TimedOut("too long".into()),
        ] {
            let id = LockFileParserId::now_v7();
            let expired = Some(Instant::now());
            lock_ignore_poison(&COMPILED_PROGRAM_CACHE).insert(
                Some((id, 1)),
                Err(refusal.clone()),
                1,
                expired,
            );
            let used = cache_compiled_program(Some((id, 1)), Err(interrupted()));
            assert_eq!(used.err(), Some(refusal.clone()));
            let kept = lock_ignore_poison(&COMPILED_PROGRAM_CACHE).get(&Some((id, 1)));
            assert_eq!(kept.and_then(Result::err), Some(refusal.clone()));
            let reason = compile_refusal_reason(id, 1);
            assert_eq!(reason, Some(refusal.to_string()));

            let other_revision = cache_compiled_program(Some((id, 2)), Err(interrupted()));
            assert_eq!(other_revision.err(), Some(interrupted()));
            assert_eq!(compile_refusal_reason(id, 2), None);
        }
    }

    #[test]
    fn a_read_that_is_not_kept_removes_the_earlier_timeout_unless_it_was_interrupted() {
        for (outcome, keeps_timeout) in [
            (Ok(2), false),
            (
                Err(LockFileReadError::RunInterrupted("stopped".into())),
                true,
            ),
        ] {
            let mut file = uncached_file(None, Some("too long"));
            file.file.vendored = Arc::new(vec![VendoredSourceFile {
                path: "without a stored text".into(),
                sha256: Vec::new(),
                size: None,
            }]);
            let key = file.key.clone();
            let timed_out = UnreadLockFileReason::ReaderTimedOut("too long".into());
            let timed_out = ParsedLockFile::without_packages(timed_out);
            ParsedLockFileCache::insert(key.clone(), timed_out, Some(Instant::now()));

            let usage = Mutex::new(ReleaseReadUsage::new(ReleaseReadLimits::default()));
            let texts = HashMap::from([(key.sha256.clone(), b"text".to_vec())]);
            let is_read = outcome.is_ok();
            let parser: ReaderParser = Ok(Arc::new(ReturnsText(outcome)));
            let read = parse_lock_files_not_in_cache(&parser, &[file], &texts, &usage);
            assert_eq!(read[0].read.is_ok(), is_read);
            assert!(ParsedLockFileCache::get(&key).is_none());
            let earlier = ParsedLockFileCache::read_timeout_error(&key);
            assert_eq!(earlier.is_some(), keeps_timeout, "{earlier:?}");
        }
    }

    #[test]
    fn unread_files_after_the_package_limit_are_above_the_limit() {
        use UnreadLockFileReason::{NoReader, ReaderBusy, ReleaseTimeUsedUp, TooManyPackages};
        let mut usage = ReleaseReadUsage::new(ReleaseReadLimits {
            max_packages: 3,
            ..Default::default()
        });
        let two_packages = || {
            Ok(LockFileReadResult {
                packages: vec![LockFilePackage::default(); 2],
                ..Default::default()
            })
        };
        let reads = [
            two_packages(),
            Err(ReaderBusy),
            Err(ReleaseTimeUsedUp),
            two_packages(),
            Err(ReaderBusy),
            Err(ReleaseTimeUsedUp),
            Err(NoReader),
        ];
        let mut outcomes = reads.map(|read| ParsedLockFile::new(read, String::new()));
        for position in [0, 3] {
            usage.store_file_size_at_position(position, outcomes[position].totals);
        }
        mark_lockfiles_over_limit(&mut outcomes, &mut usage);
        let reasons = outcomes.map(|outcome| outcome.read.clone().err());
        assert_eq!(
            reasons,
            [
                None,
                Some(ReaderBusy),
                Some(ReleaseTimeUsedUp),
                Some(TooManyPackages),
                Some(TooManyPackages),
                Some(TooManyPackages),
                Some(NoReader),
            ]
        );
    }

    #[test]
    fn only_a_refused_program_is_not_the_cause_of_the_server() {
        let text = || "The reason.".to_owned();
        for (error, expected) in [
            (LockFileReadError::RunInterrupted(text()), true),
            (LockFileReadError::CompileStartFailed(text()), true),
            (LockFileReadError::TimedOut(text()), false),
            (LockFileReadError::Failed(text()), false),
        ] {
            let error = UploadedProgramCheckError::from(error);
            assert_eq!(error.is_server_cause(), expected, "{error:?}");
        }
    }

    #[test]
    fn the_refusal_reason_of_a_program_has_no_login() {
        let id = LockFileParserId::now_v7();
        let error = "No access to https://jane:secret@example.com/a?token=b".to_owned();
        lock_ignore_poison(&COMPILED_PROGRAM_CACHE).insert(
            Some((id, 1)),
            Err(LockFileReadError::Failed(error)),
            1,
            None,
        );
        let reason = compile_refusal_reason(id, 1).expect("a reason");
        assert!(reason.starts_with("No access to https://example.com/a"));
        assert!(!reason.contains("secret"), "{reason}");
    }

    #[test]
    fn a_file_with_too_many_packages_is_refused_for_every_kind_of_reader() {
        let (outcome, _) = read_once(Ok(MAX_PACKAGES_PER_FILE + 1));
        let too_many = UnreadLockFileReason::Failed(TOO_MANY_PACKAGES.to_owned());
        assert_eq!(outcome.read, Err(too_many));
        assert!(read_once(Ok(MAX_PACKAGES_PER_FILE)).0.read.is_ok());
    }

    #[test]
    fn a_reader_with_damaged_settings_does_not_fall_back_to_the_built_in_one() {
        let mut damaged = reader("damaged", "Cargo.lock", None);
        damaged.text_settings = None;
        assert_eq!(picked(&[damaged.clone()], "tool", "src/Cargo.lock"), None);
        damaged.wasm = Some(Vec::new());
        let program = picked(&[damaged], "tool", "src/Cargo.lock");
        assert_eq!(program.as_deref(), Some("program"));
    }

    #[test]
    fn workers_send_every_lock_file_that_the_server_can_read() {
        for (pattern, _) in KNOWN_LOCK_FILES {
            let path = match pattern {
                ".dep-v0" | ".go.buildinfo" => format!("out/bin/tool!/{pattern}"),
                _ => format!("src/{}", pattern.replace('*', "-dev")),
            };
            assert!(is_lockfile_or_package_list(&path), "{path}");
        }
    }

    #[test]
    fn only_lock_files_of_the_source_root_are_read() {
        for (path, expected) in [
            ("Cargo.lock", true),
            ("src/Cargo.lock", true),
            ("src/vendor/modules.txt", true),
            ("src!/hello-1.0/Cargo.lock", true),
            ("src!/hello-1.0/vendor/modules.txt", true),
            ("src/tests/Cargo.lock", false),
            ("src!/hello-1.0/tests/Cargo.lock", false),
        ] {
            assert_eq!(is_source_root_file(path), expected, "{path}");
        }
    }

    #[test]
    fn a_flake_lock_is_never_a_package_list() {
        let sources = ["src/flake.lock".to_owned(), "src/Cargo.lock".to_owned()];
        let retained = retain_top_level_lockfiles(&[], &sources);
        assert_eq!(retained, BTreeSet::from(["src/Cargo.lock".to_owned()]));
    }

    #[test]
    fn the_package_list_of_a_program_counts_only_in_an_output() {
        let list = ["out/bin/rg!/.dep-v0".to_owned()];
        assert_eq!(retain_top_level_lockfiles(&list, &[]).len(), 1);
        assert!(retain_top_level_lockfiles(&[], &list).is_empty());
    }

    #[test]
    fn files_are_split_before_their_texts_are_above_the_limit() {
        const MIB: i64 = 1024 * 1024;
        let files = [
            (vec![1], Some(100 * MIB)),
            (vec![1], Some(100 * MIB)),
            (vec![2], Some(20 * MIB)),
            (vec![3], Some(20 * MIB)),
            (vec![4], Some(200 * MIB)),
            (vec![5], None),
        ];
        let batches = batch_files_by_text_size(&files, |(sha256, size): &(Vec<u8>, _)| {
            vec![(sha256.as_slice(), *size)]
        });
        let lengths: Vec<usize> = batches.iter().map(|batch| batch.len()).collect();
        assert_eq!(lengths, [3, 1, 1, 1]);
    }

    #[test]
    fn unread_lines_keep_their_text() {
        assert_eq!(unread_lockfile_lines(b"a\nb\r\nc", &[2, 3, 9]), "b\nc");
    }
}
