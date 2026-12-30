/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet};

use gradient_sbom::{MergeSbomInput, SourceEcosystemSets, UnreadLockFileReason};
use gradient_types::*;
use gradient_wire::constants::{BUILT_IN_PATTERNS_MARKER, MAX_REPORTED_FILE_SIZE};
use gradient_wire::types::StorePathReadResult;
use sea_orm::DbErr;

use super::lockfile_and_vendor_texts::{FLAKE_LOCK, LockFileToRead};
use super::merge_input_from_rows::missing_or_unread_paths;
use super::select_package_files::*;
use super::store_path_rows::*;
use super::stored_fact_queries::{
    DerivationRow, FullyReadFilePatternsAndSizeLimitReached, StorePathFile, StoredPathRow,
};
use super::{
    BOM_COMPARISON_SEMAPHORE, SbomComparisonPermit, compare_merged_sbom, write_merged_sbom,
};
use crate::evaluations::package_read_paths::PackageReadPathRow;
use crate::evaluations::sbom_store_paths::{SbomStorePath, StorePathRole};

const APP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SOURCE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const DEPENDENCIES: &str = "cccccccccccccccccccccccccccccccc";
const REPOSITORY: &str = "dddddddddddddddddddddddddddddddd";
const IMAGE_LIST: &str = "ffffffffffffffffffffffffffffffff";

fn stored_file(path: &str, content: u8) -> StorePathFile {
    StorePathFile {
        file_path: path.into(),
        sha256: Some(vec![content]),
        size: Some(10),
    }
}

struct Rows {
    rows: StorePathRows,
    app: DerivationId,
}

impl Rows {
    fn with_app() -> Self {
        let app = DerivationId::now_v7();
        let mut rows = Self {
            rows: StorePathRows::default(),
            app,
        };
        rows.rows.derivations.insert(
            app,
            DerivationRow {
                drv_path: "/nix/store/app.drv".into(),
                name: "app-1.0".into(),
                pname: Some("app".into()),
                outputs: vec![("out".into(), APP.into())],
                is_fixed_output: false,
            },
        );
        rows.add_path(APP, "app-1.0", StorePathRole::Shipped);
        rows
    }

    fn add_path(&mut self, hash: &str, package: &str, role: StorePathRole) -> CachedPathId {
        let copy = CachedPathId::now_v7();
        self.rows.paths.insert(
            hash.into(),
            SbomStorePath {
                hash: hash.into(),
                package: package.into(),
                derivation: self.app,
                cached_path: Some(copy),
                role,
                source_attribute: None,
            },
        );
        let read = FullyReadFilePatternsAndSizeLimitReached {
            patterns: BTreeSet::from([BUILT_IN_PATTERNS_MARKER.to_owned()]),
            stopped_at_size_limit: false,
        };
        self.rows.pattern_reads.insert(copy, read);
        copy
    }

    fn add_source(&mut self, attribute: &str, hash: &str, files: Vec<StorePathFile>) {
        let copy = self.add_path(hash, "source", StorePathRole::Source);
        self.rows.sbom_files.insert(copy, files);
        self.name_path(hash, StorePathRole::Source, Some(attribute));
    }

    fn name_path(&mut self, hash: &str, role: StorePathRole, attribute: Option<&str>) {
        let named = PackageReadPathRow {
            hash: hash.into(),
            package: "source".into(),
            role,
            source_attribute: attribute.map(str::to_owned),
        };
        let paths = self.rows.read_paths.entry(self.app).or_default();
        paths.push(named);
    }

    fn ship_named_source(&mut self, is_fixed_output: bool, files: Vec<StorePathFile>) {
        self.add_source("src", SOURCE, files);
        let derivation = DerivationId::now_v7();
        let path = self.rows.paths.get_mut(SOURCE).expect("the path was added");
        path.role = StorePathRole::Shipped;
        path.derivation = derivation;
        self.rows.derivations.insert(
            derivation,
            DerivationRow {
                drv_path: "/nix/store/source.drv".into(),
                name: "source".into(),
                pname: None,
                outputs: vec![("out".into(), SOURCE.into())],
                is_fixed_output,
            },
        );
    }

    fn read_files(&self) -> (Vec<LockFileToRead>, PackageFiles) {
        let mut to_read = Vec::new();
        let packages = group_outputs_by_derivation(&self.rows);
        let mut files: Vec<_> = packages
            .iter()
            .map(|package| collect_lock_files(&self.rows, package, &BTreeSet::new(), &mut to_read))
            .collect();
        collect_source_root_lock_files(&self.rows, &packages, &mut to_read);
        (to_read, files.remove(0))
    }

    fn unavailable(&self) -> BTreeSet<String> {
        let packages = group_outputs_by_derivation(&self.rows);
        missing_or_unread_paths(&self.rows, &packages, false)
    }
}

fn lock_paths(to_read: &[LockFileToRead]) -> Vec<&str> {
    let files = to_read.iter();
    files.map(|file| file.path.as_str()).collect()
}

#[test]
fn a_lock_file_in_the_source_and_in_its_download_is_read_once() {
    for (downloaded, expected) in [(1, "src/Cargo.lock"), (2, "cargoDeps/Cargo.lock")] {
        let mut rows = Rows::with_app();
        rows.add_source("src", SOURCE, vec![stored_file("Cargo.lock", 1)]);
        let download = vec![stored_file("Cargo.lock", downloaded)];
        rows.add_source("cargoDeps", DEPENDENCIES, download);
        assert_eq!(lock_paths(&rows.read_files().0), [expected]);
    }
}

#[test]
fn a_lock_file_without_text_is_too_large_or_skipped() {
    for (size, too_large, skipped) in [
        (Some(MAX_REPORTED_FILE_SIZE as i64 + 1), 1, 0),
        (Some(10), 0, 1),
        (None, 0, 1),
    ] {
        let mut rows = Rows::with_app();
        let file = StorePathFile {
            sha256: None,
            size,
            ..stored_file("Cargo.lock", 1)
        };
        rows.add_source("src", SOURCE, vec![file]);
        let (to_read, files) = rows.read_files();
        let reasons: Vec<_> = to_read.iter().map(|file| &file.unread_reason).collect();
        let expected = vec![&Some(UnreadLockFileReason::TooLarge); too_large];
        assert_eq!(reasons, expected, "{size:?}");
        assert_eq!(files.skipped.len(), skipped, "{size:?}");
    }
}

#[test]
fn lock_files_in_subfolders_are_collected_without_copies() {
    let mut rows = Rows::with_app();
    let mut files: Vec<_> = (0..19)
        .map(|i| stored_file(&format!("tests/{i:02}/Cargo.lock"), i))
        .collect();
    files.extend([
        stored_file("tests/00/copy/Cargo.lock", 0),
        stored_file("app/web/yarn.lock", 50),
        stored_file("app/node_modules/ring/yarn.lock", 51),
        stored_file("app/flake.lock", 52),
        stored_file("tests/helper!/.dep-v0", 53),
        stored_file("tests/19/Cargo.lock", 54),
        stored_file("tests/20/Cargo.lock", 55),
    ]);
    rows.add_source("src", SOURCE, files);
    let (to_read, _) = rows.read_files();
    assert!(to_read.iter().all(|file| file.in_subfolder));
    let paths = lock_paths(&to_read);
    assert_eq!(paths.len(), 22);
    assert_eq!(paths[0], "src/app/web/yarn.lock");
    assert_eq!(paths[1], "src/tests/00/Cargo.lock");
}

#[test]
fn programs_of_the_source_keep_their_folder() {
    let mut rows = Rows::with_app();
    rows.add_source("src", SOURCE, Vec::new());
    let source = rows.rows.copy_id(SOURCE).unwrap();
    let programs = vec!["tools/helper".into(), String::new()];
    rows.rows.source_programs.insert(source, programs);
    let (_, files) = rows.read_files();
    let expected = ["src/source", "src/tools/helper"].map(str::to_owned);
    assert_eq!(files.source_programs, BTreeSet::from(expected));
}

#[test]
fn the_lock_file_of_the_repository_is_read_for_a_package_without_one() {
    let mut rows = Rows::with_app();
    rows.add_source("src", SOURCE, Vec::new());
    let copy = rows.add_path(REPOSITORY, "source", StorePathRole::FlakeSource);
    let files = vec![stored_file("Cargo.lock", 1), stored_file(FLAKE_LOCK, 2)];
    rows.rows.sbom_files.insert(copy, files);
    let same_files = vec![7; 32];
    rows.rows.short_file_hashes.insert(copy, same_files.clone());
    let source = rows.rows.copy_id(SOURCE).unwrap();
    rows.rows.short_file_hashes.insert(source, same_files);

    let (to_read, _) = rows.read_files();
    assert_eq!(lock_paths(&to_read), ["Cargo.lock"]);
    assert_eq!(to_read[0].program_drv_path, None);

    let in_subfolder = vec![stored_file("fuzz/Cargo.lock", 3)];
    rows.rows.sbom_files.insert(source, in_subfolder);
    let expected = ["src/fuzz/Cargo.lock", "Cargo.lock"];
    assert_eq!(lock_paths(&rows.read_files().0), expected);

    let own = vec![stored_file("Cargo.lock", 1)];
    rows.rows.sbom_files.insert(source, own);
    assert_eq!(lock_paths(&rows.read_files().0), ["src/Cargo.lock"]);
}

#[test]
fn the_ecosystems_of_a_source_are_unknown_until_every_source_is_read_completely() {
    let mut rows = Rows::with_app();
    let app = Some(rows.app);
    assert_eq!(
        rows.rows.main_and_additional_ecosystems_by_source(app),
        None
    );

    rows.add_source("src", SOURCE, Vec::new());
    let source = rows.rows.copy_id(SOURCE).unwrap();
    assert_eq!(
        rows.rows.main_and_additional_ecosystems_by_source(app),
        None
    );
    let mut read = StorePathReadResult {
        has_regular_files: true,
        may_contain_windows_program: false,
        has_unopened_package_files: false,
        ecosystems: None,
        extra_source_ecosystems: Some(vec!["c".into(), "npm".into()]),
    };
    rows.rows.read_results.insert(source, read.clone());
    assert_eq!(
        rows.rows.main_and_additional_ecosystems_by_source(app),
        None
    );
    read.ecosystems = Some(vec!["npm".into()]);
    rows.rows.read_results.insert(source, read.clone());
    let of_source = SourceEcosystemSets {
        main_source_ecosystems: ["npm".to_owned()].into(),
        other_source_ecosystems: ["c".to_owned(), "npm".to_owned()].into(),
    };
    let known = Some(BTreeMap::from([("src".to_owned(), of_source.clone())]));
    assert_eq!(
        rows.rows.main_and_additional_ecosystems_by_source(app),
        known
    );

    rows.rows
        .symlinks
        .insert(source, vec![REPOSITORY.to_owned()]);
    assert_eq!(
        rows.rows.main_and_additional_ecosystems_by_source(app),
        None
    );
    rows.rows.symlinks.clear();

    rows.name_path(REPOSITORY, StorePathRole::Source, Some("patches"));
    assert_eq!(
        rows.rows.main_and_additional_ecosystems_by_source(app),
        None
    );
    let patch = rows.add_path(REPOSITORY, "fix.patch", StorePathRole::Source);
    read.ecosystems = Some(Vec::new());
    read.extra_source_ecosystems = Some(Vec::new());
    rows.rows.read_results.insert(patch, read);
    let of_patch = ("patches".to_owned(), SourceEcosystemSets::default());
    let known = Some([("src".to_owned(), of_source), of_patch].into());
    assert_eq!(
        rows.rows.main_and_additional_ecosystems_by_source(app),
        known
    );

    let read = rows.rows.pattern_reads.get_mut(&patch).unwrap();
    read.stopped_at_size_limit = true;
    assert_eq!(
        rows.rows.main_and_additional_ecosystems_by_source(app),
        None
    );
}

#[test]
fn the_license_files_of_a_source_are_unknown_when_an_archive_in_it_was_not_read() {
    let mut rows = Rows::with_app();
    rows.add_source("src", SOURCE, vec![stored_file("COPYING", 1)]);
    let source = rows.rows.copy_id(SOURCE).unwrap();
    let mut read = StorePathReadResult {
        has_regular_files: true,
        may_contain_windows_program: false,
        has_unopened_package_files: false,
        ecosystems: None,
        extra_source_ecosystems: None,
    };
    rows.rows.read_results.insert(source, read.clone());
    assert!(rows.read_files().1.source_tree_license_files.is_none());

    read.ecosystems = Some(Vec::new());
    read.extra_source_ecosystems = Some(Vec::new());
    read.has_unopened_package_files = true;
    rows.rows.read_results.insert(source, read.clone());
    assert!(rows.read_files().1.source_tree_license_files.is_none());

    read.has_unopened_package_files = false;
    rows.rows.read_results.insert(source, read);
    let listed = rows.read_files().1.source_tree_license_files.unwrap();
    assert_eq!(
        listed,
        [("src/COPYING".to_owned(), stored_file("COPYING", 1))]
    );

    let repository = rows.add_path(REPOSITORY, "source", StorePathRole::FlakeSource);
    rows.rows.short_file_hashes.insert(source, vec![7; 32]);
    let read = rows.rows.pattern_reads.get_mut(&repository).unwrap();
    read.stopped_at_size_limit = true;
    let package = group_outputs_by_derivation(&rows.rows).remove(0);
    assert!(package.source_attributes.contains_key(SOURCE_REPOSITORY));
    let listed = rows.read_files().1.source_tree_license_files;
    assert!(
        listed.is_some(),
        "the repository is no source of the package"
    );
}

#[test]
fn a_source_without_a_finished_read_is_unavailable() {
    let mut rows = Rows::with_app();
    rows.add_source("src", SOURCE, Vec::new());
    let source = format!("/nix/store/{SOURCE}-source");
    assert!(!rows.unavailable().contains(&source));

    rows.rows.pattern_reads.clear();
    assert!(rows.unavailable().contains(&source));
}

#[test]
fn an_unread_repository_is_unavailable_only_for_project_sources() {
    let mut rows = Rows::with_app();
    rows.add_source("src", SOURCE, Vec::new());
    let repository = rows.add_path(REPOSITORY, "source", StorePathRole::FlakeSource);
    rows.rows.pattern_reads.remove(&repository);
    let path = format!("/nix/store/{REPOSITORY}-source");
    assert!(!rows.unavailable().contains(&path));

    let source = rows.rows.copy_id(SOURCE).unwrap();
    rows.rows.short_file_hashes.insert(source, vec![7; 32]);
    assert!(rows.unavailable().contains(&path));
}

#[test]
fn a_repository_whose_read_stopped_at_the_size_limit_is_unavailable() {
    let mut rows = Rows::with_app();
    rows.add_source("src", SOURCE, Vec::new());
    let source = rows.rows.copy_id(SOURCE).unwrap();
    rows.rows.short_file_hashes.insert(source, vec![7; 32]);
    let repository = rows.add_path(REPOSITORY, "source", StorePathRole::FlakeSource);
    let path = format!("/nix/store/{REPOSITORY}-source");
    assert!(!rows.unavailable().contains(&path));

    let read = rows.rows.pattern_reads.get_mut(&repository).unwrap();
    read.stopped_at_size_limit = true;
    assert!(rows.unavailable().contains(&path));
}

#[test]
fn an_image_contains_the_packages_of_its_lists_only_when_all_are_known() {
    let mut rows = Rows::with_app();
    rows.name_path(IMAGE_LIST, StorePathRole::ImagePackageList, None);
    assert!(rows.read_files().1.package_list_references.is_empty());

    let copy = rows.add_path(IMAGE_LIST, "list", StorePathRole::ImagePackageList);
    let references = format!("{SOURCE}-glibc-2.40 {IMAGE_LIST}-list");
    rows.rows.copies.insert(
        copy,
        StoredPathRow {
            references: Some(references),
            deriver: None,
            ca: None,
            created_at: Default::default(),
        },
    );
    let expected = BTreeSet::from([format!("/nix/store/{SOURCE}-glibc-2.40")]);
    assert_eq!(rows.read_files().1.package_list_references, expected);

    rows.name_path(DEPENDENCIES, StorePathRole::ImagePackageList, None);
    assert!(rows.read_files().1.package_list_references.is_empty());
}

#[test]
fn the_output_name_is_the_part_after_the_derivation_name() {
    for (package, output) in [
        ("openssl-3.0-dev", "dev"),
        ("openssl-3.0", "out"),
        ("other", "out"),
    ] {
        assert_eq!(output_name("openssl-3.0", package), output);
    }
}

#[test]
fn a_shipped_built_package_named_as_source_is_no_source() {
    for (is_fixed_output, expected) in [(true, vec!["src"]), (false, vec![])] {
        let mut rows = Rows::with_app();
        rows.ship_named_source(is_fixed_output, vec![stored_file("a/Cargo.lock", 1)]);
        let packages = group_outputs_by_derivation(&rows.rows);
        let app = packages.iter().find(|package| package.pname == "app");
        let app = app.expect("the app is shipped");
        let attributes: Vec<&String> = app.source_attributes.keys().collect();
        assert_eq!(attributes, expected);
        assert!(app.has_source);
    }
}

#[test]
fn a_downloaded_file_is_its_own_source() {
    for is_fixed_output in [true, false] {
        let mut rows = Rows::with_app();
        rows.ship_named_source(is_fixed_output, Vec::new());
        let packages = group_outputs_by_derivation(&rows.rows);
        let download = packages.iter().find(|package| package.pname.is_empty());
        let download = download.expect("the download is shipped");
        assert_eq!(download.has_source, is_fixed_output);
    }
}

#[tokio::test]
async fn an_abandoned_comparison_stops_and_never_blocks_other_sbom_writes() {
    let (started, is_started) = tokio::sync::oneshot::channel();
    let (release, is_released) = std::sync::mpsc::channel::<()>();
    let (compared, is_compared) = std::sync::mpsc::channel();
    let permit = SbomComparisonPermit::acquire().await.expect("a permit");
    let comparison = compare_merged_sbom(
        permit,
        MergeSbomInput::default(),
        move |_| {
            started.send(()).expect("the test waits");
            is_released.recv().expect("the test releases");
            Ok::<_, DbErr>(())
        },
        move |()| {
            compared.send(()).expect("the test listens");
            Ok(())
        },
    );
    tokio::select! {
        _ = comparison => panic!("the comparison waits for the test"),
        found = is_started => found.expect("the comparison started"),
    }

    for _ in 0..3 {
        write_merged_sbom(MergeSbomInput::default(), |_| ())
            .await
            .expect("an SBOM is written during the comparison");
    }
    assert!(BOM_COMPARISON_SEMAPHORE.try_acquire().is_err());
    release.send(()).expect("the comparison waits");
    SbomComparisonPermit::acquire()
        .await
        .expect("the next comparison starts");
    assert!(is_compared.try_recv().is_err());
}
