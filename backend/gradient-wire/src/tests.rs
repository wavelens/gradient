/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#[test]
fn held_shards_reach_only_a_server_of_version_55() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ClientMessage;

    let request = |held: Vec<String>| ClientMessage::EvalShardRequest {
        job_id: "eval:e:1".into(),
        have_source: true,
        finished: None,
        held,
    };
    let sent = request(vec!["s1".into()]);
    let since = 55;

    let bytes = to_bytes(&sent, since).unwrap();
    assert_eq!(from_bytes::<ClientMessage>(bytes, since).unwrap(), sent);
    let bytes = to_bytes(&sent, since - 1).unwrap();
    assert_eq!(
        from_bytes::<ClientMessage>(bytes, since - 1).unwrap(),
        request(Vec::new())
    );
}

#[test]
fn flake_input_sources_reach_only_a_server_of_version_56() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{ClientMessage, FlakeInputSourceWire, JobUpdateKind};

    let sent = ClientMessage::JobUpdate {
        job_id: "eval:e".into(),
        assignment_id: "a".into(),
        update: JobUpdateKind::InputSources {
            sources: vec![FlakeInputSourceWire {
                name: "nixpkgs".into(),
                repository_url: "https://github.com/dennis/nixpkgs".into(),
                branch: Some("nixos-unstable".into()),
            }],
        },
        update_number: 0,
    };
    let since = 56;

    let bytes = to_bytes(&sent, since).unwrap();
    assert_eq!(from_bytes::<ClientMessage>(bytes, since).unwrap(), sent);
    assert!(to_bytes(&sent, since - 1).is_err());
}

#[test]
fn split_evaluation_messages_encode_and_decode_at_oldest_supported_protocol_version() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{ClientMessage, PROTO_VERSIONS, ServerMessage};

    let oldest = *PROTO_VERSIONS.start();
    use crate::types::{EvalShard, EvalShardOutcome, EvalShardSpec, FinishedShard};

    let spec = EvalShardSpec {
        pattern: "legacyPackages.x86_64-linux.*".into(),
        set: vec!["legacyPackages".into(), "x86_64-linux".into()],
        children: Some(vec!["hello".into()]),
    };
    let client = [
        ClientMessage::EvalSourceReady {
            job_id: "eval:e".into(),
            store_path: "/nix/store/pii7dzyyd5a34p3f3isxhzja58rg67cs-source".into(),
            fingerprint: "fp".into(),
        },
        ClientMessage::EvalShardsPlanned {
            job_id: "eval:e".into(),
            shards: vec![spec.clone()],
        },
        ClientMessage::EvalShardRequest {
            job_id: "eval:e:1".into(),
            have_source: true,
            finished: Some(FinishedShard {
                id: "s".into(),
                deferred: vec![spec],
            }),
            held: Vec::new(),
        },
    ];
    for message in client {
        let bytes = to_bytes(&message, oldest).unwrap();
        assert_eq!(from_bytes::<ClientMessage>(bytes, oldest).unwrap(), message);
    }

    let outcomes = [
        EvalShardOutcome::Wait {
            retry_after_ms: 1000,
        },
        EvalShardOutcome::Source {
            store_path: "/nix/store/pii7dzyyd5a34p3f3isxhzja58rg67cs-source".into(),
            fingerprint: "fp".into(),
        },
        EvalShardOutcome::Plan,
        EvalShardOutcome::Shard(EvalShard {
            id: "s".into(),
            pattern: "packages.*".into(),
            children: None,
            drv_paths: vec!["/nix/store/iy9qs7zh0l1nb82q5sjcz0v06y11fmv4-hello.drv".into()],
        }),
        EvalShardOutcome::Finished,
    ];
    for outcome in outcomes {
        let reply = ServerMessage::EvalShardReply {
            job_id: "eval:e".into(),
            outcome,
        };
        let bytes = to_bytes(&reply, oldest).unwrap();
        assert_eq!(from_bytes::<ServerMessage>(bytes, oldest).unwrap(), reply);
    }
}

#[test]
fn running_jobs_round_trips_and_is_refused_to_an_older_peer() {
    use crate::codec::{EncodeError, from_bytes, to_bytes};
    use crate::messages::{ClientMessage, JobKind, RunningAssignment};

    let since = 42;
    let msg = ClientMessage::RunningJobs {
        assignments: vec![RunningAssignment {
            assignment_id: "a1".into(),
            kind: JobKind::Build,
        }],
    };
    let bytes = to_bytes(&msg, since).unwrap();
    assert_eq!(from_bytes::<ClientMessage>(bytes, since).unwrap(), msg);
    assert!(matches!(
        to_bytes(&msg, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
}

#[test]
fn worker_metrics_from_an_older_peer_carry_no_lifetime() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ClientMessage;

    let metrics = |lifetime_left_secs| ClientMessage::WorkerMetrics {
        cpu_usage_pct: 1.0,
        ram_free_mb: 2,
        disk_speed_mbps: None,
        upload_speed_mbps: None,
        download_speed_mbps: None,
        build_peak_ram_mb: None,
        lifetime_left_secs,
        exec: None,
        running_build_cpu_ram_samples: None,
        disk_space: None,
    };
    let old = 41;
    let decoded =
        from_bytes::<ClientMessage>(to_bytes(&metrics(Some(60)), old).unwrap(), old).unwrap();
    assert_eq!(decoded, metrics(None));
}

#[test]
fn worker_capabilities_from_the_previous_version_carry_no_exec_inventory() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{ClientMessage, PROTO_VERSIONS};
    use crate::types::{DeviceClass, ExecInventory};

    let caps = ClientMessage::WorkerCapabilities {
        architectures: vec!["x86_64-linux".into()],
        system_features: vec![],
        max_concurrent_builds: 1,
        cpu_count: 1,
        ram_total_mb: 1,
        cpu_core_score: 1,
        zone: None,
        endpoint: None,
        build_cores: None,
        exec: Some(Box::new(ExecInventory {
            labels: vec!["w1".into()],
            devices: vec![DeviceClass {
                name: "gpu:h100".into(),
                total: 8,
                free: 6,
            }],
            ..Default::default()
        })),
    };
    let newest = *PROTO_VERSIONS.end();
    assert_eq!(
        from_bytes::<ClientMessage>(to_bytes(&caps, newest).unwrap(), newest).unwrap(),
        caps
    );
    let older = from_bytes::<ClientMessage>(to_bytes(&caps, 42).unwrap(), 42).unwrap();
    assert!(matches!(
        older,
        ClientMessage::WorkerCapabilities { exec: None, .. }
    ));
}

#[test]
fn an_exec_job_and_a_phase_round_trip() {
    use std::collections::BTreeMap;

    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{ClientMessage, PROTO_VERSIONS};
    use crate::types::{DeviceRequest, ExecJob, ExecRequirement, Job, JobContext};

    let newest = *PROTO_VERSIONS.end();
    let job = Job::Exec(Box::new(ExecJob {
        program: "/nix/store/aaaa-check".into(),
        args: vec!["--x".into()],
        env: BTreeMap::from([("WANDB_PROJECT".into(), "llm".into())]),
        image: None,
        requirement: ExecRequirement {
            devices: vec![DeviceRequest {
                name: "gpu:h100".into(),
                count: 8,
            }],
            ..Default::default()
        },
        context: JobContext::default(),
        secrets: vec![],
        keep_running: false,
        timeout_secs: Some(1),
        max_silent_secs: None,
        attempt: 1,
        keep_vm_running: true,
        wait_for_terminal: true,
    }));
    assert_eq!(
        from_bytes::<Job>(to_bytes(&job, newest).unwrap(), newest).unwrap(),
        job
    );
    let phase = ClientMessage::JobPhase {
        job_id: "exec:x".into(),
        name: "epoch-3".into(),
        payload: vec![1, 2],
        finish_on_abort: false,
    };
    assert_eq!(phase.job_id(), Some("exec:x"));
    assert_eq!(phase.variant_name(), "JobPhase");
}

#[test]
fn init_ack_with_allowed_private_destinations_roundtrip_at_newest_version() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{GradientCapabilities, PROTO_VERSIONS, ServerMessage};

    let newest = *PROTO_VERSIONS.end();
    let msg = ServerMessage::InitAck {
        capabilities: GradientCapabilities::default(),
        authorized_peers: vec!["peer-1".to_owned()],
        failed_peers: Vec::new(),
        user_url_destination_allowlist: vec!["10.0.0.0/8".to_owned(), "git.internal".to_owned()],
    };
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&msg, newest).unwrap(), newest).unwrap(),
        msg
    );
}

#[test]
fn pre_warm_vms_round_trips_and_names_no_job() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{PROTO_VERSIONS, ServerMessage};

    let newest = *PROTO_VERSIONS.end();
    let msg = ServerMessage::PreWarmVms {
        count: 3,
        sizes: Vec::new(),
    };
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&msg, newest).unwrap(), newest).unwrap(),
        msg
    );
    assert_eq!((msg.job_id(), msg.variant_name()), (None, "PreWarmVms"));
}

#[test]
fn a_worker_before_version_54_hears_only_the_pre_warm_total() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ServerMessage;
    use crate::types::{GuestSize, WarmGuests};

    let sizes = vec![WarmGuests {
        size: GuestSize {
            cpus: 8,
            memory_mb: 16_384,
            disk_mb: 0,
        },
        count: 2,
    }];
    let msg = ServerMessage::PreWarmVms {
        count: 3,
        sizes: sizes.clone(),
    };
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&msg, 54).unwrap(), 54).unwrap(),
        msg
    );
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&msg, 53).unwrap(), 53).unwrap(),
        ServerMessage::PreWarmVms {
            count: 3,
            sizes: Vec::new()
        }
    );
}

#[test]
fn guest_channel_messages_round_trip_and_stay_off_older_sessions() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{ClientMessage, GuestChannelKind, ServerMessage};

    let since = 44;
    let open = ServerMessage::OpenGuestChannel {
        job_id: "exec:x".into(),
        channel_id: 7,
        kind: GuestChannelKind::Forward { port: 6006 },
        max_unread_output_bytes: None,
    };
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&open, since).unwrap(), since).unwrap(),
        open
    );
    assert!(to_bytes(&open, since - 1).is_err());
    assert_eq!(open.job_id(), Some("exec:x"));
    let closed = ClientMessage::CloseGuestChannel {
        channel_id: 7,
        exit_code: Some(0),
        message: None,
    };
    assert_eq!(
        from_bytes::<ClientMessage>(to_bytes(&closed, since).unwrap(), since).unwrap(),
        closed
    );
}

#[test]
fn a_job_secret_credential_round_trips() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{CredentialKind, PROTO_VERSIONS, ServerMessage};

    let newest = *PROTO_VERSIONS.end();
    let msg = ServerMessage::Credential {
        kind: CredentialKind::JobSecret {
            job_id: "exec:1".into(),
            name: "wandb-token".into(),
        },
        data: b"v".to_vec().into(),
    };
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&msg, newest).unwrap(), newest).unwrap(),
        msg
    );
}

#[test]
fn terminal_bytes_are_never_logged() {
    use crate::messages::{ClientMessage, ServerMessage};

    assert!(
        ServerMessage::GuestChannelData {
            channel_id: 1,
            data: b"hunter2".to_vec()
        }
        .carries_secret()
    );
    assert!(
        ClientMessage::GuestChannelData {
            channel_id: 1,
            data: b"hunter2".to_vec()
        }
        .carries_secret()
    );
}

#[test]
fn an_exec_output_upload_and_the_job_names_cross_the_wire() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{ClientMessage, JobContext, PROTO_VERSIONS};
    use crate::types::UploadObject;

    let newest = *PROTO_VERSIONS.end();
    let request = ClientMessage::UploadRequest {
        job_id: "exec:x".into(),
        assignment_id: "d-1".into(),
        built_before_input_confirmation: true,
        request_id: 1,
        object: UploadObject::ExecOutput {
            job: "x".into(),
            path: "model/weights.bin".into(),
        },
        size: 3,
    };
    assert_eq!(
        from_bytes::<ClientMessage>(to_bytes(&request, newest).unwrap(), newest).unwrap(),
        request
    );
    let context = JobContext {
        parent_job: Some("p".into()),
        project_name: "infra".into(),
        task_name: "master".into(),
        ..Default::default()
    };
    assert_eq!(
        from_bytes::<JobContext>(to_bytes(&context, newest).unwrap(), newest).unwrap(),
        context
    );
    let older: JobContext = from_bytes(to_bytes(&context, 46).unwrap(), 46).unwrap();
    assert_eq!((older.parent_job, older.project_name.as_str()), (None, ""));
}

#[test]
fn a_context_from_before_version_70_names_no_source_repository_commit() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{JobContext, RepositoryCommit};

    let context = JobContext {
        repository: "/nix/store/aaaa-source".into(),
        source_repository_commit: Some(RepositoryCommit {
            url: "https://example.com/repo".into(),
            commit: "a".repeat(40),
        }),
        ..Default::default()
    };
    assert_eq!(
        from_bytes::<JobContext>(to_bytes(&context, 70).unwrap(), 70).unwrap(),
        context
    );
    let older: JobContext = from_bytes(to_bytes(&context, 69).unwrap(), 69).unwrap();
    assert_eq!(older.source_repository_commit, None);
}

#[test]
fn a_flake_job_carries_its_flake_directory() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::{FlakeJob, FlakeSource, FlakeStep};

    let job = FlakeJob {
        steps: vec![FlakeStep::FetchFlake],
        source: FlakeSource::Repository {
            url: "https://h/o/r".into(),
            commit: "0".repeat(40),
            fetch_submodules: false,
        },
        wildcards: vec!["*".into()],
        timeout_secs: None,
        input_overrides: vec![],
        input_update: None,
        flake_dir: Some("nix".into()),
        run_overrides: None,
        nix_evaluation_fetch_url_access: Default::default(),
        nix_channels: None,
        hide_other_evaluations: false,
        project_id: None,
    };
    assert_eq!(
        from_bytes::<FlakeJob>(to_bytes(&job, 48).unwrap(), 48).unwrap(),
        job
    );
    let older: FlakeJob = from_bytes(to_bytes(&job, 47).unwrap(), 47).unwrap();
    assert_eq!(older.flake_dir, None);
}

#[test]
fn flake_job_fetch_url_access_round_trips_and_v60_restricted_default() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::{FlakeJob, FlakeSource, FlakeStep, NixEvaluationFetchUrlAccess};

    let job = FlakeJob {
        steps: vec![FlakeStep::EvaluateFlake],
        source: FlakeSource::Repository {
            url: "https://h/o/r".into(),
            commit: "0".repeat(40),
            fetch_submodules: false,
        },
        wildcards: vec!["*".into()],
        timeout_secs: None,
        input_overrides: vec![],
        input_update: None,
        flake_dir: None,
        run_overrides: None,
        nix_evaluation_fetch_url_access: NixEvaluationFetchUrlAccess::UnrestrictedEvaluation,
        nix_channels: None,
        hide_other_evaluations: false,
        project_id: None,
    };
    assert_eq!(
        from_bytes::<FlakeJob>(to_bytes(&job, 61).unwrap(), 61).unwrap(),
        job
    );
    let older: FlakeJob = from_bytes(to_bytes(&job, 60).unwrap(), 60).unwrap();
    assert_eq!(
        older.nix_evaluation_fetch_url_access,
        NixEvaluationFetchUrlAccess::LockedInputsPlusExtraUrlPrefixes {
            extra_allowed_uri_prefixes: vec![],
        }
    );
}

#[test]
fn a_flake_job_from_before_version_80_has_no_project_id() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::{FlakeJob, FlakeSource, FlakeStep};

    let job = FlakeJob {
        steps: vec![FlakeStep::FetchFlake],
        source: FlakeSource::Repository {
            url: "https://h/o/r".into(),
            commit: "0".repeat(40),
            fetch_submodules: false,
        },
        wildcards: vec![],
        timeout_secs: None,
        input_overrides: vec![],
        input_update: None,
        flake_dir: None,
        run_overrides: None,
        nix_evaluation_fetch_url_access: Default::default(),
        nix_channels: None,
        hide_other_evaluations: false,
        project_id: Some("project".into()),
    };

    assert_eq!(
        from_bytes::<FlakeJob>(to_bytes(&job, 80).unwrap(), 80).unwrap(),
        job
    );
    assert_eq!(
        from_bytes::<FlakeJob>(to_bytes(&job, 79).unwrap(), 79).unwrap(),
        FlakeJob {
            project_id: None,
            ..job
        }
    );
}

#[test]
fn a_flake_job_and_fetch_result_from_before_version_71_carry_no_nix_channels() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::{
        FlakeJob, FlakeSource, FlakeStep, JobUpdateKind, NixChannelInput, NixChannelInputPinned,
        NixChannelPin,
    };

    let pin = NixChannelPin {
        locked_url: "https://releases.example.com/nixos-1/nixexprs.tar.xz".into(),
        nar_hash: "sha256-ophg+3W6teOI3NxjdBZfSNoCyW93p+8dmtfHPCtMEs8=".into(),
        last_modified: 1_700_000_000,
    };
    let job = FlakeJob {
        steps: vec![FlakeStep::FetchFlake],
        source: FlakeSource::Repository {
            url: "https://h/o/r".into(),
            commit: "0".repeat(40),
            fetch_submodules: false,
        },
        wildcards: vec!["legacyPackages.x86_64-linux.*".into()],
        timeout_secs: None,
        input_overrides: vec![],
        input_update: None,
        flake_dir: None,
        run_overrides: None,
        nix_evaluation_fetch_url_access: Default::default(),
        nix_channels: Some(vec![
            NixChannelInput {
                name: "nixpkgs".into(),
                url: "https://channels.example.com/nixos/nixexprs.tar.xz".into(),
                pin: Some(pin.clone()),
            },
            NixChannelInput {
                name: "home-manager".into(),
                url: "https://example.com/hm.tar.gz".into(),
                pin: None,
            },
        ]),
        hide_other_evaluations: false,
        project_id: None,
    };
    assert_eq!(
        from_bytes::<FlakeJob>(to_bytes(&job, 71).unwrap(), 71).unwrap(),
        job
    );
    let older: FlakeJob = from_bytes(to_bytes(&job, 70).unwrap(), 70).unwrap();
    assert_eq!(older.nix_channels, None);

    let result = JobUpdateKind::FetchResult {
        flake_source: Some("/nix/store/aaaa-source".into()),
        flake_generated: true,
        nix_channel_pins: vec![NixChannelInputPinned {
            name: "nixpkgs".into(),
            url: "https://channels.example.com/nixos/nixexprs.tar.xz".into(),
            pin,
        }],
    };
    assert_eq!(
        from_bytes::<JobUpdateKind>(to_bytes(&result, 71).unwrap(), 71).unwrap(),
        result
    );
    assert_eq!(
        from_bytes::<JobUpdateKind>(to_bytes(&result, 70).unwrap(), 70).unwrap(),
        JobUpdateKind::FetchResult {
            flake_source: Some("/nix/store/aaaa-source".into()),
            flake_generated: false,
            nix_channel_pins: Vec::new(),
        }
    );
}

#[test]
fn an_accept_from_the_previous_version_carries_no_endpoint() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{ClientMessage, PROTO_VERSIONS};

    let accept = ClientMessage::AssignJobResponse {
        job_id: "exec:a".into(),
        accepted: true,
        reason: None,
        endpoint: Some("10.233.0.2".into()),
        job_limit_exceeded: false,
    };
    let newest = *PROTO_VERSIONS.end();
    assert_eq!(
        from_bytes::<ClientMessage>(to_bytes(&accept, newest).unwrap(), newest).unwrap(),
        accept
    );
    let older = from_bytes::<ClientMessage>(to_bytes(&accept, 48).unwrap(), 48).unwrap();
    assert!(matches!(
        older,
        ClientMessage::AssignJobResponse { endpoint: None, .. }
    ));
}

#[test]
fn a_discovered_derivation_names_the_outputs_of_each_input_since_version_50() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::PROTO_VERSIONS;
    use crate::types::DiscoveredDerivation;

    let newest = *PROTO_VERSIONS.end();
    let discovered = DiscoveredDerivation {
        drv_path: "a.drv".into(),
        dependencies: vec!["b.drv".into()],
        dependency_outputs: vec![vec!["out".into(), "dev".into()]],
        ..Default::default()
    };
    assert_eq!(
        from_bytes::<DiscoveredDerivation>(to_bytes(&discovered, newest).unwrap(), newest).unwrap(),
        discovered
    );
    let older: DiscoveredDerivation = from_bytes(to_bytes(&discovered, 49).unwrap(), 49).unwrap();
    assert_eq!(older.dependencies, discovered.dependencies);
    assert!(older.dependency_outputs.is_empty());
}

#[test]
fn a_requirement_from_the_previous_version_has_no_guest_size() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::{ExecRequirement, GuestSize};

    let requirement = ExecRequirement {
        guest: GuestSize::default_request(),
        ..ExecRequirement::default()
    };
    assert_eq!(
        from_bytes::<ExecRequirement>(to_bytes(&requirement, 51).unwrap(), 51).unwrap(),
        requirement
    );
    let older: ExecRequirement = from_bytes(to_bytes(&requirement, 50).unwrap(), 50).unwrap();
    assert_eq!(older.guest, GuestSize::default());
}

#[test]
fn an_inventory_from_before_version_53_has_no_warm_guest_size() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::{ExecInventory, GuestSize};

    let inventory = ExecInventory {
        warm_guests: 2,
        warm_guest_size: GuestSize::default_request(),
        ..ExecInventory::default()
    };
    assert_eq!(
        from_bytes::<ExecInventory>(to_bytes(&inventory, 53).unwrap(), 53).unwrap(),
        inventory
    );
    let older: ExecInventory = from_bytes(to_bytes(&inventory, 52).unwrap(), 52).unwrap();
    assert_eq!(
        (older.warm_guests, older.warm_guest_size),
        (2, GuestSize::default())
    );
}

#[test]
fn an_inventory_from_before_version_73_is_not_pinned_to_an_exec_job() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::ExecInventory;

    let inventory = ExecInventory {
        pinned_exec_id: Some(uuid::Uuid::now_v7()),
        ..ExecInventory::default()
    };
    let decode = |version| {
        from_bytes::<ExecInventory>(to_bytes(&inventory, version).unwrap(), version).unwrap()
    };

    assert_eq!(decode(73), inventory);
    assert_eq!(decode(72).pinned_exec_id, None);
}

#[test]
fn an_inventory_from_protocol_63_or_older_has_no_max_server_requested_warm_guests() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::ExecInventory;

    let inventory = ExecInventory {
        max_server_requested_warm_guests: Some(0),
        ..ExecInventory::default()
    };
    assert_eq!(
        from_bytes::<ExecInventory>(to_bytes(&inventory, 64).unwrap(), 64).unwrap(),
        inventory
    );
    let older: ExecInventory = from_bytes(to_bytes(&inventory, 63).unwrap(), 63).unwrap();
    assert_eq!(older.max_server_requested_warm_guests, None);
}

#[test]
fn test_exec_inventory_with_project_release_wire_protocol_v66_round_trip() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::host_resource_project_access::WorkerResourceProjectAccess;
    use crate::types::{ExecInventory, WorkerExecInventoryResourceProjectAccess};

    let released_to_project_uuid = uuid::Uuid::now_v7();
    let worker_resource_project_access_for_test_project_only =
        WorkerResourceProjectAccess::OnlyProjects([released_to_project_uuid].into());
    let exec_inventory_with_release_data = ExecInventory {
        project_release_by_resource_name: WorkerExecInventoryResourceProjectAccess {
            released_projects_by_worker_sops_secret_name: [(
                "hf-token".into(),
                worker_resource_project_access_for_test_project_only.clone(),
            )]
            .into(),
            project_access_by_worker_mount: [(
                "datasets".into(),
                worker_resource_project_access_for_test_project_only.clone(),
            )]
            .into(),
            released_projects_by_device_class: [
                (
                    "gpu".into(),
                    worker_resource_project_access_for_test_project_only,
                ),
                ("camera".into(), WorkerResourceProjectAccess::EveryProject),
            ]
            .into(),
        },
        ..ExecInventory::default()
    };
    let version = 66;
    assert_eq!(
        from_bytes::<ExecInventory>(
            to_bytes(&exec_inventory_with_release_data, version).unwrap(),
            version
        )
        .unwrap(),
        exec_inventory_with_release_data
    );
}

#[test]
fn a_warm_guest_of_any_reported_size_fits_its_job() {
    use crate::types::{ExecInventory, GuestSize, WarmGuests};

    let size = |cpus| GuestSize {
        cpus,
        memory_mb: 4096,
        disk_mb: 0,
    };
    let job = |cpus| GuestSize {
        disk_mb: 10_240,
        ..size(cpus)
    };
    let sized = ExecInventory {
        warm_guests: 2,
        warm_guest_size: size(2),
        warm_guest_sizes: vec![
            WarmGuests {
                size: size(2),
                count: 1,
            },
            WarmGuests {
                size: size(8),
                count: 1,
            },
        ],
        ..ExecInventory::default()
    };
    assert!(sized.has_warm_guest_for(job(2)) && sized.has_warm_guest_for(job(8)));
    assert!(!sized.has_warm_guest_for(job(4)));

    let before_54 = ExecInventory {
        warm_guest_sizes: Vec::new(),
        ..sized
    };
    assert!(before_54.has_warm_guest_for(job(2)));
    assert!(!before_54.has_warm_guest_for(job(8)));
}

#[test]
fn a_spec_from_before_version_52_starts_by_itself() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::ExecSpec;

    let spec = ExecSpec {
        program: "/nix/store/aaaa-train/bin/train".into(),
        manual_start: true,
        ..ExecSpec::default()
    };
    assert_eq!(
        from_bytes::<ExecSpec>(to_bytes(&spec, 52).unwrap(), 52).unwrap(),
        spec
    );
    let older: ExecSpec = from_bytes(to_bytes(&spec, 51).unwrap(), 51).unwrap();
    assert_eq!(older.program, spec.program);
    assert!(!older.manual_start);
}

#[test]
fn a_spec_from_before_version_69_waits_for_no_dependency() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::ExecSpec;

    let spec = ExecSpec {
        program: "/nix/store/aaaa-train/bin/train".into(),
        depends_on: vec!["checks.x86_64-linux.*".into()],
        ..ExecSpec::default()
    };
    assert_eq!(
        from_bytes::<ExecSpec>(to_bytes(&spec, 69).unwrap(), 69).unwrap(),
        spec
    );
    let older: ExecSpec = from_bytes(to_bytes(&spec, 68).unwrap(), 68).unwrap();
    assert!(older.depends_on.is_empty());
}

#[test]
fn abort_requests_and_program_exits_cross_the_wire_since_version_52() {
    use crate::codec::{EncodeError, from_bytes, to_bytes};
    use crate::messages::{ClientMessage, JobUpdateKind};

    let update = |update| ClientMessage::JobUpdate {
        job_id: "exec:x".into(),
        assignment_id: "a1".into(),
        update,
        update_number: 0,
    };
    for sent in [
        update(JobUpdateKind::AbortRequested),
        update(JobUpdateKind::ProgramExited { code: 3 }),
    ] {
        let since = 52;
        assert_eq!(
            from_bytes::<ClientMessage>(to_bytes(&sent, since).unwrap(), since).unwrap(),
            sent
        );
        assert!(matches!(
            to_bytes(&sent, since - 1),
            Err(EncodeError::NewerThanPeer { .. })
        ));
    }
}

#[test]
fn the_keep_vm_running_switch_reaches_only_a_worker_of_version_52() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ServerMessage;
    use crate::types::ExecJob;

    let since = 52;
    let switch = ServerMessage::ExecKeepVmRunning {
        job_id: "exec:x".into(),
        keep_vm_running: true,
    };
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&switch, since).unwrap(), since).unwrap(),
        switch
    );
    assert!(to_bytes(&switch, since - 1).is_err());
    assert_eq!(switch.job_id(), Some("exec:x"));

    let job = ExecJob {
        program: "/nix/store/aaaa-check".into(),
        args: vec![],
        env: Default::default(),
        image: None,
        requirement: Default::default(),
        context: Default::default(),
        secrets: vec![],
        keep_running: false,
        timeout_secs: None,
        max_silent_secs: None,
        attempt: 1,
        keep_vm_running: true,
        wait_for_terminal: false,
    };
    assert_eq!(
        from_bytes::<ExecJob>(to_bytes(&job, since).unwrap(), since).unwrap(),
        job
    );
    let older: ExecJob = from_bytes(to_bytes(&job, since - 1).unwrap(), since - 1).unwrap();
    assert!(!older.keep_vm_running);
}

#[test]
fn a_guest_shutdown_needs_the_sixth_guest_version() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::guest::{AgentToWorker, GUEST_PROTO_VERSIONS, GUEST_SHUTDOWN_SINCE};

    let since = GUEST_SHUTDOWN_SINCE;
    assert!(GUEST_PROTO_VERSIONS.contains(&since));
    assert_eq!(
        from_bytes::<AgentToWorker>(
            to_bytes(&AgentToWorker::GuestShutdown, since).unwrap(),
            since
        )
        .unwrap(),
        AgentToWorker::GuestShutdown
    );
    assert!(to_bytes(&AgentToWorker::GuestShutdown, since - 1).is_err());
}

#[test]
fn a_resource_usage_window_needs_the_twelfth_guest_version() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::exec::ExecMetrics;
    use crate::guest::{
        AgentToWorker, GUEST_PROTO_VERSIONS, GUEST_USAGE_WINDOW_MESSAGE_AGENT_TO_WORKER_SINCE,
    };

    let since = GUEST_USAGE_WINDOW_MESSAGE_AGENT_TO_WORKER_SINCE;
    assert_eq!(since, 12);
    assert!(GUEST_PROTO_VERSIONS.contains(&since));
    let message = AgentToWorker::ResourceUsageWindow(ExecMetrics {
        sequence: 3,
        window_ms: 10_000,
        cpu_avg: 1.5,
        cpu_max: 1.75,
        ram_avg_bytes: 100,
        ram_max_bytes: 200,
        ram_total_bytes: 400,
        disk_max_bytes: 50,
        disk_total_bytes: 500,
    });
    assert_eq!(
        from_bytes::<AgentToWorker>(to_bytes(&message, since).unwrap(), since).unwrap(),
        message
    );
    assert!(to_bytes(&message, since - 1).is_err());
}

#[test]
fn stop_after_phase_needs_the_thirteenth_guest_version_and_older_phases_never_finish_on_abort() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::guest::{
        AgentToWorker, GUEST_PROTO_VERSIONS, GUEST_STOP_AFTER_PHASE_SINCE, WorkerToAgent,
    };

    let since = GUEST_STOP_AFTER_PHASE_SINCE;
    assert_eq!(since, 13);
    assert!(GUEST_PROTO_VERSIONS.contains(&since));
    let stop = WorkerToAgent::StopAfterPhase;
    assert_eq!(
        from_bytes::<WorkerToAgent>(to_bytes(&stop, since).unwrap(), since).unwrap(),
        stop
    );
    assert!(to_bytes(&stop, since - 1).is_err());

    let phase = AgentToWorker::Phase {
        name: "migrate".into(),
        payload: Vec::new(),
        finish_on_abort: true,
    };
    assert_eq!(
        from_bytes::<AgentToWorker>(to_bytes(&phase, since).unwrap(), since).unwrap(),
        phase
    );
    let older = from_bytes::<AgentToWorker>(to_bytes(&phase, since - 1).unwrap(), since - 1);
    assert_eq!(
        older.unwrap(),
        AgentToWorker::Phase {
            name: "migrate".into(),
            payload: Vec::new(),
            finish_on_abort: false,
        }
    );
}

#[test]
fn exec_metrics_cross_the_wire_since_version_68() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::exec::{EXEC_METRICS_SINCE, ExecMetrics};
    use crate::messages::ClientMessage;

    let since = EXEC_METRICS_SINCE;
    assert_eq!(since, 68);
    let message = ClientMessage::ExecMetrics {
        job_id: "job".into(),
        metrics: ExecMetrics {
            sequence: 1,
            window_ms: 10_000,
            cpu_avg: 0.5,
            cpu_max: 2.0,
            ram_avg_bytes: 1,
            ram_max_bytes: 2,
            ram_total_bytes: 3,
            disk_max_bytes: 4,
            disk_total_bytes: 5,
        },
    };
    assert_eq!(
        from_bytes::<ClientMessage>(to_bytes(&message, since).unwrap(), since).unwrap(),
        message
    );
    assert!(to_bytes(&message, since - 1).is_err());
    assert_eq!(message.job_id(), Some("job"));
    assert_eq!(message.variant_name(), "ExecMetrics");
}

#[test]
fn guest_output_flow_control_needs_protocol_60_older_peers_skip_allowance() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{GuestChannelKind, ServerMessage};

    let since = 60;
    let open = |max_unread_output_bytes| ServerMessage::OpenGuestChannel {
        job_id: "exec:x".into(),
        channel_id: 7,
        kind: GuestChannelKind::Console,
        max_unread_output_bytes,
    };
    let read = ServerMessage::GuestChannelTotalOutputBytesRead {
        channel_id: 7,
        total: 4096,
    };
    for message in [open(Some(1 << 20)), read.clone()] {
        assert_eq!(
            from_bytes::<ServerMessage>(to_bytes(&message, since).unwrap(), since).unwrap(),
            message
        );
    }
    assert_eq!(
        from_bytes::<ServerMessage>(
            to_bytes(&open(Some(1 << 20)), since - 1).unwrap(),
            since - 1
        )
        .unwrap(),
        open(None)
    );
    assert!(to_bytes(&read, since - 1).is_err());
}

#[test]
fn open_channel_allowance_and_channel_total_output_bytes_read_need_the_ninth_guest_version() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::guest::{
        GUEST_CHANNEL_OUTPUT_FLOW_CONTROL_AGENT_SINCE, GUEST_PROTO_VERSIONS, WorkerToAgent,
    };
    use crate::messages::GuestChannelKind;

    let since = GUEST_CHANNEL_OUTPUT_FLOW_CONTROL_AGENT_SINCE;
    let open = |max_unread_output_bytes| WorkerToAgent::OpenChannel {
        channel_id: 7,
        kind: GuestChannelKind::Forward { port: 6006 },
        max_unread_output_bytes,
    };
    let read = WorkerToAgent::ChannelTotalOutputBytesRead {
        channel_id: 7,
        total: 4096,
    };
    assert!(GUEST_PROTO_VERSIONS.contains(&since));
    for message in [open(Some(1 << 20)), read.clone()] {
        assert_eq!(
            from_bytes::<WorkerToAgent>(to_bytes(&message, since).unwrap(), since).unwrap(),
            message
        );
    }
    assert_eq!(
        from_bytes::<WorkerToAgent>(
            to_bytes(&open(Some(1 << 20)), since - 1).unwrap(),
            since - 1
        )
        .unwrap(),
        open(None)
    );
    assert!(to_bytes(&read, since - 1).is_err());
}

#[test]
fn prepare_tap_leased_guest_ipv4_address_is_present_from_guest_protocol_version_10_and_none_at_version_9()
 {
    use crate::codec::{from_bytes, to_bytes};
    use crate::guest::{
        GUEST_PREPARE_TAP_LEASED_IPV4_ADDRESS_SINCE, GUEST_PROTO_VERSIONS, SupervisorRequest,
    };

    let since = GUEST_PREPARE_TAP_LEASED_IPV4_ADDRESS_SINCE;
    let build_prepare_tap_request = |guest_ipv4_address| SupervisorRequest::PrepareTap {
        name: "gr-tap-7".to_owned(),
        bridge: "gradient-guests".to_owned(),
        guest_ipv4_address,
    };
    let example_leased_guest_ipv4_address = Some(std::net::Ipv4Addr::new(10, 233, 0, 2));
    assert!(GUEST_PROTO_VERSIONS.contains(&since));
    assert_eq!(
        from_bytes::<SupervisorRequest>(
            to_bytes(
                &build_prepare_tap_request(example_leased_guest_ipv4_address),
                since
            )
            .unwrap(),
            since
        )
        .unwrap(),
        build_prepare_tap_request(example_leased_guest_ipv4_address)
    );
    assert_eq!(
        from_bytes::<SupervisorRequest>(
            to_bytes(
                &build_prepare_tap_request(example_leased_guest_ipv4_address),
                since - 1
            )
            .unwrap(),
            since - 1
        )
        .unwrap(),
        build_prepare_tap_request(None)
    );
}

#[test]
fn a_console_resize_needs_the_eighth_guest_version() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::guest::{GUEST_CONSOLE_RESIZE_SINCE, GUEST_PROTO_VERSIONS, WorkerToAgent};

    let since = GUEST_CONSOLE_RESIZE_SINCE;
    let resize = WorkerToAgent::ResizeConsole {
        cols: 120,
        rows: 40,
    };
    assert!(GUEST_PROTO_VERSIONS.contains(&since));
    assert_eq!(
        from_bytes::<WorkerToAgent>(to_bytes(&resize, since).unwrap(), since).unwrap(),
        resize
    );
    assert!(to_bytes(&resize, since - 1).is_err());
}

fn elektrat_host_key() -> crate::types::GitServerSshHostKey {
    crate::types::GitServerSshHostKey {
        host: "git.elektrat.de".into(),
        port: 2222,
        public_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAA".into(),
    }
}

#[test]
fn ssh_host_key_observations_round_trip_at_version_63() {
    use crate::codec::{EncodeError, from_bytes, to_bytes};
    use crate::messages::ClientMessage;
    use crate::types::{GitSshHostKeyObservation, WorkerReportAssignment};

    let since = 63;
    let msg = ClientMessage::SshHostKeyObservations {
        assignment: WorkerReportAssignment::Fetch {
            fetch_id: "f1".into(),
        },
        observations: vec![
            GitSshHostKeyObservation::UnknownHostKeyAcceptedForSaving {
                key: elektrat_host_key(),
            },
            GitSshHostKeyObservation::HostKeyMismatchConnectionRefused {
                host: "git.example.org".into(),
                port: 22,
                server_key_fingerprint: String::new(),
            },
        ],
    };
    assert_eq!(
        from_bytes::<ClientMessage>(to_bytes(&msg, since).unwrap(), since).unwrap(),
        msg
    );
    assert!(matches!(
        to_bytes(&msg, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
}

#[test]
fn refused_host_key_fingerprint_reaches_peers_from_version_72_and_is_empty_before() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::GitSshHostKeyObservation;

    let refused =
        |server_key_fingerprint: &str| GitSshHostKeyObservation::HostKeyMismatchConnectionRefused {
            host: "git.example.org".into(),
            port: 22,
            server_key_fingerprint: server_key_fingerprint.into(),
        };
    let observation = refused("SHA256:presented");
    let decode = |version| {
        from_bytes::<GitSshHostKeyObservation>(to_bytes(&observation, version).unwrap(), version)
            .unwrap()
    };

    assert_eq!(decode(72), observation);
    assert_eq!(decode(71), refused(""));
}

#[test]
fn fetch_input_drops_ssh_host_keys_below_version_63() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ServerMessage;

    let since = 63;
    let msg = ServerMessage::FetchInput {
        fetch_id: "f1".into(),
        project: "p".into(),
        request: "{}".into(),
        ssh_key: None,
        ssh_host_keys: vec![elektrat_host_key()],
        https_git_credentials: Vec::new(),
        needs_pure_eval_off: false,
        hide_other_evaluations: false,
        ssh_key_scope: None,
    };
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&msg, since).unwrap(), since).unwrap(),
        msg
    );
    let ServerMessage::FetchInput { ssh_host_keys, .. } =
        from_bytes::<ServerMessage>(to_bytes(&msg, since - 1).unwrap(), since - 1).unwrap()
    else {
        panic!("decoded a different message");
    };
    assert!(ssh_host_keys.is_empty());
}

#[test]
fn worker_local_store_bloom_filter_chunk_round_trips_at_version_65_and_is_refused_at_version_64() {
    use crate::codec::{EncodeError, from_bytes, to_bytes};
    use crate::messages::ClientMessage;
    use crate::worker_store_path_bloom_filter::WorkerStorePathBloomFilter;

    let since = 65;
    let chunks = WorkerStorePathBloomFilter::from_store_path_hash_parts(&[
        "0c7q1jlbdfyipxcsdn4j6vzjvyqxjzra",
    ])
    .into_wire_chunks_of_at_most_max_chunk_size_with_last_final();
    let msg = ClientMessage::from(chunks[0].clone());
    assert!(matches!(
        msg,
        ClientMessage::WorkerLocalStoreBloomFilterChunk { is_final: true, .. }
    ));

    assert_eq!(
        from_bytes::<ClientMessage>(to_bytes(&msg, since).unwrap(), since).unwrap(),
        msg
    );
    assert!(matches!(
        to_bytes(&msg, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
}

fn assign_job_message_for_flake_with_git_ssh_key_and_host_keys() -> crate::messages::ServerMessage {
    use crate::types::{FlakeJob, FlakeSource, FlakeStep, Job};

    crate::messages::ServerMessage::AssignJob {
        job_id: "flake:j1".into(),
        assignment_id: "a1".into(),
        job: Job::Flake(Box::new(FlakeJob {
            steps: vec![FlakeStep::FetchFlake],
            source: FlakeSource::Repository {
                url: "ssh://git@git.elektrat.de:2222/o/r".into(),
                commit: "0".repeat(40),
                fetch_submodules: false,
            },
            wildcards: vec!["*".into()],
            timeout_secs: None,
            input_overrides: vec![],
            input_update: None,
            flake_dir: None,
            run_overrides: None,
            nix_evaluation_fetch_url_access: Default::default(),
            nix_channels: None,
            hide_other_evaluations: false,
            project_id: None,
        })),
        cluster: None,
        ssh_key: Some("-----BEGIN OPENSSH PRIVATE KEY-----".into()),
        ssh_host_keys: vec![elektrat_host_key()],
        https_git_credentials: Vec::new(),
        uncommitted_input_paths: Vec::new(),
        git_credential_scope: None,
    }
}

#[test]
fn assign_job_with_ssh_key_and_host_keys_encode_decode_equal_at_version_66() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ServerMessage;

    let version = 66;
    let msg = assign_job_message_for_flake_with_git_ssh_key_and_host_keys();
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&msg, version).unwrap(), version).unwrap(),
        msg
    );
}

#[test]
fn assign_job_https_git_credentials_round_trip_at_protocol_version_66() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{HttpsGitCredential, ServerMessage};

    let version = 66;
    let ServerMessage::AssignJob {
        job_id,
        assignment_id,
        job,
        cluster,
        ..
    } = assign_job_message_for_flake_with_git_ssh_key_and_host_keys()
    else {
        unreachable!();
    };
    let msg = ServerMessage::AssignJob {
        job_id,
        assignment_id,
        job,
        cluster,
        ssh_key: None,
        ssh_host_keys: Vec::new(),
        https_git_credentials: vec![HttpsGitCredential {
            host: "git.example.org:8443".into(),
            username: "x-access-token".into(),
            password: "ghp-secret".into(),
        }],
        uncommitted_input_paths: Vec::new(),
        git_credential_scope: None,
    };
    assert!(msg.carries_secret());
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&msg, version).unwrap(), version).unwrap(),
        msg
    );
}

#[test]
fn fetch_input_https_git_credentials_carries_secret_round_trip_at_protocol_version_66() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{HttpsGitCredential, ServerMessage};

    let version = 66;
    let msg = ServerMessage::FetchInput {
        fetch_id: "f1".into(),
        project: "p".into(),
        request: "{}".into(),
        ssh_key: None,
        ssh_host_keys: Vec::new(),
        https_git_credentials: vec![HttpsGitCredential {
            host: "git.example.org:8443".into(),
            username: "x-access-token".into(),
            password: "ghp-secret".into(),
        }],
        needs_pure_eval_off: false,
        hide_other_evaluations: false,
        ssh_key_scope: None,
    };
    assert!(msg.carries_secret());
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&msg, version).unwrap(), version).unwrap(),
        msg
    );
}

#[test]
fn fetch_input_needs_pure_eval_off_round_trips_at_version_71_and_is_dropped_below() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ServerMessage;

    let since = crate::types::NIX_CHANNELS_SINCE;
    let msg = ServerMessage::FetchInput {
        fetch_id: "f1".into(),
        project: "p".into(),
        request: "{}".into(),
        ssh_key: None,
        ssh_host_keys: Vec::new(),
        https_git_credentials: Vec::new(),
        needs_pure_eval_off: true,
        hide_other_evaluations: false,
        ssh_key_scope: None,
    };
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&msg, since).unwrap(), since).unwrap(),
        msg
    );
    let ServerMessage::FetchInput {
        needs_pure_eval_off,
        ..
    } = from_bytes::<ServerMessage>(to_bytes(&msg, since - 1).unwrap(), since - 1).unwrap()
    else {
        panic!("decoded a different message");
    };
    assert!(!needs_pure_eval_off);
}

#[test]
fn fetch_input_hide_other_evaluations_round_trips_at_version_78_and_is_dropped_below() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{HIDE_OTHER_EVAL_STORE_PATHS_SINCE, ServerMessage};

    let msg = ServerMessage::FetchInput {
        fetch_id: "f1".into(),
        project: "p".into(),
        request: "{}".into(),
        ssh_key: None,
        ssh_host_keys: Vec::new(),
        https_git_credentials: Vec::new(),
        needs_pure_eval_off: false,
        hide_other_evaluations: true,
        ssh_key_scope: None,
    };
    let received_at = |version: u16| {
        let ServerMessage::FetchInput {
            hide_other_evaluations,
            ..
        } = from_bytes(to_bytes(&msg, version).unwrap(), version).unwrap()
        else {
            panic!("decoded a different message");
        };
        hide_other_evaluations
    };
    assert!(received_at(HIDE_OTHER_EVAL_STORE_PATHS_SINCE));
    assert!(!received_at(HIDE_OTHER_EVAL_STORE_PATHS_SINCE - 1));
}

#[test]
fn fetch_input_ssh_key_scope_round_trips_at_version_80_and_is_dropped_below() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ServerMessage;
    use crate::types::CredentialScope;

    let scope = CredentialScope {
        hosts: vec!["git.example".into()],
        repositories: vec!["other.example/Org/repo".into()],
    };
    let msg = ServerMessage::FetchInput {
        fetch_id: "f1".into(),
        project: "p".into(),
        request: "{}".into(),
        ssh_key: Some("key".into()),
        ssh_host_keys: Vec::new(),
        https_git_credentials: Vec::new(),
        needs_pure_eval_off: false,
        hide_other_evaluations: false,
        ssh_key_scope: Some(scope.clone()),
    };
    let received_at = |version: u16| {
        let ServerMessage::FetchInput { ssh_key_scope, .. } =
            from_bytes(to_bytes(&msg, version).unwrap(), version).unwrap()
        else {
            panic!("decoded a different message");
        };
        ssh_key_scope
    };
    assert_eq!(received_at(80), Some(scope));
    assert_eq!(received_at(79), None);
}

#[test]
fn assign_job_carries_secret_with_ssh_key_and_does_not_without_ssh_key_or_https_credentials() {
    use crate::messages::ServerMessage;

    let with_key = assign_job_message_for_flake_with_git_ssh_key_and_host_keys();
    assert!(with_key.carries_secret());
    let ServerMessage::AssignJob {
        job_id,
        assignment_id,
        job,
        cluster,
        ssh_host_keys,
        ..
    } = with_key
    else {
        unreachable!();
    };
    let without_key = ServerMessage::AssignJob {
        job_id,
        assignment_id,
        job,
        cluster,
        ssh_key: None,
        ssh_host_keys,
        https_git_credentials: Vec::new(),
        uncommitted_input_paths: Vec::new(),
        git_credential_scope: None,
    };
    assert!(!without_key.carries_secret());
}

#[test]
fn run_job_guest_network_ipv6_configuration_is_present_from_guest_protocol_version_11_and_none_at_version_10()
 {
    use crate::codec::{from_bytes, to_bytes};
    use crate::guest::{
        GUEST_IPV6_NETWORK_CONFIGURATION_SINCE, GUEST_PROTO_VERSIONS, GuestNetwork,
        GuestNetworkIpv6, RunJob, WorkerToAgent,
    };

    let since = GUEST_IPV6_NETWORK_CONFIGURATION_SINCE;
    let build_guest_network = |ipv6_configuration| {
        WorkerToAgent::RunJob(Box::new(RunJob {
            network: Some(GuestNetwork {
                address: "10.233.0.2".to_owned(),
                prefix: 16,
                gateway: "10.233.0.1".to_owned(),
                nameservers: vec!["10.233.0.1".to_owned()],
                mac: "02:47:52:00:00:02".to_owned(),
                ipv6_configuration,
            }),
            ..RunJob::default()
        }))
    };
    let example_leased_guest_ipv6_network_configuration = Some(GuestNetworkIpv6 {
        address: "fd00:ec2:6::2".to_owned(),
        prefix: 64,
        gateway: "fd00:ec2:6::1".to_owned(),
    });
    assert!(GUEST_PROTO_VERSIONS.contains(&since));
    assert_eq!(
        from_bytes::<WorkerToAgent>(
            to_bytes(
                &build_guest_network(example_leased_guest_ipv6_network_configuration.clone()),
                since
            )
            .unwrap(),
            since
        )
        .unwrap(),
        build_guest_network(example_leased_guest_ipv6_network_configuration.clone())
    );
    assert_eq!(
        from_bytes::<WorkerToAgent>(
            to_bytes(
                &build_guest_network(example_leased_guest_ipv6_network_configuration),
                since - 1
            )
            .unwrap(),
            since - 1
        )
        .unwrap(),
        build_guest_network(None)
    );
}

#[test]
fn job_limit_and_job_demand_round_trip_at_job_limits_since() {
    use crate::JOB_LIMITS_SINCE;
    use crate::codec::{EncodeError, from_bytes, to_bytes};
    use crate::messages::{ClientMessage, JobKind, ServerMessage};

    let since = JOB_LIMITS_SINCE;
    let limit = ClientMessage::JobLimit {
        kind: JobKind::Build,
        limit: 128,
    };
    let demand = ServerMessage::JobDemand {
        kind: JobKind::Build,
        ready: 7,
    };

    assert_eq!(
        from_bytes::<ClientMessage>(to_bytes(&limit, since).unwrap(), since).unwrap(),
        limit
    );
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&demand, since).unwrap(), since).unwrap(),
        demand
    );
    assert!(matches!(
        to_bytes(&limit, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
    assert!(matches!(
        to_bytes(&demand, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
    assert_eq!(limit.job_id(), None);
    assert_eq!(limit.variant_name(), "JobLimit");
    assert_eq!(demand.variant_name(), "JobDemand");
}

#[test]
fn job_limit_exceeded_is_absent_below_job_limits_since() {
    use crate::JOB_LIMITS_SINCE;
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ClientMessage;

    let refused = ClientMessage::AssignJobResponse {
        job_id: "build:b".into(),
        accepted: false,
        reason: Some("job limit reached".into()),
        endpoint: None,
        job_limit_exceeded: true,
    };
    let exceeded_at =
        |version| match from_bytes::<ClientMessage>(to_bytes(&refused, version).unwrap(), version)
            .unwrap()
        {
            ClientMessage::AssignJobResponse {
                job_limit_exceeded, ..
            } => job_limit_exceeded,
            other => panic!("unexpected {other:?}"),
        };

    assert!(!exceeded_at(JOB_LIMITS_SINCE - 1));
    assert!(exceeded_at(JOB_LIMITS_SINCE));
}

#[test]
fn drv_bytes_is_dropped_for_a_peer_before_job_limits() {
    use crate::JOB_LIMITS_SINCE;
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::DiscoveredDerivation;

    let bytes = b"Derive([(\"out\",\"/nix/store/a-out\",\"\",\"\")],[],[],\"x\",\"/bin/sh\",[],[])"
        .to_vec();
    let derivation = DiscoveredDerivation {
        drv_path: "/nix/store/a.drv".into(),
        drv_bytes: Some(bytes.clone()),
        ..Default::default()
    };
    let drv_bytes_at = |version| {
        from_bytes::<DiscoveredDerivation>(to_bytes(&derivation, version).unwrap(), version)
            .unwrap()
            .drv_bytes
    };

    assert_eq!(drv_bytes_at(JOB_LIMITS_SINCE - 1), None);
    assert_eq!(drv_bytes_at(JOB_LIMITS_SINCE), Some(bytes));
}

#[test]
fn short_entry_point_fields_are_dropped_for_a_peer_before_version_80() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ClientMessage;
    use crate::messages::SAVED_ENTRY_POINT_SHORT_FORM_SINCE;
    use crate::types::DiscoveredDerivation;

    let derivation = DiscoveredDerivation {
        attr: "packages.x86_64-linux.hello".into(),
        drv_path: "/nix/store/a.drv".into(),
        already_stored: true,
        ..Default::default()
    };
    let question = ClientMessage::QueryKnownDerivations {
        job_id: "eval:e".into(),
        query_id: "q".into(),
        drv_paths: vec![derivation.drv_path.clone()],
        entry_point_attributes: vec![derivation.attr.clone()],
    };
    let received_at = |version| {
        let already_stored =
            from_bytes::<DiscoveredDerivation>(to_bytes(&derivation, version).unwrap(), version)
                .unwrap()
                .already_stored;
        match from_bytes::<ClientMessage>(to_bytes(&question, version).unwrap(), version).unwrap() {
            ClientMessage::QueryKnownDerivations {
                entry_point_attributes,
                ..
            } => (already_stored, entry_point_attributes),
            other => panic!("unexpected {other:?}"),
        }
    };

    assert_eq!(SAVED_ENTRY_POINT_SHORT_FORM_SINCE, 80);
    assert_eq!(received_at(79), (false, vec![]));
    assert_eq!(received_at(80), (true, vec![derivation.attr.clone()]));
}

#[test]
fn proto_versions_end_at_job_limits_since() {
    use crate::{JOB_LIMITS_SINCE, PROTO_VERSIONS};

    assert_eq!(JOB_LIMITS_SINCE, 75);
    assert!(*PROTO_VERSIONS.end() >= JOB_LIMITS_SINCE);
}

#[test]
fn resource_usage_phases_and_samples_round_trip_at_v76_and_default_at_v75() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{BuildMetrics, BuildUsageSample, ClientMessage, ResourceUsageSegment};

    let sample = BuildUsageSample {
        job_id: "job-1".to_owned(),
        current_ram_mb: 1_024,
        peak_ram_mb: 4_096,
        recent_cpu_millicores: 2_500,
    };
    let msg = ClientMessage::WorkerMetrics {
        cpu_usage_pct: 12.0,
        ram_free_mb: 64_000,
        disk_speed_mbps: None,
        upload_speed_mbps: None,
        download_speed_mbps: None,
        build_peak_ram_mb: Some(vec![("job-1".to_owned(), 4_096)]),
        lifetime_left_secs: None,
        exec: None,
        running_build_cpu_ram_samples: Some(vec![sample]),
        disk_space: None,
    };
    let decoded_76 = from_bytes::<ClientMessage>(to_bytes(&msg, 76).unwrap(), 76).unwrap();
    assert_eq!(decoded_76, msg);
    let decoded_75 = from_bytes::<ClientMessage>(to_bytes(&msg, 75).unwrap(), 75).unwrap();
    assert!(matches!(
        decoded_75,
        ClientMessage::WorkerMetrics {
            running_build_cpu_ram_samples: None,
            ..
        }
    ));

    let metrics = BuildMetrics {
        peak_ram_mb: Some(8_000),
        usage_phases: vec![ResourceUsageSegment {
            duration_ms: 90_000,
            avg_millicores: 1_000,
            peak_ram_mb: 8_000,
        }],
        ..Default::default()
    };
    let m76 = from_bytes::<BuildMetrics>(to_bytes(&metrics, 76).unwrap(), 76).unwrap();
    assert_eq!(m76, metrics);
    let m75 = from_bytes::<BuildMetrics>(to_bytes(&metrics, 75).unwrap(), 75).unwrap();
    assert!(m75.usage_phases.is_empty());
}

#[test]
fn free_disk_space_round_trips_at_v77_and_is_absent_at_v76() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ClientMessage;
    use crate::types::WorkerDiskSpace;

    let metrics = |disk_space| ClientMessage::WorkerMetrics {
        cpu_usage_pct: 12.0,
        ram_free_mb: 64_000,
        disk_speed_mbps: None,
        upload_speed_mbps: None,
        download_speed_mbps: None,
        build_peak_ram_mb: None,
        lifetime_left_secs: None,
        exec: None,
        running_build_cpu_ram_samples: None,
        disk_space,
    };
    let full = metrics(Some(WorkerDiskSpace {
        nix_store_free_mb: 900,
        base_dir_free_mb: 40_000,
        nearly_full: true,
    }));

    for (version, expected) in [(78, &full), (77, &metrics(None))] {
        let decoded =
            from_bytes::<ClientMessage>(to_bytes(&full, version).unwrap(), version).unwrap();
        assert_eq!(&decoded, expected);
    }
}

#[test]
fn chunks_stay_within_the_byte_budget() {
    use crate::{MAX_PROTO_BATCH_BYTES, chunk_by_encoded_size};

    let chunks = chunk_by_encoded_size(vec![3usize, 3, 3, 9, 1], 6, |n| *n);
    assert_eq!(chunks, vec![vec![3, 3], vec![3], vec![9], vec![1]]);
    assert!(chunk_by_encoded_size(Vec::<usize>::new(), 6, |n| *n).is_empty());
    assert_eq!(MAX_PROTO_BATCH_BYTES, 4 * 1024 * 1024);
}

#[test]
fn nar_batch_round_trips_from_job_limits_since() {
    use crate::codec::{EncodeError, from_bytes, to_bytes};
    use crate::messages::{ClientMessage, CompressedNar, MAX_NAR_SIZE_IN_MULTI_NAR, ServerMessage};
    use crate::{JOB_LIMITS_SINCE, WireMessage};

    let since = JOB_LIMITS_SINCE;
    let request = ClientMessage::NarBatchRequest {
        job_id: "build:b".into(),
        paths: vec!["/nix/store/a-x".into(), "/nix/store/b-y".into()],
        request_id: 0,
    };
    let batch = ServerMessage::NarBatch {
        job_id: "build:b".into(),
        nars: vec![CompressedNar {
            store_path: "/nix/store/a-x".into(),
            data: bytes::Bytes::from_static(b"zstd"),
        }],
        request_id: 0,
    };

    assert_eq!(
        from_bytes::<ClientMessage>(to_bytes(&request, since).unwrap(), since).unwrap(),
        request
    );
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&batch, since).unwrap(), since).unwrap(),
        batch
    );
    assert!(matches!(
        to_bytes(&request, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
    assert!(matches!(
        to_bytes(&batch, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
    assert_eq!(request.job_id(), Some("build:b"));
    assert_eq!(batch.job_id(), Some("build:b"));
    assert_eq!(request.variant_name(), "NarBatchRequest");
    assert_eq!(batch.variant_name(), "NarBatch");
    assert!(WireMessage::is_bulk(&batch));
    assert_eq!(MAX_NAR_SIZE_IN_MULTI_NAR, 1024 * 1024);
}

#[test]
fn upload_outputs_round_trip_from_job_limits_since() {
    use crate::codec::{EncodeError, from_bytes, to_bytes};
    use crate::messages::{ClientMessage, NarUploadMetadata, ServerMessage, UploadedNar};
    use crate::{JOB_LIMITS_SINCE, WireMessage};

    let since = JOB_LIMITS_SINCE;
    let upload = ClientMessage::UploadOutputs {
        job_id: "build:b".into(),
        assignment_id: String::new(),
        built_before_input_confirmation: false,
        request_id: 7,
        nars: vec![UploadedNar {
            store_path: "/nix/store/a-x".into(),
            data: bytes::Bytes::from_static(b"zstd"),
            metadata: NarUploadMetadata {
                file_hash: "sha256:f".into(),
                file_size: 4,
                nar_size: 8,
                nar_hash: "sha256:n".into(),
                references: vec!["/nix/store/b-y".into()],
                deriver: None,
                ca: None,
                multipart: None,
            },
        }],
    };
    let results = ServerMessage::UploadPathResults {
        request_id: 7,
        rejected: vec![("/nix/store/a-x".into(), "bad hash".into())],
    };

    assert_eq!(
        from_bytes::<ClientMessage>(to_bytes(&upload, since).unwrap(), since).unwrap(),
        upload
    );
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&results, since).unwrap(), since).unwrap(),
        results
    );
    assert!(matches!(
        to_bytes(&upload, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
    assert!(matches!(
        to_bytes(&results, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
    assert_eq!(upload.job_id(), Some("build:b"));
    assert_eq!(upload.variant_name(), "UploadOutputs");
    assert_eq!(results.variant_name(), "UploadPathResults");
    assert!(WireMessage::is_bulk(&upload));
}

#[test]
fn build_spec_closure_fields_round_trip_at_job_limits_version_and_are_dropped_below() {
    use crate::JOB_LIMITS_SINCE;
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::{BuildSpec, CachedPath, InlineDrvFile};

    let spec = BuildSpec {
        drv_path: "/nix/store/a.drv".into(),
        drv_bytes: Some(b"Derive([])".to_vec()),
        missing_input_paths: vec![CachedPath {
            path: "/nix/store/b-in".into(),
            ..Default::default()
        }],
        missing_drv_files: vec![InlineDrvFile {
            path: "/nix/store/c.drv".into(),
            drv_bytes: b"Derive([c])".to_vec(),
        }],
        ..Default::default()
    };
    let at = |version| from_bytes::<BuildSpec>(to_bytes(&spec, version).unwrap(), version).unwrap();

    assert_eq!(at(JOB_LIMITS_SINCE), spec);
    let old = at(JOB_LIMITS_SINCE - 1);
    assert_eq!(old.drv_bytes, None);
    assert!(old.missing_input_paths.is_empty());
    assert!(old.missing_drv_files.is_empty());
}

#[test]
fn compile_cache_fields_round_trip_at_v80_and_default_at_v79() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::types::{BuildSpec, CompileCache, JobUpdateKind};

    let spec = BuildSpec {
        compile_cache: Some(CompileCache {
            read_folder_names: vec!["pr1".into(), "main".into()],
            save_folder: Some("pr1".into()),
            incremental: true,
        }),
        ..Default::default()
    };
    let report = |used_compile_cache| JobUpdateKind::BuildOutput {
        build_id: "b".into(),
        outputs: vec![],
        metrics: None,
        substituted: false,
        used_compile_cache,
    };
    let spec_at =
        |version| from_bytes::<BuildSpec>(to_bytes(&spec, version).unwrap(), version).unwrap();
    let report_at = |version| {
        from_bytes::<JobUpdateKind>(to_bytes(&report(true), version).unwrap(), version).unwrap()
    };

    assert_eq!(spec_at(80), spec);
    assert_eq!(spec_at(79), BuildSpec::default());
    assert_eq!(report_at(80), report(true));
    assert_eq!(report_at(79), report(false));
}

#[test]
fn inputs_committed_round_trips_and_uncommitted_input_paths_is_dropped_below_job_limits_version() {
    use crate::JOB_LIMITS_SINCE;
    use crate::codec::{EncodeError, from_bytes, to_bytes};
    use crate::messages::ServerMessage;
    use crate::types::{BuildJob, CachedPath, Job, JobPhase};

    let since = JOB_LIMITS_SINCE;
    let committed = ServerMessage::InputsCommitted {
        job_id: "build:b".into(),
        paths: vec![CachedPath {
            path: "/nix/store/a-x".into(),
            ..Default::default()
        }],
    };
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&committed, since).unwrap(), since).unwrap(),
        committed
    );
    assert!(matches!(
        to_bytes(&committed, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
    assert_eq!(committed.job_id(), Some("build:b"));
    assert_eq!(committed.variant_name(), "InputsCommitted");

    let assign = ServerMessage::AssignJob {
        job_id: "build:b".into(),
        assignment_id: "a".into(),
        job: Job::Build(BuildJob {
            build: Default::default(),
            requirement: Default::default(),
        }),
        cluster: None,
        ssh_key: None,
        ssh_host_keys: Vec::new(),
        https_git_credentials: Vec::new(),
        uncommitted_input_paths: vec!["/nix/store/a-x".into()],
        git_credential_scope: None,
    };
    let paths_at =
        |version| match from_bytes::<ServerMessage>(to_bytes(&assign, version).unwrap(), version)
            .unwrap()
        {
            ServerMessage::AssignJob {
                uncommitted_input_paths,
                ..
            } => uncommitted_input_paths,
            other => panic!("unexpected {other:?}"),
        };
    assert_eq!(paths_at(since), vec!["/nix/store/a-x".to_string()]);
    assert!(paths_at(since - 1).is_empty());

    assert_eq!(
        JobPhase::from_i16(JobPhase::LastInputCommitWait.as_i16()),
        Some(JobPhase::LastInputCommitWait)
    );
}

#[test]
fn the_encoded_size_of_a_filled_build_job_is_its_encoded_length() {
    use crate::codec::{Proto, to_bytes};
    use crate::messages::PROTO_VERSIONS;
    use crate::types::{
        BuildJob, BuildRequirement, BuildSpec, BuildSpecKind, CachedPath, DerivationOutput,
        InlineDrvFile, Realisation,
    };

    let job = BuildJob {
        build: BuildSpec {
            build_id: "build".into(),
            drv_path: "/nix/store/a-a.drv".into(),
            kind: BuildSpecKind::Substitute,
            outputs: vec![DerivationOutput {
                name: "out".into(),
                path: "/nix/store/a-a".into(),
            }],
            timeout_secs: Some(3_600),
            input_realisations: vec![Realisation {
                drv_path: "/nix/store/b-b.drv".into(),
                output: "out".into(),
                path: "/nix/store/b-b".into(),
            }],
            drv_bytes: Some(vec![b'D'; 5_000]),
            missing_input_paths: vec![CachedPath {
                path: "/nix/store/b-b".into(),
                cached: true,
                nar_size: Some(1 << 40),
                url: Some("https://cache/b.nar?token=secret".to_owned().into()),
                references: Some(vec!["/nix/store/c-c".into()]),
                ..Default::default()
            }],
            missing_drv_files: vec![
                InlineDrvFile {
                    path: "/nix/store/b-b.drv".into(),
                    drv_bytes: vec![b'B'; 300],
                };
                3
            ],
            ..Default::default()
        },
        requirement: BuildRequirement {
            architecture: "x86_64-linux".into(),
            required_features: vec!["kvm".into()],
        },
    };

    for version in PROTO_VERSIONS {
        assert_eq!(
            job.encoded_size(version),
            to_bytes(&job, version).map(|bytes| bytes.len()),
            "version {version}"
        );
    }
}

fn hash_only_compute_job() -> crate::types::Job {
    use crate::types::{BuildSpec, BuildSpecKind, ComputeJob, ComputeStep, HashAlgorithm, Job};

    Job::Compute(ComputeJob {
        build: BuildSpec {
            build_id: "b".into(),
            kind: BuildSpecKind::Download,
            ..Default::default()
        },
        requirement: Default::default(),
        steps: vec![
            ComputeStep::HashNarOutputs(HashAlgorithm::ALL.to_vec()),
            ComputeStep::HashOutputFiles(vec![HashAlgorithm::Sha1]),
        ]
        .into(),
    })
}

#[test]
fn compute_job_round_trips_at_78() {
    use crate::JOB_COMPUTE_SINCE;
    use crate::codec::{Proto, from_bytes, to_bytes};
    use crate::types::Job;

    let job = hash_only_compute_job();
    let since = JOB_COMPUTE_SINCE;
    let bytes = to_bytes(&job, since).unwrap();
    assert_eq!(job.encoded_size(since), Ok(bytes.len()));
    assert_eq!(from_bytes::<Job>(bytes, since).unwrap(), job);
}

#[test]
fn hash_steps_need_protocol_80_and_build_steps_run_on_every_protocol() {
    use crate::types::{BuildJob, ComputeJob, Job};
    use crate::{JOB_COMPUTE_SINCE, SBOM_COLLECTION_SINCE};

    let Job::Compute(hash_job) = hash_only_compute_job() else {
        panic!("the helper builds a compute job");
    };
    let build_job = ComputeJob::from(BuildJob {
        build: Default::default(),
        requirement: Default::default(),
    });

    assert!(hash_job.supports_protocol(SBOM_COLLECTION_SINCE));
    assert!(!hash_job.supports_protocol(SBOM_COLLECTION_SINCE - 1));
    assert!(build_job.supports_protocol(JOB_COMPUTE_SINCE - 1));
}

#[test]
fn a_version_79_worker_gets_no_sbom_steps() {
    use crate::PROTO_VERSIONS;
    use crate::types::{ComputeStep, FlakeStep};

    assert_eq!(
        ComputeStep::ReadOutputFiles(vec!["*.lock".into()]).min_worker_version(),
        80
    );
    assert_eq!(
        FlakeStep::EvaluateDependencyDescriptions(Default::default()).min_worker_version(),
        80
    );
    assert_eq!(
        ComputeStep::HashNarOutputs(Default::default()).min_worker_version(),
        80
    );
    assert_eq!(
        ComputeStep::HashOutputFiles(Default::default()).min_worker_version(),
        80
    );
    assert_eq!(ComputeStep::Build.min_worker_version(), 78);
    assert_eq!(
        FlakeStep::EvaluateFlake.min_worker_version(),
        PROTO_VERSIONS.start().to_owned()
    );
}

#[test]
fn an_output_file_report_exposes_its_store_path_for_rewriting() {
    use crate::types::{OutputFile, OutputFileReport, StepResult};

    let report = |store_path: &str| {
        StepResult::OutputFiles(vec![OutputFileReport {
            store_path: store_path.into(),
            files: vec![OutputFile {
                path: "bin/x".into(),
                interpreter: Some("/nix/store/b-bash".into()),
                ..Default::default()
            }],
            linked_store_paths: vec!["/nix/store/c-lock".into()],
            ..Default::default()
        }])
    };
    let mut result = report("/nix/store/a-x");

    for path in result.iter_store_paths_mut() {
        *path = "/nix/store/z-x".into();
    }

    assert_eq!(result, report("/nix/store/z-x"));
}

#[test]
fn workers_keep_package_descriptions_until_the_server_saved_them() {
    use crate::types::JobUpdateKind;

    assert!(JobUpdateKind::SbomEvalReport(vec![]).needs_acknowledgement());
}

#[test]
fn compute_job_is_refused_below_78() {
    use crate::JOB_COMPUTE_SINCE;
    use crate::codec::{EncodeError, to_bytes};

    assert!(matches!(
        to_bytes(&hash_only_compute_job(), JOB_COMPUTE_SINCE - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
}

#[test]
fn build_job_converts_to_prefetch_build_upload() {
    use crate::types::{BuildJob, ComputeJob, ComputeStep, Job, JobKind};

    let job = BuildJob {
        build: Default::default(),
        requirement: Default::default(),
    };
    let compute = ComputeJob::from(job.clone());

    assert_eq!(
        compute.steps,
        vec![
            ComputeStep::Prefetch,
            ComputeStep::Build,
            ComputeStep::Upload
        ]
    );
    assert_eq!(compute.build, job.build);
    assert_eq!(Job::Compute(compute).worker_kind(), JobKind::Build);
}

#[test]
fn output_hashes_round_trip() {
    use crate::JOB_COMPUTE_SINCE;
    use crate::codec::{DecodeError, EncodeError, from_bytes, to_bytes};
    use crate::types::{
        FileHash, HashAlgorithm, HashValue, JobUpdateKind, OutputPathHashes, StepResult,
    };

    let update = JobUpdateKind::StepResult(StepResult::OutputHashes(vec![OutputPathHashes {
        store_path: "/nix/store/a-x".into(),
        nar_hash: "sha256:00".into(),
        nar: vec![HashValue {
            algorithm: HashAlgorithm::Sha384,
            hex: "ab".into(),
        }],
        files: vec![FileHash {
            path: "bin/x".into(),
            hashes: vec![HashValue {
                algorithm: HashAlgorithm::Md5,
                hex: "cd".into(),
            }],
        }],
        complete_file_algorithms: vec![HashAlgorithm::Md5],
        skipped_non_utf8_files: 2,
    }]));
    let since = JOB_COMPUTE_SINCE;

    assert_eq!(
        from_bytes::<JobUpdateKind>(to_bytes(&update, since).unwrap(), since).unwrap(),
        update
    );
    assert!(matches!(
        to_bytes(&update, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
    assert!(matches!(
        from_bytes::<HashAlgorithm>(bytes::Bytes::from_static(&[5]), since),
        Err(DecodeError::UnknownVariant { tag: 5, .. })
    ));
}

fn proxy_client_messages() -> [crate::messages::ClientMessage; 2] {
    use crate::messages::ClientMessage;
    use crate::types::{ExecInventory, GradientCapabilities, VmKind, WorkerListEntry};

    [
        ClientMessage::SupportedVmKinds {
            kinds: vec![VmKind {
                architectures: vec!["x86_64-linux".into()],
                system_features: vec!["kvm".into()],
                capabilities: GradientCapabilities {
                    build: true,
                    exec: true,
                    ..Default::default()
                },
                cores: 8,
                ram_mb: 16_384,
                slots: 4,
                exec: Some(ExecInventory {
                    labels: vec!["large".into()],
                    ..Default::default()
                }),
            }],
        },
        ClientMessage::AddedWorkers {
            workers: vec![WorkerListEntry {
                worker_id: "w1".into(),
                display_name: "vm-1".into(),
                wants_signin: true,
            }],
        },
    ]
}

fn proxy_server_messages() -> [crate::messages::ServerMessage; 2] {
    use crate::messages::ServerMessage;
    use crate::types::{JobTotals, WorkerAnswer};

    let totals = JobTotals {
        jobs: 3,
        exec_jobs: 1,
        core_seconds: 120,
        millicores: 4_000,
        ram_mb: 8_192,
    };

    [
        ServerMessage::WorkerDecision {
            answers: vec![
                (
                    "w1".into(),
                    WorkerAnswer::Accepted {
                        sign_in_token: Some("token-value".into()),
                    },
                ),
                (
                    "w2".into(),
                    WorkerAnswer::Refused {
                        reason: "limit reached".into(),
                    },
                ),
            ],
        },
        ServerMessage::QueuedAndRunningWork {
            queued: vec![("x86_64-linux".into(), totals)],
            running: vec![("w1".into(), totals)],
            queued_by_job_size: vec![],
        },
    ]
}

#[test]
fn queued_work_by_job_size_is_dropped_for_a_peer_before_version_81() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::ServerMessage;
    use crate::types::{JobSizeTotals, JobTotals};

    let totals = JobTotals {
        jobs: 2,
        ..Default::default()
    };
    let report = |queued_by_job_size| ServerMessage::QueuedAndRunningWork {
        queued: vec![("x86_64-linux".into(), totals)],
        running: vec![],
        queued_by_job_size,
    };
    let by_job_size = vec![JobSizeTotals {
        architecture: "x86_64-linux".into(),
        max_job_cores: 4,
        job_ram_mb: 8_192,
        totals,
    }];
    let received_at = |version| {
        let bytes = to_bytes(&report(by_job_size.clone()), version).unwrap();
        from_bytes::<ServerMessage>(bytes, version).unwrap()
    };

    assert_eq!(received_at(81), report(by_job_size.clone()));
    assert_eq!(received_at(80), report(vec![]));
}

#[test]
fn proxy_messages_round_trip_at_version_79() {
    use crate::codec::{from_bytes, to_bytes};
    use crate::messages::{ClientMessage, JOB_PROXY_WORKERS_TOTALS_SINCE, ServerMessage};

    let since = JOB_PROXY_WORKERS_TOTALS_SINCE;
    for message in proxy_client_messages() {
        let bytes = to_bytes(&message, since).unwrap();
        assert_eq!(from_bytes::<ClientMessage>(bytes, since).unwrap(), message);
    }
    for message in proxy_server_messages() {
        let bytes = to_bytes(&message, since).unwrap();
        assert_eq!(from_bytes::<ServerMessage>(bytes, since).unwrap(), message);
    }
}

#[test]
fn proxy_messages_are_refused_for_version_78() {
    use crate::codec::to_bytes;
    use crate::messages::JOB_PROXY_WORKERS_TOTALS_SINCE;

    let before = JOB_PROXY_WORKERS_TOTALS_SINCE - 1;
    for message in proxy_client_messages() {
        assert!(to_bytes(&message, before).is_err(), "{message:?}");
    }
    for message in proxy_server_messages() {
        assert!(to_bytes(&message, before).is_err(), "{message:?}");
    }
}

#[test]
fn debug_output_hides_the_sign_in_token() {
    use crate::messages::ServerMessage;
    use crate::session::frame::Redacted;
    use crate::types::WorkerAnswer;

    let [decision, _] = proxy_server_messages();
    assert!(!format!("{:?}", Redacted(&decision)).contains("token-value"));
    assert!(decision.carries_secret());

    let refused = WorkerAnswer::Refused {
        reason: "limit reached".into(),
    };
    let without_token = WorkerAnswer::Accepted {
        sign_in_token: None,
    };
    for answer in [refused, without_token] {
        let decision = ServerMessage::WorkerDecision {
            answers: vec![("w1".into(), answer)],
        };
        assert!(!decision.carries_secret(), "{decision:?}");
    }
}

#[test]
fn job_totals_sum_saturates() {
    use crate::types::JobTotals;

    let full = JobTotals {
        jobs: u32::MAX,
        core_seconds: u64::MAX,
        ..Default::default()
    };
    let one = JobTotals {
        jobs: 1,
        exec_jobs: 1,
        core_seconds: 1,
        millicores: 1,
        ram_mb: 1,
    };

    let sum: JobTotals = [full, one].into_iter().sum();

    assert_eq!(
        sum,
        JobTotals {
            jobs: u32::MAX,
            exec_jobs: 1,
            core_seconds: u64::MAX,
            millicores: 1,
            ram_mb: 1,
        }
    );
}

#[test]
fn early_input_download_messages_round_trip_and_are_refused_below_their_version() {
    use crate::codec::{EncodeError, from_bytes, to_bytes};
    use crate::messages::{ClientMessage, EARLY_INPUT_DOWNLOADS_SINCE, ServerMessage};

    let since = EARLY_INPUT_DOWNLOADS_SINCE;
    let request = ServerMessage::DownloadPendingInputs {
        download_id: "early-inputs-1".into(),
        build: Default::default(),
        pending_input_paths: vec!["/nix/store/a-x".into()],
    };
    assert_eq!(
        from_bytes::<ServerMessage>(to_bytes(&request, since).unwrap(), since).unwrap(),
        request
    );
    assert!(matches!(
        to_bytes(&request, since - 1),
        Err(EncodeError::NewerThanPeer { .. })
    ));
    for reply in [
        ClientMessage::EarlyInputsDownloaded {
            download_id: "early-inputs-1".into(),
        },
        ClientMessage::CancelNarTransfer {
            job_id: "early-inputs-1".into(),
            store_path: "/nix/store/a-x".into(),
        },
        ClientMessage::EarlyInputsDropped {
            download_id: "early-inputs-1".into(),
        },
    ] {
        assert_eq!(
            from_bytes::<ClientMessage>(to_bytes(&reply, since).unwrap(), since).unwrap(),
            reply
        );
        assert!(matches!(
            to_bytes(&reply, since - 1),
            Err(EncodeError::NewerThanPeer { .. })
        ));
    }
}
