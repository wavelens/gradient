/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::path::PathBuf;
use std::sync::Arc;

use gradient_db::evaluations::sbom::start_sbom_evaluation;
use gradient_db::evaluations::sbom_store_paths::{StorePathRole, sbom_store_paths};
use gradient_db::store_path_content_variant_trust::ISOLATE_PROJECTS_SETTING_NAME;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::{IdentityMapping, RotatedHashMapping};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::{Shape, shape};
use gradient_util::nar::single_file_nar;
use gradient_wire::content_addressed_store_path_from_name_address_references::path_for;
use harmonia_store_content_address::ContentAddress;
use harmonia_store_path::StorePathSet;
use harmonia_utils_hash::Sha256;
use sea_orm::sqlx::postgres::PgConnectOptions;

use super::*;
use crate::testing::{ctx_with_crypt_file, secret_file};

const APP: char = 'a';
const SOURCE: char = 'b';
const PATCHES: char = 'c';
const VENDOR: char = 'd';
const ZLIB: char = 'f';
const ZLIB_DEV: char = 'g';
const ZLIB_MAN: char = 'h';
const CURL_DEV: char = 'i';
const STDENV: char = 'j';
const WRAPPER: char = 'k';
const GCC: char = 'l';
const GLIBC: char = 'm';
const LIST: char = 'n';
const SQUASHFS: char = 'p';
const LISTED: char = 'q';
const SECOND: char = 'r';
const THIRD: char = 's';

type Row = (String, StorePathRole, Option<String>);

fn hash(letter: char) -> String {
    format!("{letter}0").repeat(16)
}

fn store_path(letter: char, package: &str) -> String {
    format!("/nix/store/{}-{package}", hash(letter))
}

struct Package {
    name: &'static str,
    outputs: Vec<(&'static str, char)>,
    attributes: Vec<(&'static str, String)>,
    input_sources: Vec<String>,
    structured: bool,
    fixed_output: bool,
}

fn package(name: &'static str, outputs: &[(&'static str, char)]) -> Package {
    Package {
        name,
        outputs: outputs.to_vec(),
        attributes: Vec::new(),
        input_sources: Vec::new(),
        structured: false,
        fixed_output: false,
    }
}

impl Package {
    fn attribute(mut self, name: &'static str, paths: &[String]) -> Self {
        self.attributes.push((name, paths.join(" ")));
        self
    }

    fn input_source(mut self, path: String) -> Self {
        self.input_sources.push(path);
        self
    }

    fn structured(mut self) -> Self {
        self.structured = true;
        self
    }

    fn text(&self) -> String {
        let outputs: Vec<String> = self
            .outputs
            .iter()
            .map(|(name, letter)| {
                let suffix = if *name == "out" {
                    String::new()
                } else {
                    format!("-{name}")
                };
                let path = store_path(*letter, &format!("{}{suffix}", self.name));
                let hash = if self.fixed_output { "sha256" } else { "" };
                format!(r#"("{name}","{path}","{hash}","{hash}")"#)
            })
            .collect();
        let environment = if self.structured {
            let attributes: serde_json::Map<String, serde_json::Value> = self
                .attributes
                .iter()
                .map(|(name, text)| {
                    let value = if name.ends_with('s') && *name != "cargoDeps" {
                        serde_json::json!(text.split(' ').collect::<Vec<_>>())
                    } else {
                        serde_json::json!(text)
                    };
                    ((*name).to_owned(), value)
                })
                .collect();
            let json = serde_json::to_string(&attributes).expect("the attributes are JSON");
            format!(r#"("__json",{json:?}),("name","{}")"#, self.name)
        } else {
            let mut attributes: Vec<String> = self
                .attributes
                .iter()
                .map(|(name, text)| format!(r#"("{name}","{text}")"#))
                .collect();
            attributes.push(format!(r#"("name","{}")"#, self.name));
            attributes.join(",")
        };
        let input_sources: Vec<String> = self
            .input_sources
            .iter()
            .map(|path| format!("{path:?}"))
            .collect();
        format!(
            r#"Derive([{}],[],[{}],"x86_64-linux","/bin/sh",[],[{environment}])"#,
            outputs.join(","),
            input_sources.join(",")
        )
    }

    fn drv_name(&self) -> String {
        format!("{}.drv", self.name)
    }

    fn drv_hash(&self, mapper: &StorePathMapper) -> String {
        let references: StorePathSet = self
            .input_sources
            .iter()
            .filter_map(|path| path.strip_prefix("/nix/store/")?.parse().ok())
            .collect();
        let path = path_for(
            &self.drv_name(),
            &ContentAddress::Text(Sha256::digest(self.text())),
            &references,
        )
        .expect("a text store path")
        .to_string();
        let stored = mapper
            .inbound_text_if_exact_store_path(&path)
            .expect("a store path");
        StorePath::parse_stored(&stored)
            .expect("a stored path")
            .hash()
            .to_owned()
    }

    fn drv(&self, mapper: &StorePathMapper) -> String {
        format!("{}-{}", self.drv_hash(mapper), self.drv_name())
    }
}

fn mapped(mapper: &StorePathMapper, letter: char) -> String {
    mapper
        .stored_hash_text_from_inbound_hash_text(&hash(letter))
        .expect("a store hash")
}

struct StoredPackages {
    ctx: DbContext,
    db: TestDatabase,
    mapper: StorePathMapper,
    source: EvaluationId,
    sbom: EvaluationId,
}

impl StoredPackages {
    async fn of(packages: &[Package]) -> Self {
        Self::shipping(packages, &[]).await
    }

    async fn shipping(packages: &[Package], references: &[(char, &str)]) -> Self {
        Self::on_instance(packages, references, Arc::new(IdentityMapping), |shape| {
            shape
        })
        .await
    }

    async fn on_instance(
        packages: &[Package],
        references: &[(char, &str)],
        mapping: Arc<dyn StorePathMapping>,
        extend: impl FnOnce(Shape) -> Shape,
    ) -> Self {
        let source = EvaluationId::now_v7();
        let mapper = StorePathMapper::for_project(Arc::clone(&mapping), ProjectId::nil())
            .await
            .expect("the test mapping resolves");
        let references: Vec<(String, &str)> = references
            .iter()
            .map(|(letter, package)| (mapped(&mapper, *letter), *package))
            .collect();
        let references: Vec<(&str, &str)> = references
            .iter()
            .map(|(hash, package)| (hash.as_str(), *package))
            .collect();
        let mut stored = shape()
            .evaluation(source)
            .evaluation_status(EvaluationStatus::Completed);
        for (at, package) in packages.iter().enumerate() {
            let drv = package.drv(&mapper);
            stored = stored.derivation(&drv);
            for (name, letter) in &package.outputs {
                stored = stored.named_output(&mapped(&mapper, *letter), name);
            }
            if at == 0 {
                stored = stored
                    .job()
                    .entry_point("app")
                    .cached_output(&drv)
                    .references(&references);
            }
            stored = stored.cached_path(&package.drv_hash(&mapper), &package.drv_name());
        }
        let db = TestDatabase::create_on(
            PgConnectOptions::new().options([(ISOLATE_PROJECTS_SETTING_NAME, true)]),
        )
        .await;
        extend(stored).insert_into(&db.connection()).await;
        let (_secret, secret_path) = secret_file();
        let mut ctx = ctx_with_crypt_file(db.connection(), &secret_path).await;
        ctx.store_path_mapping = mapping;
        for package in packages {
            let nar = zstd::encode_all(
                single_file_nar(package.text().as_bytes(), false).as_slice(),
                0,
            )
            .expect("zstd compresses the NAR");
            ctx.storage
                .nar_storage
                .put(&format!("{}-abc", package.drv_hash(&mapper)), nar)
                .await
                .expect("the NAR is stored");
        }
        let sbom = Self::evaluation_of(&db, source).await;
        Self {
            ctx,
            db,
            mapper,
            source,
            sbom,
        }
    }

    async fn evaluation_of(db: &TestDatabase, source: EvaluationId) -> EvaluationId {
        db.execute(&format!(
            "UPDATE evaluation SET status = {failed} WHERE previous = '{source}'",
            failed = i32::from(EvaluationStatus::Failed),
        ))
        .await;
        let entry_points = db.entry_point_ids_of(source).await;
        start_sbom_evaluation(&db.connection(), source, &entry_points)
            .await
            .expect("the sbom evaluation starts")
    }

    async fn fill(&self) {
        fill_library_store_paths(&self.ctx, self.sbom)
            .await
            .expect("the derivation files are read");
    }

    async fn fill_with_time_limit_of_zero(&self) {
        fill_library_store_paths_with_time_limit(&self.ctx, self.sbom, Duration::ZERO)
            .await
            .expect("the derivation files are read");
    }

    async fn fill_many_at_once(&self, evaluations: &[EvaluationId]) {
        let project = self.db.project_of(self.source).await;
        let mut reads = Vec::new();
        for evaluation in evaluations {
            let mut files = ParsedDrvFiles::new(&self.ctx, project, DERIVATION_READ_TIME_LIMIT)
                .await
                .expect("the project has a mapper");
            let failed = files
                .read_unread_package_derivations(*evaluation)
                .await
                .expect("the derivation files are read");
            reads.push((*evaluation, files, failed));
        }
        for (evaluation, files, failed) in reads {
            files
                .record_read_failures(evaluation, failed)
                .await
                .expect("the storage errors are stored");
        }
    }

    async fn has_unread_package(&self, evaluation: EvaluationId) -> bool {
        let db = self.db.connection();
        let project = self.db.project_of(evaluation).await;
        let paths = sbom_store_paths(&db, evaluation)
            .await
            .expect("the store paths are readable");
        !find_unread_shipped_derivations(&db, project, evaluation, &paths)
            .await
            .expect("the read states are readable")
            .is_empty()
    }

    async fn move_stored_timestamps_back_one_minute(&self) {
        self.db
            .execute("UPDATE evaluation SET created_at = created_at - interval '1 minute'")
            .await;
        self.db
            .execute(
                "UPDATE derivation_read_state \
                 SET last_read_result_at = last_read_result_at - interval '1 minute', \
                     first_read_error_at = first_read_error_at - interval '1 minute', \
                     last_read_error_at = last_read_error_at - interval '1 minute'",
            )
            .await;
    }

    fn cause_storage_error(&self, package: &Package) {
        let file = self.nar_file(package);
        std::fs::remove_file(&file).expect("the stored NAR exists");
        std::fs::create_dir(&file).expect("a directory replaces the stored NAR");
    }

    async fn rows(&self, package: &Package) -> Vec<Row> {
        let id = self.db.id_of(&package.drv(&self.mapper)).await;
        let project = self.db.project_of(self.sbom).await;
        let mut rows: Vec<Row> = self
            .db
            .rows::<EPackageReadPaths>()
            .await
            .into_iter()
            .filter(|row| row.project == project && row.derivation == id)
            .map(|row| (row.package, row.role, row.source_attribute))
            .collect();
        rows.sort();
        rows
    }

    async fn names_and_versions(&self) -> Vec<String> {
        self.db
            .texts(&format!(
                "SELECT d.name || ' ' || coalesce(own.pname, '-') || ' ' || coalesce(own.version, '-') \
                   || ' ' || replace(own.build_folders, E'\n', ',') \
                 FROM project_derivation_package_name_version own \
                 JOIN derivation d ON d.id = own.derivation \
                 WHERE own.project = '{}' ORDER BY 1",
                self.db.project_of(self.sbom).await
            ))
            .await
    }

    async fn source_urls_and_command_hashes(&self) -> Vec<String> {
        self.db
            .texts(
                "SELECT d.name || ' ' || coalesce(replace(own.derivation_source_urls, E'\n', ','), '-') \
                   || ' ' || coalesce(left(own.build_command_hash, 4), '-') \
                 FROM project_derivation_package_name_version own \
                 JOIN derivation d ON d.id = own.derivation ORDER BY 1",
            )
            .await
    }

    async fn read_states(&self, evaluation: EvaluationId) -> Vec<String> {
        self.db
            .texts(&format!(
                "SELECT d.name || ' ' || s.readable FROM derivation_read_state s \
                 JOIN derivation d ON d.id = s.derivation \
                 WHERE s.project = '{}' AND s.last_read_result_at IS NOT NULL ORDER BY 1",
                self.db.project_of(evaluation).await
            ))
            .await
    }

    async fn roles(&self) -> Vec<(String, StorePathRole)> {
        let mut roles: Vec<_> = sbom_store_paths(&self.db.connection(), self.sbom)
            .await
            .expect("the store paths are readable")
            .into_iter()
            .map(|path| (path.package, path.role))
            .collect();
        roles.sort();
        roles
    }

    fn nar_file(&self, package: &Package) -> PathBuf {
        let key = format!("{}-abc", package.drv_hash(&self.mapper));
        self.ctx
            .storage
            .nar_storage
            .local_base()
            .expect("the test store is local")
            .join("nars")
            .join(&key[..2])
            .join(format!("{}.nar.zst", &key[2..]))
    }
}

fn source(package: &str, attribute: &str) -> Row {
    (
        package.to_owned(),
        StorePathRole::Source,
        Some(attribute.to_owned()),
    )
}

fn library(package: &str) -> Row {
    (package.to_owned(), StorePathRole::LinkedLibrary, None)
}

fn sorted(mut rows: Vec<Row>) -> Vec<Row> {
    rows.sort();
    rows
}

#[tokio::test]
async fn source_attribute_tells_custom_lock_in_src_and_cargo_deps_apart() {
    let packages = [package("app-1.0", &[("out", APP)])
        .attribute("cargoDeps", &[store_path(VENDOR, "app-vendor")])
        .attribute(
            "srcs",
            &[store_path(SOURCE, "source"), store_path(PATCHES, "patches")],
        )
        .attribute("src", &[format!("{}/cli", store_path(SOURCE, "source"))])
        .attribute("goModules", &["none".to_owned()])];
    let stored = StoredPackages::of(&packages).await;

    stored.fill().await;

    assert_eq!(
        stored.rows(&packages[0]).await,
        sorted(vec![
            source("app-vendor", "cargoDeps"),
            source("patches", "srcs.1"),
            source("source", "src"),
        ])
    );
    assert_eq!(stored.names_and_versions().await, ["app-1.0 - - cli"]);
    assert_eq!(stored.read_states(stored.source).await, ["app-1.0 true"]);
    stored.db.finish().await;
}

#[tokio::test]
async fn a_library_named_by_its_dev_output_is_read_in_all_outputs() {
    let packages = [
        package("app-1.0", &[("out", APP)])
            .attribute("buildInputs", &[store_path(ZLIB_DEV, "zlib-1.3-dev")]),
        package(
            "zlib-1.3",
            &[("out", ZLIB), ("dev", ZLIB_DEV), ("man", ZLIB_MAN)],
        ),
    ];
    let stored = StoredPackages::of(&packages).await;

    stored.fill().await;

    assert_eq!(
        stored.rows(&packages[0]).await,
        sorted(vec![library("zlib-1.3"), library("zlib-1.3-dev")])
    );
    stored.db.finish().await;
}

fn app_with_curl_and_zlib(structured: bool) -> [Package; 6] {
    let app = package("app-1.0", &[("out", APP)])
        .attribute("src", &[store_path(SOURCE, "source")])
        .attribute("stdenv", &[store_path(STDENV, "stdenv")])
        .attribute("buildInputs", &[store_path(CURL_DEV, "curl-8.0-dev")]);
    [
        if structured { app.structured() } else { app },
        package("curl-8.0", &[("dev", CURL_DEV)])
            .attribute("buildInputs", &[store_path(PATCHES, "only-for-curl")])
            .attribute(
                "propagatedBuildInputs",
                &[store_path(ZLIB_DEV, "zlib-1.3-dev")],
            ),
        package("zlib-1.3", &[("out", ZLIB), ("dev", ZLIB_DEV)]).attribute(
            "propagatedBuildInputs",
            &[store_path(CURL_DEV, "curl-8.0-dev")],
        ),
        package("only-for-curl", &[("out", PATCHES)]),
        package("stdenv", &[("out", STDENV)])
            .attribute(
                "defaultNativeBuildInputs",
                &[
                    store_path(LISTED, "strip.sh"),
                    store_path(WRAPPER, "gcc-wrapper-15"),
                ],
            )
            .input_source(store_path(LISTED, "strip.sh")),
        package("gcc-wrapper-15", &[("out", WRAPPER)])
            .attribute("cc", &[store_path(GCC, "gcc-15")])
            .attribute("libc_lib", &[store_path(GLIBC, "glibc-2.40")]),
    ]
}

fn rows_of_app_with_curl_and_zlib() -> Vec<Row> {
    sorted(vec![
        library("curl-8.0-dev"),
        library("zlib-1.3"),
        library("zlib-1.3-dev"),
        source("source", "src"),
        (
            "gcc-15".to_owned(),
            StorePathRole::StaticallyLinkedPackage,
            None,
        ),
        (
            "glibc-2.40".to_owned(),
            StorePathRole::StaticallyLinkedPackage,
            None,
        ),
    ])
}

#[tokio::test]
async fn propagated_libraries_and_the_c_library_and_compiler_of_the_stdenv_are_found() {
    let packages = app_with_curl_and_zlib(false);
    let stored = StoredPackages::of(&packages).await;

    stored.fill().await;

    assert_eq!(
        stored.rows(&packages[0]).await,
        rows_of_app_with_curl_and_zlib()
    );
    assert_eq!(stored.read_states(stored.source).await, ["app-1.0 true"]);
    stored.db.finish().await;
}

#[tokio::test]
async fn the_own_name_and_version_of_a_package_and_its_libraries_are_stored() {
    let named = |package: Package, pname: &str| package.attribute("pname", &[pname.to_owned()]);
    for structured in [false, true] {
        let [app, curl, zlib, unused, stdenv, wrapper] = app_with_curl_and_zlib(structured);
        let packages = [
            named(app, "app")
                .attribute("sourceRoot", &["source/examples".to_owned()])
                .attribute("cargoRoot", &["docs".to_owned()])
                .attribute(
                    "subPackages",
                    &["cmd/app", "examples/base"].map(str::to_owned),
                ),
            named(curl, "curl").attribute("version", &["8.0".to_owned()]),
            zlib,
            named(unused, "only-for-curl"),
            stdenv,
            wrapper,
            named(package("gcc-15", &[("out", GCC)]), "gcc"),
            package("glibc-2.40", &[("out", GLIBC)]).attribute("version", &["minimal".to_owned()]),
        ];
        let stored = StoredPackages::of(&packages).await;

        stored.fill().await;

        assert_eq!(
            stored.names_and_versions().await,
            [
                "app-1.0 app - source/examples,docs,cmd/app,examples/base",
                "curl-8.0 curl 8.0 ",
                "gcc-15 gcc - ",
                "glibc-2.40 - minimal ",
                "zlib-1.3 - - ",
            ]
        );
        stored.db.finish().await;
    }
}

#[tokio::test]
async fn the_download_address_of_the_source_and_its_build_commands_are_stored() {
    let source = || {
        package("app-1.0.tar.gz", &[("out", SOURCE)])
            .attribute("urls", &["mirror://gnu/app/app-1.0.tar.gz".to_owned()])
    };
    for (fixed_output, urls) in [(true, "mirror://gnu/app/app-1.0.tar.gz"), (false, "-")] {
        let packages = [
            package("app-1.0", &[("out", APP)])
                .attribute("src", &[store_path(SOURCE, "app-1.0.tar.gz")])
                .attribute("installPhase", &["make install".to_owned()]),
            Package {
                fixed_output,
                ..source()
            },
        ];
        let stored = StoredPackages::of(&packages).await;

        stored.fill().await;

        let expected = format!("app-1.0 {urls} -");
        assert_eq!(stored.source_urls_and_command_hashes().await, [expected]);
        stored.db.finish().await;
    }

    let wrapper = |command: &str| {
        package("sudo-wrapper", &[("out", APP)])
            .input_source(store_path(SOURCE, "wrapper.c"))
            .attribute("installPhase", &[command.to_owned()])
    };
    let compile = format!("cc {} -o $out", store_path(SOURCE, "wrapper.c"));
    for (command, has_hash) in [(compile.as_str(), true), ("cc other.c", false)] {
        let stored = StoredPackages::of(&[wrapper(command)]).await;

        stored.fill().await;

        let found = stored.source_urls_and_command_hashes().await;
        assert_eq!(found[0] != "sudo-wrapper - -", has_hash, "{found:?}");
        stored.db.finish().await;
    }
}

#[test]
fn builds_of_one_local_file_have_the_same_hash_only_when_nothing_but_the_name_differs() {
    let hash_of = |package: Package| {
        let derivation = parse_drv(package.text().as_bytes()).expect("a derivation file");
        hash_build_commands_for_source_file(&derivation)
    };
    let wrapper_file = store_path(SOURCE, "wrapper.c");
    let build = |name: &'static str, output: char| {
        let command = format!("cc $CFLAGS {wrapper_file} -o $out/bin");
        let wrapper = package(name, &[("out", output)]).input_source(wrapper_file.clone());
        let wrapper = wrapper.attribute("installPhase", &[command]);
        wrapper.attribute("prefix", &[store_path(output, name)])
    };
    let flags = |program: &str| {
        let program = store_path(ZLIB, program);
        [format!("-DSOURCE_PROG={program}"), "-Wall".to_owned()]
    };
    let sudo = || build("sudo-wrapper", APP).attribute("CFLAGS", &flags("sudo"));
    let mount = || build("mount-wrapper", GLIBC).attribute("CFLAGS", &flags("mount"));
    let other_flags = || build("mount-wrapper", GLIBC).attribute("CFLAGS", &["-O3".to_owned()]);
    for structured in [false, true] {
        let build = |package: Package| {
            hash_of(Package {
                structured,
                ..package
            })
        };
        let expected = build(sudo());
        assert!(expected.is_some());
        assert_eq!(build(mount()), expected);
        let without_checks = mount().attribute("doCheck", &["1".to_owned()]);
        assert_eq!(build(without_checks), expected);
        let other_file = store_path(ZLIB, "payload.tar.gz");
        for other in [
            mount().attribute("payload", std::slice::from_ref(&other_file)),
            mount().attribute("postInstall", &["cp $payload $out".to_owned()]),
            mount().input_source(other_file),
            other_flags(),
        ] {
            assert_ne!(build(other), expected);
        }
        let named = |package: Package| {
            build(package.attribute("postInstall", &["cp payload/${name}/* $out".to_owned()]))
        };
        assert_ne!(named(sudo()), named(mount()));
        for (file, has_name_in_hash) in [
            ("unpack.sh", true),
            ("payload.c", false),
            ("common.h", false),
            ("cross-file.conf", false),
            ("default-builder.sh", false),
        ] {
            let with_file = |package: Package| {
                let file = store_path(ZLIB, file);
                let command = format!("sh {file}");
                let package = package.input_source(file);
                build(package.attribute("postInstall", &[command]))
            };
            let hashes = (with_file(sudo()), with_file(mount()));
            assert_eq!(hashes.0 != hashes.1, has_name_in_hash, "{file}");
        }
    }
}

#[tokio::test]
async fn a_source_without_a_readable_drv_leaves_the_package_readable() {
    let packages = [package("app-1.0", &[("out", APP)])
        .attribute("src", &[store_path(SOURCE, "app-1.0.tar.gz")])];
    let stored = StoredPackages::of(&packages).await;

    stored.fill().await;

    assert_eq!(
        stored.source_urls_and_command_hashes().await,
        ["app-1.0 - -"]
    );
    assert!(!stored.has_unread_package(stored.sbom).await);
    stored.db.finish().await;
}

async fn assert_incomplete_until_the_next_evaluation(missing: usize, found: &[&str]) {
    let packages = app_with_curl_and_zlib(false);
    let mut stored = StoredPackages::of(&packages).await;
    let file = stored.nar_file(&packages[missing]);
    let nar = std::fs::read(&file).expect("the stored NAR is readable");
    std::fs::remove_file(&file).expect("the stored NAR exists");

    stored.fill().await;
    assert_eq!(
        stored.read_states(stored.source).await,
        ["app-1.0 false"],
        "{}",
        packages[missing].name
    );
    let rows: Vec<Row> = rows_of_app_with_curl_and_zlib()
        .into_iter()
        .filter(|(package, ..)| found.contains(&package.as_str()))
        .collect();
    assert_eq!(rows.len(), found.len());
    assert_eq!(stored.rows(&packages[0]).await, rows);

    std::fs::write(&file, nar).expect("the NAR is stored again");
    stored.fill().await;
    assert_eq!(stored.rows(&packages[0]).await, rows);

    stored.sbom = StoredPackages::evaluation_of(&stored.db, stored.source).await;
    assert_eq!(
        stored.rows(&packages[0]).await,
        rows,
        "a new evaluation keeps the known rows"
    );
    stored.fill().await;
    assert_eq!(stored.read_states(stored.source).await, ["app-1.0 true"]);
    assert_eq!(
        stored.rows(&packages[0]).await,
        rows_of_app_with_curl_and_zlib()
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn a_missing_drv_of_a_library_leaves_the_package_unreadable_for_this_evaluation() {
    assert_incomplete_until_the_next_evaluation(
        1,
        &["curl-8.0-dev", "gcc-15", "glibc-2.40", "source"],
    )
    .await;
}

#[tokio::test]
async fn a_missing_drv_of_the_stdenv_leaves_the_package_unreadable_for_this_evaluation() {
    assert_incomplete_until_the_next_evaluation(
        4,
        &["curl-8.0-dev", "source", "zlib-1.3", "zlib-1.3-dev"],
    )
    .await;
}

#[tokio::test]
async fn a_missing_drv_of_a_stdenv_tool_leaves_the_package_unreadable_for_this_evaluation() {
    assert_incomplete_until_the_next_evaluation(
        5,
        &["curl-8.0-dev", "source", "zlib-1.3", "zlib-1.3-dev"],
    )
    .await;
}

#[tokio::test]
async fn a_library_without_derivation_leaves_the_package_unreadable() {
    let packages = [package("app-1.0", &[("out", APP)])
        .attribute("src", &[store_path(SOURCE, "source")])
        .attribute("buildInputs", &[store_path(ZLIB_DEV, "zlib-1.3-dev")])];
    let stored = StoredPackages::of(&packages).await;

    stored.fill().await;

    assert_eq!(stored.read_states(stored.source).await, ["app-1.0 false"]);
    assert_eq!(stored.rows(&packages[0]).await, [source("source", "src")]);
    stored.db.finish().await;
}

#[tokio::test]
async fn a_plain_file_in_the_build_inputs_of_a_package_or_library_is_no_library() {
    let packages = [
        package("app-1.0", &[("out", APP)])
            .attribute(
                "buildInputs",
                &[
                    store_path(LISTED, "setup-hook.sh"),
                    store_path(ZLIB_DEV, "zlib-1.3-dev"),
                ],
            )
            .input_source(store_path(LISTED, "setup-hook.sh")),
        package("zlib-1.3", &[("out", ZLIB), ("dev", ZLIB_DEV)])
            .attribute(
                "propagatedBuildInputs",
                &[store_path(PATCHES, "setup-hook.sh")],
            )
            .input_source(store_path(PATCHES, "setup-hook.sh")),
    ];
    let stored = StoredPackages::of(&packages).await;

    stored.fill().await;

    assert_eq!(
        stored.rows(&packages[0]).await,
        sorted(vec![library("zlib-1.3"), library("zlib-1.3-dev")])
    );
    assert_eq!(stored.read_states(stored.source).await, ["app-1.0 true"]);
    stored.db.finish().await;
}

#[tokio::test]
async fn a_project_does_not_see_libraries_that_only_another_project_can_read() {
    let packages = app_with_curl_and_zlib(false);
    let other = EvaluationId::now_v7();
    let mapper = StorePathMapper::for_project(Arc::new(IdentityMapping), ProjectId::nil())
        .await
        .expect("the identity mapping resolves");
    let drv = packages[0].drv(&mapper);
    let mut stored =
        StoredPackages::on_instance(&packages, &[], Arc::new(IdentityMapping), |shape| {
            shape
                .evaluation(other)
                .evaluation_status(EvaluationStatus::Completed)
                .derivation(&drv)
                .job()
                .entry_point("app")
        })
        .await;
    stored
        .db
        .execute(&format!(
            "INSERT INTO store_path_content_producer \
               (id, cached_path, kind, uploading_member_project_id, created_at) \
             SELECT gen_random_uuid(), cp.id, 2, '{}', now() FROM cached_path cp WHERE cp.hash = '{}'",
            stored.db.project_of(other).await,
            packages[0].drv_hash(&mapper),
        ))
        .await;
    stored.fill().await;
    let of_the_reading_project = stored.roles().await;
    assert_eq!(stored.read_states(stored.source).await, ["app-1.0 true"]);

    stored.sbom = StoredPackages::evaluation_of(&stored.db, other).await;
    stored.fill().await;

    assert_eq!(stored.read_states(other).await, ["app-1.0 false"]);
    assert_eq!(
        stored.roles().await,
        [
            ("app-1.0".to_owned(), StorePathRole::Shipped),
            ("curl-8.0-dev".to_owned(), StorePathRole::LinkedLibrary),
            ("source".to_owned(), StorePathRole::Source),
        ]
    );
    assert_eq!(of_the_reading_project.len(), 7);
    stored.db.finish().await;
}

#[tokio::test]
async fn a_derivation_with_structured_attributes_has_the_same_sources_and_libraries() {
    let packages = app_with_curl_and_zlib(true);
    let stored = StoredPackages::of(&packages).await;

    stored.fill().await;

    assert_eq!(
        stored.rows(&packages[0]).await,
        rows_of_app_with_curl_and_zlib()
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn sources_and_libraries_are_found_with_store_hashes_of_the_server() {
    let packages = app_with_curl_and_zlib(false);
    let stored =
        StoredPackages::on_instance(&packages, &[], Arc::new(RotatedHashMapping), |shape| shape)
            .await;

    stored.fill().await;

    assert_eq!(
        stored.rows(&packages[0]).await,
        rows_of_app_with_curl_and_zlib()
    );
    let mut hashes: Vec<String> = stored
        .db
        .rows::<EPackageReadPaths>()
        .await
        .into_iter()
        .filter(|row| row.role == StorePathRole::Source)
        .map(|row| row.hash)
        .collect();
    hashes.sort();
    assert_eq!(hashes, [mapped(&stored.mapper, SOURCE)]);
    stored.db.finish().await;
}

fn three_shipped_packages() -> [Package; 3] {
    [
        package("app-1.0", &[("out", APP)]).attribute("src", &[store_path(SOURCE, "source")]),
        package("second-1.0", &[("out", SECOND)])
            .attribute("src", &[store_path(PATCHES, "patches")]),
        package("third-1.0", &[("out", THIRD)])
            .attribute("cargoDeps", &[store_path(VENDOR, "app-vendor")]),
    ]
}

const THREE_SHIPPED_REFERENCES: [(char, &str); 2] = [(SECOND, "second-1.0"), (THIRD, "third-1.0")];

#[tokio::test]
async fn an_unreadable_derivation_file_does_not_hide_the_sources_of_the_others() {
    let packages = three_shipped_packages();
    let stored = StoredPackages::shipping(&packages, &THREE_SHIPPED_REFERENCES).await;
    std::fs::remove_file(stored.nar_file(&packages[1])).expect("the stored NAR exists");

    stored.fill().await;

    assert_eq!(
        stored.read_states(stored.source).await,
        ["app-1.0 true", "second-1.0 false", "third-1.0 true"]
    );
    assert_eq!(stored.rows(&packages[0]).await, [source("source", "src")]);
    assert_eq!(stored.rows(&packages[1]).await, []);
    assert_eq!(
        stored.rows(&packages[2]).await,
        [source("app-vendor", "cargoDeps")]
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn a_new_evaluation_of_the_same_source_reads_an_unreadable_drv_again() {
    let packages = three_shipped_packages();
    let mut stored = StoredPackages::shipping(&packages, &THREE_SHIPPED_REFERENCES).await;
    let nar = std::fs::read(stored.nar_file(&packages[1])).expect("the stored NAR is readable");
    std::fs::remove_file(stored.nar_file(&packages[1])).expect("the stored NAR exists");
    stored.fill().await;
    std::fs::write(stored.nar_file(&packages[1]), nar).expect("the NAR is stored again");
    for readable in [&packages[0], &packages[2]] {
        std::fs::remove_file(stored.nar_file(readable)).expect("the stored NAR exists");
    }

    stored.fill().await;
    assert_eq!(
        stored.read_states(stored.source).await,
        ["app-1.0 true", "second-1.0 false", "third-1.0 true"]
    );

    stored.sbom = StoredPackages::evaluation_of(&stored.db, stored.source).await;
    stored.fill().await;
    assert_eq!(
        stored.read_states(stored.source).await,
        ["app-1.0 true", "second-1.0 true", "third-1.0 true"]
    );
    assert_eq!(stored.rows(&packages[1]).await, [source("patches", "src")]);
    stored.db.finish().await;
}

#[tokio::test]
async fn a_drv_is_read_again_after_a_storage_error() {
    let packages = three_shipped_packages();
    let stored = StoredPackages::shipping(&packages, &THREE_SHIPPED_REFERENCES).await;
    let file = stored.nar_file(&packages[1]);
    let nar = std::fs::read(&file).expect("the stored NAR is readable");
    stored.cause_storage_error(&packages[1]);

    stored.fill().await;
    assert_eq!(
        stored.read_states(stored.source).await,
        ["app-1.0 true", "third-1.0 true"]
    );

    std::fs::remove_dir(&file).expect("the directory is removed");
    std::fs::write(&file, nar).expect("the NAR is stored again");
    stored.fill().await;
    assert_eq!(stored.rows(&packages[1]).await, [source("patches", "src")]);
    stored.db.finish().await;
}

#[tokio::test]
async fn a_stored_drv_that_cannot_be_decompressed_is_unreadable_at_once() {
    for keep_bytes in [0, 20] {
        let packages = three_shipped_packages();
        let stored = StoredPackages::shipping(&packages, &THREE_SHIPPED_REFERENCES).await;
        let file = stored.nar_file(&packages[1]);
        let mut nar = std::fs::read(&file).expect("the stored NAR is readable");
        nar.truncate(keep_bytes);
        if keep_bytes == 0 {
            nar = b"no zstd frame".to_vec();
        }
        std::fs::write(&file, nar).expect("the NAR is replaced");

        stored.fill().await;

        assert_eq!(
            stored.read_states(stored.source).await,
            ["app-1.0 true", "second-1.0 false", "third-1.0 true"],
            "{keep_bytes}"
        );
        stored.db.finish().await;
    }
}

#[tokio::test]
async fn a_storage_error_that_stays_leaves_the_package_unreadable_after_the_retry_time() {
    let packages = app_with_curl_and_zlib(false);
    let mut stored = StoredPackages::of(&packages).await;
    let file = stored.nar_file(&packages[1]);
    let nar = std::fs::read(&file).expect("the stored NAR is readable");
    stored.cause_storage_error(&packages[1]);

    let mut attempts = 0;
    while stored.read_states(stored.source).await.is_empty() {
        assert!(attempts < 200, "the evaluation reads the file forever");
        stored.fill().await;
        stored.move_stored_timestamps_back_one_minute().await;
        attempts += 1;
    }

    assert!(attempts > 1);
    assert_eq!(stored.read_states(stored.source).await, ["app-1.0 false"]);
    assert_eq!(
        stored.rows(&packages[0]).await,
        rows_of_app_with_curl_and_zlib()
            .into_iter()
            .filter(|(package, ..)| !package.starts_with("zlib"))
            .collect::<Vec<_>>()
    );

    stored.sbom = StoredPackages::evaluation_of(&stored.db, stored.source).await;
    stored.fill().await;
    std::fs::remove_dir(&file).expect("the directory is removed");
    std::fs::write(&file, nar).expect("the NAR is stored again");
    stored.fill().await;
    assert_eq!(stored.read_states(stored.source).await, ["app-1.0 true"]);
    stored.db.finish().await;
}

#[tokio::test]
async fn overlapping_evaluations_of_a_broken_drv_all_end_after_the_full_retry_time() {
    for evaluation_count in [2, 8] {
        let packages = three_shipped_packages();
        let stored = StoredPackages::shipping(&packages, &THREE_SHIPPED_REFERENCES).await;
        stored.cause_storage_error(&packages[1]);

        let mut started = 1;
        let mut active = vec![stored.sbom];
        let mut minutes = 0;
        while !active.is_empty() {
            assert!(
                minutes < 200,
                "{evaluation_count} evaluations read the file forever"
            );
            stored.fill_many_at_once(&active).await;
            let mut unfinished = Vec::new();
            for evaluation in active {
                if stored.has_unread_package(evaluation).await {
                    unfinished.push(evaluation);
                }
            }
            active = unfinished;
            if started < evaluation_count {
                active.push(StoredPackages::evaluation_of(&stored.db, stored.source).await);
                started += 1;
            }
            stored.move_stored_timestamps_back_one_minute().await;
            minutes += 1;
        }

        assert!(minutes > 10, "{evaluation_count} evaluations: {minutes}");
        assert_eq!(
            stored.read_states(stored.source).await,
            ["app-1.0 true", "second-1.0 false", "third-1.0 true"],
            "{evaluation_count}"
        );
        stored.db.finish().await;
    }
}

#[tokio::test]
async fn a_new_evaluation_does_not_reopen_an_unreadable_package_for_an_older_one() {
    let packages = three_shipped_packages();
    let stored = StoredPackages::shipping(&packages, &THREE_SHIPPED_REFERENCES).await;
    stored.cause_storage_error(&packages[1]);
    let mut minutes = 0;
    while stored.has_unread_package(stored.sbom).await {
        assert!(minutes < 200, "the evaluation reads the file forever");
        stored.fill().await;
        stored.move_stored_timestamps_back_one_minute().await;
        minutes += 1;
    }

    let newer = StoredPackages::evaluation_of(&stored.db, stored.source).await;
    stored.fill_many_at_once(&[newer]).await;

    assert!(stored.has_unread_package(newer).await);
    assert!(!stored.has_unread_package(stored.sbom).await);
    stored.db.finish().await;
}

#[tokio::test]
async fn storage_errors_with_a_long_gap_between_them_give_no_final_state() {
    let packages = three_shipped_packages();
    let stored = StoredPackages::shipping(&packages, &THREE_SHIPPED_REFERENCES).await;
    stored.cause_storage_error(&packages[1]);

    stored.fill().await;
    for _ in 0..=DERIVATION_READ_RETRY_TIME_LIMIT.num_minutes() {
        stored.move_stored_timestamps_back_one_minute().await;
    }
    stored.fill().await;

    assert!(stored.has_unread_package(stored.sbom).await);
    assert_eq!(
        stored.read_states(stored.source).await,
        ["app-1.0 true", "third-1.0 true"]
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn each_pass_reads_a_package_after_the_time_limit() {
    let packages = three_shipped_packages();
    let stored = StoredPackages::shipping(&packages, &THREE_SHIPPED_REFERENCES).await;

    for read in 1..=3 {
        stored.fill_with_time_limit_of_zero().await;
        assert_eq!(stored.read_states(stored.source).await.len(), read);
    }
    stored.db.finish().await;
}

#[tokio::test]
async fn a_storage_outage_counts_for_the_packages_after_the_time_limit_too() {
    let packages = three_shipped_packages();
    let stored = StoredPackages::shipping(&packages, &THREE_SHIPPED_REFERENCES).await;
    for package in &packages {
        stored.cause_storage_error(package);
    }

    let mut attempts = 0;
    while stored.read_states(stored.source).await.is_empty() {
        assert!(attempts < 200, "the evaluation reads the files forever");
        stored.fill_with_time_limit_of_zero().await;
        stored.move_stored_timestamps_back_one_minute().await;
        attempts += 1;
    }

    assert_eq!(
        stored.read_states(stored.source).await,
        ["app-1.0 false", "second-1.0 false", "third-1.0 false"]
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn a_package_reads_no_more_files_after_a_storage_error_and_the_time_limit() {
    let packages = app_with_curl_and_zlib(false);
    let stored = StoredPackages::of(&packages).await;
    stored.cause_storage_error(&packages[1]);

    for _ in 0..=DERIVATION_READ_RETRY_TIME_LIMIT.num_minutes() {
        stored.fill_with_time_limit_of_zero().await;
        stored.move_stored_timestamps_back_one_minute().await;
    }

    assert_eq!(stored.read_states(stored.source).await, ["app-1.0 false"]);
    assert_eq!(
        stored.rows(&packages[0]).await,
        [library("curl-8.0-dev"), source("source", "src")]
    );
    stored.db.finish().await;
}

#[tokio::test]
async fn a_missing_drv_gets_readable_false_for_this_project_only() {
    let packages =
        [package("app-1.0", &[("out", APP)]).attribute("src", &[store_path(SOURCE, "source")])];
    let other = EvaluationId::now_v7();
    let drv = packages[0].drv(
        &StorePathMapper::for_project(Arc::new(IdentityMapping), ProjectId::nil())
            .await
            .expect("the identity mapping resolves"),
    );
    let mut stored =
        StoredPackages::on_instance(&packages, &[], Arc::new(IdentityMapping), |shape| {
            shape
                .evaluation(other)
                .evaluation_status(EvaluationStatus::Completed)
                .derivation(&drv)
                .job()
                .entry_point("app")
        })
        .await;

    let trusting = stored.sbom;
    stored.sbom = StoredPackages::evaluation_of(&stored.db, other).await;
    stored.fill().await;
    assert_eq!(stored.read_states(other).await, ["app-1.0 false"]);
    assert_eq!(stored.rows(&packages[0]).await, []);

    stored.sbom = trusting;
    stored.fill().await;
    assert_eq!(stored.read_states(stored.source).await, ["app-1.0 true"]);
    assert_eq!(stored.read_states(other).await, ["app-1.0 false"]);
    assert_eq!(stored.rows(&packages[0]).await, [source("source", "src")]);
    stored.db.finish().await;
}

async fn roles_of_image(list: &str, through: Option<&str>) -> Vec<(String, StorePathRole)> {
    let packages = [
        package("image.iso", &[("out", APP)]),
        package("listed-1.0", &[("out", LISTED)])
            .attribute("src", &[store_path(SOURCE, "listed-source")]),
    ];
    let mapper = StorePathMapper::for_project(Arc::new(IdentityMapping), ProjectId::nil())
        .await
        .expect("the identity mapping resolves");
    let image = packages[0].drv(&mapper);
    let list_drv = format!("{}-{list}.drv", hash(LIST));
    let squashfs = format!("{}-squashfs.img.drv", hash(SQUASHFS));
    let between = format!("{}-between.drv", hash(SECOND));
    let stored = StoredPackages::on_instance(&packages, &[], Arc::new(IdentityMapping), |shape| {
        let shape = shape
            .derivation(&list_drv)
            .output(&hash(LIST))
            .cached_output(&list_drv)
            .references(&[(&hash(LISTED), "listed-1.0")]);
        match through {
            None => shape.derivation(&image).depends_on(&list_drv),
            Some("squashfs.img") => shape
                .derivation(&squashfs)
                .depends_on(&list_drv)
                .derivation(&image)
                .depends_on(&squashfs),
            Some(_) => shape
                .derivation(&between)
                .depends_on(&list_drv)
                .derivation(&squashfs)
                .depends_on(&between)
                .derivation(&image)
                .depends_on(&squashfs),
        }
    })
    .await;
    stored
        .db
        .execute(&format!(
            "INSERT INTO nar_file_kind (cached_path, file_path, size, executable, archive, structured, static_library, static_binary, compiled_program, windows_program, python_packaged) \
             SELECT id, $$image.iso$$, 1, false, true, false, false, false, false, false, false FROM cached_path WHERE hash = $${}$$",
            hash(APP)
        ))
        .await;
    stored.fill().await;
    let roles = stored.roles().await;
    stored.db.finish().await;
    roles
}

#[tokio::test]
async fn an_image_without_references_ships_what_its_closure_info_lists() {
    for (list, through) in [
        ("closure-info", None),
        ("closure-info", Some("squashfs.img")),
        ("runtime-deps", None),
        ("stream-hello", None),
    ] {
        assert_eq!(
            roles_of_image(list, through).await,
            [
                ("image.iso".to_owned(), StorePathRole::Shipped),
                ("listed-1.0".to_owned(), StorePathRole::Shipped),
                ("listed-source".to_owned(), StorePathRole::Source),
                (list.to_owned(), StorePathRole::ImagePackageList),
            ]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>(),
            "{list} {through:?}"
        );
    }
}

#[tokio::test]
async fn a_closure_info_three_levels_deep_is_not_used() {
    assert_eq!(
        roles_of_image("closure-info", Some("between")).await,
        [("image.iso".to_owned(), StorePathRole::Shipped)]
    );
}

#[tokio::test]
async fn a_second_evaluation_of_an_unchanged_build_has_the_same_sources_and_reads_nothing_again() {
    let packages = three_shipped_packages();
    let mut stored = StoredPackages::shipping(&packages, &THREE_SHIPPED_REFERENCES).await;
    stored.fill().await;
    let first = stored.roles().await;
    for package in &packages {
        std::fs::remove_file(stored.nar_file(package)).expect("the stored NAR exists");
    }

    stored.sbom = StoredPackages::evaluation_of(&stored.db, stored.source).await;
    stored.fill().await;

    assert_eq!(first.len(), 6);
    assert_eq!(stored.roles().await, first);
    assert_eq!(
        stored.read_states(stored.source).await,
        ["app-1.0 true", "second-1.0 true", "third-1.0 true"]
    );
    stored.db.finish().await;
}
