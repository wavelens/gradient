/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use gradient_db::sbom::release_values::{
    StoredSbomValues, hash_release_dependencies, merge_open_question_versions, merge_release_sbom,
};
use gradient_db::sbom::{SbomPurpose, load_release_inputs, sbom_zstd, write_merged_sbom};
use gradient_sbom::{
    AnswerField, BillOfMaterials, DocumentFields, LicenseOrCreatorSuggestion, OpenQuestion,
    OpenQuestionKind, PackageCurrentTexts, PackageOrFile, ValueSource, ValueWithSource,
    write_cyclonedx_json,
};
use gradient_types::*;

use super::release_inputs::{ReleaseFixture, columns};

async fn read_fixture() -> ReleaseFixture {
    let f = ReleaseFixture::new(|shape| shape).await;
    f.store_empty_outputs().await;
    f
}

fn mapping() -> Arc<dyn StorePathMapping> {
    Arc::new(IdentityMapping)
}

async fn values(f: &ReleaseFixture, release: &MProductRelease) -> StoredSbomValues {
    merge_release_sbom(&f.db.connection(), &mapping(), release)
        .await
        .expect("the values are computed")
        .expect("the build exists")
}

async fn numbers_key(f: &ReleaseFixture, release: &MProductRelease) -> String {
    hash_release_dependencies(&f.db.connection(), std::slice::from_ref(release))
        .await
        .expect("the hash is computed")
        .remove(&release.id)
        .expect("the release exists")
}

async fn answer_license(f: &ReleaseFixture, release: Option<ProductReleaseId>, license: &str) {
    let release = release.map_or("NULL".to_owned(), |id| format!("'{id}'"));
    f.db.execute(&format!(
        "INSERT INTO package_field_override \
           (id, answer_group_id, project, release, answer_key, field, value, expected_text, created_at) \
         VALUES (gen_random_uuid(), gen_random_uuid(), '{}', {release}, 'nix:gateway', 1, '\"{license}\"', '', now())",
        f.db.project_of(f.evaluation).await
    ))
    .await;
}

async fn publish_current_document(f: &ReleaseFixture) {
    let id = f.db.insert_released_sbom(f.release.id).await;
    let published = f.db.find::<EReleasedSbom>(id).await.expect("the document");
    let input = load_release_inputs(
        &f.db.connection(),
        &mapping(),
        SbomPurpose::Release(&f.release),
    )
    .await
    .expect("the facts are readable")
    .expect("the build exists");
    let fields = DocumentFields {
        serial: f.release.serial,
        document_version: 1,
        created: published.published_at.and_utc(),
        draft: false,
        reason_for_missing: None,
        exchange_reason: None,
        server_version: "1.0.0".into(),
    };
    let document = write_merged_sbom(input, move |bom| write_cyclonedx_json(bom, &fields))
        .await
        .expect("the facts are merged")
        .expect("the document is written");
    let stored = sbom_zstd::compress(&document).expect("the document is compressed");
    f.db.execute(&format!(
        "UPDATE released_sbom SET server_version = '1.0.0', cyclonedx = '\\x{}' WHERE id = '{id}'",
        hex::encode(stored)
    ))
    .await;
}

#[tokio::test]
async fn an_answer_removes_its_question_and_changes_the_numbers_key() {
    let f = read_fixture().await;
    let before = values(&f, &f.release).await;
    assert!(!before.open_question_keys.is_empty());
    assert_eq!(before.changed_since_published, None, "never published");
    assert_eq!(before, values(&f, &f.release).await, "same input");

    answer_license(&f, None, "MIT").await;
    let after = values(&f, &f.release).await;
    assert_eq!(
        after.open_question_keys.len(),
        before.open_question_keys.len() - 1
    );
    assert_ne!(after.numbers_key, before.numbers_key);
    f.db.finish().await;
}

#[tokio::test]
async fn a_selected_package_that_the_build_does_not_contain_is_unknown() {
    let f = read_fixture().await;
    let before = values(&f, &f.release).await;
    assert!(before.all_packages_known);

    let mut with_missing_package = f.release.clone();
    let missing = "packages.x86_64-linux.gone".to_owned();
    with_missing_package.packages.push(missing);
    let after = values(&f, &with_missing_package).await;
    assert!(!after.all_packages_known);
    assert_eq!(after.open_question_keys, before.open_question_keys);
    f.db.finish().await;
}

#[tokio::test]
async fn the_same_question_of_two_releases_has_one_key() {
    let f = read_fixture().await;
    let other =
        f.db.insert_release_for_evaluation(f.evaluation, Some("1.3"))
            .await;
    let other = f.db.find::<EProductRelease>(other).await.expect("release");
    let of_gateway = values(&f, &f.release).await;
    let of_other = values(&f, &other).await;

    let shared = |other: &StoredSbomValues| {
        let keys = other.open_question_keys.iter();
        keys.filter(|key| of_gateway.open_question_keys.contains(key))
            .count()
    };
    let all = of_gateway.open_question_keys.len();
    assert!((1..all).contains(&shared(&of_other)), "another product");

    let same_product = MProductRelease {
        product: f.release.product,
        ..other
    };
    assert_eq!(shared(&values(&f, &same_product).await), all);
    f.db.finish().await;
}

#[tokio::test]
async fn a_published_document_counts_as_changed_after_an_answer_and_when_it_cannot_be_unpacked() {
    let f = read_fixture().await;
    publish_current_document(&f).await;
    let published = values(&f, &f.release).await;
    assert_eq!(published.changed_since_published, Some(false));

    answer_license(&f, None, "MIT").await;
    let answered = values(&f, &f.release).await;
    assert_eq!(answered.changed_since_published, Some(true));

    f.db.execute("DELETE FROM package_field_override").await;
    f.db.execute("UPDATE released_sbom SET cyclonedx = 'cyclonedx'")
        .await;
    let damaged = values(&f, &f.release).await;
    assert_eq!(damaged.changed_since_published, Some(true));
    f.db.finish().await;
}

#[tokio::test]
async fn every_setting_of_the_documents_changes_the_numbers_key() {
    let f = read_fixture().await;
    let project = f.db.project_of(f.evaluation).await;
    let mut key = numbers_key(&f, &f.release).await;
    assert_eq!(key, numbers_key(&f, &f.release).await, "nothing changed");
    let other_project = format!(
        "INSERT INTO project_file_pattern (project, file_pattern, executable, archive, managed) \
         VALUES ('{project}', '*.fw', true, false, false)"
    );
    for change in [
        "UPDATE product SET name = 'other'".to_owned(),
        "UPDATE task SET repository = 'https://example.org/other.git'".to_owned(),
        format!(
            "INSERT INTO manufacturer (project, name, contact, managed) VALUES ('{project}', 'Example GmbH', 'a@example.org', false)"
        ),
        "UPDATE manufacturer SET contact = 'b@example.org'".to_owned(),
        format!(
            "INSERT INTO custom_license (id, project, license_ref, name, text, managed) VALUES (gen_random_uuid(), '{project}', 'LicenseRef-a', 'A', 'text', false)"
        ),
        "UPDATE custom_license SET text = 'other text'".to_owned(),
        other_project,
    ] {
        f.db.execute(&change).await;
        let changed = numbers_key(&f, &f.release).await;
        assert_ne!(changed, key, "{change}");
        key = changed;
    }

    f.reader("*.lock", None, &columns(&["name", "version"]))
        .await;
    let with_reader = numbers_key(&f, &f.release).await;
    assert_ne!(with_reader, key);
    answer_license(&f, Some(f.release.id), "MIT").await;
    let with_answer = numbers_key(&f, &f.release).await;
    assert_ne!(with_answer, with_reader);
    f.db.insert_released_sbom(f.release.id).await;
    let published = numbers_key(&f, &f.release).await;
    assert_ne!(published, with_answer);

    let of_release = MProductRelease {
        exchange_reason: Some("wrong build".into()),
        ..f.release.clone()
    };
    assert_ne!(numbers_key(&f, &of_release).await, published);
    let of_other_build = MProductRelease {
        evaluation: Some(f.sbom),
        ..f.release.clone()
    };
    assert_ne!(numbers_key(&f, &of_other_build).await, published);
    f.db.finish().await;
}

#[tokio::test]
async fn an_answer_of_another_release_leaves_the_numbers_key() {
    let f = read_fixture().await;
    let other =
        f.db.insert_release_for_evaluation(f.evaluation, Some("1.3"))
            .await;
    let before = numbers_key(&f, &f.release).await;
    answer_license(&f, Some(other), "MIT").await;
    assert_eq!(numbers_key(&f, &f.release).await, before);
    f.db.finish().await;
}

#[tokio::test]
async fn a_release_without_a_build_has_no_values() {
    let f = read_fixture().await;
    let removed = MProductRelease {
        evaluation: None,
        ..f.release.clone()
    };
    let values = merge_release_sbom(&f.db.connection(), &mapping(), &removed)
        .await
        .expect("the build is looked up");
    assert_eq!(values, None);
    f.db.finish().await;
}

type Suggestion = (&'static str, &'static str, Option<f32>);

fn package(name: &str, version: &str) -> PackageOrFile {
    PackageOrFile {
        id: format!("nix:{name}@{version}"),
        answer_key: format!("nix:{name}"),
        name: ValueWithSource {
            value: name.into(),
            source: ValueSource::Derivation,
        },
        version: None,
        creator: None,
        declared_license: None,
        license: None,
        purl: None,
        cpe: None,
        source_url: None,
        store_paths: Vec::new(),
        files: Vec::new(),
        license_files: Vec::new(),
        depends_on: Vec::new(),
        dependencies_known: true,
        uploaded_dependencies_incomplete: false,
        delivered: true,
        build_only: false,
        current_texts: PackageCurrentTexts {
            license: "checksum of the license file".into(),
            ..Default::default()
        },
    }
}

fn license_question(id: &str, same: &[&str], suggestions: &[Suggestion]) -> OpenQuestion {
    let suggestions = suggestions.iter();
    OpenQuestion {
        package: id.into(),
        kind: OpenQuestionKind::MissingLicense,
        field: AnswerField::License,
        question: None,
        file: None,
        suggestions: suggestions
            .map(
                |&(value, found_in, confidence)| LicenseOrCreatorSuggestion {
                    value: value.into(),
                    found_in: found_in.into(),
                    confidence,
                },
            )
            .collect(),
        same_license_file: same.iter().map(|&id| id.into()).collect(),
        other_package_ids: Vec::new(),
        package_question_names: Vec::new(),
        missing_dependency_names: Vec::new(),
    }
}

#[test]
fn a_package_with_another_license_in_one_version_does_not_share_a_license_answer() {
    let text = ("ISC", "src/LICENSE", Some(0.99));
    let subfolder_text = ("GPL-2.0-only", "src/third_party/x/COPYING", Some(0.99));
    let of_nixpkgs = ("unfree", "nixpkgs", None);
    let of_product = ("LicenseRef-acme-eula", "product license", None);
    for other in [of_nixpkgs, of_product, subfolder_text] {
        let question = license_question;
        let bom = BillOfMaterials {
            packages: vec![
                package("ring", "1"),
                package("untrusted", "1"),
                package("webpki", "1"),
                package("webpki", "2"),
            ],
            questions: vec![
                question("nix:ring@1", &["nix:untrusted@1", "nix:webpki@1"], &[text]),
                question("nix:untrusted@1", &["nix:ring@1", "nix:webpki@1"], &[text]),
                question("nix:webpki@1", &["nix:ring@1", "nix:untrusted@1"], &[text]),
                question("nix:webpki@2", &[], &[text, other]),
            ],
            ..Default::default()
        };
        let merged = merge_open_question_versions(&bom, ProductId::now_v7());
        let same: Vec<_> = merged
            .iter()
            .map(|question| (&*question.package, &question.same_license_file[..]))
            .collect();
        assert_eq!(
            same,
            [
                ("nix:ring@1", &["nix:untrusted@1".to_owned()][..]),
                ("nix:untrusted@1", &["nix:ring@1".to_owned()][..]),
                ("nix:webpki@1", &[][..]),
            ],
            "{other:?}"
        );
    }
}

#[test]
fn merged_versions_suggest_nixpkgs_licenses_before_license_texts() {
    let text = ("GPL-3.0-only", "src/COPYING", Some(0.99));
    let of_nixpkgs = ("GPL-3.0-or-later", "nixpkgs: other", None);
    let earlier = ("MIT", "earlier answer", None);
    let merge_versions = |versions: [&[Suggestion]; 2]| {
        let questions = versions.iter().zip(["nix:gw@1.0", "nix:gw@2.0"]);
        let bom = BillOfMaterials {
            packages: vec![package("gw", "1.0"), package("gw", "2.0")],
            questions: questions
                .map(|(suggestions, id)| license_question(id, &[], suggestions))
                .collect(),
            ..Default::default()
        };
        let mut merged = merge_open_question_versions(&bom, ProductId::now_v7()).into_iter();
        let question = merged.next().expect("the license is asked");
        assert_eq!(merged.next(), None, "one question for both versions");
        question
    };
    let with_nixpkgs = [of_nixpkgs, text];
    for versions in [[&[text][..], &with_nixpkgs], [&with_nixpkgs, &[text]]] {
        let question = merge_versions(versions);
        assert_eq!(
            question.suggestions,
            license_question("", &[], &with_nixpkgs).suggestions
        );
        assert!(!question.suggestions_differ());
    }

    let with_earlier = [earlier, text];
    for versions in [
        [&with_nixpkgs[..], &with_earlier],
        [&with_earlier, &with_nixpkgs],
    ] {
        assert_eq!(
            merge_versions(versions).suggestions,
            license_question("", &[], &[earlier, of_nixpkgs, text]).suggestions
        );
    }
}
