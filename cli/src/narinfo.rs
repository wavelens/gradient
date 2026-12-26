/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use connector::api::NarinfoPart;
use connector::api::nix_cache::{deserialize_deriver, space_separated_list};
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Narinfo {
    pub store_path: String,
    pub compression: Option<String>,
    pub file_hash: String,
    pub file_size: i64,
    pub nar_hash: String,
    pub nar_size: i64,
    #[serde(default, with = "space_separated_list")]
    pub references: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_deriver")]
    pub deriver: Option<String>,
    #[serde(rename = "CA")]
    pub ca: Option<String>,
}

impl From<Narinfo> for NarinfoPart {
    fn from(ni: Narinfo) -> Self {
        Self {
            store_path: ni.store_path,
            file_hash: ni.file_hash,
            file_size: ni.file_size,
            nar_size: ni.nar_size,
            nar_hash: ni.nar_hash,
            references: ni.references,
            deriver: ni.deriver,
            ca: ni.ca,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use connector::api::nix_cache::from_str_lenient;

    const SAMPLE: &str = "StorePath: /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello-2.12\n\
URL: nar/abc.nar.xz\n\
Compression: xz\n\
FileHash: sha256:1f\n\
FileSize: 42\n\
NarHash: sha256:2e\n\
NarSize: 99\n\
References: bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-libc cccccccccccccccccccccccccccccccc-zlib\n\
Deriver: dddddddddddddddddddddddddddddddd-hello-2.12.drv\n";

    #[test]
    fn parses_full_narinfo() {
        let ni = from_str_lenient::<Narinfo>(SAMPLE).expect("parse");
        assert_eq!(
            ni.store_path,
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello-2.12"
        );
        assert_eq!(ni.compression.as_deref(), Some("xz"));
        assert_eq!(ni.file_size, 42);
        assert_eq!(ni.nar_size, 99);
        assert_eq!(ni.references.len(), 2);
        assert_eq!(
            ni.deriver.as_deref(),
            Some("dddddddddddddddddddddddddddddddd-hello-2.12.drv")
        );
    }

    #[test]
    fn preserves_content_addresses_and_accepts_absence() {
        assert_eq!(from_str_lenient::<Narinfo>(SAMPLE).unwrap().ca, None);
        assert_eq!(
            from_str_lenient::<Narinfo>(&format!("{SAMPLE}CA: \n"))
                .unwrap()
                .ca,
            None
        );
        for prefix in ["text:sha256:", "fixed:sha256:", "fixed:r:sha256:"] {
            let ca = format!("{prefix}1v325hxans78yb91f0iihz667gscdvszlgjkbddkrlncsa2m7m7d");
            let parsed = from_str_lenient::<Narinfo>(&format!("{SAMPLE}CA: {ca}\n")).unwrap();
            assert_eq!(parsed.ca.as_deref(), Some(ca.as_str()));
        }
    }

    #[test]
    fn signatures_and_windows_line_ends_are_accepted() {
        let signed = format!("{SAMPLE}Sig: a-1:one\nSig: b-1:two\n");
        for text in [signed.replace('\n', "\r\n"), signed + "\n"] {
            assert_eq!(
                from_str_lenient::<Narinfo>(&text).unwrap(),
                from_str_lenient::<Narinfo>(SAMPLE).unwrap()
            );
        }
    }

    #[test]
    fn missing_required_field_errors() {
        assert!(from_str_lenient::<Narinfo>("URL: x\n").is_err());
    }

    #[test]
    fn empty_references_ok() {
        let txt = "StorePath: /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x\nFileHash: sha256:a\nFileSize: 1\nNarHash: sha256:b\nNarSize: 1\nReferences: \n";
        let ni = from_str_lenient::<Narinfo>(txt).unwrap();
        assert!(ni.references.is_empty());
    }
}
