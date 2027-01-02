/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use futures::future::{join, join_all};
use gradient_entity::cache_upstream;
use gradient_entity::ids::CacheUpstreamId;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::ids::cache_id;
use gradient_fixtures::rows;
use sea_orm::{ActiveModelTrait, IntoActiveModel};

const GRAPH_SHAPES: [&str; 4] = ["chain", "diamond", "cycle", "random"];
const RANDOM_GRAPHS_PER_SHAPE: u32 = 100;
const CHAIN_LENGTH: usize = 96;
const SEGMENT_LENGTH: usize = 4;

const TEST_FUNCTIONS_SQL: &str = r#"
CREATE FUNCTION insert_cached_paths(hashes text[]) RETURNS void LANGUAGE sql AS $$
    INSERT INTO cached_path (id, hash, package, created_at, nar_hash, nar_size, nar_object_storage_key)
    SELECT gen_random_uuid(), h, 'package', now(), 'hash', 1, h FROM unnest(hashes) h
     WHERE NOT EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = h)
$$;

CREATE FUNCTION insert_path_producers(hashes text[]) RETURNS void LANGUAGE sql AS $$
    INSERT INTO derivation (id, created_at, hash, name, inputs_recorded)
    SELECT h::uuid, now(), h, 'package', true FROM unnest(hashes) h;
    INSERT INTO derivation_output (id, derivation, name, hash, package, created_at)
    SELECT h::uuid, h::uuid, 'out', h, 'package', now() FROM unnest(hashes) h;
    INSERT INTO derivation_build (id, derivation, status, created_at, updated_at)
    SELECT h::uuid, h::uuid, 2, now(), now() FROM unnest(hashes) h
$$;

CREATE FUNCTION reference_missing_runtime_deps(hashes text[])
RETURNS TABLE(hash text, missing_references integer, is_missing boolean) LANGUAGE sql AS $$
    WITH RECURSIVE paths AS MATERIALIZED (
        SELECT h.hash, EXISTS (SELECT 1 FROM derivation_output o WHERE o.hash = h.hash) AS produced,
               EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = h.hash)
               OR EXISTS (SELECT 1 FROM derivation_output o JOIN cache_upstream u ON u.id = o.verified_by_upstream
                           WHERE o.hash = h.hash AND o.external_url IS NOT NULL AND u.never_copy_to_cache AND u.active) AS stored
          FROM unnest(hashes) AS h(hash)
    ), missing AS (
        SELECT p.hash FROM paths p WHERE p.produced AND NOT p.stored
        UNION
        SELECT p.hash FROM missing m JOIN store_path_reference r ON r.referenced = m.hash
          JOIN paths p ON p.hash = r.referrer AND p.stored
    )
    SELECT p.hash, (SELECT count(*)::integer FROM store_path_reference r JOIN missing m ON m.hash = r.referenced
                     WHERE r.referrer = p.hash), EXISTS (SELECT 1 FROM missing m WHERE m.hash = p.hash)
      FROM paths p
$$;

CREATE FUNCTION test_recompute_missing_runtime_deps_matches_expected(seed integer, shape text)
RETURNS SETOF text LANGUAGE plpgsql AS $$
#variable_conflict use_variable
DECLARE
    size integer;
    hashes text[];
    unknown text := md5(format('unknown %s %s', shape, seed));
    upstream uuid := (SELECT id FROM cache_upstream ORDER BY active = (seed % 5 > 0) DESC LIMIT 1);
    producers uuid[];
    changed text[];
    path_hashes_with_changed_counter_rows text[];
    frontier text[];
    missing_before text[];
    complete_before uuid[];
    complete_build_ids uuid[];
    no_longer_complete_builds uuid[];
    function_ids_to_recheck uuid[];
BEGIN
    PERFORM setseed(seed / 1000000.0);
    size := 2 + floor(random() * 12);
    hashes := ARRAY(SELECT md5(format('%s %s %s', shape, seed, i)) FROM generate_series(1, size) i);
    INSERT INTO store_path_reference (referrer, referenced)
    SELECT hashes[i], hashes[j] FROM generate_series(1, size) i, generate_series(1, size) j
     WHERE i <> j AND CASE shape
               WHEN 'chain' THEN j = i + 1
               WHEN 'diamond' THEN CASE i % 3 WHEN 1 THEN j IN (i + 1, i + 2) WHEN 2 THEN j = i + 2 ELSE j = i + 1 END
               WHEN 'cycle' THEN j = i % size + 1 OR random() < 0.5 / size
               ELSE random() < 2.0 / size
           END
    UNION SELECT h, unknown FROM unnest(hashes) h WHERE random() < 0.05;

    producers := ARRAY(SELECT gen_random_uuid() FROM generate_series(1, size));
    INSERT INTO derivation (id, created_at, hash, name, inputs_recorded)
    SELECT p, now(), replace(p::text, '-', ''), 'package', true FROM unnest(producers) p;
    INSERT INTO derivation_output (id, derivation, name, hash, package, created_at, external_url, verified_by_upstream)
    SELECT gen_random_uuid(), producers[i], name, hashes[path], 'package', now(),
           CASE WHEN held THEN 'https://upstream.invalid' END, CASE WHEN held THEN upstream END
      FROM (SELECT i, 'out' AS name, i AS path, random() < 0.1 AS held FROM generate_series(1, size) i
             WHERE random() < 0.85
             UNION ALL
            SELECT i, 'dev', 1 + floor(random() * size)::integer, false FROM generate_series(1, size) i
             WHERE random() < 0.3) outputs;
    INSERT INTO derivation_build (id, derivation, status, created_at, updated_at, wanted, unneeded_outputs)
    SELECT gen_random_uuid(), p, 2, now(), now(), random() < 0.5,
           CASE WHEN random() < 0.2 THEN ARRAY['dev'] ELSE '{}'::text[] END
      FROM unnest(producers) p WHERE random() < 0.9;
    PERFORM insert_cached_paths(ARRAY(SELECT h FROM unnest(hashes) h WHERE random() < 0.5));
    INSERT INTO path_closure_completeness (hash, missing_references, is_missing)
    SELECT * FROM reference_missing_runtime_deps(hashes);

    changed := ARRAY(SELECT h FROM unnest(hashes) h WHERE random() < 0.5);
    DELETE FROM cached_path WHERE hash = ANY(changed) AND random() < 0.2;
    PERFORM insert_cached_paths(ARRAY(SELECT h FROM unnest(changed) h WHERE random() < 0.8));
    DELETE FROM store_path_reference WHERE referrer = ANY(changed) AND random() < 0.1;
    INSERT INTO store_path_reference (referrer, referenced)
    SELECT c, h FROM unnest(changed) c, unnest(hashes) h WHERE h <> c AND random() < 0.3 / size
    ON CONFLICT DO NOTHING;
    IF random() < 0.3 THEN
        path_hashes_with_changed_counter_rows := ARRAY(SELECT c FROM unnest(changed) c WHERE NOT EXISTS (
            SELECT 1 FROM store_path_reference r WHERE r.referenced = c AND r.referrer <> ALL(changed)));
        DELETE FROM path_closure_completeness WHERE hash = ANY(path_hashes_with_changed_counter_rows) AND random() < 0.5;
        UPDATE path_closure_completeness SET missing_references = floor(random() * 3), is_missing = random() < 0.5
         WHERE hash = ANY(path_hashes_with_changed_counter_rows) AND random() < 0.5;
    END IF;
    UPDATE derivation_build b SET missing_runtime_deps =
           (SELECT count(*) FROM derivation_output o
              JOIN path_closure_completeness c ON c.hash = o.hash AND c.missing_references > 0
             WHERE o.derivation = b.derivation AND o.name <> ALL(b.unneeded_outputs))
     WHERE b.derivation = ANY(producers);

    frontier := ARRAY(
        SELECT h FROM (SELECT unnest(changed) AS h
                       UNION ALL SELECT h FROM unnest(hashes) h WHERE random() < 0.2
                       UNION ALL SELECT unknown WHERE random() < 0.2
                       UNION ALL SELECT NULL WHERE random() < 0.1) paths ORDER BY random());
    missing_before := ARRAY(SELECT hash FROM path_closure_completeness WHERE hash = ANY(hashes) AND is_missing);
    complete_before := ARRAY(SELECT derivation FROM derivation_build
                              WHERE derivation = ANY(producers) AND missing_runtime_deps = 0);

    WITH returned AS MATERIALIZED (
        SELECT * FROM recompute_missing_runtime_deps(frontier) WITH ORDINALITY AS r(derivation, complete, position)
    ), net AS (
        SELECT derivation, (array_agg(complete ORDER BY position))[1] AS first,
               (array_agg(complete ORDER BY position DESC))[1] AS last
          FROM returned WHERE complete IS NOT NULL GROUP BY derivation
    )
    SELECT ARRAY(SELECT derivation FROM net WHERE first AND last),
           ARRAY(SELECT derivation FROM net WHERE NOT first AND NOT last),
           ARRAY(SELECT derivation FROM returned WHERE complete IS NULL)
      INTO complete_build_ids, no_longer_complete_builds, function_ids_to_recheck;

    RETURN QUERY
    WITH expected AS MATERIALIZED (
        SELECT * FROM reference_missing_runtime_deps(hashes)
    ), expected_builds AS MATERIALIZED (
        SELECT b.derivation, b.missing_runtime_deps, b.derivation = ANY(complete_before) AS was_complete,
               (SELECT count(*) FROM derivation_output o JOIN expected e ON e.hash = o.hash AND e.missing_references > 0
                 WHERE o.derivation = b.derivation AND o.name <> ALL(b.unneeded_outputs)) AS expected_missing_runtime_deps,
               NOT EXISTS (SELECT 1 FROM derivation_output o
                            WHERE o.derivation = b.derivation AND o.name <> ALL(b.unneeded_outputs)
                              AND NOT EXISTS (SELECT 1 FROM cached_path cp WHERE cp.hash = o.hash)
                              AND NOT EXISTS (SELECT 1 FROM cache_upstream u
                                               WHERE u.id = o.verified_by_upstream AND u.active)) AS present
          FROM derivation_build b WHERE b.derivation = ANY(producers)
    ), changed_references AS MATERIALIZED (
        SELECT r.referrer, r.referenced FROM expected e JOIN store_path_reference r ON r.referenced = e.hash
         WHERE e.is_missing <> (e.hash = ANY(missing_before))
    ), wrong(difference) AS (
        SELECT format('path %s has %s %s, expected %s %s', e.hash, c.missing_references, c.is_missing,
                      e.missing_references, e.is_missing)
          FROM expected e LEFT JOIN path_closure_completeness c ON c.hash = e.hash
         WHERE (c.missing_references, c.is_missing) IS DISTINCT FROM (e.missing_references, e.is_missing)
        UNION ALL
        SELECT format('build %s has %s, expected %s', derivation, missing_runtime_deps, expected_missing_runtime_deps)
          FROM expected_builds WHERE missing_runtime_deps <> expected_missing_runtime_deps
        UNION ALL
        SELECT format('completeness change of build %s', derivation) FROM expected_builds
         WHERE (derivation = ANY(complete_build_ids), derivation = ANY(no_longer_complete_builds))
               <> (present AND NOT was_complete AND expected_missing_runtime_deps = 0,
                   present AND was_complete AND expected_missing_runtime_deps > 0)
        UNION ALL
        SELECT format('no recheck of build %s', o.derivation) FROM changed_references r
          JOIN derivation_output o ON o.hash = r.referrer
         WHERE o.derivation <> ALL(function_ids_to_recheck)
        UNION ALL
        SELECT format('no recheck of wanted build %s', b.derivation) FROM changed_references r
          JOIN derivation_output o ON o.hash = r.referenced
          JOIN derivation_build b ON b.derivation = o.derivation AND b.wanted
         WHERE b.derivation <> ALL(function_ids_to_recheck)
    )
    SELECT format('%s %s: %s', shape, seed, difference) FROM wrong;
END $$;
"#;

async fn insert_user_with_upstream_caches(db: &TestDatabase) {
    let connection = db.connection();
    rows::user()
        .into_active_model()
        .insert(&connection)
        .await
        .expect("the user inserts");
    rows::cache()
        .into_active_model()
        .insert(&connection)
        .await
        .expect("the cache inserts");
    for active in [true, false] {
        cache_upstream::Model {
            active,
            never_copy_to_cache: true,
            ..rows::external_upstream(
                CacheUpstreamId::now_v7(),
                cache_id(),
                "https://upstream.invalid",
                "upstream.invalid-1:AAAA",
            )
        }
        .into_active_model()
        .insert(&connection)
        .await
        .expect("the upstream cache inserts");
    }
}

async fn count_missing_runtime_deps(db: &TestDatabase) -> [String; 2] {
    db.texts(
        "SELECT count(*)::text FROM path_closure_completeness WHERE is_missing OR missing_references > 0 \
         UNION ALL SELECT count(*)::text FROM derivation_build WHERE missing_runtime_deps > 0",
    )
    .await
    .try_into()
    .expect("two counts")
}

#[tokio::test]
async fn recompute_missing_runtime_deps_on_random_graphs_matches_computed_result() {
    let db = TestDatabase::create().await;
    db.execute(TEST_FUNCTIONS_SQL).await;
    insert_user_with_upstream_caches(&db).await;

    let differences = join_all(GRAPH_SHAPES.map(|shape| {
        let db = &db;
        async move {
            db.texts(&format!(
                "SELECT d FROM generate_series(1, {RANDOM_GRAPHS_PER_SHAPE}) seed, \
                 LATERAL test_recompute_missing_runtime_deps_matches_expected(seed, '{shape}') d"
            ))
            .await
        }
    }))
    .await
    .concat();
    let for_no_paths = db
        .texts("SELECT derivation::text FROM recompute_missing_runtime_deps('{}')")
        .await;

    assert_eq!(differences, Vec::<String>::new());
    assert_eq!(for_no_paths, Vec::<String>::new());
    db.finish().await;
}

#[tokio::test]
async fn ring_and_mutual_refs_complete_after_last_ref_deleted() {
    for (length, waiting_position) in [(5, 2), (40, 20), (150, 75)] {
        let db = TestDatabase::create().await;
        db.execute(TEST_FUNCTIONS_SQL).await;
        let paths =
            format!("ARRAY(SELECT md5('ring ' || i) FROM generate_series(1, {length} - 1) i)");
        let last = format!("md5('ring {length}')");
        let mutually_referencing_path_hashes_sql = "ARRAY[md5('first'), md5('second')]";
        db.execute(&format!(
            "INSERT INTO store_path_reference (referrer, referenced) \
             SELECT md5('ring ' || i), md5('ring ' || i % {length} + 1) \
               FROM generate_series(1, {length}) i \
             UNION VALUES (md5('ring {waiting_position}'), md5('absent')), \
                          (md5('first'), md5('second')), (md5('second'), md5('first')), \
                          (md5('first'), md5('never stored')); \
             SELECT insert_path_producers({paths} || {mutually_referencing_path_hashes_sql} \
                                          || ARRAY[md5('absent'), md5('never stored')]); \
             SELECT insert_cached_paths({paths} || {mutually_referencing_path_hashes_sql}); \
             SELECT recompute_missing_runtime_deps(ARRAY(SELECT hash FROM derivation) || {last})"
        ))
        .await;
        assert_eq!(
            count_missing_runtime_deps(&db).await,
            [waiting_position + 5, waiting_position + 2].map(|count| count.to_string())
        );

        db.execute(&format!(
            "DELETE FROM store_path_reference WHERE referenced = md5('never stored'); \
             SELECT insert_cached_paths(ARRAY[md5('absent'), {last}]); \
             SELECT recompute_missing_runtime_deps(ARRAY[md5('absent'), md5('first'), {last}])"
        ))
        .await;
        assert_eq!(count_missing_runtime_deps(&db).await, ["1", "0"]);
        db.finish().await;
    }
}

async fn save_path_segment(db: &TestDatabase, start: usize) {
    let end = start + SEGMENT_LENGTH;
    db.execute(&format!(
        "BEGIN; \
         INSERT INTO store_path_reference (referrer, referenced) \
         SELECT md5('path ' || i), md5('path ' || i - 1) FROM generate_series({start} + 1, {end}) i; \
         SELECT insert_cached_paths(ARRAY( \
             SELECT md5('path ' || i) FROM generate_series({start} + 1, {end}) i)); \
         SELECT recompute_missing_runtime_deps(ARRAY( \
             SELECT md5('path ' || i) FROM generate_series({start}, {end}) i)); \
         COMMIT"
    ))
    .await;
}

#[tokio::test]
async fn concurrent_chain_stores() {
    let db = TestDatabase::create().await;
    db.execute(TEST_FUNCTIONS_SQL).await;
    db.execute(&format!(
        "SELECT insert_path_producers(ARRAY( \
             SELECT md5('path ' || i) FROM generate_series(0, {CHAIN_LENGTH}) i)); \
         SELECT recompute_missing_runtime_deps(ARRAY(SELECT hash FROM derivation))"
    ))
    .await;

    let segments = CHAIN_LENGTH / SEGMENT_LENGTH;
    let save_every_other_segment = async |first: usize| {
        for segment in (first..segments).step_by(2).rev() {
            save_path_segment(&db, segment * SEGMENT_LENGTH).await;
        }
    };
    join(save_every_other_segment(0), save_every_other_segment(1)).await;
    assert_eq!(
        count_missing_runtime_deps(&db).await,
        [(CHAIN_LENGTH + 1).to_string(), CHAIN_LENGTH.to_string()]
    );

    db.execute(
        "SELECT insert_cached_paths(ARRAY[md5('path 0')]); \
         SELECT recompute_missing_runtime_deps(ARRAY[md5('path 0')])",
    )
    .await;
    assert_eq!(count_missing_runtime_deps(&db).await, ["0", "0"]);
    db.finish().await;
}
