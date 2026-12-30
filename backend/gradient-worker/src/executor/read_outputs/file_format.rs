/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::os::unix::fs::FileExt as _;
use std::path::Path;

use harmonia_store_path::StorePath;
use memchr::memmem;
use object::read::pe::{ImageNtHeaders, ImageOptionalHeader as _, optional_header_magic};
use object::{LittleEndian, pe};

const HEAD_BYTES: usize = 64 * 1024;
const VHD_FOOTER_BYTES: u64 = 512;
const ZIP_END_RECORD_BYTES: usize = 22;
const XZ_MEMORY_LIMIT_BYTES: u64 = 128 * 1024 * 1024;
const ZSTD_MAGIC: &[u8] = b"\x28\xb5\x2f\xfd";
const PYINSTALLER_MAGIC: &[u8] = b"MEI\x0c\x0b\x0a\x0b\x0e";
const PYEMBED_HEADER: &[u8] = b"pyembed\x03";

const EXECUTABLE_EXTENSIONS: &[&str] = &[
    "py", "pyc", "js", "mjs", "cjs", "ts", "php", "rb", "pl", "pm", "lua", "sh", "ps1", "psm1",
    "bat", "cmd", "tcl", "r", "beam", "class", "jar", "wasm",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArchiveFormat {
    Tar,
    Zip,
    Ar,
    ReadableOnlyByOtherTools,
    RawDiskImage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileCompression {
    Gzip,
    Xz,
    Zstd,
    Bzip2,
}

impl FileCompression {
    fn detect(head: &[u8]) -> Option<Self> {
        let is_bzip2 = head.starts_with(b"BZh")
            && head
                .get(3)
                .is_some_and(|level| (b'1'..=b'9').contains(level))
            && (matches_signature_at(head, 4, b"\x31\x41\x59\x26\x53\x59")
                || matches_signature_at(head, 4, b"\x17\x72\x45\x38\x50\x90"));
        if head.starts_with(b"\x1f\x8b\x08") {
            Some(Self::Gzip)
        } else if head.starts_with(b"\xfd7zXZ\0") {
            Some(Self::Xz)
        } else if head.starts_with(ZSTD_MAGIC) {
            Some(Self::Zstd)
        } else {
            is_bzip2.then_some(Self::Bzip2)
        }
    }

    pub(super) fn open_decompressor_with_memory_limit(
        self,
        file: File,
    ) -> io::Result<Box<dyn Read>> {
        let file = BufReader::with_capacity(HEAD_BYTES, file);
        Ok(match self {
            Self::Gzip => Box::new(flate2::bufread::MultiGzDecoder::new(file)),
            Self::Xz => Box::new(xz2::bufread::XzDecoder::new_stream(
                file,
                xz2::stream::Stream::new_stream_decoder(
                    XZ_MEMORY_LIMIT_BYTES,
                    xz2::stream::CONCATENATED,
                )?,
            )),
            Self::Zstd => Box::new(zstd::stream::read::Decoder::with_buffer(file)?),
            Self::Bzip2 => Box::new(bzip2::bufread::MultiBzDecoder::new(file)),
        })
    }
}

#[derive(Debug, Default)]
pub(super) struct DetectedFileKind {
    pub(super) executable: bool,
    pub(super) compiled_program: bool,
    pub(super) windows_program: bool,
    pub(super) may_contain_windows_program: bool,
    pub(super) archive: Option<ArchiveFormat>,
    pub(super) compression: Option<FileCompression>,
    pub(super) prefix_unpack_failed: bool,
    pub(super) interpreter: Option<String>,
    pub(super) is_script: bool,
}

impl DetectedFileKind {
    pub(super) fn detect(location: &Path, name: &str, executable_bit: bool) -> io::Result<Self> {
        let file = File::open(location)?;
        let size = file.metadata()?.len();
        let mut head = vec![0; HEAD_BYTES];
        let filled = read_from_offset(&file, &mut head, 0)?;
        head.truncate(filled);

        let has_executable_extension = name.rsplit_once('.').is_some_and(|(_, extension)| {
            EXECUTABLE_EXTENSIONS.contains(&extension.to_lowercase().as_str())
        });
        if let Some(compression) = FileCompression::detect(&head) {
            let mut unpacked = Vec::new();
            let result = decompress_first_64_kib(compression, file, &mut unpacked);
            let contains_program = is_binary_header(&unpacked);
            return Ok(Self {
                executable: contains_program || has_executable_extension,
                compiled_program: contains_program,
                windows_program: is_windows_user_program(&unpacked),
                may_contain_windows_program: !contains_program && is_unknown_binary(&unpacked),
                archive: archive_format(&unpacked)
                    .filter(|_| !contains_program)
                    .map(|format| match format {
                        ArchiveFormat::Zip => ArchiveFormat::ReadableOnlyByOtherTools,
                        format => format,
                    }),
                compression: Some(compression),
                prefix_unpack_failed: result.is_err(),
                ..Self::default()
            });
        }

        let compiled_program = is_binary_header(&head);
        let is_script = head.starts_with(b"#!");
        let mut archive = archive_format(&head);
        if archive.is_none() && has_vhd_footer(&file, size)? {
            archive = Some(ArchiveFormat::ReadableOnlyByOtherTools);
        }
        if archive.is_none() && (compiled_program || is_script) && has_zip_end_record(&file, size)?
        {
            archive = Some(ArchiveFormat::Zip);
        }
        Ok(Self {
            executable: compiled_program
                || (is_script && executable_bit)
                || has_executable_extension,
            compiled_program,
            windows_program: is_windows_user_program(&head),
            may_contain_windows_program: !compiled_program
                && archive.is_none()
                && is_unknown_binary(&head),
            archive,
            compression: None,
            prefix_unpack_failed: false,
            interpreter: interpreter_store_path(&head),
            is_script,
        })
    }

    pub(super) fn is_text(&self) -> bool {
        !self.compiled_program && self.archive.is_none() && self.compression.is_none()
    }

    pub(super) fn is_compressed_text(&self) -> bool {
        self.compression.is_some() && self.archive.is_none() && !self.executable
    }

    pub(super) fn is_structured_archive(&self) -> bool {
        self.archive
            .is_some_and(|format| format != ArchiveFormat::RawDiskImage)
    }

    pub(super) fn is_static_library(&self, name: &str) -> bool {
        self.archive == Some(ArchiveFormat::Ar) && name.ends_with(".a")
    }
}

pub(super) fn to_nix_store_path(path: &[u8]) -> Option<String> {
    let name = path
        .strip_prefix(b"/nix/store/")?
        .split(|byte| *byte == b'/')
        .next()?;
    let name = std::str::from_utf8(name).ok()?;
    StorePath::from_base_path(name).ok()?;
    Some(format!("/nix/store/{name}"))
}

fn interpreter_store_path(head: &[u8]) -> Option<String> {
    let line = head
        .strip_prefix(b"#!")?
        .split(|byte| *byte == b'\n')
        .next()?;
    let interpreter = line
        .trim_ascii()
        .split(|byte| byte.is_ascii_whitespace())
        .next()?;
    to_nix_store_path(interpreter)
}

fn read_from_offset(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read_at(&mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn decompress_first_64_kib(
    compression: FileCompression,
    file: File,
    unpacked: &mut Vec<u8>,
) -> io::Result<usize> {
    compression
        .open_decompressor_with_memory_limit(file)?
        .take(HEAD_BYTES as u64)
        .read_to_end(unpacked)
}

fn matches_signature_at(head: &[u8], offset: usize, signature: &[u8]) -> bool {
    head.get(offset..)
        .is_some_and(|rest| rest.starts_with(signature))
}

fn read_array_at<const N: usize>(head: &[u8], offset: usize) -> Option<[u8; N]> {
    head.get(offset..)?.first_chunk().copied()
}

fn is_pe(head: &[u8]) -> bool {
    head.starts_with(b"MZ")
        && read_array_at(head, 0x3c)
            .and_then(|offset| usize::try_from(u32::from_le_bytes(offset)).ok())
            .is_some_and(|offset| matches_signature_at(head, offset, b"PE\0\0"))
}

fn is_windows_user_program(head: &[u8]) -> bool {
    fn has_windows_subsystem_without_dotnet<Pe: ImageNtHeaders>(head: &[u8]) -> Option<bool> {
        let dos_header = pe::ImageDosHeader::parse(head).ok()?;
        let mut offset = dos_header.nt_headers_offset().into();
        let (headers, directories) = Pe::parse(head, &mut offset).ok()?;
        let subsystem = headers.optional_header().subsystem();
        let dotnet = directories.get(pe::IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR);
        let has_dotnet = dotnet.is_some_and(|header| header.virtual_address.get(LittleEndian) != 0);
        let for_users = [
            pe::IMAGE_SUBSYSTEM_WINDOWS_GUI,
            pe::IMAGE_SUBSYSTEM_WINDOWS_CUI,
        ];
        Some(for_users.contains(&subsystem) && !has_dotnet)
    }
    let is_for_users = match optional_header_magic(head) {
        Ok(pe::IMAGE_NT_OPTIONAL_HDR32_MAGIC) => {
            has_windows_subsystem_without_dotnet::<pe::ImageNtHeaders32>(head)
        }
        Ok(pe::IMAGE_NT_OPTIONAL_HDR64_MAGIC) => {
            has_windows_subsystem_without_dotnet::<pe::ImageNtHeaders64>(head)
        }
        _ => None,
    };
    is_for_users == Some(true)
}

fn is_unknown_binary(head: &[u8]) -> bool {
    const HARMLESS_FORMATS: &[(usize, &[u8])] = &[
        (0, b"\x89PNG"),
        (0, b"GIF8"),
        (0, b"\xff\xd8\xff"),
        (0, b"\0\0\x01\0"),
        (0, b"RIFF"),
        (0, b"OggS"),
        (0, b"%PDF-"),
        (0, b"\0\x01\0\0"),
        (0, b"OTTO"),
        (0, b"ttcf"),
        (0, b"wOFF"),
        (0, b"wOF2"),
        (0, b"\x01fcp"),
        (0, b"\xde\x12\x04\x95"),
        (0, b"\x95\x04\x12\xde"),
        (0, b"\x1a\x01"),
        (0, b"\x1e\x02"),
        (0, b"TZif"),
        (0, b"SQLite format 3\0"),
        (0, b"GVariant"),
        (0, b"GOBJ\nMETADATA"),
        (2, b"\r\n"),
    ];
    let is_control = |byte: &u8| matches!(byte, 0..=8 | 0x0e..=0x1a | 0x1c..=0x1f);
    head.iter().any(is_control)
        && !HARMLESS_FORMATS
            .iter()
            .any(|(offset, signature)| matches_signature_at(head, *offset, signature))
}

#[derive(Default)]
pub(super) struct FileBlockSearch {
    window: Vec<u8>,
    window_offset: u64,
    pub(super) windows_program: bool,
    pub(super) python_packaged: bool,
}

impl FileBlockSearch {
    const LONGEST_HEADER_BYTES: usize = 1024;

    pub(super) fn add_block(&mut self, block: &[u8]) {
        if self.windows_program && self.python_packaged {
            return;
        }
        let kept = self.window.len().min(Self::LONGEST_HEADER_BYTES);
        let dropped = self.window.len() - kept;
        self.window.drain(..dropped);
        self.window_offset += dropped as u64;
        self.window.extend_from_slice(block);
        self.windows_program = self.windows_program
            || memmem::find_iter(&self.window, b"MZ")
                .filter(|offset| self.window_offset + *offset as u64 > 0)
                .any(|offset| is_pe(&self.window[offset..]));
        self.python_packaged = self.python_packaged || has_python_package_mark(&self.window);
    }
}

fn has_python_package_mark(bytes: &[u8]) -> bool {
    memmem::find_iter(bytes, PYINSTALLER_MAGIC)
        .any(|offset| is_pyinstaller_cookie(&bytes[offset..]))
        || memmem::find_iter(bytes, PYEMBED_HEADER)
            .any(|offset| has_pyembed_resources(&bytes[offset..]))
        || memmem::find_iter(bytes, ZSTD_MAGIC)
            .any(|offset| is_onefile_compressed_start(&bytes[..offset]))
}

fn is_pyinstaller_cookie(bytes: &[u8]) -> bool {
    const COOKIE_BYTES: u64 = 88;
    let field = |index: usize| {
        let offset = PYINSTALLER_MAGIC.len() + index * size_of::<u32>();
        read_array_at(bytes, offset).map(|bytes| u64::from(u32::from_be_bytes(bytes)))
    };
    match (field(0), field(1), field(2)) {
        (Some(archive_length), Some(toc_offset), Some(toc_length)) => {
            toc_length > 0 && archive_length == toc_offset + toc_length + COOKIE_BYTES
        }
        _ => false,
    }
}

fn has_pyembed_resources(bytes: &[u8]) -> bool {
    const BLOB_INDEX_START: &[u8] = &[1, 2];
    let sections = PYEMBED_HEADER.len();
    let lengths_and_count = [sections + 1, sections + 5, sections + 9];
    let is_not_zero =
        |offset| read_array_at(bytes, offset).is_some_and(|bytes| u32::from_le_bytes(bytes) > 0);
    bytes.get(sections).is_some_and(|count| *count > 0)
        && lengths_and_count.into_iter().all(is_not_zero)
        && matches_signature_at(bytes, sections + 13, BLOB_INDEX_START)
}

fn is_onefile_compressed_start(bytes_before_compressed: &[u8]) -> bool {
    bytes_before_compressed.ends_with(b"KAY")
}

fn is_binary_header(head: &[u8]) -> bool {
    const MACH_O_AND_FAT_MACH_O: [[u8; 4]; 6] = [
        [0xfe, 0xed, 0xfa, 0xce],
        [0xce, 0xfa, 0xed, 0xfe],
        [0xfe, 0xed, 0xfa, 0xcf],
        [0xcf, 0xfa, 0xed, 0xfe],
        [0xca, 0xfe, 0xba, 0xbe],
        [0xca, 0xfe, 0xba, 0xbf],
    ];
    head.starts_with(b"\x7fELF")
        || head.starts_with(b"\0asm")
        || MACH_O_AND_FAT_MACH_O
            .iter()
            .any(|magic| head.starts_with(magic))
        || is_pe(head)
}

fn archive_format(head: &[u8]) -> Option<ArchiveFormat> {
    const OTHER_ARCHIVES_AND_DISK_IMAGES: &[(usize, &[u8])] = &[
        (0, b"7z\xbc\xaf\x27\x1c"),
        (0, b"Rar!\x1a\x07"),
        (0, b"\xed\xab\xee\xdb"),
        (0, b"070701"),
        (0, b"070702"),
        (0, b"070707"),
        (0, b"hsqs"),
        (0, b"sqsh"),
        (0, b"QFI\xfb"),
        (0, b"KDMV"),
        (0, b"COWD"),
        (0, b"# Disk DescriptorFile"),
        (0, b"conectix"),
        (0, b"vhdxfile"),
        (8, b"AI\x01"),
        (8, b"AI\x02"),
        (1024, b"\xe2\xe1\xf5\xe0"),
        (32769, b"CD001"),
    ];
    let has = |offset, signature| matches_signature_at(head, offset, signature);
    if has(0, b"PK\x03\x04") || has(0, b"PK\x05\x06") || has(0, b"PK\x07\x08") {
        Some(ArchiveFormat::Zip)
    } else if has(0, b"!<arch>\n") || has(0, b"!<thin>\n") {
        Some(ArchiveFormat::Ar)
    } else if has(257, b"ustar") || has_old_tar_header(head) {
        Some(ArchiveFormat::Tar)
    } else if OTHER_ARCHIVES_AND_DISK_IMAGES
        .iter()
        .any(|(offset, signature)| has(*offset, signature))
        || has_binary_cpio_header(head)
        || has_ext4_header(head)
    {
        Some(ArchiveFormat::ReadableOnlyByOtherTools)
    } else if has(512, b"EFI PART") || has(4096, b"EFI PART") || has_mbr_partition(head) {
        Some(ArchiveFormat::RawDiskImage)
    } else {
        None
    }
}

fn has_old_tar_header(head: &[u8]) -> bool {
    const CHECKSUM: std::ops::Range<usize> = 148..156;
    let Some(header) = head.get(..512) else {
        return false;
    };
    let digits = header[CHECKSUM]
        .trim_ascii_start()
        .split(|byte| matches!(byte, b' ' | b'\0'))
        .next()
        .and_then(|digits| std::str::from_utf8(digits).ok())
        .and_then(|digits| u32::from_str_radix(digits, 8).ok());
    let sum: u32 = header
        .iter()
        .enumerate()
        .map(|(index, byte)| {
            if CHECKSUM.contains(&index) {
                u32::from(b' ')
            } else {
                u32::from(*byte)
            }
        })
        .sum();
    header[0] != 0 && digits == Some(sum)
}

fn has_binary_cpio_header(head: &[u8]) -> bool {
    const MAGIC: u16 = 0o070707;
    let read_u16 = match read_array_at(head, 0) {
        Some(magic) if u16::from_le_bytes(magic) == MAGIC => u16::from_le_bytes,
        Some(magic) if u16::from_be_bytes(magic) == MAGIC => u16::from_be_bytes,
        _ => return false,
    };
    let has_file_type = read_array_at(head, 6).map(read_u16).is_some_and(|mode| {
        matches!(
            mode & 0o170_000,
            0o040_000 | 0o100_000 | 0o120_000 | 0o020_000 | 0o060_000 | 0o010_000 | 0o140_000
        )
    });
    let name_ends_with_nul = read_array_at(head, 20)
        .map(read_u16)
        .is_some_and(|length| length > 1 && head.get(25 + usize::from(length)) == Some(&0));
    has_file_type && name_ends_with_nul
}

fn has_ext4_header(head: &[u8]) -> bool {
    const SUPERBLOCK: usize = 1024;
    let field = |offset| read_array_at(head, SUPERBLOCK + offset).map(u32::from_le_bytes);
    matches_signature_at(head, SUPERBLOCK + 56, b"\x53\xef")
        && field(0).is_some_and(|inodes| inodes > 0)
        && field(24).is_some_and(|log_block_size| log_block_size <= 6)
        && field(76).is_some_and(|revision| revision <= 1)
}

fn has_mbr_partition(head: &[u8]) -> bool {
    let Some(partitions) = head.get(446..510) else {
        return false;
    };
    let (partitions, _) = partitions.as_chunks::<16>();
    matches_signature_at(head, 510, b"\x55\xaa")
        && partitions
            .iter()
            .all(|partition| matches!(partition[0], 0 | 0x80))
        && partitions
            .iter()
            .any(|partition| partition[4] != 0 && partition[12..16] != [0; 4])
}

fn has_vhd_footer(file: &File, size: u64) -> io::Result<bool> {
    let Some(offset) = size.checked_sub(VHD_FOOTER_BYTES) else {
        return Ok(false);
    };
    let mut cookie = [0; 8];
    read_from_offset(file, &mut cookie, offset)?;
    Ok(&cookie == b"conectix")
}

fn has_zip_end_record(file: &File, size: u64) -> io::Result<bool> {
    let longest = ZIP_END_RECORD_BYTES + usize::from(u16::MAX);
    let length = usize::try_from(size).unwrap_or(longest).min(longest);
    let mut tail = vec![0; length];
    let filled = read_from_offset(file, &mut tail, size - length as u64)?;
    tail.truncate(filled);
    Ok(tail
        .windows(ZIP_END_RECORD_BYTES)
        .enumerate()
        .any(|(start, record)| {
            record.starts_with(b"PK\x05\x06")
                && start
                    + ZIP_END_RECORD_BYTES
                    + usize::from(u16::from_le_bytes([record[20], record[21]]))
                    == tail.len()
        }))
}
