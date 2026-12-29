/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::git_network_limits::{
    GitNetworkStreamReadDeadlineAndByteLimitChecker, RefAdvertisementEnd,
};
use git2::Oid;
use std::io::{self, BufReader, Read, Write};

pub(super) const VERSION_2_LINE: &[u8] = b"version 2\n";
const MAX_PACKET_BYTES: usize = 65520;
const MAX_CAPABILITY_PACKETS: usize = 256;

pub(super) enum Packet<'a> {
    Data(&'a [u8]),
    SectionEnd,
    Flush,
}

pub(super) struct PacketReader<S> {
    stream: BufReader<GitNetworkStreamReadDeadlineAndByteLimitChecker<S>>,
    packet: Vec<u8>,
}

impl<S: Read> PacketReader<S> {
    pub(super) fn new(stream: S, advertisement: RefAdvertisementEnd) -> Self {
        let stream = GitNetworkStreamReadDeadlineAndByteLimitChecker::new(stream, advertisement);
        Self {
            stream: BufReader::with_capacity(MAX_PACKET_BYTES, stream),
            packet: vec![0; MAX_PACKET_BYTES],
        }
    }

    pub(super) fn read_packet(&mut self) -> io::Result<Packet<'_>> {
        let mut length = [0; 4];
        self.stream.read_exact(&mut length)?;
        let length = std::str::from_utf8(&length)
            .ok()
            .and_then(|digits| usize::from_str_radix(digits, 16).ok())
            .filter(|length| *length <= MAX_PACKET_BYTES)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "The Git server sent an invalid packet length.",
                )
            })?;
        match length {
            0 | 2 => Ok(Packet::Flush),
            1 | 3 => Ok(Packet::SectionEnd),
            _ => {
                let contents = &mut self.packet[..length - 4];
                self.stream.read_exact(contents)?;
                Ok(Packet::Data(contents))
            }
        }
    }

    pub(super) fn read_first_answer_line(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut after_service_header = false;
        loop {
            match self.read_packet()? {
                Packet::Data(b"# service=git-upload-pack\n") => after_service_header = true,
                Packet::Data(line) => return Ok(Some(line.to_vec())),
                Packet::Flush if after_service_header => after_service_header = false,
                Packet::Flush | Packet::SectionEnd => return Ok(None),
            }
        }
    }

    pub(super) fn read_v2_server_capabilities(&mut self) -> io::Result<Option<Vec<Vec<u8>>>> {
        let mut capabilities = Vec::new();
        while capabilities.len() < MAX_CAPABILITY_PACKETS {
            match self.read_packet()? {
                Packet::Data(line) => capabilities.push(line.trim_ascii_end().to_vec()),
                Packet::SectionEnd => {}
                Packet::Flush => return Ok(Some(capabilities)),
            }
        }
        Ok(None)
    }
}

impl<S: Write> PacketReader<S> {
    pub(super) fn send_request(&mut self, request: &[u8]) -> io::Result<()> {
        let stream = self.stream.get_mut();
        stream.write_all(request)?;
        stream.flush()
    }
}

pub(super) fn append_length_prefixed_line(body: &mut Vec<u8>, line: &str) {
    body.extend(format!("{:04x}{line}\n", line.len() + 5).into_bytes());
}

pub(super) fn parse_full_object_id(digits: &[u8]) -> Option<Oid> {
    (digits.len() == 40 && digits.iter().all(u8::is_ascii_hexdigit))
        .then(|| Oid::from_str(std::str::from_utf8(digits).ok()?).ok())
        .flatten()
}
