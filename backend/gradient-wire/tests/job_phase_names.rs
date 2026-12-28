/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_wire::types::JobPhase;

#[test]
fn a_retired_code_keeps_its_historical_name() {
    assert_eq!(JobPhase::name_of(9), "substitute_passthrough");
}

#[test]
fn a_code_never_assigned_is_unknown() {
    assert_eq!(JobPhase::name_of(99), "unknown_99");
}

#[test]
fn every_phase_round_trips_through_its_own_code() {
    let mut codes: Vec<i16> = JobPhase::ALL.iter().map(|p| p.as_i16()).collect();
    for phase in JobPhase::ALL {
        assert_eq!(JobPhase::from_i16(phase.as_i16()), Some(phase));
    }

    codes.sort_unstable();
    codes.dedup();
    assert_eq!(codes.len(), JobPhase::ALL.len());
}

#[test]
fn an_older_server_receives_the_parts_of_a_fetch_or_upload_as_phases_it_knows() {
    for (phase, known) in [
        (JobPhase::CommitDownload, JobPhase::NarFetch),
        (JobPhase::WriteSourcePath, JobPhase::NarImport),
        (JobPhase::LoadFlakeInputs, JobPhase::Prefetch),
        (JobPhase::NarCompress, JobPhase::Compress),
        (JobPhase::SendingNarBytes, JobPhase::NarPush),
        (JobPhase::NarStoreWait, JobPhase::UploadWait),
    ] {
        let received = |version| {
            let encoded = gradient_wire::codec::to_bytes(&phase, version).unwrap();
            gradient_wire::codec::from_bytes::<JobPhase>(encoded, version).unwrap()
        };

        assert_eq!(received(80), phase);
        assert_eq!(received(79), known);
        assert_eq!(received(*gradient_wire::PROTO_VERSIONS.start()), known);
    }
}

#[test]
fn every_phase_encodes_for_every_supported_peer() {
    for version in gradient_wire::PROTO_VERSIONS {
        for phase in JobPhase::ALL {
            let encoded = gradient_wire::codec::to_bytes(&phase, version);
            if phase == JobPhase::LastInputCommitWait && version < gradient_wire::JOB_LIMITS_SINCE {
                assert!(encoded.is_err(), "{phase:?} at protocol {version}");
            } else {
                assert!(encoded.is_ok(), "{phase:?} at protocol {version}");
            }
        }
    }
}
