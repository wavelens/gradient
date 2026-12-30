/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod archives;
mod bundled_packages;
mod file_format;
mod patterns;
mod read_embedded_package_versions;
mod split_file_report;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use gradient_sbom::{is_archive_file, license_and_author_from_manifest, shorten_text_with_hash};
use gradient_wire::constants::MAX_REPORTED_FILE_SIZE;
use gradient_wire::messages::MAX_PROTO_BATCH_BYTES;
use gradient_wire::types::{
    LockOrLicenseFile, OutputFile, OutputFileReport, StepResult, StorePathReadResult,
};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use walkdir::WalkDir;

use self::archives::{
    ArchiveFile, ArchiveReadAllowance, archive_member_path, visit_matching_texts,
};
use self::bundled_packages::{ecosystem_from_file_path, is_package_archive};
use self::file_format::{ArchiveFormat, DetectedFileKind, FileBlockSearch, to_nix_store_path};
use self::patterns::{FileNamePatterns, TextFileKeepOrder, is_pnpm_file_path};
use self::read_embedded_package_versions::{
    CompiledProgram, LimitedReadCache, read_compiled_program,
};
use self::split_file_report::split_report_by_byte_budget;
use super::compute::{RunningComputeJob, Step};
use super::failure::BuildError;
use super::hash::{hash_nar_until_cancelled, run_blocking_with_cancel};
use super::output_names::{MAX_PATH_BYTES, decode_file_name, make_paths_unique};

const MAX_REPORTED_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_REPORTED_SKIPPED_PATHS: usize = 10_000;
const MAX_REPORTED_SKIPPED_PATH_BYTES: usize = 4 * 1024 * 1024;
const SHORT_HASH_BYTES: usize = 8;
const PACKAGE_JSON: &str = "package.json";
const MAX_PACKAGE_JSON_BYTES: u64 = 1024 * 1024;

pub(super) struct ReadOutputFiles {
    pub(super) patterns: Vec<String>,
}

#[async_trait]
impl Step for ReadOutputFiles {
    async fn run(&self, job: &mut RunningComputeJob<'_>) -> Result<()> {
        for store_path in job.read_output_paths() {
            job.abort.check()?;
            let location = job.readable_output_path(&store_path).await?;
            let report = read_matching_files_from_store_path(&location, &self.patterns)
                .await
                .map_err(BuildError::transient)?;
            for piece in split_report_by_byte_budget(report, MAX_PROTO_BATCH_BYTES) {
                job.updater
                    .report_step_result(StepResult::OutputFiles(vec![piece]))
                    .await?;
            }
        }
        Ok(())
    }
}

pub(crate) async fn read_matching_files_from_store_path(
    store_path: &Path,
    patterns: &[String],
) -> Result<OutputFileReport> {
    let location = store_path.to_path_buf();
    let patterns = FileNamePatterns::new(patterns);
    run_blocking_with_cancel(move |cancel| {
        let name = location
            .file_name()
            .map(|name| decode_file_name(name.as_bytes()))
            .unwrap_or_default();
        let store_path = format!("/nix/store/{name}");
        let hashes = hash_nar_until_cancelled(location.clone(), &[], &[], &cancel)
            .with_context(|| format!("hash the NAR of {store_path}"))?;
        let mut report = read_matching_files_blocking(&location, &store_path, &patterns, cancel)
            .with_context(|| format!("read the files of {store_path}"))?;
        report.store_path = store_path;
        report.nar_hash = hashes.nar_hash;
        Ok(report)
    })
    .await
}

fn read_matching_files_blocking(
    location: &Path,
    store_path: &str,
    patterns: &FileNamePatterns,
    cancel: CancellationToken,
) -> io::Result<OutputFileReport> {
    let allowance = ArchiveReadAllowance::new(cancel);
    let mut files: Vec<(PathBuf, String)> = Vec::new();
    let mut linked_store_paths = BTreeSet::new();
    let walk = WalkDir::new(location)
        .follow_links(false)
        .follow_root_links(false)
        .sort_by_file_name();
    for entry in walk {
        allowance.check_job_alive()?;
        let entry = entry?;
        if entry.file_type().is_symlink() {
            let target = std::fs::read_link(entry.path())?;
            linked_store_paths.extend(to_nix_store_path(target.as_os_str().as_bytes()));
        } else if entry.file_type().is_file() {
            let path = entry.path().strip_prefix(location).unwrap_or(entry.path());
            let path = decode_file_name(path.as_os_str().as_bytes());
            files.push((entry.into_path(), path));
        }
    }
    linked_store_paths.remove(store_path);
    make_paths_unique(files.iter_mut().map(|(_, path)| path));

    let mut report = OutputVisitReport::new(store_path);
    for (location, path) in files {
        report.add_regular_file(&location, path, patterns, &allowance)?;
    }
    Ok(OutputFileReport {
        linked_store_paths: linked_store_paths.into_iter().collect(),
        complete_patterns: patterns.complete_patterns(),
        ..report.into_sorted_report()
    })
}

fn run_parser_or_none_on_panic<T>(parser: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(parser)).ok()
}

fn short_file_hash(
    mut file: File,
    allowance: &ArchiveReadAllowance,
) -> io::Result<([u8; SHORT_HASH_BYTES], FileBlockSearch)> {
    let mut sha256 = Sha256::new();
    let mut search = FileBlockSearch::default();
    let mut buffer = vec![0; 128 * 1024];
    loop {
        allowance.check_job_alive()?;
        match file.read(&mut buffer)? {
            0 => break,
            read => {
                sha256.update(&buffer[..read]);
                search.add_block(&buffer[..read]);
            }
        }
    }
    let mut short_hash = [0; SHORT_HASH_BYTES];
    short_hash.copy_from_slice(&sha256.finalize()[..SHORT_HASH_BYTES]);
    Ok((short_hash, search))
}

struct OutputVisitReport {
    root_file_name: String,
    files: Vec<OutputFile>,
    lock_files: Vec<LockOrLicenseFile>,
    licenses_and_manifests: Vec<LockOrLicenseFile>,
    lock_file_bytes: u64,
    license_and_manifest_bytes: u64,
    skipped: BTreeSet<String>,
    skipped_path_total_bytes: usize,
    read_stopped_at_size_limit: bool,
    short_file_hashes: BTreeSet<[u8; SHORT_HASH_BYTES]>,
    source_ecosystems: BTreeSet<&'static str>,
    extra_source_ecosystems: BTreeSet<&'static str>,
    source_packages_unknown: bool,
    may_contain_windows_program: bool,
    has_main_module: bool,
    has_unopened_package_files: bool,
}

impl OutputVisitReport {
    fn new(store_path: &str) -> Self {
        let name = store_path.rsplit('/').next().unwrap_or(store_path);
        Self {
            root_file_name: name
                .split_once('-')
                .map_or(name, |(_, name)| name)
                .to_owned(),
            files: Vec::new(),
            lock_files: Vec::new(),
            licenses_and_manifests: Vec::new(),
            lock_file_bytes: 0,
            license_and_manifest_bytes: 0,
            skipped: BTreeSet::new(),
            skipped_path_total_bytes: 0,
            read_stopped_at_size_limit: false,
            short_file_hashes: BTreeSet::new(),
            source_ecosystems: BTreeSet::new(),
            extra_source_ecosystems: BTreeSet::new(),
            source_packages_unknown: false,
            may_contain_windows_program: false,
            has_main_module: false,
            has_unopened_package_files: false,
        }
    }

    fn add_ecosystem_to_main_and_additional_sources(&mut self, path: &str) {
        self.source_ecosystems
            .extend(ecosystem_from_file_path(path, false));
        self.extra_source_ecosystems
            .extend(ecosystem_from_file_path(path, true));
    }

    fn add_ecosystem_for_archive_member(&mut self, archive: &str, member: &str) {
        self.add_ecosystem_to_main_and_additional_sources(&archive_member_path(archive, member));
        self.source_packages_unknown |= is_archive_file(member);
        self.has_main_module |= member == "__main__.py";
        self.has_unopened_package_files |= is_package_archive(member);
    }

    fn add_regular_file(
        &mut self,
        location: &Path,
        path: String,
        patterns: &FileNamePatterns,
        allowance: &ArchiveReadAllowance,
    ) -> io::Result<()> {
        let file = File::open(location)?;
        let metadata = file.metadata()?;
        let (short_hash, search) = short_file_hash(file, allowance)?;
        self.short_file_hashes.insert(short_hash);
        let name = match path.rsplit('/').next() {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => self.root_file_name.clone(),
        };
        let named_path = if path.is_empty() { &name } else { &path };
        self.add_ecosystem_to_main_and_additional_sources(named_path);
        if path.len() > MAX_PATH_BYTES {
            self.record_skipped_path_with_limit(path);
            return Ok(());
        }

        let kind =
            DetectedFileKind::detect(location, &name, metadata.permissions().mode() & 0o111 != 0)?;
        self.may_contain_windows_program |=
            search.windows_program || kind.may_contain_windows_program;
        if kind.archive.is_none() {
            self.source_packages_unknown |= is_archive_file(&name);
            self.has_unopened_package_files |= is_package_archive(&name);
        }
        if let Some(order) = patterns.keep_order_for_path(named_path) {
            if kind.is_text() {
                let mut file = File::open(location)?;
                self.store_file_or_skip(path.clone(), order, metadata.len(), &mut file)?;
            } else if kind.is_compressed_text() {
                self.record_skipped_path_with_limit(path.clone());
            }
        } else if kind.is_text()
            && patterns.keep_order_for_path(PACKAGE_JSON).is_some()
            && is_pnpm_file_path(&path)
        {
            let mut file = File::open(location)?;
            self.add_package_json_file(&path, metadata.len(), &mut file)?;
        }
        if kind.prefix_unpack_failed {
            self.source_packages_unknown = true;
            self.record_skipped_path_with_limit(path.clone());
        }

        let mut program = CompiledProgram::default();
        if kind.compiled_program && kind.compression.is_none() {
            let content = LimitedReadCache::new(File::open(location)?);
            let read =
                run_parser_or_none_on_panic(|| read_compiled_program(&content, &mut program));
            if !matches!(read, Some(Ok(()))) {
                debug!(%path, ?read, "program in a build output was not read completely");
                self.record_skipped_path_with_limit(path.clone());
            }
        }
        let has_packages = program.packages.is_some();
        if let Some(packages) = program.packages {
            self.store_file_or_skip(
                format!("{path}!/{}", packages.path),
                TextFileKeepOrder::LockFile,
                packages.text.len() as u64,
                &mut packages.text.as_slice(),
            )?;
        }

        self.has_main_module = false;
        if let Some(format) = kind.archive {
            let archive = ArchiveFile {
                file: File::open(location)?,
                path: &path,
                format,
                compression: kind.compression,
            };
            let visited = run_parser_or_none_on_panic(|| {
                visit_matching_texts(archive, patterns, allowance, self)
            });
            allowance.check_job_alive()?;
            if !matches!(visited, Some(Ok(()))) {
                debug!(%path, ?visited, "archive in a build output was not read completely");
                self.read_stopped_at_size_limit |= allowance.is_read_limit_reached();
                self.source_packages_unknown = true;
                self.record_skipped_path_with_limit(path.clone());
            }
        }

        let is_python_zip_archive =
            kind.is_script && kind.archive == Some(ArchiveFormat::Zip) && self.has_main_module;
        if kind.executable || kind.archive.is_some() {
            self.files.push(OutputFile {
                size: metadata.len(),
                executable: kind.executable,
                archive: kind.archive.is_some(),
                structured: kind.is_structured_archive() || has_packages,
                static_library: kind.is_static_library(&name),
                static_binary: program.static_binary,
                compiled_program: kind.compiled_program,
                windows_program: kind.windows_program,
                python_packaged: is_python_zip_archive
                    || (kind.compiled_program && search.python_packaged),
                compiler: program.compiler,
                interpreter: kind.interpreter,
                path,
            });
        }
        Ok(())
    }

    fn store_file_or_skip(
        &mut self,
        path: String,
        order: TextFileKeepOrder,
        size: u64,
        content: &mut dyn Read,
    ) -> io::Result<()> {
        fn memory_size(file: &LockOrLicenseFile) -> u64 {
            const BYTES_PER_ENTRY: usize = 256;
            (file.path.len() + file.text.len() + BYTES_PER_ENTRY) as u64
        }

        if size > MAX_REPORTED_FILE_SIZE || path.len() > MAX_PATH_BYTES {
            self.record_skipped_path_with_limit(path);
            return Ok(());
        }
        let mut text = Vec::new();
        let read = content
            .take(MAX_REPORTED_FILE_SIZE + 1)
            .read_to_end(&mut text)
            .and_then(|read| match read as u64 {
                read if read < size => Err(io::ErrorKind::UnexpectedEof.into()),
                read => Ok(read),
            });
        if !matches!(read, Ok(read) if read <= MAX_REPORTED_FILE_SIZE) {
            self.record_skipped_path_with_limit(path);
            return read.map(drop);
        }

        let file = LockOrLicenseFile { path, text };
        let bytes_with_lock_files = self.lock_file_bytes + memory_size(&file);
        let bytes_with_all_texts = bytes_with_lock_files + self.license_and_manifest_bytes;
        let fits = match order {
            TextFileKeepOrder::LockFile => bytes_with_lock_files <= MAX_REPORTED_FILE_BYTES,
            TextFileKeepOrder::LicenseOrManifest => bytes_with_all_texts <= MAX_REPORTED_FILE_BYTES,
        };
        if !fits {
            self.read_stopped_at_size_limit = true;
            self.record_skipped_path_with_limit(file.path);
            return Ok(());
        }
        match order {
            TextFileKeepOrder::LockFile => {
                self.lock_file_bytes = bytes_with_lock_files;
                self.lock_files.push(file);
            }
            TextFileKeepOrder::LicenseOrManifest => {
                self.license_and_manifest_bytes += memory_size(&file);
                self.licenses_and_manifests.push(file);
            }
        }
        while self.lock_file_bytes + self.license_and_manifest_bytes > MAX_REPORTED_FILE_BYTES
            && let Some(evicted) = self.licenses_and_manifests.pop()
        {
            self.read_stopped_at_size_limit = true;
            self.license_and_manifest_bytes -= memory_size(&evicted);
            self.record_skipped_path_with_limit(evicted.path);
        }
        Ok(())
    }

    fn add_package_json_file(
        &mut self,
        path: &str,
        size: u64,
        content: &mut dyn Read,
    ) -> io::Result<()> {
        let mut text = vec![0; 1];
        if !(2..=MAX_PACKAGE_JSON_BYTES).contains(&size) {
            return Ok(());
        }
        content.read_exact(&mut text)?;
        if text != b"{" {
            return Ok(());
        }
        content.take(size - 1).read_to_end(&mut text)?;
        let manifest = license_and_author_from_manifest(PACKAGE_JSON, &text);
        if manifest.name.is_none() || manifest.version.is_none() {
            return Ok(());
        }
        self.store_file_or_skip(
            format!("{path}/{PACKAGE_JSON}"),
            TextFileKeepOrder::LicenseOrManifest,
            size,
            &mut text.as_slice(),
        )
    }

    fn record_skipped_path_with_limit(&mut self, path: String) {
        let path = shorten_text_with_hash(&path, MAX_PATH_BYTES);
        if self.skipped.contains(&path) {
            return;
        }
        let total_bytes = self.skipped_path_total_bytes + path.len();
        if self.skipped.len() < MAX_REPORTED_SKIPPED_PATHS
            && total_bytes <= MAX_REPORTED_SKIPPED_PATH_BYTES
        {
            self.skipped_path_total_bytes = total_bytes;
            self.skipped.insert(path);
        } else {
            self.read_stopped_at_size_limit = true;
        }
    }

    fn into_sorted_report(self) -> OutputFileReport {
        let mut texts = self.lock_files;
        texts.extend(self.licenses_and_manifests);
        texts.sort_by(|a, b| a.path.cmp(&b.path));
        let mut skipped = Vec::from_iter(self.skipped);
        make_paths_unique(
            texts
                .iter_mut()
                .map(|text| &mut text.path)
                .chain(&mut skipped),
        );
        let source_packages_known =
            !self.source_packages_unknown && !self.read_stopped_at_size_limit;
        let known_names = |ecosystems: BTreeSet<&str>| -> Option<Vec<String>> {
            let names = ecosystems.into_iter().map(str::to_owned);
            source_packages_known.then(|| names.collect())
        };
        OutputFileReport {
            read_result: Some(StorePathReadResult {
                has_regular_files: !self.short_file_hashes.is_empty(),
                may_contain_windows_program: self.may_contain_windows_program,
                has_unopened_package_files: self.has_unopened_package_files,
                ecosystems: known_names(self.source_ecosystems),
                extra_source_ecosystems: known_names(self.extra_source_ecosystems),
            }),
            files: self.files,
            texts,
            skipped,
            read_stopped_at_size_limit: self.read_stopped_at_size_limit,
            short_file_hashes: self.short_file_hashes.into_iter().flatten().collect(),
            ..OutputFileReport::default()
        }
    }
}
