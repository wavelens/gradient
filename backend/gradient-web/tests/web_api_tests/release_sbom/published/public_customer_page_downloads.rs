/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_fixtures::TEST_PGP_PUBLIC_KEY;

use super::super::task_move::{ALL_PATHS, TaskMove};
use super::*;

const MISSING: &str = "Published SBOM not found";

async fn page(app: &SbomApp) -> Value {
    let path = app.public_sbom_path("").await;
    success(app.download_path_without_sign_in(&path).await)
}

async fn public_bytes(app: &SbomApp, rest: &str) -> Vec<u8> {
    let path = app.public_sbom_path(rest).await;
    let response = app.download_path_without_sign_in(&path).await;
    response.assert_status_ok();
    response.as_bytes().to_vec()
}

async fn assert_missing(app: &SbomApp, rest: &str) {
    let path = app.public_sbom_path(rest).await;
    let response = app.download_path_without_sign_in(&path).await;
    assert_eq!(refused(response, StatusCode::NOT_FOUND), MISSING, "{rest}");
}

impl SbomApp {
    async fn start_with_customer_page() -> Self {
        let app = Self::new().await;
        app.wait_for_packages_and_set_manufacturer().await;
        app.patch_product_settings(json!({ "public_page": true }))
            .await;
        app
    }

    pub(super) async fn projects_with_queued_signing(&self) -> Vec<String> {
        let queued = format!(
            "SELECT payload->>'project' FROM pending_delivery WHERE kind = {}",
            i16::from(PendingDeliveryKind::SignPublishedSboms)
        );
        self.app.db.texts(&queued).await
    }
}

#[tokio::test]
async fn the_public_page_is_404_until_switched_on() {
    let app = SbomApp::new().await;
    app.wait_for_packages_and_set_manufacturer().await;
    app.publish_with_reason().await;
    let rest = ["", "/1.2/cyclonedx", "/1.2/spdx", "/1.2/spdx.sig"];
    for rest in rest {
        assert_missing(&app, rest).await;
    }
    let unknown = format!("/published-sboms/{}", ProductId::now_v7());
    let unknown = app.download_path_without_sign_in(&unknown).await;
    assert_eq!(refused(unknown, StatusCode::NOT_FOUND), MISSING);

    app.patch_product_settings(json!({ "public_page": true }))
        .await;
    let page = page(&app).await;
    let product = app.app.db.rows::<EProduct>().await.remove(0);
    assert_eq!(page["product"], product.name);
    assert_eq!(page["company"], "Acme GmbH");
    assert_eq!(page["releases"][0]["version"], "1.2");
    assert_eq!(
        public_bytes(&app, "/1.2/spdx").await,
        app.download_file_bytes(1, "spdx").await
    );
    app.finish().await;
}

#[tokio::test]
async fn without_a_security_contact_the_public_page_and_the_files_use_the_normal_contact() {
    let app = SbomApp::start_with_customer_page().await;
    let contact = "https://acme.example/.well-known/security.txt";
    let security = "https://acme.example/security/security.txt";
    for (field, address) in [("contact", contact), ("security_contact", security)] {
        let body = json!({ field: address });
        success(app.app.put(&app.project_path("manufacturer"), body).await);
        app.publish_with_reason().await;
        assert_eq!(page(&app).await["security_contact"], address);
        let file = json_of(&public_bytes(&app, "/1.2/cyclonedx").await);
        let references = file["metadata"]["component"]["externalReferences"].clone();
        let reference = json!({ "type": "rfc-9116", "url": address });
        assert!(
            references.as_array().unwrap().contains(&reference),
            "{references}"
        );
    }
    app.finish().await;
}

#[tokio::test]
async fn the_public_page_has_the_pgp_key_only_with_a_contact_and_the_files_never_have_it() {
    let app = SbomApp::start_with_customer_page().await;
    let manufacturer = app.project_path("manufacturer");
    app.publish_with_reason().await;
    let files = [
        public_bytes(&app, "/1.2/cyclonedx").await,
        public_bytes(&app, "/1.2/spdx").await,
    ];
    let key = json!({ "report_encryption_key": TEST_PGP_PUBLIC_KEY });
    success(app.app.put(&manufacturer, key).await);
    let with_key = page(&app).await;
    assert_eq!(with_key["report_encryption_key"], TEST_PGP_PUBLIC_KEY);
    assert_ne!(
        with_key["releases"][0]["public_key"],
        with_key["report_encryption_key"]
    );
    app.run_queued_finish_sbom_jobs().await;
    let release = format!("/releases/{}", app.release);
    let release = success(app.app.get(&release).await);
    assert_eq!(release["changed_since_published"], false);
    assert_eq!(
        files,
        [
            public_bytes(&app, "/1.2/cyclonedx").await,
            public_bytes(&app, "/1.2/spdx").await,
        ]
    );

    let no_contact = json!({ "contact": null, "security_contact": null });
    success(app.app.put(&manufacturer, no_contact).await);
    let without_contact = page(&app).await;
    assert_eq!(without_contact["report_encryption_key"], Value::Null);
    app.finish().await;
}

#[tokio::test]
async fn the_public_page_works_for_a_private_project_and_names_nothing_else() {
    let app = SbomApp::start_with_customer_page().await;
    app.app
        .db
        .execute("UPDATE project SET public = false")
        .await;
    assert_eq!(page(&app).await["releases"], json!([]));
    let published = app.publish_with_reason().await;
    assert_ne!(published["open_questions"], 0);
    let page = page(&app).await;
    let release = &page["releases"][0];
    assert_eq!(release["complete"], false);
    assert_eq!(release["open_questions"], published["open_questions"]);
    let mut fields: Vec<_> = page.as_object().unwrap().keys().cloned().collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "company",
            "more_releases",
            "product",
            "releases",
            "report_encryption_key",
            "security_contact"
        ]
    );
    let text = page.to_string();
    let user = user_name();
    let project = app.app.project.id.to_string();
    let task = app.app.task.id.to_string();
    for private in [&user, &project, &task, &app.app.project.name] {
        assert!(!text.contains(private.as_str()), "{private} in {text}");
    }
    public_bytes(&app, "/1.2/cyclonedx").await;
    app.finish().await;
}

#[tokio::test]
async fn the_public_page_never_lists_unpublished_releases() {
    let app = SbomApp::start_with_customer_page().await;
    app.add_release(Some("1.3")).await;
    app.add_release(None).await;
    app.publish_with_reason().await;
    let page = page(&app).await;
    let releases = page["releases"].as_array().unwrap();
    assert_eq!(releases.len(), 1, "{page:#}");
    assert_eq!(releases[0]["version"], "1.2");
    assert_missing(&app, "/1.3/cyclonedx").await;
    assert_missing(&app, "/9.9/cyclonedx").await;
    app.finish().await;
}

#[tokio::test]
async fn a_hidden_release_is_404_on_the_public_page_and_url_and_stays_on_the_signed_in_page() {
    let mut app = SbomApp::start_with_customer_page().await;
    app.publish_with_reason().await;
    let hide = json!({ "reason": "Withdrawn" });
    success(app.app.put(&app.path("unlisted-reason"), hide).await);
    assert_eq!(page(&app).await["releases"], json!([]));
    for rest in ["/1.2/cyclonedx", "/1.2/spdx?document_version=1"] {
        assert_missing(&app, rest).await;
    }
    assert_eq!(app.list_published_sboms().await.len(), 1);
    app.download_file_bytes(1, "cyclonedx").await;
    let show = json!({ "reason": null });
    success(app.app.put(&app.path("unlisted-reason"), show).await);
    public_bytes(&app, "/1.2/cyclonedx").await;

    let hide = json!({ "reason": "Withdrawn" });
    success(app.app.put(&app.path("unlisted-reason"), hide).await);
    app.release = app.add_release(Some("1.3")).await;
    let published = app.publish_with_reason().await;
    assert_eq!(published["previous_release_version"], "1.2");
    let shown = page(&app).await;
    assert_eq!(shown["releases"][0]["version"], "1.3");
    let text = shown.to_string();
    assert!(!text.contains("1.2") && !text.contains("changes"), "{text}");
    app.finish().await;
}

#[tokio::test]
async fn the_signature_can_be_downloaded_signed_in_when_the_public_page_is_off() {
    let (app, secret) = start_app_with_signing_key_file().await;
    let public_key = app.use_signing_cache(&secret).await;
    app.publish_with_reason().await;
    let signature = app.download_file_bytes(1, "cyclonedx.sig").await;
    assert_missing(&app, "/1.2/cyclonedx.sig").await;
    app.patch_product_settings(json!({ "public_page": true }))
        .await;
    assert_eq!(public_bytes(&app, "/1.2/cyclonedx.sig").await, signature);
    let release = page(&app).await["releases"][0].clone();
    assert_eq!(release["public_key"], public_key);
    let bytes = public_bytes(&app, "/1.2/cyclonedx").await;
    let signature = &release["cyclonedx_signature"];
    assert!(verify_ed25519_signature(&public_key, signature, &bytes));
    app.finish().await;
}

#[tokio::test]
async fn the_newest_published_number_is_served_without_a_parameter() {
    let app = SbomApp::start_with_customer_page().await;
    app.publish_with_reason().await;
    app.save(vec![answer(&crate_id(0), "license", "MIT".into())])
        .await;
    app.publish_with_reason().await;
    let version = async |rest: &str| json_of(&public_bytes(&app, rest).await)["version"].clone();
    assert_eq!(version("/1.2/cyclonedx").await, 2);
    assert_eq!(version("/1.2/cyclonedx?document_version=1").await, 1);
    assert_eq!(version("/1.2/cyclonedx?document_version=2").await, 2);
    for number in [0, 3, -1] {
        assert_missing(&app, &format!("/1.2/spdx?document_version={number}")).await;
    }
    let releases = page(&app).await["releases"].clone();
    assert_eq!(releases.as_array().unwrap().len(), 1);
    assert_eq!(releases[0]["document_version"], 2);
    app.finish().await;
}

#[tokio::test]
async fn the_public_link_works_after_renaming_product_task_and_project_and_after_moving_the_task() {
    let task = TaskMove::new().await;
    let app = &task.app;
    app.wait_for_packages_and_set_manufacturer().await;
    app.patch_product_settings(json!({ "public_page": true, "name": "renamed" }))
        .await;
    app.publish_with_reason().await;
    let before = public_bytes(app, "/1.2/cyclonedx").await;

    task.share_through_cache(ALL_PATHS).await;
    success(task.transfer().await);
    let other = task.other.to_string();
    assert_eq!(app.projects_with_queued_signing().await, [other]);
    let path = format!("/tasks/other/{}", app.app.task.name);
    let renamed = json!({ "name": "renamed-task" });
    success(app.app.patch(&path, renamed).await);
    let renamed = json!({ "name": "renamed-project" });
    success(app.app.patch("/projects/other", renamed).await);

    assert_eq!(public_bytes(app, "/1.2/cyclonedx").await, before);
    assert_eq!(page(app).await["product"], "renamed");
    assert_eq!(app.list_published_sboms().await.len(), 1);
    task.app.finish().await;
}

#[tokio::test]
async fn a_product_name_with_quotes_gives_a_safe_content_disposition_header_for_published_files() {
    let app = SbomApp::start_with_customer_page().await;
    let name = "Gate\"way; ../ä\\x";
    app.patch_product_settings(json!({ "name": name })).await;
    app.publish_with_reason().await;
    for (format, file) in [
        ("cyclonedx", "Gate-way--..---x-1.2-sbom-1.cdx.json"),
        ("spdx", "Gate-way--..---x-1.2-sbom-1.spdx.json"),
    ] {
        let path = app.public_sbom_path(&format!("/1.2/{format}")).await;
        let public = app.download_path_without_sign_in(&path).await;
        let signed_in = app
            .app
            .get(&app.path(&format!("published/1/{format}")))
            .await;
        for (response, cache_control) in [(public, "no-cache"), (signed_in, "private, no-cache")] {
            let header = |name: &str| response.header(name).to_str().unwrap().to_owned();
            assert_eq!(
                header("content-disposition"),
                format!("attachment; filename=\"{file}\"")
            );
            assert_eq!(header("x-content-type-options"), "nosniff");
            assert_eq!(header("cache-control"), cache_control);
            assert_eq!(
                header("content-length"),
                response.as_bytes().len().to_string()
            );
        }
    }
    app.finish().await;
}

#[tokio::test]
async fn the_public_page_shows_the_newest_10_published_releases_and_older_ones_with_before() {
    let app = SbomApp::start_with_customer_page().await;
    let db = &app.app.db;
    for number in 0..12 {
        let release = app.add_release(Some(&format!("2.{number}"))).await;
        db.insert_released_sbom(release).await;
        db.execute(&format!(
            "UPDATE product_release SET created_at = created_at + interval '{number} hours' WHERE id = '{release}'"
        ))
        .await;
    }
    let versions = |page: &Value| -> Vec<String> {
        let releases = page["releases"].as_array().unwrap().iter();
        releases
            .map(|release| release["version"].as_str().unwrap().to_owned())
            .collect()
    };
    let newest = page(&app).await;
    let expected: Vec<String> = (2..12).rev().map(|number| format!("2.{number}")).collect();
    assert_eq!(versions(&newest), expected);
    assert_eq!(newest["more_releases"], true);
    let last = newest["releases"][9]["id"].as_str().unwrap();
    let path = app.public_sbom_path(&format!("?before={last}")).await;
    let older = success(app.download_path_without_sign_in(&path).await);
    assert_eq!(versions(&older), ["2.1", "2.0"]);
    assert_eq!(older["more_releases"], false);

    db.execute(&format!(
        "UPDATE product_release SET unlisted_reason = 'Withdrawn' WHERE id = '{last}'"
    ))
    .await;
    let after_hidden = success(app.download_path_without_sign_in(&path).await);
    assert_eq!(after_hidden, older);
    app.finish().await;
}

#[tokio::test]
async fn many_public_requests_for_published_files_get_429() {
    let app = SbomApp::start_with_customer_page().await;
    let path = app.public_sbom_path("").await;
    let mut limited = false;
    for _ in 0..500 {
        let response = app.download_path_without_sign_in(&path).await;
        limited = response.status_code() == StatusCode::TOO_MANY_REQUESTS;
        if limited {
            break;
        }
    }
    assert!(limited);
    app.finish().await;
}
