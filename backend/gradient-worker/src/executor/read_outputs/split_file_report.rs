/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_wire::PROTO_VERSIONS;
use gradient_wire::codec::Proto;
use gradient_wire::messages::chunk_by_encoded_size;
use gradient_wire::types::{LockOrLicenseFile, OutputFile, OutputFileReport};

enum ReportEntry {
    File(OutputFile),
    Text(LockOrLicenseFile),
    Skipped(String),
    LinkedStorePath(String),
}

impl ReportEntry {
    fn encoded_size(&self) -> usize {
        fn size(entry: &impl Proto) -> usize {
            entry
                .encoded_size(*PROTO_VERSIONS.end())
                .unwrap_or(usize::MAX)
        }
        match self {
            Self::File(file) => size(file),
            Self::Text(text) => size(text),
            Self::Skipped(path) | Self::LinkedStorePath(path) => size(path),
        }
    }
}

pub(super) fn split_report_by_byte_budget(
    report: OutputFileReport,
    budget: usize,
) -> Vec<OutputFileReport> {
    let OutputFileReport {
        store_path,
        nar_hash,
        files,
        texts,
        skipped,
        read_stopped_at_size_limit,
        linked_store_paths,
        complete_patterns,
        short_file_hashes,
        read_result,
    } = report;
    let entries: Vec<ReportEntry> = files
        .into_iter()
        .map(ReportEntry::File)
        .chain(texts.into_iter().map(ReportEntry::Text))
        .chain(skipped.into_iter().map(ReportEntry::Skipped))
        .chain(
            linked_store_paths
                .into_iter()
                .map(ReportEntry::LinkedStorePath),
        )
        .collect();
    let empty_piece = || OutputFileReport {
        store_path: store_path.clone(),
        nar_hash: nar_hash.clone(),
        ..OutputFileReport::default()
    };
    let mut pieces: Vec<OutputFileReport> =
        chunk_by_encoded_size(entries, budget, ReportEntry::encoded_size)
            .into_iter()
            .map(|entries| {
                let mut piece = empty_piece();
                for entry in entries {
                    match entry {
                        ReportEntry::File(file) => piece.files.push(file),
                        ReportEntry::Text(text) => piece.texts.push(text),
                        ReportEntry::Skipped(path) => piece.skipped.push(path),
                        ReportEntry::LinkedStorePath(path) => piece.linked_store_paths.push(path),
                    }
                }
                piece
            })
            .collect();
    let short_file_hashes = if short_file_hashes.len() <= budget {
        short_file_hashes
    } else {
        Vec::new()
    };
    let last = pieces
        .pop_if(|piece| {
            piece
                .encoded_size(*PROTO_VERSIONS.end())
                .is_ok_and(|size| size + short_file_hashes.len() <= budget)
        })
        .unwrap_or_else(empty_piece);
    pieces.push(OutputFileReport {
        read_stopped_at_size_limit,
        complete_patterns,
        short_file_hashes,
        read_result,
        ..last
    });
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::constants::{BUILT_IN_PATTERNS_MARKER, MAX_REPORTED_FILE_SIZE};
    use gradient_wire::messages::MAX_PROTO_BATCH_BYTES;
    use gradient_wire::session::frame::MAX_PROTO_MESSAGE_SIZE;
    use gradient_wire::types::{StepResult, StorePathReadResult};

    fn message_size(piece: OutputFileReport) -> usize {
        StepResult::OutputFiles(vec![piece])
            .encoded_size(*PROTO_VERSIONS.end())
            .unwrap()
    }

    fn text(path: &str, size: usize) -> LockOrLicenseFile {
        LockOrLicenseFile {
            path: path.to_owned(),
            text: vec![b'a'; size],
        }
    }

    #[test]
    fn reports_are_split_below_the_batch_limit_with_the_markers_on_the_last_piece() {
        let report = OutputFileReport {
            store_path: "/nix/store/a".to_owned(),
            nar_hash: "sha256:a".to_owned(),
            files: (0..100)
                .map(|index| OutputFile {
                    path: format!("bin/program-{index}"),
                    ..OutputFile::default()
                })
                .collect(),
            texts: (0..20)
                .map(|index| text(&format!("{index}.lock"), 1000))
                .collect(),
            skipped: (0..100).map(|index| format!("LICENSE-{index}")).collect(),
            read_stopped_at_size_limit: true,
            linked_store_paths: vec!["/nix/store/b".to_owned()],
            complete_patterns: vec![BUILT_IN_PATTERNS_MARKER.to_owned()],
            short_file_hashes: vec![1; 80],
            read_result: Some(StorePathReadResult {
                has_regular_files: true,
                may_contain_windows_program: true,
                has_unopened_package_files: true,
                ecosystems: Some(vec!["npm".to_owned()]),
                extra_source_ecosystems: Some(vec!["npm".to_owned()]),
            }),
        };

        let pieces = split_report_by_byte_budget(report.clone(), 4096);

        assert!(pieces.len() > 3);
        assert!(
            pieces
                .iter()
                .all(|piece| message_size(piece.clone()) <= 4096 + 128)
        );
        let (last, earlier) = pieces.split_last().unwrap();
        assert!(earlier.iter().all(|piece| {
            piece.complete_patterns.is_empty()
                && !piece.read_stopped_at_size_limit
                && piece.short_file_hashes.is_empty()
                && piece.read_result.is_none()
        }));
        assert_eq!(last.complete_patterns, report.complete_patterns);
        assert!(last.read_stopped_at_size_limit);
        assert_eq!(last.read_result, report.read_result);

        let mut joined = OutputFileReport::default();
        for piece in pieces {
            assert_eq!(piece.store_path, report.store_path);
            assert_eq!(piece.nar_hash, report.nar_hash);
            joined.files.extend(piece.files);
            joined.texts.extend(piece.texts);
            joined.skipped.extend(piece.skipped);
            joined.linked_store_paths.extend(piece.linked_store_paths);
            joined.short_file_hashes.extend(piece.short_file_hashes);
        }
        assert_eq!(
            joined,
            OutputFileReport {
                store_path: String::new(),
                nar_hash: String::new(),
                read_stopped_at_size_limit: false,
                complete_patterns: Vec::new(),
                read_result: None,
                ..report
            }
        );
    }

    #[test]
    fn a_small_report_is_one_message() {
        let report = OutputFileReport {
            texts: vec![text("a.lock", 10)],
            complete_patterns: vec![BUILT_IN_PATTERNS_MARKER.to_owned()],
            short_file_hashes: vec![1; 8],
            ..OutputFileReport::default()
        };

        assert_eq!(
            split_report_by_byte_budget(report.clone(), MAX_PROTO_BATCH_BYTES),
            [report]
        );
    }

    #[test]
    fn a_file_of_7_mib_fits_into_one_message() {
        let largest = usize::try_from(MAX_REPORTED_FILE_SIZE).unwrap();
        let report = OutputFileReport {
            texts: vec![text("a.lock", largest), text("b.lock", largest)],
            ..OutputFileReport::default()
        };

        let pieces = split_report_by_byte_budget(report, MAX_PROTO_BATCH_BYTES);

        assert_eq!(pieces.len(), 3, "the markers get their own message");
        for piece in pieces {
            assert!(piece.texts.len() <= 1);
            assert!(message_size(piece) + 1024 < MAX_PROTO_MESSAGE_SIZE);
        }
    }
}
