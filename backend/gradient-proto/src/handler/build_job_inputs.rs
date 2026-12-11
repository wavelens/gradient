/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use futures::StreamExt as _;
use gradient_db::scheduling::build_input_closure::ClosureQueryRow;
use gradient_entity::store_path::STORE_DIR;
use gradient_graph::read_derivation_from_trusted_nar::TrustedDerivationFiles;
use gradient_types::StorePathMapper;
use gradient_types::ids::{DerivationBuildId, ProjectId};
use gradient_wire::codec::{Proto, to_bytes};
use gradient_wire::messages::{MAX_PROTO_BATCH_BYTES, PROTO_VERSIONS};
use gradient_wire::types::{BuildJob, CachedPath, InlineDrvFile};

use super::SessionHandles;
use super::cache::{SharedBuildRequest, query_local_cache_entries_for_builds};
use super::store_paths::project_mapper;

const LIST_LENGTH_PREFIX_BYTES: usize = 16;
const CONCURRENT_DRV_FILE_READS: usize = 16;

pub(super) struct BuildJobToFill<'a> {
    pub(super) project: ProjectId,
    pub(super) derivation_build: DerivationBuildId,
    pub(super) job: &'a mut BuildJob,
    pub(super) rows: Vec<ClosureQueryRow>,
}

pub(super) async fn fill_build_jobs_from_closures(
    handles: &SessionHandles,
    jobs: Vec<BuildJobToFill<'_>>,
) -> anyhow::Result<()> {
    let mappers = mappers_by_project(handles, &jobs).await;
    let jobs: Vec<_> = jobs
        .into_iter()
        .filter(|job| mappers.contains_key(&job.project))
        .collect();
    let drv_files = trusted_derivation_files_by_project(handles, &mappers, &jobs).await?;
    let mut cached = query_local_cache_entries_for_builds(handles, &cache_requests(&jobs)).await?;
    let mut batch_bytes_left = MAX_PROTO_BATCH_BYTES;
    for job in jobs {
        let files = &drv_files[&job.project];
        let paths = cached.remove(&job.derivation_build).unwrap_or_default();
        batch_bytes_left -= fill_build_job(job, files, paths, batch_bytes_left).await;
    }
    Ok(())
}

async fn mappers_by_project(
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
) -> anyhow::Result<HashMap<ProjectId, TrustedDerivationFiles<'a>>> {
    let mut files = HashMap::new();
    for (project, mapper) in mappers {
        let drv_paths: Vec<String> = jobs
            .iter()
            .filter(|job| job.project == *project)
            .flat_map(|job| {
                std::iter::once(job.job.build.drv_path.clone()).chain(input_drv_paths(&job.rows))
            })
            .collect();
        let project_files = TrustedDerivationFiles::lookup_trusted_copies(
            &handles.db.worker_db,
            &handles.db.storage.nar_storage,
            mapper,
            *project,
            &drv_paths,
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
    files: &TrustedDerivationFiles<'_>,
    cached: Vec<CachedPath>,
    batch_bytes_left: usize,
) -> usize {
    let job_bytes = encoded_size(&*job.job).saturating_add(LIST_LENGTH_PREFIX_BYTES);
    let share = batch_bytes_left.min(MAX_PROTO_BATCH_BYTES.saturating_sub(job_bytes));
    let mut drv_budget = MessageBytesRemaining(share / 2);
    let spec = &mut job.job.build;
    let Ok(Some(own)) = files.read_verified_derivation(&spec.drv_path).await else {
        return 0;
    };
    let own = own.verified_derivation_file_bytes().to_vec();
    if !drv_budget.take_if_fits(&own) {
        return 0;
    }
    spec.drv_bytes = Some(own);
    spec.missing_drv_files = input_drv_files(files, &job.rows, &mut drv_budget).await;

    let mut path_budget = MessageBytesRemaining(share - share / 2 + drv_budget.0);
    spec.missing_input_paths = cached
        .into_iter()
        .take_while(|entry| path_budget.take_if_fits(entry))
        .collect();
    share - path_budget.0
}

async fn input_drv_files(
    files: &TrustedDerivationFiles<'_>,
    rows: &[ClosureQueryRow],
    budget: &mut MessageBytesRemaining,
) -> Vec<InlineDrvFile> {
    let mut reads = futures::stream::iter(input_drv_paths(rows))
        .map(|path| async move {
            let record = files.read_verified_derivation(&path).await;
            (path, record)
        })
        .buffered(CONCURRENT_DRV_FILE_READS);
    let mut inline = Vec::new();
    while let Some((path, Ok(Some(record)))) = reads.next().await {
        let file = InlineDrvFile {
            path,
            drv_bytes: record.verified_derivation_file_bytes().to_vec(),
        };
        if !budget.take_if_fits(&file) {
            break;
        }
        inline.push(file);
    }
    inline
}

fn input_drv_paths(rows: &[ClosureQueryRow]) -> impl Iterator<Item = String> + '_ {
    rows.iter()
        .filter(|row| row.derivation.is_some())
        .map(stored_store_path)
}

fn stored_store_path(row: &ClosureQueryRow) -> String {
    format!("{STORE_DIR}/{}-{}", row.hash, row.name)
}

fn encoded_size<T: Proto>(value: &T) -> usize {
    to_bytes(value, *PROTO_VERSIONS.end()).map_or(usize::MAX, |bytes| bytes.len())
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
    use gradient_db::scheduling::build_input_closure::load_input_closure_paths;
    use gradient_entity::derivation_build::BuildStatus;
    use gradient_entity::evaluation::EvaluationStatus;
    use gradient_fixtures::shape::shape;
    use gradient_test_support::derivation_file_from_reported_facts::DerivationFileFromReportedFacts;
    use gradient_test_support::state::TestState;
    use gradient_types::ids::{CacheId, DerivationId, EvaluationId};
    use gradient_wire::types::{
        BuildRequirement, BuildSpec, DerivationOutput, DiscoveredDerivation,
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

    async fn statements_and_inputs_to_fill_builds(
        count: usize,
    ) -> (usize, Vec<(Vec<String>, Vec<String>)>) {
        let builds: Vec<BuildOfAOnB> = (0..count)
            .map(|at| {
                let b = derivation_file(&format!("b{at}"), &[]);
                let a = derivation_file(&format!("a{at}"), &[&b]);
                BuildOfAOnB { a, b }
            })
            .collect();
        let evaluation = EvaluationId::now_v7();
        let fixture = builds.iter().enumerate().fold(
            shape()
                .evaluation(evaluation)
                .evaluation_status(EvaluationStatus::Building)
                .into_cache(CacheId::now_v7()),
            |shape, (at, build)| {
                shape
                    .derivation(&build.a.derivation.drv_path)
                    .walked()
                    .probed()
                    .drv_cached()
                    .entry_point(&format!("packages.x86_64-linux.a{at}"))
                    .job()
                    .output(&output_hash(&build.a))
                    .build_status(BuildStatus::Queued)
                    .depends_on(&build.b.derivation.drv_path)
                    .derivation(&build.b.derivation.drv_path)
                    .walked()
                    .probed()
                    .drv_cached()
                    .output(&output_hash(&build.b))
                    .build_status(BuildStatus::Completed)
                    .cached_output(&build.b.derivation.drv_path)
            },
        );
        let db = fixture.into_database().await;
        let project = db.project_of(evaluation).await;
        let storage = tempfile::TempDir::new().unwrap();
        let nar_storage = gradient_storage::NarStore::local(storage.path()).unwrap();
        for file in builds.iter().flat_map(|build| [&build.a, &build.b]) {
            let nar =
                zstd::encode_all(file.uncompressed_nar_archive_bytes().as_slice(), 0).unwrap();
            let hash = hash_part_from_store_path(&file.derivation.drv_path);
            nar_storage.put(&format!("{hash}-abc"), nar).await.unwrap();
        }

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
            .nar_storage(nar_storage)
            .build();
        let handles = SessionHandles::from_state(&state);

        let mut targets = Vec::new();
        for build in &builds {
            let derivation: DerivationId = db.id_of(&build.a.derivation.drv_path).await;
            let derivation_build = db
                .texts(&format!(
                    "SELECT id::text FROM derivation_build WHERE derivation = '{derivation}'"
                ))
                .await[0]
                .parse()
                .map(DerivationBuildId::new)
                .unwrap();
            targets.push((derivation, derivation_build));
        }
        let derivations: Vec<DerivationId> = targets.iter().map(|(id, _)| *id).collect();
        let rows = load_input_closure_paths(&db.connection(), &derivations)
            .await
            .unwrap();
        let mut jobs: Vec<BuildJob> = builds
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
            .zip(&targets)
            .map(|(job, (derivation, derivation_build))| BuildJobToFill {
                project,
                derivation_build: *derivation_build,
                job,
                rows: rows
                    .iter()
                    .filter(|row| row.build == *derivation)
                    .cloned()
                    .collect(),
            })
            .collect();

        statements.store(0, Ordering::Relaxed);
        fill_build_jobs_from_closures(&handles, to_fill)
            .await
            .unwrap();
        let count = statements.load(Ordering::Relaxed);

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
        db.finish().await;
        (count, inputs)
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
}
