/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

use gradient_eval::wildcard_walk::build_wildcard_read_predicate;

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
        let is_read = build_wildcard_read_predicate(wildcards);
        let (mut found, mut failed) = (Vec::new(), Vec::new());
        for (attr, needed) in &self.attribute_derivations {
            let path: Vec<String> = attr.split('.').map(str::to_owned).collect();
            if !is_read(&path) {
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
    eval_cache: &EvalCacheSharing,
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
        Some(eval_cache),
    )
    .await
    .unwrap();
    eval_cache.flush().await;
    reporter
}

fn listed_imports(reporter: &RecordingJobReporter) -> Vec<String> {
    let mut drv_paths: Vec<String> = reporter
        .all_eval_derivations()
        .into_iter()
        .filter(|record| record.ifd)
        .map(|record| record.drv_path)
        .collect();
    drv_paths.sort_unstable();
    drv_paths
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
            &eval_cache,
            wildcard,
        )
        .await;
    }

    let partly_cached = eval_flake_with_cache(
        RecordingJobReporter::new(),
        &evaluator,
        &eval_cache,
        "packages.*",
    )
    .await;

    assert_eq!(import_build_paths(&partly_cached), [numbered_drv(3)]);
    assert_eq!(
        listed_imports(&partly_cached),
        [numbered_drv(2), numbered_drv(3)]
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
    eval_flake_with_cache(failing, &evaluator, &eval_cache, A).await;

    assert!(eval_cache.import_from_derivation_builds().await.is_empty());
    let second =
        eval_flake_with_cache(RecordingJobReporter::new(), &evaluator, &eval_cache, A).await;
    assert_eq!(import_build_paths(&second), std::slice::from_ref(&import));
    assert!(is_full(&second.reported(&import)));
}

#[tokio::test]
async fn a_split_evaluation_lists_cached_imports_while_it_plans_and_not_per_shard() {
    let dir = tempfile::tempdir().unwrap();
    let eval_cache = open_eval_cache_without_upload(dir.path());
    let evaluator = FakeCachedImportEvaluator::new(&[(A, numbered_drv(2))]);
    eval_flake_with_cache(RecordingJobReporter::new(), &evaluator, &eval_cache, A).await;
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

    assert_eq!(listed_imports(&planning), [numbered_drv(2)]);
    assert!(listed_imports(&shard).is_empty());
}
