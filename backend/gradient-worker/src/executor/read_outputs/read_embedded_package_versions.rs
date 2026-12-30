/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::rc::Rc;

use anyhow::{Context as _, Result, bail};
use gradient_wire::constants::MAX_REPORTED_FILE_SIZE;
use gradient_wire::types::LockOrLicenseFile;
use object::elf::{self, FileHeader32, FileHeader64};
use object::read::elf::{Dyn as _, FileHeader, ProgramHeader as _, SectionHeader as _};
use object::{
    BinaryFormat, Endianness, FileKind, Object as _, ObjectSection as _, ReadCache, ReadRef,
};

const MAX_BYTES_READ_PER_PROGRAM: u64 = 64 * 1024 * 1024;
const RUST_PACKAGE_LIST: &str = ".dep-v0";
const GO_BUILD_INFO: &str = ".go.buildinfo";
const GO_BUILD_INFO_MAGIC: &[u8] = b"\xff Go buildinf:";
const GO_BUILD_INFO_MACH_O: &str = "__go_buildinfo";
const GO_FUNCTION_TABLES: [&str; 2] = [".gopclntab", ".data.rel.ro.gopclntab"];
const GO_C_RUNTIME: &[u8] = b"runtime/cgo.";
const GO_SECTIONS: [&str; 3] = [".go.buildinfo", ".gopclntab", ".note.go.buildid"];
const RUST_SOURCE_FOLDER: &[u8] = b"/rustc/";

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct CompiledProgram {
    pub(super) static_binary: bool,
    pub(super) compiler: Option<String>,
    pub(super) packages: Option<LockOrLicenseFile>,
}

struct LimitedFileReader {
    file: File,
    remaining: Rc<Cell<u64>>,
}

impl Read for LimitedFileReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let remaining = self.remaining.get();
        let read = self.file.by_ref().take(remaining).read(buffer)?;
        self.remaining.set(remaining - read as u64);
        Ok(read)
    }
}

impl Seek for LimitedFileReader {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

pub(super) struct LimitedReadCache {
    cache: ReadCache<LimitedFileReader>,
    remaining: Rc<Cell<u64>>,
}

impl LimitedReadCache {
    pub(super) fn new(file: File) -> Self {
        let remaining = Rc::new(Cell::new(MAX_BYTES_READ_PER_PROGRAM));
        Self {
            cache: ReadCache::new(LimitedFileReader {
                file,
                remaining: Rc::clone(&remaining),
            }),
            remaining,
        }
    }
}

impl<'a> ReadRef<'a> for &'a LimitedReadCache {
    fn len(self) -> Result<u64, ()> {
        self.cache.len()
    }

    fn read_bytes_at(self, offset: u64, size: u64) -> Result<&'a [u8], ()> {
        if size > self.remaining.get() {
            return Err(());
        }
        self.cache.read_bytes_at(offset, size)
    }

    fn read_bytes_at_until(self, range: Range<u64>, delimiter: u8) -> Result<&'a [u8], ()> {
        self.cache.read_bytes_at_until(range, delimiter)
    }
}

struct GoVersionAndModules {
    version: String,
    modules: Vec<u8>,
}

pub(super) fn read_compiled_program<'data>(
    data: impl ReadRef<'data>,
    program: &mut CompiledProgram,
) -> Result<()> {
    match FileKind::parse(data) {
        Ok(FileKind::Elf32) => {
            program.read_compiler_linking_and_packages::<FileHeader32<Endianness>>(data)
        }
        Ok(FileKind::Elf64) => {
            program.read_compiler_linking_and_packages::<FileHeader64<Endianness>>(data)
        }
        Ok(FileKind::MachOFat32) if is_java_class_file(data) => Ok(()),
        Err(_) if data.read_bytes_at(0, 4) == Ok(&b"\0asm"[..]) => {
            bail!("The program is WebAssembly, whose package list is not read.")
        }
        _ => program.read_package_list(data),
    }
}

impl CompiledProgram {
    fn read_compiler_linking_and_packages<'data, Header: FileHeader<Endian = Endianness>>(
        &mut self,
        data: impl ReadRef<'data>,
    ) -> Result<()> {
        let header = Header::parse(data)?;
        let endian = header.endian()?;
        let sections = header.sections(endian, data)?;
        let section = |name: &str| match sections.section_by_name(endian, name.as_bytes()) {
            Some((_, section)) => section.data(endian, data),
            None => Ok(&[][..]),
        };
        let has_go_section = GO_SECTIONS.iter().any(|name| {
            let found = sections.section_by_name(endian, name.as_bytes());
            found.is_some()
        });
        let is_read = [
            is_static_executable(header, endian, data)
                .map(|is_static| self.static_binary = is_static)
                .map_err(Into::into),
            section(".comment")
                .map(|comment| self.compiler = find_compiler_version(comment))
                .map_err(Into::into),
            self.add_rust_packages(section(RUST_PACKAGE_LIST)),
            self.add_go_build_info(section(GO_BUILD_INFO)),
            self.check_go_program_for_c_code(GO_FUNCTION_TABLES.map(section)),
        ]
        .into_iter()
        .collect();
        let compiler = self.compiler.as_deref().unwrap_or("rustc");
        if !compiler.starts_with("rustc ") && !compiler.starts_with("go ") {
            let text = section(".rodata");
            if has_go_section || text.is_ok_and(has_rust_or_go_traces) || text.is_err() {
                self.compiler = None;
            }
        }
        is_read
    }

    fn read_package_list<'data>(&mut self, data: impl ReadRef<'data>) -> Result<()> {
        let file = object::File::parse(data)?;
        if file.format() == BinaryFormat::Pe && data_section_has_go_build_info(&file)? {
            bail!("Go build info from Windows programs isn't readable.");
        }
        let section = |name| match file.section_by_name(name) {
            Some(section) => section.data(),
            None => Ok(&[][..]),
        };
        [
            self.add_rust_packages(section(RUST_PACKAGE_LIST)),
            self.add_go_build_info(section(GO_BUILD_INFO_MACH_O)),
        ]
        .into_iter()
        .collect()
    }

    fn add_rust_packages(&mut self, section: object::Result<&[u8]>) -> Result<()> {
        let section = section?;
        if !section.is_empty() {
            self.packages = Some(LockOrLicenseFile {
                path: RUST_PACKAGE_LIST.to_owned(),
                text: decompress_dependency_section_with_limit(section)?,
            });
        }
        Ok(())
    }

    fn add_go_build_info(&mut self, section: object::Result<&[u8]>) -> Result<()> {
        let section = section?;
        if section.is_empty() {
            return Ok(());
        }
        let go = read_go_version_and_modules(section)
            .context("The Go build info of the program has an unknown format.")?;
        self.compiler = Some(format!("go {}", go.version));
        if !go.modules.is_empty() {
            self.packages = Some(LockOrLicenseFile {
                path: GO_BUILD_INFO.to_owned(),
                text: go.modules,
            });
        }
        Ok(())
    }

    fn check_go_program_for_c_code(
        &mut self,
        function_tables: [object::Result<&[u8]>; 2],
    ) -> Result<()> {
        let is_go = (self.compiler.as_deref()).is_some_and(|compiler| compiler.starts_with("go "));
        if !is_go || !std::mem::take(&mut self.static_binary) {
            return Ok(());
        }
        let tables: Vec<&[u8]> = function_tables.into_iter().collect::<object::Result<_>>()?;
        if tables.iter().all(|table| table.is_empty()) {
            bail!("The Go program has no function table.");
        }
        self.static_binary = (tables.iter()).any(|table| contains_bytes(table, GO_C_RUNTIME));
        Ok(())
    }
}

fn contains_bytes(data: &[u8], searched: &[u8]) -> bool {
    data.windows(searched.len()).any(|part| part == searched)
}

fn data_section_has_go_build_info<'data>(
    file: &object::File<'data, impl ReadRef<'data>>,
) -> object::Result<bool> {
    let Some(section) = file.section_by_name(".data") else {
        return Ok(false);
    };
    Ok(section
        .data()?
        .chunks(16)
        .any(|block| block.starts_with(GO_BUILD_INFO_MAGIC)))
}

fn is_java_class_file<'data>(data: impl ReadRef<'data>) -> bool {
    const JAVA_CLASS_MIN_VERSION: u32 = 45;
    data.read_bytes_at(4, 4)
        .ok()
        .and_then(|version| version.try_into().ok())
        .is_some_and(|version| u32::from_be_bytes(version) >= JAVA_CLASS_MIN_VERSION)
}

fn is_static_executable<'data, Header: FileHeader<Endian = Endianness>>(
    header: &Header,
    endian: Endianness,
    data: impl ReadRef<'data>,
) -> object::Result<bool> {
    let segments = header.program_headers(endian, data)?;
    let has_interpreter = segments
        .iter()
        .any(|segment| segment.p_type(endian) == elf::PT_INTERP);
    if has_interpreter || header.e_entry(endian).into() == 0 {
        return Ok(false);
    }
    if header.e_type(endian) != elf::ET_DYN {
        return Ok(header.e_type(endian) == elf::ET_EXEC);
    }
    let dynamic = segments
        .iter()
        .find(|segment| segment.p_type(endian) == elf::PT_DYNAMIC);
    let entries = match dynamic {
        Some(segment) => segment.dynamic(endian, data)?.unwrap_or_default(),
        None => &[],
    };
    let mut is_program = false;
    for entry in entries {
        let value: u64 = entry.d_val(endian).into();
        match u32::try_from(entry.d_tag(endian).into()) {
            Ok(elf::DT_NULL) => break,
            Ok(elf::DT_SONAME) => return Ok(false),
            Ok(elf::DT_FLAGS_1) => is_program = value & u64::from(elf::DF_1_PIE) != 0,
            _ => {}
        }
    }
    Ok(is_program)
}

fn validate_short_version_text(version: &str) -> Option<&str> {
    let is_allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-' | '_');
    ((1..=64).contains(&version.len()) && version.chars().all(is_allowed)).then_some(version)
}

fn find_compiler_version(comment: &[u8]) -> Option<String> {
    let lines = comment.split(|byte| *byte == 0);
    let lines: Vec<&str> = lines
        .filter_map(|line| std::str::from_utf8(line).ok())
        .collect();
    let version = |prefix: &str, name: &str| {
        let mut texts = lines.iter().filter_map(|line| line.strip_prefix(prefix));
        texts.find_map(|text| {
            let text = match text.strip_prefix('(') {
                Some(text) => text.split_once(") ")?.1,
                None => text,
            };
            let version = validate_short_version_text(text.split_whitespace().next()?)?;
            Some(format!("{name} {version}"))
        })
    };
    version("rustc version ", "rustc")
        .or_else(|| version("GHC ", "ghc"))
        .or_else(|| version("clang version ", "clang"))
        .or_else(|| version("GCC: ", "gcc"))
}

fn has_rust_or_go_traces(text: &[u8]) -> bool {
    contains_bytes(text, RUST_SOURCE_FOLDER)
}

fn decompress_dependency_section_with_limit(section: &[u8]) -> io::Result<Vec<u8>> {
    let mut text = Vec::new();
    flate2::read::ZlibDecoder::new(section)
        .take(MAX_REPORTED_FILE_SIZE + 1)
        .read_to_end(&mut text)?;
    Ok(text)
}

fn read_go_version_and_modules(section: &[u8]) -> Option<GoVersionAndModules> {
    const HEADER_BYTES: usize = 32;
    const FLAGS_OFFSET: usize = 15;
    const STRINGS_FOLLOW_HEADER: u8 = 2;
    const MODULE_LIST_MARKER_BYTES: usize = 16;

    fn take_string<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
        let mut length = 0usize;
        for shift in (0..usize::BITS).step_by(7) {
            let (byte, rest) = input.split_first()?;
            *input = rest;
            length |= usize::from(byte & 0x7f).checked_shl(shift)?;
            if byte & 0x80 == 0 {
                let (string, rest) = input.split_at_checked(length)?;
                *input = rest;
                return Some(string);
            }
        }
        None
    }

    let header = section.get(..HEADER_BYTES)?;
    if !header.starts_with(GO_BUILD_INFO_MAGIC) || header[FLAGS_OFFSET] & STRINGS_FOLLOW_HEADER == 0
    {
        return None;
    }
    let mut strings = &section[HEADER_BYTES..];
    let version = std::str::from_utf8(take_string(&mut strings)?)
        .ok()?
        .split_whitespace()
        .find_map(|word| word.strip_prefix("go"))
        .and_then(validate_short_version_text)?
        .to_owned();
    let modules = take_string(&mut strings)?;
    let modules = modules
        .len()
        .checked_sub(MODULE_LIST_MARKER_BYTES)
        .and_then(|end| modules.get(MODULE_LIST_MARKER_BYTES..end))
        .filter(|modules| modules.ends_with(b"\n"))
        .unwrap_or_default()
        .to_vec();
    Some(GoVersionAndModules { version, modules })
}
