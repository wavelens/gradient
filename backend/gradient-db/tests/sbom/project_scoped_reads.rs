/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_sbom::{NixMetaLicense, UnreadLockFileReason};
use gradient_types::{EvaluationId, ProjectId};

use super::release_inputs::{
    GATEWAY, GATEWAY_OUT, GLIBC, GLIBC_OUT, ReleaseFixture, SOURCE, columns, facts,
};
use super::text;

async fn create_db_with_second_project() -> (ReleaseFixture, ProjectId) {
    let evaluation = EvaluationId::now_v7();
    let f = ReleaseFixture::new(|shape| {
        shape
            .cached_path(SOURCE, "source")
            .evaluation(evaluation)
            .derivation(GATEWAY)
            .job()
    })
    .await;
    let project = f.db.project_of(evaluation).await;
    assert_ne!(project, f.db.project_of(f.evaluation).await);
    (f, project)
}

#[tokio::test]
async fn answers_and_settings_of_another_project_are_not_used() {
    let (f, other) = create_db_with_second_project().await;
    for insert in [
        format!(
            "INSERT INTO package_field_override \
               (id, answer_group_id, project, answer_key, field, value, created_at) \
             VALUES (gen_random_uuid(), gen_random_uuid(), '{other}', 'nix:gateway', 1, '\"MIT\"', now())"
        ),
        format!(
            "INSERT INTO project_file_pattern (project, file_pattern, executable, archive, managed) \
             VALUES ('{other}', '*.fw', true, false, false)"
        ),
        format!(
            "INSERT INTO custom_license (id, project, license_ref, name, text, managed) \
             VALUES (gen_random_uuid(), '{other}', 'LicenseRef-own', 'Own', 'text', false)"
        ),
        format!(
            "INSERT INTO manufacturer (project, name, contact, managed) \
             VALUES ('{other}', 'Other company', 'mail@example.org', false)"
        ),
    ] {
        f.db.execute(&insert).await;
    }
    let count_used = async || {
        let input = f.load().await;
        [
            input.overrides.len(),
            input.file_patterns.len(),
            input.custom_licenses.len(),
            usize::from(input.manufacturer.is_some()),
        ]
    };
    assert_eq!(count_used().await, [0; 4]);

    let own = f.db.project_of(f.evaluation).await;
    for table in [
        "package_field_override",
        "project_file_pattern",
        "custom_license",
        "manufacturer",
    ] {
        f.db.execute(&format!("UPDATE {table} SET project = '{own}'"))
            .await;
    }
    assert_eq!(count_used().await, [1; 4]);
    f.db.finish().await;
}

#[tokio::test]
async fn read_results_and_descriptions_of_another_project_are_not_used() {
    let (f, other) = create_db_with_second_project().await;
    let own = f.db.project_of(f.evaluation).await;
    let (gateway, glibc) = (f.db.id_of(GATEWAY).await, f.db.id_of(GLIBC).await);
    let insert_for = async |project: ProjectId, attribute: &str| {
        for insert in [
            format!(
                "INSERT INTO derivation_read_state (project, derivation, readable) \
                 VALUES ('{project}', '{gateway}', true), ('{project}', '{glibc}', true)"
            ),
            format!(
                "INSERT INTO package_read_paths \
                   (project, derivation, hash, package, role, source_attribute) \
                 VALUES ('{project}', '{gateway}', '{SOURCE}', 'source', 3, '{attribute}')"
            ),
            format!(
                "INSERT INTO project_derivation_meta \
                   (project, derivation, license, source_urls, purls) \
                 VALUES ('{project}', '{gateway}', '{{\"spdxId\": \"Zlib\"}}', '{{}}', '{{}}')"
            ),
            format!(
                "INSERT INTO project_derivation_package_name_version \
                   (project, derivation, pname, version, derivation_source_urls, build_command_hash) \
                 VALUES ('{project}', '{gateway}', 'gateway', 'own', \
                         E'mirror://gnu/gateway/gateway-1.2.tar.gz\\nhttps://example.org/copy', 'a1'), \
                        ('{project}', '{glibc}', NULL, NULL, NULL, NULL)"
            ),
        ] {
            f.db.execute(&insert).await;
        }
    };
    f.db.execute("DELETE FROM derivation_read_state").await;
    insert_for(other, "patches").await;
    let input = f.load().await;
    let gateway_facts = facts(&input, GATEWAY_OUT);
    assert!(gateway_facts.source_attributes.is_empty());
    assert_eq!(gateway_facts.nix_license, NixMetaLicense::Missing);
    assert!(gateway_facts.derivation_source_urls.is_empty());
    assert!(gateway_facts.unreadable && facts(&input, GLIBC_OUT).unreadable);
    assert!(facts(&input, GLIBC_OUT).has_own_pname);
    assert_eq!(gateway_facts.version.as_deref(), Some("1.2.0"));

    insert_for(own, "src").await;
    let input = f.load().await;
    let gateway_facts = facts(&input, GATEWAY_OUT);
    let attributes: Vec<&String> = gateway_facts.source_attributes.keys().collect();
    assert_eq!(attributes, ["src"]);
    assert_ne!(gateway_facts.nix_license, NixMetaLicense::Missing);
    let glibc_facts = facts(&input, GLIBC_OUT);
    assert!(!gateway_facts.unreadable && !glibc_facts.unreadable);
    assert!(gateway_facts.has_own_pname && !glibc_facts.has_own_pname);
    assert_eq!(gateway_facts.version.as_deref(), Some("own"));
    assert_eq!(gateway_facts.derivation_source_urls.len(), 2);
    assert_eq!(gateway_facts.build_command_hash.as_deref(), Some("a1"));
    assert_eq!(
        gateway_facts.source_urls,
        ["https://ftpmirror.gnu.org/gateway/gateway-1.2.tar.gz"]
    );
    assert_eq!(glibc_facts.version.as_deref(), Some("2.40"));
    f.db.finish().await;
}

#[tokio::test]
async fn a_lock_file_reader_of_another_project_reads_nothing() {
    let (f, other) = create_db_with_second_project().await;
    f.read_path(GATEWAY, SOURCE, "source", "src").await;
    let lock = vec![text("custom.lock", "alpha 1.0.0\n")];
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), lock)
        .await;
    f.reader("custom.lock", None, &columns(&["name", "version"]))
        .await;
    let own = f.db.project_of(f.evaluation).await;
    f.db.execute(&format!("UPDATE lock_file_parser SET project = '{other}'"))
        .await;
    let read = f.load().await.lock_packages.remove(0).1;
    assert_eq!(read, Err(UnreadLockFileReason::NoReader));

    f.db.execute(&format!("UPDATE lock_file_parser SET project = '{own}'"))
        .await;
    assert!(f.load().await.lock_packages[0].1.is_ok());
    f.db.finish().await;
}
