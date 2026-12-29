/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_entity::{cache, project_cache};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::rows::{cache_with_id, project_cache_link};
use gradient_fixtures::shape::shape;
use gradient_fixtures::store_path_content_variants::{BUILD_A, BUILD_B};
use gradient_util::nar::single_file_nar;
use gradient_wire::types::DerivationOutput;
use sea_orm::sqlx::postgres::PgConnectOptions;
use sea_orm::{EntityTrait as _, IntoActiveModel as _};

const INPUT_SOURCE: &str = "/nix/store/0c0v1aqy6l8gwn3bn7qn8rcnzvz6phhj-builder.sh";
const OUTPUT: &str = "/nix/store/1b1v1aqy6l8gwn3bn7qn8rcnzvz6phhj-hello";

fn drv_text(system: &str, padding: usize) -> Vec<u8> {
    format!(
        r#"Derive([("out","{OUTPUT}","","")],[],["{INPUT_SOURCE}"],"{system}","/bin/sh",[],[("name","hello"),("padding","{padding}"),("timeout","3600")])"#,
        padding = "x".repeat(padding)
    )
    .into_bytes()
}

fn store_hash_of(text: &[u8]) -> String {
    let references: StorePathSet =
        [
            NixStorePath::from_base_path(INPUT_SOURCE.trim_start_matches("/nix/store/"))
                .expect("a valid input source"),
        ]
        .into_iter()
        .collect();
    let path = path_for(
        "hello.drv",
        &ContentAddress::Text(Sha256::digest(text)),
        &references,
    )
    .expect("a text store path")
    .to_string();
    path.split_once('-').expect("a base path").0.to_owned()
}

struct StoredDrv {
    db: TestDatabase,
    nar_storage: NarStore,
    trusting: ProjectId,
    other: ProjectId,
    drv_path: String,
    hash: String,
}

impl StoredDrv {
    async fn new(path_text: &[u8], stored_text: &[u8]) -> Self {
        Self::on_instance(path_text, stored_text, false).await
    }

    async fn on_instance(path_text: &[u8], stored_text: &[u8], isolate_projects: bool) -> Self {
        let hash = store_hash_of(path_text);
        let (trusting, other) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let db = TestDatabase::create_on(PgConnectOptions::new().options([(
            gradient_db::store_path_content_variant_trust::ISOLATE_PROJECTS_SETTING_NAME,
            isolate_projects,
        )]))
        .await;
        shape()
            .evaluation(trusting)
            .derivation(BUILD_A)
            .job()
            .cached_path(&hash, "hello.drv")
            .evaluation(other)
            .derivation(BUILD_B)
            .job()
            .insert_into(&db.connection())
            .await;
        let dir = std::env::temp_dir().join(format!("gradient-graph-drv-{}", uuid::Uuid::now_v7()));
        let nar_storage = NarStore::local(&dir).expect("the NAR store opens");
        let compressed = zstd::encode_all(single_file_nar(stored_text, false).as_slice(), 0)
            .expect("zstd compresses the NAR");
        nar_storage
            .put(&format!("{hash}-abc"), compressed)
            .await
            .expect("the NAR is stored");
        Self {
            trusting: db.project_of(trusting).await,
            other: db.project_of(other).await,
            db,
            nar_storage,
            drv_path: format!("/nix/store/{hash}-hello.drv"),
            hash,
        }
    }

    async fn store_older_drv_variant_for_same_store_path_that_ranks_first(
        &self,
        stored_text: &[u8],
    ) {
        let hash = &self.hash;
        let key = format!("{hash}-{}", uuid::Uuid::now_v7().simple());
        let compressed = zstd::encode_all(single_file_nar(stored_text, false).as_slice(), 0)
            .expect("zstd compresses the NAR");
        self.nar_storage
            .put(&key, compressed)
            .await
            .expect("The store can contain an additional variant.");
        self.db
            .execute(&format!(
                "WITH copy AS (INSERT INTO cached_path \
                   SELECT (jsonb_populate_record(NULL::cached_path, to_jsonb(c) || jsonb_build_object( \
                     'id', uuidv7(), 'nar_object_storage_key', '{key}', 'nar_hash', 'sha256:{key}', \
                     'created_at', (SELECT min(created_at) FROM cached_path WHERE hash = '{hash}') \
                                   - interval '1 minute'))).* \
                   FROM cached_path c WHERE c.nar_object_storage_key = '{hash}-abc' RETURNING id) \
                 INSERT INTO store_path_content_producer (id, cached_path, kind, worker_registration, created_at) \
                 SELECT uuidv7(), copy.id, p.kind, p.worker_registration, p.created_at \
                 FROM copy, store_path_content_producer p JOIN cached_path c ON c.id = p.cached_path \
                 WHERE c.nar_object_storage_key = '{hash}-abc'"
            ))
            .await;
    }

    async fn in_database(stored_text: &[u8], isolate_projects: bool) -> Self {
        let text = drv_text("x86_64-linux", 0);
        let stored = Self::on_instance(&text, &text, isolate_projects).await;
        stored
            .db
            .replace_nar_with_derivation_text(&stored.hash, stored_text, &[])
            .await;
        stored
    }

    async fn share_cache(&self, reader_mode: CacheSubscriptionMode) -> CacheId {
        let shared_id = CacheId::now_v7();
        let shared = cache::Model {
            created_by: None,
            ..cache_with_id(shared_id, "shared", UserId::now_v7())
        };
        let links = [
            (self.trusting, CacheSubscriptionMode::ReadWrite),
            (self.other, reader_mode),
        ]
        .map(|(project, mode)| {
            project_cache_link(ProjectCacheId::now_v7(), project, shared.id, mode)
                .into_active_model()
        });
        let connection = self.db.connection();
        cache::Entity::insert(shared.into_active_model())
            .exec(&connection)
            .await
            .expect("the cache is stored");
        project_cache::Entity::insert_many(links)
            .exec(&connection)
            .await
            .expect("both projects use the cache");
        shared_id
    }

    async fn read(
        &self,
        project: ProjectId,
    ) -> anyhow::Result<Option<StorePathVerifiedDerivationRecord>> {
        load_verified_trusted_derivation_record(
            &self.db.connection(),
            &self.nar_storage,
            Arc::new(IdentityMapping),
            project,
            &self.drv_path,
        )
        .await
    }
}

#[tokio::test]
async fn test_drv_file_with_matching_text_gives_derivation_record() {
    let text = drv_text("x86_64-linux", 0);
    let stored = StoredDrv::new(&text, &text).await;

    let record = stored
        .read(stored.trusting)
        .await
        .expect("the read succeeds")
        .expect("The project trusted the stored variant. The text matched its store path, so the reader returned the record.")
        .to_discovered_derivation();

    assert_eq!(
        (
            record.architecture.as_str(),
            record.outputs,
            record.input_sources,
            record.timeout_secs
        ),
        (
            "x86_64-linux",
            vec![DerivationOutput {
                name: "out".into(),
                path: OUTPUT.into(),
            }],
            vec![INPUT_SOURCE.to_owned()],
            Some(3600)
        ),
        "The record has the architecture, outputs, input sources and build timeout from the file."
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn test_drv_file_stored_by_other_project_is_found_without_project_isolation() {
    let text = drv_text("x86_64-linux", 0);
    let stored = StoredDrv::on_instance(&text, &text, false).await;

    let record = stored.read(stored.other).await.expect("the read succeeds");

    assert!(
        record.is_some(),
        "Every project trusts a stored .drv file while projects share stored paths."
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn test_drv_file_stored_by_other_project_is_not_found_under_project_isolation() {
    let text = drv_text("x86_64-linux", 0);
    let stored = StoredDrv::on_instance(&text, &text, true).await;

    let record = stored.read(stored.other).await.expect("the read succeeds");

    assert!(
        record.is_none(),
        "Isolated projects don't trust a .drv file of another project whose store path the server never computed."
    );
    stored.db.finish().await;
}

fn compressed(text: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(text, 0).expect("zstd compresses the text")
}

#[tokio::test]
async fn test_drv_text_in_database_is_readable_by_its_reporter_after_its_evaluation_is_gone() {
    let text = drv_text("x86_64-linux", 0);
    let stored = StoredDrv::in_database(&compressed(&text), true).await;
    stored.db.execute("DELETE FROM build_job").await;
    stored.db.execute("DELETE FROM evaluation").await;

    let record = stored
        .read(stored.trusting)
        .await
        .expect("the read succeeds");

    assert_eq!(
        record.map(|record| record.verified_derivation_file_bytes().to_vec()),
        Some(text)
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn test_drv_text_in_database_reaches_another_project_only_without_isolation() {
    let text = compressed(&drv_text("x86_64-linux", 0));
    for isolate_projects in [false, true] {
        let stored = StoredDrv::in_database(&text, isolate_projects).await;

        let record = stored.read(stored.other).await.expect("the read succeeds");

        assert_eq!(record.is_some(), !isolate_projects);
        stored.db.finish().await;
    }
}

#[tokio::test]
async fn test_drv_text_in_database_reaches_an_isolated_project_that_reads_a_cache_of_its_reporter()
{
    let text = compressed(&drv_text("x86_64-linux", 0));
    for (reader_mode, writable_at_report, readable) in [
        (CacheSubscriptionMode::ReadOnly, true, true),
        (CacheSubscriptionMode::ReadOnly, false, false),
        (CacheSubscriptionMode::WriteOnly, true, false),
    ] {
        let stored = StoredDrv::in_database(&text, true).await;
        let shared = stored.share_cache(reader_mode.clone()).await;
        if writable_at_report {
            stored
                .db
                .execute(&format!(
                    "UPDATE derivation_text_producer SET writable_cache_uuids = ARRAY['{shared}'::uuid]"
                ))
                .await;
        }

        let record = stored.read(stored.other).await.expect("the read succeeds");

        assert_eq!(
            record.is_some(),
            readable,
            "mode {reader_mode:?}, writable at the report: {writable_at_report}"
        );
        stored.db.finish().await;
    }
}

#[tokio::test]
async fn test_damaged_drv_text_in_database_is_refused() {
    let honest = compressed(&drv_text("x86_64-linux", 0));
    let swapped = compressed(&drv_text("aarch64-linux", 0));
    for damaged in [&honest[..honest.len() / 2], &swapped, b"no archive"] {
        let stored = StoredDrv::in_database(damaged, false).await;

        let refused = stored.read(stored.trusting).await;
        assert!(refused.is_err_and(|e| e.is::<crate::BuildRequestRefusedError>()));
        stored.db.finish().await;
    }
}

#[tokio::test]
async fn test_drv_text_saved_during_the_check_of_a_damaged_text_stays() {
    let valid = compressed(&drv_text("x86_64-linux", 0));
    let stored = StoredDrv::in_database(&valid, false).await;
    let db = stored.db.connection();
    let readable = readable_derivations(&db, stored.trusting, std::slice::from_ref(&stored.hash))
        .await
        .expect("the lookup succeeds");
    let derivation = readable[&stored.hash].derivation;

    for (checked, deleted) in [(b"damaged".to_vec(), false), (valid, true)] {
        assert_eq!(
            delete_derivation_text(&db, derivation, checked)
                .await
                .expect("the statement succeeds"),
            deleted
        );
        let text = read_compressed_derivation_text(&db, derivation)
            .await
            .expect("the read succeeds");
        assert_eq!(text.is_none(), deleted);
    }
    stored.db.finish().await;
}

#[tokio::test]
async fn test_drv_text_in_database_is_deleted_with_its_derivation() {
    let text = compressed(&drv_text("x86_64-linux", 0));
    let stored = StoredDrv::in_database(&text, false).await;

    stored
        .db
        .execute(&format!(
            "DELETE FROM derivation WHERE hash = '{}'",
            stored.hash
        ))
        .await;

    let record = stored
        .read(stored.trusting)
        .await
        .expect("the read succeeds");
    assert!(record.is_none());
    stored.db.finish().await;
}

#[tokio::test]
async fn test_batch_read_gives_results_in_order_for_a_file_named_twice_and_stops_at_the_untrusted_file()
 {
    let text = drv_text("x86_64-linux", 0);
    let stored = StoredDrv::new(&text, &text).await;
    let never_uploaded = format!(
        "/nix/store/{}-hello.drv",
        store_hash_of(&drv_text("aarch64-linux", 0))
    );

    let results = load_verified_trusted_derivation_records(
        &stored.db.connection(),
        &stored.nar_storage,
        &StorePathMapper::for_project(Arc::new(IdentityMapping), stored.trusting)
            .await
            .expect("the identity mapping resolves"),
        stored.trusting,
        &[
            stored.drv_path.clone(),
            stored.drv_path.clone(),
            never_uploaded,
            stored.drv_path.clone(),
        ],
    )
    .await
    .expect("the variant lookup succeeds");

    let found = results
        .iter()
        .map(|result| {
            result.as_ref().map(|record| {
                record
                    .as_ref()
                    .map(|record| record.derivation_file_store_path().to_owned())
            })
        })
        .collect::<Vec<_>>();
    assert!(
        matches!(
            found.as_slice(),
            [Ok(Some(first)), Ok(Some(second)), Ok(None)]
                if [first, second].iter().all(|path| **path == format!("{}-hello.drv", stored.hash))
        ),
        "The batch gives the record of the trusted file for both of its mentions and ends at the file without a trusted copy: {found:?}"
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn test_drv_file_whose_text_does_not_hash_to_its_store_path_is_refused() {
    let stored = StoredDrv::new(&drv_text("x86_64-linux", 0), &drv_text("aarch64-linux", 0)).await;

    let refused = stored.read(stored.trusting).await;

    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.to_string().contains("does not match its store path")),
        "Saved files whose text hash does not match the store path fail the assertion."
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn test_drv_file_reader_returns_trusted_variant_whose_text_hashes_to_its_store_path_when_mismatching_variant_ranks_higher()
 {
    let honest = drv_text("x86_64-linux", 0);
    let stored = StoredDrv::new(&honest, &honest).await;
    stored
        .store_older_drv_variant_for_same_store_path_that_ranks_first(&drv_text("aarch64-linux", 0))
        .await;

    let record = stored
        .read(stored.trusting)
        .await
        .expect("the read succeeds")
        .expect("The validation checks accept the honest lower-ranked variant, so the reader can return it.")
        .to_discovered_derivation();

    assert_eq!(
        record.architecture, "x86_64-linux",
        "The reader can skip the mismatching higher-ranked variant and return the record of the honest variant."
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn test_drv_file_refuses_too_many_mismatching_variants_above_try_bound_ranked_over_honest() {
    let honest = drv_text("x86_64-linux", 0);
    let stored = StoredDrv::new(&honest, &honest).await;
    for _ in 0..4 {
        stored
            .store_older_drv_variant_for_same_store_path_that_ranks_first(&drv_text(
                "aarch64-linux",
                0,
            ))
            .await;
    }

    let refused = stored.read(stored.trusting).await;

    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.to_string().contains("does not match its store path")),
        "The read path can check only up to the maximum number of trusted variants. Honest variants ranked below that many mismatched variants receive a refusal."
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn test_drv_file_with_nar_above_the_memory_limit_is_refused() {
    let padding =
        usize::try_from(MAX_DRV_FILE_BYTES_READ_INTO_MEMORY).expect("the limit fits in memory");
    let text = drv_text("x86_64-linux", padding);
    let stored = StoredDrv::new(&text, &text).await;

    let refused = stored.read(stored.trusting).await;

    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.to_string().contains("is larger than")),
        "NARs that exceed the memory limit never reach the parser."
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn test_drv_file_that_storage_fails_to_read_gives_storage_read_error_instead_of_refusal() {
    let text = drv_text("x86_64-linux", 0);
    let stored = StoredDrv::new(&text, &text).await;
    let key = format!("{}-abc", stored.hash);
    let object = stored
        .nar_storage
        .local_base()
        .expect("the test store is local")
        .join("nars")
        .join(&key[..2])
        .join(format!("{}.nar.zst", &key[2..]));
    std::fs::remove_file(&object).expect("the stored NAR exists");
    std::fs::create_dir(&object).expect("a directory replaces the stored NAR");

    let failed = stored.read(stored.trusting).await;

    assert!(
        failed
            .as_ref()
            .is_err_and(|e| e.is::<DerivationFileStorageReadError>()),
        "A storage read error must stay separate from a missing or mismatching file. Got {failed:?}"
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn storage_read_that_fails_once_is_retried_and_returns_the_second_read() {
    let mut attempts = 0;

    let read = retry_after_each_failure(&[std::time::Duration::ZERO], "x.drv", || {
        attempts += 1;
        let failed = attempts == 1;
        async move {
            anyhow::ensure!(!failed, "head object");
            Ok(attempts)
        }
    })
    .await;

    assert_eq!(read.expect("the second read succeeds"), 2);
}

#[tokio::test]
async fn storage_read_that_keeps_failing_returns_the_last_error_after_all_retries() {
    let mut attempts = 0;

    let read: anyhow::Result<()> =
        retry_after_each_failure(&[std::time::Duration::ZERO; 2], "x.drv", || {
            attempts += 1;
            async { anyhow::bail!("head object") }
        })
        .await;

    assert!(read.is_err());
    assert_eq!(attempts, 3, "one read plus one retry per delay");
}

#[test]
fn a_derivation_read_from_the_cache_names_stored_paths() {
    use gradient_derivation::{DerivationOutput, InputDrv};
    use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};

    let (o, s) = (EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH);
    let mapper = StorePathMapper::for_cache(Arc::new(RotatedHashMapping), CacheId::nil());
    let output = |path: String| DerivationOutput {
        name: "out".into(),
        path,
        hash_algo: String::new(),
        hash: String::new(),
    };
    let drv = Derivation {
        outputs: vec![output(format!("/nix/store/{o}-hello"))],
        input_derivations: vec![InputDrv::new(
            format!("/nix/store/{o}-dep.drv"),
            vec!["out".into()],
        )],
        input_sources: vec![format!("/nix/store/{o}-src")],
        system: "x86_64-linux".into(),
        builder: format!("/nix/store/{o}-bash/bin/bash"),
        args: Vec::new(),
        environment: Default::default(),
    };

    let stored = with_stored_paths(&mapper, drv).expect("stored");

    assert_eq!(
        stored.outputs,
        vec![output(format!("/nix/store/{s}-hello"))]
    );
    assert_eq!(
        stored.input_derivations,
        vec![InputDrv::new(
            format!("/nix/store/{s}-dep.drv"),
            vec!["out".to_owned()]
        )]
    );
    assert_eq!(stored.input_sources, vec![format!("/nix/store/{s}-src")]);
    assert_eq!(stored.builder, format!("/nix/store/{o}-bash/bin/bash"));
}

#[test]
fn mapping_parsed_derivation_paths_to_stored_cache_paths_fails_for_input_subpaths_and_parent_segments()
 {
    use gradient_derivation::InputDrv;
    use gradient_entity::{EXAMPLE_ORIGINAL_HASH, RotatedHashMapping};

    let o = EXAMPLE_ORIGINAL_HASH;
    let mapper = StorePathMapper::for_cache(Arc::new(RotatedHashMapping), CacheId::nil());
    let derivation = |input_derivations: Vec<InputDrv>, input_sources: Vec<String>| Derivation {
        outputs: Vec::new(),
        input_derivations,
        input_sources,
        system: "x86_64-linux".into(),
        builder: String::new(),
        args: Vec::new(),
        environment: Default::default(),
    };
    for path in [
        format!("/nix/store/{o}-dep.drv/sub"),
        format!("/nix/store/{o}-dep.drv/../x"),
    ] {
        let input = InputDrv::new(path.clone(), vec!["out".into()]);
        assert!(
            with_stored_paths(&mapper, derivation(vec![input], Vec::new())).is_err(),
            "{path}"
        );
        assert!(
            with_stored_paths(&mapper, derivation(Vec::new(), vec![path.clone()])).is_err(),
            "{path}"
        );
    }
}

#[test]
fn building_map_fails_when_verified_derivation_drv_path_is_not_store_path() {
    let derivation_with_invalid_drv_path = StorePathVerifiedDerivationRecord {
        derivation: DiscoveredDerivation {
            drv_path: "store_path_without_separator.drv".to_owned(),
            ..Default::default()
        },
        original_client_derivation_store_path: String::new(),
        verified_derivation_file_bytes: Arc::from([]),
    };

    map_verified_derivation_records_by_store_path([&derivation_with_invalid_drv_path])
        .expect_err("Records with paths that don't parse make the map fail.");
}

#[test]
fn the_verified_drv_cache_evicts_the_least_recently_used_file_to_stay_in_its_byte_budget() {
    let key = |name: &str| VerifiedDrvCacheKey {
        stored_copy_key: format!("{name}-nar"),
        drv_path: format!("/nix/store/{name}.drv"),
        original_client_derivation_store_path: format!("{name}.drv"),
    };
    let cache = VerifiedDerivationCache::new(10);
    cache.insert(key("a"), Arc::from(*b"aaaa"));
    cache.insert(key("b"), Arc::from(*b"bbbb"));
    assert!(cache.get(&key("a")).is_some());

    cache.insert(key("c"), Arc::from(*b"cccc"));
    cache.insert(key("huge"), Arc::from([0u8; 11]));

    assert_eq!(cache.get(&key("a")).as_deref(), Some(&b"aaaa"[..]));
    assert_eq!(cache.get(&key("b")), None);
    assert_eq!(cache.get(&key("c")).as_deref(), Some(&b"cccc"[..]));
    assert_eq!(cache.get(&key("huge")), None);
}
