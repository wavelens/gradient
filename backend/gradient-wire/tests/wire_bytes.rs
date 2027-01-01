/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_wire::PROTO_VERSIONS;
use gradient_wire::codec::agreement::version_frame;
use gradient_wire::codec::{EncodeError, Proto, from_bytes, to_bytes};
use gradient_wire::messages::ClientMessage;
use gradient_wire::types::{
    BuildJob, BuildRequirement, BuildSpec, BuildSpecKind, CachedPath, ComputeJob, ComputeStep,
    DependencyDescriptionQuery, DerivationMetaReport, EvalCachePullOutcome, ExecJob, FlakeJob,
    FlakeStep, GrantTarget, HashAlgorithm, Job, JobUpdateKind, LockOrLicenseFile,
    NixpkgsPackageQuery, OutputFile, OutputFileReport, PresignedMultipart, QueryMode, SegmentFetch,
    SegmentSource, StepResult, StorePathReadResult,
};

#[derive(Proto)]
struct PresignedMultipartBeforeRedactedPartUrls {
    upload_id: String,
    part_size: u64,
    part_urls: Vec<String>,
}

#[derive(Proto)]
enum GrantTargetBeforeWireFormatChange {
    Skip,
    Passthrough { resume_offset: u64 },
    Put { url: String },
    Multipart(PresignedMultipartBeforeRedactedPartUrls),
}

#[derive(Proto)]
enum TestOnlySegmentSourceBeforeChange {
    Presigned { url: String },
    Inline { size_bytes: u64 },
}

#[derive(Proto)]
struct PreviousSegmentFetchWithStringUrl {
    key: String,
    source: TestOnlySegmentSourceBeforeChange,
}

#[derive(Proto)]
enum EvalCachePullOutcomeBeforeChange {
    Miss,
    #[proto(removed(38))]
    Presigned {
        url: String,
    },
    #[proto(removed(38))]
    Inline {
        total_bytes: u64,
        stream_token: String,
    },
    Segments {
        keys: Vec<String>,
        fetch: Vec<PreviousSegmentFetchWithStringUrl>,
        stream_token: Option<String>,
    },
}

#[derive(Proto)]
struct PreviousCachedPath {
    path: String,
    cached: bool,
    file_size: Option<u64>,
    nar_size: Option<u64>,
    url: Option<String>,
    nar_hash: Option<String>,
    file_hash: Option<String>,
    references: Option<Vec<String>>,
    signatures: Option<Vec<String>>,
    deriver: Option<String>,
    ca: Option<String>,
}

#[derive(Proto)]
struct ComputeJobWithOwnedSteps {
    build: BuildSpec,
    requirement: BuildRequirement,
    steps: Vec<ComputeStep>,
}

#[derive(Proto)]
#[allow(
    clippy::large_enum_variant,
    reason = "This test-only type copies the layout of the previous Job, where only the build variant was stored inline."
)]
enum JobWithBoxedComputeJob {
    Flake(Box<FlakeJob>),
    Build(BuildJob),
    #[proto(43)]
    Exec(Box<ExecJob>),
    #[proto(78)]
    Compute(Box<ComputeJobWithOwnedSteps>),
}

fn assert_same_bytes_and_readable_by_new_type<
    Before: Proto,
    After: Proto + PartialEq + std::fmt::Debug,
>(
    before: &Before,
    after: &After,
) {
    for version in std::iter::once(37).chain(PROTO_VERSIONS) {
        let old = to_bytes(before, version);
        assert_eq!(old, to_bytes(after, version), "protocol {version}");
        if let Ok(old) = old {
            assert_eq!(
                from_bytes::<After>(old, version).as_ref(),
                Ok(after),
                "protocol {version}"
            );
        }
    }
}

#[test]
fn url_with_secret_query_wire_messages_encode_same_bytes_at_every_supported_protocol_version() {
    let url = "https://s3.example.com/bucket/key?X-Amz-Credential=AKIA&X-Amz-Signature=abc";
    let part_urls = || vec![url.to_owned(), format!("{url}&partNumber=2")];

    assert_same_bytes_and_readable_by_new_type(
        &GrantTargetBeforeWireFormatChange::Put {
            url: url.to_owned(),
        },
        &GrantTarget::Put { url: url.into() },
    );
    assert_same_bytes_and_readable_by_new_type(
        &GrantTargetBeforeWireFormatChange::Multipart(PresignedMultipartBeforeRedactedPartUrls {
            upload_id: "up-1".to_owned(),
            part_size: 64 << 20,
            part_urls: part_urls(),
        }),
        &GrantTarget::Multipart(PresignedMultipart {
            upload_id: "up-1".to_owned(),
            part_size: 64 << 20,
            part_urls: part_urls().into_iter().map(Into::into).collect(),
        }),
    );
    assert_same_bytes_and_readable_by_new_type(
        &EvalCachePullOutcomeBeforeChange::Presigned {
            url: url.to_owned(),
        },
        &EvalCachePullOutcome::Presigned { url: url.into() },
    );
    assert_same_bytes_and_readable_by_new_type(
        &EvalCachePullOutcomeBeforeChange::Segments {
            keys: vec!["k".to_owned()],
            fetch: vec![
                PreviousSegmentFetchWithStringUrl {
                    key: "k".to_owned(),
                    source: TestOnlySegmentSourceBeforeChange::Presigned {
                        url: url.to_owned(),
                    },
                },
                PreviousSegmentFetchWithStringUrl {
                    key: "i".to_owned(),
                    source: TestOnlySegmentSourceBeforeChange::Inline { size_bytes: 7 },
                },
            ],
            stream_token: Some("t".to_owned()),
        },
        &EvalCachePullOutcome::Segments {
            keys: vec!["k".to_owned()],
            fetch: vec![
                SegmentFetch {
                    key: "k".to_owned(),
                    source: SegmentSource::Presigned { url: url.into() },
                },
                SegmentFetch {
                    key: "i".to_owned(),
                    source: SegmentSource::Inline { size_bytes: 7 },
                },
            ],
            stream_token: Some("t".to_owned()),
        },
    );
    assert_same_bytes_and_readable_by_new_type(
        &PreviousCachedPath {
            path: "/nix/store/aaaa-pkg".to_owned(),
            cached: true,
            file_size: Some(1),
            nar_size: Some(2),
            url: Some(url.to_owned()),
            nar_hash: Some("sha256:h".to_owned()),
            file_hash: None,
            references: Some(vec!["/nix/store/bbbb-dep".to_owned()]),
            signatures: None,
            deriver: None,
            ca: None,
        },
        &CachedPath {
            path: "/nix/store/aaaa-pkg".to_owned(),
            cached: true,
            file_size: Some(1),
            nar_size: Some(2),
            url: Some(url.into()),
            nar_hash: Some("sha256:h".to_owned()),
            file_hash: None,
            references: Some(vec!["/nix/store/bbbb-dep".to_owned()]),
            signatures: None,
            deriver: None,
            ca: None,
        },
    );
}

#[test]
fn compute_jobs_encode_the_same_bytes_as_boxed_jobs_with_owned_steps() {
    let build = || BuildSpec {
        build_id: "b".to_owned(),
        kind: BuildSpecKind::Download,
        ..BuildSpec::default()
    };
    let hash_steps = || {
        vec![
            ComputeStep::HashNarOutputs(HashAlgorithm::ALL.to_vec()),
            ComputeStep::HashOutputFiles(vec![HashAlgorithm::Sha1]),
        ]
    };

    assert_same_bytes_and_readable_by_new_type(
        &JobWithBoxedComputeJob::Compute(Box::new(ComputeJobWithOwnedSteps {
            build: build(),
            requirement: BuildRequirement::default(),
            steps: ComputeStep::BUILD_JOB.to_vec(),
        })),
        &Job::Compute(ComputeJob::from(BuildJob {
            build: build(),
            requirement: BuildRequirement::default(),
        })),
    );
    assert_same_bytes_and_readable_by_new_type(
        &JobWithBoxedComputeJob::Compute(Box::new(ComputeJobWithOwnedSteps {
            build: build(),
            requirement: BuildRequirement::default(),
            steps: hash_steps(),
        })),
        &Job::Compute(ComputeJob {
            build: build(),
            requirement: BuildRequirement::default(),
            steps: hash_steps().into(),
        }),
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn assert_pinned<T: Proto + PartialEq + std::fmt::Debug>(value: T, version: u16, expected: &str) {
    let bytes = to_bytes(&value, version).expect("encodes");
    assert_eq!(hex(&bytes), expected, "protocol {version}");
    assert_eq!(from_bytes::<T>(bytes, version), Ok(value));
}

fn assert_pinned_since_80<T: Proto + PartialEq + std::fmt::Debug>(value: T, expected: &str) {
    assert!(
        matches!(
            to_bytes(&value, 79),
            Err(EncodeError::NewerThanPeer { since: 80, .. })
        ),
        "{value:?} is refused for a peer of version 79"
    );
    assert_pinned(value, 80, expected);
}

#[test]
fn the_reports_of_an_early_build_keep_their_bytes() {
    use gradient_wire::types::{BuildMetrics, BuildOutput, JobUpdateKind, WorkerBuildInput};

    assert_pinned_since_80(JobUpdateKind::EarlyBuildFailed, "12");
    let output = BuildOutput {
        name: "o".into(),
        store_path: "p".into(),
        hash: "h".into(),
        nar_size: Some(1),
        nar_hash: None,
        products: Vec::new(),
    };
    let report = JobUpdateKind::EarlyBuildOutput {
        outputs: vec![output],
        metrics: None::<BuildMetrics>,
        inputs: vec![WorkerBuildInput {
            store_path: "i".into(),
            nar_hash: "n".into(),
        }],
    };
    assert_pinned_since_80(report, "1301016f017001680102000000010169016e");
}

#[test]
fn the_dependency_description_step_keeps_its_bytes() {
    assert_pinned_since_80(
        FlakeStep::EvaluateDependencyDescriptions(DependencyDescriptionQuery {
            attribute_paths: vec!["a".into()],
            packages: vec![NixpkgsPackageQuery {
                system: "s".into(),
                names: vec!["n".into()],
            }],
        }),
        "0301016101017301016e",
    );
}

#[test]
fn the_dependency_description_report_keeps_its_bytes() {
    assert_pinned_since_80(
        JobUpdateKind::SbomEvalReport(vec![DerivationMetaReport {
            drv_path: "d".into(),
            license_json: Some("l".into()),
            homepage: None,
            source_urls: vec!["u".into()],
            cpe: Some("c".into()),
            purls: vec!["p".into()],
            pname: Some("n".into()),
            src_path: Some("s".into()),
            nixpkgs_source_store_path: Some("x".into()),
        }]),
        "1101016401016c0001017501016301017001016e010173010178",
    );
}

#[test]
fn the_output_file_step_keeps_its_bytes() {
    assert_pinned_since_80(
        ComputeStep::ReadOutputFiles(vec!["*.lock".into()]),
        "0501062a2e6c6f636b",
    );
}

#[test]
fn the_output_file_report_keeps_its_bytes() {
    assert_pinned_since_80(
        StepResult::OutputFiles(vec![OutputFileReport {
            store_path: "s".into(),
            nar_hash: "h".into(),
            files: vec![OutputFile {
                path: "f".into(),
                size: 300,
                executable: true,
                archive: false,
                structured: true,
                static_library: false,
                static_binary: true,
                compiled_program: true,
                windows_program: false,
                python_packaged: true,
                compiler: Some("g".into()),
                interpreter: None,
            }],
            texts: vec![LockOrLicenseFile {
                path: "l".into(),
                text: vec![1, 255],
            }],
            skipped: vec!["k".into()],
            read_stopped_at_size_limit: true,
            linked_store_paths: vec!["s".into()],
            complete_patterns: vec!["*".into()],
            short_file_hashes: vec![0, 1],
            read_result: Some(StorePathReadResult {
                has_regular_files: true,
                may_contain_windows_program: false,
                has_unopened_package_files: true,
                ecosystems: Some(vec!["e".into()]),
                extra_source_ecosystems: Some(vec!["x".into()]),
            }),
        }]),
        "010101730168010166ac0201000100010100010101670001016c0201ff01016b0101017301012a020001010100010101016501010178",
    );
}

#[test]
fn a_cache_query_keeps_its_baseline_bytes() {
    assert_pinned(
        ClientMessage::CacheQuery {
            job_id: "j".into(),
            query_id: "q".into(),
            paths: vec!["/a".into(), "/b".into()],
            mode: QueryMode::Pull,
            nar_sizes: vec![None, Some(300)],
            external: true,
        },
        65,
        "13016a017102022f61022f6201020001ac0201",
    );
}

#[test]
fn worker_metrics_keep_their_baseline_bytes() {
    assert_pinned(
        ClientMessage::WorkerMetrics {
            cpu_usage_pct: 1.5,
            ram_free_mb: 128,
            disk_speed_mbps: Some(-2.0),
            upload_speed_mbps: None,
            download_speed_mbps: None,
            build_peak_ram_mb: None,
            lifetime_left_secs: None,
            exec: None,
            running_build_cpu_ram_samples: None,
            disk_space: None,
        },
        65,
        "050000c03f800101000000c00000000000",
    );
}

#[test]
fn the_version_frame_keeps_its_bytes() {
    assert_eq!(hex(&version_frame(&(27..=27))), "475241441b001b00");
}
