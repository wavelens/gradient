/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::evaluations::package_read_paths::find_derivations_for_output_hashes;
use gradient_db::evaluations::sbom::start_sbom_evaluation;
use gradient_db::evaluations::sbom_store_paths::{
    SbomStorePath, StorePathRole, sbom_store_paths, store_path_in_derivation_job,
};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::{Shape, shape};
use gradient_types::{DerivationId, EEntryPoint, EntryPointId, EvaluationId};

const APP: &str = "1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a-app-1.0.drv";
const DOCS: &str = "2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a-docs-1.0.drv";
const GLIBC: &str = "3a3a3a3a3a3a3a3a3a3a3a3a3a3a3a3a-glibc-2.40.drv";
const GCC: &str = "4a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4a-gcc-15.drv";
const CURL: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a-curl-8.0.drv";

const APP_OUT: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";
const DOCS_OUT: &str = "b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";
const GLIBC_OUT: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";
const GCC_OUT: &str = "d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0";
const CURL_BIN: &str = "f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0";
const CURL_DEV: &str = "g0g0g0g0g0g0g0g0g0g0g0g0g0g0g0g0";
const SOURCE: &str = "h0h0h0h0h0h0h0h0h0h0h0h0h0h0h0h0";
const VENDOR: &str = "i0i0i0i0i0i0i0i0i0i0i0i0i0i0i0i0";
const REGISTRY: &str = "j0j0j0j0j0j0j0j0j0j0j0j0j0j0j0j0";
const RING: &str = "k0k0k0k0k0k0k0k0k0k0k0k0k0k0k0k0";
const LIST: &str = "l0l0l0l0l0l0l0l0l0l0l0l0l0l0l0l0";
const SCRIPT: &str = "m0m0m0m0m0m0m0m0m0m0m0m0m0m0m0m0";
const FLAKE: &str = "n0n0n0n0n0n0n0n0n0n0n0n0n0n0n0n0";
const PLACEHOLDER: &str = "p0p0p0p0p0p0p0p0p0p0p0p0p0p0p0p0";

struct Scope {
    db: TestDatabase,
    source: EvaluationId,
    sbom: EvaluationId,
}

impl Scope {
    async fn of(extend: impl FnOnce(Shape) -> Shape) -> Self {
        Self::selecting(&["app"], extend).await
    }

    async fn selecting(attributes: &[&str], extend: impl FnOnce(Shape) -> Shape) -> Self {
        let source = EvaluationId::now_v7();
        let app = shape()
            .evaluation(source)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(APP)
            .output(APP_OUT)
            .job()
            .entry_point("app")
            .cached_output(APP);
        let db = extend(app).into_database().await;
        let selected: Vec<EntryPointId> = db
            .rows::<EEntryPoint>()
            .await
            .into_iter()
            .filter(|entry| entry.evaluation == source && attributes.contains(&entry.eval.as_str()))
            .map(|entry| entry.id)
            .collect();
        let sbom = start_sbom_evaluation(&db.connection(), source, &selected)
            .await
            .expect("the sbom evaluation starts");
        Self { db, source, sbom }
    }

    async fn read(&self, derivation: &str, paths: &[(&str, &str, StorePathRole, Option<&str>)]) {
        let id = self.db.id_of(derivation).await;
        self.db
            .execute(&format!(
                "INSERT INTO derivation_read_state (project, derivation, readable, last_read_result_at) \
                 SELECT t.project, '{id}', true, now() AT TIME ZONE 'UTC' FROM evaluation e JOIN task t ON t.id = e.task \
                 WHERE e.id = '{}'",
                self.source,
            ))
            .await;
        for (hash, package, role, attribute) in paths {
            self.db
                .execute(&format!(
                    "INSERT INTO package_read_paths (project, derivation, hash, package, role, source_attribute) \
                     SELECT project, derivation, '{hash}', '{package}', {}, {} \
                     FROM derivation_read_state WHERE derivation = '{id}'",
                    i16::from(*role),
                    attribute.map_or("NULL".to_owned(), |name| format!("'{name}'")),
                ))
                .await;
        }
    }

    async fn link(&self, folder: &str, targets: &[&str]) {
        for target in targets {
            self.db
                .execute(&format!(
                    "INSERT INTO sbom_symlink_target_paths (cached_path, hash) \
                     SELECT id, '{target}' FROM cached_path WHERE hash = '{folder}'"
                ))
                .await;
        }
    }

    async fn paths(&self) -> Vec<SbomStorePath> {
        sbom_store_paths(&self.db.connection(), self.sbom)
            .await
            .expect("the store paths are readable")
    }

    async fn path(&self, hash: &str) -> Option<SbomStorePath> {
        self.paths()
            .await
            .into_iter()
            .find(|path| path.hash == hash)
    }

    async fn roles(&self) -> Vec<(String, StorePathRole)> {
        let mut roles: Vec<_> = self
            .paths()
            .await
            .into_iter()
            .map(|path| (path.package, path.role))
            .collect();
        roles.sort();
        roles
    }

    async fn belongs(&self, derivation: DerivationId, hash: &str) -> bool {
        store_path_in_derivation_job(&self.db.connection(), self.sbom, derivation, hash)
            .await
            .expect("the store path is checked")
    }
}

fn roles(expected: &[(&str, StorePathRole)]) -> Vec<(String, StorePathRole)> {
    expected
        .iter()
        .map(|(package, role)| ((*package).to_owned(), *role))
        .collect()
}

#[tokio::test]
async fn an_entry_point_that_is_not_selected_is_not_read() {
    let scope = Scope::of(|shape| {
        shape
            .derivation(DOCS)
            .output(DOCS_OUT)
            .job()
            .entry_point("docs")
            .cached_output(DOCS)
    })
    .await;

    assert_eq!(
        scope.roles().await,
        roles(&[("app-1.0", StorePathRole::Shipped)])
    );
    scope.db.finish().await;
}

#[tokio::test]
async fn the_scope_is_the_runtime_closure_of_the_selected_entry_points() {
    let scope = Scope::of(|shape| {
        shape
            .references(&[(APP_OUT, "app-1.0"), (GLIBC_OUT, "glibc-2.40")])
            .derivation(GLIBC)
            .output(GLIBC_OUT)
            .cached_output(GLIBC)
            .references(&[(GLIBC_OUT, "glibc-2.40"), (APP_OUT, "app-1.0")])
            .derivation(GCC)
            .output(GCC_OUT)
            .cached_output(GCC)
            .derivation(APP)
            .depends_on(GLIBC)
            .depends_on(GCC)
    })
    .await;

    assert_eq!(
        scope.roles().await,
        roles(&[
            ("app-1.0", StorePathRole::Shipped),
            ("glibc-2.40", StorePathRole::Shipped),
        ])
    );
    let glibc = scope.path(GLIBC_OUT).await.expect("glibc is shipped");
    assert_eq!(glibc.derivation, scope.db.id_of(GLIBC).await);
    assert!(glibc.cached_path.is_some());
    scope.db.finish().await;
}

#[tokio::test]
async fn an_output_that_nothing_needed_is_not_read() {
    let scope = Scope::of(|shape| shape.derivation(APP).unneeded_output(DOCS_OUT, "doc")).await;

    assert!(scope.path(DOCS_OUT).await.is_none());
    scope.db.finish().await;
}

#[tokio::test]
async fn references_of_a_new_path_are_picked_up_on_the_next_pass() {
    let scope = Scope::of(|shape| {
        shape
            .references(&[(CURL_BIN, "curl-8.0-bin")])
            .cached_path(PLACEHOLDER, "curl-8.0-bin")
            .references(&[(GLIBC_OUT, "glibc-2.40")])
    })
    .await;
    let before = scope.path(CURL_BIN).await.expect("the reference is listed");
    assert_eq!(before.package, "curl-8.0-bin");
    assert_eq!(before.cached_path, None);
    assert_eq!(before.derivation, scope.db.id_of(APP).await);
    assert!(scope.path(GLIBC_OUT).await.is_none());

    scope
        .db
        .execute(&format!(
            "UPDATE cached_path SET hash = '{CURL_BIN}' WHERE hash = '{PLACEHOLDER}'"
        ))
        .await;

    assert!(
        scope
            .path(CURL_BIN)
            .await
            .is_some_and(|path| path.cached_path.is_some())
    );
    let glibc = scope.path(GLIBC_OUT).await.expect("glibc is found");
    assert_eq!(glibc.derivation, scope.db.id_of(APP).await);
    scope.db.finish().await;
}

#[tokio::test]
async fn references_of_a_copy_the_project_does_not_trust_are_ignored() {
    let scope = Scope::of(|shape| {
        shape
            .projects_isolated(true)
            .evaluation(EvaluationId::now_v7())
            .cached_path(PLACEHOLDER, "app-1.0")
            .references(&[(GLIBC_OUT, "glibc-2.40")])
    })
    .await;
    scope
        .db
        .execute(&format!(
            "UPDATE cached_path SET hash = '{APP_OUT}', nar_hash = 'sha256:other', \
                    nar_object_storage_key = 'other' \
             WHERE hash = '{PLACEHOLDER}'"
        ))
        .await;

    assert_eq!(
        scope.roles().await,
        roles(&[("app-1.0", StorePathRole::Shipped)])
    );
    scope.db.finish().await;
}

#[tokio::test]
async fn the_root_files_of_the_flake_source_are_read() {
    let scope = Scope::selecting(&["app", "docs"], |shape| {
        shape
            .evaluation_option(|evaluation| {
                evaluation.flake_source = Some(format!("/nix/store/{FLAKE}-source"));
            })
            .cached_path(FLAKE, "source")
            .derivation(DOCS)
            .output(DOCS_OUT)
            .job()
            .entry_point("docs")
            .cached_output(DOCS)
    })
    .await;

    let app = scope.db.id_of(APP).await;
    let source = scope.path(FLAKE).await.expect("the flake source is listed");
    assert_eq!(source.role, StorePathRole::FlakeSource);
    assert_eq!(source.package, "source");
    assert_eq!(source.derivation, app);
    assert!(source.cached_path.is_some());
    assert!(scope.belongs(app, FLAKE).await);
    scope.db.finish().await;
}

#[tokio::test]
async fn a_symlink_in_the_flake_source_belongs_to_the_package_built_from_it() {
    let scope = Scope::selecting(&["app", "docs"], |shape| {
        shape
            .evaluation_option(|evaluation| {
                evaluation.flake_source = Some(format!("/nix/store/{FLAKE}-source"));
            })
            .cached_path(FLAKE, "source")
            .references(&[(VENDOR, "vendor-1.0")])
            .derivation(DOCS)
            .output(DOCS_OUT)
            .job()
            .entry_point("docs")
            .cached_output(DOCS)
    })
    .await;
    let source = (FLAKE, "source", StorePathRole::Source, Some("src"));
    scope.read(DOCS, &[source]).await;
    scope.link(FLAKE, &[VENDOR]).await;

    let docs = scope.db.id_of(DOCS).await;
    let vendor = scope.path(VENDOR).await.expect("the folder is listed");
    assert_eq!(vendor.role, StorePathRole::Source);
    assert_eq!(vendor.derivation, docs);
    assert_eq!(vendor.source_attribute.as_deref(), Some("src/vendor"));
    assert!(scope.belongs(docs, VENDOR).await);
    scope.db.finish().await;
}

#[tokio::test]
async fn a_path_that_is_source_and_shipped_is_shipped() {
    let scope = Scope::of(|shape| {
        shape
            .references(&[(SOURCE, "source")])
            .cached_path(SOURCE, "source")
    })
    .await;
    scope
        .read(
            APP,
            &[(SOURCE, "source", StorePathRole::Source, Some("src"))],
        )
        .await;

    let source = scope.path(SOURCE).await.expect("the source is listed");
    assert_eq!(source.role, StorePathRole::Shipped);
    assert_eq!(source.derivation, scope.db.id_of(APP).await);
    scope.db.finish().await;
}

#[tokio::test]
async fn a_plain_source_folder_is_read_by_the_job_of_its_package() {
    let scope = Scope::of(|shape| shape).await;
    scope
        .read(
            APP,
            &[(SOURCE, "source", StorePathRole::Source, Some("src"))],
        )
        .await;

    let app = scope.db.id_of(APP).await;
    assert_eq!(
        scope.path(SOURCE).await,
        Some(SbomStorePath {
            hash: SOURCE.to_owned(),
            package: "source".to_owned(),
            derivation: app,
            cached_path: None,
            role: StorePathRole::Source,
            source_attribute: Some("src".to_owned()),
        })
    );
    assert!(scope.belongs(app, SOURCE).await);
    assert!(!scope.belongs(app, GCC_OUT).await);
    scope.db.finish().await;
}

#[tokio::test]
async fn paths_that_were_found_for_a_package_with_an_unreadable_library_are_listed() {
    let scope = Scope::of(|shape| shape).await;
    scope
        .read(
            APP,
            &[(SOURCE, "source", StorePathRole::Source, Some("src"))],
        )
        .await;
    scope
        .db
        .execute("UPDATE derivation_read_state SET readable = false")
        .await;

    assert!(scope.path(SOURCE).await.is_some());
    let app = scope.db.id_of(APP).await;
    assert!(scope.belongs(app, SOURCE).await);
    scope.db.finish().await;
}

#[tokio::test]
async fn a_shipped_script_without_derivation_belongs_to_the_package_that_names_it() {
    let scope = Scope::of(|shape| {
        shape
            .references(&[(SCRIPT, "deploy.sh")])
            .cached_path(SCRIPT, "deploy.sh")
            .references(&[(CURL_BIN, "helper.sh")])
            .cached_path(CURL_BIN, "helper.sh")
    })
    .await;

    let app = scope.db.id_of(APP).await;
    for hash in [SCRIPT, CURL_BIN] {
        let script = scope.path(hash).await.expect("the script is listed");
        assert_eq!(script.role, StorePathRole::Shipped);
        assert_eq!(script.derivation, app);
        assert!(scope.belongs(app, hash).await);
    }
    scope.db.finish().await;
}

#[tokio::test]
async fn a_script_still_belongs_to_its_job_after_a_package_with_a_smaller_id_names_it_too() {
    let scope = Scope::selecting(&["app", "docs"], |shape| {
        shape
            .derivation(DOCS)
            .output(DOCS_OUT)
            .job()
            .entry_point("docs")
            .cached_output(DOCS)
            .references(&[(SCRIPT, "deploy.sh")])
            .cached_path(SCRIPT, "deploy.sh")
            .references(&[(CURL_BIN, "helper.sh")])
            .cached_path(CURL_BIN, "helper.sh")
    })
    .await;
    let (app, docs) = (scope.db.id_of(APP).await, scope.db.id_of(DOCS).await);
    assert!(app < docs);
    for hash in [SCRIPT, CURL_BIN] {
        let script = scope.path(hash).await.expect("the script is listed");
        assert_eq!(script.derivation, docs);
    }

    scope
        .db
        .execute(&format!(
            "UPDATE cached_path SET \"references\" = '{SCRIPT}-deploy.sh' WHERE hash = '{APP_OUT}'"
        ))
        .await;

    for hash in [SCRIPT, CURL_BIN] {
        let script = scope.path(hash).await.expect("the script is listed");
        assert_eq!(script.derivation, app);
        assert!(scope.belongs(app, hash).await);
        assert!(scope.belongs(docs, hash).await);
    }
    assert!(!scope.belongs(docs, APP_OUT).await);
    assert!(!scope.belongs(docs, GCC_OUT).await);
    scope.db.finish().await;
}

#[tokio::test]
async fn an_image_without_references_ships_what_its_closure_info_lists() {
    let scope = Scope::of(|shape| {
        shape
            .cached_path(LIST, "closure-info")
            .references(&[(GLIBC_OUT, "glibc-2.40"), (SCRIPT, "deploy.sh")])
            .derivation(GLIBC)
            .output(GLIBC_OUT)
            .cached_output(GLIBC)
    })
    .await;
    scope
        .read(
            APP,
            &[(LIST, "closure-info", StorePathRole::ImagePackageList, None)],
        )
        .await;
    assert!(
        scope.path(LIST).await.is_none(),
        "an output that is no archive has no package list"
    );

    scope
        .db
        .execute(&format!(
            "INSERT INTO nar_file_kind (cached_path, file_path, size, executable, archive, structured, static_library, static_binary, compiled_program, windows_program, python_packaged) \
             SELECT id, 'iso/nixos.iso', 1, false, true, false, false, false, false, false, false FROM cached_path WHERE hash = '{APP_OUT}'"
        ))
        .await;

    assert_eq!(
        scope.roles().await,
        roles(&[
            ("app-1.0", StorePathRole::Shipped),
            ("closure-info", StorePathRole::ImagePackageList),
            ("deploy.sh", StorePathRole::Shipped),
            ("glibc-2.40", StorePathRole::Shipped),
        ])
    );
    let app = scope.db.id_of(APP).await;
    let script = scope.path(SCRIPT).await.expect("the script is listed");
    assert_eq!(script.derivation, app);
    assert_eq!(script.cached_path, None);
    scope.db.finish().await;
}

#[tokio::test]
async fn a_linked_store_path_joins_the_scope_as_source_on_the_next_pass() {
    let scope = Scope::of(|shape| {
        shape
            .cached_path(VENDOR, "cargo-vendor-dir")
            .references(&[(REGISTRY, "vendor-registry"), (SCRIPT, "hook.sh")])
            .cached_path(REGISTRY, "vendor-registry")
            .references(&[(RING, "ring-0.17.8"), (VENDOR, "cargo-vendor-dir")])
    })
    .await;
    scope
        .read(
            APP,
            &[(
                VENDOR,
                "cargo-vendor-dir",
                StorePathRole::Source,
                Some("cargoVendorDir"),
            )],
        )
        .await;
    assert!(scope.path(REGISTRY).await.is_none());

    scope.link(VENDOR, &[REGISTRY]).await;
    scope.link(REGISTRY, &[RING, VENDOR]).await;

    let app = scope.db.id_of(APP).await;
    let registry = scope.path(REGISTRY).await.expect("the registry is listed");
    assert_eq!(registry.role, StorePathRole::Source);
    assert_eq!(
        registry.source_attribute.as_deref(),
        Some("cargoVendorDir/vendor-registry")
    );
    let ring = scope.path(RING).await.expect("the crate is listed");
    assert_eq!(ring.package, "ring-0.17.8");
    assert_eq!(ring.derivation, app);
    assert_eq!(ring.cached_path, None);
    assert_eq!(
        ring.source_attribute.as_deref(),
        Some("cargoVendorDir/vendor-registry/ring")
    );
    let vendor = scope.path(VENDOR).await.expect("the folder is listed");
    assert_eq!(vendor.source_attribute.as_deref(), Some("cargoVendorDir"));
    assert!(scope.path(SCRIPT).await.is_none());
    assert!(scope.belongs(app, RING).await);
    scope.db.finish().await;
}

#[tokio::test]
async fn a_link_reported_for_a_copy_of_another_project_is_not_followed() {
    let scope = Scope::of(|shape| {
        shape
            .projects_isolated(true)
            .evaluation(EvaluationId::now_v7())
            .cached_path(VENDOR, "cargo-deps")
            .references(&[(RING, "ring-0.17.8")])
    })
    .await;
    scope
        .read(
            APP,
            &[(
                VENDOR,
                "cargo-deps",
                StorePathRole::Source,
                Some("cargoDeps"),
            )],
        )
        .await;
    scope.link(VENDOR, &[RING]).await;

    let vendor = scope.path(VENDOR).await.expect("the folder is listed");
    assert_eq!(vendor.cached_path, None);
    assert!(scope.path(RING).await.is_none());
    let app = scope.db.id_of(APP).await;
    assert!(!scope.belongs(app, RING).await);
    scope.db.finish().await;
}

#[tokio::test]
async fn a_library_with_another_shipped_output_is_not_a_linked_library() {
    let library = |references: &'static [(&'static str, &'static str)]| {
        move |shape: Shape| {
            shape
                .references(references)
                .derivation(CURL)
                .named_output(CURL_BIN, "bin")
                .named_output(CURL_DEV, "dev")
        }
    };
    let read = [(CURL_DEV, "curl-8.0-dev", StorePathRole::LinkedLibrary, None)];

    let linked = Scope::of(library(&[])).await;
    linked.read(APP, &read).await;
    let dev = linked.path(CURL_DEV).await.expect("the library is listed");
    assert_eq!(dev.role, StorePathRole::LinkedLibrary);
    assert_eq!(dev.derivation, linked.db.id_of(APP).await);
    linked.db.finish().await;

    let shipped = Scope::of(library(&[(CURL_BIN, "curl-8.0-bin")])).await;
    shipped.read(APP, &read).await;
    assert!(shipped.path(CURL_DEV).await.is_none());
    shipped.db.finish().await;
}

#[tokio::test]
async fn the_compiler_is_listed_and_has_no_job() {
    let scope = Scope::of(|shape| shape).await;
    scope
        .read(
            APP,
            &[(
                GCC_OUT,
                "gcc-15",
                StorePathRole::StaticallyLinkedPackage,
                None,
            )],
        )
        .await;

    let gcc = scope.path(GCC_OUT).await.expect("the compiler is listed");
    assert_eq!(gcc.role, StorePathRole::StaticallyLinkedPackage);
    let app = scope.db.id_of(APP).await;
    assert!(!scope.belongs(app, GCC_OUT).await);
    scope.db.finish().await;
}

#[tokio::test]
async fn a_path_named_by_two_packages_belongs_to_the_smaller_derivation_id() {
    let scope = Scope::selecting(&["app", "docs"], |shape| {
        shape
            .derivation(DOCS)
            .output(DOCS_OUT)
            .job()
            .entry_point("docs")
            .cached_output(DOCS)
    })
    .await;
    for (derivation, attribute) in [(DOCS, "src"), (APP, "cargoDeps")] {
        scope
            .read(
                derivation,
                &[(SOURCE, "source", StorePathRole::Source, Some(attribute))],
            )
            .await;
    }
    let (app, docs) = (scope.db.id_of(APP).await, scope.db.id_of(DOCS).await);

    let source = scope.path(SOURCE).await.expect("the source is listed");
    let (derivation, attribute) = if app < docs {
        (app, "cargoDeps")
    } else {
        (docs, "src")
    };
    assert_eq!(source.derivation, derivation);
    assert_eq!(source.source_attribute.as_deref(), Some(attribute));
    scope.db.finish().await;
}

#[tokio::test]
async fn an_output_belongs_to_the_derivation_whose_text_the_project_can_read() {
    let scope = Scope::of(|shape| {
        shape
            .projects_isolated(true)
            .derivation(CURL)
            .output(CURL_BIN)
            .derivation(GCC)
            .output(GCC_OUT)
    })
    .await;
    let mut producers = [scope.db.id_of(CURL).await, scope.db.id_of(GCC).await];
    producers.sort();
    let [of_another_project, of_the_project] = producers;
    scope
        .db
        .execute(&format!(
            "UPDATE derivation_output SET hash = '{SOURCE}', package = 'source' \
             WHERE derivation IN ('{of_another_project}', '{of_the_project}'); \
             INSERT INTO derivation_text (derivation, compressed_drv) \
             VALUES ('{of_another_project}', ''), ('{of_the_project}', ''); \
             INSERT INTO derivation_text_producer (derivation, worker_registration) \
             VALUES ('{of_another_project}', gen_random_uuid()); \
             INSERT INTO derivation_text_producer (derivation, worker_registration) \
             SELECT '{of_the_project}', trusted.worker_registration \
             FROM store_path_content_producer trusted \
             JOIN cached_path app ON app.id = trusted.cached_path WHERE app.hash = '{APP_OUT}'"
        ))
        .await;

    let found = find_derivations_for_output_hashes(
        &scope.db.connection(),
        scope.db.project_of(scope.source).await,
        &[SOURCE.to_owned()],
    )
    .await
    .expect("the derivations are readable");

    assert_eq!(found[SOURCE].derivation, of_the_project);
    scope.db.finish().await;
}
