/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;
use std::sync::Arc;

use gradient_db::evaluations::sbom_store_paths::StorePathRole;
use gradient_db::sbom::{
    LockFileToRead, ReleaseReadLimits, SbomPurpose, VendoredSourceFile, load_release_lock_packages,
};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_sbom::{NixMetaLicense, UnreadLockFileReason, merge_sbom_inputs};
use gradient_types::ProjectId;
use gradient_wire::constants::MAX_REPORTED_FILE_SIZE;
use gradient_wire::types::OutputFileReport;
use sha2::{Digest, Sha256};

use super::release_inputs::{
    COMPILER, COMPILER_OUT, GATEWAY, GATEWAY_OUT, GLIBC, GLIBC_OUT, ReleaseFixture, SOURCE, VENDOR,
    columns, facts, program,
};
use super::{files_of, text};

const TOML_OF_ALPHA: &str = "[package]\nname = \"alpha\"\nversion = \"1.0.0\"\n";

fn store_path(hash: &str, package: &str) -> String {
    format!("/nix/store/{hash}-{package}")
}

async fn write_file_text_return_sha256(f: &ReleaseFixture, text: &str) -> Vec<u8> {
    f.db.execute(&format!(
        "INSERT INTO sbom_file_text (sha256, text) \
         VALUES (sha256(convert_to('{text}', 'UTF8')), convert_to('{text}', 'UTF8'))"
    ))
    .await;
    Sha256::digest(text).to_vec()
}

async fn read_vendored_dependency_license(
    f: &ReleaseFixture,
    lock_file: &[u8],
    manifest: &[u8],
) -> Option<String> {
    let file = LockFileToRead {
        path: "src/Cargo.lock".into(),
        sha256: lock_file.to_vec(),
        vendored: Arc::new(vec![VendoredSourceFile {
            path: "cargoDeps/alpha-1.0.0/Cargo.toml".into(),
            sha256: manifest.to_vec(),
            size: None,
        }]),
        ..Default::default()
    };
    let project = f.db.project_of(f.evaluation).await;
    let mut read = load_release_lock_packages(
        &f.db.connection(),
        project,
        vec![file],
        ReleaseReadLimits::default(),
    )
    .await
    .expect("the texts are readable");
    let read = read.remove(0).1.expect("the lock file is read");
    read.packages[0].license.clone()
}

async fn write_unique_cargo_lock(f: &ReleaseFixture) -> Vec<u8> {
    let lock = format!(
        "# {}\n[[package]]\nname = \"alpha\"\nversion = \"1.0.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        ProjectId::now_v7()
    );
    write_file_text_return_sha256(f, &lock).await
}

#[tokio::test]
async fn a_path_without_known_references_is_unavailable() {
    let f = ReleaseFixture::new(|shape| shape).await;
    f.store_empty_outputs().await;
    assert_eq!(f.load().await.unavailable_paths, BTreeSet::new());

    f.db.execute(&format!(
        "UPDATE cached_path SET \"references\" = NULL WHERE hash = '{GLIBC_OUT}'"
    ))
    .await;
    let input = f.load().await;
    let glibc = store_path(GLIBC_OUT, "glibc-2.40");
    assert_eq!(input.unavailable_paths, BTreeSet::from([glibc]));
    assert!(!merge_sbom_inputs(&input).closure_known);
    f.db.finish().await;
}

#[tokio::test]
async fn a_linked_library_is_unavailable_until_its_files_were_read() {
    let mut f = ReleaseFixture::new(|shape| shape.cached_path(VENDOR, "zlib-1.3")).await;
    f.store_empty_outputs().await;
    let role = StorePathRole::LinkedLibrary;
    f.read_path_as(role, GATEWAY, VENDOR, "zlib-1.3", "").await;

    let zlib = store_path(VENDOR, "zlib-1.3");
    let input = f.load().await;
    assert_eq!(input.unavailable_paths, BTreeSet::from([zlib.clone()]));
    let gateway = facts(&input, GATEWAY_OUT);
    assert_eq!(gateway.linked_libraries, std::slice::from_ref(&zlib));
    assert_eq!(
        gateway.unread_static_library_paths,
        std::slice::from_ref(&zlib)
    );
    assert!(!gateway.server_reads_static_libs);

    f.release.sbom_evaluation = Some(f.sbom);
    let status = |status: EvaluationStatus| {
        let status = status as i32;
        format!(
            "UPDATE evaluation SET status = {status} WHERE id = '{}'",
            f.sbom
        )
    };
    f.db.execute(&status(EvaluationStatus::Building)).await;
    let input = f.load().await;
    assert_eq!(input.unavailable_paths, BTreeSet::from([zlib]));
    let gateway = facts(&input, GATEWAY_OUT);
    assert!(gateway.linked_libraries.is_empty());
    assert!(gateway.unread_static_library_paths.is_empty());
    assert!(gateway.server_reads_static_libs);

    f.db.execute(&status(EvaluationStatus::Failed)).await;
    let input = f.load().await;
    assert!(!facts(&input, GATEWAY_OUT).server_reads_static_libs);

    f.store_texts(GATEWAY, &format!("{VENDOR}-zlib-1.3"), Vec::new())
        .await;
    let input = f.load().await;
    assert_eq!(input.unavailable_paths, BTreeSet::new());
    assert!(facts(&input, GATEWAY_OUT).linked_libraries.is_empty());
    f.db.finish().await;
}

#[tokio::test]
async fn a_build_tool_without_recorded_inputs_is_unavailable() {
    let f = ReleaseFixture::new(|shape| {
        shape
            .derivation(COMPILER)
            .pname("gcc")
            .output(COMPILER_OUT)
            .derivation(GLIBC)
            .inputs_recorded()
            .derivation(GATEWAY)
            .inputs_recorded()
            .depends_on(COMPILER)
    })
    .await;
    f.store_empty_outputs().await;
    let build = f.db.job(f.evaluation, GATEWAY).await.expect("a build").id;
    let purpose = || SbomPurpose::Build {
        build,
        include_build_dependencies: true,
    };
    let input = f.try_load(purpose()).await.expect("the evaluation exists");
    let compiler = format!("/nix/store/{COMPILER}");
    assert_eq!(input.unavailable_paths, BTreeSet::from([compiler]));

    f.db.execute("UPDATE derivation SET inputs_recorded = true")
        .await;
    let input = f.try_load(purpose()).await.expect("the evaluation exists");
    assert_eq!(input.unavailable_paths, BTreeSet::new());
    f.db.finish().await;
}

#[tokio::test]
async fn a_source_read_in_part_has_skipped_files() {
    let f = ReleaseFixture::with_source().await;
    let source = OutputFileReport {
        skipped: vec!["Cargo.lock".into()],
        ..files_of(&store_path(SOURCE, "source"))
    };
    f.store(GATEWAY, source).await;
    let input = f.load().await;
    assert_eq!(facts(&input, GATEWAY_OUT).skipped_files, ["src/Cargo.lock"]);

    f.db.execute("UPDATE sbom_file_pattern_read SET read_stopped_at_size_limit = true")
        .await;
    let input = f.load().await;
    let skipped = &facts(&input, GATEWAY_OUT).skipped_files;
    assert_eq!(*skipped, ["src/Cargo.lock", "src"]);
    f.db.finish().await;
}

#[tokio::test]
async fn an_output_whose_read_stopped_at_the_size_limit_is_marked() {
    let f = ReleaseFixture::new(|shape| shape).await;
    f.store_empty_outputs().await;
    f.db.execute(&format!(
        "UPDATE sbom_file_pattern_read SET read_stopped_at_size_limit = true \
         WHERE cached_path = (SELECT id FROM cached_path WHERE hash = '{GATEWAY_OUT}')"
    ))
    .await;
    let input = f.load().await;
    assert!(facts(&input, GATEWAY_OUT).read_stopped_at_size_limit);
    assert!(!facts(&input, GLIBC_OUT).read_stopped_at_size_limit);

    f.db.execute(
        "UPDATE sbom_file_pattern_read SET read_stopped_at_size_limit = false; \
         INSERT INTO sbom_file_pattern_read (cached_path, pattern, read_stopped_at_size_limit) \
         SELECT cached_path, 'built-in:0', true FROM sbom_file_pattern_read",
    )
    .await;
    let input = f.load().await;
    assert!(!facts(&input, GATEWAY_OUT).read_stopped_at_size_limit);
    f.db.finish().await;
}

#[tokio::test]
async fn a_derivation_without_a_successful_read_is_unreadable() {
    let f = ReleaseFixture::new(|shape| shape).await;
    let input = f.load().await;
    assert!(input.derivations.iter().all(|facts| !facts.unreadable));

    let (gateway, glibc) = (f.db.id_of(GATEWAY).await, f.db.id_of(GLIBC).await);
    for change in [
        format!("UPDATE derivation_read_state SET readable = false WHERE derivation = '{gateway}'"),
        format!("DELETE FROM derivation_read_state WHERE derivation = '{glibc}'"),
    ] {
        f.db.execute(&change).await;
    }
    let input = f.load().await;
    assert_eq!(input.derivations.len(), 2);
    assert!(input.derivations.iter().all(|facts| facts.unreadable));
    f.db.finish().await;
}

#[tokio::test]
async fn a_linked_library_is_unreadable_only_after_a_failed_read() {
    let f = ReleaseFixture::new(|shape| {
        shape
            .derivation(COMPILER)
            .pname("zlib")
            .output(COMPILER_OUT)
            .cached_output(COMPILER)
    })
    .await;
    let library = StorePathRole::StaticallyLinkedPackage;
    f.read_path_as(library, GATEWAY, COMPILER_OUT, "zlib-1.4", "")
        .await;
    let zlib = f.db.id_of(COMPILER).await;
    f.db.execute(&format!(
        "DELETE FROM derivation_read_state WHERE derivation = '{zlib}'"
    ))
    .await;
    assert!(!facts(&f.load().await, COMPILER_OUT).unreadable);

    let project = f.db.project_of(f.evaluation).await;
    f.db.execute(&format!(
        "INSERT INTO derivation_read_state (project, derivation, readable) \
         VALUES ('{project}', '{zlib}', false)"
    ))
    .await;
    assert!(facts(&f.load().await, COMPILER_OUT).unreadable);
    f.db.finish().await;
}

#[tokio::test]
async fn a_path_without_a_derivation_is_readable_only_when_nothing_built_it() {
    let f = ReleaseFixture::new(|shape| {
        shape
            .cached_path(VENDOR, "blob-1.5")
            .references(&[])
            .cached_output(GLIBC)
            .references(&[(VENDOR, "blob-1.5")])
    })
    .await;
    for (deriver, ca, unreadable, version) in [
        ("NULL", "NULL", true, None),
        ("NULL", "'fixed:sha256:abc'", false, None),
        (
            "'w0w0w0w0w0w0w0w0w0w0w0w0w0w0w0w0-blob-1.5.drv'",
            "'fixed:sha256:abc'",
            true,
            Some("1.5"),
        ),
    ] {
        f.db.execute(&format!(
            "UPDATE cached_path SET deriver = {deriver}, ca = {ca} WHERE hash = '{VENDOR}'"
        ))
        .await;
        let input = f.load().await;
        let blob = facts(&input, VENDOR);
        assert_eq!(blob.unreadable, unreadable, "{deriver} {ca}");
        assert_eq!(blob.version.as_deref(), version, "{deriver} {ca}");
    }
    f.db.finish().await;
}

#[tokio::test]
async fn an_unread_lock_file_keeps_its_reason() {
    let f = ReleaseFixture::with_source().await;
    let texts = vec![text("Cargo.lock", "[[package]]"), text("custom.lock", "a")];
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), texts)
        .await;
    f.db.execute(&format!(
        "UPDATE sbom_file SET sha256 = NULL, size = {} WHERE file_path = 'Cargo.lock'",
        MAX_REPORTED_FILE_SIZE + 1
    ))
    .await;
    let lock_packages = f.load().await.lock_packages;
    let reasons: Vec<_> = lock_packages
        .iter()
        .map(|(file, read)| (file.path.as_str(), read.as_ref().expect_err("unread")))
        .collect();
    assert_eq!(
        reasons,
        [
            ("src/Cargo.lock", &UnreadLockFileReason::TooLarge),
            ("src/custom.lock", &UnreadLockFileReason::NoReader),
        ]
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_lost_text_is_an_error_and_not_a_missing_reader() {
    let f = ReleaseFixture::new(|shape| shape).await;
    let lost = LockFileToRead {
        path: "src/Cargo.lock".into(),
        sha256: ProjectId::now_v7().into_inner().as_bytes().to_vec(),
        ..Default::default()
    };
    let project = f.db.project_of(f.evaluation).await;
    let read = load_release_lock_packages(
        &f.db.connection(),
        project,
        vec![lost],
        ReleaseReadLimits::default(),
    )
    .await
    .expect("the texts are readable");
    let reason = read[0].1.as_ref().expect_err("the text is lost");
    assert!(matches!(reason, UnreadLockFileReason::Failed(_)));
    f.db.finish().await;
}

#[tokio::test]
async fn lines_the_reader_did_not_understand_keep_their_text() {
    let f = ReleaseFixture::with_source().await;
    let lock = text("custom.lock", "alpha 1.0.0\nwithout-version\n");
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), vec![lock])
        .await;
    f.reader("custom.lock", None, &columns(&["name", "version"]))
        .await;
    let input = f.load().await;
    let (file, _) = &input.lock_packages[0];
    assert_eq!(file.unread_lines_text, "without-version");
    f.db.finish().await;
}

#[tokio::test]
async fn a_package_without_checksum_or_description_does_not_get_a_made_up_one() {
    let f = ReleaseFixture::new(|shape| shape).await;
    let output = OutputFileReport {
        files: vec![program("bin/gateway")],
        ..files_of(&store_path(GATEWAY_OUT, "gateway-1.2.0"))
    };
    f.store(GATEWAY, output).await;
    let input = f.load().await;
    let gateway = facts(&input, GATEWAY_OUT);
    assert_eq!(gateway.files[0].path, "bin/gateway");
    assert_eq!(gateway.files[0].sha512, None);
    assert_eq!(gateway.nix_license, NixMetaLicense::Missing);
    f.db.finish().await;
}

#[tokio::test]
async fn another_vendored_manifest_changes_the_license_of_the_same_lock_file() {
    let f = ReleaseFixture::new(|shape| shape).await;
    let lock = write_unique_cargo_lock(&f).await;
    for license in ["MIT", "ISC"] {
        let manifest = format!("{TOML_OF_ALPHA}license = \"{license}\"\n");
        let manifest = write_file_text_return_sha256(&f, &manifest).await;
        let found = read_vendored_dependency_license(&f, &lock, &manifest).await;
        assert_eq!(found.as_deref(), Some(license));
    }
    f.db.finish().await;
}

#[tokio::test]
async fn a_lock_file_read_without_every_vendored_text_is_read_again() {
    let f = ReleaseFixture::new(|shape| shape).await;
    let lock = write_unique_cargo_lock(&f).await;
    let manifest = format!("{TOML_OF_ALPHA}license = \"MIT\"\n");
    let sha256 = Sha256::digest(&manifest).to_vec();
    let found = read_vendored_dependency_license(&f, &lock, &sha256).await;
    assert_eq!(found, None);

    write_file_text_return_sha256(&f, &manifest).await;
    let found = read_vendored_dependency_license(&f, &lock, &sha256).await;
    assert_eq!(found.as_deref(), Some("MIT"));
    f.db.finish().await;
}
