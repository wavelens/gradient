/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_sbom::{MergeSbomInput, OpenQuestionKind, merge_sbom_inputs};
use sea_orm::TransactionTrait;

use super::release_inputs::{GATEWAY, ReleaseFixture, SOURCE};
use super::text;

const MIT_TEXT: &str = include_str!("../../../gradient-sbom/fixtures/licenses/mit-acme.txt");
const STORED_LICENSES: &str = "SELECT coalesce(license_check_revision > 0, false)::text || ' ' || \
     coalesce(spdx_license_expression, 'none') FROM sbom_file_text ORDER BY 1";

async fn with_license_file(license_text: &str) -> ReleaseFixture {
    let f = ReleaseFixture::with_source().await;
    let texts = vec![text("LICENSE", license_text)];
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), texts)
        .await;
    f
}

fn suggested_licenses(input: &MergeSbomInput) -> Vec<String> {
    let bom = merge_sbom_inputs(input);
    let question = bom.questions.iter().find(|question| {
        question.kind == OpenQuestionKind::MissingLicense
            && question.package.starts_with("nix:gateway")
    });
    let suggestions = &question.expect("the license is asked").suggestions;
    suggestions
        .iter()
        .map(|suggestion| suggestion.value.clone())
        .collect()
}

#[tokio::test]
async fn a_detected_license_is_stored_and_used_until_the_detector_changes() {
    let f = with_license_file(MIT_TEXT).await;
    assert_eq!(f.db.texts(STORED_LICENSES).await, ["false none"]);
    assert_eq!(suggested_licenses(&f.load().await), ["MIT"]);
    assert_eq!(f.db.texts(STORED_LICENSES).await, ["true MIT"]);

    f.db.execute("UPDATE sbom_file_text SET spdx_license_expression = 'Zlib'")
        .await;
    assert_eq!(suggested_licenses(&f.load().await), ["Zlib"]);

    f.db.execute("UPDATE sbom_file_text SET license_check_revision = license_check_revision - 1")
        .await;
    assert_eq!(suggested_licenses(&f.load().await), ["MIT"]);
    assert_eq!(f.db.texts(STORED_LICENSES).await, ["true MIT"]);
    f.db.finish().await;
}

#[tokio::test]
async fn a_text_without_a_known_license_is_checked_once() {
    let f = with_license_file("All rights reserved by Acme.").await;
    assert!(suggested_licenses(&f.load().await).is_empty());
    assert_eq!(f.db.texts(STORED_LICENSES).await, ["true none"]);
    f.db.finish().await;
}

#[tokio::test]
async fn the_license_file_of_a_package_with_a_license_is_checked_only_for_an_answer() {
    let f = with_license_file(MIT_TEXT).await;
    let project = f.db.project_of(f.evaluation).await;
    f.db.execute(&format!(
        "INSERT INTO project_derivation_meta (project, derivation, license, homepage, source_urls, purls) \
         VALUES ('{project}', '{}', '{{\"spdxId\": \"Zlib\"}}', NULL, '{{}}', '{{}}')",
        f.db.id_of(GATEWAY).await,
    ))
    .await;
    f.load().await;
    assert_eq!(f.db.texts(STORED_LICENSES).await, ["false none"]);

    f.db.execute(&format!(
        "INSERT INTO package_field_override \
           (id, answer_group_id, project, answer_key, field, value, expected_text, created_at) \
         VALUES (gen_random_uuid(), gen_random_uuid(), '{project}', 'nix:gateway', 1, '\"ISC\"', 'earlier text', now())",
    ))
    .await;
    let input = f.load().await;
    assert_eq!(suggested_licenses(&input), ["ISC", "Zlib", "MIT"]);
    assert_eq!(f.db.texts(STORED_LICENSES).await, ["true MIT"]);
    f.db.finish().await;
}

#[tokio::test]
async fn a_load_inside_a_transaction_detects_licenses_without_storing_them() {
    let f = with_license_file(MIT_TEXT).await;
    let transaction = f.db.connection().begin().await.expect("a transaction");
    let input = f.load_with(&transaction).await;
    assert_eq!(suggested_licenses(&input), ["MIT"]);
    transaction.commit().await.expect("the commit works");
    assert_eq!(f.db.texts(STORED_LICENSES).await, ["false none"]);
    f.db.finish().await;
}
