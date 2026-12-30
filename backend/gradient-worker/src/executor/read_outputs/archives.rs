/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cell::Cell;
use std::fs::File;
use std::io::{self, BufReader, Read};

use tokio_util::sync::CancellationToken;
use zip::ZipReadOptions;
use zip::read::Config;
use zip::unstable::read::ZipIterable;

use super::bundled_packages::ARCHIVE_MEMBER_MARK;
use super::file_format::{ArchiveFormat, FileCompression};
use super::patterns::{FileNamePatterns, is_pnpm_file_path};
use super::{OutputVisitReport, PACKAGE_JSON};
use crate::executor::hash::OUTPUT_FILES_READ_STOPPED;
use crate::executor::output_names::decode_file_name;

const MAX_UNPACKED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ENTRY_COUNT: u32 = 1_000_000;
const MAX_FILE_NAME_BYTES: usize = 4096;
const MAX_METADATA_BLOCK_BYTES: u64 = 1024 * 1024;

pub(super) struct ArchiveFile<'a> {
    pub(super) file: File,
    pub(super) path: &'a str,
    pub(super) format: ArchiveFormat,
    pub(super) compression: Option<FileCompression>,
}

pub(super) struct ArchiveReadAllowance {
    pub(super) remaining_bytes: Cell<u64>,
    pub(super) remaining_entries: Cell<u32>,
    pub(super) cancel: CancellationToken,
}

impl ArchiveReadAllowance {
    pub(super) fn new(cancel: CancellationToken) -> Self {
        Self {
            remaining_bytes: Cell::new(MAX_UNPACKED_BYTES),
            remaining_entries: Cell::new(MAX_ENTRY_COUNT),
            cancel,
        }
    }

    pub(super) fn check_job_alive(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::other(OUTPUT_FILES_READ_STOPPED));
        }
        Ok(())
    }

    pub(super) fn is_read_limit_reached(&self) -> bool {
        self.remaining_bytes.get() == 0 || self.remaining_entries.get() == 0
    }

    fn take_entry(&self) -> io::Result<()> {
        self.check_job_alive()?;
        let remaining = self.remaining_entries.get().checked_sub(1).ok_or_else(|| {
            io::Error::other("The archives of this output have more entries than the limit.")
        })?;
        self.remaining_entries.set(remaining);
        Ok(())
    }
}

struct ByteLimitReader<'a, R> {
    inner: R,
    allowance: &'a ArchiveReadAllowance,
    input_ended: bool,
}

impl<'a, R> ByteLimitReader<'a, R> {
    fn new(inner: R, allowance: &'a ArchiveReadAllowance) -> Self {
        Self {
            inner,
            allowance,
            input_ended: false,
        }
    }
}

impl<R: Read> Read for ByteLimitReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.allowance.check_job_alive()?;
        if buffer.is_empty() {
            return Ok(0);
        }
        let remaining = self.allowance.remaining_bytes.get();
        let allowed = buffer
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let read = if allowed == 0 {
            match self.inner.read(&mut [0])? {
                0 => 0,
                _ => {
                    return Err(io::Error::other(
                        "The archives of this output unpack to more bytes than the limit.",
                    ));
                }
            }
        } else {
            self.inner.read(&mut buffer[..allowed])?
        };
        self.input_ended = read == 0;
        self.allowance.remaining_bytes.set(remaining - read as u64);
        Ok(read)
    }
}

pub(super) fn visit_matching_texts(
    archive: ArchiveFile<'_>,
    patterns: &FileNamePatterns,
    allowance: &ArchiveReadAllowance,
    report: &mut OutputVisitReport,
) -> io::Result<()> {
    let ArchiveFile {
        file,
        path,
        format,
        compression,
    } = archive;
    if format == ArchiveFormat::Zip {
        return read_zip_texts_to_report(file, path, patterns, allowance, report);
    }
    let inner: Box<dyn Read> = match compression {
        Some(compression) => compression.open_decompressor_with_memory_limit(file)?,
        None => Box::new(BufReader::new(file)),
    };
    let unpacked = ByteLimitReader::new(inner, allowance);
    match format {
        ArchiveFormat::Tar => read_tar_text_members(unpacked, path, patterns, report),
        ArchiveFormat::Ar => read_ar_text_members(unpacked, path, patterns, report),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "The worker cannot read this archive format.",
        )),
    }
}

pub(super) fn archive_member_path(archive: &str, member: &str) -> String {
    let mut member = member;
    while let Some(rest) = member
        .strip_prefix("./")
        .or_else(|| member.strip_prefix('/'))
    {
        member = rest;
    }
    format!("{archive}{ARCHIVE_MEMBER_MARK}{member}")
}

fn read_metadata_block(content: impl Read) -> io::Result<Vec<u8>> {
    let mut block = Vec::new();
    content
        .take(MAX_METADATA_BLOCK_BYTES + 1)
        .read_to_end(&mut block)?;
    if block.len() as u64 > MAX_METADATA_BLOCK_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The archive has a block of file names or attributes over 1 MiB.",
        ));
    }
    Ok(block)
}

fn decode_file_name_with_limit(name: &[u8]) -> io::Result<String> {
    if name.len() > MAX_FILE_NAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The name of a file in the archive is too long.",
        ));
    }
    Ok(decode_file_name(name))
}

fn prefix_before_nul(name: &[u8]) -> &[u8] {
    name.split(|byte| *byte == 0).next().unwrap_or(name)
}

fn read_tar_text_members(
    reader: ByteLimitReader<'_, impl Read>,
    path: &str,
    patterns: &FileNamePatterns,
    report: &mut OutputVisitReport,
) -> io::Result<()> {
    let allowance = reader.allowance;
    let mut archive = tar::Archive::new(reader);
    let mut long_name: Option<Vec<u8>> = None;
    for entry in archive.entries()?.raw(true) {
        allowance.take_entry()?;
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() {
            long_name = Some(prefix_before_nul(&read_metadata_block(&mut entry)?).to_vec());
            continue;
        }
        if kind.is_pax_local_extensions() {
            let attributes = read_metadata_block(&mut entry)?;
            long_name = tar::PaxExtensions::new(&attributes)
                .filter_map(Result::ok)
                .find(|attribute| attribute.key_bytes() == b"path")
                .map(|attribute| attribute.value_bytes().to_vec())
                .or(long_name);
            continue;
        }
        if kind.is_gnu_longlink() || kind.is_pax_global_extensions() {
            continue;
        }
        let name = match long_name.take() {
            Some(name) => decode_file_name_with_limit(&name)?,
            None => decode_file_name_with_limit(&entry.path_bytes())?,
        };
        report.add_ecosystem_for_archive_member(path, &name);
        let Some(order) = patterns.keep_order_for_path(&name) else {
            if kind.is_file()
                && patterns.keep_order_for_path(PACKAGE_JSON).is_some()
                && is_pnpm_file_path(&name)
            {
                let member = archive_member_path(path, &name);
                report.add_package_json_file(&member, entry.size(), &mut entry)?;
            }
            continue;
        };
        let member = archive_member_path(path, &name);
        if kind.is_file() || kind.is_contiguous() {
            report.store_file_or_skip(member, order, entry.size(), &mut entry)?;
        } else if kind.is_hard_link() || kind.is_gnu_sparse() {
            report.record_skipped_path_with_limit(member);
        }
    }
    if archive.into_inner().input_ended {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn read_zip_texts_to_report(
    file: File,
    path: &str,
    patterns: &FileNamePatterns,
    allowance: &ArchiveReadAllowance,
    report: &mut OutputVisitReport,
) -> io::Result<()> {
    let mut archive = ZipIterable::try_new(BufReader::new(file), Config::default())?;
    let files = archive.files()?;
    while let Some(entry) = files.next() {
        allowance.take_entry()?;
        let entry = entry?;
        let name = decode_file_name_with_limit(entry.name_raw())?;
        report.add_ecosystem_for_archive_member(path, &name);
        if !entry.is_file() {
            continue;
        }
        let Some(order) = patterns.keep_order_for_path(&name) else {
            continue;
        };
        let member = archive_member_path(path, &name);
        match entry.with_reader(files.reader_mut(), ZipReadOptions::new()) {
            Ok(inner) => {
                let size = inner.size();
                let mut content = ByteLimitReader::new(inner, allowance);
                let stored = report.store_file_or_skip(member, order, size, &mut content);
                if allowance.is_read_limit_reached() {
                    stored?;
                }
            }
            Err(_) => report.record_skipped_path_with_limit(member),
        }
    }
    Ok(())
}

fn read_ar_text_members(
    mut reader: ByteLimitReader<'_, impl Read>,
    path: &str,
    patterns: &FileNamePatterns,
    report: &mut OutputVisitReport,
) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "The archive has an invalid file header.",
        )
    };
    let number = |digits: &[u8]| {
        std::str::from_utf8(digits.trim_ascii())
            .ok()
            .and_then(|digits| digits.parse::<u64>().ok())
    };
    let mut magic = [0; 8];
    reader.read_exact(&mut magic)?;
    if &magic == b"!<thin>\n" {
        return Ok(());
    }
    let mut long_names = Vec::new();
    loop {
        let mut header = Vec::with_capacity(60);
        reader.by_ref().take(60).read_to_end(&mut header)?;
        if header.is_empty() {
            return Ok(());
        }
        if header.len() < 60 || &header[58..] != b"`\n" {
            return Err(invalid());
        }
        reader.allowance.take_entry()?;
        let size = number(&header[48..58]).ok_or_else(invalid)?;
        let mut content = reader.by_ref().take(size);
        let short_name = header[..16].trim_ascii_end();
        let name = if short_name == b"//" {
            long_names = read_metadata_block(&mut content)?;
            Vec::new()
        } else if let Some(length) = short_name.strip_prefix(b"#1/") {
            let length = number(length).ok_or_else(invalid)?;
            prefix_before_nul(&read_metadata_block(content.by_ref().take(length))?).to_vec()
        } else if let Some(offset) = short_name.strip_prefix(b"/").and_then(number) {
            usize::try_from(offset)
                .ok()
                .and_then(|offset| long_names.get(offset..))
                .map(|names| &names[..names.len().min(MAX_FILE_NAME_BYTES + 2)])
                .and_then(|names| names.split(|byte| *byte == b'\n').next())
                .map(|name| name.strip_suffix(b"/").unwrap_or(name).to_vec())
                .ok_or_else(invalid)?
        } else {
            short_name.strip_suffix(b"/").unwrap_or(short_name).to_vec()
        };
        let name = decode_file_name_with_limit(&name)?;
        report.add_ecosystem_for_archive_member(path, &name);
        if let Some(order) = patterns.keep_order_for_path(&name) {
            let member = archive_member_path(path, &name);
            let size = content.limit();
            report.store_file_or_skip(member, order, size, &mut content)?;
        }
        io::copy(&mut content, &mut io::sink())?;
        if content.limit() > 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if size % 2 == 1 {
            io::copy(&mut reader.by_ref().take(1), &mut io::sink())?;
        }
    }
}
