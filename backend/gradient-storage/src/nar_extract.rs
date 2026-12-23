/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use async_compression::Level;
use async_compression::tokio::bufread::{ZstdDecoder, ZstdEncoder};
use bytes::{Bytes, BytesMut};
use futures::stream::BoxStream;
use futures::{Stream, StreamExt as _};
use gradient_types::constants::TAR_ZSTD_LEVEL;
use harmonia_file_nar::{NarEvent, parse_nar};
use std::io;
use std::pin::Pin;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio_util::io::StreamReader;

const COPY_CHUNK_BYTES: usize = 64 * 1024;
const TAR_BLOCK_BYTES: u64 = 512;

#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("path not found in NAR")]
    NotFound,
    #[error("NAR io error: {0}")]
    Io(#[from] io::Error),
}

pub enum ContentReader {
    File {
        reader: Pin<Box<dyn AsyncRead + Send>>,
        executable: bool,
        size: u64,
    },
    Directory {
        tar_zst: Pin<Box<dyn AsyncRead + Send>>,
    },
}

pub fn nar_reader_from_stream(
    stream: BoxStream<'static, anyhow::Result<Bytes>>,
) -> impl AsyncRead + Send + Unpin {
    let byte_stream = stream.map(|chunk| chunk.map_err(io::Error::other));
    ZstdDecoder::new(StreamReader::new(byte_stream))
}

pub async fn read_path_as_stream<R>(
    reader: R,
    relative_path: &str,
) -> Result<ContentReader, ExtractError>
where
    R: AsyncRead + Send + Unpin + 'static,
{
    let target: Vec<&[u8]> = relative_path
        .split('/')
        .filter(|component| !component.is_empty())
        .map(str::as_bytes)
        .collect();
    let Some(basename) = target.last() else {
        return Err(ExtractError::NotFound);
    };

    let mut events = parse_nar(reader);
    let mut directories: Vec<Bytes> = Vec::new();

    while let Some(event) = events.next().await {
        match event? {
            NarEvent::StartDirectory { name } => {
                if !name.is_empty() {
                    directories.push(name);
                }
                if directories == target {
                    let basename = String::from_utf8_lossy(basename).into_owned();
                    let archive = TarDirectory::new(events, basename)?;
                    return Ok(ContentReader::Directory {
                        tar_zst: Box::pin(ZstdEncoder::with_quality(
                            StreamReader::new(archive.into_stream().boxed()),
                            Level::Precise(TAR_ZSTD_LEVEL),
                        )),
                    });
                }
            }
            NarEvent::EndDirectory => {
                directories.pop();
            }
            NarEvent::Symlink { .. } => {}
            NarEvent::File {
                name,
                executable,
                size,
                mut reader,
            } => {
                let is_target = directories.iter().chain([&name]).eq(target.iter());
                if is_target {
                    return Ok(ContentReader::File {
                        reader: Box::pin(reader),
                        executable,
                        size,
                    });
                }
                tokio::io::copy(&mut reader, &mut tokio::io::sink()).await?;
            }
        }
    }
    Err(ExtractError::NotFound)
}

struct TarFileToCopy<R> {
    reader: R,
    remaining: u64,
    padding: usize,
}

struct TarDirectory<S, R> {
    events: S,
    directories: Vec<String>,
    builder: tar::Builder<Vec<u8>>,
    file: Option<TarFileToCopy<R>>,
    finished: bool,
}

impl<S, R> TarDirectory<S, R>
where
    S: Stream<Item = io::Result<NarEvent<R>>> + Send + Unpin + 'static,
    R: AsyncRead + Send + Unpin + 'static,
{
    fn new(events: S, basename: String) -> io::Result<Self> {
        let mut archive = Self {
            events,
            directories: vec![basename],
            builder: tar::Builder::new(Vec::new()),
            file: None,
            finished: false,
        };
        archive.append_directory()?;
        Ok(archive)
    }

    fn into_stream(self) -> impl Stream<Item = io::Result<Bytes>> + Send {
        futures::stream::try_unfold(self, |mut archive| async move {
            Ok(archive
                .next_tar_bytes()
                .await?
                .map(|bytes| (bytes, archive)))
        })
    }

    async fn next_tar_bytes(&mut self) -> io::Result<Option<Bytes>> {
        loop {
            let headers = std::mem::take(self.builder.get_mut());
            if !headers.is_empty() {
                return Ok(Some(headers.into()));
            }
            if self.finished {
                return Ok(None);
            }
            if let Some(bytes) = self.copy_file_bytes().await? {
                return Ok(Some(bytes));
            }
            self.append_next_entry().await?;
        }
    }

    async fn copy_file_bytes(&mut self) -> io::Result<Option<Bytes>> {
        let Some(file) = &mut self.file else {
            return Ok(None);
        };
        let mut chunk = BytesMut::with_capacity(COPY_CHUNK_BYTES);
        let read = file.reader.read_buf(&mut chunk).await? as u64;
        if read == 0 && file.remaining > 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        file.remaining = file.remaining.saturating_sub(read);
        if read == 0 {
            chunk.resize(file.padding, 0);
            self.file = None;
        }
        Ok((!chunk.is_empty()).then(|| chunk.freeze()))
    }

    async fn append_next_entry(&mut self) -> io::Result<()> {
        let Some(event) = self.events.next().await.transpose()? else {
            return self.finish();
        };
        match event {
            NarEvent::StartDirectory { name } => {
                self.directories
                    .push(String::from_utf8_lossy(&name).into_owned());
                self.append_directory()
            }
            NarEvent::EndDirectory => {
                self.directories.pop();
                if self.directories.is_empty() {
                    return self.finish();
                }
                Ok(())
            }
            NarEvent::Symlink { name, target } => {
                let mut header = entry_header(tar::EntryType::Symlink, 0o777, 0);
                self.builder.append_link(
                    &mut header,
                    self.entry_path(&name),
                    String::from_utf8_lossy(&target).as_ref(),
                )
            }
            NarEvent::File {
                name,
                executable,
                size,
                reader,
            } => {
                let mode = if executable { 0o755 } else { 0o644 };
                let mut header = entry_header(tar::EntryType::Regular, mode, size);
                self.builder
                    .append_data(&mut header, self.entry_path(&name), io::empty())?;
                self.file = Some(TarFileToCopy {
                    reader,
                    remaining: size,
                    padding: ((TAR_BLOCK_BYTES - size % TAR_BLOCK_BYTES) % TAR_BLOCK_BYTES)
                        as usize,
                });
                Ok(())
            }
        }
    }

    fn append_directory(&mut self) -> io::Result<()> {
        let mut header = entry_header(tar::EntryType::Directory, 0o755, 0);
        let path = format!("{}/", self.directories.join("/"));
        self.builder.append_data(&mut header, path, io::empty())
    }

    fn entry_path(&self, name: &[u8]) -> String {
        format!(
            "{}/{}",
            self.directories.join("/"),
            String::from_utf8_lossy(name)
        )
    }

    fn finish(&mut self) -> io::Result<()> {
        self.finished = true;
        self.builder.finish()
    }
}

fn entry_header(entry_type: tar::EntryType, mode: u32, size: u64) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(entry_type);
    header.set_mode(mode);
    header.set_size(size);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    header
}
