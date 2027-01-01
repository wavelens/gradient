/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt as _, Shared, join_all, ready};
use gradient_derivation::{Derivation, ProducedDrv, parse_drv};
use gradient_sources::{EvalDependencies, RefuseDependencies};
use gradient_types::fetch_source_allowlist_and_request_validation::AllowedFetchRequest;
use gradient_util::store_path::strip_store_prefix;
use gradient_util::sync::Mutex;
use gradient_wire::traits::InputProgressSink;
use gradient_wire::types::{ImportOutcome, InputOutcome, Realisation};

use super::AbortSignal;
use super::eval::{Root, walk_and_publish};
use super::eval_cache_sharing::EvalCacheSharing;
use super::eval_cache_sync::ImportedBuild;
use super::locked_input_downloader::LockedInputDownloader;
use crate::traits::{DrvReader, JobReporter};
use gradient_wire::messages::QueryMode;
use tracing::debug;

type ImportFuture<'a> = Shared<BoxFuture<'a, Result<Vec<Realisation>, String>>>;
type ImportsInFlight<'a> = Mutex<HashMap<String, ImportFuture<'a>>>;
type InputFuture<'a> = Shared<BoxFuture<'a, Result<String, String>>>;

#[derive(Clone)]
pub(super) struct Imports<'a> {
    pub(super) reporter: &'a dyn JobReporter,
    pub(super) drv_reader: &'a dyn DrvReader,
    abort: AbortSignal,
    eval_cache: Option<EvalCacheSharing>,
    names: Arc<Mutex<HashMap<String, String>>>,
    in_flight: Weak<ImportsInFlight<'a>>,
    _in_flight_keepalive: Option<Arc<ImportsInFlight<'a>>>,
}

impl<'a> Imports<'a> {
    pub(super) fn new(
        reporter: &'a dyn JobReporter,
        drv_reader: &'a dyn DrvReader,
        abort: AbortSignal,
    ) -> Self {
        let in_flight = Arc::default();
        Self {
            reporter,
            drv_reader,
            abort,
            eval_cache: None,
            names: Arc::default(),
            in_flight: Arc::downgrade(&in_flight),
            _in_flight_keepalive: Some(in_flight),
        }
    }

    pub(super) fn with_eval_cache_file(self, eval_cache: Option<&EvalCacheSharing>) -> Self {
        Self {
            eval_cache: eval_cache.cloned(),
            ..self
        }
    }

    async fn remember_import_build(&self, drv_path: String, attribute_path: Vec<String>) {
        let Some(eval_cache) = &self.eval_cache else {
            return;
        };
        let entry_point = self
            .names
            .lock()
            .iter()
            .find_map(|(attr, named)| (*named == drv_path).then(|| attr.clone()));
        if let Some(entry_point) = entry_point {
            eval_cache
                .remember_import_build(ImportedBuild {
                    attribute_path,
                    drv_path,
                    entry_point,
                })
                .await;
        }
    }

    fn weak_copy(&self) -> Self {
        Self {
            _in_flight_keepalive: None,
            ..self.clone()
        }
    }

    pub(super) fn import_attr(
        names: &mut HashMap<String, String>,
        system: &str,
        drv_path: &str,
    ) -> String {
        let (hash, name) = hash_and_name(drv_path);
        let attr = format!("other.{system}.{name}");
        let attr = match names.get(&attr) {
            Some(known) if known != drv_path => {
                format!("{attr}-{}", hash.get(..8).unwrap_or(hash))
            }
            _ => attr,
        };
        names.insert(attr.clone(), drv_path.to_owned());
        attr
    }

    fn import(&self, drv_path: String) -> ImportFuture<'a> {
        let Some(in_flight) = self.in_flight.upgrade() else {
            return ready(Err("the evaluation ended".to_owned()))
                .boxed()
                .shared();
        };
        in_flight
            .lock()
            .entry(drv_path.clone())
            .or_insert_with(|| {
                import_derivation(self.weak_copy(), drv_path)
                    .boxed()
                    .shared()
            })
            .clone()
    }

    pub(super) async fn produced_by_inputs(&self, drv: &Derivation) -> Result<Vec<String>, String> {
        let mut found = Vec::new();
        for input in &drv.input_derivations {
            for produced in &input.produced {
                found.extend(self.produced_drv(input.path.clone(), produced).await?);
            }
        }
        Ok(found)
    }

    fn produced_drv<'b>(
        &'b self,
        parent: String,
        produced: &'b ProducedDrv,
    ) -> BoxFuture<'b, Result<Vec<String>, String>> {
        async move {
            let outputs = self.import(parent.clone()).await?;
            let drv_path = output_path(&outputs, &parent, &produced.output)?;
            let mut found = vec![drv_path.clone()];
            for nested in &produced.produced {
                found.extend(self.produced_drv(drv_path.clone(), nested).await?);
            }
            Ok(found)
        }
        .boxed()
    }
}

fn output_path(outputs: &[Realisation], drv_path: &str, output: &str) -> Result<String, String> {
    outputs
        .iter()
        .find(|o| o.drv_path == drv_path && o.output == output)
        .map(|o| o.path.clone())
        .ok_or_else(|| format!("the import '{drv_path}' has no output '{output}'"))
}

pub(super) struct EvalDependencySource<'a> {
    imports: Imports<'a>,
    inputs: InputSource<'a>,
}

impl<'a> EvalDependencySource<'a> {
    pub(super) fn new(imports: Imports<'a>) -> Self {
        Self {
            inputs: InputSource::new(imports.reporter),
            imports,
        }
    }
}

#[async_trait]
impl EvalDependencies for EvalDependencySource<'_> {
    async fn build_imports(
        &self,
        derived_paths: Vec<String>,
        attribute_path: Vec<String>,
    ) -> Result<(), String> {
        let mut drv_paths: Vec<String> = derived_paths
            .iter()
            .map(|p| {
                p.split_once('^')
                    .map_or(p.as_str(), |(drv, _)| drv)
                    .to_owned()
            })
            .collect();
        drv_paths.sort_unstable();
        drv_paths.dedup();

        let imports = drv_paths.into_iter().map(|drv_path| {
            let attribute_path = attribute_path.clone();
            async move {
                self.imports.import(drv_path.clone()).await?;
                self.imports
                    .remember_import_build(drv_path, attribute_path)
                    .await;
                Ok(())
            }
        });
        join_all(imports).await.into_iter().collect()
    }

    async fn fetch_input(&self, request: String) -> Result<String, String> {
        self.inputs.fetch(request, Arc::new(NoProgress)).await
    }
}

pub(super) struct NoProgress;

impl InputProgressSink for NoProgress {
    fn transfer(&self, _bytes_done: u64, _bytes_total: Option<u64>) {}
}

pub(super) struct InputSource<'a> {
    reporter: &'a dyn JobReporter,
    downloader: Option<Arc<LockedInputDownloader<'a>>>,
    in_flight: Mutex<HashMap<String, InputFuture<'a>>>,
}

impl<'a> InputSource<'a> {
    pub(super) fn new(reporter: &'a dyn JobReporter) -> Self {
        Self {
            reporter,
            downloader: None,
            in_flight: Mutex::default(),
        }
    }

    pub(super) fn with_downloader(self, downloader: Option<LockedInputDownloader<'a>>) -> Self {
        Self {
            downloader: downloader.map(Arc::new),
            ..self
        }
    }

    pub(super) async fn fetch(
        &self,
        request: String,
        progress: Arc<dyn InputProgressSink>,
    ) -> Result<String, String> {
        let allowed = AllowedFetchRequest::parse(&request).map_err(|e| e.to_string())?;
        let request = allowed.get_canonical_fetch_request_json();
        let store_path = allowed
            .store_path()
            .filter(|_| cache_fully_answers_request(&request))
            .map(str::to_owned);
        let archive_url = allowed.public_tar_archive_url();
        let fetch = self
            .in_flight
            .lock()
            .entry(request.clone())
            .or_insert_with(|| {
                let direct = self.downloader.clone().zip(archive_url);
                fetch_input(self.reporter, request, store_path, direct, progress)
                    .boxed()
                    .shared()
            })
            .clone();
        fetch.await
    }
}

#[async_trait]
impl EvalDependencies for InputSource<'_> {
    async fn build_imports(
        &self,
        derived_paths: Vec<String>,
        attribute_path: Vec<String>,
    ) -> Result<(), String> {
        RefuseDependencies("an input update")
            .build_imports(derived_paths, attribute_path)
            .await
    }

    async fn fetch_input(&self, request: String) -> Result<String, String> {
        self.fetch(request, Arc::new(NoProgress)).await
    }
}

async fn fetch_input(
    reporter: &dyn JobReporter,
    request: String,
    store_path: Option<String>,
    direct: Option<(Arc<LockedInputDownloader<'_>>, String)>,
    progress: Arc<dyn InputProgressSink>,
) -> Result<String, String> {
    if let Some(path) = store_path {
        let answer = serde_json::json!({ "storePath": path }).to_string();
        if in_cache(reporter, &path).await
            && reporter
                .pull_paths(vec![path.clone()], Arc::clone(&progress))
                .await
                .is_ok()
        {
            return Ok(answer);
        }
        if let Some((downloader, url)) = direct {
            match downloader
                .download_and_add_to_store(&url, &path, &*progress)
                .await
            {
                Ok(()) => return Ok(answer),
                Err(error) => {
                    debug!(%path, error = %format!("{error:#}"), "the server fetches the input");
                }
            }
        }
    }

    let outcome = reporter
        .request_input(request, Arc::clone(&progress))
        .await
        .map_err(|e| format!("input request failed: {e:#}"))?;
    match outcome {
        InputOutcome::Fetched { response } => {
            let fetched = store_path_of(&response)?
                .ok_or_else(|| "the fetch answer names no store path".to_owned())?;
            reporter
                .pull_paths(vec![fetched.clone()], progress)
                .await
                .map_err(|e| format!("pulling the fetched input {fetched} failed: {e:#}"))?;
            Ok(response)
        }
        InputOutcome::Failed { message } | InputOutcome::Unplaced { message } => Err(message),
    }
}

fn cache_fully_answers_request(request: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(request).is_ok_and(|request| {
        request["builtin"] != "fetchTree"
            || request["args"]["type"] == "file"
            || !request["args"]["lastModified"].is_null()
    })
}

async fn in_cache(reporter: &dyn JobReporter, path: &str) -> bool {
    reporter
        .query_cache(vec![path.to_owned()], QueryMode::Pull)
        .await
        .is_ok_and(|cached| cached.iter().any(|c| c.cached && c.path == path))
}

fn store_path_of(json: &str) -> Result<Option<String>, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("malformed input request: {e}"))?;
    Ok(value["storePath"].as_str().map(str::to_owned))
}

async fn import_derivation(
    imports: Imports<'_>,
    drv_path: String,
) -> Result<Vec<Realisation>, String> {
    let drv = read_drv(imports.drv_reader, &drv_path).await?;
    let attr = Imports::import_attr(&mut imports.names.lock(), &drv.system, &drv_path);
    let root = Root {
        drv_path: drv_path.clone(),
        attr,
        ifd: true,
        licenses: vec![],
        exec: None,
    };
    let mut abort = imports.abort.clone();
    walk_and_publish(&imports, vec![root], &mut abort)
        .await
        .map_err(|e| format!("recording import '{drv_path}' failed: {e:#}"))?;

    let outcome = imports
        .reporter
        .request_import(vec![drv_path.clone()])
        .await
        .map_err(|e| format!("import request for '{drv_path}' failed: {e:#}"))?;
    match outcome {
        ImportOutcome::Completed { realisations } => {
            pull_outputs(imports.reporter, &drv_path, &drv, realisations).await
        }
        ImportOutcome::Failed {
            drv_path, status, ..
        } => Err(format!(
            "import from derivation '{}' failed: {status}",
            hash_and_name(&drv_path).1
        )),
        ImportOutcome::Unknown { drv_path } => {
            Err(format!("the server does not know import '{drv_path}'"))
        }
    }
}

async fn pull_outputs(
    reporter: &dyn JobReporter,
    drv_path: &str,
    drv: &Derivation,
    realisations: Vec<Realisation>,
) -> Result<Vec<Realisation>, String> {
    let mut outputs = input_addressed_outputs(drv_path, drv);
    reporter
        .pull_paths(
            outputs
                .iter()
                .chain(&realisations)
                .map(|o| o.path.clone())
                .collect(),
            Arc::new(NoProgress),
        )
        .await
        .map_err(|e| format!("pulling the outputs of import '{drv_path}' failed: {e:#}"))?;
    if !realisations.is_empty() {
        reporter
            .register_realisations(realisations.clone())
            .await
            .map_err(|e| format!("registering the outputs of import '{drv_path}' failed: {e:#}"))?;
    }

    outputs.extend(realisations);
    Ok(outputs)
}

async fn read_drv(drv_reader: &dyn DrvReader, drv_path: &str) -> Result<Derivation, String> {
    let bytes = drv_reader
        .read_drv(drv_path)
        .await
        .map_err(|e| format!("cannot read import '{drv_path}': {e:#}"))?;
    parse_drv(&bytes).map_err(|e| format!("cannot parse import '{drv_path}': {e:#}"))
}

fn input_addressed_outputs(drv_path: &str, drv: &Derivation) -> Vec<Realisation> {
    drv.outputs
        .iter()
        .filter(|o| !o.path.is_empty())
        .map(|o| Realisation {
            drv_path: drv_path.to_owned(),
            output: o.name.clone(),
            path: o.path.clone(),
        })
        .collect()
}

fn hash_and_name(drv_path: &str) -> (&str, &str) {
    let base = strip_store_prefix(drv_path);
    let base = base.strip_suffix(".drv").unwrap_or(base);
    base.split_once('-').unwrap_or(("", base))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_test_support::prelude::*;
    use gradient_wire::traits::WorkerStore as _;

    const SOURCE_A: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source.drv";
    const SOURCE_B: &str = "/nix/store/cccccccccccccccccccccccccccccccc-source.drv";

    fn drv_text(out: &str) -> Vec<u8> {
        format!(
            r#"Derive([("out","{out}","","")],[],[],"x86_64-linux","/bin/sh",[],[("name","source")])"#
        )
        .into_bytes()
    }

    fn reader() -> FakeDrvReader {
        FakeDrvReader::new()
            .with_drv(
                SOURCE_A,
                drv_text("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-source"),
            )
            .with_drv(
                SOURCE_B,
                drv_text("/nix/store/dddddddddddddddddddddddddddddddd-source"),
            )
    }

    fn import_requests(reporter: &RecordingJobReporter) -> Vec<Vec<String>> {
        reporter
            .events()
            .into_iter()
            .filter_map(|e| match e {
                ReportedEvent::ImportRequested { drv_paths } => Some(drv_paths),
                _ => None,
            })
            .collect()
    }

    fn failed(drv_path: &str) -> ImportOutcome {
        ImportOutcome::Failed {
            drv_path: drv_path.into(),
            build_id: "b-1".into(),
            status: "its build failed".into(),
        }
    }

    struct UnansweredDrvReader;

    #[async_trait]
    impl DrvReader for UnansweredDrvReader {
        async fn read_drv(&self, _store_path: &str) -> anyhow::Result<Vec<u8>> {
            std::future::pending().await
        }
    }

    #[test]
    fn an_abandoned_import_ends_with_its_evaluation() {
        let reporter = RecordingJobReporter::new();
        let imports = Imports::new(&reporter, &UnansweredDrvReader, AbortSignal::never());
        let held_by_running_imports = Arc::downgrade(&imports.names);
        let builder = EvalDependencySource::new(imports);

        let answer = builder
            .build_imports(vec![format!("{SOURCE_A}^out")], vec![])
            .now_or_never();
        assert!(answer.is_none(), "{answer:?}");
        drop(builder);

        assert!(held_by_running_imports.upgrade().is_none());
    }

    #[tokio::test]
    async fn concurrent_requests_for_a_path_share_the_result() {
        let reporter = RecordingJobReporter::new().with_import_outcome(SOURCE_A, failed(SOURCE_A));
        let reader = reader();
        let builder =
            EvalDependencySource::new(Imports::new(&reporter, &reader, AbortSignal::never()));

        let (first, second) = tokio::join!(
            builder.build_imports(vec![format!("{SOURCE_A}^out")], vec![]),
            builder.build_imports(vec![format!("{SOURCE_A}^*")], vec![]),
        );

        assert!(first.is_err(), "{first:?}");
        assert_eq!(first, second);
        assert_eq!(import_requests(&reporter), vec![vec![SOURCE_A.to_string()]]);
    }

    #[tokio::test]
    async fn a_completed_import_pulls_its_outputs() {
        let reporter = RecordingJobReporter::new();
        let reader = reader();
        let builder =
            EvalDependencySource::new(Imports::new(&reporter, &reader, AbortSignal::never()));

        builder
            .build_imports(vec![format!("{SOURCE_A}^out")], vec![])
            .await
            .expect("a completed import");

        let events = reporter.events();
        let recorded = events
            .iter()
            .position(|e| {
                matches!(e, ReportedEvent::EvalResult { derivations, .. }
                if derivations.iter().any(|d| d.drv_path == SOURCE_A
                    && d.attr == "other.x86_64-linux.source" && d.ifd))
            })
            .expect("the import is recorded as an imported entry point");
        let requested = events
            .iter()
            .position(|e| matches!(e, ReportedEvent::ImportRequested { .. }))
            .expect("an import request");
        let pulled = events
            .iter()
            .position(|e| {
                matches!(e, ReportedEvent::PathsPulled { paths }
                if paths == &["/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-source".to_string()])
            })
            .expect("the outputs are pulled");
        assert!(recorded < requested && requested < pulled, "{events:?}");
    }

    #[tokio::test]
    async fn a_failed_import_names_the_derivation_and_the_reason() {
        let reporter = RecordingJobReporter::new().with_import_outcome(SOURCE_A, failed(SOURCE_A));
        let reader = reader();
        let builder =
            EvalDependencySource::new(Imports::new(&reporter, &reader, AbortSignal::never()));

        let built = builder
            .build_imports(vec![format!("{SOURCE_A}^out")], vec![])
            .await;

        assert_eq!(
            built,
            Err("import from derivation 'source' failed: its build failed".to_string())
        );
        assert!(
            !reporter
                .events()
                .iter()
                .any(|e| matches!(e, ReportedEvent::PathsPulled { .. })),
            "a failed import pulls nothing"
        );
    }

    #[tokio::test]
    async fn a_repeated_name_gets_a_hash_suffix() {
        let reporter = RecordingJobReporter::new();
        let reader = reader();
        let builder =
            EvalDependencySource::new(Imports::new(&reporter, &reader, AbortSignal::never()));

        builder
            .build_imports(
                vec![format!("{SOURCE_A}^out"), format!("{SOURCE_B}^out")],
                vec![],
            )
            .await
            .expect("both imports complete");

        let mut attrs: Vec<String> = reporter
            .all_eval_derivations()
            .into_iter()
            .filter(|d| d.ifd)
            .map(|d| d.attr)
            .collect();
        attrs.sort_unstable();
        assert_eq!(
            attrs,
            vec![
                "other.x86_64-linux.source".to_string(),
                "other.x86_64-linux.source-cccccccc".to_string(),
            ]
        );
    }

    #[test]
    fn import_attr_strips_hash_and_drv() {
        let mut names = HashMap::new();
        let drv = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello-2.12.drv";

        assert_eq!(
            Imports::import_attr(&mut names, "aarch64-linux", drv),
            "other.aarch64-linux.hello-2.12"
        );
        assert_eq!(
            Imports::import_attr(&mut names, "aarch64-linux", drv),
            "other.aarch64-linux.hello-2.12",
            "the same derivation keeps its attribute"
        );
    }

    const INPUT: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-source";

    fn request() -> String {
        format!(
            r#"{{"builtin":"fetchTree","args":{{"lastModified":7,"type":"tarball","url":"https://example.com/x.tar.gz"}},"storePath":"{INPUT}"}}"#
        )
    }

    #[tokio::test]
    async fn a_cached_tree_without_its_modification_time_is_fetched() {
        let reporter = RecordingJobReporter::new()
            .with_cached_paths(vec![INPUT.into()])
            .with_input_outcome(INPUT, fetched());
        let reader = reader();
        let source =
            EvalDependencySource::new(Imports::new(&reporter, &reader, AbortSignal::never()));
        let request = request().replace(r#""lastModified":7,"#, "");

        let answer = source.fetch_input(request.clone()).await;

        assert!(answer.is_ok_and(|answer| answer.contains("attrs")));
        assert_eq!(reporter.input_requests(), vec![request]);
    }

    fn fetched() -> InputOutcome {
        InputOutcome::Fetched {
            response: format!(r#"{{"storePath":"{INPUT}","attrs":{{"type":"tarball"}}}}"#),
        }
    }

    fn pulled(reporter: &RecordingJobReporter) -> Vec<Vec<String>> {
        reporter
            .events()
            .into_iter()
            .filter_map(|e| match e {
                ReportedEvent::PathsPulled { paths } => Some(paths),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn an_input_in_the_cache_is_pulled_without_a_fetch() {
        let reporter = RecordingJobReporter::new().with_cached_paths(vec![INPUT.into()]);
        let reader = reader();
        let source =
            EvalDependencySource::new(Imports::new(&reporter, &reader, AbortSignal::never()));

        let answer = source.fetch_input(request()).await;

        assert_eq!(answer, Ok(format!(r#"{{"storePath":"{INPUT}"}}"#)));
        assert_eq!(pulled(&reporter), vec![vec![INPUT.to_owned()]]);
        assert!(reporter.input_requests().is_empty(), "no InputRequest");
    }

    #[tokio::test]
    async fn a_hook_request_for_a_host_file_is_refused_without_an_input_request() {
        let reporter = RecordingJobReporter::new();
        let reader = reader();
        let source =
            EvalDependencySource::new(Imports::new(&reporter, &reader, AbortSignal::never()));

        let answer = source
            .fetch_input(r#"{"builtin":"fetchurl","args":{"url":"file:///etc/passwd"}}"#.into())
            .await;

        assert!(answer.is_err(), "{answer:?}");
        assert!(reporter.input_requests().is_empty(), "no InputRequest");
        assert!(pulled(&reporter).is_empty());
    }

    #[tokio::test]
    async fn a_missing_input_is_fetched_through_the_server_and_pulled() {
        let reporter = RecordingJobReporter::new().with_input_outcome(INPUT, fetched());
        let reader = reader();
        let source =
            EvalDependencySource::new(Imports::new(&reporter, &reader, AbortSignal::never()));

        let answer = source.fetch_input(request()).await;

        let InputOutcome::Fetched { response } = fetched() else {
            unreachable!()
        };
        assert_eq!(answer, Ok(response));
        assert_eq!(reporter.input_requests(), vec![request()]);
        assert_eq!(pulled(&reporter), vec![vec![INPUT.to_owned()]]);
    }

    #[tokio::test]
    async fn a_failed_input_is_not_requested_twice() {
        let reporter = RecordingJobReporter::new().with_input_outcome(
            INPUT,
            InputOutcome::Failed {
                message: "HTTP error 404".into(),
            },
        );
        let reader = reader();
        let source =
            EvalDependencySource::new(Imports::new(&reporter, &reader, AbortSignal::never()));

        let first = source.fetch_input(request()).await;
        let second = source.fetch_input(request()).await;

        assert_eq!(first, Err("HTTP error 404".to_owned()));
        assert_eq!(second, first);
        assert_eq!(reporter.input_requests().len(), 1);
    }

    fn input_archive() -> Vec<u8> {
        let mut archive = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(5);
        archive
            .append_data(&mut header, "repo-abc/README", &b"hello"[..])
            .unwrap();
        archive.into_inner().unwrap()
    }

    fn store_path_of_input_archive() -> String {
        let nar = nix_nar_with_one_file("README", b"hello");
        gradient_test_support::fakes::worker_store::fake_nar_path("source", &nar)
    }

    fn nix_nar_with_one_file(name: &str, contents: &[u8]) -> Vec<u8> {
        let mut nar = Vec::new();
        for token in [
            &b"nix-archive-1"[..],
            b"(",
            b"type",
            b"directory",
            b"entry",
            b"(",
            b"name",
            name.as_bytes(),
            b"node",
            b"(",
            b"type",
            b"regular",
            b"contents",
            contents,
            b")",
            b")",
            b")",
        ] {
            gradient_sources::nar_writer::string(&mut nar, token).unwrap();
        }
        nar
    }

    async fn host_with(response: wiremock::ResponseTemplate) -> wiremock::MockServer {
        let host = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(response)
            .mount(&host)
            .await;
        host
    }

    async fn fetch_locked_archive(
        reporter: &RecordingJobReporter,
        store: &FakeWorkerStore,
        host: &wiremock::MockServer,
        attributes: serde_json::Value,
        store_path: &str,
    ) -> Result<String, String> {
        let loopback = gradient_util::http_validation::UserUrlDestinationAllowlist::parse(&[
            "127.0.0.0/8".to_owned(),
        ])
        .unwrap();
        let client = gradient_util::http::HttpClientForUserSuppliedUrls::new(loopback).unwrap();
        let mut args = serde_json::json!({
            "type": "tarball", "url": format!("{}/source.tar", host.uri()),
        });
        args.as_object_mut()
            .unwrap()
            .extend(attributes.as_object().unwrap().clone());
        let request = serde_json::json!({
            "builtin": "fetchTree", "args": args, "storePath": store_path,
        });
        InputSource::new(reporter)
            .with_downloader(Some(LockedInputDownloader::new(store, &client)))
            .fetch(request.to_string(), Arc::new(NoProgress))
            .await
    }

    #[tokio::test]
    async fn a_locked_archive_is_downloaded_without_a_request_to_the_server() {
        let reporter = RecordingJobReporter::new();
        let store = FakeWorkerStore::new();
        let host =
            host_with(wiremock::ResponseTemplate::new(200).set_body_bytes(input_archive())).await;
        let path = store_path_of_input_archive();

        let answer = fetch_locked_archive(
            &reporter,
            &store,
            &host,
            serde_json::json!({"lastModified": 1}),
            &path,
        )
        .await;

        assert_eq!(
            answer,
            Ok(serde_json::json!({ "storePath": path }).to_string())
        );
        assert!(store.has_path(&path).await.unwrap());
        assert!(reporter.input_requests().is_empty());
    }

    #[tokio::test]
    async fn an_archive_that_cannot_be_used_is_fetched_through_the_server() {
        let archive = || wiremock::ResponseTemplate::new(200).set_body_bytes(input_archive());
        for (response, attributes) in [
            (
                wiremock::ResponseTemplate::new(404),
                serde_json::json!({"lastModified": 1}),
            ),
            (
                wiremock::ResponseTemplate::new(200).set_body_string("<html>sign in</html>"),
                serde_json::json!({"lastModified": 1}),
            ),
            (archive(), serde_json::json!({"lastModified": 1})),
            (archive(), serde_json::json!({})),
        ] {
            let reporter = RecordingJobReporter::new().with_input_outcome(INPUT, fetched());
            let host = host_with(response).await;

            let answer =
                fetch_locked_archive(&reporter, &FakeWorkerStore::new(), &host, attributes, INPUT)
                    .await;

            let InputOutcome::Fetched { response } = fetched() else {
                unreachable!()
            };
            assert_eq!(answer, Ok(response));
            assert_eq!(reporter.input_requests().len(), 1);
            assert_eq!(pulled(&reporter), vec![vec![INPUT.to_owned()]]);
        }
    }
}
