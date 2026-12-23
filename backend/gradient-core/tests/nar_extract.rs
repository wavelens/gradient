/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _};
use gradient_storage::nar_extract::{ExtractError, Extracted, extract_path_from_reader};
use gradient_storage::nar_reader::nar_reader_from_stream;
use harmonia_file_nar::archive::test_data::{TestNarEvent, TestNarEvents};
use harmonia_file_nar::archive::write_nar;
use std::collections::BTreeMap;
use std::io::Read as _;

fn dir_with_file(name: &str, contents: &[u8], executable: bool) -> Vec<u8> {
    let events: TestNarEvents = vec![
        TestNarEvent::StartDirectory { name: Bytes::new() },
        TestNarEvent::File {
            name: Bytes::from(name.to_owned().into_bytes()),
            executable,
            size: contents.len() as u64,
            reader: std::io::Cursor::new(Bytes::from(contents.to_vec())),
        },
        TestNarEvent::EndDirectory,
    ];
    write_nar(&events).to_vec()
}

fn zstd_compress(data: &[u8]) -> Vec<u8> {
    zstd::encode_all(std::io::Cursor::new(data), 3).unwrap()
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

fn unwrap_file(out: Collected) -> (Vec<u8>, bool, u64) {
    match out {
        Collected::File {
            contents,
            executable,
            size,
        } => (contents, executable, size),
        Collected::Directory { .. } => panic!("expected File, got Directory"),
    }
}

fn unwrap_dir(out: Collected) -> Vec<u8> {
    match out {
        Collected::Directory { tar_zst } => tar_zst,
        Collected::File { .. } => panic!("expected Directory, got File"),
    }
}

#[derive(Debug)]
enum Collected {
    File {
        contents: Vec<u8>,
        executable: bool,
        size: u64,
    },
    Directory {
        tar_zst: Vec<u8>,
    },
}

async fn extract(compressed: Vec<u8>, path: &str) -> Result<Collected, ExtractError> {
    let chunks: Vec<anyhow::Result<Bytes>> = compressed
        .chunks(48)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    let reader = nar_reader_from_stream(futures::stream::iter(chunks).boxed());
    Ok(match extract_path_from_reader(reader, path, ()).await? {
        Extracted::File {
            contents,
            executable,
            size,
        } => Collected::File {
            contents: contents.try_collect::<Vec<Bytes>>().await?.concat(),
            executable,
            size,
        },
        Extracted::Directory { tar_zst } => Collected::Directory {
            tar_zst: tar_zst.try_collect::<Vec<Bytes>>().await?.concat(),
        },
    })
}

fn incompressible_bytes(length: usize) -> Vec<u8> {
    let mut state = 1u64;
    std::iter::repeat_with(|| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 56) as u8
    })
    .take(length)
    .collect()
}

#[test]
fn a_file_larger_than_the_queue_arrives_whole() {
    let body = incompressible_bytes(3 * 1024 * 1024);
    let compressed = zstd_compress(&dir_with_file("big.bin", &body, false));

    let (contents, _, size) = unwrap_file(block_on(extract(compressed, "big.bin")).unwrap());
    assert_eq!(size, body.len() as u64);
    assert!(contents == body);
}

#[test]
fn a_nar_cut_off_in_a_file_ends_the_download_with_an_error() {
    let body = incompressible_bytes(1024 * 1024);
    let events: TestNarEvents = vec![
        TestNarEvent::StartDirectory { name: Bytes::new() },
        TestNarEvent::StartDirectory {
            name: Bytes::from_static(b"dir"),
        },
        TestNarEvent::File {
            name: Bytes::from_static(b"big.bin"),
            executable: false,
            size: body.len() as u64,
            reader: std::io::Cursor::new(Bytes::from(body)),
        },
        TestNarEvent::EndDirectory,
        TestNarEvent::EndDirectory,
    ];
    let nar = write_nar(&events);
    let compressed = zstd_compress(&nar[..nar.len() / 2]);

    for path in ["dir/big.bin", "dir"] {
        let error = block_on(extract(compressed.clone(), path)).unwrap_err();
        assert!(matches!(error, ExtractError::Io(_)), "{path}: {error}");
    }
}

type FileMap = BTreeMap<String, (u32, Vec<u8>)>;

fn read_tar_zst(tar_zst: &[u8]) -> (FileMap, Vec<String>) {
    let tar_bytes = zstd::decode_all(std::io::Cursor::new(tar_zst)).unwrap();
    let mut archive = tar::Archive::new(std::io::Cursor::new(tar_bytes));
    let mut files: BTreeMap<String, (u32, Vec<u8>)> = BTreeMap::new();
    let mut paths: Vec<String> = Vec::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().into_owned();
        paths.push(path.clone());
        if entry.header().entry_type() == tar::EntryType::Regular {
            let mode = entry.header().mode().unwrap();
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).unwrap();
            files.insert(path, (mode, buf));
        }
    }
    paths.sort();
    (files, paths)
}

#[test]
fn extracts_file_at_relative_path() {
    let nar = dir_with_file("hello.txt", b"hi there", false);
    let compressed = zstd_compress(&nar);

    let out = block_on(extract(compressed, "hello.txt")).unwrap();
    let (contents, executable, _) = unwrap_file(out);
    assert_eq!(contents, b"hi there");
    assert!(!executable);
}

#[test]
fn returns_not_found_for_missing_path() {
    let nar = dir_with_file("present.txt", b"x", false);
    let compressed = zstd_compress(&nar);

    let err = block_on(extract(compressed, "missing.txt")).unwrap_err();
    assert!(matches!(err, ExtractError::NotFound));
}

#[test]
fn extracts_file_in_nested_directory() {
    let inner = Bytes::from_static(b"file text/tmp/out.txt");
    let events: TestNarEvents = vec![
        TestNarEvent::StartDirectory { name: Bytes::new() },
        TestNarEvent::StartDirectory {
            name: Bytes::from_static(b"nix-support"),
        },
        TestNarEvent::File {
            name: Bytes::from_static(b"hydra-build-products"),
            executable: false,
            size: inner.len() as u64,
            reader: std::io::Cursor::new(inner.clone()),
        },
        TestNarEvent::EndDirectory,
        TestNarEvent::EndDirectory,
    ];
    let nar = write_nar(&events).to_vec();
    let compressed = zstd_compress(&nar);

    let out = block_on(extract(compressed, "nix-support/hydra-build-products")).unwrap();
    let (contents, _, _) = unwrap_file(out);
    assert_eq!(contents, &inner[..]);
}

#[test]
fn drains_non_matching_sibling_before_extracting_target() {
    // Sibling order is `a.txt` (dropped), then `b.txt` (target). `parse_nar` is stalling when the
    // non-matching file's reader is not drained.
    let drop_body = Bytes::from_static(b"do not read this");
    let target_body = Bytes::from_static(b"this is the one");
    let events: TestNarEvents = vec![
        TestNarEvent::StartDirectory { name: Bytes::new() },
        TestNarEvent::File {
            name: Bytes::from_static(b"a.txt"),
            executable: false,
            size: drop_body.len() as u64,
            reader: std::io::Cursor::new(drop_body),
        },
        TestNarEvent::File {
            name: Bytes::from_static(b"b.txt"),
            executable: false,
            size: target_body.len() as u64,
            reader: std::io::Cursor::new(target_body.clone()),
        },
        TestNarEvent::EndDirectory,
    ];
    let nar = write_nar(&events).to_vec();
    let compressed = zstd_compress(&nar);

    let out = block_on(extract(compressed, "b.txt")).unwrap();
    let (contents, _, _) = unwrap_file(out);
    assert_eq!(contents, &target_body[..]);
}

#[test]
fn extracts_directory_as_tar_zst() {
    let bin_body = Bytes::from_static(b"#!/bin/sh\necho hi\n");
    let conf_body = Bytes::from_static(b"x=1\n");
    let events: TestNarEvents = vec![
        TestNarEvent::StartDirectory { name: Bytes::new() },
        TestNarEvent::StartDirectory {
            name: Bytes::from_static(b"store"),
        },
        TestNarEvent::StartDirectory {
            name: Bytes::from_static(b"bin"),
        },
        TestNarEvent::File {
            name: Bytes::from_static(b"hello"),
            executable: true,
            size: bin_body.len() as u64,
            reader: std::io::Cursor::new(bin_body.clone()),
        },
        TestNarEvent::EndDirectory,
        TestNarEvent::File {
            name: Bytes::from_static(b"config"),
            executable: false,
            size: conf_body.len() as u64,
            reader: std::io::Cursor::new(conf_body.clone()),
        },
        TestNarEvent::EndDirectory,
        TestNarEvent::EndDirectory,
    ];
    let nar = write_nar(&events).to_vec();
    let compressed = zstd_compress(&nar);

    let out = block_on(extract(compressed, "store")).unwrap();
    let tar_zst = unwrap_dir(out);
    let (files, paths) = read_tar_zst(&tar_zst);

    assert!(
        paths.iter().any(|p| p == "store/"),
        "missing root dir entry: {paths:?}"
    );
    assert!(
        paths.iter().any(|p| p == "store/bin/"),
        "missing nested dir entry: {paths:?}"
    );
    assert!(paths.iter().any(|p| p == "store/bin/hello"));
    assert!(paths.iter().any(|p| p == "store/config"));

    let (mode_hello, body_hello) = files.get("store/bin/hello").unwrap();
    assert_eq!(body_hello, &bin_body[..]);
    assert_eq!(*mode_hello & 0o111, 0o111, "executable bit should be set");

    let (mode_conf, body_conf) = files.get("store/config").unwrap();
    assert_eq!(body_conf, &conf_body[..]);
    assert_eq!(*mode_conf & 0o111, 0, "non-executable bit should be unset");
}

fn directory_with_one_large_file(size: usize) -> Vec<u8> {
    let body = incompressible_bytes(size);
    let events: TestNarEvents = vec![
        TestNarEvent::StartDirectory { name: Bytes::new() },
        TestNarEvent::StartDirectory {
            name: Bytes::from_static(b"out"),
        },
        TestNarEvent::File {
            name: Bytes::from_static(b"large"),
            executable: false,
            size: size as u64,
            reader: std::io::Cursor::new(Bytes::from(body)),
        },
        TestNarEvent::EndDirectory,
        TestNarEvent::EndDirectory,
    ];
    zstd_compress(&write_nar(&events))
}

#[test]
fn large_directories_are_archived_while_the_nar_is_still_read() {
    let size = 8 * 1024 * 1024 + 7;
    let compressed = directory_with_one_large_file(size);
    let read_chunks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let chunks: Vec<Bytes> = compressed
        .chunks(64 * 1024)
        .map(Bytes::copy_from_slice)
        .collect();
    let total = chunks.len();
    let counter = std::sync::Arc::clone(&read_chunks);
    let stream = futures::stream::iter(chunks)
        .map(move |chunk| {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            anyhow::Ok(chunk)
        })
        .boxed();

    block_on(async {
        let content = extract_path_from_reader(nar_reader_from_stream(stream), "out", ())
            .await
            .unwrap();
        let Extracted::Directory { mut tar_zst } = content else {
            panic!("expected Directory, got File");
        };
        let mut archive = tar_zst.try_next().await.unwrap().unwrap().to_vec();
        let read_so_far = read_chunks.load(std::sync::atomic::Ordering::Relaxed);
        assert!(read_so_far < total / 2, "{read_so_far} of {total}");

        archive.extend(tar_zst.try_collect::<Vec<Bytes>>().await.unwrap().concat());
        let (files, _) = read_tar_zst(&archive);
        assert_eq!(files.get("out/large").unwrap().1.len(), size);
    });
}

#[test]
fn directory_tarball_preserves_symlinks() {
    let body = Bytes::from_static(b"target");
    let events: TestNarEvents = vec![
        TestNarEvent::StartDirectory { name: Bytes::new() },
        TestNarEvent::StartDirectory {
            name: Bytes::from_static(b"out"),
        },
        // NAR directory entries must be name-sorted (`link` < `real`). Nix's parser is rejecting
        // out-of-order entries.
        TestNarEvent::Symlink {
            name: Bytes::from_static(b"link"),
            target: Bytes::from_static(b"real"),
        },
        TestNarEvent::File {
            name: Bytes::from_static(b"real"),
            executable: false,
            size: body.len() as u64,
            reader: std::io::Cursor::new(body.clone()),
        },
        TestNarEvent::EndDirectory,
        TestNarEvent::EndDirectory,
    ];
    let nar = write_nar(&events).to_vec();
    let compressed = zstd_compress(&nar);

    let out = block_on(extract(compressed, "out")).unwrap();
    let tar_zst = unwrap_dir(out);

    let tar_bytes = zstd::decode_all(std::io::Cursor::new(&tar_zst)).unwrap();
    let mut archive = tar::Archive::new(std::io::Cursor::new(tar_bytes));
    let mut found_link_target: Option<String> = None;
    for entry in archive.entries().unwrap() {
        let entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().into_owned();
        if path == "out/link" {
            assert_eq!(entry.header().entry_type(), tar::EntryType::Symlink);
            let link = entry.link_name().unwrap().expect("link target");
            found_link_target = Some(link.to_string_lossy().into_owned());
        }
    }
    assert_eq!(found_link_target.as_deref(), Some("real"));
}
