/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::AdvertisedRef;
use crate::SourceError;
use crate::git::allowlisted_git_smart_http_subtransport::GitHttpSmartSubtransport;
use crate::git::git_credentials::CURRENT_THREAD_GIT_TRANSPORT_ERROR;
use crate::git::git_network_limits::RefAdvertisementEnd;
use crate::git::packet_line::{
    Packet, PacketReader, VERSION_2_LINE, append_length_prefixed_line, parse_full_object_id,
};
use crate::git::ssh::{self, ProtocolVersion, SshSubtransport};
use git2::transport::Service;
use gradient_util::http_base_url::remove_user_name_and_password_from_urls_in_error_text;
use std::io::{self, Read, Write};
use tracing::debug;

const MAX_REF_PREFIX_BYTES: usize = 4096;

pub(super) fn request_refs_with_prefixes(
    url: &str,
    prefixes: &[String],
) -> Result<Option<Vec<AdvertisedRef>>, SourceError> {
    let scheme = url.split_once("://").map_or("", |(scheme, _)| scheme);
    let refs = if ["http", "https"].contains(&scheme) {
        request_http_refs(url, prefixes)
    } else if ssh::is_ssh_address(url) {
        request_refs_over_ssh(url, prefixes)
    } else {
        return Ok(None);
    };
    match refs {
        Ok(refs) => Ok(Some(refs)),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(SourceError::GitCommandFailed {
            stderr: error.to_string(),
        }),
    }
}

fn request_http_refs(url: &str, prefixes: &[String]) -> io::Result<Vec<AdvertisedRef>> {
    let transport = GitHttpSmartSubtransport::new_with_thread_credentials(url);
    let open = |service| {
        transport
            .request_stream_for_service(url, service)
            .map(|stream| {
                PacketReader::new(
                    stream.request_protocol_version_2(),
                    RefAdvertisementEnd::RefAdvertisementIsWholeStream,
                )
            })
            .map_err(git_to_io_error)
    };
    let mut packets = open(Service::UploadPackLs)?;
    read_refs_over_stream(&mut packets, prefixes, |packets, request| {
        *packets = open(Service::UploadPack)?;
        packets.send_request(request)
    })
}

fn request_refs_over_ssh(url: &str, prefixes: &[String]) -> io::Result<Vec<AdvertisedRef>> {
    let stream = SshSubtransport::new_with_thread_credentials(url)
        .and_then(|transport| transport.start_upload_pack(url, ProtocolVersion::Version2))
        .map_err(git_to_io_error)?;
    let mut packets = PacketReader::new(stream, RefAdvertisementEnd::RefAdvertisementIsWholeStream);
    let refs = read_refs_over_stream(&mut packets, prefixes, PacketReader::send_request);
    let _ = packets.send_request(b"0000");
    refs
}

fn git_to_io_error(error: git2::Error) -> io::Error {
    io::Error::other(error.message().to_owned())
}

fn read_refs_over_stream<S: Read + Write>(
    packets: &mut PacketReader<S>,
    prefixes: &[String],
    send_request: impl FnOnce(&mut PacketReader<S>, &[u8]) -> io::Result<()>,
) -> io::Result<Vec<AdvertisedRef>> {
    let Some(first_line) = packets.read_first_answer_line()? else {
        return Ok(Vec::new());
    };
    if first_line != VERSION_2_LINE {
        return read_advertised_refs(&first_line, packets);
    }
    let capabilities = packets
        .read_v2_server_capabilities()?
        .ok_or(io::ErrorKind::InvalidData)?;
    let request = build_ls_refs_request(&capabilities, prefixes)?;
    send_request(packets, &request)
        .and_then(|()| read_ls_refs_reply(packets))
        .map_err(|error| {
            let is_rate_limited = CURRENT_THREAD_GIT_TRANSPORT_ERROR.with_borrow(|stored| {
                matches!(stored, Some(SourceError::HostRateLimitRefused { .. }))
            });
            if is_rate_limited {
                return error;
            }
            CURRENT_THREAD_GIT_TRANSPORT_ERROR.take();
            debug!(
                error = remove_user_name_and_password_from_urls_in_error_text(&error.to_string()),
                "ref listing with protocol version 2 failed"
            );
            io::ErrorKind::InvalidData.into()
        })
}

fn read_advertised_refs<S: Read>(
    first_line: &[u8],
    packets: &mut PacketReader<S>,
) -> io::Result<Vec<AdvertisedRef>> {
    let first_line = String::from_utf8_lossy(first_line);
    let (first_ref, capabilities) = first_line.split_once('\0').unwrap_or((&first_line, ""));
    let mut refs = vec![parse_advertised_ref(first_ref)?];
    refs.retain(|first| first.name != "capabilities^{}");
    loop {
        match packets.read_packet()? {
            Packet::Data(line) if line.starts_with(b"shallow ") => {}
            Packet::Data(line) => refs.push(parse_advertised_ref(&String::from_utf8_lossy(line))?),
            Packet::SectionEnd => return Err(io::ErrorKind::InvalidData.into()),
            Packet::Flush => break,
        }
    }
    if let Some(head) = refs.iter_mut().find(|r| r.name == "HEAD") {
        head.symref_target = capabilities
            .split_ascii_whitespace()
            .find_map(|capability| capability.strip_prefix("symref=HEAD:"))
            .map(str::to_owned);
    }
    Ok(refs)
}

fn build_ls_refs_request(capabilities: &[Vec<u8>], prefixes: &[String]) -> io::Result<Vec<u8>> {
    let lists_refs = capabilities
        .iter()
        .any(|line| line == b"ls-refs" || line.starts_with(b"ls-refs="));
    let object_format = capabilities
        .iter()
        .find_map(|line| line.strip_prefix(b"object-format="));
    if !lists_refs || object_format.is_some_and(|format| format != b"sha1") {
        return Err(io::ErrorKind::InvalidData.into());
    }

    let mut request = Vec::new();
    append_length_prefixed_line(&mut request, "command=ls-refs");
    if object_format.is_some() {
        append_length_prefixed_line(&mut request, "object-format=sha1");
    }
    request.extend(b"0001");
    append_length_prefixed_line(&mut request, "peel");
    append_length_prefixed_line(&mut request, "symrefs");
    for prefix in prefixes {
        let prefix = &prefix[..prefix.floor_char_boundary(MAX_REF_PREFIX_BYTES)];
        append_length_prefixed_line(&mut request, &format!("ref-prefix {prefix}"));
    }
    request.extend(b"0000");
    Ok(request)
}

fn read_ls_refs_reply<S: Read>(packets: &mut PacketReader<S>) -> io::Result<Vec<AdvertisedRef>> {
    let mut refs = Vec::new();
    loop {
        let line = match packets.read_packet()? {
            Packet::Data(line) => String::from_utf8_lossy(line),
            Packet::SectionEnd => return Err(io::ErrorKind::InvalidData.into()),
            Packet::Flush => return Ok(refs),
        };
        let mut words = line.trim_end_matches('\n').splitn(3, ' ');
        let id = words.next().unwrap_or_default();
        let name = words.next().unwrap_or_default();
        let attributes = words.next().unwrap_or_default();
        let attribute = |key| {
            attributes
                .split(' ')
                .find_map(|attribute| attribute.strip_prefix(key))
        };
        refs.push(AdvertisedRef {
            symref_target: attribute("symref-target:").map(str::to_owned),
            ..parse_advertised_ref(&format!("{id} {name}"))?
        });
        if let Some(commit) = attribute("peeled:") {
            refs.push(parse_advertised_ref(&format!("{commit} {name}^{{}}"))?);
        }
    }
}

fn parse_advertised_ref(line: &str) -> io::Result<AdvertisedRef> {
    line.trim_end_matches('\n')
        .split_once(' ')
        .filter(|(_, name)| !name.is_empty())
        .and_then(|(id, name)| {
            Some(AdvertisedRef {
                name: name.to_owned(),
                oid: parse_full_object_id(id.as_bytes())?.as_bytes().to_vec(),
                symref_target: None,
            })
        })
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}
