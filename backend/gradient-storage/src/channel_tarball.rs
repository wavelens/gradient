/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::nar_reader::parse_nar_with_path_limit;
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use futures::{Stream, StreamExt as _};
use harmonia_file_nar::NarEvent;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::mpsc;

const ZSTD_LEVEL: i32 = 19;
const NAR_TO_TARBALL_QUEUE_CAPACITY: usize = 32;
const NAR_CHUNK_SIZE: usize = 256 * 1024;

#[derive(Debug)]
pub struct TarballWriteResult {
    pub tarball_path: tempfile::TempPath,
    pub has_default_nix: bool,
}

enum NarToTarMessage {
    Directory(Vec<u8>),
    Symlink(Vec<u8>, Vec<u8>),
    File {
        path: Vec<u8>,
        executable: bool,
        size: u64,
    },
    FileChunk(Bytes),
    AllEntriesSent,
}

/// Write a source tree from a NAR stream to a tar.zst file. Keep one top-level directory. Return a temporary file. Read and compress at the same time, without holding the tree in memory. Exclude the paths in `excluded_paths` from the output. Those paths are relative to the root of the tree.
pub async fn write_tarball_from_nar<R>(
    nar: R,
    top_level_dir_name: &str,
    excluded_paths: &[String],
) -> Result<TarballWriteResult>
where
    R: AsyncRead + Unpin,
{
    let mut events = parse_nar_with_path_limit(nar);
    let root = events
        .next()
        .await
        .transpose()
        .context("read the source NAR")?;
    if !matches!(root, Some(NarEvent::StartDirectory { .. })) {
        bail!("the source NAR is not a directory, so it cannot be a channel");
    }
    let (file, tarball_path) = tempfile::NamedTempFile::new()
        .context("create a temporary file for the channel tarball")?
        .into_parts();
    let mut has_default_nix = false;
    let written = write_remaining_compressed_tar(
        &mut events,
        top_level_dir_name.as_bytes(),
        io::BufWriter::new(file),
        ZSTD_LEVEL,
        |stack, name| {
            let path = source_entry_path(stack, name);
            let included = !excluded_paths
                .iter()
                .any(|excluded| excluded.as_bytes() == path);
            has_default_nix |= included && path == b"default.nix";
            included
        },
    )
    .await?;
    tokio::fs::File::from_std(written.into_inner()?)
        .sync_all()
        .await?;
    Ok(TarballWriteResult {
        tarball_path,
        has_default_nix,
    })
}

pub(crate) async fn write_remaining_compressed_tar<S, F, W>(
    events: &mut S,
    top_level_dir_name: &[u8],
    output: W,
    zstd_level: i32,
    include: impl FnMut(&[Vec<u8>], &[u8]) -> bool,
) -> Result<W>
where
    S: Stream<Item = io::Result<NarEvent<F>>> + Unpin,
    F: AsyncRead + Unpin,
    W: Write + Send + 'static,
{
    let (sender, receiver) = mpsc::channel(NAR_TO_TARBALL_QUEUE_CAPACITY);
    let writer =
        tokio::task::spawn_blocking(move || write_tar_messages(receiver, output, zstd_level));
    let read = send_remaining_entries(events, top_level_dir_name, &sender, include).await;
    drop(sender);
    let written = writer
        .await
        .context("the thread writing the tarball stopped unexpectedly")?;
    match (read, written) {
        (Ok(()), written) => written,
        (Err(error), Ok(_)) => Err(error),
        (Err(read_error), Err(write_error)) => Err(write_error.context(format!("{read_error:#}"))),
    }
}

async fn send_remaining_entries<S, F>(
    events: &mut S,
    top_level_dir_name: &[u8],
    sender: &mpsc::Sender<NarToTarMessage>,
    mut include: impl FnMut(&[Vec<u8>], &[u8]) -> bool,
) -> Result<()>
where
    S: Stream<Item = io::Result<NarEvent<F>>> + Unpin,
    F: AsyncRead + Unpin,
{
    let send = |message| async {
        sender
            .send(message)
            .await
            .map_err(|_| anyhow!("the tarball writer stopped before reading the source"))
    };
    let mut stack: Vec<Vec<u8>> = Vec::new();
    send(NarToTarMessage::Directory(top_level_dir_name.to_vec())).await?;

    while let Some(event) = events.next().await {
        match event.context("read the source NAR")? {
            NarEvent::StartDirectory { name } => {
                stack.push(name.to_vec());
                send(NarToTarMessage::Directory(entry_path(
                    top_level_dir_name,
                    &stack,
                    None,
                )))
                .await?;
            }
            NarEvent::EndDirectory => {
                if stack.pop().is_none() {
                    return send(NarToTarMessage::AllEntriesSent).await;
                }
            }
            NarEvent::Symlink { name, target } => {
                if include(&stack, &name) {
                    send(NarToTarMessage::Symlink(
                        entry_path(top_level_dir_name, &stack, Some(&name)),
                        target.to_vec(),
                    ))
                    .await?;
                }
            }
            NarEvent::File {
                name,
                executable,
                size,
                mut reader,
            } => {
                if !include(&stack, &name) {
                    tokio::io::copy(&mut reader, &mut tokio::io::sink()).await?;
                    continue;
                }
                send(NarToTarMessage::File {
                    path: entry_path(top_level_dir_name, &stack, Some(&name)),
                    executable,
                    size,
                })
                .await?;
                let mut buffer = vec![0u8; NAR_CHUNK_SIZE];
                loop {
                    let read = reader.read(&mut buffer).await?;
                    if read == 0 {
                        break;
                    }
                    send(NarToTarMessage::FileChunk(Bytes::copy_from_slice(
                        &buffer[..read],
                    )))
                    .await?;
                }
            }
        }
    }
    bail!("the source NAR ended in the middle of a directory")
}

fn source_entry_path(stack: &[Vec<u8>], name: &[u8]) -> Vec<u8> {
    let mut path = stack.join(&b'/');
    if !path.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

fn entry_path(top_level_dir_name: &[u8], stack: &[Vec<u8>], name: Option<&[u8]>) -> Vec<u8> {
    let mut path = top_level_dir_name.to_vec();
    for component in stack.iter().map(Vec::as_slice).chain(name) {
        path.push(b'/');
        path.extend_from_slice(component);
    }
    path
}

fn build_reproducible_header(entry_type: tar::EntryType, mode: u32, size: u64) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(entry_type);
    header.set_mode(mode);
    header.set_size(size);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    header
}

fn write_tar_messages<W: Write>(
    mut receiver: mpsc::Receiver<NarToTarMessage>,
    output: W,
    zstd_level: i32,
) -> Result<W> {
    let mut builder = tar::Builder::new(zstd::Encoder::new(output, zstd_level)?);
    builder.mode(tar::HeaderMode::Deterministic);
    while let Some(message) = receiver.blocking_recv() {
        match message {
            NarToTarMessage::Directory(mut path) => {
                path.push(b'/');
                builder.append_data(
                    &mut build_reproducible_header(tar::EntryType::Directory, 0o755, 0),
                    path_bytes_to_path_buf(&path),
                    io::empty(),
                )?;
            }
            NarToTarMessage::Symlink(path, target) => {
                builder.append_link(
                    &mut build_reproducible_header(tar::EntryType::Symlink, 0o777, 0),
                    path_bytes_to_path_buf(&path),
                    path_bytes_to_path_buf(&target),
                )?;
            }
            NarToTarMessage::File {
                path,
                executable,
                size,
            } => {
                let mode = if executable { 0o755 } else { 0o644 };
                let contents = QueuedFileReader {
                    receiver: &mut receiver,
                    remaining: size,
                    chunk: Bytes::new(),
                };
                builder.append_data(
                    &mut build_reproducible_header(tar::EntryType::Regular, mode, size),
                    path_bytes_to_path_buf(&path),
                    contents,
                )?;
            }
            NarToTarMessage::FileChunk(_) => bail!("file contents arrived without a file entry"),
            NarToTarMessage::AllEntriesSent => {
                let mut encoder = builder.into_inner()?;
                encoder.flush()?;
                let mut output = encoder.finish()?;
                output.flush()?;
                return Ok(output);
            }
        }
    }
    bail!("the tarball ended before all entries were written")
}

fn path_bytes_to_path_buf(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(bytes))
}

struct QueuedFileReader<'a> {
    receiver: &'a mut mpsc::Receiver<NarToTarMessage>,
    remaining: u64,
    chunk: Bytes,
}

impl Read for QueuedFileReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.chunk.is_empty() {
            if self.remaining == 0 {
                return Ok(0);
            }
            match self.receiver.blocking_recv() {
                Some(NarToTarMessage::FileChunk(chunk)) => self.chunk = chunk,
                _ => {
                    return Err(io::Error::other(
                        "the source NAR ended in the middle of a file",
                    ));
                }
            }
        }
        let length = out.len().min(self.chunk.len());
        out[..length].copy_from_slice(&self.chunk.split_to(length));
        self.remaining = self.remaining.saturating_sub(length as u64);
        Ok(length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;

    async fn nar_of(directory: &Path) -> Vec<u8> {
        let mut stream = harmonia_file_nar::NarByteStream::new(directory.to_path_buf());
        let mut nar = Vec::new();
        while let Some(chunk) = stream.next().await {
            nar.extend_from_slice(&chunk.unwrap());
        }
        nar
    }

    fn entries_of(tarball: &Path) -> BTreeMap<String, (tar::EntryType, Vec<u8>)> {
        let file = std::fs::File::open(tarball).unwrap();
        let mut archive = tar::Archive::new(zstd::Decoder::new(file).unwrap());
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let path = entry.path().unwrap().to_string_lossy().into_owned();
                let kind = entry.header().entry_type();
                let mut contents = Vec::new();
                entry.read_to_end(&mut contents).unwrap();
                (path, (kind, contents))
            })
            .collect()
    }

    #[tokio::test]
    async fn tarball_has_one_top_directory_and_leaves_out_generated_flake_files() {
        let source = tempfile::TempDir::new().unwrap();
        let root = source.path();
        std::fs::write(root.join("default.nix"), b"{ }: { }\n").unwrap();
        std::fs::create_dir_all(root.join("sub/deep")).unwrap();
        std::fs::write(root.join("sub/flake.nix"), b"generated").unwrap();
        std::fs::write(root.join("sub/flake.lock"), b"generated").unwrap();
        let big = vec![7u8; 3 * NAR_CHUNK_SIZE + 5];
        std::fs::write(root.join("sub/deep/big.bin"), &big).unwrap();
        std::fs::write(root.join("flake.nix"), b"kept, not in the flake directory").unwrap();
        std::os::unix::fs::symlink("sub/deep", root.join("link")).unwrap();
        let nar = nar_of(root).await;

        let written = write_tarball_from_nar(
            io::Cursor::new(nar),
            "stable-a1b2c3d",
            &["sub/flake.nix".to_owned(), "sub/flake.lock".to_owned()],
        )
        .await
        .unwrap();

        assert!(written.has_default_nix);
        let entries = entries_of(&written.tarball_path);
        let paths: Vec<&str> = entries.keys().map(String::as_str).collect();
        assert_eq!(
            paths,
            [
                "stable-a1b2c3d/",
                "stable-a1b2c3d/default.nix",
                "stable-a1b2c3d/flake.nix",
                "stable-a1b2c3d/link",
                "stable-a1b2c3d/sub/",
                "stable-a1b2c3d/sub/deep/",
                "stable-a1b2c3d/sub/deep/big.bin",
            ]
        );
        assert_eq!(entries["stable-a1b2c3d/sub/deep/big.bin"].1, big);
        assert_eq!(entries["stable-a1b2c3d/link"].0, tar::EntryType::Symlink);
    }

    #[tokio::test]
    async fn a_tree_without_default_nix_at_the_root_is_reported() {
        let source = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(source.path().join("nested")).unwrap();
        std::fs::write(source.path().join("nested/default.nix"), b"{ }").unwrap();
        let nar = nar_of(source.path()).await;

        let written = write_tarball_from_nar(io::Cursor::new(nar), "top", &[])
            .await
            .unwrap();

        assert!(!written.has_default_nix);
    }

    #[tokio::test]
    async fn a_source_that_is_a_single_file_is_refused() {
        let source = tempfile::TempDir::new().unwrap();
        let file = source.path().join("default.nix");
        std::fs::write(&file, b"{ }").unwrap();
        let nar = nar_of(&file).await;

        assert!(
            write_tarball_from_nar(io::Cursor::new(nar), "top", &[])
                .await
                .is_err()
        );
    }
}
