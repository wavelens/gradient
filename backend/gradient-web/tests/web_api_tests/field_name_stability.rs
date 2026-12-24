/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::events::{
    Envelope, Event, build, cache, evaluation, exec_job, graph, proto, vm, worker,
};
use gradient_types::ids::{
    BuildJobId, CacheId, DerivationBuildId, EvaluationId, ExecJobId, ProjectId,
};
use gradient_web::api_spec::api_spec;
use serde_json::Value;
use std::collections::BTreeSet;

fn assert_event_has_expected_fields(event: impl Into<Event>, name: &str, fields: &[&str]) {
    let json = Envelope::now(event.into()).to_json();
    assert_eq!(json["event"], name);
    assert!(json["at"].is_string(), "{name} has no time in `at`");
    let missing: Vec<_> = fields
        .iter()
        .filter(|field| json["content"].get(**field).is_none())
        .collect();
    assert!(missing.is_empty(), "{name} lost the fields {missing:?}");
}

#[test]
fn events_keep_the_field_names_outside_clients_read() {
    assert_event_has_expected_fields(
        evaluation::Reported::default(),
        "evaluation.queued",
        &["evaluation_id", "status", "repository", "project", "task"],
    );
    assert_event_has_expected_fields(
        build::Reported::default(),
        "build.created",
        &["build_id", "status", "evaluation_id", "derivation_build"],
    );
    assert_event_has_expected_fields(
        build::StatusChanged {
            build_id: BuildJobId::now_v7(),
            derivation_build: DerivationBuildId::now_v7(),
            evaluation_id: EvaluationId::now_v7(),
            status: 1,
        },
        "build.status_changed",
        &["build_id", "status", "evaluation_id", "derivation_build"],
    );
    assert_event_has_expected_fields(
        worker::Connected {
            worker_id: "worker".into(),
            projects: vec![],
        },
        "worker.connected",
        &["worker_id"],
    );
    assert_event_has_expected_fields(
        worker::Disconnected {
            worker_id: "worker".into(),
        },
        "worker.disconnected",
        &["worker_id"],
    );
    assert_event_has_expected_fields(
        worker::JobDispatched {
            job_key: "build:1".into(),
            project: ProjectId::now_v7(),
            worker_id: "worker".into(),
            kind: 1,
            score: 1.0,
            build_id: Some(DerivationBuildId::now_v7()),
            evaluation_id: EvaluationId::now_v7(),
        },
        "worker.job_dispatched",
        &["worker_id", "evaluation_id", "build_id", "score"],
    );
    let message = proto::Message {
        direction: proto::Direction::Server,
        worker_id: "worker".into(),
        message: "NarPush".into(),
        job_id: Some("build:1".into()),
        len: Some(1),
    };
    assert_eq!(
        Event::from(message.clone()).content()["direction"],
        "server"
    );
    assert_event_has_expected_fields(
        message,
        "proto.server.nar_push",
        &["worker_id", "direction", "len", "job_id"],
    );
    assert_event_has_expected_fields(
        graph::Requeued { requeued: 1 },
        "graph.requeued",
        &["requeued"],
    );
    assert_event_has_expected_fields(
        cache::NarSigned {
            cache: CacheId::now_v7(),
            hash: "hash".into(),
            dispatched_job: None,
        },
        "cache.nar.signed",
        &["cache", "hash"],
    );
    assert_event_has_expected_fields(
        vm::StateChanged {
            worker_id: "worker".into(),
            vm: "vm".into(),
            state: vm::VmState::Running,
            exec_job: Some(ExecJobId::now_v7()),
        },
        "vm.state",
        &["worker_id", "vm", "state", "exec_job"],
    );
    assert_event_has_expected_fields(
        exec_job::Reported {
            status: 0,
            ..Default::default()
        },
        "exec_job.queued",
        &["job", "evaluation", "entry_point_name"],
    );
}

#[test]
fn status_numbers_keep_their_meaning() {
    let evaluation = |status: i16| {
        Event::from(evaluation::Reported {
            status,
            ..Default::default()
        })
        .content()["status_name"]
            .clone()
    };
    let build = |status: i16| {
        Event::from(build::Reported {
            status,
            ..Default::default()
        })
        .content()["status_name"]
            .clone()
    };

    assert_eq!(
        (0..9).map(evaluation).collect::<Vec<_>>(),
        [
            "queued",
            "evaluating_flake",
            "evaluating_derivation",
            "building",
            "waiting",
            "completed",
            "failed",
            "aborted",
            "fetching",
        ]
    );
    assert_eq!(
        (0..11).map(build).collect::<Vec<_>>(),
        [
            "created",
            "queued",
            "building",
            "completed",
            "failed_permanent",
            "aborted",
            "dependency_failed",
            "substituted",
            "failed_transient",
            "failed_timeout",
            "skipped",
        ]
    );
}

fn resolved_schemas<'a>(spec: &'a Value, schema: &'a Value) -> Vec<&'a Value> {
    if let Some(reference) = schema["$ref"].as_str() {
        let target = spec
            .pointer(reference.trim_start_matches('#'))
            .expect("the reference points into the document");
        return resolved_schemas(spec, target);
    }
    let mut schemas = vec![schema];
    for key in ["allOf", "oneOf"] {
        for part in schema[key].as_array().into_iter().flatten() {
            schemas.extend(resolved_schemas(spec, part));
        }
    }
    schemas
}

fn get_route_response_property_names(spec: &Value, route: &str, path: &[&str]) -> BTreeSet<String> {
    let answer =
        &spec["paths"][route]["get"]["responses"]["200"]["content"]["application/json"]["schema"];
    let mut schemas = resolved_schemas(spec, answer);
    for step in path {
        schemas = schemas
            .into_iter()
            .map(|schema| match *step {
                "[]" => &schema["items"],
                property => &schema["properties"][property],
            })
            .filter(|schema| !schema.is_null())
            .flat_map(|schema| resolved_schemas(spec, schema))
            .collect();
    }
    schemas
        .into_iter()
        .filter_map(|schema| schema["properties"].as_object())
        .flat_map(|properties| properties.keys().cloned())
        .collect()
}

#[test]
fn answers_keep_the_field_names_outside_clients_read() {
    let spec = serde_json::to_value(api_spec().unwrap()).unwrap();
    let expected: [(&str, &[&str], &[&str]); 7] = [
        (
            "/api/v1/caches",
            &["message", "items", "[]"],
            &["id", "name", "display_name"],
        ),
        (
            "/api/v1/projects",
            &["message", "items", "[]"],
            &["id", "name", "display_name"],
        ),
        (
            "/api/v1/projects/{project}/workers",
            &["message", "[]"],
            &["worker_id", "display_name"],
        ),
        (
            "/api/v1/evals/{evaluation}",
            &["message"],
            &["id", "repository"],
        ),
        (
            "/api/v1/board/jobs/dispatched",
            &["message", "jobs", "[]"],
            &["build_id", "evaluation_id", "worker_id", "score"],
        ),
        (
            "/api/v1/board/workers",
            &["message", "[]"],
            &["id", "cpu_usage_pct"],
        ),
        (
            "/api/v1/board/network",
            &["message", "workers", "[]"],
            &["worker_id", "upload_speed_mbps", "download_speed_mbps"],
        ),
    ];

    for (route, path, fields) in expected {
        let names = get_route_response_property_names(&spec, route, path);
        let missing: Vec<_> = fields
            .iter()
            .filter(|field| !names.contains(**field))
            .collect();
        assert!(
            missing.is_empty(),
            "{route} lost the fields {missing:?}, found {names:?}"
        );
    }
}
