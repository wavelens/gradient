/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::io::{self, BufRead, BufReader, Read, Write};

pub fn compress(document: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = zstd::Encoder::new(Vec::new(), zstd::DEFAULT_COMPRESSION_LEVEL)?;
    encoder.include_contentsize(true)?;
    encoder.set_pledged_src_size(Some(document.len() as u64))?;
    encoder.write_all(document)?;
    encoder.finish()
}

pub fn decompress(stored: &[u8]) -> io::Result<Vec<u8>> {
    zstd::decode_all(stored)
}

pub fn open_zstd_reader(stored: &[u8]) -> io::Result<impl Read> {
    zstd::Decoder::with_buffer(stored)
}

pub fn compressed_file_matches_bytes(stored: &[u8], document: &[u8]) -> io::Result<bool> {
    let mut reader = BufReader::new(open_zstd_reader(stored)?);
    let mut rest = document;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(rest.is_empty());
        }
        let Some(after) = rest.strip_prefix(chunk) else {
            return Ok(false);
        };
        rest = after;
        let read = chunk.len();
        reader.consume(read);
    }
}

pub fn read_uncompressed_size(stored: &[u8]) -> Option<u64> {
    zstd::zstd_safe::get_frame_content_size(stored)
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compressed_document_is_the_same_after_decompression() {
        let document = br#"{"bomFormat":"CycloneDX"}"#.repeat(100);
        let stored = compress(&document).expect("the document is compressed");
        assert!(stored.len() < document.len());
        assert_eq!(decompress(&stored).expect("zstd"), document);
        assert_eq!(read_uncompressed_size(&stored), Some(document.len() as u64));
        assert!(decompress(b"cyclonedx").is_err());
        assert_eq!(read_uncompressed_size(b"cyclonedx"), None);
    }

    #[test]
    fn only_equal_bytes_match_a_compressed_document() {
        let document = br#"{"bomFormat":"CycloneDX"}"#.repeat(10_000);
        let stored = compress(&document).expect("the document is compressed");
        let matches = |bytes: &[u8]| compressed_file_matches_bytes(&stored, bytes).expect("zstd");
        assert!(matches(&document));
        assert!(!matches(&document[..document.len() - 1]));
        assert!(!matches(&[&document[..], b" "].concat()));
        assert!(!matches(b""));
        assert!(compressed_file_matches_bytes(b"cyclonedx", &document).is_err());
    }
}
