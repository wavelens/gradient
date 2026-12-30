/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;

use chrono::{Duration, NaiveDateTime};
use gradient_db::cached_paths::{
    clear_cache_claim_pin_for_cached_path_hashes,
    set_claim_pin_timestamp_and_user_for_cached_path_hashes,
};
use gradient_db::caches::capacity::{sum_file_sizes_for_cache, sum_user_file_bytes};
use gradient_db::maintenance::gc::scan_deletable_path_hashes;
use gradient_db::scheduling::build_attempt::latest_attempt_evaluation;
use gradient_db::scheduling::dependency_graph::EvaluationDerivation;
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{self, AttemptOutcome};
use gradient_entity::cache;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{CacheId, EvaluationId, UserId};
use gradient_entity::store_path_content_producer::CacheUploadChannel;
use gradient_entity::{derivation_build, derivation_metric, user};
use gradient_fixtures::shape::shape;
use sea_orm::{ConnectionTrait, EntityTrait, IntoActiveModel};

use super::{
    A, A_OUT, B, B_OUT, C, C_OUT, Case, D, F, F_OUT, N, N_OUT, O, O_OUT, O2, O2_OUT, SOURCE, X,
    X_OUT, Y, Y_OUT, as_set, chain, chain_done, commit_of, diamond, drv, nar, narinfo, t0,
    with_attr, with_output, with_references,
};
use crate::messages::{GcReport, GcRequest, NarCommit, StoredContentProducer};

fn older_than_the_scan() -> NaiveDateTime {
    t0() - Duration::hours(48)
}

fn drv_hash(path: &str) -> &str {
    path.split_once('-').map_or(path, |(hash, _)| hash)
}

async fn gc_derivations(case: &Case, candidates: &[&str]) -> GcReport {
    case.gc(GcRequest::Derivations {
        candidates: case.ids(candidates).await.into_iter().collect(),
    })
    .await
}

async fn gc_unused_cache_claims(case: &Case, unused_since: NaiveDateTime) -> GcReport {
    let hashes = scan_deletable_path_hashes(&case.ctx.worker_db, unused_since, unused_since)
        .await
        .expect("the scan runs");
    assert!(
        !hashes.iter().any(|h| h == B_OUT),
        "live B_OUT listed: {hashes:?}"
    );
    case.gc(GcRequest::UnusedCacheClaims {
        hashes,
        unused_since,
        deletable_before: unused_since,
        scanned_at: t0(),
    })
    .await
}

async fn gc_evaluations(case: &Case, ids: &[EvaluationId]) -> GcReport {
    case.collect_evaluations(ids).await
}

// Q23, Q24: the scan alone can tell a live path, so C05 and C07 pass its list to the writer.
async fn paths_the_scan_lists(case: &Case) -> BTreeSet<String> {
    scan_deletable_path_hashes(
        &case.ctx.worker_db,
        gradient_types::now(),
        gradient_types::now(),
    )
    .await
    .expect("the scan runs")
    .into_iter()
    .collect()
}

async fn stored(case: &Case, hash: &str) -> bool {
    case.find_cached_path(hash).await.is_some()
}

#[tokio::test]
async fn cache_upload_counts_for_its_user_after_cache_deletion_and_goes_after_the_upload_grace() {
    let e1 = EvaluationId::now_v7();
    let cache = CacheId::now_v7();
    let case = Case::start(chain(e1).into_cache(cache).keyed(Case::key())).await;
    let project = case.db.project_of(e1).await;
    let user = gradient_fixtures::rows::user().id;
    case.commit_nar(NarCommit {
        producer: StoredContentProducer::Upload {
            caches: vec![cache],
            user: None,
            api_key: None,
            channel: CacheUploadChannel::RestHttpApiUpload,
        },
        ..nar(SOURCE, "source")
    })
    .await;
    case.commit_nar(NarCommit {
        producer: StoredContentProducer::ProjectUserContentUpload {
            project,
            user: None,
            channel: CacheUploadChannel::SshNixStoreUpload,
            may_be_signed: true,
        },
        ..nar(X_OUT, "x")
    })
    .await;
    case.commit_nar(nar(Y_OUT, "y")).await;

    let uploaded = case.cached_path(SOURCE).await.file_size.unwrap_or_default()
        + case.cached_path(X_OUT).await.file_size.unwrap_or_default();
    case.sql(&format!("DELETE FROM cache WHERE id = '{cache}'"))
        .await;
    let counted = sum_user_file_bytes(&case.ctx.worker_db, user)
        .await
        .expect("the sum is read");
    assert_eq!(
        counted, uploaded,
        "after the deletion of the cache: both uploads count, the worker output does not"
    );

    let now = gradient_types::now();
    let (unused_since, deletable_before) = (now - Duration::days(14), now - Duration::hours(24));
    let collect = async || {
        let hashes =
            scan_deletable_path_hashes(&case.ctx.worker_db, unused_since, deletable_before)
                .await
                .expect("the scan runs");
        case.gc(GcRequest::UnusedCacheClaims {
            hashes,
            unused_since,
            deletable_before,
            scanned_at: now,
        })
        .await;
    };
    collect().await;
    assert!(
        stored(&case, SOURCE).await,
        "within the grace: SOURCE stays"
    );

    case.sql("UPDATE cached_path SET created_at = created_at - interval '2 days'")
        .await;
    collect().await;
    assert_eq!(
        (
            stored(&case, SOURCE).await,
            stored(&case, X_OUT).await,
            stored(&case, Y_OUT).await
        ),
        (false, true, true),
        "after the grace: only the upload to the deleted cache goes"
    );
    case.finish().await;
}

#[tokio::test]
async fn deleted_file_counts_for_other_cache_owner() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let (c1, c2) = (CacheId::now_v7(), CacheId::now_v7());
    let case = Case::start(
        chain(e1)
            .into_cache(c1)
            .keyed(Case::key())
            .evaluation(e2)
            .into_cache(c2)
            .keyed(Case::key()),
    )
    .await;
    let first = gradient_fixtures::rows::user();
    let second = user::Model {
        id: UserId::now_v7(),
        username: "second".into(),
        email: "second@example.com".into(),
        ..first.clone()
    };
    user::Entity::insert(second.clone().into_active_model())
        .exec(&case.ctx.worker_db)
        .await
        .expect("the second user is written");
    case.sql(&format!(
        "UPDATE cache SET created_by = '{}' WHERE id = '{c2}'",
        second.id
    ))
    .await;
    let upload = |cache, hash, name| NarCommit {
        producer: StoredContentProducer::Upload {
            caches: vec![cache],
            user: None,
            api_key: None,
            channel: CacheUploadChannel::RestHttpApiUpload,
        },
        ..nar(hash, name)
    };
    for cache in [c1, c2] {
        case.commit_nar(upload(cache, SOURCE, "source")).await;
    }
    case.commit_nar(upload(c1, X_OUT, "x")).await;
    let size = case.cached_path(SOURCE).await.file_size.unwrap_or_default();
    let size_of_x = case.cached_path(X_OUT).await.file_size.unwrap_or_default();
    let used = async || {
        let db = &case.ctx.worker_db;
        let first = sum_user_file_bytes(db, first.id).await.expect("a sum");
        let second = sum_user_file_bytes(db, second.id).await.expect("a sum");
        (first, second)
    };
    assert_eq!(used().await, (size + size_of_x, 0), "after the uploads");

    case.sql(&format!(
        "DELETE FROM cached_path_signature WHERE cache = '{c1}'"
    ))
    .await;

    assert_eq!(
        used().await,
        (size_of_x, size),
        "after the deletion: X counts until its file is deleted"
    );

    let own = CacheId::now_v7();
    case.sql(&format!(
        "INSERT INTO cache SELECT (jsonb_populate_record(cache, jsonb_build_object( \
             'id', '{own}', 'name', 'own', 'created_by', '{}'))).* \
         FROM cache WHERE id = '{c1}'; \
         INSERT INTO cached_path_signature SELECT (jsonb_populate_record(kept, \
             jsonb_build_object('id', uuidv7(), 'cache', '{own}'))).* \
         FROM cached_path_signature kept WHERE cache = '{c2}'; \
         DELETE FROM cached_path_signature WHERE cache = '{c2}'",
        second.id
    ))
    .await;

    assert_eq!(
        used().await,
        (size_of_x, size),
        "another cache of the same user still holds the file without an upload into it"
    );
    case.finish().await;
}

#[tokio::test]
async fn c01_derivation_gc_deletes_a_candidate_nobody_names_and_leaves_its_cached_path() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .build_status(BuildStatus::Queued)
            .derivation(O)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(O_OUT)
            .derivation_metric(|m| m.build_time_ms = Some(60_000))
            .build_status(BuildStatus::Completed)
            .cached_output(O)
            .attempt(AttemptOutcome::Built, None)
            .created_at(older_than_the_scan()),
    )
    .await;

    let (derivation, shared_build) = (case.db.id_of(O).await, case.sb(O).await.id);
    let attempt = case.latest_attempt(O).await.id;
    let build_of_a = case.sb(A).await;

    let report = gc_derivations(&case, &[O]).await;

    let deleted = case.find_derivation(O).await.is_none();
    assert!(deleted, "after 1: derivation(O) gone");
    let build = case.db.find::<derivation_build::Entity>(shared_build).await;
    assert!(build.is_none(), "after 1: sb(O) gone: {build:?}");
    let attempts = case.db.rows::<build_attempt::Entity>().await;
    assert!(attempts.is_empty(), "after 1: attempt rows of O gone");
    let history: Vec<_> = case
        .db
        .rows::<derivation_metric::Entity>()
        .await
        .into_iter()
        .map(|m| {
            (
                m.derivation,
                m.build_time_ms,
                m.output_count,
                m.output_hashes,
            )
        })
        .collect();
    assert_eq!(
        history,
        vec![(derivation, Some(60_000), 1, vec![O_OUT.to_owned()])],
        "after 1: the build history row of O stays with the traits of O"
    );
    let expected = GcReport {
        deleted_derivations: vec![derivation],
        attempt_logs: vec![attempt],
        ..Default::default()
    };
    assert_eq!(report, expected, "after 1: report");
    let path = stored(&case, O_OUT).await;
    assert!(path, "after 1: cached_path(O_OUT) present");
    assert_eq!(case.sb(A).await, build_of_a, "after 1: sb(A) unchanged");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [1, 1, 0, 1, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn c02_a_candidate_named_through_a_job_created_since_the_scan_stays() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(O)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(O_OUT)
            .depends_on(O2)
            .build_status(BuildStatus::Skipped)
            .created_at(older_than_the_scan())
            .derivation(O2)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(O2_OUT)
            .build_status(BuildStatus::Skipped)
            .created_at(older_than_the_scan()),
    )
    .await;

    let above_o = with_attr(with_output(drv(X, &[O]), X_OUT), "pkg.x");
    case.walk(case.tasked(e1, vec![above_o]).await).await;
    case.zero_drift("step 1").await;

    let report = gc_derivations(&case, &[O, O2]).await;

    for path in [O, O2] {
        let present = case.find_derivation(path).await.is_some();
        assert!(present, "after 2: derivation({path}) present");
    }
    let deleted = as_set(&report.deleted_derivations);
    assert!(deleted.is_empty(), "after 2: report.deleted: {deleted:?}");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn c03_a_listed_candidate_still_named_or_referenced_stays_and_only_the_orphan_goes() {
    let e1 = EvaluationId::now_v7();
    let completed_and_old = |shape: gradient_fixtures::shape::Shape, path, out| {
        shape
            .derivation(path)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(out)
            .build_status(BuildStatus::Completed)
            .cached_output(path)
            .created_at(older_than_the_scan())
    };
    let seed = shape()
        .evaluation(e1)
        .derivation(A)
        .inputs_recorded()
        .entry_point("pkg.a")
        .job()
        .probed()
        .drv_cached()
        .output(A_OUT)
        .depends_on(B)
        .runtime_depends_on(O)
        .derivation(B)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(B_OUT)
        .build_status(BuildStatus::Queued)
        .created_at(older_than_the_scan());
    let seed = completed_and_old(seed, O, O_OUT).depends_on(O2);
    let seed = completed_and_old(completed_and_old(seed, O2, O2_OUT), Y, Y_OUT);
    let case = Case::start(seed).await;
    let (build_of_a, counters) = (case.sb(A).await, case.counters(e1).await);
    let orphan = case.db.id_of(Y).await;

    let report = gc_derivations(&case, &[B, O, O2, Y]).await;

    for path in [B, O, O2] {
        let present = case.find_derivation(path).await.is_some();
        assert!(present, "after 1: derivation({path}) present");
    }
    let gone = case.find_derivation(Y).await.is_none();
    assert!(gone, "after 1: derivation(Y) gone");
    assert_eq!(
        report.deleted_derivations,
        vec![orphan],
        "after 1: report.deleted"
    );
    assert_eq!(case.sb(A).await, build_of_a, "after 1: sb(A) unchanged");
    assert_eq!(
        case.counters(e1).await,
        counters,
        "after 1: counters(E1) unchanged"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn c04_an_empty_candidate_list_changes_nothing() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let (rows, gv) = (case.rows().await, case.gv(e1).await);

    let report = gc_derivations(&case, &[]).await;

    assert_eq!(case.rows().await, rows, "after 1: all rows unchanged");
    let deleted = as_set(&report.deleted_derivations);
    assert!(deleted.is_empty(), "after 1: report.deleted: {deleted:?}");
    assert_eq!(case.gv(e1).await, gv, "after 1: gv(E1) unchanged");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn c05_path_gc_retires_only_what_the_scan_lists_as_not_live() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        chain_done(e1)
            .derivation(O)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(O_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(O),
    )
    .await;

    let listed = paths_the_scan_lists(&case).await;
    case.gc_paths(listed.clone()).await;

    let not_live = BTreeSet::from([O_OUT.to_owned()]);
    assert_eq!(
        listed, not_live,
        "The scan can list only O_OUT because the .drv file of recorded derivation O is live."
    );
    for (hash, present) in [
        (B_OUT, true),
        (drv_hash(B), true),
        (O_OUT, false),
        (drv_hash(O), true),
    ] {
        let path = stored(&case, hash).await;
        assert_eq!(path, present, "after 1: cached_path({hash}) present");
    }
    let producer = case.sb(O).await;
    let state = (producer.status, producer.fetchable);
    assert_eq!(state, (BuildStatus::Skipped, false), "after 1: sb(O)");
    let fetchable = case.sb(B).await.fetchable;
    assert!(fetchable, "after 1: sb(B).fetchable");
    let status = case.sb(A).await.status;
    assert_eq!(status, BuildStatus::Queued, "after 1: sb(A).status");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn c06_a_path_of_an_output_row_created_since_the_scan_stays() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1).cached_path(N_OUT, "n")).await;

    let producer = with_attr(with_output(drv(N, &[]), N_OUT), "pkg.n");
    case.walk(case.tasked(e1, vec![producer]).await).await;
    case.zero_drift("step 1").await;

    case.gc_paths([N_OUT.to_owned()]).await;

    let path = case.output_stored(N, "out").await;
    assert!(path, "after 2: cached_path(output(N,out).hash) stored");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn c07_the_output_of_a_build_input_of_a_pending_named_parent_is_live() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain_done(e1)).await;

    let listed = paths_the_scan_lists(&case).await;
    case.gc_paths(listed.clone()).await;

    let live = !listed.contains(B_OUT);
    assert!(live, "the scan does not list B_OUT: {listed:?}");
    let path = stored(&case, B_OUT).await;
    assert!(path, "after 1: cached_path(B_OUT) present");
    let status = case.sb(A).await.status;
    assert_eq!(status, BuildStatus::Queued, "after 1: sb(A).status");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn c07b_cached_output_path_without_build_job_is_live_when_dependent_derivation_has_build_job_and_entry_point()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .depends_on(B)
            .build_status(BuildStatus::Queued)
            .derivation(B)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(B),
    )
    .await;

    case.gc_paths([B_OUT.to_owned()]).await;

    let path = stored(&case, B_OUT).await;
    assert!(
        path,
        "Path re-checks keep B_OUT because of a dependency from derivation A with the job to B."
    );
    case.finish().await;
}

#[tokio::test]
async fn c08_evaluation_gc_cascades_jobs_and_a_live_evaluation_adopts_the_open_builds() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(X)
            .inputs_recorded()
            .entry_point("pkg.x")
            .job()
            .probed()
            .drv_cached()
            .output(X_OUT)
            .depends_on(A)
            .depends_on(F)
            .derivation(A)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .build_status(BuildStatus::Queued)
            .derivation(F)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(F_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(F)
            .evaluation(e2)
            .derivation(Y)
            .inputs_recorded()
            .entry_point("pkg.y")
            .job()
            .probed()
            .drv_cached()
            .output(Y_OUT)
            .depends_on(X)
            .derivation(X)
            .job(),
    )
    .await;

    let gv = case.gv(e2).await;

    gc_evaluations(&case, &[e1]).await;

    let adopted = case.job(e2, A).await.is_some();
    assert!(adopted, "after 1: build_job(E2,A) exists");
    let fetchable_named = case.job(e2, F).await;
    assert!(fetchable_named.is_none(), "after 1: no build_job(E2,F)");
    let open = case.sb(A).await;
    let state = (open.status, open.wanted);
    assert_eq!(state, (BuildStatus::Queued, true), "after 1: sb(A)");
    let done = case.sb(F).await;
    let state = (done.status, done.fetchable);
    assert_eq!(state, (BuildStatus::Completed, true), "after 1: sb(F)");
    assert!(case.gv(e2).await > gv, "after 1: gv(E2) rose");
    let counters = case.counters(e2).await;
    assert_eq!(counters, [3, 3, 0, 1, 0], "after 1: counters(E2)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn c09_without_an_adopter_a_queued_build_is_skipped_and_a_building_build_finishes() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        diamond(e1)
            .derivation(C)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None),
    )
    .await;

    let job = case.latest_attempt(C).await.build_job;
    assert!(job.is_some(), "given: the attempt of C names its job");

    gc_evaluations(&case, &[e1]).await;

    let queued = case.sb(D).await;
    let state = (queued.status, queued.wanted);
    assert_eq!(state, (BuildStatus::Skipped, false), "after 1: sb(D)");
    let status = case.sb(C).await.status;
    assert_eq!(status, BuildStatus::Building, "after 1: sb(C)");
    for path in [A, B] {
        let status = case.sb(path).await.status;
        assert_eq!(status, BuildStatus::Skipped, "after 1: sb({path})");
    }
    let shared_build = case.sb(C).await.id;
    let evaluation = latest_attempt_evaluation(&case.db.connection(), shared_build).await;
    assert_eq!(
        evaluation.expect("the query runs"),
        None,
        "after 1: the attempt of C names no evaluation"
    );
    case.zero_drift("step 1").await;

    case.commit_nar(with_references(nar(C_OUT, "c"), &[(C_OUT, "c")]))
        .await;
    case.build_completed(C).await;

    let built = case.sb(C).await;
    let state = (built.status, built.fetchable);
    assert_eq!(state, (BuildStatus::Completed, true), "after 2: sb(C)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn cleanup_after_a_deleted_evaluation_skips_its_queued_builds_and_reports_its_files() {
    let evaluation = EvaluationId::now_v7();
    let case = Case::start(
        diamond(evaluation)
            .derivation(C)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None),
    )
    .await;
    let commit = case.evaluation(evaluation).await.commit;
    let deleted = crate::load_evaluation_reference_ids(&case.db.connection(), &[evaluation])
        .await
        .expect("the ids are loaded");
    case.db.execute("DELETE FROM evaluation").await;

    let report = case.gc(GcRequest::CleanupDeletedEvaluations(deleted)).await;

    assert_eq!(report.deleted_evaluation_commit_ids, vec![commit]);
    for (path, status) in [
        (A, BuildStatus::Skipped),
        (B, BuildStatus::Skipped),
        (C, BuildStatus::Building),
        (D, BuildStatus::Skipped),
    ] {
        assert_eq!(case.sb(path).await.status, status, "sb({path})");
    }
    case.zero_drift("cleanup").await;
    case.finish().await;
}

#[tokio::test]
async fn c11_evaluation_gc_skips_a_chosen_evaluation_that_runs_again() {
    let (failed, reopened) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(failed)
            .evaluation_status(EvaluationStatus::Failed)
            .derivation(A)
            .entry_point("pkg.a")
            .job()
            .evaluation(reopened)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(B)
            .entry_point("pkg.b")
            .job(),
    )
    .await;

    let report = case
        .gc(GcRequest::Evaluations {
            ids: vec![failed, reopened],
        })
        .await;

    assert_eq!(report.deleted_evaluations, vec![failed]);
    assert_eq!(
        case.evaluation(reopened).await.status,
        EvaluationStatus::Building
    );
    case.finish().await;
}

#[tokio::test]
async fn c40_gc_middle_evaluation_keeps_both_neighbours_and_clears_their_pointers_to_it() {
    let (first, middle, last) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let case = Case::start(
        shape()
            .evaluation(first)
            .evaluation_status(EvaluationStatus::Completed)
            .evaluation(middle)
            .evaluation_status(EvaluationStatus::Completed)
            .evaluation(last)
            .evaluation_status(EvaluationStatus::Completed),
    )
    .await;
    case.db
        .execute(&format!(
            "UPDATE evaluation SET next = '{middle}' WHERE id = '{first}'; \
             UPDATE evaluation SET previous = '{first}', next = '{last}' WHERE id = '{middle}'; \
             UPDATE evaluation SET previous = '{middle}' WHERE id = '{last}';"
        ))
        .await;

    let report = gc_evaluations(&case, &[middle]).await;

    assert_eq!(report.deleted_evaluations, vec![middle]);
    let first_row = case.evaluation(first).await;
    let last_row = case.evaluation(last).await;
    assert_eq!((first_row.previous, first_row.next), (None, None));
    assert_eq!((last_row.previous, last_row.next), (None, None));
    case.finish().await;
}

#[tokio::test]
async fn c10_evaluation_gc_leaves_the_other_sharing_evaluation_complete() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        chain(e1)
            .evaluation(e2)
            .derivation(A)
            .entry_point("pkg.a")
            .job()
            .derivation(B)
            .job(),
    )
    .await;

    let gv = case.gv(e2).await;

    gc_evaluations(&case, &[e1]).await;

    for path in [A, B] {
        let named = case.job(e2, path).await.is_some();
        assert!(named, "after 1: build_job(E2,{path}) exists");
    }
    let queued = case.sb(B).await;
    let state = (queued.status, queued.wanted);
    assert_eq!(state, (BuildStatus::Queued, true), "after 1: sb(B)");
    let counters = case.counters(e2).await;
    assert_eq!(counters, [2, 2, 0, 1, 0], "after 1: counters(E2)");
    assert_eq!(case.gv(e2).await, gv, "after 1: gv(E2) unchanged");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn c12_unused_claim_deleted_shared_path_kept_until_last_claim() {
    let (e1, c1, c2) = (EvaluationId::now_v7(), CacheId::now_v7(), CacheId::now_v7());
    let case = Case::start(
        chain_done(e1)
            .derivation(O)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(O_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(O)
            .into_cache(c1)
            .keyed(Case::key())
            .into_cache(c2)
            .keyed(Case::key()),
    )
    .await;
    let fetched_at = t0() + Duration::hours(1);
    for hash in [O_OUT, B_OUT] {
        case.insert_cache_claim(hash, c1, None, None).await;
        case.insert_cache_claim(hash, c2, None, Some(fetched_at))
            .await;
    }
    let used = |cache| sum_file_sizes_for_cache(&case.ctx.worker_db, cache);
    let shared = used(c2).await.expect("usage of C2");
    assert_eq!(
        used(c1).await.expect("usage of C1"),
        shared,
        "before: same usage"
    );

    let report = gc_unused_cache_claims(&case, t0()).await;

    let expected = GcReport {
        deleted_claim_row_count: 1,
        ..Default::default()
    };
    assert_eq!(report, expected, "after 1: report");
    assert!(
        stored(&case, drv_hash(O)).await,
        "after 1: cached_path(O.drv) present"
    );
    assert_eq!(
        case.signature(O_OUT, c1).await,
        None,
        "after 1: claim(O_OUT, C1)"
    );
    assert!(
        case.signature(O_OUT, c2).await.is_some(),
        "after 1: claim(O_OUT, C2)"
    );
    assert!(
        case.signature(B_OUT, c1).await.is_some(),
        "after 1: live claim(B_OUT, C1)"
    );
    assert!(
        stored(&case, O_OUT).await,
        "after 1: cached_path(O_OUT) present"
    );
    let usage = (
        used(c1).await.expect("usage of C1"),
        used(c2).await.expect("usage of C2"),
    );
    let o_out = case.find_cached_path(O_OUT).await.and_then(|p| p.file_size);
    assert_eq!(
        usage,
        (shared - o_out.unwrap_or(0), shared),
        "after 1: usage(C1, C2)"
    );
    case.zero_drift("step 1").await;
    let o_out_nar_object_storage_key = case
        .find_cached_path(O_OUT)
        .await
        .expect("cached_path(O_OUT) present")
        .nar_object_storage_key;

    let report = gc_unused_cache_claims(&case, fetched_at + Duration::hours(1)).await;

    let expected = GcReport {
        unreferenced_cached_path_object_storage_keys: vec![o_out_nar_object_storage_key],
        deleted_claim_row_count: 1,
        ..Default::default()
    };
    assert_eq!(report, expected, "after 2: report");
    assert!(
        !stored(&case, O_OUT).await,
        "after 2: cached_path(O_OUT) retired"
    );
    assert!(
        stored(&case, B_OUT).await,
        "after 2: cached_path(B_OUT) present"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn c13_pinned_claim_keeps_shared_path_until_unpinned_then_gc_retires_path() {
    let (e1, c1, c2) = (EvaluationId::now_v7(), CacheId::now_v7(), CacheId::now_v7());
    let case = Case::start(
        chain_done(e1)
            .derivation(O)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(O_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(O)
            .into_cache(c1)
            .keyed(Case::key())
            .into_cache(c2)
            .keyed(Case::key()),
    )
    .await;
    let fetched_at = t0() + Duration::hours(1);
    case.insert_cache_claim(O_OUT, c1, None, None).await;
    case.insert_cache_claim(O_OUT, c2, None, Some(fetched_at))
        .await;
    let owner = cache::Entity::find_by_id(c1)
        .one(&case.ctx.worker_db)
        .await
        .expect("the cache reads")
        .expect("cache C1 exists")
        .created_by
        .expect("cache C1 has a creator");
    let pinned = set_claim_pin_timestamp_and_user_for_cached_path_hashes(
        &case.ctx.worker_db,
        c1,
        owner,
        &[O_OUT.to_owned()],
    )
    .await
    .expect("the pin is written");
    assert_eq!(pinned, 1, "pin: changed claims");

    let report = gc_unused_cache_claims(&case, fetched_at + Duration::hours(1)).await;

    let expected = GcReport {
        deleted_claim_row_count: 1,
        ..Default::default()
    };
    assert_eq!(report, expected, "after 1: report");
    let claim = case.signature(O_OUT, c1).await;
    assert_eq!(
        claim.and_then(|claim| claim.pinned_by_user_id),
        Some(owner),
        "after 1: pinned claim(O_OUT, C1)"
    );
    assert_eq!(
        case.signature(O_OUT, c2).await,
        None,
        "after 1: claim(O_OUT, C2)"
    );
    assert!(
        stored(&case, O_OUT).await,
        "after 1: cached_path(O_OUT) present"
    );
    case.zero_drift("step 1").await;

    let unpinned =
        clear_cache_claim_pin_for_cached_path_hashes(&case.ctx.worker_db, c1, &[O_OUT.to_owned()])
            .await
            .expect("the pin is cleared");
    assert_eq!(unpinned, 1, "unpin: changed claims");
    let o_out_nar_object_storage_key = case
        .find_cached_path(O_OUT)
        .await
        .expect("cached_path(O_OUT) present")
        .nar_object_storage_key;

    let report = gc_unused_cache_claims(&case, fetched_at + Duration::hours(1)).await;

    let expected = GcReport {
        unreferenced_cached_path_object_storage_keys: vec![o_out_nar_object_storage_key],
        deleted_claim_row_count: 1,
        ..Default::default()
    };
    assert_eq!(report, expected, "after 2: report");
    assert!(
        !stored(&case, O_OUT).await,
        "after 2: cached_path(O_OUT) retired"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn c14_garbage_collection_deletes_unused_claim_row_raises_only_that_cache_deletion_count_unmarks_only_same_cache_claim_that_references_it_and_keeps_other_cache_claim_that_references_it_marked()
 {
    let (e1, c1, c2) = (EvaluationId::now_v7(), CacheId::now_v7(), CacheId::now_v7());
    let case = Case::start(
        chain_done(e1)
            .derivation(O)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(O_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(O)
            .into_cache(c1)
            .keyed(Case::key())
            .into_cache(c2)
            .keyed(Case::key()),
    )
    .await;
    let fetched_at = t0() + Duration::hours(1);
    for hash in [O_OUT, B_OUT] {
        case.insert_cache_claim(hash, c1, None, None).await;
        case.insert_cache_claim(hash, c2, None, Some(fetched_at))
            .await;
    }
    case.insert_cache_claim(drv_hash(O), c1, None, None).await;
    case.ctx
        .worker_db
        .execute_unprepared(&format!(
            "UPDATE cached_path SET \"references\" = \
                 (SELECT hash || '-' || package FROM cached_path WHERE hash = '{O_OUT}') \
             WHERE hash = '{B_OUT}'; \
             UPDATE cached_path_signature SET reference_closure_established_at_cache_deletion_count = 0"
        ))
        .await
        .expect("B references O and every claim is marked");

    let report = gc_unused_cache_claims(&case, t0()).await;

    assert_eq!(report.deleted_claim_row_count, 1, "after 1: report");
    assert_eq!(
        case.signature(O_OUT, c1).await,
        None,
        "after 1: claim(O_OUT, C1)"
    );
    assert_eq!(
        case.cache_deleted_path_signature_count(c1).await,
        1,
        "after 1: garbage collection counted one deletion in C1"
    );
    assert_eq!(
        case.cache_deleted_path_signature_count(c2).await,
        0,
        "after 1: C2 lost no claim line, so its count is still 0"
    );
    let case_ref = &case;
    let store_path_claim_has_reference_closure_mark = |hash, cache| async move {
        case_ref
            .signature(hash, cache)
            .await
            .expect("the claim survives")
            .reference_closure_established_at_cache_deletion_count
            .is_some()
    };
    assert!(
        !store_path_claim_has_reference_closure_mark(B_OUT, c1).await,
        "After 1 round: B in C1 lost its mark because B had a reference to O."
    );
    assert!(
        store_path_claim_has_reference_closure_mark(drv_hash(O), c1).await,
        "After 1 round: keep the mark. There's no reference from O.drv in C1 to O."
    );
    assert!(
        store_path_claim_has_reference_closure_mark(B_OUT, c2).await,
        "after 1: C2 didn't lose the claim row, so B in C2 can keep its mark"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn used_claim_keeps_every_path_it_references_in_the_same_cache() {
    let (e1, c1, c2) = (EvaluationId::now_v7(), CacheId::now_v7(), CacheId::now_v7());
    let case = Case::start(
        chain(e1)
            .into_cache(c1)
            .keyed(Case::key())
            .into_cache(c2)
            .keyed(Case::key()),
    )
    .await;
    case.commit_nar(nar(SOURCE, "source")).await;
    case.commit_nar(commit_of(Y_OUT, "y", &[(SOURCE, "source")]))
        .await;
    case.commit_nar(commit_of(X_OUT, "x", &[(Y_OUT, "y")]))
        .await;
    case.sql("DELETE FROM cached_path_signature").await;
    for hash in [X_OUT, Y_OUT, SOURCE] {
        case.insert_cache_claim(hash, c1, None, None).await;
        case.insert_cache_claim(hash, c2, None, None).await;
    }
    let collect = async || {
        case.gc(GcRequest::UnusedCacheClaims {
            hashes: [X_OUT, Y_OUT, SOURCE].map(str::to_owned).to_vec(),
            unused_since: t0() + Duration::hours(1),
            deletable_before: t0() + Duration::hours(1),
            scanned_at: t0(),
        })
        .await
        .deleted_claim_row_count
    };

    case.sql(&format!(
        "UPDATE cached_path_signature SET pinned_at = now() \
         WHERE cache = '{c1}' AND store_path_hash = '{X_OUT}'"
    ))
    .await;
    assert_eq!(collect().await, 3, "only the claims of C2 are deleted");
    for hash in [X_OUT, Y_OUT, SOURCE] {
        assert!(case.signature(hash, c1).await.is_some(), "pinned X: {hash}");
        assert!(case.signature(hash, c2).await.is_none(), "C2: {hash}");
    }

    case.sql(&format!(
        "UPDATE cached_path_signature SET pinned_at = NULL; \
         UPDATE cached_path_signature SET last_fetched_at = '{}' \
         WHERE store_path_hash = '{Y_OUT}'",
        t0() + Duration::hours(2)
    ))
    .await;
    assert_eq!(collect().await, 1, "a read of Y keeps SOURCE, not X");
    assert!(case.signature(SOURCE, c1).await.is_some());

    case.sql("UPDATE cached_path_signature SET last_fetched_at = NULL")
        .await;
    assert_eq!(collect().await, 2, "nothing is used any more");
    case.finish().await;
}

#[tokio::test]
async fn cached_path_signature_deletions_count_each_affected_cache_once_per_statement() {
    let (e1, c1, c2) = (EvaluationId::now_v7(), CacheId::now_v7(), CacheId::now_v7());
    let case = Case::start(
        chain_done(e1)
            .derivation(O)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(O_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(O)
            .into_cache(c1)
            .keyed(Case::key())
            .into_cache(c2)
            .keyed(Case::key()),
    )
    .await;
    for hash in [O_OUT, B_OUT] {
        for cache in [c1, c2] {
            case.insert_cache_claim(hash, cache, None, None).await;
        }
    }
    let counts = || async {
        (
            case.cache_deleted_path_signature_count(c1).await,
            case.cache_deleted_path_signature_count(c2).await,
        )
    };

    case.db
        .execute(&format!(
            "DELETE FROM cached_path_signature WHERE store_path_hash = '{O_OUT}' AND cache = '{c1}'"
        ))
        .await;
    assert_eq!(
        counts().await,
        (1, 0),
        "After 1: delete one claim row in C1 -> deletion count 1 for C1, 0 for C2."
    );

    case.db
        .execute(&format!(
            "DELETE FROM cached_path_signature WHERE store_path_hash IN ('{O_OUT}', '{B_OUT}')"
        ))
        .await;
    assert_eq!(
        counts().await,
        (2, 1),
        "After 2: one statement can delete 2 rows from C2 and 1 row from C1. Each count can increase by exactly 1."
    );

    case.insert_cache_claim(O_OUT, c2, None, None).await;
    case.db
        .execute(&format!("DELETE FROM cache WHERE id = '{c2}'"))
        .await;
    assert_eq!(
        (
            case.signature(O_OUT, c2).await,
            case.db
                .texts(&format!(
                    "SELECT cache::text FROM binary_cache_deleted_path_signature_count WHERE cache = '{c2}'"
                ))
                .await
                .len()
        ),
        (None, 0),
        "After 3: deleting C2 cascaded to its claim row and removed the delete count row."
    );
    case.finish().await;
}

#[tokio::test]
async fn c15_gc_orphan_object_probe_keeps_driver_and_input_source_keys_for_shared_builds_keeps_output_keys_only_for_non_terminal_builds_and_returns_candidate_keys_not_listed_in_db()
 {
    let (queued_source, aborted_source) = ("s".repeat(32), "r".repeat(32));
    let case = Case::start(
        shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(A)
            .inputs_recorded()
            .probed()
            .entry_point("pkg.a")
            .job()
            .output(A_OUT)
            .input_source(&format!("{queued_source}-src"))
            .derivation(B)
            .inputs_recorded()
            .probed()
            .job()
            .output(B_OUT)
            .input_source(&format!("{aborted_source}-src"))
            .build_status(BuildStatus::Aborted),
    )
    .await;
    let key = |hash: &str| format!("{hash}-x");
    let (a_drv, b_drv) = (
        key(&case.db.derivation(A).await.hash),
        key(&case.db.derivation(B).await.hash),
    );
    let unknown = key(&"m".repeat(32));
    let candidates = [
        a_drv,
        b_drv,
        key(A_OUT),
        key(B_OUT),
        key(&queued_source),
        key(&aborted_source),
        unknown.clone(),
    ];

    let report = case
        .gc(GcRequest::OrphanObjects {
            object_storage_keys: candidates.to_vec(),
        })
        .await;

    let mut orphans = report.unreferenced_orphan_object_storage_keys;
    orphans.sort();
    let mut expected = vec![key(B_OUT), unknown];
    expected.sort();
    assert_eq!(orphans, expected);
    case.finish().await;
}

#[tokio::test]
async fn gc_removes_deleted_derivations_from_memory() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .build_status(BuildStatus::Queued)
            .derivation(O)
            .inputs_recorded()
            .build_status(BuildStatus::Skipped)
            .created_at(older_than_the_scan()),
    )
    .await;
    let (a, o) = (case.db.id_of(A).await, case.db.id_of(O).await);
    let graph = &case.ctx.memory.derivation_dependencies;
    let in_memory = |id, hash: &str, name: &str| EvaluationDerivation {
        id,
        hash: hash.to_owned(),
        name: name.to_owned(),
        drv_file_reported: true,
        build_dependency_ids: Vec::new(),
    };
    graph.add_derivations(
        None,
        &[
            in_memory(a, drv_hash(A), "a"),
            in_memory(o, drv_hash(O), "o"),
        ],
    );

    let report = gc_derivations(&case, &[A, O]).await;

    assert_eq!(report.deleted_derivations, vec![o]);
    assert_eq!(graph.closure_member_ids(o), None, "O left memory");
    assert_eq!(graph.closure_member_ids(a), Some(vec![a]), "A stays");
    assert_eq!(graph.len(), 1);
    case.finish().await;
}

async fn path_closure_completeness_row(case: &Case, hash: &str) -> Option<String> {
    case.db
        .texts(&format!(
            "SELECT missing_references || '/' || is_missing FROM path_closure_completeness \
             WHERE hash = '{hash}'"
        ))
        .await
        .into_iter()
        .next()
}

async fn count_references_by_referrer(case: &Case, hash: &str) -> i64 {
    case.count(&format!(
        "SELECT count(*) FROM store_path_reference WHERE referrer = '{hash}'"
    ))
    .await
}

#[tokio::test]
async fn c16_derivation_gc_of_the_last_owner_drops_the_references_of_its_path_and_settles_the_path_while_still_referenced()
 {
    let case = Case::start(
        shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(O)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(O_OUT)
            .build_status(BuildStatus::Skipped)
            .created_at(older_than_the_scan())
            .cached_path(X_OUT, "x")
            .references(&[(O_OUT, "o")]),
    )
    .await;
    case.upstream_hits(&[(O_OUT, narinfo(&[(O_OUT, "o"), (N_OUT, "n")]))])
        .await;
    assert_eq!(
        count_references_by_referrer(&case, O_OUT).await,
        1,
        "before: O_OUT -> N_OUT"
    );
    assert!(
        path_closure_completeness_row(&case, N_OUT).await.is_some(),
        "before: row of N_OUT"
    );
    case.zero_drift("step 1").await;

    let report = gc_derivations(&case, &[O]).await;

    assert_eq!(report.deleted_derivations.len(), 1, "after 2: O is deleted");
    assert_eq!(
        count_references_by_referrer(&case, O_OUT).await,
        0,
        "after 2: references of O_OUT"
    );
    assert_eq!(
        path_closure_completeness_row(&case, N_OUT).await,
        None,
        "after 2: row of N_OUT"
    );
    assert_eq!(
        path_closure_completeness_row(&case, O_OUT).await.as_deref(),
        Some("0/false"),
        "after 2: row of O_OUT"
    );
    assert_eq!(
        path_closure_completeness_row(&case, X_OUT).await.as_deref(),
        Some("0/false"),
        "after 2: row of X_OUT"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn c17_retiring_a_cached_path_without_a_producer_drops_its_references_and_settles_it_while_still_referenced()
 {
    let case = Case::start(
        shape()
            .evaluation(EvaluationId::now_v7())
            .cached_path(Y_OUT, "y")
            .references(&[(N_OUT, "n")])
            .cached_path(X_OUT, "x")
            .references(&[(Y_OUT, "y")]),
    )
    .await;
    assert_eq!(
        count_references_by_referrer(&case, Y_OUT).await,
        1,
        "before: Y_OUT -> N_OUT"
    );
    assert!(
        path_closure_completeness_row(&case, N_OUT).await.is_some(),
        "before: row of N_OUT"
    );

    let id = case.cached_path(Y_OUT).await.id;
    case.gc(GcRequest::RetireCachedPathsWithMissingNarFiles { ids: vec![id] })
        .await;

    assert!(
        !stored(&case, Y_OUT).await,
        "after 1: cached_path(Y_OUT) gone"
    );
    assert_eq!(
        count_references_by_referrer(&case, Y_OUT).await,
        0,
        "after 1: references of Y_OUT"
    );
    assert_eq!(
        path_closure_completeness_row(&case, N_OUT).await,
        None,
        "after 1: row of N_OUT"
    );
    assert_eq!(
        path_closure_completeness_row(&case, Y_OUT).await.as_deref(),
        Some("0/false"),
        "after 1: row of Y_OUT"
    );
    assert_eq!(
        path_closure_completeness_row(&case, X_OUT).await.as_deref(),
        Some("0/false"),
        "after 1: row of X_OUT"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}
