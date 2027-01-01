/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Mutex;

use super::*;

const REPOSITORY: &str = "https://example.com/repo";

fn short(attr: &str, drv_path: &str) -> DiscoveredDerivation {
    DiscoveredDerivation {
        attr: attr.to_owned(),
        drv_path: drv_path.to_owned(),
        already_stored: true,
        ..Default::default()
    }
}

async fn walk_attributes(
    reporter: &RecordingJobReporter,
    reader: &dyn DrvReader,
    attributes: Vec<ResolvedDerivation>,
) -> Vec<DiscoveredDerivation> {
    let (found_tx, mut found_rx) = mpsc::unbounded_channel();
    for attribute in attributes {
        found_tx.send(attribute).unwrap();
    }
    drop(found_tx);
    let (flushes, published) = mpsc::channel(PUBLISH_BACKLOG);
    let abort = never_abort();
    let walk = ClosureWalker::new(Imports::new(reporter, reader, never_abort()), flushes)
        .walk_found(&mut found_rx, &abort);
    let (walked, published) = tokio::join!(walk, publish(reporter, published));
    published.unwrap();
    let (_, rest) = walked.unwrap();
    [reporter.all_eval_derivations(), rest].concat()
}

fn record_of<'a>(records: &'a [DiscoveredDerivation], attr: &str) -> &'a DiscoveredDerivation {
    let mut with_attr = records.iter().filter(|record| record.attr == attr);
    let record = with_attr.next().expect("the attribute is reported");
    assert!(with_attr.next().is_none(), "{attr} is reported once");
    record
}

pub(super) fn is_full(record: &DiscoveredDerivation) -> bool {
    !record.already_stored && record.drv_bytes.is_some() && !record.outputs.is_empty()
}

#[tokio::test]
async fn known_roots_are_sent_without_their_derivation_and_new_ones_in_full() {
    let [known, image, new, input] = [1, 2, 3, 4].map(numbered_drv);
    let reader = FakeDrvReader::new()
        .with_drv(&new, drv_needing(std::slice::from_ref(&input)))
        .with_drv(&input, drv_needing(&[]));
    let reporter =
        RecordingJobReporter::new().with_known_drv_paths(vec![known.clone(), image.clone()]);
    let program = Resolved {
        drv_path: known.clone(),
        licenses: vec![License::Spdx { id: "MIT".into() }],
        exec: Some(ExecSpec {
            program: "/nix/store/x-hello/bin/hello".into(),
            image: Some(image.clone()),
            ..Default::default()
        }),
    };

    let records = walk_attributes(
        &reporter,
        &reader,
        vec![
            ("apps.known".into(), Ok(program.clone())),
            resolved_entry_point("packages.new", &new),
        ],
    )
    .await;

    assert_eq!(records.len(), 4, "{records:?}");
    assert_eq!(
        record_of(&records, "apps.known"),
        &DiscoveredDerivation {
            licenses: program.licenses,
            exec: program.exec,
            ..short("apps.known", &known)
        }
    );
    let image_attr = exec_image_attr("apps.known");
    assert_eq!(
        record_of(&records, &image_attr),
        &short(&image_attr, &image)
    );
    assert!(is_full(record_of(&records, "packages.new")));
    assert!(is_full(record_of(&records, "")));
}

#[tokio::test]
async fn an_old_server_gets_every_root_in_full() {
    let known = numbered_drv(1);
    let reader = FakeDrvReader::new().with_drv(&known, drv_needing(&[]));
    let reporter = RecordingJobReporter::new()
        .with_known_drv_paths(vec![known.clone()])
        .with_old_server_version();

    let records = walk_attributes(
        &reporter,
        &reader,
        vec![resolved_entry_point("packages.known", &known)],
    )
    .await;

    assert!(is_full(record_of(&records, "packages.known")));
    assert!(reporter.asked_paths_by_derivation_query().is_empty());
}

#[tokio::test]
async fn an_import_from_derivation_is_reported_in_full_even_if_known() {
    let known = numbered_drv(1);
    let reader = FakeDrvReader::new().with_drv(&known, drv_needing(&[]));
    let reporter = RecordingJobReporter::new().with_known_drv_paths(vec![known.clone()]);

    walk_and_publish(
        &Imports::new(&reporter, &reader, never_abort()),
        vec![Root {
            drv_path: known.clone(),
            attr: String::new(),
            ifd: true,
            licenses: vec![],
            exec: None,
        }],
        &mut never_abort(),
    )
    .await
    .unwrap();

    let imported = reporter.reported(&known);
    assert!(imported.ifd && is_full(&imported));
}

#[tokio::test]
async fn many_roots_are_asked_in_a_few_questions() {
    let known: Vec<String> = (1..=2000).map(numbered_drv).collect();
    let reporter = RecordingJobReporter::new().with_known_drv_paths(known.clone());
    let attributes = known
        .iter()
        .map(|path| resolved_entry_point(path, path))
        .collect();

    let records = walk_attributes(&reporter, &FakeDrvReader::new(), attributes).await;

    assert_eq!(records.len(), known.len());
    assert!(records.iter().all(|record| record.already_stored));
    let questions = reporter.asked_paths_by_derivation_query();
    assert_eq!(questions.concat().len(), known.len());
    assert!(
        questions.len() <= known.len().div_ceil(DRV_READ_CONCURRENCY),
        "{} questions",
        questions.len()
    );
}

#[tokio::test(start_paused = true)]
async fn a_root_is_reported_while_the_answer_about_an_earlier_one_is_missing() {
    let [slow, new] = [1, 2].map(numbered_drv);
    let reader = FakeDrvReader::new().with_drv(&new, drv_needing(&[]));
    let mut reporter = RecordingJobReporter::new().with_known_drv_paths(vec![slow.clone()]);
    reporter.question_delay_by_path = HashMap::from([(slow.clone(), Duration::from_secs(60))]);
    let abort = never_abort();
    let (found_tx, mut found_rx) = mpsc::unbounded_channel();
    let (flushes, published) = mpsc::channel(PUBLISH_BACKLOG);
    let discovery = async {
        found_tx.send(resolved_entry_point("slow", &slow)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        found_tx.send(resolved_entry_point("new", &new)).unwrap();
        tokio::time::sleep(EVAL_RESULT_BATCH_MAX_AGE + Duration::from_secs(1)).await;
        drop(found_tx);
        reporter.all_eval_derivations()
    };
    let walk = ClosureWalker::new(Imports::new(&reporter, &reader, never_abort()), flushes)
        .walk_found(&mut found_rx, &abort);

    let (reported_before_answer, walked, published) =
        tokio::join!(discovery, walk, publish(&reporter, published));
    published.unwrap();
    let (_, rest) = walked.unwrap();

    assert!(is_full(record_of(&reported_before_answer, "new")));
    assert_eq!(rest, [short("slow", &slow)]);
}

struct FirstReadTimeReader {
    drvs: FakeDrvReader,
    start: tokio::time::Instant,
    first_reads: Mutex<HashMap<String, Duration>>,
}

#[async_trait::async_trait]
impl DrvReader for FirstReadTimeReader {
    async fn read_drv(&self, store_path: &str) -> Result<Vec<u8>> {
        self.first_reads
            .lock()
            .unwrap()
            .entry(store_path.to_owned())
            .or_insert_with(|| self.start.elapsed());
        self.drvs.read_drv(store_path).await
    }
}

#[tokio::test(start_paused = true)]
async fn the_walk_goes_on_while_thousands_of_roots_wait_for_answers() {
    let slow_questions = 1 + 2 * KNOWN_QUERIES_IN_FLIGHT;
    let roots: Vec<String> = (1..=slow_questions * DRV_READ_CONCURRENCY)
        .map(numbered_drv)
        .collect();
    let new = &roots[0];
    let input = numbered_drv(roots.len() + 1);
    let mut reporter = RecordingJobReporter::new().with_known_drv_paths(roots[1..].to_vec());
    reporter.question_delay_by_path = roots
        .iter()
        .step_by(DRV_READ_CONCURRENCY)
        .map(|first_of_question| (first_of_question.clone(), Duration::from_secs(60)))
        .collect();
    reporter
        .question_delay_by_path
        .insert(new.clone(), Duration::from_secs(1));
    let reader = FirstReadTimeReader {
        drvs: FakeDrvReader::new()
            .with_drv(new, drv_needing(std::slice::from_ref(&input)))
            .with_drv(&input, drv_needing(&[])),
        start: tokio::time::Instant::now(),
        first_reads: Mutex::default(),
    };
    let attributes = roots
        .iter()
        .map(|path| resolved_entry_point(path, path))
        .collect();

    let records = walk_attributes(&reporter, &reader, attributes).await;

    assert_eq!(records.len(), roots.len() + 1);
    let first_reads = reader.first_reads.lock().unwrap();
    for path in [new, &input] {
        assert!(
            first_reads[path] < Duration::from_secs(2),
            "{path} is read after {:?}",
            first_reads[path]
        );
    }
}

#[tokio::test]
async fn a_new_root_can_need_a_known_root() {
    let [known, new] = [1, 2].map(numbered_drv);
    let reader = FakeDrvReader::new().with_drv(&new, drv_needing(std::slice::from_ref(&known)));
    let reporter = RecordingJobReporter::new().with_known_drv_paths(vec![known.clone()]);

    let records = walk_attributes(
        &reporter,
        &reader,
        vec![
            resolved_entry_point("new", &new),
            resolved_entry_point("known", &known),
            resolved_entry_point("same-as-known", &known),
        ],
    )
    .await;

    assert_eq!(records.len(), 3);
    assert_eq!(
        record_of(&records, "new").dependencies,
        std::slice::from_ref(&known)
    );
    for attr in ["known", "same-as-known"] {
        assert_eq!(record_of(&records, attr), &short(attr, &known));
    }
}

struct KeepsFilesReader {
    drvs: FakeDrvReader,
    kept: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl DrvReader for KeepsFilesReader {
    async fn read_drv(&self, store_path: &str) -> Result<Vec<u8>> {
        self.drvs.read_drv(store_path).await
    }

    async fn keep_derivation_file(&self, store_path: &str) {
        self.kept.lock().unwrap().push(store_path.to_owned());
    }
}

#[tokio::test]
async fn the_derivation_file_of_a_known_root_is_kept_from_garbage_collection() {
    let known = numbered_drv(1);
    let reader = KeepsFilesReader {
        drvs: FakeDrvReader::new(),
        kept: Mutex::default(),
    };
    let reporter = RecordingJobReporter::new().with_known_drv_paths(vec![known.clone()]);

    walk_attributes(
        &reporter,
        &reader,
        vec![resolved_entry_point("known", &known)],
    )
    .await;

    assert_eq!(*reader.kept.lock().unwrap(), [known]);
}

async fn evaluate(
    reporter: &mut RecordingJobReporter,
    reader: &FakeDrvReader,
    attributes: &[(&str, &String)],
    as_shard: bool,
) {
    let names = attributes.iter().map(|(attr, _)| (*attr).into()).collect();
    let mut resolver = FakeDerivationResolver::new().with_flake_attrs(REPOSITORY, names);
    for (attr, path) in attributes {
        resolver = resolver.with_drv_path(REPOSITORY, *attr, (*path).clone());
    }
    let job = make_flake_job(REPOSITORY);
    let mut abort = never_abort();
    if as_shard {
        let resolver = ListsGivenShards(resolver);
        evaluate_shard_with(
            &resolver,
            reader,
            &job,
            None,
            reporter,
            &abort,
            vec![],
            None,
        )
        .await
        .unwrap();
    } else {
        evaluate_derivations_with(&resolver, reader, &job, None, reporter, &mut abort, None)
            .await
            .unwrap();
    }
}

#[derive(Debug)]
pub(super) struct ListsGivenShards(pub(super) FakeDerivationResolver);

#[async_trait::async_trait]
impl DerivationResolver for ListsGivenShards {
    async fn list_flake_derivations(
        &self,
        eval_target: &FlakeEvalTarget,
        wildcards: Vec<String>,
        run_overrides: Option<&str>,
        dependencies: &dyn gradient_sources::EvalDependencies,
        found: gradient_sources::FoundDerivations<'_>,
    ) -> Result<FlakeDiscovery> {
        self.0
            .list_flake_derivations(eval_target, wildcards, run_overrides, dependencies, found)
            .await
    }

    async fn list_given_shards(
        &self,
        eval_target: &FlakeEvalTarget,
        _: Vec<ShardSpec>,
        wildcards: &[String],
        run_overrides: Option<&str>,
        dependencies: &dyn gradient_sources::EvalDependencies,
        found: gradient_sources::FoundDerivations<'_>,
    ) -> Result<FlakeDiscovery> {
        self.0
            .list_flake_derivations(
                eval_target,
                wildcards.to_vec(),
                run_overrides,
                dependencies,
                found,
            )
            .await
    }

    async fn release_evaluators(&self) {}

    async fn release_all_idle_evaluators(&self) {}
}

#[tokio::test]
async fn an_entry_point_the_server_did_not_save_is_reported_in_full_at_the_end() {
    for as_shard in [false, true] {
        let [kept, lost] = [1, 2].map(numbered_drv);
        let reader = FakeDrvReader::new().with_drv(&lost, drv_needing(&[]));
        let mut reporter = RecordingJobReporter::new()
            .with_known_drv_paths(vec![kept.clone(), lost.clone()])
            .with_unsaved_short_entry_point_attributes(vec!["lost".into()]);

        evaluate(
            &mut reporter,
            &reader,
            &[("kept", &kept), ("lost", &lost)],
            as_shard,
        )
        .await;

        let events = reporter.events();
        let question = events
            .iter()
            .position(|event| matches!(event, ReportedEvent::EntryPointCheckRequested { .. }))
            .expect("the worker asks what the server saved");
        let reported = |events: &[ReportedEvent]| -> Vec<DiscoveredDerivation> {
            events
                .iter()
                .filter_map(|event| match event {
                    ReportedEvent::EvalResult { derivations, .. } => Some(derivations.clone()),
                    _ => None,
                })
                .flatten()
                .collect()
        };
        let before = reported(&events[..question]);
        assert_eq!(before.len(), 2);
        assert!(before.iter().all(|record| record.already_stored));
        let after = reported(&events[question..]);
        assert_eq!(after.len(), 1);
        assert!(is_full(record_of(&after, "lost")));
    }
}

#[tokio::test]
async fn an_evaluation_with_only_new_roots_asks_nothing_at_the_end() {
    let new = numbered_drv(1);
    let reader = FakeDrvReader::new().with_drv(&new, drv_needing(&[]));
    let mut reporter = RecordingJobReporter::new();

    evaluate(&mut reporter, &reader, &[("new", &new)], false).await;

    assert!(is_full(&reporter.reported(&new)));
    assert!(
        !reporter
            .events()
            .iter()
            .any(|event| matches!(event, ReportedEvent::EntryPointCheckRequested { .. }))
    );
}
