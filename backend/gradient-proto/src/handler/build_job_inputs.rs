/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use futures::StreamExt as _;
use gradient_db::WorkerDb;
use gradient_db::scheduling::build_input_closure::ClosureQueryRow;
use gradient_entity::store_path::STORE_DIR;
use gradient_graph::read_derivation_from_trusted_nar::{
    TrustedDerivationFiles, VerifiedDerivationCache,
};
use gradient_scheduler::missing_download_paths::stored_store_path_to_bloom_filter_probe_words;
use gradient_types::StorePathMapper;
use gradient_types::ids::{DerivationBuildId, ProjectId};
use gradient_wire::codec::Proto;
use gradient_wire::messages::{MAX_PROTO_BATCH_BYTES, PROTO_VERSIONS};
use gradient_wire::types::{BuildSpec, CachedPath, InlineDrvFile};

use super::SessionHandles;
use super::cache::{SharedBuildRequest, query_local_cache_entries_for_builds};
use super::dispatch::record_step_duration_ms;
use super::store_paths::project_mapper;

const LIST_LENGTH_PREFIX_BYTES: usize = 16;
const CONCURRENT_DRV_FILE_READS: usize = 16;

pub(super) struct BuildJobToFill<'a> {
    pub(super) project: ProjectId,
    pub(super) derivation_build: DerivationBuildId,
    pub(super) spec: &'a mut BuildSpec,
    pub(super) job_bytes: usize,
    pub(super) rows: Vec<ClosureQueryRow>,
}

pub(super) async fn fill_build_jobs_from_closures(
    handles: &SessionHandles,
    jobs: Vec<BuildJobToFill<'_>>,
) -> anyhow::Result<HashMap<DerivationBuildId, Vec<[u64; 2]>>> {
    let started = Instant::now();
    let mappers = mappers_by_project(handles, &jobs).await;
    let jobs: Vec<_> = jobs
        .into_iter()
        .filter(|job| mappers.contains_key(&job.project))
        .collect();
    let drv_files = trusted_derivation_files_by_project(handles, &mappers, &jobs).await?;
    let mut cached = query_local_cache_entries_for_builds(handles, &cache_requests(&jobs)).await?;
    record_step_duration_ms("closure", started);
    let started = Instant::now();
    let mut batch_bytes_left = MAX_PROTO_BATCH_BYTES;
    let mut build_probe_words = HashMap::new();
    for job in jobs {
        let files = &drv_files[&job.project];
        let mapper = &mappers[&job.project];
        let derivation_build = job.derivation_build;
        let paths = cached.remove(&derivation_build).unwrap_or_default();
        let (job_bytes, drv_probe_words) = fill_build_job(
            job,
            files,
            mapper,
            &handles.verified_drv_cache,
            paths,
            batch_bytes_left,
        )
        .await;
        batch_bytes_left -= job_bytes;
        build_probe_words.insert(derivation_build, drv_probe_words);
    }
    record_step_duration_ms("fill", started);
    Ok(build_probe_words)
}

pub(super) async fn mappers_by_project(
    handles: &SessionHandles,
    jobs: &[BuildJobToFill<'_>],
) -> HashMap<ProjectId, StorePathMapper> {
    let projects: HashSet<ProjectId> = jobs.iter().map(|job| job.project).collect();
    let mut mappers = HashMap::new();
    for project in projects {
        if let Some(mapper) = project_mapper(&handles.db, project).await {
            mappers.insert(project, mapper);
        }
    }
    mappers
}

async fn trusted_derivation_files_by_project<'a>(
    handles: &'a SessionHandles,
    mappers: &'a HashMap<ProjectId, StorePathMapper>,
    jobs: &[BuildJobToFill<'_>],
) -> anyhow::Result<HashMap<ProjectId, TrustedDerivationFiles<'a, WorkerDb>>> {
    let mut files = HashMap::new();
    for (project, mapper) in mappers {
        let drv_paths: HashSet<String> = jobs
            .iter()
            .filter(|job| job.project == *project)
            .flat_map(|job| {
                std::iter::once(job.spec.drv_path.clone()).chain(input_drv_paths(&job.rows))
            })
            .collect();
        let project_files = TrustedDerivationFiles::lookup_trusted_copies(
            &handles.db.worker_db,
            &handles.db.storage.nar_storage,
            mapper,
            *project,
            &drv_paths.into_iter().collect::<Vec<_>>(),
        )
        .await?;
        files.insert(*project, project_files);
    }
    Ok(files)
}

fn cache_requests(jobs: &[BuildJobToFill<'_>]) -> Vec<SharedBuildRequest> {
    jobs.iter()
        .map(|job| SharedBuildRequest {
            derivation_build: job.derivation_build,
            project: job.project,
            paths: job
                .rows
                .iter()
                .filter(|row| row.derivation.is_none())
                .map(stored_store_path)
                .collect(),
        })
        .collect()
}

async fn fill_build_job(
    job: BuildJobToFill<'_>,
    files: &TrustedDerivationFiles<'_, WorkerDb>,
    mapper: &StorePathMapper,
    cache: &VerifiedDerivationCache,
    cached: Vec<CachedPath>,
    batch_bytes_left: usize,
) -> (usize, Vec<[u64; 2]>) {
    let job_bytes = job.job_bytes.saturating_add(LIST_LENGTH_PREFIX_BYTES);
    let share = batch_bytes_left.min(MAX_PROTO_BATCH_BYTES.saturating_sub(job_bytes));
    let mut drv_budget = MessageBytesRemaining(share / 2);
    let spec = job.spec;
    let Ok(Some(own)) = files
        .read_verified_derivation_bytes(&spec.drv_path, cache)
        .await
    else {
        return (0, Vec::new());
    };
    let own = own.to_vec();
    if !drv_budget.take_if_fits(&own) {
        return (0, Vec::new());
    }
    spec.drv_bytes = Some(own);
    let (inline, mut drv_probe_words) =
        input_drv_files(files, cache, &job.rows, &mut drv_budget).await;
    spec.missing_drv_files = inline;
    drv_probe_words.extend(stored_store_path_to_bloom_filter_probe_words(
        Some(mapper),
        &spec.drv_path,
    ));

    let mut path_budget = MessageBytesRemaining(share - share / 2 + drv_budget.0);
    spec.missing_input_paths = cached
        .into_iter()
        .take_while(|entry| path_budget.take_if_fits(entry))
        .collect();
    (share - path_budget.0, drv_probe_words)
}

async fn input_drv_files(
    files: &TrustedDerivationFiles<'_, WorkerDb>,
    cache: &VerifiedDerivationCache,
    rows: &[ClosureQueryRow],
    budget: &mut MessageBytesRemaining,
) -> (Vec<InlineDrvFile>, Vec<[u64; 2]>) {
    let input_drv_paths_with_probes: Vec<_> = derivation_rows(rows)
        .map(|row| (stored_store_path(row), row.bloom_probe_words))
        .collect();
    let mut reads = futures::stream::iter(input_drv_paths_with_probes)
        .map(|(path, words)| async move {
            let bytes = files.read_verified_derivation_bytes(&path, cache).await;
            (path, words, bytes)
        })
        .buffered(CONCURRENT_DRV_FILE_READS);
    let mut inline = Vec::new();
    let mut drv_probe_words = Vec::new();
    while let Some((path, words, Ok(Some(bytes)))) = reads.next().await {
        let file = InlineDrvFile {
            path,
            drv_bytes: bytes.to_vec(),
        };
        if !budget.take_if_fits(&file) {
            break;
        }
        inline.push(file);
        drv_probe_words.extend(words);
    }
    (inline, drv_probe_words)
}

fn derivation_rows(rows: &[ClosureQueryRow]) -> impl Iterator<Item = &ClosureQueryRow> {
    rows.iter().filter(|row| row.derivation.is_some())
}

fn input_drv_paths(rows: &[ClosureQueryRow]) -> impl Iterator<Item = String> + '_ {
    derivation_rows(rows).map(stored_store_path)
}

fn stored_store_path(row: &ClosureQueryRow) -> String {
    format!("{STORE_DIR}/{}-{}", row.hash, row.name)
}

pub(super) fn encoded_size<T: Proto>(value: &T) -> usize {
    value
        .encoded_size(*PROTO_VERSIONS.end())
        .unwrap_or(usize::MAX)
}

struct MessageBytesRemaining(usize);

impl MessageBytesRemaining {
    fn take_if_fits<T: Proto>(&mut self, item: &T) -> bool {
        match self.0.checked_sub(encoded_size(item)) {
            Some(left) => {
                self.0 = left;
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handler::stored_paths::hash_part_from_store_path;
    use gradient_db::scheduling::build_input_closure::input_closure_rows_after_commit;
    use gradient_db::scheduling::dependency_graph::DependencyGraph;
    use gradient_db::scheduling::dependency_graph_load::load_in_flight_evaluations;
    use gradient_entity::derivation_build::BuildStatus;
    use gradient_entity::evaluation::EvaluationStatus;
    use gradient_entity::project_cache::CacheSubscriptionMode;
    use gradient_fixtures::rows::project_cache_link;
    use gradient_fixtures::shape::shape;
    use gradient_test_support::derivation_file_from_reported_facts::DerivationFileFromReportedFacts;
    use gradient_test_support::state::TestState;
    use gradient_types::ids::{CacheId, DerivationId, EvaluationId, ProjectCacheId};
    use gradient_wire::types::{
        BuildJob, BuildRequirement, BuildSpec, DerivationOutput, DiscoveredDerivation,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BuildOfAOnB {
        a: DerivationFileFromReportedFacts,
        b: DerivationFileFromReportedFacts,
    }

    fn derivation_file(
        name: &str,
        dependencies: &[&DerivationFileFromReportedFacts],
    ) -> DerivationFileFromReportedFacts {
        let placeholder = "0".repeat(32);
        DerivationFileFromReportedFacts::from_reported_derivation_facts(&DiscoveredDerivation {
            drv_path: format!("/nix/store/{placeholder}-{name}.drv"),
            outputs: vec![DerivationOutput {
                name: "out".into(),
                path: format!("/nix/store/{placeholder}-{name}"),
            }],
            dependencies: dependencies
                .iter()
                .map(|dependency| dependency.derivation.drv_path.clone())
                .collect(),
            architecture: "x86_64-linux".into(),
            ..Default::default()
        })
    }

    fn output_hash(file: &DerivationFileFromReportedFacts) -> String {
        hash_part_from_store_path(&file.derivation.outputs[0].path)
    }

    async fn rows_from_memory(
        db: &gradient_fixtures::database::TestDatabase,
        builds: &[DerivationId],
    ) -> Vec<ClosureQueryRow> {
        let graph = DependencyGraph::default();
        load_in_flight_evaluations(&db.connection(), &graph)
            .await
            .unwrap();
        input_closure_rows_after_commit(&db.connection(), &graph, builds)
            .await
            .unwrap()
    }

    async fn store_drv_nars<'a>(
        nar_storage: &gradient_storage::NarStore,
        files: impl IntoIterator<Item = &'a DerivationFileFromReportedFacts>,
    ) {
        for file in files {
            let nar =
                zstd::encode_all(file.uncompressed_nar_archive_bytes().as_slice(), 0).unwrap();
            let hash = hash_part_from_store_path(&file.derivation.drv_path);
            nar_storage.put(&format!("{hash}-abc"), nar).await.unwrap();
        }
    }

    fn handles_on(
        db: &gradient_fixtures::database::TestDatabase,
        nar_storage: &gradient_storage::NarStore,
    ) -> (SessionHandles, Arc<AtomicUsize>) {
        let statements = Arc::new(AtomicUsize::new(0));
        let mut counted = db.connection();
        let counter = Arc::clone(&statements);
        counted.set_metric_callback(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        let state = TestState::new()
            .worker_db(counted.clone())
            .web_db(counted.clone())
            .cache_db(counted)
            .nar_storage(nar_storage.clone())
            .build();
        (SessionHandles::from_state(&state), statements)
    }

    async fn derivation_build_of(
        db: &gradient_fixtures::database::TestDatabase,
        derivation: DerivationId,
    ) -> DerivationBuildId {
        db.texts(&format!(
            "SELECT id::text FROM derivation_build WHERE derivation = '{derivation}'"
        ))
        .await[0]
            .parse()
            .map(DerivationBuildId::new)
            .unwrap()
    }

    struct BuildInputsFixture {
        db: gradient_fixtures::database::TestDatabase,
        _storage: tempfile::TempDir,
        nar_storage: gradient_storage::NarStore,
        handles: SessionHandles,
        statements: Arc<AtomicUsize>,
        builds: Vec<BuildOfAOnB>,
        project: ProjectId,
        untrusted_project_id: ProjectId,
        targets: Vec<(DerivationId, DerivationBuildId)>,
        rows: Vec<ClosureQueryRow>,
    }

    async fn make_build_job_inputs(count: usize) -> BuildInputsFixture {
        let builds: Vec<BuildOfAOnB> = (0..count)
            .map(|at| {
                let b = derivation_file(&format!("b{at}"), &[]);
                let a = derivation_file(&format!("a{at}"), &[&b]);
                BuildOfAOnB { a, b }
            })
            .collect();
        let evaluation = EvaluationId::now_v7();
        let untrusted_evaluation = EvaluationId::now_v7();
        let fixture = builds.iter().enumerate().fold(
            shape()
                .evaluation(evaluation)
                .evaluation_status(EvaluationStatus::Building)
                .into_cache(CacheId::now_v7()),
            |shape, (at, build)| {
                shape
                    .derivation(&build.a.derivation.drv_path)
                    .inputs_recorded()
                    .probed()
                    .drv_cached()
                    .entry_point(&format!("packages.x86_64-linux.a{at}"))
                    .job()
                    .output(&output_hash(&build.a))
                    .build_status(BuildStatus::Queued)
                    .depends_on(&build.b.derivation.drv_path)
                    .derivation(&build.b.derivation.drv_path)
                    .inputs_recorded()
                    .probed()
                    .drv_cached()
                    .output(&output_hash(&build.b))
                    .build_status(BuildStatus::Completed)
                    .cached_output(&build.b.derivation.drv_path)
            },
        );
        let db = fixture
            .evaluation(untrusted_evaluation)
            .projects_isolated(true)
            .into_database()
            .await;
        let project = db.project_of(evaluation).await;
        let untrusted_project_id = db.project_of(untrusted_evaluation).await;
        let storage = tempfile::TempDir::new().unwrap();
        let nar_storage = gradient_storage::NarStore::local(storage.path()).unwrap();
        store_drv_nars(
            &nar_storage,
            builds.iter().flat_map(|build| [&build.a, &build.b]),
        )
        .await;
        let (handles, statements) = handles_on(&db, &nar_storage);

        let mut targets = Vec::new();
        for build in &builds {
            let derivation: DerivationId = db.id_of(&build.a.derivation.drv_path).await;
            targets.push((derivation, derivation_build_of(&db, derivation).await));
        }
        let derivations: Vec<DerivationId> = targets.iter().map(|(id, _)| *id).collect();
        let rows = rows_from_memory(&db, &derivations).await;
        assert!(rows.iter().any(|row| row.bloom_probe_words.is_some()));
        BuildInputsFixture {
            db,
            _storage: storage,
            nar_storage,
            handles,
            statements,
            builds,
            project,
            untrusted_project_id,
            targets,
            rows,
        }
    }

    impl BuildInputsFixture {
        async fn create_filled_build_jobs(&self, project: ProjectId) -> Vec<BuildJob> {
            let mut jobs: Vec<BuildJob> = self
                .builds
                .iter()
                .map(|build| BuildJob {
                    build: BuildSpec {
                        drv_path: build.a.derivation.drv_path.clone(),
                        ..Default::default()
                    },
                    requirement: BuildRequirement::default(),
                })
                .collect();
            let to_fill = jobs
                .iter_mut()
                .zip(&self.targets)
                .map(|(job, (derivation, derivation_build))| BuildJobToFill {
                    project,
                    derivation_build: *derivation_build,
                    job_bytes: encoded_size(&*job),
                    spec: &mut job.build,
                    rows: self
                        .rows
                        .iter()
                        .filter(|row| row.build == *derivation)
                        .cloned()
                        .collect(),
                })
                .collect();
            fill_build_jobs_from_closures(&self.handles, to_fill)
                .await
                .unwrap();
            jobs
        }
    }

    async fn statements_and_inputs_to_fill_builds(
        count: usize,
    ) -> (usize, Vec<(Vec<String>, Vec<String>)>) {
        let fixture = make_build_job_inputs(count).await;
        fixture.statements.store(0, Ordering::Relaxed);
        let jobs = fixture.create_filled_build_jobs(fixture.project).await;
        let count = fixture.statements.load(Ordering::Relaxed);

        let inputs = jobs
            .iter()
            .map(|job| {
                (
                    job.build
                        .missing_drv_files
                        .iter()
                        .map(|file| file.path.clone())
                        .collect(),
                    job.build
                        .missing_input_paths
                        .iter()
                        .map(|entry| entry.path.clone())
                        .collect(),
                )
            })
            .collect();
        fixture.db.finish().await;
        (count, inputs)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_job_takes_its_verified_drv_files_from_memory_not_from_storage() {
        let fixture = make_build_job_inputs(1).await;
        let first = fixture.create_filled_build_jobs(fixture.project).await;
        for file in fixture.builds.iter().flat_map(|build| [&build.a, &build.b]) {
            let hash = hash_part_from_store_path(&file.derivation.drv_path);
            fixture
                .nar_storage
                .delete(&format!("{hash}-abc"))
                .await
                .unwrap();
        }

        let second = fixture.create_filled_build_jobs(fixture.project).await;

        assert!(first[0].build.drv_bytes.is_some());
        assert_eq!(first[0].build.missing_drv_files.len(), 1);
        assert_eq!(second, first);
        fixture.db.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_project_without_a_trusted_copy_gets_no_drv_file_another_project_cached() {
        let fixture = make_build_job_inputs(1).await;
        let trusted = fixture.create_filled_build_jobs(fixture.project).await;

        let untrusted = fixture
            .create_filled_build_jobs(fixture.untrusted_project_id)
            .await;

        assert!(trusted[0].build.drv_bytes.is_some());
        assert_eq!(trusted[0].build.missing_drv_files.len(), 1);
        assert_eq!(untrusted[0].build.drv_bytes, None);
        assert!(untrusted[0].build.missing_drv_files.is_empty());
        fixture.db.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_build_job_gets_no_drv_text_withdrawn_from_the_only_cache_its_project_reads() {
        for withdrawn in [false, true] {
            let fixture = make_build_job_inputs(1).await;
            let connection = fixture.db.connection();
            let cache = fixture
                .db
                .rows::<gradient_entity::project_cache::Entity>()
                .await[0]
                .cache;
            gradient_db::rows::insert::<gradient_entity::project_cache::Entity, _>(
                &connection,
                project_cache_link(
                    ProjectCacheId::now_v7(),
                    fixture.untrusted_project_id,
                    cache,
                    CacheSubscriptionMode::ReadOnly,
                ),
            )
            .await
            .unwrap();
            let graph = gradient_graph::Graph::new();
            let state = TestState::new()
                .worker_db(connection.clone())
                .web_db(connection)
                .build();
            graph.spawn(state.db(), None, None).await.unwrap();
            for file in [&fixture.builds[0].a, &fixture.builds[0].b] {
                let hash = hash_part_from_store_path(&file.derivation.drv_path);
                let text = zstd::encode_all(file.text.as_slice(), 0).unwrap();
                fixture
                    .db
                    .replace_nar_with_derivation_text(&hash, &text, &[cache])
                    .await;
                if withdrawn {
                    graph
                        .demote(gradient_graph::Demotion::CacheClaim { cache, hash })
                        .await
                        .unwrap();
                }
            }

            let reporter = fixture.create_filled_build_jobs(fixture.project).await;
            let reader = fixture
                .create_filled_build_jobs(fixture.untrusted_project_id)
                .await;

            assert!(reporter[0].build.drv_bytes.is_some());
            assert_eq!(reporter[0].build.missing_drv_files.len(), 1);
            assert_eq!(reader[0].build.drv_bytes.is_some(), !withdrawn);
            assert_eq!(reader[0].build.missing_drv_files.is_empty(), withdrawn);
            fixture.db.finish().await;
        }
    }

    fn drv_lookup_hash_counts_on(
        db: &gradient_fixtures::database::TestDatabase,
        nar_storage: &gradient_storage::NarStore,
    ) -> (
        Arc<gradient_core::ServerState>,
        Arc<std::sync::Mutex<Vec<usize>>>,
    ) {
        let counts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&counts);
        let mut counted = db.connection();
        counted.set_metric_callback(move |info| {
            if !info.statement.sql.contains("SELECT chosen.*") {
                return;
            }
            let hashes = info
                .statement
                .values
                .iter()
                .flat_map(|values| &values.0)
                .find_map(|value| match value {
                    sea_orm::Value::Array(_, Some(items)) => Some(items.len()),
                    _ => None,
                });
            recorded.lock().unwrap().extend(hashes);
        });
        let state = TestState::new()
            .worker_db(counted.clone())
            .web_db(counted.clone())
            .cache_db(counted)
            .nar_storage(nar_storage.clone())
            .build();
        (state, counts)
    }

    async fn register_worker_without_store_filter(scheduler: &gradient_scheduler::Scheduler) {
        let (port, _) = tokio::sync::mpsc::unbounded_channel();
        scheduler
            .register_worker(
                "w1",
                gradient_wire::types::GradientCapabilities::default(),
                gradient_pool::ProjectAccess::AllProjects,
                Arc::new(port),
                gradient_scheduler::ConnectionFacts {
                    reclaims_jobs: false,
                    protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                    ..Default::default()
                },
                tokio::sync::mpsc::unbounded_channel().0,
            )
            .await
            .expect("the worker registers");
    }

    async fn fill_one_job_for_worker(
        scheduler: &gradient_scheduler::Scheduler,
        handles: &SessionHandles,
        project: ProjectId,
        file: &DerivationFileFromReportedFacts,
        (derivation, derivation_build): (DerivationId, DerivationBuildId),
        rows: &[ClosureQueryRow],
    ) -> (BuildJob, Vec<[u64; 2]>) {
        let rows = rows
            .iter()
            .filter(|row| row.build == derivation)
            .cloned()
            .collect();
        let rows = scheduler
            .missing_input_closure_rows("w1", rows, &HashMap::from([(derivation, project)]))
            .await;
        let mut job = BuildJob {
            build: BuildSpec {
                drv_path: file.derivation.drv_path.clone(),
                ..Default::default()
            },
            requirement: BuildRequirement::default(),
        };
        let to_fill = BuildJobToFill {
            project,
            derivation_build,
            job_bytes: encoded_size(&job),
            spec: &mut job.build,
            rows,
        };
        let mut words = fill_build_jobs_from_closures(handles, vec![to_fill])
            .await
            .unwrap();
        let words = words.remove(&derivation_build).unwrap_or_default();
        (job, words)
    }

    async fn fill_jobs_and_count_drv_hashes(
        stage_of_first_job: Option<gradient_wire::types::BuildStage>,
    ) -> (BuildJob, BuildJob, String, Vec<usize>) {
        let shared: Vec<_> = (0..50)
            .map(|at| derivation_file(&format!("shared{at}"), &[]))
            .collect();
        let only_b = derivation_file("only-b", &[]);
        let a = derivation_file("a", &shared.iter().collect::<Vec<_>>());
        let b = derivation_file("b", &shared.iter().chain([&only_b]).collect::<Vec<_>>());
        let evaluation = EvaluationId::now_v7();
        let with_dependencies = shared.iter().chain([&only_b]).fold(
            shape()
                .evaluation(evaluation)
                .evaluation_status(EvaluationStatus::Building)
                .into_cache(CacheId::now_v7()),
            |shape, dependency| {
                shape
                    .derivation(&dependency.derivation.drv_path)
                    .inputs_recorded()
                    .probed()
                    .drv_cached()
                    .output(&output_hash(dependency))
                    .build_status(BuildStatus::Completed)
                    .cached_output(&dependency.derivation.drv_path)
            },
        );
        let fixture =
            [("a", &a), ("b", &b)]
                .into_iter()
                .fold(with_dependencies, |shape, (name, target)| {
                    let shape = shape
                        .derivation(&target.derivation.drv_path)
                        .inputs_recorded()
                        .probed()
                        .drv_cached()
                        .entry_point(&format!("packages.x86_64-linux.{name}"))
                        .job()
                        .output(&output_hash(target))
                        .build_status(BuildStatus::Queued);
                    shared.iter().fold(shape, |shape, dependency| {
                        shape.depends_on(&dependency.derivation.drv_path)
                    })
                });
        let fixture = fixture
            .derivation(&b.derivation.drv_path)
            .depends_on(&only_b.derivation.drv_path);
        let db = fixture.into_database().await;
        let project = db.project_of(evaluation).await;
        let storage = tempfile::TempDir::new().unwrap();
        let nar_storage = gradient_storage::NarStore::local(storage.path()).unwrap();
        store_drv_nars(&nar_storage, shared.iter().chain([&only_b, &a, &b])).await;
        let (state, lookup_hash_counts) = drv_lookup_hash_counts_on(&db, &nar_storage);
        let handles = SessionHandles::from_state(&state);
        let scheduler = gradient_scheduler::Scheduler::new(Arc::clone(&state));
        scheduler.spawn_core(None).await.expect("core actor");
        register_worker_without_store_filter(&scheduler).await;
        let mut targets = Vec::new();
        for file in [&a, &b] {
            let derivation: DerivationId = db.id_of(&file.derivation.drv_path).await;
            targets.push((derivation, derivation_build_of(&db, derivation).await));
        }
        let rows = rows_from_memory(&db, &[targets[0].0, targets[1].0]).await;

        let (job_a, words_a) =
            fill_one_job_for_worker(&scheduler, &handles, project, &a, targets[0], &rows).await;
        if let Some(stage) = stage_of_first_job {
            scheduler
                .enter_build_stage("w1", "job-a", stage, words_a)
                .await;
        }
        lookup_hash_counts.lock().unwrap().clear();
        let (job_b, _) =
            fill_one_job_for_worker(&scheduler, &handles, project, &b, targets[1], &rows).await;
        let lookups = lookup_hash_counts.lock().unwrap().clone();
        db.finish().await;
        (job_a, job_b, only_b.derivation.drv_path.clone(), lookups)
    }

    fn missing_drv_paths(job: &BuildJob) -> Vec<String> {
        job.build
            .missing_drv_files
            .iter()
            .map(|file| file.path.clone())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_job_of_a_worker_past_prefetch_looks_up_only_new_drv_files() {
        let (job_a, job_b, only_b, lookups) =
            fill_jobs_and_count_drv_hashes(Some(gradient_wire::types::BuildStage::Build)).await;

        assert_eq!(job_a.build.missing_drv_files.len(), 50);
        assert_eq!(missing_drv_paths(&job_b), vec![only_b]);
        assert_eq!(lookups, vec![2]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_job_of_a_worker_before_its_stage_report_gets_every_drv_file() {
        for stage in [None, Some(gradient_wire::types::BuildStage::Prefetch)] {
            let (job_a, job_b, only_b, lookups) = fill_jobs_and_count_drv_hashes(stage).await;

            assert_eq!(job_b.build.missing_drv_files.len(), 51, "{stage:?}");
            assert!(missing_drv_paths(&job_b).contains(&only_b), "{stage:?}");
            assert!(
                missing_drv_paths(&job_a)
                    .iter()
                    .all(|path| missing_drv_paths(&job_b).contains(path)),
                "{stage:?}"
            );
            assert_eq!(lookups, vec![52], "{stage:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn filling_several_builds_runs_as_many_statements_as_filling_one() {
        let (one_build, _) = statements_and_inputs_to_fill_builds(1).await;
        let (three_builds, inputs) = statements_and_inputs_to_fill_builds(3).await;

        assert!(one_build > 0);
        assert_eq!(three_builds, one_build);
        for (at, (drv_files, paths)) in inputs.iter().enumerate() {
            let b = derivation_file(&format!("b{at}"), &[]);
            assert_eq!(drv_files, &vec![b.derivation.drv_path.clone()]);
            assert_eq!(paths, &vec![b.derivation.outputs[0].path.clone()]);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_closure_of_ten_thousand_derivations_is_proposed_in_full_and_cut_by_the_payload_budget()
     {
        let mut chain: Vec<DerivationFileFromReportedFacts> = Vec::new();
        for at in 0..=10_000 {
            let dependencies: Vec<&DerivationFileFromReportedFacts> =
                chain.last().into_iter().collect();
            let link = derivation_file(&format!("link{at}"), &dependencies);
            chain.push(link);
        }
        let evaluation = EvaluationId::now_v7();
        let fixture = chain.iter().enumerate().fold(
            shape()
                .evaluation(evaluation)
                .evaluation_status(EvaluationStatus::Building)
                .into_cache(CacheId::now_v7()),
            |shape, (at, link)| {
                let shape = shape
                    .derivation(&link.derivation.drv_path)
                    .inputs_recorded()
                    .probed()
                    .drv_cached()
                    .job()
                    .output(&output_hash(link))
                    .build_status(BuildStatus::Queued);
                match at.checked_sub(1) {
                    Some(previous) => shape.depends_on(&chain[previous].derivation.drv_path),
                    None => shape,
                }
            },
        );
        let db = fixture.into_database().await;
        let storage = tempfile::TempDir::new().unwrap();
        let nar_storage = gradient_storage::NarStore::local(storage.path()).unwrap();
        store_drv_nars(&nar_storage, &chain).await;
        let (handles, _) = handles_on(&db, &nar_storage);
        let root = chain.last().unwrap();
        let derivation = db.id_of(&root.derivation.drv_path).await;
        let mut job = BuildJob {
            build: BuildSpec {
                drv_path: root.derivation.drv_path.clone(),
                ..Default::default()
            },
            requirement: BuildRequirement::default(),
        };

        let rows = rows_from_memory(&db, &[derivation]).await;
        let proposed_drv_files = rows.iter().filter(|row| row.derivation.is_some()).count();
        let to_fill = BuildJobToFill {
            project: db.project_of(evaluation).await,
            derivation_build: derivation_build_of(&db, derivation).await,
            job_bytes: encoded_size(&job),
            spec: &mut job.build,
            rows,
        };
        fill_build_jobs_from_closures(&handles, vec![to_fill])
            .await
            .unwrap();

        assert_eq!(proposed_drv_files, 10_000);
        assert!(job.build.drv_bytes.is_some());
        let sent_drv_files = job.build.missing_drv_files.len();
        assert!((1..10_000).contains(&sent_drv_files), "{sent_drv_files}");
        assert!(encoded_size(&job) <= MAX_PROTO_BATCH_BYTES);
        db.finish().await;
    }
}
