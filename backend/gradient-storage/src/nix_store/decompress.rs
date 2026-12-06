/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Result, bail};
use async_compression::tokio::bufread::ZstdDecoder;
use bytes::Bytes;
use futures::stream::BoxStream;
use std::io;
use std::pin::Pin;
use tokio::io::{AsyncBufRead, BufReader};
use tokio_util::io::{StreamReader, SyncIoBridge};

const XZ_DECODE_PIPE_BYTES: usize = 256 * 1024;

pub fn decompress_nar(
    compression: &str,
    body: BoxStream<'static, io::Result<Bytes>>,
) -> Result<Pin<Box<dyn AsyncBufRead + Send>>> {
    let compressed = StreamReader::new(body);
    Ok(match compression {
        "none" => Box::pin(compressed),
        "zstd" => Box::pin(BufReader::new(ZstdDecoder::new(compressed))),
        "xz" => {
            let (decoded_writer, decoded_reader) = tokio::io::duplex(XZ_DECODE_PIPE_BYTES);
            let mut decoder =
                xz2::read::XzDecoder::new_multi_decoder(SyncIoBridge::new(compressed));
            let mut decoded = SyncIoBridge::new(decoded_writer);
            tokio::task::spawn_blocking(move || io::copy(&mut decoder, &mut decoded));
            Box::pin(BufReader::new(decoded_reader))
        }
        other => bail!("Gradient can't decompress NAR files with the compression {other}."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;
    use std::io::Write as _;
    use tokio::io::AsyncReadExt as _;

    fn chunked(bytes: Vec<u8>) -> BoxStream<'static, io::Result<Bytes>> {
        let chunks: Vec<io::Result<Bytes>> = bytes
            .chunks(7)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        futures::stream::iter(chunks).boxed()
    }

    async fn read_all(compression: &str, compressed: Vec<u8>) -> Vec<u8> {
        let mut reader = decompress_nar(compression, chunked(compressed)).expect("known");
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.expect("decoded");
        out
    }

    #[tokio::test]
    async fn decodes_every_supported_compression() {
        let nar = b"nix-archive-1 payload".repeat(1000);
        let mut xz = xz2::write::XzEncoder::new(Vec::new(), 6);
        xz.write_all(&nar).expect("xz");
        let xz = xz.finish().expect("xz");
        let zstd = zstd::encode_all(&nar[..], 3).expect("zstd");

        assert_eq!(read_all("none", nar.clone()).await, nar);
        assert_eq!(read_all("zstd", zstd).await, nar);
        assert_eq!(read_all("xz", xz).await, nar);
    }

    #[test]
    fn rejects_unknown_compression() {
        assert!(decompress_nar("bzip2", chunked(Vec::new())).is_err());
    }
}
