/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use async_compression::tokio::bufread::ZstdDecoder;
use bytes::Bytes;
use futures::stream::{BoxStream, Stream, StreamExt as _};
use harmonia_file_nar::NarEvent;
use std::io;
use tokio::io::{AsyncBufRead, AsyncRead};
use tokio_util::io::StreamReader;

const MAX_ENTRY_PATH_BYTES: usize = 4096;

pub fn nar_reader_from_zstd<R: AsyncBufRead>(compressed: R) -> ZstdDecoder<R> {
    let mut decoder = ZstdDecoder::new(compressed);
    decoder.multiple_members(true);
    decoder
}

pub fn nar_reader_from_stream(
    stream: BoxStream<'static, anyhow::Result<Bytes>>,
) -> impl AsyncRead + Send + Unpin + 'static {
    nar_reader_from_zstd(StreamReader::new(
        stream.map(|chunk| chunk.map_err(io::Error::other)),
    ))
}

pub fn parse_nar_with_path_limit<R>(
    reader: R,
) -> impl Stream<Item = io::Result<NarEvent<impl AsyncRead + Unpin + use<R>>>> + Unpin + use<R>
where
    R: AsyncRead + Unpin,
{
    let mut directory_lengths: Vec<usize> = Vec::new();
    let mut directory_bytes = 0;
    harmonia_file_nar::parse_nar(reader).map(move |event| {
        let event = event?;
        let name_bytes = match &event {
            NarEvent::File { name, .. }
            | NarEvent::Symlink { name, .. }
            | NarEvent::StartDirectory { name } => name.len(),
            NarEvent::EndDirectory => {
                directory_bytes -= directory_lengths.pop().unwrap_or_default();
                return Ok(event);
            }
        };
        if directory_bytes + name_bytes > MAX_ENTRY_PATH_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "The NAR has an entry with a path longer than {MAX_ENTRY_PATH_BYTES} bytes."
                ),
            ));
        }
        if matches!(event, NarEvent::StartDirectory { .. }) {
            directory_lengths.push(name_bytes + 1);
            directory_bytes += name_bytes + 1;
        }
        Ok(event)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use harmonia_file_nar::archive::test_data::{TestNarEvent, TestNarEvents};
    use harmonia_file_nar::archive::write_nar;
    use tokio::io::AsyncReadExt as _;

    fn nar_with_nested_directories(levels: usize, name_bytes: usize) -> Vec<u8> {
        let name = Bytes::from(vec![b'd'; name_bytes]);
        let mut events: TestNarEvents = vec![TestNarEvent::StartDirectory { name: Bytes::new() }];
        for _ in 0..levels {
            events.push(TestNarEvent::StartDirectory { name: name.clone() });
        }
        for _ in 0..=levels {
            events.push(TestNarEvent::EndDirectory);
        }
        write_nar(&events).to_vec()
    }

    async fn count_entries(nar: Vec<u8>) -> io::Result<usize> {
        let mut events = parse_nar_with_path_limit(io::Cursor::new(nar));
        let mut count = 0;
        while let Some(event) = events.next().await {
            event?;
            count += 1;
        }
        Ok(count)
    }

    #[tokio::test]
    async fn entry_paths_over_4096_bytes_end_the_parse_with_an_error() {
        assert!(
            count_entries(nar_with_nested_directories(16, 200))
                .await
                .is_ok()
        );
        let error = count_entries(nar_with_nested_directories(40, 200))
            .await
            .expect_err("40 directories with 200 bytes each");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn every_zstd_frame_of_a_nar_is_read() {
        let mut compressed = zstd::encode_all(&b"first "[..], 1).expect("zstd");
        compressed.extend(zstd::encode_all(&b"second"[..], 1).expect("zstd"));
        let stream = futures::stream::iter([Ok(Bytes::from(compressed))]).boxed();

        let mut decoded = String::new();
        nar_reader_from_stream(stream)
            .read_to_string(&mut decoded)
            .await
            .expect("both frames");

        assert_eq!(decoded, "first second");
    }
}
