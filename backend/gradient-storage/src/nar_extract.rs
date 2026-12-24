/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::channel_tarball::write_remaining_compressed_tar;
use crate::nar_reader::parse_nar_with_path_limit;
use bytes::{Bytes, BytesMut};
use futures::stream::BoxStream;
use futures::{Stream, StreamExt as _};
use gradient_types::constants::TAR_ZSTD_LEVEL;
use harmonia_file_nar::NarEvent;
use std::io::{self, Write};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

const DOWNLOAD_CHUNK_TIMEOUT: Duration = Duration::from_secs(60);
const DOWNLOAD_QUEUE_CAPACITY: usize = 4;
pub const DOWNLOAD_CHUNK_BYTES: usize = 128 * 1024;

pub type ByteChunkStream = BoxStream<'static, io::Result<Bytes>>;

#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("path not found in NAR")]
    NotFound,
    #[error("NAR io error: {0}")]
    Io(#[from] io::Error),
}

pub enum Extracted {
    File {
        contents: ByteChunkStream,
        executable: bool,
        size: u64,
    },
    Directory {
        tar_zst: ByteChunkStream,
    },
}

impl std::fmt::Debug for Extracted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File { size, .. } => f.debug_struct("File").field("size", size).finish(),
            Self::Directory { .. } => f.debug_struct("Directory").finish(),
        }
    }
}

pub async fn extract_path_from_reader<R, H>(
    reader: R,
    relative_path: &str,
    held_until_end: H,
) -> Result<Extracted, ExtractError>
where
    R: AsyncRead + Send + Unpin + 'static,
    H: Send + 'static,
{
    let target: Vec<&[u8]> = relative_path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::as_bytes)
        .collect();
    let Some((basename, parents)) = target.split_last() else {
        return Err(ExtractError::NotFound);
    };

    let mut events = parse_nar_with_path_limit(reader);
    let mut stack: Vec<Vec<u8>> = Vec::new();
    while let Some(event) = events.next().await {
        match event? {
            NarEvent::StartDirectory { name } => {
                if !name.is_empty() {
                    stack.push(name.to_vec());
                }
                if stack == target {
                    return Ok(Extracted::Directory {
                        tar_zst: compressed_tar_stream(events, basename.to_vec(), held_until_end),
                    });
                }
            }
            NarEvent::EndDirectory => {
                stack.pop();
            }
            NarEvent::Symlink { .. } => {}
            NarEvent::File {
                name,
                executable,
                size,
                mut reader,
            } => {
                if stack == parents && name.as_ref() == *basename {
                    let contents = stream_byte_chunks(move |chunks| async move {
                        let _held = (events, held_until_end);
                        send_file_chunks(reader, size, &chunks).await
                    });
                    return Ok(Extracted::File {
                        contents,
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

pub fn stream_byte_chunks<F, W>(write: F) -> ByteChunkStream
where
    F: FnOnce(mpsc::Sender<Bytes>) -> W,
    W: Future<Output = io::Result<()>> + Send + 'static,
{
    let (sender, receiver) = mpsc::channel(DOWNLOAD_QUEUE_CAPACITY);
    let mut writer = tokio::task::JoinSet::new();
    writer.spawn(write(sender));
    futures::stream::unfold(
        (receiver, writer),
        |(mut receiver, mut writer)| async move {
            if let Some(chunk) = receiver.recv().await {
                return Some((Ok(chunk), (receiver, writer)));
            }
            match writer
                .join_next()
                .await?
                .map_err(io::Error::other)
                .flatten()
            {
                Ok(()) => None,
                Err(error) => Some((Err(error), (receiver, writer))),
            }
        },
    )
    .boxed()
}

pub async fn send_chunk_with_timeout(chunks: &mpsc::Sender<Bytes>, chunk: Bytes) -> io::Result<()> {
    tokio::time::timeout(DOWNLOAD_CHUNK_TIMEOUT, chunks.send(chunk))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "The client did not read the download for {} seconds.",
                    DOWNLOAD_CHUNK_TIMEOUT.as_secs()
                ),
            )
        })?
        .map_err(|_| io::ErrorKind::BrokenPipe.into())
}

async fn send_file_chunks<R>(
    mut reader: R,
    size: u64,
    chunks: &mpsc::Sender<Bytes>,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
{
    let mut sent = 0;
    loop {
        let mut chunk = BytesMut::with_capacity(DOWNLOAD_CHUNK_BYTES);
        if reader.read_buf(&mut chunk).await? == 0 {
            break;
        }
        sent += chunk.len() as u64;
        send_chunk_with_timeout(chunks, chunk.freeze()).await?;
    }
    if sent == size {
        Ok(())
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

fn compressed_tar_stream<S, F, H>(events: S, directory_name: Vec<u8>, held: H) -> ByteChunkStream
where
    S: Stream<Item = io::Result<NarEvent<F>>> + Send + Unpin + 'static,
    F: AsyncRead + Send + Unpin + 'static,
    H: Send + 'static,
{
    stream_byte_chunks(move |chunks| async move {
        let _held = held;
        let mut events = events;
        let writer = io::BufWriter::with_capacity(
            DOWNLOAD_CHUNK_BYTES,
            ChannelWriter {
                chunks: Some(chunks),
                runtime: Handle::current(),
            },
        );
        write_remaining_compressed_tar(
            &mut events,
            &directory_name,
            writer,
            TAR_ZSTD_LEVEL,
            |_, _| true,
        )
        .await
        .map(drop)
        .map_err(io::Error::other)
    })
}

struct ChannelWriter {
    chunks: Option<mpsc::Sender<Bytes>>,
    runtime: Handle,
}

impl Write for ChannelWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let chunks = self.chunks.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        let sent = self.runtime.block_on(send_chunk_with_timeout(
            chunks,
            Bytes::copy_from_slice(bytes),
        ));
        if sent.is_err() {
            self.chunks = None;
        }
        sent.map(|()| bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::TryStreamExt as _;

    #[tokio::test]
    async fn an_error_of_the_writer_is_the_last_item_of_the_stream() {
        let items: Vec<io::Result<Bytes>> = stream_byte_chunks(|chunks| async move {
            send_chunk_with_timeout(&chunks, Bytes::from_static(b"part")).await?;
            Err(io::ErrorKind::UnexpectedEof.into())
        })
        .collect()
        .await;

        assert_eq!(items.len(), 2);
        assert_eq!(items[0].as_ref().expect("first chunk"), "part");
        assert!(items[1].is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_reading_ends_the_download() {
        let (held, mut released) = mpsc::channel::<()>(1);
        let stream = stream_byte_chunks(|chunks| async move {
            let _held = held;
            loop {
                send_chunk_with_timeout(&chunks, Bytes::from_static(b"part")).await?;
            }
        });

        assert_eq!(released.recv().await, None);
        assert!(stream.try_collect::<Vec<Bytes>>().await.is_err());
    }
}
