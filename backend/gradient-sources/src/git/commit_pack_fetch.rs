/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::allowlisted_git_smart_http_subtransport::GitHttpSmartSubtransport;
use super::git_credentials::{CURRENT_THREAD_GIT_TRANSPORT_ERROR, is_host_rate_limit_refused};
use super::git_network_limits::{
    RefAdvertisementEnd, blocking_git_fetch_limit_exceeded_reason_before_connect,
};
use super::packet_line::{
    Packet, PacketReader, VERSION_2_LINE, append_length_prefixed_line, parse_full_object_id,
};
use super::repository_cache::FetchCache;
use git2::transport::Service;
use git2::{Oid, Repository};
use gradient_types::input::redact_credentials_in_text;
use std::io::{self, Read, Write};
use tracing::debug;

const MAX_PACKETS_BEFORE_PACK: usize = 64;
const MAX_SHALLOW_LINES: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitObjectsToSend {
    CommitAndFiles,
    CommitOnly,
}

pub(super) struct FetchRequest<'a> {
    pub(super) commit: Oid,
    pub(super) objects: CommitObjectsToSend,
    pub(super) cache: Option<&'a FetchCache>,
}

struct ServerFetchFlags {
    supports_object_format: bool,
    supports_filter: bool,
}

pub(super) fn fetch_commit_v2(
    repository: &Repository,
    url: &str,
    request: &FetchRequest<'_>,
) -> Result<bool, git2::Error> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Ok(false);
    }
    let transport = GitHttpSmartSubtransport::new_with_thread_credentials(url);
    let Some(flags) = request_v2_capabilities(&transport, url)? else {
        return Ok(false);
    };
    let already_have_commit = match request.cache {
        Some(cache) => cache
            .link_packs_into(url, repository)
            .map_err(to_git_error)?,
        None => None,
    };
    let fetched = write_pack_from_fetch_answer(
        repository,
        &transport,
        url,
        &build_fetch_request_body(request, already_have_commit, &flags),
    )
    .and_then(|()| repository.find_commit(request.commit).map(drop));
    match fetched {
        Ok(()) => {
            if let Some(cache) = request.cache
                && already_have_commit != Some(request.commit)
            {
                cache.keep_pack_links(url, repository, request.commit);
            }
            Ok(true)
        }
        Err(error) if already_have_commit.is_some() || is_host_rate_limit_refused() => Err(error),
        Err(error) => {
            CURRENT_THREAD_GIT_TRANSPORT_ERROR.take();
            debug!(
                commit = %request.commit,
                error = %redact_credentials_in_text(&error.to_string()),
                "fetch with protocol version 2 refused"
            );
            Ok(false)
        }
    }
}

fn request_v2_capabilities(
    transport: &GitHttpSmartSubtransport,
    url: &str,
) -> Result<Option<ServerFetchFlags>, git2::Error> {
    let stream = transport
        .request_stream_for_service(url, Service::UploadPackLs)?
        .request_protocol_version_2();
    let mut packets = PacketReader::new(stream, RefAdvertisementEnd::RefAdvertisementIsWholeStream);
    let first_line = packets.read_first_answer_line().map_err(to_git_error)?;
    if first_line.as_deref() != Some(VERSION_2_LINE) {
        return Ok(None);
    }
    let Some(capabilities) = packets
        .read_v2_server_capabilities()
        .map_err(to_git_error)?
    else {
        return Ok(None);
    };
    let values = |key: &'static [u8]| {
        capabilities
            .iter()
            .filter_map(move |line| line.strip_prefix(key))
    };
    if values(b"object-format=").any(|format| format != b"sha1") {
        return Ok(None);
    }
    Ok(Some(ServerFetchFlags {
        supports_object_format: values(b"object-format=").next().is_some(),
        supports_filter: values(b"fetch=")
            .flat_map(|features| features.split(|byte| *byte == b' '))
            .any(|feature| feature == b"filter"),
    }))
}

fn build_fetch_request_body(
    request: &FetchRequest<'_>,
    already_have_commit: Option<Oid>,
    flags: &ServerFetchFlags,
) -> Vec<u8> {
    let mut body = Vec::new();
    append_length_prefixed_line(&mut body, "command=fetch");
    if flags.supports_object_format {
        append_length_prefixed_line(&mut body, "object-format=sha1");
    }
    body.extend(b"0001");
    append_length_prefixed_line(&mut body, "ofs-delta");
    append_length_prefixed_line(&mut body, "deepen 1");
    if flags.supports_filter && request.objects == CommitObjectsToSend::CommitOnly {
        append_length_prefixed_line(&mut body, "filter tree:0");
    }
    append_length_prefixed_line(&mut body, &format!("want {}", request.commit));
    if let Some(commit) = already_have_commit {
        append_length_prefixed_line(&mut body, "thin-pack");
        append_length_prefixed_line(&mut body, &format!("shallow {commit}"));
        append_length_prefixed_line(&mut body, &format!("have {commit}"));
    }
    append_length_prefixed_line(&mut body, "done");
    body.extend(b"0000");
    body
}

fn write_pack_from_fetch_answer(
    repository: &Repository,
    transport: &GitHttpSmartSubtransport,
    url: &str,
    request_body: &[u8],
) -> Result<(), git2::Error> {
    let mut stream = transport
        .request_stream_for_service(url, Service::UploadPack)?
        .request_protocol_version_2();
    stream.write_all(request_body).map_err(to_git_error)?;
    let mut packets = PacketReader::new(stream, RefAdvertisementEnd::NoRefAdvertisementInStream);

    let shallow_commits = read_shallow_commit_ids(&mut packets)?;
    let objects = repository.odb()?;
    let mut pack = objects.packwriter()?;
    pack.progress(|_| blocking_git_fetch_limit_exceeded_reason_before_connect().is_none());
    loop {
        match packets.read_packet().map_err(to_git_error)? {
            Packet::Data([1, contents @ ..]) => pack.write_all(contents).map_err(to_git_error)?,
            Packet::Data([3, refusal @ ..]) => {
                return Err(git2::Error::from_str(
                    String::from_utf8_lossy(refusal).trim_end(),
                ));
            }
            Packet::Data(_) => {}
            Packet::Flush | Packet::SectionEnd => break,
        }
    }
    pack.commit()?;
    if !shallow_commits.is_empty() {
        let lines: String = shallow_commits
            .iter()
            .map(|commit| format!("{commit}\n"))
            .collect();
        std::fs::write(repository.path().join("shallow"), lines).map_err(to_git_error)?;
    }
    Ok(())
}

fn read_shallow_commit_ids<S: Read>(
    packets: &mut PacketReader<S>,
) -> Result<Vec<Oid>, git2::Error> {
    let mut shallow_commits = Vec::new();
    for _ in 0..MAX_PACKETS_BEFORE_PACK {
        match packets.read_packet().map_err(to_git_error)? {
            Packet::Data(b"packfile\n") => return Ok(shallow_commits),
            Packet::Data(line) => {
                if let Some(id) = line.strip_prefix(b"shallow ") {
                    let commit = parse_full_object_id(id.strip_suffix(b"\n").unwrap_or(id))
                        .filter(|_| shallow_commits.len() < MAX_SHALLOW_LINES)
                        .ok_or_else(|| {
                            git2::Error::from_str(
                                "The Git server sent an invalid or surplus `shallow` line.",
                            )
                        })?;
                    shallow_commits.push(commit);
                } else if let Some(refusal) = line.strip_prefix(b"ERR ") {
                    return Err(git2::Error::from_str(
                        String::from_utf8_lossy(refusal).trim_end(),
                    ));
                }
            }
            Packet::SectionEnd => {}
            Packet::Flush => return Err(git2::Error::from_str("The Git server sent no pack.")),
        }
    }
    Err(git2::Error::from_str(
        "The Git server sent too many lines before the pack.",
    ))
}

fn to_git_error(error: io::Error) -> git2::Error {
    git2::Error::from_str(&error.to_string())
}
