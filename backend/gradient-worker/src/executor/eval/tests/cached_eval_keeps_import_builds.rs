/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

use gradient_eval::wildcard_walk::patterns_read_attribute_path;

use super::short_entries::{ListsGivenShards, is_full};
use super::*;

const A: &str = "packages.a";
const B: &str = "packages.b";
const CHECK: &str = "checks.c";

#[derive(Debug)]
struct FakeCachedImportEvaluator {
    attribute_derivations: Vec<(&'static str, String)>,
    cached_attrs: Mutex<HashSet<&'static str>>,
}

impl FakeCachedImportEvaluator {
    fn new(attribute_derivations: &[(&'static str, String)]) -> Self {
        Self {
            attribute_derivations: attribute_derivations.to_vec(),
            cached_attrs: Mutex::default(),
        }
    }

    async fn evaluate_selected_attributes_with_cache(
        &self,
        wildcards: &[String],
        dependencies: &dyn gradient_sources::EvalDependencies,
    ) -> (Vec<ResolvedDerivation>, Vec<AttrError>) {
        let (mut found, mut failed) = (Vec::new(), Vec::new());
        for (attr, needed) in &self.attribute_derivations {
            let path: Vec<String> = attr.split('.').map(str::to_owned).collect();
            if !patterns_read_attribute_path(wildcards, &path) {
                continue;
            }
            if !self.cached_attrs.lock().unwrap().contains(attr) {
                let needed = vec![format!("{needed}^out")];
                if let Err(message) = dependencies.build_imports(needed, path).await {
                    failed.push(AttrError {
                        attr: (*attr).to_owned(),
                        message,
                    });
                    continue;
                }
                self.cached_attrs.lock().unwrap().insert(attr);
            }
            found.push(resolved_entry_point(attr, &numbered_drv(1)));
        }
        (found, failed)
    }
}

#[async_trait::async_trait]
impl DerivationResolver for FakeCachedImportEvaluator {
    async fn list_flake_derivations(
        &self,
        _: &FlakeEvalTarget,
        wildcards: Vec<String>,
        _: Option<&str>,
        dependencies: &dyn gradient_sources::EvalDependencies,
        found: gradient_sources::FoundDerivations<'_>,
    ) -> Result<FlakeDiscovery> {
        let (derivations, errors) = self
            .evaluate_selected_attributes_with_cache(&wildcards, dependencies)
            .await;
        found(derivations);
        Ok(FlakeDiscovery {
            errors,
            ..Default::default()
        })
    }

    async fn plan_shards(
        &self,
        _: &FlakeEvalTarget,
        wildcards: Vec<String>,
        dependencies: &dyn gradient_sources::EvalDependencies,
    ) -> Result<(Vec<ShardSpec>, Vec<AttrError>)> {
        let (_, errors) = self
            .evaluate_selected_attributes_with_cache(&wildcards, dependencies)
            .await;
        Ok((Vec::new(), errors))
    }

    async fn release_evaluators(&self) {}

    async fn release_all_idle_evaluators(&self) {}
}

fn four_inputless_drv_reader() -> FakeDrvReader {
    (1..=4).fold(FakeDrvReader::new(), |reader, number| {
        reader.with_drv(numbered_drv(number), drv_needing(&[]))
    })
}

async fn eval_flake_with_cache(
    mut reporter: RecordingJobReporter,
    evaluator: &FakeCachedImportEvaluator,
    eval_cache: Option<&EvalCacheSharing>,
    wildcard: &str,
) -> RecordingJobReporter {
    let job = FlakeJob {
        wildcards: vec![wildcard.to_owned()],
        ..make_flake_job("https://example.com/repo")
    };
    evaluate_derivations_with(
        evaluator,
        &four_inputless_drv_reader(),
        &job,
        None,
        &mut reporter,
        &mut never_abort(),
        eval_cache,
    )
    .await
    .unwrap();
    reporter
}

fn ifd_entry_point_names(reporter: &RecordingJobReporter) -> Vec<String> {
    let mut names: Vec<String> = reporter
        .all_eval_derivations()
        .into_iter()
        .filter(|record| record.ifd)
        .map(|record| record.attr)
        .collect();
    names.sort_unstable();
    names
}

fn import_build_paths(reporter: &RecordingJobReporter) -> Vec<String> {
    reporter
        .events()
        .into_iter()
        .filter_map(|event| match event {
            ReportedEvent::ImportRequested { drv_paths } => Some(drv_paths),
            _ => None,
        })
        .flatten()
        .collect()
}

fn open_eval_cache_without_upload(dir: &Path) -> EvalCacheSharing {
    EvalCacheSharing::open_without_upload(&dir.join("eval-cache-v6").join("fp.sqlite"))
}

#[tokio::test]
async fn a_repeated_evaluation_lists_the_import_again_without_running_it() {
    let dir = tempfile::tempdir().unwrap();
    let import = numbered_drv(2);
    let evaluator = FakeCachedImportEvaluator::new(&[(A, import.clone()), (B, import.clone())]);

    let first = eval_flake_with_cache(
        RecordingJobReporter::new(),
        &evaluator,
        Some(&open_eval_cache_without_upload(dir.path())),
        "packages.*",
    )
    .await;
    let second = eval_flake_with_cache(
        RecordingJobReporter::new(),
        &evaluator,
        Some(&open_eval_cache_without_upload(dir.path())),
        "packages.*",
    )
    .await;

    assert_eq!(import_build_paths(&first), std::slice::from_ref(&import));
    assert_eq!(ifd_entry_point_names(&first), ["other.x86_64-linux.n2"]);
    assert!(import_build_paths(&second).is_empty());
    assert_eq!(
        second.reported(&import),
        DiscoveredDerivation {
            attr: "other.x86_64-linux.n2".into(),
            drv_path: import,
            ifd: true,
            already_stored: true,
            ..Default::default()
        }
    );
    assert_eq!(ifd_entry_point_names(&second).len(), 1);
}

#[tokio::test]
async fn only_imports_of_the_evaluated_attributes_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let eval_cache = open_eval_cache_without_upload(dir.path());
    let evaluator = FakeCachedImportEvaluator::new(&[
        (A, numbered_drv(2)),
        (B, numbered_drv(3)),
        (CHECK, numbered_drv(4)),
    ]);
    for wildcard in [A, CHECK] {
        eval_flake_with_cache(
            RecordingJobReporter::new(),
            &evaluator,
            Some(&eval_cache),
            wildcard,
        )
        .await;
    }

    let partly_cached = eval_flake_with_cache(
        RecordingJobReporter::new(),
        &evaluator,
        Some(&eval_cache),
        "packages.*",
    )
    .await;

    assert_eq!(import_build_paths(&partly_cached), [numbered_drv(3)]);
    assert_eq!(
        ifd_entry_point_names(&partly_cached),
        ["other.x86_64-linux.n2", "other.x86_64-linux.n3"]
    );
}

#[tokio::test]
async fn a_failed_import_is_not_listed_from_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let eval_cache = open_eval_cache_without_upload(dir.path());
    let import = numbered_drv(2);
    let evaluator = FakeCachedImportEvaluator::new(&[(A, import.clone())]);
    let failing = RecordingJobReporter::new().with_import_outcome(
        &import,
        ImportOutcome::Failed {
            drv_path: import.clone(),
            build_id: String::new(),
            status: "FailedPermanent".into(),
        },
    );
    eval_flake_with_cache(failing, &evaluator, Some(&eval_cache), A).await;

    assert!(eval_cache.import_from_derivation_builds().await.is_empty());
    let second = eval_flake_with_cache(
        RecordingJobReporter::new(),
        &evaluator,
        Some(&eval_cache),
        A,
    )
    .await;
    assert_eq!(import_build_paths(&second), std::slice::from_ref(&import));
    assert!(is_full(&second.reported(&import)));
}

#[tokio::test]
async fn nothing_is_listed_without_stored_imports_or_for_an_old_server() {
    let dir = tempfile::tempdir().unwrap();
    let eval_cache = open_eval_cache_without_upload(dir.path());
    let evaluator = FakeCachedImportEvaluator::new(&[(A, numbered_drv(2))]);
    eval_flake_with_cache(
        RecordingJobReporter::new(),
        &evaluator,
        Some(&eval_cache),
        A,
    )
    .await;

    let other_flake = tempfile::tempdir().unwrap();
    let other_eval_cache = open_eval_cache_without_upload(other_flake.path());
    for (reporter, eval_cache) in [
        (RecordingJobReporter::new(), None),
        (RecordingJobReporter::new(), Some(&other_eval_cache)),
        (
            RecordingJobReporter::new().with_old_server_version(),
            Some(&eval_cache),
        ),
    ] {
        let repeated = eval_flake_with_cache(reporter, &evaluator, eval_cache, A).await;
        assert!(ifd_entry_point_names(&repeated).is_empty());
    }
}

#[tokio::test]
async fn a_split_evaluation_lists_cached_imports_while_it_plans_and_not_per_shard() {
    let dir = tempfile::tempdir().unwrap();
    let eval_cache = open_eval_cache_without_upload(dir.path());
    let evaluator = FakeCachedImportEvaluator::new(&[(A, numbered_drv(2))]);
    eval_flake_with_cache(
        RecordingJobReporter::new(),
        &evaluator,
        Some(&eval_cache),
        A,
    )
    .await;
    let job = FlakeJob {
        wildcards: vec![A.to_owned()],
        ..make_flake_job("https://example.com/repo")
    };

    let planning = RecordingJobReporter::new();
    plan_shards_with(
        &evaluator,
        &four_inputless_drv_reader(),
        &job,
        None,
        &planning,
        &never_abort(),
        Some(&eval_cache),
    )
    .await
    .unwrap();
    let mut shard = RecordingJobReporter::new();
    evaluate_shard_with(
        &ListsGivenShards(FakeDerivationResolver::new()),
        &four_inputless_drv_reader(),
        &job,
        None,
        &mut shard,
        &never_abort(),
        vec![],
        Some(&eval_cache),
    )
    .await
    .unwrap();

    assert_eq!(ifd_entry_point_names(&planning), ["other.x86_64-linux.n2"]);
    assert!(ifd_entry_point_names(&shard).is_empty());
}
