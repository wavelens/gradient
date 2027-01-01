/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use rkyv::rancor::Error as RkyvError;
use rkyv::util::AlignedVec;
use rkyv::{Archive, Deserialize as RkyvDeserialize, Serialize as RkyvSerialize};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

use crate::stats::{AttrCost, StatsDelta};

/// The version must be bumped whenever the frame layout or a type's rkyv shape changes.
/// A mismatch can only happen when the binary is replaced mid-run.
pub const EVAL_IPC_VERSION: u8 = 24;

pub const MAX_FRAME_BYTES: u32 = 64 * 1024 * 1024;

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Archive,
    RkyvSerialize,
    RkyvDeserialize,
    Serialize,
    Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct AttrError {
    pub attr: String,
    pub message: String,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Archive, RkyvSerialize, RkyvDeserialize, Serialize, Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct DiscoveryShard {
    pub pattern: String,
    #[serde(default)]
    pub only: Option<Vec<String>>,
}

impl DiscoveryShard {
    pub(crate) fn attribute_count(&self) -> usize {
        self.only.as_ref().map_or(1, Vec::len)
    }
}

impl From<crate::wildcard_walk::Shard> for DiscoveryShard {
    fn from(shard: crate::wildcard_walk::Shard) -> Self {
        Self {
            pattern: crate::wildcard_walk::segments_to_pattern(&shard.segments),
            only: shard.only,
        }
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Archive, RkyvSerialize, RkyvDeserialize, Serialize, Deserialize,
)]
#[rkyv(derive(Debug))]
pub enum NixEvaluationFetchUrlAccess {
    NoUrlLimit,
    LockedInputsAndUrlPrefixes {
        allowed_uri_prefixes: Vec<String>,
        extra_allowed_uri_prefixes: Vec<String>,
    },
}

impl Default for NixEvaluationFetchUrlAccess {
    fn default() -> Self {
        Self::LockedInputsAndUrlPrefixes {
            allowed_uri_prefixes: Vec::new(),
            extra_allowed_uri_prefixes: Vec::new(),
        }
    }
}

impl NixEvaluationFetchUrlAccess {
    pub fn nix_allowed_uris_from_locked_flake_input_fetch_urls_and_extra_prefixes(
        &self,
        locked_input_fetch_urls: Vec<String>,
    ) -> Option<Vec<String>> {
        let Self::LockedInputsAndUrlPrefixes {
            allowed_uri_prefixes,
            extra_allowed_uri_prefixes,
        } = self
        else {
            return None;
        };

        Some(
            locked_input_fetch_urls
                .into_iter()
                .filter(|url| {
                    allowed_uri_prefixes
                        .iter()
                        .any(|prefix| url.starts_with(prefix.as_str()))
                })
                .chain(extra_allowed_uri_prefixes.iter().cloned())
                .collect(),
        )
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Archive, RkyvSerialize, RkyvDeserialize, Serialize, Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct FlakeEvalTarget {
    pub repository: String,
    #[serde(default)]
    pub input_overrides: Vec<(String, String)>,
    #[serde(default)]
    pub nix_evaluation_fetch_url_access: NixEvaluationFetchUrlAccess,
}

#[cfg(test)]
pub(crate) fn placeholder_repo_eval_target() -> FlakeEvalTarget {
    FlakeEvalTarget {
        repository: "repo".into(),
        input_overrides: Vec::new(),
        nix_evaluation_fetch_url_access: NixEvaluationFetchUrlAccess::default(),
    }
}

#[derive(Debug, Clone, Archive, RkyvSerialize, RkyvDeserialize, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EvalRequest {
    Plan {
        #[serde(flatten)]
        eval_target: FlakeEvalTarget,
        wildcards: Vec<String>,
    },
    List {
        #[serde(flatten)]
        eval_target: FlakeEvalTarget,
        wildcards: Vec<String>,
        #[serde(default)]
        only: Option<Vec<String>>,
        #[serde(default)]
        run_overrides: Option<String>,
    },
    Fingerprint {
        #[serde(flatten)]
        eval_target: FlakeEvalTarget,
    },
    UpdateNestedInputs {
        #[serde(flatten)]
        eval_target: FlakeEvalTarget,
        updated_inputs: Vec<String>,
    },
    DependencyDescriptions {
        #[serde(flatten)]
        eval_target: FlakeEvalTarget,
        query: DependencyDescriptionQuery,
    },
    FetchInput {
        request: String,
        #[serde(default)]
        git_subprocess_environment: Vec<(String, String)>,
        allowed_fetch_uri_prefixes: Vec<String>,
    },
    BuildDone {
        #[serde(default)]
        error: Option<String>,
    },
    InputDone {
        #[serde(default)]
        response: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
    Shutdown,
}

#[derive(Debug, Clone, Archive, RkyvSerialize, RkyvDeserialize, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvalResponse {
    Ready,
    PlanOk {
        shards: Vec<DiscoveryShard>,
        errors: Vec<AttrError>,
    },
    ListOk {
        items: Vec<ResolvedItem>,
        #[serde(default)]
        deferred: Vec<DiscoveryShard>,
        warnings: Vec<String>,
        errors: Vec<AttrError>,
        stats: Option<StatsDelta>,
    },
    FingerprintOk {
        fingerprint: Option<String>,
    },
    LockNestedOk {
        flake_lock: String,
    },
    DependencyDescriptions(Vec<DerivationMetaReport>),
    FetchOk {
        response: String,
    },
    Stats {
        delta: StatsDelta,
    },
    NeedsBuild {
        derived_paths: Vec<String>,
        attribute_path: Vec<String>,
    },
    NeedsInput {
        request: String,
    },
    Err {
        message: String,
    },
}

#[derive(
    Debug, Clone, PartialEq, Eq, Archive, RkyvSerialize, RkyvDeserialize, Serialize, Deserialize,
)]
#[rkyv(derive(Debug))]
#[serde(untagged)]
pub enum License {
    Spdx { id: String },
    Name { name: String },
}

#[derive(Debug, Clone, Archive, RkyvSerialize, RkyvDeserialize, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
pub struct ResolvedItem {
    pub attr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drv_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub licenses: Vec<License>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<AttrCost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec: Option<ExecApp>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Archive, RkyvSerialize, RkyvDeserialize, Serialize, Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct ExecApp {
    pub block: String,
    pub program: String,
    pub program_drv: String,
    pub image_drv: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sops: Vec<ExecAppFile>,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Archive, RkyvSerialize, RkyvDeserialize, Serialize, Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct ExecAppFile {
    pub path: String,
    pub content: String,
}

#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    Archive,
    RkyvSerialize,
    RkyvDeserialize,
    Serialize,
    Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct DependencyDescriptionQuery {
    #[serde(default)]
    pub attribute_paths: Vec<String>,
    #[serde(default)]
    pub packages: Vec<NixpkgsPackageQuery>,
}

#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    Archive,
    RkyvSerialize,
    RkyvDeserialize,
    Serialize,
    Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct NixpkgsPackageQuery {
    pub system: String,
    pub names: Vec<String>,
}

#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    Archive,
    RkyvSerialize,
    RkyvDeserialize,
    Serialize,
    Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct DerivationMetaReport {
    pub drv_path: String,
    pub license_json: Option<String>,
    pub homepage: Option<String>,
    pub source_urls: Vec<String>,
    pub cpe: Option<String>,
    pub purls: Vec<String>,
    pub pname: Option<String>,
    pub src_path: Option<String>,
    pub nixpkgs_source_store_path: Option<String>,
}

pub fn encode_request(req: &EvalRequest) -> Result<AlignedVec, RkyvError> {
    rkyv::to_bytes::<RkyvError>(req)
}

pub fn encode_response(resp: &EvalResponse) -> Result<AlignedVec, RkyvError> {
    rkyv::to_bytes::<RkyvError>(resp)
}

pub fn decode_request(bytes: &[u8]) -> Result<EvalRequest, RkyvError> {
    rkyv::from_bytes::<EvalRequest, RkyvError>(bytes)
}

pub fn decode_response(bytes: &[u8]) -> Result<EvalResponse, RkyvError> {
    rkyv::from_bytes::<EvalResponse, RkyvError>(bytes)
}

pub fn write_frame<W: Write>(w: &mut W, payload: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(payload.len())
        .ok()
        .filter(|&l| l <= MAX_FRAME_BYTES)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("frame of {} bytes exceeds MAX_FRAME_BYTES", payload.len()),
            )
        })?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

pub fn read_frame<R: Read>(r: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }

    let len = u32::from_le_bytes(len_buf);
    if len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("frame length {len} exceeds MAX_FRAME_BYTES (corrupt stream?)"),
        ));
    }

    let mut payload = vec![0u8; len as usize];
    r.read_exact(&mut payload)?;
    Ok(Some(payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_request_without_fetch_url_field_decodes_restricted() {
        let line = r#"{"op":"plan","repository":"path:/r","wildcards":["*"]}"#;

        let EvalRequest::Plan { eval_target, .. } = serde_json::from_str(line).unwrap() else {
            panic!("a plan request");
        };

        assert_eq!(
            eval_target,
            FlakeEvalTarget {
                repository: "path:/r".into(),
                input_overrides: vec![],
                nix_evaluation_fetch_url_access: NixEvaluationFetchUrlAccess::default(),
            }
        );
    }

    #[test]
    fn locked_input_fetch_urls_filter_allowed_uris() {
        let locked = vec![
            "github:o/r/rev".to_owned(),
            "path:/run/x".to_owned(),
            "git+file:///srv/repo".to_owned(),
            "git+https://example.com/r".to_owned(),
        ];
        let access = NixEvaluationFetchUrlAccess::LockedInputsAndUrlPrefixes {
            allowed_uri_prefixes: vec!["github:".into(), "git+https:".into()],
            extra_allowed_uri_prefixes: vec!["https://example.com/".into()],
        };

        assert_eq!(
            access.nix_allowed_uris_from_locked_flake_input_fetch_urls_and_extra_prefixes(
                locked.clone()
            ),
            Some(vec![
                "github:o/r/rev".to_owned(),
                "git+https://example.com/r".to_owned(),
                "https://example.com/".to_owned(),
            ])
        );
        assert_eq!(
            NixEvaluationFetchUrlAccess::NoUrlLimit
                .nix_allowed_uris_from_locked_flake_input_fetch_urls_and_extra_prefixes(locked),
            None
        );
    }

    #[test]
    fn frames_roundtrip_and_eof_between_frames_is_clean() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"first").unwrap();
        write_frame(&mut buf, b"").unwrap();

        let mut r = std::io::Cursor::new(buf);
        assert_eq!(read_frame(&mut r).unwrap().as_deref(), Some(&b"first"[..]));
        assert_eq!(read_frame(&mut r).unwrap().as_deref(), Some(&b""[..]));
        assert!(read_frame(&mut r).unwrap().is_none(), "clean EOF is None");
    }

    #[test]
    fn truncated_frame_is_an_error_not_eof() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"payload").unwrap();
        buf.truncate(buf.len() - 2);

        let mut r = std::io::Cursor::new(buf);
        assert!(read_frame(&mut r).is_err(), "EOF inside a frame must error");
    }

    #[test]
    fn oversized_length_prefix_is_rejected() {
        let mut buf = (MAX_FRAME_BYTES + 1).to_le_bytes().to_vec();
        buf.extend_from_slice(&[0u8; 8]);
        let mut r = std::io::Cursor::new(buf);
        assert!(read_frame(&mut r).is_err());
    }

    #[test]
    fn a_fetch_request_and_its_frames_round_trip() {
        let req = EvalRequest::FetchInput {
            request: r#"{"builtin":"fetchTree","args":{"type":"github","owner":"o","repo":"r"}}"#
                .into(),
            git_subprocess_environment: vec![
                ("GIT_SSH_COMMAND".into(), "ssh -i key".into()),
                ("GIT_CONFIG_VALUE_0".into(), String::new()),
            ],
            allowed_fetch_uri_prefixes: vec!["github:".into()],
        };
        let back = decode_request(&encode_request(&req).unwrap()).unwrap();
        let EvalRequest::FetchInput {
            request,
            git_subprocess_environment,
            allowed_fetch_uri_prefixes,
        } = back
        else {
            panic!("not a fetch request: {back:?}");
        };
        assert!(request.contains("github"));
        assert_eq!(
            git_subprocess_environment,
            [
                ("GIT_SSH_COMMAND".to_owned(), "ssh -i key".to_owned()),
                ("GIT_CONFIG_VALUE_0".to_owned(), String::new()),
            ]
        );
        assert_eq!(allowed_fetch_uri_prefixes, ["github:".to_owned()]);

        let stats = EvalResponse::Stats {
            delta: StatsDelta {
                nr_thunks: 7,
                ..Default::default()
            },
        };
        let back = decode_response(&encode_response(&stats).unwrap()).unwrap();
        assert!(matches!(back, EvalResponse::Stats { delta } if delta.nr_thunks == 7));
    }

    #[test]
    fn needs_build_and_build_done_round_trip() {
        let paths = vec!["/nix/store/aaaa-src.drv^out".to_string()];
        let needs = EvalResponse::NeedsBuild {
            derived_paths: paths.clone(),
            attribute_path: vec!["packages".into(), "x86_64-linux".into()],
        };
        let back = decode_response(&encode_response(&needs).unwrap()).unwrap();
        assert!(
            matches!(back, EvalResponse::NeedsBuild { derived_paths, attribute_path }
                if derived_paths == paths && attribute_path == ["packages", "x86_64-linux"])
        );

        let done = EvalRequest::BuildDone {
            error: Some("build b1 failed".into()),
        };
        let back = decode_request(&encode_request(&done).unwrap()).unwrap();
        assert!(
            matches!(back, EvalRequest::BuildDone { error } if error.as_deref() == Some("build b1 failed"))
        );

        let json = serde_json::to_value(EvalRequest::BuildDone { error: None }).unwrap();
        assert_eq!(json["op"], "build_done");
        let json = serde_json::to_value(&needs).unwrap();
        assert_eq!(json["kind"], "needs_build");
    }

    #[test]
    fn needs_input_and_input_done_round_trip() {
        let request = r#"{"builtin":"fetchurl","args":{"url":"https://example.org/x"}}"#;
        let needs = EvalResponse::NeedsInput {
            request: request.into(),
        };
        let back = decode_response(&encode_response(&needs).unwrap()).unwrap();
        assert!(matches!(back, EvalResponse::NeedsInput { request: r } if r == request));

        let done = EvalRequest::InputDone {
            response: Some(r#"{"storePath":"/nix/store/aaaa-x"}"#.into()),
            error: None,
        };
        let back = decode_request(&encode_request(&done).unwrap()).unwrap();
        assert!(matches!(
            back,
            EvalRequest::InputDone { response: Some(r), error: None } if r.contains("aaaa-x")
        ));

        let json = serde_json::to_value(EvalRequest::InputDone {
            response: None,
            error: Some("404".into()),
        })
        .unwrap();
        assert_eq!(json["op"], "input_done");
        assert_eq!(serde_json::to_value(&needs).unwrap()["kind"], "needs_input");
    }

    #[test]
    fn decode_survives_misaligned_input() {
        let bytes = encode_request(&EvalRequest::Shutdown).unwrap();
        let mut shifted = vec![0u8; bytes.len() + 1];
        shifted[1..].copy_from_slice(&bytes);
        assert!(decode_request(&shifted[1..]).is_ok());
    }
}
