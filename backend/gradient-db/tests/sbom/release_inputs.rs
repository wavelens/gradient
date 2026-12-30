/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use gradient_api_types::HashAlgorithm;
use gradient_db::evaluations::build_output_hash_pipeline::insert_reported_hashes;
use gradient_db::evaluations::compute_pipeline::store_compute_result;
use gradient_db::evaluations::derivation_meta::store_derivation_meta;
use gradient_db::evaluations::sbom_store_paths::StorePathRole;
use gradient_db::sbom::{SbomPurpose, load_release_inputs, write_merged_sbom};
use gradient_db::scheduling::assignment_record::SbomJobKeyParts;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::store_path_mapping::{
    EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping,
};
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::{Shape, shape};
use gradient_sbom::{
    AnswerField, BillOfMaterials, DerivationFacts, DocumentFields, MergeSbomInput,
    OpenQuestionKind, PackageOrFile, SERVER_VERSION, SourceEcosystemSets, UNREAD_LOCK_FILE_REASON,
    ValueSource, merge_sbom_inputs, write_cyclonedx_json, write_spdx_3_json_ld,
};
use gradient_types::*;
use gradient_wire::types::{
    DerivationMetaReport, FileHash, HashValue, LockOrLicenseFile, OutputFile, OutputFileReport,
    OutputPathHashes, StepResult, StorePathReadResult,
};
use sea_orm::prelude::Uuid;
use sea_orm::{ConnectionTrait, DatabaseTransaction, TransactionTrait};
use serde_json::{Value, json};

use super::{files_of, start_with_read_derivations, text};

pub(super) const GATEWAY: &str = "q1q1q1q1q1q1q1q1q1q1q1q1q1q1q1q1-gateway-1.2.0.drv";
pub(super) const GLIBC: &str = "q2q2q2q2q2q2q2q2q2q2q2q2q2q2q2q2-glibc-2.40.drv";
const DOCS: &str = "q3q3q3q3q3q3q3q3q3q3q3q3q3q3q3q3-docs-3.0.drv";
pub(super) const COMPILER: &str = "q4q4q4q4q4q4q4q4q4q4q4q4q4q4q4q4-gcc-15.2.0.drv";
pub(super) const GATEWAY_OUT: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
pub(super) const GLIBC_OUT: &str = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";
const DOCS_OUT: &str = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";
pub(super) const COMPILER_OUT: &str = "f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1";
pub(super) const SOURCE: &str = "h1h1h1h1h1h1h1h1h1h1h1h1h1h1h1h1";
pub(super) const VENDOR: &str = "i1i1i1i1i1i1i1i1i1i1i1i1i1i1i1i1";
pub(super) const LEFT_PAD_LOCK: &str = r#"{"lockfileVersion": 3, "packages": {
    "node_modules/left-pad": {"version": "1.3.0", "license": "WTFPL"}
}}"#;
const RING_LOCK: &str = "[[package]]\nname = \"ring\"\nversion = \"0.17.8\"\n\
     source = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
const GATEWAY_ATTR: &str = "packages.x86_64-linux.gateway";

pub(super) struct ReleaseFixture {
    pub(super) db: TestDatabase,
    pub(super) evaluation: EvaluationId,
    pub(super) sbom: EvaluationId,
    pub(super) release: MProductRelease,
}

fn read_result(
    has_regular_files: bool,
    ecosystems: Option<&[&str]>,
) -> Option<StorePathReadResult> {
    let ecosystems: Option<Vec<String>> =
        ecosystems.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
    Some(StorePathReadResult {
        has_regular_files,
        may_contain_windows_program: false,
        has_unopened_package_files: false,
        ecosystems: ecosystems.clone(),
        extra_source_ecosystems: ecosystems,
    })
}

impl ReleaseFixture {
    pub(super) async fn new(extend: impl FnOnce(Shape) -> Shape) -> Self {
        let evaluation = EvaluationId::now_v7();
        let source = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Completed)
            .repository("https://example.org/gateway.git")
            .commit_hash(&[0xab; 20])
            .derivation(GATEWAY)
            .pname("gateway")
            .output(GATEWAY_OUT)
            .job()
            .entry_point(GATEWAY_ATTR)
            .cached_output(GATEWAY)
            .references(&[(GLIBC_OUT, "glibc-2.40")])
            .derivation(GLIBC)
            .pname("glibc")
            .output(GLIBC_OUT)
            .job()
            .cached_output(GLIBC)
            .references(&[]);
        let db = extend(source).into_database().await;
        let sbom = start_with_read_derivations(&db, evaluation).await;
        let release = db
            .insert_release_for_evaluation(evaluation, Some("1.2"))
            .await;
        let release = db
            .find::<gradient_entity::product_release::Entity>(release)
            .await
            .expect("the release exists");
        Self {
            db,
            evaluation,
            sbom,
            release,
        }
    }

    pub(super) async fn with_source() -> Self {
        let f = Self::new(|shape| shape.cached_path(SOURCE, "source")).await;
        f.read_path(GATEWAY, SOURCE, "source", "src").await;
        f
    }

    pub(super) async fn try_load(&self, purpose: SbomPurpose<'_>) -> Option<MergeSbomInput> {
        let mapping: Arc<dyn StorePathMapping> = Arc::new(IdentityMapping);
        load_release_inputs(&self.db.connection(), &mapping, purpose)
            .await
            .expect("the facts are readable")
    }

    pub(super) async fn load(&self) -> MergeSbomInput {
        self.load_with(&self.db.connection()).await
    }

    pub(super) async fn load_with<C>(&self, db: &C) -> MergeSbomInput
    where
        C: ConnectionTrait
            + TransactionTrait<Transaction = DatabaseTransaction>
            + gradient_db::HasOpenTransaction,
    {
        let mapping: Arc<dyn StorePathMapping> = Arc::new(IdentityMapping);
        load_release_inputs(db, &mapping, SbomPurpose::Release(&self.release))
            .await
            .expect("the facts are readable")
            .expect("the evaluation exists")
    }

    pub(super) async fn store(&self, derivation: &str, report: OutputFileReport) {
        let job = SbomJobKeyParts {
            evaluation: self.sbom,
            derivation: self.db.id_of(derivation).await,
            store_hash: report.store_path["/nix/store/".len()..][..32].to_owned(),
        };
        let result = StepResult::OutputFiles(vec![report]);
        store_compute_result(&self.db.connection(), &job, result)
            .await
            .expect("the report is stored");
    }

    pub(super) async fn store_texts(
        &self,
        derivation: &str,
        path: &str,
        texts: Vec<LockOrLicenseFile>,
    ) {
        let report = OutputFileReport {
            texts,
            ..files_of(&format!("/nix/store/{path}"))
        };
        self.store(derivation, report).await;
    }

    pub(super) async fn store_empty_outputs(&self) {
        for (derivation, path) in [
            (GATEWAY, format!("{GATEWAY_OUT}-gateway-1.2.0")),
            (GLIBC, format!("{GLIBC_OUT}-glibc-2.40")),
        ] {
            self.store_texts(derivation, &path, Vec::new()).await;
        }
    }

    pub(super) async fn read_path(
        &self,
        derivation: &str,
        hash: &str,
        package: &str,
        attribute: &str,
    ) {
        let role = StorePathRole::Source;
        self.read_path_as(role, derivation, hash, package, attribute)
            .await;
    }

    pub(super) async fn read_path_as(
        &self,
        role: StorePathRole,
        derivation: &str,
        hash: &str,
        package: &str,
        attribute: &str,
    ) {
        self.db
            .execute(&format!(
                "INSERT INTO package_read_paths (project, derivation, hash, package, role, source_attribute) \
                 VALUES ('{}', '{}', '{hash}', '{package}', {}, nullif('{attribute}', ''))",
                self.db.project_of(self.evaluation).await,
                self.db.id_of(derivation).await,
                i16::from(role),
            ))
            .await;
    }

    pub(super) async fn reader(&self, pattern: &str, pname: Option<&str>, settings: &Value) {
        self.db
            .execute(&format!(
                "INSERT INTO lock_file_parser \
                   (id, project, name, file_pattern, pname, text_settings, revision, managed) \
                 VALUES (gen_random_uuid(), '{}', gen_random_uuid()::text, '{pattern}', {}, '{settings}', 1, false)",
                self.db.project_of(self.evaluation).await,
                pname.map_or("NULL".to_owned(), |pname| format!("'{pname}'")),
            ))
            .await;
    }
}

pub(super) fn columns(columns: &[&str]) -> Value {
    json!({ "separator": "whitespace", "columns": columns, "ecosystem": "cargo" })
}

fn lock_package_names(input: &MergeSbomInput, path: &str) -> Vec<String> {
    let read = input
        .lock_packages
        .iter()
        .find(|(file, _)| file.path == path);
    let Some((_, Ok(read))) = read else {
        panic!("{path} was not read: {:?}", input.lock_packages);
    };
    let names = read.packages.iter();
    names
        .map(|package| format!("{} {}", package.name, package.version))
        .collect()
}

pub(super) fn facts<'i>(input: &'i MergeSbomInput, hash: &str) -> &'i DerivationFacts {
    let mut derivations = input.derivations.iter();
    derivations
        .find(|facts| facts.store_path.contains(hash))
        .expect("the store path has facts")
}

pub(super) fn program(path: &str) -> OutputFile {
    OutputFile {
        path: path.to_owned(),
        size: 10,
        executable: true,
        compiled_program: true,
        ..OutputFile::default()
    }
}

fn package<'b>(bom: &'b BillOfMaterials, name: &str) -> &'b PackageOrFile {
    let found = bom
        .packages
        .iter()
        .find(|package| package.name.value == name);
    found.unwrap_or_else(|| panic!("{name} is no package"))
}

fn names(bom: &BillOfMaterials) -> BTreeSet<&str> {
    bom.packages
        .iter()
        .map(|package| package.name.value.as_str())
        .collect()
}

fn document() -> DocumentFields {
    DocumentFields {
        serial: Uuid::nil(),
        document_version: 1,
        created: chrono::DateTime::UNIX_EPOCH,
        draft: false,
        reason_for_missing: None,
        exchange_reason: None,
        server_version: SERVER_VERSION.into(),
    }
}

async fn write_cyclonedx(input: MergeSbomInput) -> Value {
    let bytes = write_merged_sbom(input, |bom| write_cyclonedx_json(bom, &document()))
        .await
        .expect("the facts are merged")
        .expect("the document is written");
    serde_json::from_slice(&bytes).expect("the document is JSON")
}

fn property<'d>(document: &'d Value, name: &str) -> Option<&'d str> {
    let lists = [&document["properties"], &document["metadata"]["properties"]];
    let mut properties = lists.into_iter().filter_map(Value::as_array).flatten();
    properties.find(|property| property["name"] == name)?["value"].as_str()
}

fn reports_of_worker(name: &str) -> Vec<OutputFileReport> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../gradient-sbom/fixtures/worker_reports")
        .join(format!("{name}.json"));
    let json = std::fs::read(file).expect("the reports exist");
    let reports: Vec<Value> = serde_json::from_slice(&json).expect("the reports are JSON");
    let string = |value: &Value| value.as_str().map(str::to_owned);
    let strings = |value: &Value| -> Vec<String> {
        let values = value.as_array().into_iter().flatten();
        values.filter_map(string).collect()
    };
    reports
        .iter()
        .map(|report| OutputFileReport {
            files: report["files"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|file| OutputFile {
                    path: string(&file["path"]).unwrap_or_default(),
                    size: file["size"].as_u64().unwrap_or_default(),
                    executable: file["executable"] == true,
                    archive: file["archive"] == true,
                    structured: file["structured"] == true,
                    static_library: file["static_library"] == true,
                    static_binary: file["static_binary"] == true,
                    compiled_program: file["compiled_program"] == true,
                    windows_program: file["windows_program"] == true,
                    python_packaged: file["python_packaged"] == true,
                    compiler: string(&file["compiler"]),
                    interpreter: string(&file["interpreter"]),
                })
                .collect(),
            texts: report["texts"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|file| {
                    text(
                        file["path"].as_str().unwrap_or_default(),
                        &strings(&file["lines"]).join("\n"),
                    )
                })
                .collect(),
            skipped: strings(&report["skipped"]),
            linked_store_paths: strings(&report["linked_store_paths"]),
            ..files_of(report["store_path"].as_str().unwrap_or_default())
        })
        .collect()
}

#[tokio::test]
async fn a_release_contains_only_the_closure_of_its_packages() {
    let f = ReleaseFixture::new(|shape| {
        shape
            .derivation(DOCS)
            .pname("docs")
            .output(DOCS_OUT)
            .job()
            .entry_point("packages.x86_64-linux.docs")
            .cached_output(DOCS)
    })
    .await;
    f.store_empty_outputs().await;

    let input = f.load().await;
    assert_eq!(
        input.root_paths,
        [format!("/nix/store/{GATEWAY_OUT}-gateway-1.2.0")]
    );
    assert_eq!(input.unavailable_paths, BTreeSet::new());
    let release = input.release.as_ref().expect("the release is named");
    assert_eq!(release.version.as_deref(), Some("1.2"));
    assert_eq!(release.commit, Some("ab".repeat(20)));
    assert_eq!(
        release.repository.as_deref(),
        Some("https://example.org/gateway.git")
    );
    let bom = merge_sbom_inputs(&input);
    assert_eq!(names(&bom), BTreeSet::from(["gateway", "glibc"]));
    let gateway = package(&bom, "gateway");
    assert_eq!(gateway.version.as_ref().map(|v| &*v.value), Some("1.2.0"));
    assert_eq!(gateway.depends_on, [package(&bom, "glibc").id.clone()]);
    assert!(bom.closure_known, "{:?}", bom.closure_reasons);
    f.db.finish().await;
}

#[tokio::test]
async fn a_release_package_without_entry_point_leaves_the_closure_unknown() {
    let mut f = ReleaseFixture::new(|shape| shape).await;
    f.store_empty_outputs().await;
    assert!(merge_sbom_inputs(&f.load().await).closure_known);

    f.release.packages.push("packages.x86_64-linux.gone".into());
    assert!(!merge_sbom_inputs(&f.load().await).closure_known);
    f.db.finish().await;
}

#[tokio::test]
async fn a_path_that_was_not_read_is_unavailable() {
    let f = ReleaseFixture::with_source().await;
    let paths: BTreeSet<String> = [
        format!("/nix/store/{GATEWAY_OUT}-gateway-1.2.0"),
        format!("/nix/store/{GLIBC_OUT}-glibc-2.40"),
        format!("/nix/store/{SOURCE}-source"),
    ]
    .into();
    assert_eq!(f.load().await.unavailable_paths, paths);

    f.store_empty_outputs().await;
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), Vec::new())
        .await;
    assert_eq!(f.load().await.unavailable_paths, BTreeSet::new());

    f.db.execute(&format!(
        "INSERT INTO project_file_pattern (project, file_pattern, executable, archive, managed) \
         VALUES ('{}', '*.fw', true, false, false)",
        f.db.project_of(f.evaluation).await
    ))
    .await;
    assert_eq!(f.load().await.unavailable_paths.len(), 2);
    f.db.finish().await;
}

#[tokio::test]
async fn a_package_built_from_the_flake_source_has_its_programs_and_symlinks() {
    let f = ReleaseFixture::new(|shape| {
        shape
            .evaluation_option(|evaluation| {
                evaluation.flake_source = Some(format!("/nix/store/{SOURCE}-source"));
            })
            .cached_path(SOURCE, "source")
            .references(&[(VENDOR, "vendor-1.0")])
            .cached_path(VENDOR, "vendor-1.0")
    })
    .await;
    f.read_path(GLIBC, SOURCE, "source", "src").await;
    let source = OutputFileReport {
        files: vec![program("tools/helper")],
        linked_store_paths: vec![format!("/nix/store/{VENDOR}-vendor-1.0")],
        ..files_of(&format!("/nix/store/{SOURCE}-source"))
    };
    f.store(GLIBC, source).await;

    let environment = OutputFileReport {
        linked_store_paths: vec![format!("/nix/store/{VENDOR}-vendor-1.0")],
        ..files_of(&format!("/nix/store/{GATEWAY_OUT}-gateway-1.2.0"))
    };
    let npm = Some(BTreeSet::from(["npm".to_owned()]));
    for (read_result, is_only_a_link, ecosystems) in [
        (None, false, None),
        (read_result(true, Some(&["npm"])), false, npm),
        (read_result(true, None), false, None),
        (read_result(false, Some(&[])), true, Some(BTreeSet::new())),
    ] {
        let environment = OutputFileReport {
            read_result,
            ..environment.clone()
        };
        f.store(GATEWAY, environment).await;
        let input = f.load().await;
        let gateway = facts(&input, GATEWAY_OUT);
        assert_eq!(gateway.only_linked_package.is_some(), is_only_a_link);
        assert_eq!(gateway.output_ecosystems, ecosystems);
    }

    let input = f.load().await;
    let glibc = facts(&input, GLIBC_OUT);
    assert!(!glibc.has_links_to_other_packages);
    assert!(facts(&input, GATEWAY_OUT).has_links_to_other_packages);
    assert_eq!(
        glibc.source_attributes.keys().collect::<Vec<_>>(),
        ["src", "src/vendor"]
    );
    assert!(!glibc.source_executables.is_empty());
    let vendor = format!("/nix/store/{VENDOR}-vendor-1.0");
    assert!(input.unavailable_paths.contains(&vendor));
    assert_eq!(glibc.only_linked_package, None);
    let gateway = facts(&input, GATEWAY_OUT);
    assert_eq!(gateway.only_linked_package.as_ref(), Some(&vendor));
    f.db.finish().await;
}

#[tokio::test]
async fn an_executable_file_without_compiled_code_is_interpreted() {
    let f = ReleaseFixture::new(|shape| shape).await;
    f.store_empty_outputs().await;
    let script = OutputFile {
        compiled_program: false,
        ..program("bin/script")
    };
    let glibc = OutputFileReport {
        files: vec![program("bin/ldconfig"), script],
        ..files_of(&format!("/nix/store/{GLIBC_OUT}-glibc-2.40"))
    };
    f.store(GLIBC, glibc).await;

    let input = f.load().await;
    let files = facts(&input, GLIBC_OUT).files.iter();
    let interpreted: Vec<_> = files
        .map(|file| (file.path.as_str(), file.interpreted))
        .collect();
    assert_eq!(interpreted, [("bin/ldconfig", false), ("bin/script", true)]);
    f.db.finish().await;
}

#[tokio::test]
async fn lock_files_of_docs_tests_and_workflows_share_one_question() {
    let f = ReleaseFixture::with_source().await;
    f.store_empty_outputs().await;
    let paths = [
        ".github/workflows/package-lock.json",
        "docs/yarn.lock",
        "tests/custom.lock",
    ];
    let mut texts: Vec<_> = paths.iter().map(|path| text(path, path)).collect();
    texts.push(text("web/package-lock.json", LEFT_PAD_LOCK));
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), texts)
        .await;

    let bom = merge_sbom_inputs(&f.load().await);
    let remaining = OpenQuestionKind::RemainingSourceFolderFiles {
        lock_files: 3,
        programs: 0,
        lock_file_paths: paths.iter().map(|path| format!("src/{path}")).collect(),
        program_paths: vec![],
    };
    let questions = bom.questions.iter();
    let kinds: Vec<_> = questions
        .filter(|open| open.field == AnswerField::Contents)
        .map(|open| open.kind.clone())
        .collect();
    let subfolder = OpenQuestionKind::SubfolderLockFileListsProgram;
    assert_eq!(kinds, [subfolder, remaining]);
    f.db.finish().await;
}

#[tokio::test]
async fn files_in_subfolders_of_the_source_become_questions() {
    let f = ReleaseFixture::with_source().await;
    f.store_empty_outputs().await;
    let source = OutputFileReport {
        files: vec![program("tools/helper")],
        texts: vec![
            text("frontend/package-lock.json", LEFT_PAD_LOCK),
            text("frontend/custom.lock", "alpha 1.0.0\n"),
        ],
        skipped: vec!["app/yarn.lock".into()],
        ..files_of(&format!("/nix/store/{SOURCE}-source"))
    };
    f.store(GATEWAY, source).await;

    let bom = merge_sbom_inputs(&f.load().await);
    let asked: BTreeSet<_> = bom
        .questions
        .iter()
        .filter(|open| open.field == AnswerField::Contents)
        .filter_map(|open| Some((open.file.as_deref()?, open.kind.clone())))
        .collect();
    let failed = OpenQuestionKind::FailedLockFile {
        error: UNREAD_LOCK_FILE_REASON.into(),
    };
    assert_eq!(
        asked,
        BTreeSet::from([
            ("src/app/yarn.lock", failed),
            (
                "src/frontend/custom.lock",
                OpenQuestionKind::UnknownLockFile
            ),
            (
                "src/frontend/package-lock.json",
                OpenQuestionKind::SubfolderLockFileListsProgram
            ),
            (
                "src/tools/helper",
                OpenQuestionKind::ProgramWithoutPackageList
            ),
        ])
    );
    assert!(!bom.closure_known);

    f.reader("custom.lock", None, &columns(&["name", "version"]))
        .await;
    let bom = merge_sbom_inputs(&f.load().await);
    assert!(names(&bom).contains("alpha"));
    f.db.finish().await;
}

#[tokio::test]
async fn a_read_list_at_the_source_root_covers_its_language_and_test_folders() {
    let f = ReleaseFixture::with_source().await;
    f.store_empty_outputs().await;
    let texts = vec![
        text("package-lock.json", LEFT_PAD_LOCK),
        text("app/yarn.lock", ""),
        text("tests/Cargo.lock", ""),
        text("tests/custom.lock", "alpha 1.0.0\n"),
        text("frontend/custom.lock", "beta 1.0.0\n"),
        text("tool/Cargo.lock", RING_LOCK),
    ];
    let path = format!("{SOURCE}-source");
    f.store_texts(GATEWAY, &path, texts).await;

    let bom = merge_sbom_inputs(&f.load().await);
    let questions = bom.questions.iter();
    let asked: Vec<_> = questions.filter_map(|open| open.file.as_deref()).collect();
    assert_eq!(asked, ["src/frontend/custom.lock", "src/tool/Cargo.lock"]);
    assert!(!bom.closure_known);

    f.reader("custom.lock", None, &columns(&["name", "version"]))
        .await;
    f.reader("Cargo.lock", None, &columns(&["name", "version"]))
        .await;
    let input = f.load().await;
    let paths: Vec<&str> = input
        .lock_packages
        .iter()
        .map(|(file, _)| &*file.path)
        .collect();
    assert_eq!(
        paths,
        [
            "src/package-lock.json",
            "src/frontend/custom.lock",
            "src/tool/Cargo.lock"
        ]
    );
    let bom = merge_sbom_inputs(&input);
    let found = names(&bom);
    assert!(found.contains("left-pad") && found.contains("beta"));
    assert!(!found.contains("alpha"));
    f.db.finish().await;
}

#[tokio::test]
async fn an_answer_chooses_a_lock_file_after_the_twentieth() {
    let f = ReleaseFixture::with_source().await;
    f.store_empty_outputs().await;
    let mut texts: Vec<_> = (0..20)
        .map(|i| text(&format!("a{i:02}/Cargo.lock"), &format!("# {i}")))
        .collect();
    texts.push(text("app/package-lock.json", LEFT_PAD_LOCK));
    let path = format!("{SOURCE}-source");
    f.store_texts(GATEWAY, &path, texts).await;

    let bom = merge_sbom_inputs(&f.load().await);
    assert!(!names(&bom).contains("left-pad"));
    let remaining = OpenQuestionKind::RemainingSourceFolderFiles {
        lock_files: 1,
        programs: 0,
        lock_file_paths: vec!["src/app/package-lock.json".into()],
        program_paths: vec![],
    };
    let mut questions = bom.questions.iter();
    let summed_up = questions
        .find(|open| open.kind == remaining)
        .expect("the last file is asked");

    let question = "use-lock-file:src/app/package-lock.json";
    let value = json!("use_lock_file");
    let field = AnswerField::Contents;
    let text = bom
        .answer_expected_text(&summed_up.package, field, Some(question), &value)
        .expect("the file can be chosen");
    assert_eq!(text, None, "the answer counts for every version");
    f.db.execute(&format!(
        "INSERT INTO package_field_override \
           (id, answer_group_id, project, release, answer_key, field, question, value, created_at) \
         VALUES (gen_random_uuid(), gen_random_uuid(), '{}', '{}', 'nix:gateway', 8, '{question}', \
                 '{value}', now())",
        f.db.project_of(f.evaluation).await,
        f.release.id,
    ))
    .await;
    let bom = merge_sbom_inputs(&f.load().await);
    assert!(names(&bom).contains("left-pad"));
    let mut kinds = bom.questions.iter().map(|open| &open.kind);
    assert!(!kinds.any(|kind| matches!(kind, OpenQuestionKind::RemainingSourceFolderFiles { .. })));
    f.db.finish().await;
}

#[tokio::test]
async fn an_answered_path_of_one_package_is_no_answer_for_another_package() {
    let f = ReleaseFixture::new(|shape| {
        let shape = shape.cached_path(SOURCE, "source");
        shape.cached_path(VENDOR, "source")
    })
    .await;
    f.read_path(GATEWAY, SOURCE, "source", "src").await;
    f.read_path(GLIBC, VENDOR, "source", "src").await;
    f.store_empty_outputs().await;
    for (derivation, hash, name) in [(GATEWAY, SOURCE, "a"), (GLIBC, VENDOR, "b")] {
        let lock = LEFT_PAD_LOCK.replace("left-pad", name);
        let texts = vec![text("docs/package-lock.json", &lock)];
        f.store_texts(derivation, &format!("{hash}-source"), texts)
            .await;
    }
    f.db.execute(&format!(
        "INSERT INTO package_field_override \
           (id, answer_group_id, project, release, answer_key, field, question, value, created_at) \
         VALUES (gen_random_uuid(), gen_random_uuid(), '{}', '{}', 'nix:gateway', 8, \
                 'use-lock-file:src/docs/package-lock.json', '\"use_lock_file\"', now())",
        f.db.project_of(f.evaluation).await,
        f.release.id,
    ))
    .await;
    let bom = merge_sbom_inputs(&f.load().await);
    assert!(names(&bom).contains("a") && !names(&bom).contains("b"));
    let glibc = &package(&bom, "glibc").id;
    let mut asked = bom.questions.iter().filter(|open| open.package == *glibc);
    assert!(asked.any(|open| matches!(
        open.kind,
        OpenQuestionKind::RemainingSourceFolderFiles { lock_files: 1, .. }
    )));

    f.db.execute(
        "UPDATE package_field_override SET other_package_questions = \
           '[{\"answer_key\": \"nix:glibc\", \"question\": \"use-lock-file:src/docs/package-lock.json\", \
              \"expected_text\": null}]'",
    )
    .await;
    let bom = merge_sbom_inputs(&f.load().await);
    assert!(names(&bom).contains("a") && names(&bom).contains("b"));
    f.db.finish().await;
}

#[tokio::test]
async fn a_file_of_a_path_the_project_cannot_read_is_not_loaded() {
    let other = EvaluationId::now_v7();
    let mut f = ReleaseFixture::new(|shape| {
        shape
            .projects_isolated(true)
            .cached_path(SOURCE, "source")
            .evaluation(other)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(GATEWAY)
            .job()
            .entry_point(GATEWAY_ATTR)
    })
    .await;
    f.read_path(GATEWAY, SOURCE, "source", "src").await;
    let lock = text(
        "Cargo.lock",
        "[[package]]\nname = \"secret\"\nversion = \"1.0.0\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
    );
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), vec![lock])
        .await;
    assert_eq!(
        lock_package_names(&f.load().await, "src/Cargo.lock"),
        ["secret 1.0.0"]
    );

    f.sbom = start_with_read_derivations(&f.db, other).await;
    f.evaluation = other;
    f.read_path(GATEWAY, SOURCE, "source", "src").await;
    f.release.evaluation = Some(other);
    let input = f.load().await;
    assert_eq!(input.lock_packages, []);
    assert!(
        input
            .unavailable_paths
            .contains(&format!("/nix/store/{SOURCE}-source"))
    );

    f.db.execute(&format!(
        "INSERT INTO store_path_content_producer \
             (id, cached_path, kind, uploading_member_project_id, created_at) \
         SELECT gen_random_uuid(), id, 2, '{}', now() FROM cached_path WHERE hash = '{SOURCE}'",
        f.db.project_of(other).await
    ))
    .await;
    assert_eq!(
        lock_package_names(&f.load().await, "src/Cargo.lock"),
        ["secret 1.0.0"]
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_package_with_a_lock_file_knows_what_its_build_could_get() {
    const COMPILER_INPUT: &str = "j1j1j1j1j1j1j1j1j1j1j1j1j1j1j1j1-cmake-4.1.2.drv";
    const SOURCE_INPUT: &str = "j2j2j2j2j2j2j2j2j2j2j2j2j2j2j2j2-source.drv";
    const DOWNLOAD_INPUT: &str = "j3j3j3j3j3j3j3j3j3j3j3j3j3j3j3j3-modules.tar.gz.drv";
    let f = ReleaseFixture::new(|shape| {
        let shape = shape
            .cached_path(SOURCE, "source")
            .derivation(COMPILER_INPUT)
            .derivation(SOURCE_INPUT)
            .fixed_output()
            .output(SOURCE)
            .derivation(DOWNLOAD_INPUT)
            .fixed_output()
            .output(VENDOR)
            .derivation(GATEWAY)
            .depends_on(COMPILER_INPUT);
        shape.depends_on(SOURCE_INPUT).depends_on(DOWNLOAD_INPUT)
    })
    .await;
    f.read_path(GATEWAY, SOURCE, "source", "src").await;
    let source = OutputFileReport {
        texts: vec![text("tools/Cargo.lock", RING_LOCK)],
        ..files_of(&format!("/nix/store/{SOURCE}-source"))
    };
    f.store(GATEWAY, source.clone()).await;
    let unknown = f.load().await;
    let gateway = facts(&unknown, GATEWAY_OUT);
    assert_eq!(gateway.main_and_additional_ecosystems_by_source, None);
    assert_eq!(gateway.build_input_names, None);

    let windows_program = OutputFile {
        windows_program: true,
        ..program("bin/setup.exe")
    };
    let mut source = OutputFileReport {
        files: vec![windows_program, program("bin/setup")],
        read_result: read_result(true, Some(&["npm"])),
        ..source
    };
    if let Some(result) = &mut source.read_result {
        result.extra_source_ecosystems = Some(vec!["c".into(), "npm".into()]);
    }
    f.store(GATEWAY, source).await;
    f.db.execute("UPDATE derivation SET inputs_recorded = true")
        .await;
    let known = f.load().await;
    let gateway = facts(&known, GATEWAY_OUT);
    let ecosystems = SourceEcosystemSets {
        main_source_ecosystems: ["npm".to_owned()].into(),
        other_source_ecosystems: ["c".to_owned(), "npm".to_owned()].into(),
    };
    assert_eq!(
        gateway.main_and_additional_ecosystems_by_source,
        Some([("src".to_owned(), ecosystems)].into())
    );
    let names = ["cmake-4.1.2", "modules.tar.gz", "source"].map(str::to_owned);
    assert_eq!(gateway.build_input_names, Some(names.into()));
    let downloads = ["modules.tar.gz".to_owned()].into();
    assert_eq!(gateway.recipe_folder_entry_names, Some([].into()));
    assert_eq!(gateway.download_and_result_names, Some(downloads));
    assert_eq!(gateway.second_level_build_input_names, [].into());
    assert!(!gateway.is_fixed_output);
    let windows = ["src/bin/setup.exe".to_owned()];
    assert_eq!(gateway.windows_program_paths, windows.into());
    f.db.finish().await;
}

#[tokio::test]
async fn package_without_stated_license_lists_all_source_license_files_or_unknown_when_source_unread()
 {
    let f =
        ReleaseFixture::new(|shape| shape.cached_path(SOURCE, "source").derivation(GATEWAY)).await;
    f.read_path(GATEWAY, SOURCE, "source", "src").await;
    let listed = async || {
        let input = f.load().await;
        let files = facts(&input, GATEWAY_OUT)
            .source_tree_license_files
            .as_ref()?;
        let files = files
            .iter()
            .map(|file| (file.path.clone(), !file.sha256.is_empty()));
        Some(Vec::from_iter(files))
    };
    assert_eq!(listed().await, None, "the source was not read");

    let source = OutputFileReport {
        texts: vec![
            text("COPYING", "lesser"),
            text("tools/COPYING", "general"),
            text("tools/Cargo.lock", RING_LOCK),
        ],
        skipped: vec!["COPYING.GPL".into()],
        read_result: read_result(true, Some(&[])),
        ..files_of(&format!("/nix/store/{SOURCE}-source"))
    };
    f.store(GATEWAY, source.clone()).await;
    let all = [
        ("src/COPYING", true),
        ("src/COPYING.GPL", false),
        ("src/tools/COPYING", true),
    ];
    let all = all.map(|(path, is_read)| (path.to_owned(), is_read));
    assert_eq!(listed().await, Some(all.into()));

    let set_partly_read = async |partly_read: bool| {
        let change =
            format!("UPDATE sbom_file_pattern_read SET read_stopped_at_size_limit = {partly_read}");
        f.db.execute(&change).await;
    };
    set_partly_read(true).await;
    assert_eq!(listed().await, None, "the source was read in part");
    set_partly_read(false).await;
    assert!(listed().await.is_some());

    let mut with_unopened_package = source.clone();
    if let Some(result) = &mut with_unopened_package.read_result {
        result.has_unopened_package_files = true;
    }
    f.store(GATEWAY, with_unopened_package).await;
    assert_eq!(listed().await, None, "a package file was not opened");
    f.store(GATEWAY, source).await;
    assert!(listed().await.is_some());

    let report = DerivationMetaReport {
        drv_path: format!("/nix/store/{GATEWAY}"),
        license_json: Some(r#"{"spdxId": "MIT"}"#.to_owned()),
        ..Default::default()
    };
    store_derivation_meta(&f.db.connection(), f.sbom, &[report])
        .await
        .expect("the description is stored");
    assert_eq!(listed().await, None, "nixpkgs states the license");
    f.db.finish().await;
}

#[tokio::test]
async fn a_package_knows_which_inputs_could_bring_packages_into_its_build() {
    const SOURCE_INPUT: &str = "2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a-source.drv";
    const CMAKE: &str = "2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b-cmake-4.1.2.drv";
    const CONFIG: &str = "2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c-gateway-config.drv";
    const WEB_PART: &str = "2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d-gateway-ui-1.0.drv";
    const WEB_PACKAGES: &str = "2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f-gateway-ui-1.0-npm-deps.drv";
    const LIBRARY: &str = "2g2g2g2g2g2g2g2g2g2g2g2g2g2g2g2g-librsvg-2.61.drv";
    const LIBRARY_PACKAGES: &str = "2h2h2h2h2h2h2h2h2h2h2h2h2h2h2h2h-librsvg-2.61-vendor.drv";
    const CONFIG_TEXT: &str = "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b-gateway-config-text.drv";
    const BUILD_ENVIRONMENT: &str = "0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c-stdenv-linux-no-cc.drv";
    let f = ReleaseFixture::new(|shape| {
        let shape = shape.cached_path(SOURCE, "source").derivation(CMAKE);
        let shape = shape.derivation(SOURCE_INPUT).fixed_output().output(SOURCE);
        let shape = shape.derivation(WEB_PACKAGES).fixed_output();
        let shape = shape.derivation(LIBRARY_PACKAGES).fixed_output();
        let shape = shape.derivation(LIBRARY).depends_on(LIBRARY_PACKAGES);
        let shape = shape.derivation(BUILD_ENVIRONMENT);
        let shape = shape.derivation(CONFIG_TEXT).depends_on(BUILD_ENVIRONMENT);
        let config = shape.depends_on(CMAKE).derivation(CONFIG);
        let config = config.depends_on(SOURCE_INPUT).depends_on(CONFIG_TEXT);
        let web_part = config.depends_on(CMAKE).derivation(WEB_PART);
        let web_part = web_part.depends_on(SOURCE_INPUT).depends_on(WEB_PACKAGES);
        let web_part = web_part.input_source("2i2i2i2i2i2i2i2i2i2i2i2i2i2i2i2i-pages");
        let gateway = web_part.derivation(GATEWAY).depends_on(SOURCE_INPUT);
        let gateway = gateway
            .depends_on(CMAKE)
            .depends_on(CONFIG)
            .depends_on(WEB_PART);
        let gateway = gateway
            .depends_on(LIBRARY)
            .input_source("2j2j2j2j2j2j2j2j2j2j2j2j2j2j2j2j-node_modules");
        gateway.input_source("2k2k2k2k2k2k2k2k2k2k2k2k2k2k2k2k-default-builder.sh")
    })
    .await;
    f.read_path(GATEWAY, SOURCE, "source", "src").await;
    let source = OutputFileReport {
        texts: vec![text("tools/Cargo.lock", RING_LOCK)],
        ..files_of(&format!("/nix/store/{SOURCE}-source"))
    };
    f.store(GATEWAY, source).await;
    let set_recorded = "UPDATE derivation SET inputs_recorded = true";
    f.db.execute(&format!("{set_recorded} WHERE name = 'gateway-1.2.0'"))
        .await;
    let input = f.load().await;
    let gateway = facts(&input, GATEWAY_OUT);
    assert_eq!(gateway.recipe_folder_entry_names, None);
    assert_eq!(gateway.download_and_result_names, None);

    f.db.execute(set_recorded).await;
    let input = f.load().await;
    let gateway = facts(&input, GATEWAY_OUT);
    let names = |names: &[&str]| -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    };
    let recipe_files = names(&["default-builder.sh", "node_modules", "pages"]);
    assert_eq!(gateway.recipe_folder_entry_names, Some(recipe_files));
    let downloads = names(&["gateway-ui-1.0-npm-deps"]);
    assert_eq!(gateway.download_and_result_names, Some(downloads));
    let second_level = &gateway.second_level_build_input_names;
    assert!(second_level.contains("librsvg-2.61-vendor"));
    f.db.finish().await;
}

#[tokio::test]
async fn the_code_inside_build_inputs_is_listed_among_inputs_that_could_bring_packages() {
    const SOURCE_INPUT: &str = "2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a-source.drv";
    const BUILD_ENVIRONMENT: &str = "0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c-stdenv-linux-no-cc.drv";
    const WEB_PART: &str = "cccccccccccccccccccccccccccccccc-ui.drv";
    const WEB_TEXT: &str = "izq195p1h2k5jd48bykbcfgr5fan97fs-bundle.js.drv";
    const CONFIG: &str = "a5kk49rsyblf71q8ivf5xjmdjgsmqgpl-gateway.conf.drv";
    const NESTED: &str = "kqjx5l3q93pxil2gf13sj38n7jcxpxzz-gateway-pages.drv";
    const NESTED_WEB_TEXT: &str = "ni7sj66fs0d7553r1g9jv48ikfhchbyc-index.html.drv";
    const SOURCE_PART: &str = "v8dnxa4fp1yj0vzg1qcf1lzgj80lgn1v-gateway-part.drv";
    const PART_LOCK: &str = "z01s23bbyhffkmgrkxx7ysvy1acd7zcp-yarn.lock.drv";
    const PART_CONFIG: &str = "5zd55i3fr4iw2l39dl677qcardrz8hrz-part.conf.drv";
    const WEB_DOWNLOAD: &str = "6ppf2d2p42fncwhiq6h4rsyichs2wc0k-htmx.min.js.drv";
    const LOCK_DOWNLOAD: &str = "s8x7sc1q8m8d8ivvi7frb0v1chaziyni-package-lock.json.drv";
    const TOOL_DOWNLOAD: &str = "35l5hrafvlvnpa8s2m65fscaq2a8i8dh-tool-1.0.tar.gz.drv";
    let f = ReleaseFixture::new(|shape| {
        let mut shape = shape.cached_path(SOURCE, "source").derivation(SOURCE_INPUT);
        shape = shape.fixed_output().output(SOURCE);
        shape = shape.derivation(BUILD_ENVIRONMENT);
        for text in [WEB_TEXT, CONFIG, NESTED_WEB_TEXT, PART_LOCK, PART_CONFIG] {
            shape = shape.derivation(text).depends_on(BUILD_ENVIRONMENT);
        }
        for download in [WEB_DOWNLOAD, LOCK_DOWNLOAD, TOOL_DOWNLOAD] {
            shape = shape.derivation(download).fixed_output();
        }
        shape = shape.derivation(WEB_PART).depends_on(BUILD_ENVIRONMENT);
        for download in [WEB_DOWNLOAD, LOCK_DOWNLOAD, TOOL_DOWNLOAD] {
            shape = shape.depends_on(download);
        }
        shape = shape.input_source("sk3qm046hqqliagrn2kc5zyikrjg2fnm-prebuilt-ui");
        shape = shape.derivation(NESTED).depends_on(NESTED_WEB_TEXT);
        shape = shape.derivation(SOURCE_PART).depends_on(SOURCE_INPUT);
        shape = shape.depends_on(PART_LOCK).depends_on(PART_CONFIG);
        shape = shape.derivation(GATEWAY).depends_on(SOURCE_INPUT);
        for input in [WEB_PART, WEB_TEXT, CONFIG, NESTED, SOURCE_PART] {
            shape = shape.depends_on(input);
        }
        shape
    })
    .await;
    f.read_path(GATEWAY, SOURCE, "source", "src").await;
    let source = OutputFileReport {
        texts: vec![text("ui/package-lock.json", "{}")],
        ..files_of(&format!("/nix/store/{SOURCE}-source"))
    };
    f.store(GATEWAY, source).await;
    f.db.execute("UPDATE derivation SET inputs_recorded = true")
        .await;
    let input = f.load().await;
    let gateway = facts(&input, GATEWAY_OUT);
    let names = |names: &[&str]| -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    };
    let recipe_files = Some(names(&["prebuilt-ui"]));
    assert_eq!(gateway.recipe_folder_entry_names, recipe_files);
    let results = Some(names(&[
        "bundle.js",
        "htmx.min.js",
        "index.html",
        "package-lock.json",
        "yarn.lock",
    ]));
    assert_eq!(gateway.download_and_result_names, results);
    f.db.finish().await;
}

#[tokio::test]
async fn a_project_reader_wins_over_the_built_in_one() {
    let f = ReleaseFixture::with_source().await;
    let lock = text("Cargo.lock", "alpha 1.0.0\nbeta 2.0.0\n");
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), vec![lock])
        .await;
    let input = f.load().await;
    assert!(input.lock_packages[0].1.is_err());

    f.reader("Cargo.lock", None, &columns(&["name", "version"]))
        .await;
    assert_eq!(
        lock_package_names(&f.load().await, "src/Cargo.lock"),
        ["alpha 1.0.0", "beta 2.0.0"]
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_reader_for_one_package_wins_over_one_for_all_and_leaves_other_packages_alone() {
    let f = ReleaseFixture::new(|shape| {
        shape
            .cached_path(SOURCE, "source")
            .cached_path(VENDOR, "source")
    })
    .await;
    f.read_path(GATEWAY, SOURCE, "source", "src").await;
    f.read_path(GLIBC, VENDOR, "source", "src").await;
    for (derivation, hash) in [(GATEWAY, SOURCE), (GLIBC, VENDOR)] {
        let lock = text("custom.lock", "alpha beta 1.0.0\n");
        f.store_texts(derivation, &format!("{hash}-source"), vec![lock])
            .await;
    }
    f.reader(
        "custom.lock",
        None,
        &columns(&["name", "ignore", "version"]),
    )
    .await;
    f.reader(
        "*.lock",
        Some("gateway"),
        &columns(&["ignore", "name", "version"]),
    )
    .await;

    let input = f.load().await;
    let read = |program: &str| {
        let mut files = input.lock_packages.iter();
        let (_, read) = files
            .find(|(file, _)| {
                let path = file.program_drv_path.as_deref();
                path.is_some_and(|path| path.contains(program))
            })
            .expect("the package has a lock file");
        read.as_ref().expect("the file is read").packages[0]
            .name
            .clone()
    };
    assert_eq!(read("gateway"), "beta");
    assert_eq!(read("glibc"), "alpha");
    f.db.finish().await;
}

#[tokio::test]
async fn a_reader_for_one_package_reads_the_lock_file_of_the_repository() {
    const FLAKE: &str = "n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1";
    let f = ReleaseFixture::new(|shape| {
        shape
            .evaluation_option(|evaluation| {
                evaluation.flake_source = Some(format!("/nix/store/{FLAKE}-source"));
            })
            .cached_path(FLAKE, "source")
            .cached_path(SOURCE, "source")
            .cached_path(VENDOR, "source")
    })
    .await;
    f.read_path(GATEWAY, SOURCE, "source", "src").await;
    f.read_path(GLIBC, VENDOR, "source", "src").await;
    for (derivation, hash, texts) in [
        (GATEWAY, SOURCE, Vec::new()),
        (GLIBC, VENDOR, Vec::new()),
        (
            GATEWAY,
            FLAKE,
            vec![text("custom.lock", "alpha beta 1.0.0\n")],
        ),
    ] {
        let source = OutputFileReport {
            texts,
            short_file_hashes: vec![7; 8],
            ..files_of(&format!("/nix/store/{hash}-source"))
        };
        f.store(derivation, source).await;
    }
    f.reader(
        "*.lock",
        Some("gateway"),
        &columns(&["ignore", "name", "version"]),
    )
    .await;
    let names_by_program = |input: &MergeSbomInput| -> Vec<(bool, Option<String>)> {
        let files = input.lock_packages.iter();
        files
            .map(|(file, read)| {
                assert_eq!(file.path, "custom.lock");
                let name = read.as_ref().ok().map(|read| read.packages[0].name.clone());
                (file.program_drv_path.is_some(), name)
            })
            .collect()
    };
    assert_eq!(
        names_by_program(&f.load().await),
        [(false, None), (true, Some("beta".to_owned()))]
    );

    f.reader("*", None, &columns(&["name", "ignore", "version"]))
        .await;
    let input = f.load().await;
    assert_eq!(
        names_by_program(&input),
        [
            (false, Some("alpha".to_owned())),
            (true, Some("beta".to_owned()))
        ]
    );
    let bom = merge_sbom_inputs(&input);
    let gateway = package(&bom, "gateway");
    assert!(gateway.depends_on.contains(&package(&bom, "beta").id));
    assert!(!gateway.depends_on.contains(&package(&bom, "alpha").id));

    f.reader(
        "*.lock",
        Some("glibc"),
        &columns(&["name", "ignore", "version"]),
    )
    .await;
    let input = f.load().await;
    assert_eq!(input.lock_packages.len(), 2);
    assert!(
        input
            .lock_packages
            .iter()
            .all(|(file, _)| file.program_drv_path.is_some())
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_reader_change_shows_without_a_new_evaluation() {
    let f = ReleaseFixture::with_source().await;
    let lock = text("custom.lock", "alpha beta 1.0.0\n");
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), vec![lock])
        .await;
    let bom = merge_sbom_inputs(&f.load().await);
    let mut questions = bom.questions.iter();
    let unknown = questions.find(|question| question.kind == OpenQuestionKind::UnknownLockFile);
    assert_eq!(
        unknown.and_then(|question| question.file.as_deref()),
        Some("src/custom.lock")
    );

    f.reader(
        "custom.lock",
        None,
        &columns(&["ignore", "name", "version"]),
    )
    .await;
    assert_eq!(
        lock_package_names(&f.load().await, "src/custom.lock"),
        ["beta 1.0.0"]
    );
    f.db.execute(&format!(
        "UPDATE lock_file_parser SET text_settings = '{}', revision = revision + 1",
        columns(&["name", "ignore", "version"])
    ))
    .await;
    assert_eq!(
        lock_package_names(&f.load().await, "src/custom.lock"),
        ["alpha 1.0.0"]
    );
    f.db.finish().await;
}

#[tokio::test]
async fn a_release_whose_evaluation_is_gone_returns_none() {
    let mut f = ReleaseFixture::new(|shape| shape).await;
    f.db.execute(&format!(
        "UPDATE product_release SET evaluation = NULL WHERE id = '{}'",
        f.release.id
    ))
    .await;
    f.release =
        f.db.find::<gradient_entity::product_release::Entity>(f.release.id)
            .await
            .expect("the release stays");
    assert!(f.try_load(SbomPurpose::Release(&f.release)).await.is_none());
    f.db.finish().await;
}

#[tokio::test]
async fn a_build_without_sbom_evaluation_uses_the_facts_that_are_stored() {
    let evaluation = EvaluationId::now_v7();
    let db = shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(GATEWAY)
        .pname("gateway")
        .output(GATEWAY_OUT)
        .job()
        .entry_point(GATEWAY_ATTR)
        .cached_output(GATEWAY)
        .references(&[])
        .into_database()
        .await;
    db.execute("UPDATE entry_point SET licenses = '[{\"id\": \"GPL-3.0-or-later\"}]'::jsonb")
        .await;
    let build = db.job(evaluation, GATEWAY).await.expect("the build exists");
    let mapping: Arc<dyn StorePathMapping> = Arc::new(IdentityMapping);
    let purpose = SbomPurpose::Build {
        build: build.id,
        include_build_dependencies: false,
    };
    let input = load_release_inputs(&db.connection(), &mapping, purpose)
        .await
        .expect("the facts are readable")
        .expect("the evaluation exists");

    assert_eq!(input.derivations.len(), 1);
    assert_eq!(input.derivations[0].files, []);
    assert!(input.lock_packages.is_empty());
    let document = write_cyclonedx(input).await;
    let gateway = document["components"]
        .as_array()
        .into_iter()
        .flatten()
        .chain([&document["metadata"]["component"]])
        .find(|component| component["name"] == "gateway")
        .expect("the package is listed");
    assert_eq!(
        gateway["licenses"],
        json!([{ "expression": "GPL-3.0-or-later", "acknowledgement": "concluded" }])
    );
    assert_eq!(property(&document, "gradient:complete"), Some("false"));
    db.finish().await;
}

#[tokio::test]
async fn a_build_has_its_build_tools_only_on_request() {
    let f = ReleaseFixture::new(|shape| {
        shape
            .derivation(COMPILER)
            .pname("gcc")
            .output(COMPILER_OUT)
            .derivation(GLIBC)
            .depends_on(COMPILER)
            .derivation(GATEWAY)
            .depends_on(GLIBC)
    })
    .await;
    let build = f.db.job(f.evaluation, GATEWAY).await.expect("a build").id;
    for (include_build_dependencies, expected) in [
        (false, BTreeSet::from(["gateway", "glibc"])),
        (true, BTreeSet::from(["gateway", "gcc", "glibc"])),
    ] {
        let input = f
            .try_load(SbomPurpose::Build {
                build,
                include_build_dependencies,
            })
            .await
            .expect("the evaluation exists");
        let bom = merge_sbom_inputs(&input);
        assert_eq!(names(&bom), expected);
        for package in &bom.packages {
            let is_compiler = package.name.value == "gcc";
            assert_eq!(package.delivered, !is_compiler);
            assert_eq!(package.build_only, is_compiler);
        }
        let glibc = package(&bom, "glibc");
        let gateway = package(&bom, "gateway");
        assert_eq!(gateway.depends_on, std::slice::from_ref(&glibc.id));
        let compiler: Vec<String> = include_build_dependencies
            .then(|| package(&bom, "gcc").id.clone())
            .into_iter()
            .collect();
        assert_eq!(glibc.depends_on, compiler);
    }
    f.db.finish().await;
}

#[tokio::test]
async fn libraries_and_build_tools_have_the_facts_of_their_stored_copy() {
    let f = ReleaseFixture::new(|shape| {
        shape
            .derivation(COMPILER)
            .pname("gcc")
            .output(COMPILER_OUT)
            .cached_output(COMPILER)
            .cached_path(VENDOR, "musl-1.2")
            .references(&[(GLIBC_OUT, "glibc-2.40")])
            .derivation(GATEWAY)
            .depends_on(COMPILER)
    })
    .await;
    let library = StorePathRole::StaticallyLinkedPackage;
    for (hash, package) in [(VENDOR, "musl-1.2"), (SOURCE, "gcc-lib-1.0")] {
        f.read_path_as(library, GATEWAY, hash, package, "").await;
    }
    f.db.execute(&format!(
        "UPDATE cached_path SET created_at = '2020-01-02' WHERE hash IN ('{VENDOR}', '{COMPILER_OUT}')"
    ))
    .await;
    let build = f.db.job(f.evaluation, GATEWAY).await.expect("a build").id;
    let purpose = SbomPurpose::Build {
        build,
        include_build_dependencies: true,
    };
    let input = f.try_load(purpose).await.expect("the evaluation exists");
    for hash in [VENDOR, COMPILER_OUT] {
        let stored = facts(&input, hash).first_stored.date_naive().to_string();
        assert_eq!(stored, "2020-01-02", "{hash}");
    }
    assert_eq!(
        facts(&input, VENDOR).references,
        [format!("/nix/store/{GLIBC_OUT}-glibc-2.40")]
    );
    let unknown = format!("/nix/store/{SOURCE}-gcc-lib-1.0");
    assert!(!input.unavailable_paths.contains(&unknown));

    let static_program = OutputFileReport {
        files: vec![OutputFile {
            static_binary: true,
            python_packaged: true,
            ..program("bin/gateway")
        }],
        ..files_of(&format!("/nix/store/{GATEWAY_OUT}-gateway-1.2.0"))
    };
    f.store(GATEWAY, static_program).await;
    let input = f.load().await;
    assert!(input.unavailable_paths.contains(&unknown));
    let files = &facts(&input, GATEWAY_OUT).files;
    assert!(files.iter().any(|file| file.python_packaged));
    let known = format!("/nix/store/{VENDOR}-musl-1.2");
    assert!(!input.unavailable_paths.contains(&known));
    f.db.finish().await;
}

#[tokio::test]
async fn only_answers_that_count_for_the_release_are_loaded() {
    let f = ReleaseFixture::new(|shape| shape).await;
    let other_release =
        f.db.insert_release_for_evaluation(f.evaluation, Some("other"))
            .await;
    let project = f.db.project_of(f.evaluation).await;
    let insert = |value: &str, minute: u32, more: [&str; 3]| {
        let [release, undone_at, replaced_by] = more;
        format!(
            "INSERT INTO package_field_override \
               (id, answer_group_id, project, release, answer_key, field, value, created_at, undone_at, replaced_by) \
             VALUES (md5('{value}')::uuid, gen_random_uuid(), '{project}', {release}, 'nix:gateway', 2, '\"{value}\"', \
                     '2026-01-01 00:{minute:02}:00', {undone_at}, {replaced_by})"
        )
    };
    let own = format!("'{}'", f.release.id);
    let other = format!("'{other_release}'");
    for answer in [
        insert("undone", 1, ["NULL", "now()", "NULL"]),
        insert("undone-newer", 9, ["NULL", "now()", "NULL"]),
        insert("newer", 8, ["NULL", "NULL", "NULL"]),
        insert("replaced", 2, ["NULL", "NULL", "md5('newer')::uuid"]),
        insert(
            "counts-again",
            3,
            ["NULL", "NULL", "md5('undone-newer')::uuid"],
        ),
        insert("this-release", 4, [&own, "NULL", "NULL"]),
        insert("other-release", 5, [&other, "NULL", "NULL"]),
    ] {
        f.db.execute(&answer).await;
    }

    let input = f.load().await;
    let values: Vec<_> = input
        .overrides
        .iter()
        .filter_map(|answer| answer.value.as_str())
        .collect();
    assert_eq!(values, ["counts-again", "this-release", "newer"]);
    f.db.finish().await;
}

#[tokio::test]
async fn mapped_store_paths_show_the_original_hash() {
    let evaluation = EvaluationId::now_v7();
    let db = shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(GATEWAY)
        .pname("gateway")
        .output(EXAMPLE_STORED_HASH)
        .job()
        .entry_point(GATEWAY_ATTR)
        .cached_output(GATEWAY)
        .references(&[(EXAMPLE_STORED_HASH, "gateway-1.2.0")])
        .into_database()
        .await;
    let build = db.job(evaluation, GATEWAY).await.expect("the build exists");
    let mapping: Arc<dyn StorePathMapping> = Arc::new(RotatedHashMapping);
    let purpose = SbomPurpose::Build {
        build: build.id,
        include_build_dependencies: false,
    };
    let input = load_release_inputs(&db.connection(), &mapping, purpose)
        .await
        .expect("the facts are readable")
        .expect("the evaluation exists");

    let original = format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-gateway-1.2.0");
    assert_eq!(input.root_paths, std::slice::from_ref(&original));
    assert_eq!(
        input.derivations[0].references,
        std::slice::from_ref(&original)
    );
    assert_eq!(input.unavailable_paths, BTreeSet::from([original.clone()]));
    let document = write_cyclonedx(input).await.to_string();
    assert!(document.contains(&original));
    assert!(!document.contains(EXAMPLE_STORED_HASH));
    db.finish().await;
}

#[tokio::test]
async fn mixed_license_gets_subfolder_suggestion_and_creator() {
    let vendor = reports_of_worker("acme-cipher-0.5.2").remove(0);
    let (hash, name) = vendor.store_path["/nix/store/".len()..]
        .split_once('-')
        .map(|(hash, name)| (hash.to_owned(), name.to_owned()))
        .expect("a store path");
    let f = ReleaseFixture::new(|shape| {
        shape
            .cached_path(SOURCE, "source")
            .cached_path(&hash, &name)
    })
    .await;
    f.read_path(GATEWAY, SOURCE, "source", "src").await;
    f.read_path(GATEWAY, &hash, &name, "cargoDeps").await;
    let lock = text(
        "Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"acme-cipher\"\nversion = \"0.5.2\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
         checksum = \"c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1\"\n",
    );
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), vec![lock])
        .await;
    f.store(GATEWAY, vendor).await;

    let bom = merge_sbom_inputs(&f.load().await);
    let cipher = package(&bom, "acme-cipher");
    let creator = cipher.creator.as_ref().expect("the creator is known");
    assert_eq!(creator.value.name.as_deref(), Some("Clara Example"));
    assert_eq!(creator.value.email_or_url, "clara@example.org");
    let question = bom
        .questions
        .iter()
        .find(|question| {
            question.package == cipher.id && question.kind == OpenQuestionKind::MissingLicense
        })
        .expect("the license is asked");
    assert_eq!(
        question.file.as_deref(),
        Some("cargoDeps/source-registry-0/acme-cipher-0.5.2/LICENSE")
    );
    assert_eq!(question.suggestions.len(), 1);
    assert_eq!(question.suggestions[0].value, "MIT");
    assert!(
        question.suggestions[0]
            .found_in
            .ends_with("acme-cipher-0.5.2/third_party/tables/LICENSE")
    );
    f.db.finish().await;
}

#[tokio::test]
async fn copied_license_is_suggested_and_creator_only_kept_for_the_same_package() {
    const HOMEPAGE: &str = "https://www.gnu.org/software/libc/";
    let source = format!("{VENDOR}-glibc.tar.gz.drv");
    const LICENSE: &str = r#"{"spdxId": "LGPL-2.1-or-later"}"#;
    const LICENSE_LIST: &str = r#"[{"spdxId": "MIT"}, {"spdxId": "LGPL-2.1-or-later"}]"#;
    for (pname, license_json, license) in [
        ("glibc", LICENSE, "LGPL-2.1-or-later"),
        ("glibc-locales", LICENSE, "LGPL-2.1-or-later"),
        ("glibc-locales", LICENSE_LIST, "LGPL-2.1-or-later AND MIT"),
    ] {
        let f = ReleaseFixture::new(|shape| {
            shape
                .derivation(&source)
                .output(SOURCE)
                .derivation(GLIBC)
                .pname(pname)
                .depends_on(&source)
                .derivation(GATEWAY)
                .depends_on(GLIBC)
        })
        .await;
        let report = DerivationMetaReport {
            drv_path: format!("/nix/store/{VENDOR}-glibc-2.40.drv"),
            license_json: Some(license_json.to_owned()),
            homepage: Some(HOMEPAGE.to_owned()),
            pname: Some("glibc".to_owned()),
            src_path: Some(format!("/nix/store/{SOURCE}-glibc.tar.gz")),
            ..Default::default()
        };
        store_derivation_meta(&f.db.connection(), f.sbom, &[report])
            .await
            .expect("the description is stored");

        let bom = merge_sbom_inputs(&f.load().await);
        let package = package(&bom, pname);
        assert!(package.license.is_none(), "{pname}");
        let creator = package.creator.as_ref();
        let creator = creator.map(|creator| creator.value.email_or_url.as_str());
        assert_eq!(creator, (pname == "glibc").then_some(HOMEPAGE), "{pname}");
        let suggestions = |field: AnswerField| -> Vec<(&str, &str)> {
            let questions = bom.questions.iter();
            questions
                .filter(|question| question.package == package.id && question.field == field)
                .flat_map(|question| &question.suggestions)
                .map(|suggestion| (suggestion.value.as_str(), suggestion.found_in.as_str()))
                .collect()
        };
        let license = [(license, "nixpkgs: glibc")];
        assert_eq!(suggestions(AnswerField::License), license, "{pname}");
        let creator = [(HOMEPAGE, "nixpkgs: glibc")];
        let expected = if pname == "glibc" { &[][..] } else { &creator };
        assert_eq!(suggestions(AnswerField::Creator), expected, "{pname}");
        f.db.finish().await;
    }
}

#[tokio::test]
async fn worker_facts_become_cyclonedx_and_spdx() {
    const DERIVATION_NAME: &str = "n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1n1-acme-log-search-3.2.0.drv";
    let sha512 = "5c".repeat(64);
    let reports = reports_of_worker("acme-log-search-3.2.0");
    let paths: Vec<(String, String)> = reports
        .iter()
        .map(|report| {
            let path = report.store_path["/nix/store/".len()..].split_once('-');
            let (hash, name) = path.expect("a store path");
            (hash.to_owned(), name.to_owned())
        })
        .collect();
    let f = ReleaseFixture::new(|shape| {
        shape
            .derivation(DERIVATION_NAME)
            .pname("acme-log-search")
            .output(&paths[0].0)
            .job()
            .entry_point(GATEWAY_ATTR)
            .cached_output(DERIVATION_NAME)
            .references(&[(GLIBC_OUT, "glibc-2.40")])
            .cached_path(&paths[1].0, &paths[1].1)
            .cached_path(&paths[2].0, &paths[2].1)
    })
    .await;
    f.db.execute(&format!(
        "INSERT INTO project_derivation_meta (project, derivation, license, homepage, source_urls, purls) \
         VALUES ('{}', '{}', \
                 '{{\"licenseType\": \"compound\", \"operator\": \"OR\", \
                   \"licenses\": [{{\"spdxId\": \"Unlicense\"}}, {{\"spdxId\": \"MIT\"}}]}}', \
                 'https://github.com/acme/log-search', \
                 ARRAY['https://github.com/acme/log-search/archive/refs/tags/3.2.0.tar.gz'], '{{}}')",
        f.db.project_of(f.evaluation).await,
        f.db.id_of(DERIVATION_NAME).await,
    ))
    .await;
    f.read_path(DERIVATION_NAME, &paths[1].0, &paths[1].1, "src")
        .await;
    f.read_path(DERIVATION_NAME, &paths[2].0, &paths[2].1, "cargoDeps")
        .await;
    f.store_texts(GLIBC, &format!("{GLIBC_OUT}-glibc-2.40"), Vec::new())
        .await;
    let hashes = OutputPathHashes {
        store_path: reports[0].store_path.clone(),
        nar_hash: reports[0].nar_hash.clone(),
        files: vec![FileHash {
            path: "bin/acme-log-search".to_owned(),
            hashes: vec![HashValue {
                algorithm: HashAlgorithm::Sha512,
                hex: sha512.clone(),
            }],
        }],
        complete_file_algorithms: vec![HashAlgorithm::Sha512],
        ..Default::default()
    };
    let derivation = f.db.id_of(DERIVATION_NAME).await;
    insert_reported_hashes(&f.db.connection(), f.sbom, derivation, &[hashes])
        .await
        .expect("the hashes are stored");
    for report in reports {
        f.store(DERIVATION_NAME, report).await;
    }

    let input = f.load().await;
    assert_eq!(input.unavailable_paths, BTreeSet::new());
    let bom = merge_sbom_inputs(&input);
    assert!(bom.closure_known);
    let package_with_id = |id: &str| {
        let found = bom.packages.iter().find(|package| package.id == id);
        found.unwrap_or_else(|| panic!("{id} is no package"))
    };
    let licenses_and_creators: Vec<String> = bom
        .packages
        .iter()
        .map(|package| {
            let license = package
                .license
                .as_ref()
                .map(|found| found.value.to_string());
            let creator = package.creator.as_ref();
            let creator = creator.map_or("unknown", |found| &*found.value.email_or_url);
            let license = license.as_deref().unwrap_or("unknown");
            format!("{}: {license}, {creator}", package.id)
        })
        .collect();
    assert_eq!(
        licenses_and_creators,
        [
            "cargo:acme-arguments@0.3.2: MIT, ada@example.org",
            "cargo:acme-binding-generator@1.11.3: Apache-2.0 OR MIT, https://github.com/acme",
            "cargo:acme-byte-search@1.4.0: MIT OR Unlicense, ada@example.org",
            "cargo:acme-byte-search@2.8.3: MIT OR Unlicense, ada@example.org",
            "cargo:acme-charset@0.8.3: BSD-3-Clause AND (Apache-2.0 OR MIT), ben@example.org",
            "cargo:acme-compression-sys@0.7.1+5.3.1: Apache-2.0 OR MIT, ben@example.org",
            "cargo:acme-compression@0.2.11: Apache-2.0 OR MIT, ben@example.org",
            "cargo:acme-log-format@1.0.9: MIT, https://github.com/acme",
            "cargo:acme-pattern@0.4.19: Apache-2.0 OR MIT, ada@example.org",
            "cargo:acme-system-calls@0.2.7: Apache-2.0 OR MIT, https://github.com/acme",
            "generic:rust-std@1.99.1: Apache-2.0 OR MIT, https://github.com/rust-lang",
            "nix:acme-log-search@3.2.0: MIT OR Unlicense, ada@example.org",
            "nix:glibc@2.40: unknown, unknown",
        ]
    );
    let program = package_with_id("nix:acme-log-search@3.2.0");
    assert_eq!(
        program.depends_on,
        [
            "cargo:acme-arguments@0.3.2",
            "cargo:acme-charset@0.8.3",
            "cargo:acme-compression@0.2.11",
            "cargo:acme-log-format@1.0.9",
            "cargo:acme-pattern@0.4.19",
            "generic:rust-std@1.99.1",
            "nix:glibc@2.40",
        ]
    );
    assert_eq!(
        package_with_id("cargo:acme-charset@0.8.3").depends_on,
        ["cargo:acme-byte-search@1.4.0"]
    );
    assert_eq!(
        package_with_id("cargo:acme-compression-sys@0.7.1+5.3.1").depends_on,
        [
            "cargo:acme-binding-generator@1.11.3",
            "cargo:acme-system-calls@0.2.7"
        ]
    );
    assert_eq!(program.files.len(), 1);
    assert_eq!(program.files[0].sha512.as_deref(), Some(&*sha512));
    let asked: BTreeSet<&str> = bom.questions.iter().map(|asked| &*asked.package).collect();
    assert_eq!(asked, BTreeSet::from(["nix:glibc@2.40", "product"]));

    let cyclonedx = write_cyclonedx_json(&bom, &document());
    let spdx = write_spdx_3_json_ld(&bom, &document());
    for document in [cyclonedx, spdx] {
        let document = document.expect("the document is written");
        let document: Value = serde_json::from_slice(&document).expect("the document is JSON");
        assert!(document.to_string().contains(&sha512));
    }
    f.db.finish().await;
}

#[tokio::test]
async fn a_package_takes_license_and_creator_from_the_manifest_of_its_source() {
    let f = ReleaseFixture::with_source().await;
    f.store_empty_outputs().await;
    let manifest = |name: &str| {
        let lines = format!(
            "[package]\nname = \"{name}\"\nlicense = \"MIT OR Apache-2.0\"\n\
             authors = [\"Ann <ann@authors.example>\"]\n"
        );
        vec![
            text("Cargo.toml", &lines),
            text("tool/Cargo.toml", "[package]\n"),
        ]
    };
    let path = format!("{SOURCE}-source");
    f.store_texts(GATEWAY, &path, manifest("gateway")).await;

    let bom = merge_sbom_inputs(&f.load().await);
    let gateway = package(&bom, "gateway");
    let license = gateway.license.as_ref().expect("the license is known");
    assert_eq!(license.value.to_string(), "Apache-2.0 OR MIT");
    assert_eq!(
        license.source,
        ValueSource::Manifest {
            path: "src/Cargo.toml".into()
        }
    );
    let creator = gateway.creator.as_ref().expect("the creator is known");
    assert_eq!(creator.value.email_or_url, "ann@authors.example");
    assert!(!bom.questions.iter().any(|open| open.package == gateway.id));

    f.db.execute("DELETE FROM sbom_file").await;
    f.store_texts(GATEWAY, &path, manifest("another")).await;
    let bom = merge_sbom_inputs(&f.load().await);
    assert_eq!(package(&bom, "gateway").license, None);
    f.db.finish().await;
}

#[tokio::test]
async fn only_the_delivered_source_of_nixpkgs_needs_no_answer_about_its_lock_files() {
    let flake_lock = r#"{"nodes": {"nixpkgs": {"locked": {
        "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "3f9c1aa",
        "narHash": "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
    }}}}"#;
    let input = gradient_sbom::read_locked_input_sources(flake_lock.as_bytes());
    let input = input.into_keys().next().expect("the input has a path");
    let input_hash = input["/nix/store/".len()..][..32].to_owned();
    for (is_input, is_nixpkgs, vendored, expected) in [
        (true, true, false, &[][..]),
        (true, false, false, &["two files in one question"]),
        (true, true, true, &["one file", "one file"]),
        (false, false, false, &["one file", "one file"]),
    ] {
        let hash = match is_input {
            true => input_hash.clone(),
            false => VENDOR.to_owned(),
        };
        let f = ReleaseFixture::new(|shape| {
            shape
                .references(&[(&hash, "source")])
                .cached_path(&hash, "source")
                .references(&[])
                .evaluation_option(|evaluation| {
                    evaluation.flake_source = Some(format!("/nix/store/{SOURCE}-source"));
                })
                .cached_path(SOURCE, "source")
        })
        .await;
        f.store_empty_outputs().await;
        let lock = vec![text("flake.lock", flake_lock)];
        f.store_texts(GATEWAY, &format!("{SOURCE}-source"), lock)
            .await;
        let mut texts = vec![
            text("pkgs/tool/package-lock.json", LEFT_PAD_LOCK),
            text("pkgs/tool/custom.lock", "alpha"),
        ];
        if vendored {
            let manifest = "pkgs/tool/node_modules/left-pad/package.json";
            texts.push(text(manifest, r#"{"name": "left-pad"}"#));
        }
        f.store_texts(GLIBC, &format!("{hash}-source"), texts).await;
        f.db.execute(&format!(
            "UPDATE cached_path SET ca = 'fixed:r:sha256:0' WHERE hash = '{hash}'"
        ))
        .await;
        let report = DerivationMetaReport {
            drv_path: format!("/nix/store/{GLIBC}"),
            nixpkgs_source_store_path: is_nixpkgs.then(|| format!("/nix/store/{hash}-source")),
            ..Default::default()
        };
        store_derivation_meta(&f.db.connection(), f.sbom, &[report])
            .await
            .expect("the description is stored");

        let bom = merge_sbom_inputs(&f.load().await);
        let source = &package(&bom, "source").id;
        let questions = bom.questions.iter();
        let about_contents =
            questions.filter(|open| open.package == *source && open.field == AnswerField::Contents);
        let asked: Vec<&str> = about_contents
            .map(|open| match &open.kind {
                OpenQuestionKind::RemainingSourceFolderFiles { lock_files: 2, .. } => {
                    "two files in one question"
                }
                _ => "one file",
            })
            .collect();
        assert_eq!(asked, expected, "{is_input} {is_nixpkgs} {vendored}");
        f.db.finish().await;
    }
}
