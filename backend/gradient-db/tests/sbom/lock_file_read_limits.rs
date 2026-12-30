/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::join_all;
use gradient_db::sbom::{
    LockFileToRead, ReleaseReadLimits, SbomPurpose, UploadedProgramCheckError, VendoredSourceFile,
    load_release_inputs_with_permit, load_release_lock_packages, wait_and_compile_wasm_file_reads,
};
use gradient_sbom::{
    AnswerField, BillOfMaterials, LockFileReadResult, OpenQuestionKind, REMAINING_LOCK_FILES,
    REMAINING_SOURCE_SUBFOLDER_FILES, UnreadLockFileReason, merge_sbom_inputs,
};
use gradient_sbom_wasm::{ProjectRunPermit, ReleaseReadGuard, SingleUploadCheckGuard};
use gradient_types::*;
use sea_orm::DbErr;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, MutexGuard, Semaphore};
use uuid::Uuid;

use super::release_inputs::{GATEWAY, LEFT_PAD_LOCK, ReleaseFixture, SOURCE, columns};
use super::text;

static UPLOADED_PROGRAM_SLOT_LOCK: Mutex<()> = Mutex::const_new(());

const RUN_TIME: Duration = Duration::from_secs(10);

type Outcome = Result<LockFileReadResult, UnreadLockFileReason>;

fn program_with_output(package: &str, loops: u64) -> Vec<u8> {
    let output = json!({ "packages": [{ "name": package, "version": "1" }] }).to_string();
    let program = format!(
        r#"(module
          (memory (export "memory") 1)
          (data (i32.const 8) "{}")
          (func (export "alloc") (param i32) (result i32) (i32.const 1024))
          (func (export "parse") (param i32 i32 i32 i32) (result i64)
            (local $left i64)
            (local.set $left (i64.const {loops}))
            (loop $again
              (local.set $left (i64.sub (local.get $left) (i64.const 1)))
              (br_if $again (i64.gt_s (local.get $left) (i64.const 0))))
            (i64.const {})))"#,
        output.replace('"', "\\\""),
        (8_u64 << 32) | output.len() as u64,
    );
    wat::parse_str(program).expect("the program is valid")
}

fn slow_program() -> Vec<u8> {
    program_with_output("slow", 300_000_000)
}

pub(super) fn endless_program() -> Vec<u8> {
    program_with_output("endless", i64::MAX as u64)
}

async fn replace_program(f: &ReleaseFixture, program: &[u8]) {
    let program = hex::encode(program);
    f.db.execute(&format!(
        "UPDATE lock_file_parser SET wasm = '\\x{program}', revision = revision + 1"
    ))
    .await;
}

async fn upload_program(
    f: &ReleaseFixture,
    pattern: &str,
    program: &[u8],
) -> MutexGuard<'static, ()> {
    let only_test = UPLOADED_PROGRAM_SLOT_LOCK.lock().await;
    store_program_without_lock(f, pattern, program).await;
    only_test
}

async fn store_program_without_lock(f: &ReleaseFixture, pattern: &str, program: &[u8]) {
    f.db.execute(&format!(
        "INSERT INTO lock_file_parser (id, project, name, file_pattern, wasm, revision, managed) \
         VALUES (gen_random_uuid(), '{}', '{pattern}', '{pattern}', '\\x{}', 1, false)",
        f.db.project_of(f.evaluation).await,
        hex::encode(program),
    ))
    .await;
}

async fn files_to_read(
    f: &ReleaseFixture,
    name: &str,
    texts: impl IntoIterator<Item = String>,
) -> Vec<LockFileToRead> {
    let mut files = Vec::new();
    for (number, text) in texts.into_iter().enumerate() {
        let sha256 = Sha256::digest(&text).to_vec();
        f.db.execute(&format!(
            "INSERT INTO sbom_file_text (sha256, text) VALUES ('\\x{}', '\\x{}')",
            hex::encode(&sha256),
            hex::encode(&text),
        ))
        .await;
        files.push(LockFileToRead {
            path: format!("src{number}/{name}"),
            size: i64::try_from(text.len()).ok(),
            sha256,
            ..Default::default()
        });
    }
    files
}

fn unique_texts(count: usize) -> impl Iterator<Item = String> {
    (0..count).map(|_| Uuid::now_v7().to_string())
}

fn cargo_locks(count: usize, packages: usize) -> impl Iterator<Item = String> {
    unique_texts(count).map(move |id| {
        let listed = (0..packages).map(|number| {
            format!(
                "[[package]]\nname = \"crate-{number}\"\nversion = \"1.0.0\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
            )
        });
        format!("# {id}\n{}", listed.collect::<String>())
    })
}

async fn read(
    f: &ReleaseFixture,
    files: &[LockFileToRead],
    limits: ReleaseReadLimits,
) -> Vec<Outcome> {
    let project = f.db.project_of(f.evaluation).await;
    load_release_lock_packages(&f.db.connection(), project, files.to_vec(), limits)
        .await
        .expect("the files are loaded")
        .into_iter()
        .map(|(_, outcome)| outcome)
        .collect()
}

async fn read_until_not_busy(f: &ReleaseFixture, files: &[LockFileToRead]) -> Vec<Outcome> {
    loop {
        let start = Instant::now();
        let outcomes = read(f, files, ReleaseReadLimits::default()).await;
        if !outcomes.contains(&Err(UnreadLockFileReason::ReaderBusy)) {
            return outcomes;
        }
        let waited = start.elapsed();
        assert!(waited > RUN_TIME + Duration::from_secs(1), "{waited:?}");
    }
}

async fn replace_lock_file_texts_with_counting_view(f: &ReleaseFixture) {
    for statement in [
        "CREATE SEQUENCE loaded_texts",
        "ALTER TABLE sbom_file_text RENAME TO stored_text",
        "CREATE VIEW sbom_file_text AS SELECT sha256, \
           CASE WHEN nextval('loaded_texts') > 0 THEN text END AS text FROM stored_text",
    ] {
        f.db.execute(statement).await;
    }
}

async fn loaded_text_count(f: &ReleaseFixture) -> Vec<String> {
    f.db.texts("SELECT (CASE WHEN is_called THEN last_value ELSE 0 END)::text FROM loaded_texts")
        .await
}

fn package_counts(outcomes: &[Outcome]) -> Vec<Option<usize>> {
    let counts = outcomes.iter().map(|outcome| match outcome {
        Ok(read) => Some(read.packages.len()),
        Err(
            UnreadLockFileReason::TooManyPackages
            | UnreadLockFileReason::ReaderTimedOut(_)
            | UnreadLockFileReason::ReleaseTimeUsedUp,
        ) => None,
        Err(reason) => panic!("{reason:?}"),
    });
    counts.collect()
}

#[tokio::test]
async fn slow_uploaded_programs_do_not_block_the_files_of_others() {
    let f = ReleaseFixture::with_source().await;
    let _only_test = upload_program(&f, "slow.lock", &slow_program()).await;
    let slow = files_to_read(&f, "slow.lock", unique_texts(6)).await;
    let fast = files_to_read(&f, "Cargo.lock", cargo_locks(1, 2)).await;
    let warm_up = files_to_read(&f, "Cargo.lock", cargo_locks(1, 1)).await;
    let limits = ReleaseReadLimits::default();
    read(&f, &warm_up, limits).await;
    read(&f, &slow[..1], limits).await;

    let slow_end = async {
        assert_eq!(package_counts(&read(&f, &slow, limits).await), [Some(1); 6]);
        Instant::now()
    };
    let other_slow_end = async {
        read(&f, &slow[3..], limits).await;
        Instant::now()
    };
    let fast_end = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(package_counts(&read(&f, &fast, limits).await), [Some(2)]);
        Instant::now()
    };
    let (slow_end, _, fast_end) = tokio::join!(slow_end, other_slow_end, fast_end);
    assert!(fast_end < slow_end);
    f.db.finish().await;
}

#[tokio::test]
async fn waiting_endless_readers_do_not_reserve_the_text_memory_of_another_project() {
    let (busy, other) = (
        ReleaseFixture::with_source().await,
        ReleaseFixture::with_source().await,
    );
    let _only_test = upload_program(&busy, "a.lock", &endless_program()).await;
    store_program_without_lock(&busy, "b.lock", &endless_program()).await;
    let license = files_to_read(&busy, "LICENSE", unique_texts(1))
        .await
        .remove(0);
    let vendored = Arc::new(vec![VendoredSourceFile {
        path: license.path,
        sha256: license.sha256,
        size: Some(127 * 1024 * 1024),
    }]);
    let mut endless = files_to_read(&busy, "a.lock", unique_texts(8)).await;
    endless.extend(files_to_read(&busy, "b.lock", unique_texts(8)).await);
    for file in &mut endless {
        file.vendored = Arc::clone(&vendored);
    }
    store_program_without_lock(&other, "own.lock", &program_with_output("own", 1)).await;
    let own = files_to_read(&other, "own.lock", unique_texts(1)).await;

    let limits = ReleaseReadLimits::default();
    let read_own = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        tokio::time::timeout(3 * RUN_TIME, read(&other, &own, limits)).await
    };
    let outcomes = tokio::select! {
        _ = read(&busy, &endless, limits) => panic!("the readers are endless"),
        outcomes = read_own => outcomes.expect("the other project gets its turn"),
    };
    assert_eq!(package_counts(&outcomes), [Some(1)]);
    busy.db.finish().await;
    other.db.finish().await;
}

#[tokio::test]
async fn files_after_the_time_limit_of_a_reader_are_read_with_its_next_revision() {
    let f = ReleaseFixture::with_source().await;
    let _only_test = upload_program(&f, "slow.lock", &slow_program()).await;
    let mut files = files_to_read(&f, "slow.lock", unique_texts(5)).await;
    files.extend(files_to_read(&f, "Cargo.lock", cargo_locks(1, 2)).await);
    let limits = ReleaseReadLimits {
        max_read_time: Duration::from_millis(1),
        ..Default::default()
    };
    read(&f, &files[..1], ReleaseReadLimits::default()).await;

    let outcomes = read(&f, &files, limits).await;
    let time_used_up = Err(UnreadLockFileReason::ReleaseTimeUsedUp);
    let unread = outcomes.iter().filter(|outcome| **outcome == time_used_up);
    let unread = unread.count();
    assert!((3..=4).contains(&unread), "{outcomes:?}");
    let counts = package_counts(&outcomes);
    assert_eq!(counts[5], Some(2), "the time of a reader is its own");
    let again = read(&f, &files, ReleaseReadLimits::default()).await;
    assert_eq!(package_counts(&again), counts, "the limit is remembered");

    replace_program(&f, &slow_program()).await;
    let counts = package_counts(&read(&f, &files, ReleaseReadLimits::default()).await);
    assert!(counts.iter().all(Option::is_some), "{counts:?}");
    f.db.finish().await;
}

#[tokio::test]
async fn loads_at_the_same_time_share_one_run_that_reaches_the_time_limit() {
    let f = ReleaseFixture::with_source().await;
    let _only_test = upload_program(&f, "own.lock", &endless_program()).await;
    let files = files_to_read(&f, "own.lock", unique_texts(1)).await;
    replace_lock_file_texts_with_counting_view(&f).await;
    for outcomes in join_all((0..4).map(|_| read_until_not_busy(&f, &files))).await {
        let [Err(UnreadLockFileReason::ReaderTimedOut(error))] = &outcomes[..] else {
            panic!("{outcomes:?}");
        };
        assert!(error.contains("10 seconds"), "{error}");
    }
    assert_eq!(loaded_text_count(&f).await, ["1"]);

    let limits = ReleaseReadLimits::default();
    assert_eq!(package_counts(&read(&f, &files, limits).await), [None]);
    assert_eq!(loaded_text_count(&f).await, ["1"], "the program ran again");

    replace_program(&f, &program_with_output("repaired", 1)).await;
    assert_eq!(package_counts(&read(&f, &files, limits).await), [Some(1)]);
    assert_eq!(loaded_text_count(&f).await, ["2"]);
    f.db.finish().await;
}

#[tokio::test]
async fn a_busy_server_is_not_remembered() {
    let f = ReleaseFixture::with_source().await;
    let _only_test = upload_program(&f, "own.lock", &program_with_output("own", 1)).await;
    let files = files_to_read(&f, "own.lock", unique_texts(1)).await;
    let limits = ReleaseReadLimits::default();
    let project = f.db.project_of(f.evaluation).await.into_inner();
    let other_release = ReleaseReadGuard::acquire(project).await.unwrap();
    let outcomes = read(&f, &files, limits).await;
    assert_eq!(outcomes, [Err(UnreadLockFileReason::ReaderBusy)]);
    drop(other_release);
    assert_eq!(package_counts(&read(&f, &files, limits).await), [Some(1)]);
    f.db.finish().await;
}

#[tokio::test]
async fn the_wait_for_a_program_of_another_project_does_not_count_as_read_time() {
    let f = ReleaseFixture::with_source().await;
    let _only_test = upload_program(&f, "own.lock", &program_with_output("own", 1)).await;
    let files = files_to_read(&f, "own.lock", unique_texts(1)).await;
    let limits = ReleaseReadLimits {
        max_read_time: Duration::from_secs(5),
        ..Default::default()
    };
    let other_project = ProjectRunPermit::acquire(Uuid::now_v7()).await.unwrap();
    let other = async {
        tokio::time::sleep(limits.max_read_time + Duration::from_secs(1)).await;
        drop(other_project);
    };
    let (outcomes, ()) = tokio::join!(read(&f, &files, limits), other);
    assert_eq!(package_counts(&outcomes), [Some(1)]);
    f.db.finish().await;
}

#[tokio::test]
async fn texts_are_loaded_once_for_all_files_of_a_program() {
    let f = ReleaseFixture::with_source().await;
    let two_seconds = program_with_output("slow", 2_500_000_000);
    let _only_test = upload_program(&f, "own.lock", &two_seconds).await;
    let license = files_to_read(&f, "LICENSE", unique_texts(1))
        .await
        .remove(0);
    let vendored = Arc::new(vec![VendoredSourceFile {
        path: license.path,
        sha256: license.sha256,
        size: license.size,
    }]);
    let mut files = files_to_read(&f, "own.lock", unique_texts(3)).await;
    for file in &mut files {
        file.vendored = Arc::clone(&vendored);
    }
    replace_lock_file_texts_with_counting_view(&f).await;
    read(&f, &files, ReleaseReadLimits::default()).await;
    assert_eq!(loaded_text_count(&f).await, ["4"]);
    f.db.finish().await;
}

async fn replace_lock_file_texts_with_slow_view(f: &ReleaseFixture, load_time: Duration) {
    f.db.execute("ALTER TABLE sbom_file_text RENAME TO stored_text")
        .await;
    f.db.execute(&format!(
        "CREATE VIEW sbom_file_text AS SELECT sha256, \
           CASE WHEN pg_sleep({})::text IS NOT NULL THEN text END AS text FROM stored_text",
        load_time.as_secs_f64()
    ))
    .await;
}

#[tokio::test]
async fn the_time_to_load_texts_counts_as_read_time() {
    let f = ReleaseFixture::with_source().await;
    let program = program_with_output("own", 1_200_000_000);
    let _only_test = upload_program(&f, "own.lock", &program).await;
    let files = files_to_read(&f, "own.lock", unique_texts(5)).await;
    let load_time = Duration::from_secs(5);
    replace_lock_file_texts_with_slow_view(&f, load_time).await;
    let limits = ReleaseReadLimits {
        max_read_time: load_time,
        ..Default::default()
    };

    let other_project = async {
        tokio::time::sleep(load_time / 2).await;
        ProjectRunPermit::acquire(Uuid::now_v7()).await.map(drop)
    };
    let (outcomes, other_project) = tokio::join!(read(&f, &files, limits), other_project);

    other_project.expect("the other project gets its turn");
    assert_eq!(package_counts(&outcomes[..1]), [Some(1)], "after one load");
    let after_second_load = outcomes.last().expect("five files");
    assert_eq!(
        *after_second_load,
        Err(UnreadLockFileReason::ReleaseTimeUsedUp)
    );
    f.db.finish().await;
}

#[tokio::test]
async fn an_uploaded_program_never_runs_while_the_permit_of_the_page_is_held() {
    let f = ReleaseFixture::with_source().await;
    f.store_empty_outputs().await;
    let id = Uuid::now_v7();
    let texts = vec![text("own.lock", &format!("# {id}"))];
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), texts)
        .await;
    let _only_test = upload_program(&f, "own.lock", &program_with_output("own", 1)).await;

    let permits = Semaphore::new(1);
    let mapping: Arc<dyn StorePathMapping> = Arc::new(IdentityMapping);
    let db = f.db.connection();
    let load = async || {
        let permit = permits.acquire().await.unwrap();
        let purpose = SbomPurpose::Release(&f.release);
        let acquire = async || Ok::<_, DbErr>(permits.acquire().await.unwrap());
        let loaded = load_release_inputs_with_permit(&db, &mapping, purpose, permit, acquire);
        let (input, permit) = loaded.await.unwrap();
        assert_eq!(permits.available_permits(), 0);
        drop(permit);
        merge_sbom_inputs(&input.expect("the evaluation exists"))
    };
    let other_program = ProjectRunPermit::acquire(Uuid::now_v7()).await.unwrap();
    let first = async {
        let bom = load().await;
        assert!(
            bom.packages
                .iter()
                .any(|package| package.name.value == "own")
        );
    };
    let other_page = async {
        while permits.available_permits() > 0 {
            tokio::task::yield_now().await;
        }
        let permit = permits.acquire().await.unwrap();
        drop(other_program);
        drop(permit);
    };
    tokio::join!(first, other_page);

    let project = f.db.project_of(f.evaluation).await.into_inner();
    replace_program(&f, &program_with_output("own", 1)).await;
    let _other_release = ReleaseReadGuard::acquire(project).await.unwrap();
    let bom = load().await;
    assert!(bom.unread_lock_paths().eq(["src/own.lock"]), "{bom:?}");
    assert!(!bom.closure_known);
    assert!(bom.questions.iter().all(|open| open.file.is_none()));
    f.db.finish().await;
}

#[tokio::test]
async fn a_project_checks_one_uploaded_program_at_a_time() {
    let _only_test = UPLOADED_PROGRAM_SLOT_LOCK.lock().await;
    let project = ProjectId::now_v7();
    let program = program_with_output("own", 1);
    let running = SingleUploadCheckGuard::try_acquire(project.into_inner()).unwrap();
    let refused = wait_and_compile_wasm_file_reads(project, &program).await;
    assert!(matches!(refused, Err(UploadedProgramCheckError::Busy(_))));
    drop(running);
    let names = wait_and_compile_wasm_file_reads(project, &program).await;
    assert_eq!(names.unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn files_after_the_package_limit_of_a_release_are_never_read_or_copied() {
    let f = ReleaseFixture::with_source().await;
    let files = files_to_read(&f, "Cargo.lock", cargo_locks(7, 3)).await;
    let limits = ReleaseReadLimits {
        max_packages: 7,
        ..Default::default()
    };
    let expected = [Some(3), Some(3), None, None, None, None, None];
    for _ in 0..2 {
        assert_eq!(package_counts(&read(&f, &files, limits).await), expected);
    }
    let all = package_counts(&read(&f, &files, ReleaseReadLimits::default()).await);
    assert_eq!(all, [Some(3); 7]);
    assert_eq!(package_counts(&read(&f, &files, limits).await), expected);

    let limits = ReleaseReadLimits {
        max_bytes: 1,
        ..Default::default()
    };
    assert_eq!(package_counts(&read(&f, &files, limits).await), [None; 7]);
    f.db.finish().await;
}

#[tokio::test]
async fn a_compiled_program_is_kept_until_its_revision_changes() {
    let f = ReleaseFixture::with_source().await;
    let _only_test = upload_program(&f, "own.lock", &program_with_output("first", 1)).await;
    let files = files_to_read(&f, "own.lock", unique_texts(3)).await;
    let package = async |file: usize| {
        let outcomes = read(&f, &files[file..=file], ReleaseReadLimits::default()).await;
        let read = outcomes[0].as_ref().expect("the file is read");
        read.packages[0].name.clone()
    };
    assert_eq!(package(0).await, "first");
    let second = hex::encode(program_with_output("second", 1));
    f.db.execute(&format!("UPDATE lock_file_parser SET wasm = '\\x{second}'"))
        .await;
    assert_eq!(package(1).await, "first");
    f.db.execute("UPDATE lock_file_parser SET revision = 2")
        .await;
    assert_eq!(package(2).await, "second");
    f.db.finish().await;
}

#[tokio::test]
async fn a_program_that_does_not_compile_fails_until_its_revision_changes() {
    let f = ReleaseFixture::with_source().await;
    let _only_test = upload_program(&f, "own.lock", b"text").await;
    let files = files_to_read(&f, "own.lock", unique_texts(3)).await;
    for outcome in read(&f, &files, ReleaseReadLimits::default()).await {
        let Err(UnreadLockFileReason::Failed(error)) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(error.contains("program is damaged"), "{error}");
    }
    replace_program(&f, &program_with_output("repaired", 1)).await;
    let read = read(&f, &files, ReleaseReadLimits::default()).await;
    assert_eq!(package_counts(&read), [Some(1); 3]);
    f.db.finish().await;
}

#[tokio::test]
async fn a_reader_of_the_project_reads_a_file_that_the_root_list_covers() {
    let f = ReleaseFixture::with_source().await;
    f.store_empty_outputs().await;
    let texts = vec![
        text("package-lock.json", LEFT_PAD_LOCK),
        text("app/yarn.lock", "alpha 1.0.0\n"),
    ];
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), texts)
        .await;
    let paths = async || {
        let files = f.load().await.lock_packages.into_iter();
        files.map(|(file, _)| file.path).collect::<Vec<_>>()
    };
    assert_eq!(paths().await, ["src/package-lock.json"]);

    f.reader("yarn.lock", None, &columns(&["name", "version"]))
        .await;
    assert_eq!(
        paths().await,
        ["src/package-lock.json", "src/app/yarn.lock"]
    );
    let bom = merge_sbom_inputs(&f.load().await);
    let mut names = bom.packages.iter().map(|package| &package.name.value);
    assert!(names.any(|name| name == "alpha"));
    f.db.finish().await;
}

async fn store_answer(f: &ReleaseFixture, bom: &BillOfMaterials, question: &str, value: &Value) {
    let package = bom
        .packages
        .iter()
        .find(|package| package.name.value == "gateway")
        .expect("the program is in the list");
    let expected = bom
        .answer_expected_text(&package.id, AnswerField::Contents, Some(question), value)
        .expect("the question can be answered");
    store_contents_answer(f, question, value, expected.as_deref()).await;
}

async fn store_contents_answer(
    f: &ReleaseFixture,
    question: &str,
    value: &Value,
    expected: Option<&str>,
) {
    let expected = expected.map_or("NULL".to_owned(), |text| format!("'{text}'"));
    f.db.execute(&format!(
        "INSERT INTO package_field_override (id, answer_group_id, project, release, answer_key, \
           field, question, value, expected_text, created_at) \
         VALUES (gen_random_uuid(), gen_random_uuid(), '{}', '{}', 'nix:gateway', 8, \
           '{question}', '{value}', {expected}, now())",
        f.db.project_of(f.evaluation).await,
        f.release.id,
    ))
    .await;
}

fn summed_up_files(bom: &BillOfMaterials) -> Option<Vec<&str>> {
    bom.questions.iter().find_map(|open| match &open.kind {
        OpenQuestionKind::RemainingSourceFolderFiles {
            lock_file_paths, ..
        } => Some(lock_file_paths.iter().map(String::as_str).collect()),
        _ => None,
    })
}

#[tokio::test]
async fn a_choice_or_a_reader_does_not_bring_the_answered_question_back() {
    let f = ReleaseFixture::with_source().await;
    f.store_empty_outputs().await;
    let mut texts: Vec<_> = (0..23)
        .map(|number| text(&format!("a{number:02}/Cargo.lock"), &format!("# {number}")))
        .collect();
    texts.push(text("a00/custom.lock", "alpha 1.0.0\n"));
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), texts)
        .await;
    let load = async || merge_sbom_inputs(&f.load().await);

    let bom = load().await;
    let above = summed_up_files(&bom).expect("files are above the limit");
    assert_eq!(above.len(), 4, "{above:?}");
    let question = REMAINING_SOURCE_SUBFOLDER_FILES;
    store_answer(&f, &bom, question, &json!("no_other_packages")).await;
    let answered = load().await;
    assert_eq!(summed_up_files(&answered), None);

    let chosen = "use-lock-file:src/a01/Cargo.lock";
    store_answer(&f, &bom, chosen, &json!("use_lock_file")).await;
    f.reader("custom.lock", None, &columns(&["name", "version"]))
        .await;
    let bom = load().await;
    assert_eq!(summed_up_files(&bom), None);
    let asked: Vec<&str> = bom
        .questions
        .iter()
        .filter_map(|open| open.file.as_deref())
        .collect();
    assert!(!asked.contains(&"src/a19/Cargo.lock"), "{asked:?}");
    assert_eq!(asked.len(), 18, "{asked:?}");

    f.db.finish().await;
}

#[tokio::test]
async fn an_answered_lock_file_of_a_docs_folder_stays_next_to_a_read_list() {
    for (path, content, prefix, value, listed) in [
        (
            "src/docs/requirements.txt",
            "sphinx==7.0\n",
            "use-lock-file:",
            json!("use_lock_file"),
            "sphinx",
        ),
        (
            "src/docs/requirements.txt",
            "sphinx==7.0\n",
            "use-lock-file:",
            json!({ "packages": [{ "name": "zlib", "version": "1.3" }] }),
            "zlib",
        ),
        (
            "src/docs/custom.lock",
            "unknown",
            "",
            json!({ "packages": [{ "name": "zlib", "version": "1.3" }] }),
            "zlib",
        ),
        (
            "src/docs/custom.lock",
            "unknown",
            "",
            json!({ "uploaded_sbom": { "packages": [{ "name": "zlib", "version": "1.3" }] } }),
            "zlib",
        ),
    ] {
        let f = ReleaseFixture::with_source().await;
        f.store_empty_outputs().await;
        let file = path
            .strip_prefix("src/")
            .expect("the file is in the source");
        let texts = |with_root_list: bool| {
            let root = with_root_list.then(|| text("package-lock.json", LEFT_PAD_LOCK));
            let texts = root.into_iter().chain([text(file, content)]);
            texts.collect::<Vec<_>>()
        };
        let source = format!("{SOURCE}-source");
        f.store_texts(GATEWAY, &source, texts(false)).await;
        let question = format!("{prefix}{path}");
        let mut input = f.load().await;
        for (_, read) in &mut input.lock_packages {
            *read = Err(UnreadLockFileReason::NoReader);
        }
        let bom = merge_sbom_inputs(&input);
        if prefix.is_empty() {
            store_answer(&f, &bom, &question, &value).await;
        } else {
            store_contents_answer(&f, &question, &value, Some("1.2.0")).await;
        }

        for with_root_list in [false, true] {
            f.store_texts(GATEWAY, &source, texts(with_root_list)).await;
            let bom = merge_sbom_inputs(&f.load().await);
            let mut names = bom.packages.iter().map(|package| &package.name.value);
            assert!(
                names.any(|name| name == listed),
                "{path} {value} {with_root_list} {:?}",
                bom.questions
            );
        }
        f.db.finish().await;
    }
}

#[tokio::test]
async fn files_that_are_not_read_share_one_question() {
    let f = ReleaseFixture::with_source().await;
    f.store_empty_outputs().await;
    let texts = vec![
        text("Cargo.lock", ""),
        text("yarn.lock", &format!("# {}\n", Uuid::now_v7())),
    ];
    f.store_texts(GATEWAY, &format!("{SOURCE}-source"), texts)
        .await;
    let mut input = f.load().await;
    for (_, read) in &mut input.lock_packages {
        *read = Err(UnreadLockFileReason::TooManyPackages);
    }
    let bom = merge_sbom_inputs(&input);
    let expected = vec!["src/Cargo.lock", "src/yarn.lock"];
    assert_eq!(summed_up_files(&bom), Some(expected));
    let mut asked = bom.questions.iter().map(|open| open.question.as_deref());
    assert!(asked.any(|question| question == Some(REMAINING_LOCK_FILES)));
    f.db.finish().await;
}
