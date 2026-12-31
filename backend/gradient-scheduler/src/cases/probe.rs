/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use gradient_core::upstream::UpstreamQueryLimits;
use gradient_entity::UnresolvableProjectMapping;
use gradient_entity::build::BuildStatus;
use gradient_entity::cache_upstream::{self, CacheUpstreamKind};
use gradient_entity::derivation_build;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::evaluation_message::MessageLevel;
use gradient_entity::ids::{CacheId, CacheUpstreamId, EvaluationId};
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_fixtures::shape::{Shape, shape};

use crate::probe::{
    MAX_SINGLE_BUILD_UPSTREAM_HIT_WRITE_FAILURES, PROBE_IN_FLIGHT, PROBE_RETRY_BASE_DELAY,
};

use super::{
    A, A_DEV, A_OUT, A1, A1_OUT, A2, A2_OUT, A3, A3_OUT, B, B_OUT, C, C_OUT, CacheRequestCounts, D,
    D_OUT, N, N_OUT, S, S_OUT, SchedulerCase, UpstreamServer, UpstreamTally, attr_of,
    planned_targets, w_build,
};

const W1: &str = "w1";
const PROBE_SOURCE: &str = "upstream-probe";
const PROBE_SAVE_TIMEOUT: Duration = Duration::from_secs(60);

#[tokio::test]
async fn p01_planning_keeps_wanted_unprobed_builds_and_drops_stubs_and_cached_outputs() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    let given = shape()
        .evaluation(e1)
        .derivation(A)
        .inputs_recorded()
        .entry_point(&attr_of(A))
        .job()
        .output(A_OUT)
        .depends_on(B)
        .depends_on(S)
        .derivation(B)
        .inputs_recorded()
        .job()
        .output(B_OUT)
        .cached_output(B)
        .build_status(BuildStatus::Skipped)
        .derivation(S)
        .build_status(BuildStatus::Skipped)
        .derivation(N)
        .inputs_recorded()
        .job()
        .output(N_OUT)
        .build_status(BuildStatus::Skipped)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;
    let (b, s, n) = (
        case.db.id_of(B).await,
        case.db.id_of(S).await,
        case.db.id_of(N).await,
    );

    let plan = case.plan_probes(&[A, B, S, N]).await;
    assert_eq!(
        planned_targets(&plan),
        targets(&[(e1, &[A_OUT])]),
        "after 1: result.targets"
    );
    assert!(plan.asked.contains(&b), "after 1: result.asked contains B");
    for (path, id) in [(S, s), (N, n)] {
        assert!(
            !plan.asked.contains(&id) && !plan.owners.values().flatten().any(|o| *o == id),
            "after 1: {path} in no set"
        );
    }
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn p02_dependencies_are_asked_in_the_same_pass_unless_answered_or_cache_available() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    let given = shape()
        .evaluation(e1)
        .derivation(A)
        .inputs_recorded()
        .entry_point(&attr_of(A))
        .job()
        .output(A_OUT)
        .depends_on(B)
        .depends_on(C)
        .depends_on(D)
        .derivation(B)
        .inputs_recorded()
        .job()
        .output(B_OUT)
        .build_status(BuildStatus::Skipped)
        .derivation(C)
        .inputs_recorded()
        .job()
        .output(C_OUT)
        .probed()
        .build_status(BuildStatus::Skipped)
        .derivation(D)
        .inputs_recorded()
        .job()
        .output(D_OUT)
        .probed()
        .cache_available()
        .build_status(BuildStatus::Skipped)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_pass_requesting(&[A]).await;
    assert_eq!(
        u1.tally().await.narinfo_lookups,
        2,
        "after 1: A_OUT and B_OUT asked, C_OUT and D_OUT not"
    );
    assert!(case.sb(B).await.probed, "after 1: sb(B).probed");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn p03_a_signed_hit_on_every_output_makes_the_build_a_passthrough() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.hit(A_OUT, "a", &[]).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .entry_point(&attr_of(A))
        .job()
        .output(A_OUT)
        .build_status(BuildStatus::Created)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_round(&[A]).await;
    let output = case.output_of(A, "out").await;
    assert_eq!(
        (
            output.external_url.is_some(),
            output.nar_hash.is_some(),
            output.file_hash.is_some(),
            output.file_size.is_some(),
            output.references.as_deref(),
        ),
        (true, true, true, true, Some("")),
        "after 1: output(A, out)"
    );
    let upstreams = case.db.rows::<cache_upstream::Entity>().await;
    assert_eq!(
        output.verified_by_upstream,
        upstreams.first().map(|u| u.id),
        "after 1: output(A, out).verified_by_upstream"
    );
    assert_eq!(
        build_state(&case.sb(A).await),
        (true, true, BuildStatus::Queued),
        "after 1: sb(A) {{probed, cache_available, status}}"
    );
    assert_eq!(
        case.upstream_metrics().await,
        vec![tally(&u1, 1, 1, 0)],
        "after 1: upstream_metric(U1.url)"
    );
    case.check("step 1").await;

    case.admit_startable_moves().await;
    let key = case.key(A).await;
    assert_eq!(
        case.pending_build_job(&key).await.map(|j| j.substitute),
        Some(true),
        "after 2: pending(build:A) as Substitute"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn p04_a_404_from_every_upstream_is_a_final_miss() {
    let e1 = EvaluationId::now_v7();
    let (u1, u2) = (UpstreamServer::start().await, UpstreamServer::start().await);
    for upstream in [&u1, &u2] {
        upstream.miss(A_OUT).await;
        upstream.miss(B_OUT).await;
    }
    let given = unprobed_chain(e1)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true)
        .http_upstream(&u2, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_pass_requesting(&[A]).await;
    let shared_a = case.sb(A).await;
    assert_eq!(
        (build_state(&shared_a), shared_a.blocking_deps),
        ((true, false, BuildStatus::Created), 1),
        "after 1: sb(A)"
    );
    let shared_b = case.sb(B).await;
    assert_eq!(
        (shared_b.wanted, shared_b.probed, shared_b.status),
        (true, true, BuildStatus::Queued),
        "after 1: sb(B)"
    );
    assert_eq!(
        case.upstream_metrics().await,
        sorted_tallies(vec![tally(&u1, 2, 0, 2), tally(&u2, 2, 0, 2)]),
        "after 1: upstream_metric of U1 and U2"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn p05_a_silent_upstream_keeps_the_build_unanswered_and_warns_once() {
    let e1 = EvaluationId::now_v7();
    let (u1, u2) = (UpstreamServer::start().await, UpstreamServer::start().await);
    u1.miss(A_OUT).await;
    u1.miss(B_OUT).await;
    u2.silent(A_OUT).await;
    u2.silent(B_OUT).await;
    let given = unprobed_chain(e1)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true)
        .http_upstream(&u2, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_round(&[A]).await;
    let shared = case.sb(A).await;
    assert_eq!(
        (shared.probed, shared.cache_available),
        (false, false),
        "after 1: sb(A)"
    );
    let messages = case.messages(e1).await;
    assert!(
        matches!(messages.as_slice(), [m] if m.level == MessageLevel::Warning
            && m.source.as_deref() == Some(PROBE_SOURCE)
            && m.message.contains(&u2.url())),
        "after 1: evaluation_message(E1) == [{{Warning, upstream-probe, U2.url}}], got {messages:?}"
    );
    case.check("step 1").await;

    case.probe_round(&[A]).await;
    assert!(!case.sb(A).await.probed, "after 2: sb(A).probed");
    assert_eq!(
        case.messages(e1).await.len(),
        1,
        "after 2: evaluation_message(E1) still a single row"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn p06_an_error_is_no_answer_and_an_unsigned_or_wrongly_signed_narinfo_is_a_miss() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.error(A1_OUT).await;
    u1.unsigned(A2_OUT, "a2").await;
    u1.wrongly_signed(A3_OUT, "a3").await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A1, A1_OUT)
        .unprobed(A2, A2_OUT)
        .unprobed(A3, A3_OUT)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_round(&[A1, A2, A3]).await;
    assert!(!case.sb(A1).await.probed, "after 1: sb(A1).probed");
    for path in [A2, A3] {
        let shared = case.sb(path).await;
        assert_eq!(
            (shared.probed, shared.cache_available),
            (true, false),
            "after 1: sb({path})"
        );
    }
    assert_eq!(
        case.output_of(A3, "out").await.external_url,
        None,
        "after 1: output(A3, out).external_url"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn p07_a_project_without_a_candidate_upstream_gets_a_final_miss_at_once() {
    let e1 = EvaluationId::now_v7();
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT);
    let case = SchedulerCase::start(given).await;

    case.plan_probes(&[A]).await;
    case.probe_round(&[A]).await;
    assert_eq!(
        build_state(&case.sb(A).await),
        (true, false, BuildStatus::Queued),
        "after 1: sb(A) {{probed, cache_available, status}}"
    );
    assert_eq!(
        case.upstream_metrics().await,
        vec![],
        "after 1: no upstream_metric rows"
    );
    assert_eq!(
        case.messages(e1).await,
        vec![],
        "after 1: no evaluation_message"
    );
    case.check("step 1").await;

    case.connect(W1, w_build()).await;
    case.refresh_waiting_state().await;
    let evaluation = case.evaluation(e1).await;
    assert_eq!(
        (evaluation.status, evaluation.waiting_reason),
        (EvaluationStatus::Building, None),
        "after 2: evaluation(E1)"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn p09_write_only_inactive_and_non_http_upstreams_are_not_asked() {
    let e1 = EvaluationId::now_v7();
    let (u1, u2, u3, u4) = (
        UpstreamServer::start().await,
        UpstreamServer::start().await,
        UpstreamServer::start().await,
        UpstreamServer::start().await,
    );
    for upstream in [&u1, &u2, &u3, &u4] {
        upstream.miss(A_OUT).await;
    }
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::WriteOnly, true)
        .http_upstream(&u2, CacheSubscriptionMode::ReadWrite, false)
        .upstream(
            CacheUpstreamId::now_v7(),
            &u3.url(),
            &u3.public_key,
            CacheUpstreamKind::GradientProto,
            CacheSubscriptionMode::ReadWrite,
            true,
        )
        .http_upstream(&u4, CacheSubscriptionMode::ReadOnly, true);
    let case = SchedulerCase::start(given).await;

    case.probe_round(&[A]).await;
    let asked: Vec<String> = case
        .upstream_metrics()
        .await
        .into_iter()
        .map(|t| t.url)
        .collect();
    assert_eq!(
        asked,
        vec![u4.url()],
        "after 1: upstream_metric rows only for U4"
    );
    assert!(case.sb(A).await.probed, "after 1: sb(A).probed");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn p10_the_sweep_asks_every_walked_unprobed_builder_and_leaves_stubs_alone() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.hit(A_OUT, "a", &[(S_OUT, "s")]).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .runtime_depends_on(S)
        .derivation(S)
        .output(S_OUT)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_sweep().await;
    let shared = case.sb(A).await;
    assert_eq!(
        (shared.probed, shared.cache_available),
        (true, true),
        "after 1: sb(A)"
    );
    assert!(!case.sb(S).await.probed, "after 1: sb(S).probed");
    assert_eq!(
        case.upstream_metrics()
            .await
            .into_iter()
            .find(|t| t.url == u1.url())
            .map(|t| t.requests),
        Some(1),
        "after 1: upstream_metric(U1).request_count"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn p11_a_shared_build_named_by_three_projects_is_substituted_from_the_upstream_that_has_it() {
    let (e1, e2, e3) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let (u2, u3) = (UpstreamServer::start().await, UpstreamServer::start().await);
    u2.miss(A_OUT).await;
    u3.hit(A_OUT, "a", &[]).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .evaluation(e2)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .entry_point(&attr_of(A))
        .job()
        .into_cache(CacheId::now_v7())
        .http_upstream(&u2, CacheSubscriptionMode::ReadWrite, true)
        .evaluation(e3)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .entry_point(&attr_of(A))
        .job()
        .into_cache(CacheId::now_v7())
        .http_upstream(&u3, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    assert_eq!(
        planned_targets(&case.plan_probes(&[A]).await),
        targets(&[(e1, &[A_OUT]), (e2, &[A_OUT]), (e3, &[A_OUT])]),
        "after 1: A_OUT under an evaluation of every naming project"
    );
    case.check("step 1").await;

    case.probe_round(&[A]).await;
    assert_eq!(
        build_state(&case.sb(A).await),
        (true, true, BuildStatus::Queued),
        "after 2: sb(A) {{probed, cache_available, status}}"
    );
    let tallies = case.upstream_metrics().await;
    assert!(
        tallies.contains(&tally(&u3, 1, 1, 0))
            && tallies
                .iter()
                .all(|t| t.url == u3.url() || t == &tally(&u2, 1, 0, 1)),
        "after 2: U3 hit once, U2 asked at most once, got {tallies:?}"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn p12_a_build_with_two_outputs_is_not_probed_while_an_output_has_no_answer() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.hit(A_OUT, "a", &[]).await;
    u1.silent(A_DEV).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .drv_cached()
        .entry_point(&attr_of(A))
        .job()
        .named_output(A_OUT, "out")
        .named_output(A_DEV, "dev")
        .build_status(BuildStatus::Created)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_round(&[A]).await;
    let shared = case.sb(A).await;
    assert_eq!(
        (shared.probed, shared.cache_available),
        (false, false),
        "after 1: sb(A)"
    );
    assert!(
        case.output_of(A, "out").await.external_url.is_some(),
        "after 1: output(A, out).external_url set"
    );
    case.check("step 1").await;

    u1.forget_answers().await;
    u1.hit(A_OUT, "a", &[]).await;
    u1.miss(A_DEV).await;
    case.probe_round(&[A]).await;
    let shared = case.sb(A).await;
    assert_eq!(
        (shared.probed, shared.cache_available),
        (true, false),
        "after 2: sb(A)"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn p13_a_dependency_no_evaluation_names_is_not_asked_and_stays_unprobed() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.miss(A_OUT).await;
    u1.miss(B_OUT).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .depends_on(B)
        .derivation(B)
        .inputs_recorded()
        .drv_cached()
        .output(B_OUT)
        .build_status(BuildStatus::Skipped)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;
    let (a, b) = (case.db.id_of(A).await, case.db.id_of(B).await);

    let plan = case.plan_probes(&[A]).await;
    assert_eq!(
        (planned_targets(&plan), plan.asked.clone()),
        (targets(&[(e1, &[A_OUT])]), vec![a]),
        "after 1: result.targets and result.asked"
    );
    assert!(
        !plan.owners.values().flatten().any(|o| *o == b),
        "after 1: B owns no asked output"
    );
    case.check("step 1").await;

    case.probe_round(&[A]).await;
    let (shared_a, shared_b) = (case.sb(A).await, case.sb(B).await);
    assert_eq!(
        (
            (shared_a.probed, shared_a.cache_available),
            (shared_b.probed, shared_b.cache_available)
        ),
        ((true, false), (false, false)),
        "after 2: sb(A) is a miss, sb(B) is still unanswered"
    );
    assert_eq!(
        case.upstream_metrics().await,
        vec![tally(&u1, 1, 0, 1)],
        "after 2: upstream_metric(U1.url) counts A_OUT only"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn p14_a_project_whose_store_paths_cannot_be_mapped_is_asked_again_later() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.miss(A_OUT).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_round_mapped(Arc::new(UnresolvableProjectMapping), &[A])
        .await;
    assert_eq!(
        build_state(&case.sb(A).await),
        (false, false, BuildStatus::Created),
        "after 1: sb(A) {{probed, cache_available, status}}"
    );
    assert_eq!(
        case.upstream_metrics().await,
        vec![],
        "after 1: no upstream_metric rows"
    );
    case.check("step 1").await;

    case.probe_round(&[A]).await;
    assert_eq!(
        build_state(&case.sb(A).await),
        (true, false, BuildStatus::Queued),
        "after 2: sb(A) {{probed, cache_available, status}}"
    );
    case.check("step 2").await;

    case.finish().await;
}

trait ProbeShapes {
    fn unprobed(self, path: &str, out: &str) -> Self;
    fn http_upstream(
        self,
        upstream: &UpstreamServer,
        mode: CacheSubscriptionMode,
        active: bool,
    ) -> Self;
}

impl ProbeShapes for Shape {
    fn unprobed(self, path: &str, out: &str) -> Self {
        self.derivation(path)
            .inputs_recorded()
            .drv_cached()
            .entry_point(&attr_of(path))
            .job()
            .output(out)
            .build_status(BuildStatus::Created)
    }

    fn http_upstream(
        self,
        upstream: &UpstreamServer,
        mode: CacheSubscriptionMode,
        active: bool,
    ) -> Self {
        self.upstream(
            upstream.id(),
            &upstream.url(),
            &upstream.public_key,
            CacheUpstreamKind::Http,
            mode,
            active,
        )
    }
}

fn unprobed_chain(e1: EvaluationId) -> Shape {
    shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .depends_on(B)
        .derivation(B)
        .inputs_recorded()
        .drv_cached()
        .job()
        .output(B_OUT)
        .build_status(BuildStatus::Skipped)
}

fn targets(rounds: &[(EvaluationId, &[&str])]) -> BTreeMap<EvaluationId, BTreeSet<String>> {
    rounds
        .iter()
        .map(|(evaluation, hashes)| {
            (
                *evaluation,
                hashes.iter().map(|h| (*h).to_owned()).collect(),
            )
        })
        .collect()
}

fn build_state(shared: &derivation_build::Model) -> (bool, bool, BuildStatus) {
    (shared.probed, shared.cache_available, shared.status)
}

fn tally(upstream: &UpstreamServer, requests: i32, hits: i32, misses: i32) -> UpstreamTally {
    UpstreamTally {
        url: upstream.url(),
        requests,
        hits,
        misses,
    }
}

#[tokio::test]
async fn p15_a_new_need_does_not_ask_again_after_an_earlier_miss() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.hit(A_OUT, "a", &[]).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .entry_point(&attr_of(A))
        .job()
        .output(A_OUT)
        .probed()
        .build_status(BuildStatus::Created)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_round(&[A]).await;
    let sb_a = case.sb(A).await;
    assert_eq!(
        (sb_a.probed, sb_a.cache_available),
        (true, false),
        "after 1: sb(A) {{probed, cache_available}}"
    );
    assert_eq!(u1.tally().await.narinfo_lookups, 0, "after 1: U1 lookups");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn p17_shared_build_waits_for_late_cache_hit() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.silent(A_OUT).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .entry_point(&attr_of(A))
        .job()
        .output(A_OUT)
        .probe_withdrawn()
        .drv_cached()
        .build_status(BuildStatus::Created)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;
    case.check("step 0").await;

    case.probe_round(&[A]).await;
    case.build_kick_pass().await;
    assert_eq!(
        build_state(&case.sb(A).await),
        (true, false, BuildStatus::Created),
        "after 1: sb(A) {{probed, cache_available, status}}"
    );
    assert_eq!(
        case.unanswered_need_after(None).await,
        vec![case.db.id_of(A).await],
        "after 1: the sweep asks about A again"
    );
    case.check("step 1").await;

    u1.forget_answers().await;
    u1.hit(A_OUT, "a", &[]).await;
    case.probe_sweep().await;
    assert_eq!(
        build_state(&case.sb(A).await),
        (true, true, BuildStatus::Queued),
        "after 2: sb(A) {{probed, cache_available, status}}"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn p17c_a_requested_probe_pass_asks_again_about_a_withdrawn_miss() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.hit(A_OUT, "a", &[]).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .entry_point(&attr_of(A))
        .job()
        .output(A_OUT)
        .probe_withdrawn()
        .drv_cached()
        .build_status(BuildStatus::Created)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;
    case.check("step 0").await;

    case.probe_pass_requesting(&[A]).await;
    assert_eq!(
        build_state(&case.sb(A).await),
        (true, true, BuildStatus::Queued),
        "after 1: sb(A) {{probed, cache_available, status}}"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn r3_unprobed_wanted_build_with_output_only_in_another_project_worker_content_variant_is_probed_upstream_gets_404_and_is_not_cache_available_or_substituted()
 {
    let (other, e1) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let u1 = UpstreamServer::start().await;
    u1.miss(A_OUT).await;
    let given = shape()
        .evaluation(other)
        .cached_path(A_OUT, "a")
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    assert_eq!(
        planned_targets(&case.plan_probes(&[A]).await),
        targets(&[(e1, &[A_OUT])]),
        "after 1: only variants of another project exist in the store. Requests from the plan to upstream for A's output still remain."
    );
    case.probe_round(&[A]).await;
    let sb_a = case.sb(A).await;
    assert!(
        sb_a.probed && !sb_a.cache_available && sb_a.status != BuildStatus::Substituted,
        "after 1: sb(A) has probed, not cache_available and not Substituted"
    );
    assert_eq!(
        case.upstream_metrics().await,
        vec![tally(&u1, 1, 0, 1)],
        "After 1: upstream_metric(U1.url)"
    );
    case.check("step 1").await;

    case.finish().await;
}

fn sorted_tallies(mut tallies: Vec<UpstreamTally>) -> Vec<UpstreamTally> {
    tallies.sort_by(|a, b| a.url.cmp(&b.url));
    tallies
}

#[tokio::test]
async fn p16_upstream_probe_sweep_returns_walked_unprobed_shared_builds_named_by_job_in_ascending_derivation_order_and_starts_strictly_after_last_derivation_id()
 {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT)
            .derivation(B)
            .inputs_recorded()
            .entry_point(&attr_of(B))
            .job()
            .output(B_OUT)
            .derivation(C)
            .inputs_recorded()
            .output(C_OUT)
            .build_status(BuildStatus::Skipped)
            .derivation(D)
            .entry_point(&attr_of(D))
            .job()
            .output(D_OUT),
    )
    .await;
    assert!(!case.db.derivation(D).await.inputs_recorded);
    let mut named = vec![case.db.id_of(A).await, case.db.id_of(B).await];
    named.sort_unstable();

    assert_eq!(case.unanswered_need_after(None).await, named);
    assert_eq!(
        case.unanswered_need_after(Some(named[0])).await,
        vec![named[1]]
    );
    assert!(case.unanswered_need_after(Some(named[1])).await.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn p17_a_build_two_projects_name_is_queued_once_the_upstreams_of_both_missed() {
    let older = EvaluationId::now_v7();
    let newer = EvaluationId::now_v7();
    assert!(older < newer, "evaluation ids grow with time");
    let (of_older, of_newer) = (UpstreamServer::start().await, UpstreamServer::start().await);
    of_older.miss(A_OUT).await;
    of_older.miss(C_OUT).await;
    of_newer.miss(B_OUT).await;
    of_newer.miss(C_OUT).await;
    let case = SchedulerCase::start(two_projects_sharing(older, newer, &of_older, &of_newer)).await;

    case.probe_round(&[A, B, C]).await;
    for path in [A, B, C] {
        assert_eq!(
            build_state(&case.sb(path).await),
            (true, false, BuildStatus::Queued),
            "after 1: sb({path}) once every round answered"
        );
    }
    assert_eq!(
        (
            of_older.tally().await.narinfo_lookups,
            of_newer.tally().await.narinfo_lookups
        ),
        (2, 2),
        "after 1: each upstream was asked about both of its outputs"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn p18_an_output_one_round_left_unanswered_keeps_only_its_build_unprobed() {
    let older = EvaluationId::now_v7();
    let newer = EvaluationId::now_v7();
    let (silent, prompt) = (UpstreamServer::start().await, UpstreamServer::start().await);
    silent.miss(A_OUT).await;
    silent.silent(C_OUT).await;
    prompt.miss(B_OUT).await;
    prompt.miss(C_OUT).await;
    let case = SchedulerCase::start(two_projects_sharing(older, newer, &silent, &prompt)).await;

    case.probe_round(&[A, B, C]).await;
    assert_eq!(
        (
            build_state(&case.sb(A).await),
            build_state(&case.sb(B).await),
            build_state(&case.sb(C).await),
        ),
        (
            (true, false, BuildStatus::Queued),
            (true, false, BuildStatus::Queued),
            (false, false, BuildStatus::Created),
        ),
        "after 1: sb(A), sb(B), sb(C)"
    );
    case.check("step 1").await;

    case.finish().await;
}

fn two_projects_sharing(
    older: EvaluationId,
    newer: EvaluationId,
    older_upstream: &UpstreamServer,
    newer_upstream: &UpstreamServer,
) -> Shape {
    shape()
        .evaluation(older)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .unprobed(C, C_OUT)
        .into_cache(CacheId::now_v7())
        .http_upstream(older_upstream, CacheSubscriptionMode::ReadWrite, true)
        .evaluation(newer)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(B, B_OUT)
        .derivation(C)
        .entry_point(&attr_of(C))
        .job()
        .into_cache(CacheId::now_v7())
        .http_upstream(newer_upstream, CacheSubscriptionMode::ReadWrite, true)
}

#[tokio::test]
async fn p19_a_deep_all_miss_chain_is_asked_about_every_level_in_one_pass() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    let (chain, levels, _) = build_derivation_chain(e1, 6);
    let case = SchedulerCase::start(chain.into_cache(CacheId::now_v7()).http_upstream(
        &u1,
        CacheSubscriptionMode::ReadWrite,
        true,
    ))
    .await;

    case.probe_pass_requesting(&[&levels[0]]).await;
    assert_eq!(
        u1.tally().await.narinfo_lookups,
        6,
        "after 1: one lookup per level"
    );
    for level in &levels {
        assert!(case.sb(level).await.probed, "after 1: sb({level}).probed");
    }
    case.check("step 1").await;

    case.db.execute("DELETE FROM upstream_narinfo").await;
    case.probe.probe_pass().await.expect("the probe pass runs");
    assert_eq!(
        u1.tally().await.narinfo_lookups,
        6,
        "after 2: a probed miss that gained need is not asked again"
    );
    for level in &levels {
        assert!(case.sb(level).await.wanted, "after 2: sb({level}).wanted");
    }
    assert_eq!(
        case.sb(&levels[5]).await.status,
        BuildStatus::Queued,
        "after 2: the deepest level is queued"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn p20_a_hit_near_the_top_stops_lookups_below_it_beyond_the_window() {
    let e1 = EvaluationId::now_v7();
    let mut u1 = UpstreamServer::start().await;
    let (chain, levels, outputs) = build_derivation_chain(e1, 3000);
    u1.hit(&outputs[0], "l0", &[]).await;
    let misses = u1.hold_misses().await;
    let mut case = SchedulerCase::start(chain.into_cache(CacheId::now_v7()).http_upstream(
        &u1,
        CacheSubscriptionMode::ReadWrite,
        true,
    ))
    .await;
    case.probe.set_query_limits(
        UpstreamQueryLimits::new(32, 128).with_narinfo_timeout(PROBE_SAVE_TIMEOUT * 2),
    );
    let top_build = case.db.id_of(&levels[0]).await;
    let requested = [levels[0].as_str()];

    let release_misses_after_the_hit = async {
        tokio::time::timeout(PROBE_SAVE_TIMEOUT, async {
            while !case.sb(&levels[0]).await.cache_available
                || case.probe.is_unprobed(top_build).await
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("The probe pass records the hit while the misses stay pending.");
        misses.close();
    };
    tokio::join!(
        case.probe_pass_requesting(&requested),
        release_misses_after_the_hit
    );
    assert!(
        case.sb(&levels[0]).await.cache_available,
        "after 1: sb(L0).cache_available"
    );
    assert_eq!(
        u1.tally().await.narinfo_lookups,
        PROBE_IN_FLIGHT,
        "after 1: lookups stop below the hit"
    );
    assert!(
        !case.sb(&levels[1]).await.wanted,
        "after 1: nothing below a hit becomes wanted"
    );

    case.finish().await;
}

#[tokio::test]
async fn p21_a_timed_out_path_stays_unprobed() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.silent(B_OUT).await;
    let given = unprobed_chain(e1)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_pass_requesting(&[A]).await;
    assert_eq!(
        (case.sb(A).await.probed, case.sb(B).await.probed),
        (true, false),
        "after 1: sb(A).probed, sb(B).probed"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn p21b_an_unanswered_build_is_asked_again_after_the_retry_delay_without_a_sweep() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.error(A_OUT).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_pass_requesting(&[A]).await;
    assert_eq!(u1.tally().await.narinfo_lookups, 1, "after 1: one lookup");
    assert!(!case.sb(A).await.probed, "after 1: sb(A).probed");
    case.check("step 1").await;

    tokio::time::sleep(PROBE_RETRY_BASE_DELAY).await;
    case.probe.probe_pass().await.expect("the probe pass runs");
    assert_eq!(
        u1.tally().await.narinfo_lookups,
        2,
        "after 2: asked again without a new request or a sweep"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn p24_a_hit_that_cannot_be_saved_blocks_no_other_build_and_ends_as_a_miss() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.hit(A_OUT, "a", &[]).await;
    u1.hit(B_OUT, "b", &[]).await;
    u1.miss(C_OUT).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .unprobed(B, B_OUT)
        .unprobed(C, C_OUT)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;
    let b = case.db.id_of(B).await;
    for sql in [
        "CREATE FUNCTION refuse_hit() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$"
            .to_owned(),
        format!(
            "CREATE TRIGGER refuse_hit BEFORE UPDATE OF external_url ON derivation_output \
             FOR EACH ROW WHEN (NEW.derivation = '{b}') EXECUTE FUNCTION refuse_hit()"
        ),
    ] {
        case.db.execute(&sql).await;
    }
    let state = async || {
        let mut state = Vec::new();
        for path in [A, B, C] {
            let build = case.sb(path).await;
            state.push((build.probed, build.cache_available));
        }
        state
    };

    case.probe_pass_requesting(&[A, B, C]).await;
    assert_eq!(state().await[2], (true, false));
    case.probe.probe_pass().await.expect("the probe pass runs");
    assert_eq!(state().await, [(true, true), (false, false), (true, false)]);

    for _ in 1..MAX_SINGLE_BUILD_UPSTREAM_HIT_WRITE_FAILURES {
        case.probe_pass_requesting(&[B]).await;
    }
    assert_eq!(state().await, [(true, true), (true, false), (true, false)]);
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn p21c_a_pass_cut_at_its_budget_keeps_its_builds_for_the_next_pass() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.silent(A_OUT).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    tokio::time::timeout(Duration::from_secs(1), case.probe_pass_requesting(&[A]))
        .await
        .expect_err("the upstream answers too late");
    let lookups_before = u1.tally().await.narinfo_lookups;
    case.probe.probe_pass().await.expect("the probe pass runs");

    assert_eq!(
        u1.tally().await.narinfo_lookups,
        lookups_before + 1,
        "after 2: asked again without a new request or a sweep"
    );
    case.finish().await;
}

#[tokio::test]
async fn p22_with_two_upstreams_a_miss_is_recorded_only_after_both_missed() {
    let e1 = EvaluationId::now_v7();
    let (u1, u2) = (UpstreamServer::start().await, UpstreamServer::start().await);
    u2.silent(A_OUT).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true)
        .http_upstream(&u2, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_pass_requesting(&[A]).await;
    assert!(!case.sb(A).await.probed, "after 1: sb(A).probed");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn p23_the_probe_stores_want_mass_query_and_fetches_it_again_after_an_hour() {
    let e1 = EvaluationId::now_v7();
    let u1 = UpstreamServer::start().await;
    u1.serve_cache_info("StoreDir: /nix/store\nWantMassQuery: 1\n")
        .await;
    u1.error(A_OUT).await;
    let given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(A, A_OUT)
        .into_cache(CacheId::now_v7())
        .http_upstream(&u1, CacheSubscriptionMode::ReadWrite, true);
    let case = SchedulerCase::start(given).await;

    case.probe_round(&[A]).await;
    assert!(
        case.upstream(u1.id()).await.want_mass_query,
        "after 1: upstream(U1).want_mass_query"
    );
    case.check("step 1").await;

    case.probe_round(&[A]).await;
    assert_eq!(
        u1.tally().await,
        CacheRequestCounts {
            narinfo_lookups: 2,
            cache_info_fetches: 1
        },
        "after 2: A was asked again, the fresh answer was not fetched again"
    );
    case.check("step 2").await;

    case.age_cache_info(u1.id(), Duration::from_secs(3601))
        .await;
    case.probe_round(&[A]).await;
    assert_eq!(
        u1.tally().await.cache_info_fetches,
        2,
        "after 3: an answer older than an hour is fetched again"
    );
    case.check("step 3").await;

    case.finish().await;
}

fn build_derivation_chain(e1: EvaluationId, length: usize) -> (Shape, Vec<String>, Vec<String>) {
    let levels: Vec<String> = (0..length).map(|k| format!("{k:032}-l{k}.drv")).collect();
    let outputs: Vec<String> = (0..length).map(|k| format!("{k:031}z")).collect();
    let mut given = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .unprobed(&levels[0], &outputs[0]);
    for (level, output) in levels.iter().zip(&outputs).skip(1) {
        given = given
            .depends_on(level)
            .derivation(level)
            .inputs_recorded()
            .drv_cached()
            .job()
            .output(output)
            .build_status(BuildStatus::Skipped);
    }
    (given, levels, outputs)
}
