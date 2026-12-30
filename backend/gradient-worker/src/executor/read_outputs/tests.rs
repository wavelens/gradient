/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::symlink;

use gradient_wire::PROTO_VERSIONS;
use gradient_wire::codec::Proto as _;
use gradient_wire::constants::{BUILT_IN_PATTERNS, BUILT_IN_PATTERNS_MARKER};
use gradient_wire::session::frame::MAX_PROTO_MESSAGE_SIZE;
use harmonia_file_nar::NarByteStream;
use tempfile::TempDir;

use super::*;
use crate::executor::hash::hash_store_path;

const BASH: &str = "/nix/store/00000000000000000000000000000000-bash";
const CARGO_LOCK_PATH: &str = "/nix/store/11111111111111111111111111111111-Cargo.lock";
const RUST_HELLO: &[u8] = include_bytes!("../../../fixtures/rust-hello");
const GO_HELLO: &[u8] = include_bytes!("../../../fixtures/go-hello");
const MIB: usize = 1024 * 1024;
const LONGEST_NAME_BYTES: usize = 4096;

fn built_in() -> Vec<String> {
    BUILT_IN_PATTERNS
        .iter()
        .map(|pattern| (*pattern).to_owned())
        .collect()
}

fn paths(files: &[OutputFile]) -> Vec<&str> {
    files.iter().map(|file| file.path.as_str()).collect()
}

fn text_paths(report: &OutputFileReport) -> Vec<&str> {
    report.texts.iter().map(|text| text.path.as_str()).collect()
}

fn temp_dir_with_files(files: &[(&str, &[u8])]) -> TempDir {
    let tree = tempfile::tempdir().unwrap();
    for (path, content) in files {
        let path = tree.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    tree
}

async fn report_from_temp_files(files: &[(&str, &[u8])]) -> OutputFileReport {
    let tree = temp_dir_with_files(files);
    read_matching_files_from_store_path(tree.path(), &built_in())
        .await
        .expect("read")
}

fn make_file_executable(path: &Path) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn tar_from_raw_entries(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    for (name, content) in entries {
        let mut header = tar::Header::new_ustar();
        header.as_old_mut().name[..name.len()].copy_from_slice(name);
        header.set_size(content.len() as u64);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        archive.append(&header, *content).unwrap();
    }
    archive.into_inner().unwrap()
}

fn build_zip_archive(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    for (name, content) in files {
        archive
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(content).unwrap();
    }
    archive.finish().unwrap().into_inner()
}

fn build_ar_archive(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = b"!<arch>\n".to_vec();
    for (name, content) in files {
        let size = content.len();
        writeln!(
            archive,
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}`",
            0, 0, 0, 644
        )
        .unwrap();
        archive.extend_from_slice(content);
        if size % 2 == 1 {
            archive.push(b'\n');
        }
    }
    archive
}

fn gzip(content: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(content).unwrap();
    encoder.finish().unwrap()
}

fn xz(content: &[u8]) -> Vec<u8> {
    let mut encoder = xz2::write::XzEncoder::new(Vec::new(), 1);
    encoder.write_all(content).unwrap();
    encoder.finish().unwrap()
}

fn bzip2(content: &[u8]) -> Vec<u8> {
    let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    encoder.write_all(content).unwrap();
    encoder.finish().unwrap()
}

fn zstd(content: &[u8]) -> Vec<u8> {
    zstd::encode_all(content, 1).unwrap()
}

fn bytes_with_signature(length: usize, offset: usize, signature: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; length];
    bytes[offset..offset + signature.len()].copy_from_slice(signature);
    bytes
}

fn windows_program(data_section: &[u8]) -> Vec<u8> {
    windows_program_with_headers(data_section, 3, None)
}

fn windows_program_for(subsystem: u16, dotnet_header: Option<u32>) -> Vec<u8> {
    windows_program_with_headers(b"text", subsystem, dotnet_header)
}

fn windows_program_with_headers(
    data_section: &[u8],
    subsystem: u16,
    dotnet_header: Option<u32>,
) -> Vec<u8> {
    const OPTIONAL_HEADER_OFFSET: usize = 0x40 + 24;
    const SIGNATURE_OFFSET: u32 = 0x40;
    const OPTIONAL_HEADER_BYTES: u16 = 240;
    const DATA_OFFSET: u32 = 0x200;
    let size = u32::try_from(data_section.len()).unwrap();

    let mut file = b"MZ".to_vec();
    file.resize(0x3c, 0);
    file.extend(SIGNATURE_OFFSET.to_le_bytes());
    file.extend(b"PE\0\0");
    file.extend(0x8664u16.to_le_bytes());
    file.extend(1u16.to_le_bytes());
    file.extend([0; 12]);
    file.extend(OPTIONAL_HEADER_BYTES.to_le_bytes());
    file.extend(0x22u16.to_le_bytes());
    file.extend(0x20bu16.to_le_bytes());
    file.resize(file.len() + usize::from(OPTIONAL_HEADER_BYTES) - 2, 0);
    let mut put = |offset: usize, bytes: &[u8]| {
        let start = OPTIONAL_HEADER_OFFSET + offset;
        file[start..start + bytes.len()].copy_from_slice(bytes);
    };
    put(68, &subsystem.to_le_bytes());
    put(108, &16u32.to_le_bytes());
    put(
        112 + 14 * 8,
        &dotnet_header.unwrap_or_default().to_le_bytes(),
    );
    file.extend(b".data\0\0\0");
    for value in [size, 0x1000, size, DATA_OFFSET, 0, 0, 0, 0xc000_0040] {
        file.extend(value.to_le_bytes());
    }
    file.resize(DATA_OFFSET as usize, 0);
    file.extend_from_slice(data_section);
    file
}

#[test]
fn only_the_first_dynamic_segment_of_a_program_is_read() {
    let program = ProgramFile {
        file_type: object::elf::ET_DYN,
        entry_point: 1,
        dynamic_entries: &[(
            u64::from(object::elf::DT_FLAGS_1),
            u64::from(object::elf::DF_1_PIE),
        )],
        later_soname_segments: 60_000,
        ..ProgramFile::default()
    };

    assert!(program.read().static_binary);
}

#[derive(Default)]
struct ProgramFile<'a> {
    file_type: u16,
    entry_point: u64,
    has_interpreter: bool,
    dynamic_entries: &'a [(u64, u64)],
    later_soname_segments: usize,
    sections: &'a [(&'a str, &'a [u8])],
}

impl ProgramFile<'_> {
    const HEADER_BYTES: usize = 64;
    const SEGMENT_HEADER_BYTES: usize = 56;

    fn to_bytes(&self) -> Vec<u8> {
        let dynamic: Vec<u8> = self
            .dynamic_entries
            .iter()
            .flat_map(|(tag, value)| [tag.to_le_bytes(), value.to_le_bytes()])
            .flatten()
            .collect();
        let mut segments: Vec<(u32, &[u8])> = Vec::new();
        if self.has_interpreter {
            segments.push((object::elf::PT_INTERP, b"/lib/ld.so\0"));
        }
        if !dynamic.is_empty() {
            segments.push((object::elf::PT_DYNAMIC, &dynamic));
        }
        let soname: Vec<u8> = [u64::from(object::elf::DT_SONAME), 1]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect();
        for _ in 0..self.later_soname_segments {
            segments.push((object::elf::PT_DYNAMIC, &soname));
        }

        let mut content = Vec::new();
        let content_start = Self::HEADER_BYTES + segments.len() * Self::SEGMENT_HEADER_BYTES;
        let mut segment_headers = Vec::new();
        for (kind, data) in &segments {
            let offset = (content_start + content.len()) as u64;
            let size = data.len() as u64;
            segment_headers.extend(kind.to_le_bytes());
            segment_headers.extend(4u32.to_le_bytes());
            for value in [offset, 0, 0, size, size, 8] {
                segment_headers.extend(value.to_le_bytes());
            }
            content.extend_from_slice(data);
        }

        let mut section_names = b"\0".to_vec();
        let mut sections: Vec<(usize, u32, u64, u64)> = vec![(0, 0, 0, 0)];
        for (name, data) in self.sections {
            let offset = (content_start + content.len()) as u64;
            sections.push((section_names.len(), 1, offset, data.len() as u64));
            section_names.extend_from_slice(name.as_bytes());
            section_names.push(0);
            content.extend_from_slice(data);
        }
        let names_name = section_names.len();
        section_names.extend_from_slice(b".shstrtab\0");
        let names_offset = (content_start + content.len()) as u64;
        sections.push((names_name, 3, names_offset, section_names.len() as u64));
        content.extend_from_slice(&section_names);

        let half = |value: usize| u16::try_from(value).unwrap().to_le_bytes();
        let mut file = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0".to_vec();
        file.extend(self.file_type.to_le_bytes());
        file.extend(62u16.to_le_bytes());
        file.extend(1u32.to_le_bytes());
        file.extend(self.entry_point.to_le_bytes());
        file.extend((Self::HEADER_BYTES as u64).to_le_bytes());
        file.extend(((content_start + content.len()) as u64).to_le_bytes());
        file.extend(0u32.to_le_bytes());
        for value in [
            Self::HEADER_BYTES,
            Self::SEGMENT_HEADER_BYTES,
            segments.len(),
            64,
            sections.len(),
            sections.len() - 1,
        ] {
            file.extend(half(value));
        }
        file.extend(segment_headers);
        file.extend(content);
        for (name, kind, offset, size) in sections {
            file.extend(u32::try_from(name).unwrap().to_le_bytes());
            file.extend(kind.to_le_bytes());
            for value in [0, 0, offset, size, 0, 1, 0] {
                file.extend(value.to_le_bytes());
            }
        }
        file
    }

    fn read(&self) -> CompiledProgram {
        let mut program = CompiledProgram::default();
        read_compiled_program(self.to_bytes().as_slice(), &mut program).unwrap();
        program
    }
}

#[tokio::test]
async fn license_texts_in_a_licenses_folder_are_read_in_a_folder_and_in_an_archive() {
    let archive = tar_from_raw_entries(&[(b"app-1.0/LICENSES/MIT.txt", b"MIT")]);
    let report = report_from_temp_files(&[
        ("LICENSES/GPL-3.0-only.txt", b"GPL"),
        ("a.tar", &archive),
        ("docs/GPL-3.0-only.txt", b"GPL"),
    ])
    .await;
    assert_eq!(
        text_paths(&report),
        [
            "LICENSES/GPL-3.0-only.txt",
            "a.tar!/app-1.0/LICENSES/MIT.txt"
        ]
    );
}

#[tokio::test]
async fn kinds_and_texts_of_a_plain_output() {
    let tree = temp_dir_with_files(&[
        ("bin/app", b"\x7fELF"),
        ("bin/run.sh", b"#!/bin/sh\n"),
        ("share/readme.txt", b"read me"),
        ("share/data.zip", b"PK\x03\x04"),
        ("LICENSE", b"MIT"),
        ("custom.lock", b"lock"),
    ]);
    make_file_executable(&tree.path().join("bin/run.sh"));

    let report = read_matching_files_from_store_path(tree.path(), &built_in())
        .await
        .expect("read");

    assert_eq!(
        paths(&report.files),
        ["bin/app", "bin/run.sh", "share/data.zip"]
    );
    assert!(report.files[0].executable && !report.files[0].structured);
    assert!(report.files[1].executable && !report.files[1].archive);
    assert!(report.files[2].archive && report.files[2].structured);
    assert_eq!(text_paths(&report), ["LICENSE", "custom.lock"]);
    assert_eq!(report.texts[1].text, b"lock");
    assert_eq!(report.complete_patterns, [BUILT_IN_PATTERNS_MARKER]);
    let mut nar = NarByteStream::new(tree.path().to_path_buf());
    let mut sha256 = Sha256::new();
    while let Some(chunk) = futures::StreamExt::next(&mut nar).await {
        sha256.update(chunk.unwrap());
    }
    assert_eq!(
        report.nar_hash,
        gradient_worker_client::nar::sha256_digest_nix32(&sha256.finalize())
    );
}

#[tokio::test]
async fn short_hashes_are_sorted_and_without_duplicates() {
    let report =
        report_from_temp_files(&[("a", b"hello\n"), ("b", b"hello\n"), ("c", b"other")]).await;

    let hashes: Vec<&[u8]> = report.short_file_hashes.chunks(SHORT_HASH_BYTES).collect();
    assert_eq!(hashes.len(), 2);
    assert!(hashes.is_sorted());
    assert!(hashes.contains(&b"\x58\x91\xb5\xb5\x22\xd5\xdf\x08".as_slice()));
}

#[tokio::test]
async fn texts_inside_a_source_tarball_are_found() {
    let tar = tar_from_raw_entries(&[
        (b"app-1.0/Cargo.lock", b"lock"),
        (b"./app-1.0/LICENSE", b"MIT"),
        (b"app-1.0/src/main.rs", b"fn main() {}"),
    ]);

    for (name, content) in [
        ("src.tar", tar.clone()),
        ("src.tar.gz", gzip(&tar)),
        ("src.tar.xz", xz(&tar)),
        ("src.tar.bz2", bzip2(&tar)),
        ("src.tar.zst", zstd(&tar)),
    ] {
        let report = report_from_temp_files(&[(name, &content)]).await;

        assert_eq!(paths(&report.files), [name]);
        assert!(report.files[0].archive && report.files[0].structured);
        assert!(!report.files[0].executable);
        assert_eq!(
            text_paths(&report),
            [
                format!("{name}!/app-1.0/Cargo.lock"),
                format!("{name}!/app-1.0/LICENSE"),
            ]
        );
        assert_eq!(report.texts[0].text, b"lock");
        assert!(report.skipped.is_empty());
    }
}

async fn ecosystems(files: &[(&str, &[u8])]) -> Option<Vec<String>> {
    report_from_temp_files(files).await.read_result?.ecosystems
}

fn known(names: &[&str]) -> Option<Vec<String>> {
    Some(names.iter().map(|name| (*name).to_owned()).collect())
}

#[tokio::test]
async fn a_source_names_the_ecosystems_of_the_packages_it_brings_along() {
    let bundled = tar_from_raw_entries(&[
        (b"app-1.0/Cargo.lock", b"lock"),
        (b"app-1.0/package.json", b"{}"),
        (b"app-1.0/node_modules/left-pad/index.css", b"1"),
    ]);
    let zip = build_zip_archive(&[("wheels/six-1.0-py3-none-any.whl", b"PK")]);

    assert_eq!(ecosystems(&[("Cargo.lock", b"lock")]).await, known(&[]));
    for archive in [bundled.clone(), gzip(&bundled)] {
        assert_eq!(ecosystems(&[("src", &archive)]).await, known(&["npm"]));
    }
    assert_eq!(ecosystems(&[("src.zip", &zip)]).await, known(&["pypi"]));
    let cut_off = &gzip(&bundled)[..40];
    assert_eq!(ecosystems(&[("src.tar.gz", cut_off)]).await, None);
}

#[tokio::test]
async fn a_source_is_unknown_with_an_archive_that_was_not_read() {
    let seven_zip = b"7z\xbc\xaf\x27\x1c".as_slice();
    for path in ["libs.7z", "tests/libs.7z", "docs/libs.7z"] {
        assert_eq!(ecosystems(&[(path, seven_zip)]).await, None, "{path}");
    }
    let cut_off = &gzip(&[b'a'; 1000])[..15];
    assert_eq!(ecosystems(&[("tests/data.gz", cut_off)]).await, None);
    for path in ["app-1.0/contrib/lib.tar.gz", "app-1.0/tests/data/old.zip"] {
        let nested = tar_from_raw_entries(&[(path.as_bytes(), b"x")]);
        assert_eq!(ecosystems(&[("src.tar", &nested)]).await, None, "{path}");
    }
}

#[tokio::test]
async fn a_source_is_unknown_with_an_archive_of_a_format_the_worker_does_not_know() {
    let lzip = b"LZIP\x01\x0c".as_slice();
    for path in ["tools/extra.tar.lz", "tools/extra.tar.lzma"] {
        assert_eq!(ecosystems(&[(path, lzip)]).await, None, "{path}");
    }
    let folder = tempfile::tempdir().unwrap();
    let location = folder
        .path()
        .join("0c0lgrrgl3gzbxbqbkpnwwzkgjs9dfsq-source.tar.lz");
    std::fs::write(&location, lzip).unwrap();
    let patterns = built_in();
    let report = read_matching_files_from_store_path(&location, &patterns);
    let result = report.await.unwrap().read_result.unwrap();
    assert_eq!(result.ecosystems, None);
    assert_eq!(result.extra_source_ecosystems, None);
}

#[tokio::test]
async fn a_package_file_that_was_not_opened_is_reported() {
    let wheel = build_zip_archive(&[("tool/LICENSE", b"GPL")]);
    let endings = ["whl", "jar", "gem", "crate", "egg", "nupkg", "phar"];
    for ending in endings {
        let path = format!("app-1.0/wheels/tool.{ending}");
        let tar = gzip(&tar_from_raw_entries(&[(path.as_bytes(), &wheel)]));
        let zip = build_zip_archive(&[(&path, &wheel)]);
        for (name, archive) in [("src.tar.gz", &tar), ("src.zip", &zip)] {
            let report = report_from_temp_files(&[(name, archive)]).await;
            let result = report.read_result.unwrap();
            assert!(result.has_unopened_package_files, "{name} {path}");
            assert!(result.ecosystems.is_some(), "{name} {path}");
        }
    }
    for (path, content, expected) in [
        ("wheels/tool.whl", wheel.as_slice(), false),
        ("wheels/Tool.JAR", b"text", true),
        ("web/app.min.js", b"text", false),
    ] {
        let report = report_from_temp_files(&[(path, content)]).await;
        let result = report.read_result.unwrap();
        assert_eq!(result.has_unopened_package_files, expected, "{path}");
    }
}

#[tokio::test]
async fn the_top_folder_of_a_source_archive_is_no_documentation_folder() {
    let archive = tar_from_raw_entries(&[
        (b"docs/web/yarn.lock", b"lock"),
        (b"docs/web/dist/app.js", b"1"),
    ]);
    let folder = tempfile::tempdir().unwrap();
    let location = folder
        .path()
        .join("0c0lgrrgl3gzbxbqbkpnwwzkgjs9dfsq-docs.tar");
    std::fs::write(&location, &archive).unwrap();
    let patterns = built_in();
    let report = read_matching_files_from_store_path(&location, &patterns);
    let result = report.await.unwrap().read_result.unwrap();
    assert_eq!(result.ecosystems, known(&["web-files"]));
    assert_eq!(result.extra_source_ecosystems, known(&["web-files"]));

    let files = [("docs.tar", archive.as_slice())];
    assert_eq!(ecosystems(&files).await, known(&["web-files"]));
    let files = [("docs/web/dist/app.js", b"1".as_slice())];
    let result = report_from_temp_files(&files).await.read_result.unwrap();
    let docs = known(&["web-files-of-docs-and-tests"]);
    assert_eq!(result.ecosystems, docs);
    assert_eq!(result.extra_source_ecosystems, docs);
}

#[tokio::test]
async fn packages_in_a_nested_archive_are_found_by_the_outer_path() {
    let left_pad = gzip(&tar_from_raw_entries(&[(b"package/package.json", b"{}")]));
    let six = gzip(&tar_from_raw_entries(&[(b"six-1.16/setup.py", b"")]));
    let zlib = gzip(&tar_from_raw_entries(&[(b"zlib-1.3/inflate.c", b"")]));
    let zipped = build_zip_archive(&[("setup.py", b"")]);
    for (path, archive, ecosystem) in [
        ("third_party/left-pad-1.3.0.tgz", &left_pad, "npm"),
        ("pip-cache/six-1.16.tar.gz", &six, "pypi"),
        ("pip-cache/six.zip", &zipped, "pypi"),
        ("zlib-1.3.tar.gz", &zlib, "c"),
    ] {
        let files = [(path, archive.as_slice())];
        assert_eq!(ecosystems(&files).await, known(&[ecosystem]), "{path}");
    }
}

#[tokio::test]
async fn a_source_archive_that_is_the_store_path_does_not_list_its_own_manifest() {
    let folder = tempfile::tempdir().unwrap();
    let location = folder
        .path()
        .join("0c0lgrrgl3gzbxbqbkpnwwzkgjs9dfsq-source.tar");
    let own = tar_from_raw_entries(&[(b"app-1.0/package.json", b"{}")]);
    std::fs::write(&location, own).unwrap();
    let patterns = built_in();
    let report = read_matching_files_from_store_path(&location, &patterns);
    let result = report.await.unwrap().read_result.unwrap();
    assert_eq!(result.ecosystems, known(&[]));
}

#[tokio::test]
async fn source_root_files_are_bundled_package_only_for_additional_source_not_main_source() {
    let zlib = tar_from_raw_entries(&[(b"zlib-1.3/inflate.c", b"")]);
    let left_pad = tar_from_raw_entries(&[(b"package/package.json", b"{}")]);
    let folder = tempfile::tempdir().unwrap();
    let location = folder.path().join("checkout-zlib-1.3-source");
    std::fs::create_dir(&location).unwrap();
    std::fs::write(location.join("inflate.c"), "").unwrap();
    let write = |name: &str, content: &[u8]| {
        let location = folder.path().join(name);
        std::fs::write(&location, content).unwrap();
        location
    };
    for (location, ecosystem) in [
        (write("download-zlib-1.3.tar", &zlib), "c"),
        (write("download-left-pad-1.3.0.tar", &left_pad), "npm"),
        (write("download-inflate.c", b""), "c"),
        (location, "c"),
    ] {
        let patterns = built_in();
        let report = read_matching_files_from_store_path(&location, &patterns);
        let result = report.await.unwrap().read_result.unwrap();
        assert_eq!(result.ecosystems, known(&[]), "{location:?}");
        let extra = result.extra_source_ecosystems;
        assert_eq!(extra, known(&[ecosystem]), "{location:?}");
    }
}

#[tokio::test]
async fn a_program_for_windows_is_marked() {
    const DOTNET: Option<u32> = Some(0x2008);
    let files = [
        ("a.exe", windows_program(b"text"), true),
        ("b.exe", b"\x7fELF".to_vec(), false),
        ("c.exe", windows_program_for(2, None), true),
        ("d.efi", windows_program_for(10, None), false),
        ("e.dll", windows_program_for(3, DOTNET), false),
    ];
    let contents: Vec<(&str, &[u8])> = (files.iter())
        .map(|(path, content, _)| (*path, content.as_slice()))
        .collect();
    let report = report_from_temp_files(&contents).await;
    assert_eq!(report.files.len(), files.len());
    for (file, (path, _, expected)) in report.files.iter().zip(&files) {
        assert_eq!(file.windows_program, *expected, "{path}");
    }
}

#[tokio::test]
async fn a_file_that_can_hide_a_windows_program_is_reported() {
    let embedded = [
        b"\x7fELF",
        [b'a'; 200_000].as_slice(),
        &windows_program(b"x"),
    ]
    .concat();
    let firmware = [b"_FVH".as_slice(), &[0; 100]].concat();
    for (content, expected) in [
        (embedded.as_slice(), true),
        (&firmware, true),
        (&gzip(&firmware), true),
        (&windows_program(b"text"), false),
        (b"\x7fELF", false),
        (b"\x89PNG\r\n\x1a\n\0\0", false),
        (&gzip(b"text"), false),
        (b"plain text MZ", false),
    ] {
        let report = report_from_temp_files(&[("data", content)]).await;
        let result = report.read_result.unwrap();
        assert_eq!(
            result.may_contain_windows_program, expected,
            "{content:.20?}"
        );
        assert!(result.has_regular_files);
    }
}

fn pyinstaller_program(archive_length: u32, size: usize) -> Vec<u8> {
    let mut program = b"\x7fELF".to_vec();
    program.resize(size, 0);
    program.extend_from_slice(b"MEI\x0c\x0b\x0a\x0b\x0e");
    for field in [archive_length, 1000, 200, 313] {
        program.extend_from_slice(&field.to_be_bytes());
    }
    program.extend_from_slice(&[0; 64]);
    program
}

fn pyoxidizer_program(resource_count: u32) -> Vec<u8> {
    let mut program = b"\x7fELF code pyembed\x03\x02".to_vec();
    for field in [26_u32, resource_count, 40] {
        program.extend_from_slice(&field.to_le_bytes());
    }
    program.extend_from_slice(&[1, 2, 5]);
    program
}

#[tokio::test]
async fn a_program_with_packaged_python_is_marked() {
    let compressed = zstd(b"python");
    let nuitka = |mark: &[u8]| [b"\x7fELF code ", mark, &compressed].concat();
    let zip = |script: &str, member: &str| {
        let archive = build_zip_archive(&[(member, b"print()")]);
        [script.as_bytes(), &archive].concat()
    };
    let python = "#!/usr/bin/env python3\n";
    let last_bytes_of_a_block = 128 * 1024 - 10;
    for (name, content, expected) in [
        ("pyinstaller", pyinstaller_program(1288, 500), true),
        (
            "pyinstaller across two blocks",
            pyinstaller_program(1288, last_bytes_of_a_block),
            true,
        ),
        (
            "pyinstaller magic without an archive",
            pyinstaller_program(0, 500),
            false,
        ),
        (
            "pyinstaller magic at the end",
            b"\x7fELF MEI\x0c\x0b\x0a\x0b\x0e".to_vec(),
            false,
        ),
        (
            "pyinstaller archive without a program",
            pyinstaller_program(1288, 500)[4..].to_vec(),
            false,
        ),
        ("nuitka", nuitka(b"KAY"), true),
        ("compressed data in a program", nuitka(b""), false),
        ("nuitka mark as text", b"\x7fELF code KAY".to_vec(), false),
        ("pyoxidizer", pyoxidizer_program(2), true),
        ("pyoxidizer without packages", pyoxidizer_program(0), false),
        (
            "pyoxidizer header as text",
            b"\x7fELF pyembed\x03invalid header and more".to_vec(),
            false,
        ),
        ("zipapp", zip(python, "__main__.py"), true),
        (
            "zipapp without a script line",
            zip("", "__main__.py"),
            false,
        ),
        ("script with a zip archive", zip(python, "data.txt"), false),
        (
            "script with a main module in a folder",
            zip(python, "app/__main__.py"),
            false,
        ),
    ] {
        let report = report_from_temp_files(&[("app.py", &content)]).await;
        let marked: Vec<bool> = (report.files.iter())
            .map(|file| file.python_packaged)
            .collect();
        assert_eq!(marked, [expected], "{name}");
    }
}

#[tokio::test]
async fn only_the_archive_with_the_main_module_is_marked() {
    let script = |member| {
        let archive = build_zip_archive(&[(member, b"print()".as_slice())]);
        [b"#!/bin/python3\n".as_slice(), &archive].concat()
    };
    let (first, second) = (script("__main__.py"), script("data.txt"));
    let report = report_from_temp_files(&[("a", &first), ("b", &second)]).await;
    let marked: Vec<bool> = (report.files.iter())
        .map(|file| file.python_packaged)
        .collect();
    assert_eq!(marked, [true, false]);
}

#[tokio::test]
async fn an_output_with_only_links_has_no_regular_files() {
    let folder = tempfile::tempdir().unwrap();
    symlink("/nix/store/a", folder.path().join("lib")).unwrap();
    let patterns = built_in();
    let report = read_matching_files_from_store_path(folder.path(), &patterns);
    let result = report.await.unwrap().read_result.unwrap();
    assert!(!result.has_regular_files);
}

#[tokio::test]
async fn package_manifests_of_a_pnpm_store_are_found_by_their_content() {
    let stored = |first: &str| format!("v11/files/00/{first}{}", "0".repeat(126 - first.len()));
    let manifest = br#"{ "name": "left-pad", "version": "1.3.0", "license": "WTFPL" }"#;
    let nested = br#"{ "type": "module" }"#;
    let files: [(String, &[u8]); 5] = [
        (stored("a"), manifest),
        (stored("b"), nested),
        (stored("c"), b"module.exports = {};"),
        (stored("d"), b"{ function }"),
        ("v11/files/00/short".to_owned(), manifest),
    ];
    let mut archive = tar::Builder::new(Vec::new());
    for (path, content) in &files {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_cksum();
        archive.append_data(&mut header, path, *content).unwrap();
    }
    let archive = zstd(&archive.into_inner().unwrap());
    let packed = report_from_temp_files(&[("pnpm-store.tar.zst", &archive)]).await;
    let as_folder: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(path, content)| (path.as_str(), *content))
        .collect();
    let unpacked = report_from_temp_files(&as_folder).await;

    let path = format!("{}/package.json", stored("a"));
    assert_eq!(text_paths(&packed), [format!("pnpm-store.tar.zst!/{path}")]);
    assert_eq!(packed.texts[0].text, manifest);
    assert!(packed.skipped.is_empty());
    assert_eq!(text_paths(&unpacked), [path]);
    assert!(unpacked.skipped.is_empty());
}

#[tokio::test]
async fn too_large_broken_and_cut_off_files_of_a_pnpm_store_are_left_out() {
    let stored = |first: &str| format!("v11/files/00/{first}{}", "0".repeat(126 - first.len()));
    let manifest = |padding: usize| {
        let text = r#"{ "name": "left-pad", "version": "1.3.0", "license": "WTFPL" }"#;
        format!("{text}{}", " ".repeat(padding)).into_bytes()
    };
    let largest = manifest(MIB - manifest(0).len());
    let files = [
        (stored("a"), manifest(MIB)),
        (
            stored("b"),
            br#"{ "name": "left-pad", "version": "#.to_vec(),
        ),
        (stored("c"), largest),
        (stored("d"), manifest(0)),
    ];
    let mut archive = tar::Builder::new(Vec::new());
    for (path, content) in &files {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_cksum();
        let content = content.as_slice();
        archive.append_data(&mut header, path, content).unwrap();
    }
    let archive = archive.into_inner().unwrap();
    let start_of_last = archive.len() - 2 * 512 - 512;
    let archive = zstd(&archive[..start_of_last + 20]);
    let cut = report_from_temp_files(&[("pnpm-store.tar.zst", &archive)]).await;
    let found = |name: &str| format!("{}/package.json", stored(name));
    assert_eq!(
        text_paths(&cut),
        [format!("pnpm-store.tar.zst!/{}", found("c"))]
    );
    assert_eq!(cut.skipped, ["pnpm-store.tar.zst"]);

    let as_folder: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(path, content)| (path.as_str(), content.as_slice()))
        .collect();
    let unpacked = report_from_temp_files(&as_folder).await;
    assert_eq!(text_paths(&unpacked), [found("c"), found("d")]);
    assert!(unpacked.skipped.is_empty());
}

#[tokio::test]
async fn long_names_in_a_tar_are_complete() {
    let folder = "a".repeat(150);
    let gnu_path = format!("{folder}/Cargo.lock");
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(4);
    archive
        .append_data(&mut header, &gnu_path, &b"lock"[..])
        .unwrap();
    let pax_path = format!("{folder}/go.sum");
    archive
        .append_pax_extensions([("path", pax_path.as_bytes())])
        .unwrap();
    let mut header = tar::Header::new_ustar();
    header.set_path("short").unwrap();
    header.set_size(3);
    header.set_cksum();
    archive.append(&header, &b"sum"[..]).unwrap();

    let report = report_from_temp_files(&[("a.tar", &archive.into_inner().unwrap())]).await;

    assert_eq!(
        text_paths(&report),
        [format!("a.tar!/{gnu_path}"), format!("a.tar!/{pax_path}")]
    );
}

#[tokio::test]
async fn a_hard_link_in_a_tar_is_skipped_and_named_and_a_symlink_is_not() {
    let mut archive = tar::Builder::new(Vec::new());
    for (name, kind) in [
        ("a/LICENSE", tar::EntryType::Link),
        ("b/LICENSE", tar::EntryType::Symlink),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(0);
        archive
            .append_link(&mut header, name, "legal/text")
            .unwrap();
    }

    let report = report_from_temp_files(&[("a.tar", &archive.into_inner().unwrap())]).await;

    assert!(report.texts.is_empty());
    assert_eq!(report.skipped, ["a.tar!/a/LICENSE"]);
}

#[tokio::test]
async fn texts_inside_zip_and_ar_are_found() {
    let zip = build_zip_archive(&[("app/package-lock.json", b"{}"), ("app/main.js", b"1")]);
    let ar = build_ar_archive(&[
        ("debian-binary/", b"2.0"),
        ("//", b"a-very-long-name-of-a.lock/\n"),
        ("/0", b"long"),
        ("COPYING/", b"GPL"),
        ("#1/8", b"bsd.lockcontent"),
    ]);

    let report = report_from_temp_files(&[("a.deb", &ar), ("a.zip", &zip)]).await;

    assert_eq!(paths(&report.files), ["a.deb", "a.zip"]);
    assert_eq!(
        text_paths(&report),
        [
            "a.deb!/COPYING",
            "a.deb!/a-very-long-name-of-a.lock",
            "a.deb!/bsd.lock",
            "a.zip!/app/package-lock.json",
        ]
    );
    assert_eq!(report.texts[2].text, b"content");
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
}

#[tokio::test]
async fn an_output_that_is_itself_an_archive_is_reported_with_an_empty_path_prefix() {
    let tar = gzip(&tar_from_raw_entries(&[(b"app-1.0/LICENSE", b"MIT")]));
    let name = "22222222222222222222222222222222-src.tar.gz";
    let tree = temp_dir_with_files(&[(name, &tar)]);

    let report = read_matching_files_from_store_path(&tree.path().join(name), &built_in())
        .await
        .expect("read");

    assert_eq!(report.store_path, format!("/nix/store/{name}"));
    assert_eq!(paths(&report.files), [""]);
    assert_eq!(text_paths(&report), ["!/app-1.0/LICENSE"]);
}

#[tokio::test]
async fn a_file_over_7_mib_is_skipped_and_named() {
    let too_large = vec![b'a'; 7 * MIB + 1];
    let tar = zstd(&tar_from_raw_entries(&[
        (b"big.lock", &too_large),
        (b"small.lock", b"lock"),
    ]));

    let report = report_from_temp_files(&[
        ("LICENSE", &too_large[1..]),
        ("a.lock", &too_large),
        ("b.tar.zst", &tar),
        ("big.txt", &too_large),
    ])
    .await;

    assert_eq!(text_paths(&report), ["LICENSE", "b.tar.zst!/small.lock"]);
    assert_eq!(report.skipped, ["a.lock", "b.tar.zst!/big.lock"]);
    assert!(!report.read_stopped_at_size_limit);
}

fn write_zstd_tar_with_ten_gib_zeros(target: &Path) {
    const TEN_GIB: usize = 10 * 1024 * MIB;
    let mut header = tar::Header::new_gnu();
    header.set_path("zeros").unwrap();
    header.set_size(TEN_GIB as u64);
    header.set_cksum();
    let mut file = File::create(target).unwrap();
    file.write_all(&zstd(header.as_bytes())).unwrap();
    let zeros = zstd(&vec![0; 64 * MIB]);
    for _ in 0..TEN_GIB / (64 * MIB) {
        file.write_all(&zeros).unwrap();
    }
}

fn peak_memory_mib() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let peak_kib: usize = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|peak| peak.trim().strip_suffix(" kB"))
        .unwrap()
        .parse()
        .unwrap();
    println!("peak memory: {} MiB", peak_kib / 1024);
    peak_kib / 1024
}

fn run_ignored_test_alone(test: &str) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("executor::read_outputs::tests::{test}"),
            "--ignored",
            "--nocapture",
        ])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("{stdout}");
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(stdout.contains("1 passed"), "{stdout}");
}

#[tokio::test]
#[ignore = "started in its own process by an_expanding_archive_stops_at_the_limit_and_the_job_succeeds"]
async fn an_expanding_archive_in_its_own_process() {
    let tree = temp_dir_with_files(&[("a.lock", b"lock")]);
    write_zstd_tar_with_ten_gib_zeros(&tree.path().join("bomb.tar.zst"));
    std::fs::write(
        tree.path().join("later.tar"),
        tar_from_raw_entries(&[(b"b.lock", b"lock")]),
    )
    .unwrap();

    let report = read_matching_files_from_store_path(tree.path(), &built_in())
        .await
        .expect("read");

    assert_eq!(paths(&report.files), ["bomb.tar.zst", "later.tar"]);
    assert_eq!(text_paths(&report), ["a.lock"]);
    assert_eq!(report.skipped, ["bomb.tar.zst", "later.tar"]);
    assert!(report.read_stopped_at_size_limit);
    assert!(peak_memory_mib() < 300);
}

#[test]
fn an_expanding_archive_stops_at_the_limit_and_the_job_succeeds() {
    run_ignored_test_alone("an_expanding_archive_in_its_own_process");
}

#[tokio::test]
#[ignore = "started in its own process by one_long_name_for_many_ar_files_uses_little_memory"]
async fn one_long_name_for_many_ar_files_in_its_own_process() {
    let long_name = [&vec![b'a'; MIB - 7][..], b".lock/\n"].concat();
    let mut files: Vec<(&str, &[u8])> = vec![("//", &long_name)];
    files.resize(3000, ("/0", b""));

    let report = report_from_temp_files(&[("a.deb", &build_ar_archive(&files))]).await;

    assert!(report.texts.is_empty());
    assert_eq!(report.skipped, ["a.deb"]);
    assert!(peak_memory_mib() < 100);
}

#[test]
fn one_long_name_for_many_ar_files_uses_little_memory() {
    run_ignored_test_alone("one_long_name_for_many_ar_files_in_its_own_process");
}

#[tokio::test]
#[ignore = "started in its own process by many_names_of_the_longest_length_use_limited_memory"]
async fn many_names_of_the_longest_length_in_its_own_process() {
    let mut names = Vec::new();
    while names.len() < MIB - LONGEST_NAME_BYTES {
        names.extend(vec![b'\xff'; LONGEST_NAME_BYTES - 5]);
        names.extend(b".lock/\n");
    }
    let offsets: Vec<String> = (0..50_000).map(|offset| format!("/{offset}")).collect();
    let mut files: Vec<(&str, &[u8])> = vec![("//", &names)];
    files.extend(offsets.iter().map(|offset| (offset.as_str(), &b""[..])));

    let report = report_from_temp_files(&[("a.deb", &build_ar_archive(&files))]).await;

    let text_bytes: usize = report.texts.iter().map(|text| text.path.len()).sum();
    assert!(text_bytes <= 256 * MIB, "{text_bytes}");
    let skipped_bytes: usize = report.skipped.iter().map(String::len).sum();
    assert!(skipped_bytes <= 5 * MIB, "{skipped_bytes}");
    assert!(report.read_stopped_at_size_limit);
    assert!(peak_memory_mib() < 400);
}

#[test]
fn many_names_of_the_longest_length_use_limited_memory() {
    run_ignored_test_alone("many_names_of_the_longest_length_in_its_own_process");
}

#[test]
fn archives_are_skipped_after_the_last_allowed_entry() {
    let archives = [
        ("a.tar", tar_from_raw_entries(&[(b"a", b""), (b"b", b"")])),
        ("b.deb", build_ar_archive(&[("a", b""), ("b", b"")])),
        ("c.zip", build_zip_archive(&[("a", b""), ("b", b"")])),
    ];
    for (name, content) in &archives {
        let tree = temp_dir_with_files(&[(name, content)]);
        let read = |entries, cancel| {
            let allowance = ArchiveReadAllowance {
                remaining_entries: std::cell::Cell::new(entries),
                ..ArchiveReadAllowance::new(cancel)
            };
            let mut report = OutputVisitReport::new("/nix/store/a");
            let result = report.add_regular_file(
                &tree.path().join(name),
                (*name).to_owned(),
                &FileNamePatterns::new(&built_in()),
                &allowance,
            );
            result.map(|()| report.into_sorted_report())
        };
        let running = CancellationToken::new();
        let stopped = CancellationToken::new();
        stopped.cancel();

        let complete = read(2, running.clone()).unwrap();
        assert!(complete.skipped.is_empty(), "{name}");
        assert!(!complete.read_stopped_at_size_limit, "{name}");
        let limited = read(1, running).unwrap();
        assert_eq!(limited.skipped, [*name]);
        assert!(limited.read_stopped_at_size_limit, "{name}");
        assert!(read(2, stopped).is_err(), "{name}");
    }
}

fn write_sparse_elf_file(target: &Path, size: u64) {
    let mut packages = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
    packages.write_all(b"{}").unwrap();
    let mut program = ProgramFile {
        sections: &[(".comment", b""), (".dep-v0", &packages.finish().unwrap())],
        ..ProgramFile::default()
    }
    .to_bytes();
    let section_headers =
        usize::try_from(u64::from_le_bytes(program[40..48].try_into().unwrap())).unwrap();
    let comment = section_headers + 64;
    program[comment + 24..comment + 32].copy_from_slice(&0u64.to_le_bytes());
    program[comment + 32..comment + 40].copy_from_slice(&size.to_le_bytes());
    std::fs::write(target, program).unwrap();
    File::options()
        .write(true)
        .open(target)
        .unwrap()
        .set_len(size)
        .unwrap();
}

#[tokio::test]
#[ignore = "started in its own process by a_section_larger_than_the_limit_is_not_read"]
async fn a_section_larger_than_the_limit_in_its_own_process() {
    let tree = temp_dir_with_files(&[]);
    write_sparse_elf_file(&tree.path().join("app"), 2 * 1024 * MIB as u64);

    let report = read_matching_files_from_store_path(tree.path(), &built_in())
        .await
        .expect("read");

    assert_eq!(text_paths(&report), ["app!/.dep-v0"]);
    assert!(peak_memory_mib() < 100);
    assert_eq!(report.skipped, ["app"]);
}

#[test]
fn a_section_larger_than_the_limit_is_not_read() {
    run_ignored_test_alone("a_section_larger_than_the_limit_in_its_own_process");
}

#[tokio::test]
async fn only_the_file_with_a_too_long_path_is_skipped_in_an_archive() {
    let longest = format!("{}.lock", "a".repeat(MAX_PATH_BYTES - "a.tar!/.lock".len()));
    let too_long = format!("a{longest}");
    let tar = tar_with_long_names(&[&too_long, &longest, "z.lock"]);
    let files: [(&str, &[u8]); 3] = [(&too_long, b"1"), (&longest, b"2"), ("z.lock", b"3")];
    let table = format!("{too_long}/\n{longest}/\nz.lock/\n");
    let ar = build_ar_archive(&[
        ("//", table.as_bytes()),
        ("/0", b"1"),
        (&format!("/{}", too_long.len() + 2), b"2"),
        (&format!("/{}", too_long.len() + longest.len() + 4), b"3"),
    ]);

    let report = report_from_temp_files(&[
        ("a.tar", &tar),
        ("b.zip", &build_zip_archive(&files)),
        ("c.deb", &ar),
    ])
    .await;

    let archives = ["a.tar", "b.zip", "c.deb"];
    let expected: Vec<String> = archives
        .iter()
        .flat_map(|archive| {
            [
                format!("{archive}!/{longest}"),
                format!("{archive}!/z.lock"),
            ]
        })
        .collect();
    assert_eq!(text_paths(&report), expected);
    assert_eq!(report.skipped.len(), 3, "{:?}", report.skipped);
    for (archive, skipped) in archives.iter().zip(&report.skipped) {
        assert!(skipped.starts_with(&format!("{archive}!/aaa")), "{skipped}");
        assert!(skipped.len() < MAX_PATH_BYTES + 32, "{}", skipped.len());
    }
    assert!(!report.read_stopped_at_size_limit);
}

#[tokio::test]
async fn a_regular_file_with_a_too_long_path_is_skipped() {
    let folder = vec!["a".repeat(250); 8].join("/");
    let program = format!("{folder}/app.jar");
    let nested_list = format!("{folder}/Cargo.lock");

    let report = report_from_temp_files(&[
        (&program, b"PK\x03\x04"),
        (&nested_list, b"lock"),
        ("go.sum", b"sum"),
    ])
    .await;

    assert!(report.files.is_empty(), "{:?}", paths(&report.files));
    assert_eq!(text_paths(&report), ["go.sum"]);
    assert_eq!(report.skipped.len(), 2, "{:?}", report.skipped);
    assert_eq!(report.short_file_hashes.len(), 3 * 8);
}

fn tar_with_long_names(names: &[&str]) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    for name in names {
        archive
            .append_pax_extensions([("path", name.as_bytes())])
            .unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_path("short").unwrap();
        header.set_size(4);
        header.set_cksum();
        archive.append(&header, &b"lock"[..]).unwrap();
    }
    archive.into_inner().unwrap()
}

#[tokio::test]
async fn an_archive_with_a_name_over_4_kib_is_skipped() {
    let longest = [&vec![b'\xff'; LONGEST_NAME_BYTES - 5][..], b".lock"].concat();
    let too_long = [b"a", longest.as_slice()].concat();
    let tar_with = |name: &[u8], uses_pax: bool| {
        let mut archive = tar::Builder::new(Vec::new());
        if uses_pax {
            archive.append_pax_extensions([("path", name)]).unwrap();
        } else {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::GNULongName);
            header.set_size(name.len() as u64 + 1);
            header.set_cksum();
            archive
                .append(&header, [name, b"\0"].concat().as_slice())
                .unwrap();
        }
        let mut header = tar::Header::new_ustar();
        header.set_path("short").unwrap();
        header.set_size(4);
        header.set_cksum();
        archive.append(&header, &b"lock"[..]).unwrap();
        archive.into_inner().unwrap()
    };
    let ar_with = |name: &[u8]| {
        let table = [name, b"/\n"].concat();
        build_ar_archive(&[("//", &table), ("/0", b"lock")])
    };
    let bsd_ar_with = |name: &[u8]| {
        let content = [name, b"lock"].concat();
        build_ar_archive(&[(&format!("#1/{}", name.len()), &content)])
    };

    let longest_name = report_from_temp_files(&[
        ("a.tar", &tar_with(&longest, false)),
        ("b.tar", &tar_with(&longest, true)),
        ("c.deb", &ar_with(&longest)),
        ("d.deb", &bsd_ar_with(&longest)),
    ])
    .await;
    let skipped = report_from_temp_files(&[
        ("a.tar", &tar_with(&too_long, false)),
        ("b.tar", &tar_with(&too_long, true)),
        ("c.deb", &ar_with(&too_long)),
        ("d.deb", &bsd_ar_with(&too_long)),
        (
            "e.zip",
            &build_zip_archive(&[(&"a".repeat(LONGEST_NAME_BYTES + 1), b"")]),
        ),
    ])
    .await;

    assert!(longest_name.texts.is_empty());
    let skipped_files = &longest_name.skipped;
    assert_eq!(skipped_files.len(), 4, "{skipped_files:?}");
    assert!(
        skipped_files.iter().all(|path| path.contains("!/")),
        "{skipped_files:?}"
    );
    assert!(skipped.texts.is_empty());
    assert_eq!(
        skipped.skipped,
        ["a.tar", "b.tar", "c.deb", "d.deb", "e.zip"]
    );
    assert!(!skipped.read_stopped_at_size_limit);
}

#[tokio::test]
async fn the_largest_text_with_the_longest_name_fits_into_one_message() {
    let archive = format!("{}.deb", "a".repeat(250));
    let folder = "b".repeat(MAX_PATH_BYTES - archive.len() - "!/.lock".len());
    let table = format!("{folder}.lock/\n");
    let text = vec![b'a'; 7 * MIB];
    let ar = build_ar_archive(&[("//", table.as_bytes()), ("/0", &text)]);

    let report = report_from_temp_files(&[(&archive, &ar)]).await;

    assert_eq!(report.texts.len(), 1);
    for piece in split_report_by_byte_budget(report, MAX_PROTO_BATCH_BYTES) {
        let size = StepResult::OutputFiles(vec![piece])
            .encoded_size(*PROTO_VERSIONS.end())
            .unwrap();
        assert!(size + 1024 < MAX_PROTO_MESSAGE_SIZE, "{size}");
    }
}

#[test]
fn reading_stops_when_the_job_is_dropped() {
    let tree = temp_dir_with_files(&[]);
    File::create(tree.path().join("large"))
        .unwrap()
        .set_len(20 * 1024 * MIB as u64)
        .unwrap();
    let path = tree.path().to_path_buf();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let started = std::time::Instant::now();
    runtime.block_on(async {
        let read = read_matching_files_from_store_path(&path, &[]);
        let hash = hash_store_path(path.clone(), "large".to_owned(), Vec::new(), Vec::new());
        let both = async { tokio::join!(read, hash) };
        let result = tokio::time::timeout(std::time::Duration::from_millis(200), both).await;
        assert!(result.is_err(), "both are still running");
    });

    drop(runtime);

    let elapsed = started.elapsed();
    assert!(elapsed.as_secs() < 5, "the threads ran for {elapsed:?}");
}

#[tokio::test]
async fn lock_files_are_read_before_licenses_and_manifests() {
    let tree = temp_dir_with_files(&[("pnpm-lock.yaml", b"lock")]);
    for index in 0..300 / 6 {
        File::create(tree.path().join(format!("LICENSE-{index:02}")))
            .unwrap()
            .set_len(6 * MIB as u64)
            .unwrap();
    }

    let report = read_matching_files_from_store_path(tree.path(), &built_in())
        .await
        .expect("read");

    assert!(text_paths(&report).contains(&"pnpm-lock.yaml"));
    assert!(report.read_stopped_at_size_limit);
    assert_eq!(report.texts.len() + report.skipped.len(), 51);
    let bytes: usize = report.texts.iter().map(|text| text.text.len()).sum();
    assert!(bytes <= 256 * MIB, "{bytes}");
}

#[tokio::test]
async fn a_lock_file_replaces_a_license_when_the_limit_is_reached() {
    let tree = temp_dir_with_files(&[]);
    for index in 0..36 {
        File::create(tree.path().join(format!("LICENSE-{index:02}")))
            .unwrap()
            .set_len(7 * MIB as u64)
            .unwrap();
    }
    File::create(tree.path().join("pnpm-lock.yaml"))
        .unwrap()
        .set_len(5 * MIB as u64)
        .unwrap();

    let report = read_matching_files_from_store_path(tree.path(), &built_in())
        .await
        .expect("read");

    assert_eq!(report.skipped, ["LICENSE-35"]);
    assert!(text_paths(&report).contains(&"pnpm-lock.yaml"));
    assert!(report.read_stopped_at_size_limit);
}

#[tokio::test]
async fn a_lock_file_that_never_fits_replaces_no_license() {
    let tree = temp_dir_with_files(&[]);
    let sizes = (0..36)
        .map(|index| (format!("{index:02}.lock"), 7))
        .chain([("LICENSE".to_owned(), 1), ("last.lock".to_owned(), 5)]);
    for (name, size) in sizes {
        File::create(tree.path().join(name))
            .unwrap()
            .set_len((size * MIB) as u64)
            .unwrap();
    }

    let report = read_matching_files_from_store_path(tree.path(), &built_in())
        .await
        .expect("read");

    assert_eq!(report.skipped, ["last.lock"]);
    assert!(text_paths(&report).contains(&"LICENSE"));
    assert!(report.read_stopped_at_size_limit);
}

#[tokio::test]
async fn seven_zip_rar_and_rpm_headers_are_archives() {
    let report = report_from_temp_files(&[
        ("a.7z", b"7z\xbc\xaf\x27\x1c\0\x04"),
        ("b.rar", b"Rar!\x1a\x07\x01\0"),
        ("c.rpm", b"\xed\xab\xee\xdb\x03\0"),
    ])
    .await;

    assert_eq!(paths(&report.files), ["a.7z", "b.rar", "c.rpm"]);
    assert!(
        report
            .files
            .iter()
            .all(|file| file.archive && file.structured && !file.executable)
    );
    assert_eq!(report.skipped, ["a.7z", "b.rar", "c.rpm"]);
}

#[tokio::test]
async fn iso_squashfs_and_qcow2_headers_are_archives() {
    let mut old_ext4 = bytes_with_signature(4096, 1024 + 56, b"\x53\xef");
    old_ext4[1024] = 1;
    let report = report_from_temp_files(&[
        ("a.iso", &bytes_with_signature(40_000, 32_769, b"CD001")),
        ("b.squashfs", b"hsqs\0\0\0\0"),
        ("c.qcow2", b"QFI\xfb\0\0\0\x03"),
        ("d.vmdk", b"KDMV\x01\0\0\0"),
        ("e.vhd", &bytes_with_signature(100_000, 99_488, b"conectix")),
        (
            "f.erofs",
            &bytes_with_signature(4096, 1024, b"\xe2\xe1\xf5\xe0"),
        ),
        ("g.ext4", &old_ext4),
    ])
    .await;

    assert_eq!(report.files.len(), 7);
    assert!(
        report
            .files
            .iter()
            .all(|file| file.archive && file.structured)
    );
    assert_eq!(report.skipped, paths(&report.files));
}

#[tokio::test]
async fn a_raw_disk_image_is_an_archive_without_structure() {
    let mut mbr = bytes_with_signature(1024, 510, b"\x55\xaa");
    mbr[446 + 4] = 0x83;
    mbr[446 + 12] = 1;
    let report = report_from_temp_files(&[
        ("a.img", &bytes_with_signature(1024, 512, b"EFI PART")),
        ("b.img", &mbr),
        ("c.txt", &bytes_with_signature(1024, 510, b"\x55\xaa")),
    ])
    .await;

    assert_eq!(paths(&report.files), ["a.img", "b.img"]);
    assert!(
        report
            .files
            .iter()
            .all(|file| file.archive && !file.structured)
    );
    assert_eq!(report.skipped, ["a.img", "b.img"]);
}

#[tokio::test]
async fn a_ps1_and_a_tcl_file_are_executable() {
    let report = report_from_temp_files(&[
        ("a.ps1", b"Write-Host 1"),
        ("b.tcl", b"puts 1"),
        ("c.R", b"1"),
        ("d.txt", b"1"),
    ])
    .await;

    assert_eq!(paths(&report.files), ["a.ps1", "b.tcl", "c.R"]);
    assert!(report.files.iter().all(|file| file.executable));
}

#[tokio::test]
async fn interpreted_code_without_the_executable_bit_is_executable() {
    let report = report_from_temp_files(&[
        ("dist/index.js", b"1"),
        ("lib/app.py", b"1"),
        ("share/script", b"#!/bin/sh\n"),
    ])
    .await;

    assert_eq!(paths(&report.files), ["dist/index.js", "lib/app.py"]);
    assert!(report.files.iter().all(|file| file.executable));
}

#[tokio::test]
async fn a_name_with_dot_dot_stays_text() {
    let tar = tar_from_raw_entries(&[
        (b"../../etc/passwd.lock", b"tar"),
        (b"/etc/passwd.lock", b"absolute"),
    ]);
    let zip = build_zip_archive(&[("../../etc/passwd.lock", b"zip")]);
    let tree = temp_dir_with_files(&[("a/b/evil.tar", &tar), ("a/b/evil.zip", &zip)]);

    let report = read_matching_files_from_store_path(&tree.path().join("a/b"), &built_in())
        .await
        .expect("read");

    assert_eq!(
        text_paths(&report),
        [
            "evil.tar!/../../etc/passwd.lock",
            "evil.tar!/etc/passwd.lock",
            "evil.zip!/../../etc/passwd.lock",
        ]
    );
    let on_disk: Vec<String> = WalkDir::new(tree.path())
        .sort_by_file_name()
        .into_iter()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .skip(1)
        .collect();
    assert_eq!(on_disk, ["a", "b", "evil.tar", "evil.zip"]);
}

#[tokio::test]
async fn names_that_are_not_utf_8_are_reported_and_stay_unique() {
    let tar = tar_from_raw_entries(&[(b"caf\xe9.lock", b"1"), (b"caf\xe8.lock", b"2")]);
    let tree = temp_dir_with_files(&[("a.tar", &tar)]);
    for name in [b"r\xe8.zip", b"r\xe9.zip"] {
        std::fs::write(tree.path().join(OsStr::from_bytes(name)), "PK\x03\x04").unwrap();
    }

    let report = read_matching_files_from_store_path(tree.path(), &built_in())
        .await
        .expect("read");

    assert_eq!(
        paths(&report.files),
        ["a.tar", "r\u{fffd}.zip~1", "r\u{fffd}.zip~2"]
    );
    assert_eq!(
        text_paths(&report),
        ["a.tar!/caf\u{fffd}.lock~1", "a.tar!/caf\u{fffd}.lock~2",]
    );
}

#[tokio::test]
async fn a_symlink_is_not_followed_and_its_store_path_is_reported() {
    let tree = temp_dir_with_files(&[("real/a.lock", b"lock")]);
    let link = |target: &str, name: &str| symlink(target, tree.path().join(name)).unwrap();
    link(CARGO_LOCK_PATH, "Cargo.lock");
    link(&format!("{CARGO_LOCK_PATH}/again"), "other");
    link("/etc/passwd", "passwd.lock");
    link("real", "folder");
    link("/nix/store/not-a-store-path", "broken");

    let report = read_matching_files_from_store_path(tree.path(), &built_in())
        .await
        .expect("read");

    assert_eq!(report.linked_store_paths, [CARGO_LOCK_PATH]);
    assert_eq!(text_paths(&report), ["real/a.lock"]);
    assert!(report.files.is_empty());
}

#[tokio::test]
async fn an_output_that_is_a_symlink_reports_its_store_path() {
    let tree = tempfile::tempdir().unwrap();
    let output = tree.path().join("22222222222222222222222222222222-link");
    symlink(BASH, &output).unwrap();

    let report = read_matching_files_from_store_path(&output, &built_in())
        .await
        .expect("read");

    assert_eq!(report.linked_store_paths, [BASH]);
    assert!(report.files.is_empty() && report.texts.is_empty());
}

#[tokio::test]
async fn a_man_page_in_gzip_is_nothing() {
    let report =
        report_from_temp_files(&[("share/man/man1/app.1.gz", &gzip(b".TH app 1\n"))]).await;

    assert!(report.files.is_empty());
    assert!(report.texts.is_empty());
    assert!(report.skipped.is_empty());
}

#[tokio::test]
async fn a_compressed_license_is_skipped_and_named() {
    let report = report_from_temp_files(&[("LICENSE.gz", &gzip(b"MIT"))]).await;

    assert!(report.files.is_empty() && report.texts.is_empty());
    assert_eq!(report.skipped, ["LICENSE.gz"]);
}

#[tokio::test]
async fn a_tar_in_gzip_is_an_archive() {
    let report =
        report_from_temp_files(&[("data", &gzip(&tar_from_raw_entries(&[(b"a", b"a")])))]).await;

    assert!(report.files[0].archive && report.files[0].structured && !report.files[0].executable);
}

#[tokio::test]
async fn a_kernel_module_in_xz_is_executable() {
    let report = report_from_temp_files(&[("lib/modules/a.ko.xz", &xz(RUST_HELLO))]).await;

    assert_eq!(paths(&report.files), ["lib/modules/a.ko.xz"]);
    assert!(report.files[0].executable && !report.files[0].archive);
}

#[tokio::test]
async fn a_cpio_in_zstd_and_a_zip_in_gzip_are_skipped_archives() {
    let zip = gzip(&build_zip_archive(&[("a.lock", b"lock")]));
    let report =
        report_from_temp_files(&[("a.gz", &zip), ("initrd", &zstd(b"07070100000000"))]).await;

    assert!(
        report
            .files
            .iter()
            .all(|file| file.archive && file.structured && !file.executable)
    );
    assert_eq!(report.skipped, ["a.gz", "initrd"]);
}

#[tokio::test]
async fn a_compressed_file_that_cannot_be_unpacked_is_skipped() {
    let mut broken = gzip(b"content");
    broken[10] = 0xff;

    let report = report_from_temp_files(&[("share/data.gz", &broken)]).await;

    assert_eq!(report.skipped, ["share/data.gz"]);
}

#[tokio::test]
async fn a_compressed_program_with_a_broken_start_is_skipped() {
    let packed = [
        gzip(RUST_HELLO),
        xz(RUST_HELLO),
        zstd(RUST_HELLO),
        bzip2(RUST_HELLO),
    ];
    for mut damaged in packed {
        damaged[10..60].fill(0xff);

        let report = report_from_temp_files(&[("bin/hello.packed", &damaged)]).await;

        assert_eq!(report.skipped, ["bin/hello.packed"], "{:?}", &damaged[..4]);
        assert!(report.files.is_empty(), "{:?}", &damaged[..4]);
    }
}

#[tokio::test]
async fn a_tar_that_ends_between_two_files_is_skipped() {
    let tar = tar_from_raw_entries(&[(b"a.lock", b"lock"), (b"b.lock", b"lock")]);

    let report = report_from_temp_files(&[
        ("cut.tar", &tar[..1024]),
        ("cut.tar.gz", &gzip(&tar[..1024])),
        ("whole.tar", &tar),
    ])
    .await;

    assert_eq!(
        text_paths(&report),
        [
            "cut.tar!/a.lock",
            "cut.tar.gz!/a.lock",
            "whole.tar!/a.lock",
            "whole.tar!/b.lock",
        ]
    );
    assert_eq!(report.skipped, ["cut.tar", "cut.tar.gz"]);
}

#[tokio::test]
async fn a_compressed_program_is_a_compiled_program() {
    let report = report_from_temp_files(&[
        ("bin/script", &gzip(b"#!/bin/sh\n")),
        ("bin/tool", &gzip(RUST_HELLO)),
    ])
    .await;
    let [tool] = report.files.as_slice() else {
        panic!("one program, not {:?}", report.files)
    };
    assert_eq!(tool.path, "bin/tool");
    assert!(tool.executable && tool.compiled_program);
    assert_eq!(report.skipped, [""; 0]);
}

#[tokio::test]
async fn a_program_that_is_not_read_completely_is_skipped() {
    let program = |sections: &[(&str, &[u8])]| {
        ProgramFile {
            file_type: object::elf::ET_EXEC,
            entry_point: 1,
            sections,
            ..ProgramFile::default()
        }
        .to_bytes()
    };
    let comment: (&str, &[u8]) = (".comment", b"rustc version 1.99.1 (abc 2026-01-01)\0");

    let report = report_from_temp_files(&[
        ("a-cut", b"\x7fELF"),
        (
            "b-broken-rust",
            &program(&[comment, (".dep-v0", b"no zlib")]),
        ),
        ("c-broken-go", &program(&[(".go.buildinfo", &[b'a'; 64])])),
        (
            "d-without-packages",
            &program(&[comment, (".go.buildinfo", b"")]),
        ),
        ("e.class", b"\xca\xfe\xba\xbe\0\0\0\x41\0\0\0\0\0\0\0\0"),
        (
            "f-mach-o-for-two-cpus",
            b"\xca\xfe\xba\xbe\0\0\0\x02\0\0\0\0\0\0\0\0",
        ),
        ("g.wasm", b"\0asm\x01\0\0\0"),
        (
            "h-go.exe",
            &windows_program(b"\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\xff Go buildinf:"),
        ),
        ("i-c.exe", &windows_program(b"no build info")),
    ])
    .await;

    assert_eq!(
        report.skipped,
        [
            "a-cut",
            "b-broken-rust",
            "c-broken-go",
            "f-mach-o-for-two-cpus",
            "g.wasm",
            "h-go.exe"
        ]
    );
    assert_eq!(report.files[1].compiler.as_deref(), Some("rustc 1.99.1"));
    assert!(report.files[1].static_binary);
}

#[tokio::test]
async fn a_script_reports_the_store_path_of_its_interpreter() {
    let tree = temp_dir_with_files(&[
        ("bin/a", format!("#! {BASH}/bin/bash -e\n").as_bytes()),
        ("bin/b", b"#!/usr/bin/env python3\n"),
    ]);
    make_file_executable(&tree.path().join("bin/a"));
    make_file_executable(&tree.path().join("bin/b"));

    let report = read_matching_files_from_store_path(tree.path(), &built_in())
        .await
        .expect("read");

    let interpreters: Vec<Option<&str>> = report
        .files
        .iter()
        .map(|file| file.interpreter.as_deref())
        .collect();
    assert_eq!(interpreters, [Some(BASH), None]);
    assert!(report.files.iter().all(|file| !file.compiled_program));
}

#[tokio::test]
async fn the_package_list_inside_a_rust_and_a_go_program_is_a_text() {
    let report =
        report_from_temp_files(&[("bin/go-app", GO_HELLO), ("bin/rust-app", RUST_HELLO)]).await;

    assert_eq!(
        text_paths(&report),
        ["bin/go-app!/.go.buildinfo", "bin/rust-app!/.dep-v0"]
    );
    let go = std::str::from_utf8(&report.texts[0].text).unwrap();
    assert!(go.starts_with("path\texample.com/go-hello\n"), "{go}");
    assert!(go.contains("dep\tgithub.com/google/uuid\tv1.6.0\t"), "{go}");
    let rust: serde_json::Value = serde_json::from_slice(&report.texts[1].text).unwrap();
    assert_eq!(rust["packages"][0]["name"], "itoa");

    let [go, rust] = report.files.as_slice() else {
        panic!("two programs, not {:?}", report.files)
    };
    assert_eq!(go.compiler.as_deref(), Some("go 1.27.4"));
    assert!(!go.static_binary, "it contains no C library");
    assert_eq!(rust.compiler.as_deref(), Some("rustc 1.99.1"));
    assert!(rust.static_binary);
    assert!(go.compiled_program && rust.compiled_program);
}

#[tokio::test]
async fn a_program_with_a_package_list_inside_is_structured() {
    let report = report_from_temp_files(&[
        ("bin/a", GO_HELLO),
        ("bin/b", RUST_HELLO),
        ("bin/c", b"\x7fELF"),
    ])
    .await;

    let structured: Vec<(bool, bool)> = report
        .files
        .iter()
        .map(|file| (file.structured, file.archive))
        .collect();
    assert_eq!(structured, [(true, false), (true, false), (false, false)]);
}

#[test]
fn a_go_program_without_modules_and_a_rust_program_without_dep_v0_still_name_their_compiler() {
    let mut build_info = b"\xff Go buildinf:\x08\x02".to_vec();
    build_info.resize(32, 0);
    build_info.extend_from_slice(b"\x08go1.27.4\0");
    let program = |sections: &[(&str, &[u8])]| {
        ProgramFile {
            file_type: object::elf::ET_EXEC,
            entry_point: 1,
            sections,
            ..ProgramFile::default()
        }
        .read()
    };

    assert_eq!(
        program(&[(".go.buildinfo", &build_info), (".gopclntab", b"main.main")]),
        CompiledProgram {
            static_binary: false,
            compiler: Some("go 1.27.4".to_owned()),
            packages: None,
        }
    );
    assert_eq!(
        program(&[(
            ".comment",
            b"GCC: (GNU) 15.2.0\0rustc version 1.99.1 (abc 2026-01-01)\0"
        )]),
        CompiledProgram {
            static_binary: true,
            compiler: Some("rustc 1.99.1".to_owned()),
            packages: None,
        }
    );
    for (comment, expected) in [
        ("GCC: (GNU) 15.2.0\0", Some("gcc 15.2.0")),
        (
            "GCC: (GNU) 15.2.0\0clang version 21.1.0 (/build/llvm 1.2)\0",
            Some("clang 21.1.0"),
        ),
        ("GCC: (GNU) 15.2.0\0GHC 9.10.3\0", Some("ghc 9.10.3")),
        ("Linker: LLD 21.1.0\0", None),
    ] {
        let read = program(&[(".comment", comment.as_bytes())]);
        assert_eq!(read.compiler.as_deref(), expected, "{comment}");
    }
}

#[test]
fn a_static_go_program_links_a_c_library_only_with_the_c_runtime_of_go() {
    let modules = [&[b'0'; 16][..], b"build\tCGO_ENABLED=1\n", &[b'1'; 16]].concat();
    let mut build_info = b"\xff Go buildinf:\x08\x02".to_vec();
    build_info.resize(32, 0);
    build_info.extend_from_slice(b"\x08go1.27.4");
    build_info.push(modules.len().try_into().unwrap());
    build_info.extend_from_slice(&modules);
    let read = |sections: &[(&str, &[u8])]| {
        let file = ProgramFile {
            file_type: object::elf::ET_EXEC,
            entry_point: 1,
            sections,
            ..ProgramFile::default()
        };
        let mut program = CompiledProgram::default();
        let read = read_compiled_program(file.to_bytes().as_slice(), &mut program);
        (read.is_ok(), program.static_binary)
    };
    let build_info: (&str, &[u8]) = (".go.buildinfo", &build_info);
    for (functions, has_c_code) in [
        (&b"main.main\0runtime.cgocall\0"[..], false),
        (b"main.main\0runtime/cgo.init\0", true),
    ] {
        for table in [".gopclntab", ".data.rel.ro.gopclntab"] {
            assert_eq!(
                read(&[build_info, (table, functions)]),
                (true, has_c_code),
                "{table}"
            );
        }
    }
    assert_eq!(read(&[build_info]), (false, false));
}

#[test]
fn a_program_with_traces_of_rust_or_go_has_no_known_c_compiler() {
    let comment: (&str, &[u8]) = (".comment", b"GCC: (GNU) 15.2.0\0");
    for (section, expected) in [
        ((".rodata", &b"usage: gateway"[..]), Some("gcc 15.2.0")),
        (
            (".rodata", b"at /rustc/abc/library/core/src/panic.rs"),
            None,
        ),
        ((".gopclntab", b"table"), None),
        ((".note.go.buildid", b"id"), None),
    ] {
        let program = ProgramFile {
            sections: &[comment, section],
            ..ProgramFile::default()
        };
        assert_eq!(program.read().compiler.as_deref(), expected, "{section:?}");
    }
}

#[test]
fn only_a_program_without_interpreter_is_a_static_binary() {
    use object::elf::{DF_1_PIE, DT_FLAGS_1, DT_SONAME, ET_DYN, ET_EXEC, ET_REL};
    let pie = [(u64::from(DT_FLAGS_1), u64::from(DF_1_PIE))];
    let shared_library = [(u64::from(DT_SONAME), 1)];
    for (expected, file_type, entry_point, has_interpreter, dynamic_entries) in [
        (true, ET_EXEC, 1, false, &[][..]),
        (true, ET_DYN, 1, false, &pie),
        (false, ET_EXEC, 1, true, &[]),
        (false, ET_DYN, 1, true, &pie),
        (false, ET_DYN, 1, false, &shared_library),
        (false, ET_DYN, 1, false, &[]),
        (false, ET_EXEC, 0, false, &[]),
        (false, ET_REL, 0, false, &[]),
    ] {
        let program = ProgramFile {
            file_type,
            entry_point,
            has_interpreter,
            dynamic_entries,
            later_soname_segments: 0,
            sections: &[],
        };
        assert_eq!(
            program.read().static_binary,
            expected,
            "type {file_type}, entry {entry_point}, interpreter {has_interpreter}, {dynamic_entries:?}"
        );
    }
}

#[tokio::test]
async fn a_static_library_is_marked() {
    let ar = build_ar_archive(&[("a.o/", RUST_HELLO)]);

    let report = report_from_temp_files(&[("lib/liba.a", &ar), ("pkg.deb", &ar)]).await;

    let marked: Vec<(bool, bool)> = report
        .files
        .iter()
        .map(|file| (file.static_library, file.archive && file.structured))
        .collect();
    assert_eq!(marked, [(true, true), (false, true)]);
}

#[tokio::test]
async fn a_program_with_a_zip_at_its_end_is_both() {
    let mut program = RUST_HELLO.to_vec();
    program.extend(build_zip_archive(&[("app/yarn.lock", b"lock")]));

    let report = report_from_temp_files(&[("bin/app", &program)]).await;

    let file = &report.files[0];
    assert!(file.executable && file.archive && file.structured);
    assert_eq!(
        text_paths(&report),
        ["bin/app!/.dep-v0", "bin/app!/app/yarn.lock"]
    );
}

#[tokio::test]
async fn a_user_pattern_adds_its_own_marker() {
    let tree = temp_dir_with_files(&[("app.deps", b"deps"), ("a.lock", b"lock")]);

    let report = read_matching_files_from_store_path(tree.path(), &["*.deps".to_owned()])
        .await
        .expect("read");

    assert_eq!(text_paths(&report), ["app.deps"]);
    assert_eq!(report.complete_patterns, ["*.deps"]);
}

#[tokio::test]
async fn a_broken_archive_is_skipped_and_the_other_files_are_read() {
    let tar = tar_from_raw_entries(&[(b"a.lock", b"lock"), (b"b.lock", &[b'b'; 4096])]);
    let zip = build_zip_archive(&[("a.lock", b"lock")]);
    let mut wrong_checksum = zip.clone();
    let content = wrong_checksum
        .windows(4)
        .position(|bytes| bytes == b"a.lo")
        .unwrap()
        + "a.lock".len();
    wrong_checksum[content] ^= 0x55;

    let report = report_from_temp_files(&[
        ("a.tar", &tar[..2048]),
        ("b.zip", &zip[..zip.len() / 2]),
        ("c.zip", &wrong_checksum),
        ("d.a", b"!<arch>\nbroken"),
        ("z.lock", b"lock"),
    ])
    .await;

    assert_eq!(text_paths(&report), ["a.tar!/a.lock", "z.lock"]);
    assert_eq!(
        report.skipped,
        ["a.tar", "a.tar!/b.lock", "b.zip", "c.zip!/a.lock", "d.a"]
    );
    assert!(!report.read_stopped_at_size_limit);
}

#[tokio::test]
async fn damaged_files_do_not_fail_the_read() {
    let zip = build_zip_archive(&[("a.lock", b"lock"), ("LICENSE", b"MIT")]);
    let tar = tar_from_raw_entries(&[(b"a.lock", b"lock")]);
    let ar = build_ar_archive(&[("a.lock/", b"lock")]);
    let originals = [RUST_HELLO, GO_HELLO, &zip, &tar, &ar];
    let mut random = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = move |limit: usize| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        usize::try_from(random % limit as u64).unwrap()
    };
    let tree = tempfile::tempdir().unwrap();
    for index in 0..500 {
        let mut damaged = originals[index % originals.len()].to_vec();
        for _ in 0..=next(8) {
            let position = next(damaged.len().min(512));
            damaged[position] = u8::try_from(next(256)).unwrap();
            let position = next(damaged.len());
            damaged[position] = 0xff;
        }
        damaged.truncate(damaged.len() - next(damaged.len()) / (1 + index % 7));
        std::fs::write(tree.path().join(format!("{index}.bin")), damaged).unwrap();
    }

    let report = read_matching_files_from_store_path(tree.path(), &built_in())
        .await
        .expect("read");

    assert!(!report.files.is_empty());
    assert!(!report.read_stopped_at_size_limit);
}
