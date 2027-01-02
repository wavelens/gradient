/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use async_trait::async_trait;
use gradient_eval::ipc::{DiscoveryShard, ResolvedItem};
use gradient_eval::pool::{
    CallStats, EvalPool, EvalPoolConfig, LiveThunks, MemoryGuard, PendingDerivationFolder,
};
use gradient_sources::{
    AttrError, DerivationResolver, EvalDependencies, FlakeDiscovery, FlakeEvalTarget,
    FoundDerivations, Resolved, ResolvedDerivation, ShardSpec,
};
use gradient_types::fetch_source_allowlist_and_request_validation::{
    ALLOWED_URI_SCHEMES_FOR_ALL_REMOTE_SOURCES, check_allowed_uri_prefix_has_remote_nix_scheme,
};
use gradient_util::sync::Mutex;
use gradient_wire::types::{
    DependencyDescriptionQuery, DerivationMetaReport, License, NixEvaluationFetchUrlAccess,
};
use std::sync::Arc;
use std::time::Duration;

use super::eval_stats::{EvalStatsAccumulator, EvalStatsTotals};
use super::exec_app::exec_spec;
use crate::traits::FsDrvReader;

#[derive(Debug)]
pub struct WorkerPoolResolver {
    pub(crate) pool: Arc<EvalPool>,
    config: EvalPoolConfig,
    stats: Mutex<EvalStatsAccumulator>,
    drv_reader: Option<Arc<FsDrvReader>>,
}

struct SourceDependencies<'a> {
    dependencies: &'a dyn EvalDependencies,
    drv_reader: Option<&'a FsDrvReader>,
}

#[async_trait]
impl gradient_eval::pool::EvalDependencies for SourceDependencies<'_> {
    async fn build_imports(
        &self,
        derived_paths: Vec<String>,
        attribute_path: Vec<String>,
    ) -> Result<(), String> {
        self.dependencies
            .build_imports(derived_paths, attribute_path)
            .await
    }

    async fn fetch_input(&self, request: String) -> Result<String, String> {
        self.dependencies.fetch_input(request).await
    }

    fn share_folder(&self, folder: &Arc<PendingDerivationFolder>) {
        if let Some(drv_reader) = self.drv_reader {
            drv_reader.add_search_folder(folder);
        }
    }
}

fn eval_target_to_flake_eval_target(
    eval_target: &FlakeEvalTarget,
) -> gradient_eval::ipc::FlakeEvalTarget {
    gradient_eval::ipc::FlakeEvalTarget {
        repository: eval_target.repository.clone(),
        input_overrides: eval_target.input_overrides.clone(),
        nix_evaluation_fetch_url_access:
            map_wire_fetch_url_access_to_ipc_access_and_filter_remote_scheme_prefixes(
                &eval_target.nix_evaluation_fetch_url_access,
            ),
    }
}

fn map_wire_fetch_url_access_to_ipc_access_and_filter_remote_scheme_prefixes(
    access: &NixEvaluationFetchUrlAccess,
) -> gradient_eval::ipc::NixEvaluationFetchUrlAccess {
    let allowed_uri_prefixes: Vec<String> = ALLOWED_URI_SCHEMES_FOR_ALL_REMOTE_SOURCES
        .iter()
        .map(|scheme| (*scheme).to_owned())
        .collect();
    let extra_allowed_uri_prefixes = match access {
        NixEvaluationFetchUrlAccess::UnrestrictedEvaluation => allowed_uri_prefixes.clone(),
        NixEvaluationFetchUrlAccess::LockedInputsPlusExtraUrlPrefixes {
            extra_allowed_uri_prefixes,
        } => extra_allowed_uri_prefixes
            .iter()
            .filter_map(|prefix| {
                check_allowed_uri_prefix_has_remote_nix_scheme(prefix)
                    .inspect_err(|error| {
                        tracing::warn!(%prefix, %error, "The resolver dropped extra allowed URI prefixes for a project when they don't start with an allowed remote source scheme.");
                    })
                    .ok()
            })
            .collect(),
    };
    gradient_eval::ipc::NixEvaluationFetchUrlAccess::LockedInputsAndUrlPrefixes {
        allowed_uri_prefixes,
        extra_allowed_uri_prefixes,
    }
}

fn item_to_resolved(item: ResolvedItem) -> ResolvedDerivation {
    let result = match (item.drv_path, item.error) {
        (Some(drv_path), _) => item
            .exec
            .map(exec_spec)
            .transpose()
            .map(|exec| Resolved {
                drv_path,
                licenses: item.licenses.into_iter().map(wire_license).collect(),
                exec,
            })
            .map_err(|msg| anyhow::anyhow!(msg)),
        (None, Some(msg)) => Err(anyhow::anyhow!(msg)),
        (None, None) => Err(anyhow::anyhow!("eval worker returned empty result")),
    };

    (item.attr, result)
}

fn wire_license(license: gradient_eval::ipc::License) -> License {
    match license {
        gradient_eval::ipc::License::Spdx { id } => License::Spdx { id },
        gradient_eval::ipc::License::Name { name } => License::Name { name },
    }
}

fn shard_spec(shard: DiscoveryShard) -> ShardSpec {
    ShardSpec {
        pattern: shard.pattern,
        only: shard.only,
    }
}

fn attr_error(error: gradient_eval::ipc::AttrError) -> AttrError {
    AttrError {
        attr: error.attr,
        message: error.message,
    }
}

impl WorkerPoolResolver {
    pub fn new(
        pool_size: usize,
        max_rss: u64,
        memory: MemoryGuard,
        eval_cache_dir: String,
        trace_dir: Option<String>,
        eval_metrics: bool,
        request_timeout: Option<Duration>,
    ) -> Self {
        let config = EvalPoolConfig {
            workers: pool_size,
            max_rss,
            memory,
            cache_dir: eval_cache_dir,
            trace_dir,
            metrics: eval_metrics,
            fetch_through_parent: true,
            request_timeout,
            daemon_socket_path: None,
            drv_in_ram: true,
        };
        Self::from_config(config)
    }

    pub(crate) fn from_config(config: EvalPoolConfig) -> Self {
        Self {
            pool: EvalPool::new(config.clone()),
            config,
            stats: Mutex::default(),
            drv_reader: None,
        }
    }

    pub(crate) fn evaluation_resolver_with_own_statistics(
        &self,
        drv_reader: Arc<FsDrvReader>,
    ) -> Self {
        Self {
            pool: self.pool.new_handle_with_own_thunk_count(),
            config: self.config.clone(),
            stats: Mutex::default(),
            drv_reader: Some(drv_reader),
        }
    }

    pub(crate) fn live_thunks(&self) -> Arc<LiveThunks> {
        self.pool.live_thunks()
    }

    pub fn eval_cache_dir(&self) -> &str {
        self.pool.cache_dir()
    }

    pub(crate) fn config(&self) -> &EvalPoolConfig {
        &self.config
    }

    pub async fn shutdown(&self) {
        self.pool.shutdown().await;
    }

    pub fn take_eval_stats(&self) -> EvalStatsTotals {
        let acc = std::mem::take(&mut *self.stats.lock());
        acc.finish()
    }

    fn make_source_dependencies<'a>(
        &'a self,
        dependencies: &'a dyn EvalDependencies,
    ) -> SourceDependencies<'a> {
        SourceDependencies {
            dependencies,
            drv_reader: self.drv_reader.as_deref(),
        }
    }

    fn observe(&self, calls: Vec<CallStats>) {
        self.stats.lock().observe(calls);
    }
}

fn protocol_query_to_ipc(
    query: DependencyDescriptionQuery,
) -> gradient_eval::ipc::DependencyDescriptionQuery {
    gradient_eval::ipc::DependencyDescriptionQuery {
        attribute_paths: query.attribute_paths,
        packages: query
            .packages
            .into_iter()
            .map(|package| gradient_eval::ipc::NixpkgsPackageQuery {
                system: package.system,
                names: package.names,
            })
            .collect(),
    }
}

fn to_protocol_report(report: gradient_eval::ipc::DerivationMetaReport) -> DerivationMetaReport {
    DerivationMetaReport {
        drv_path: report.drv_path,
        license_json: report.license_json,
        homepage: report.homepage,
        source_urls: report.source_urls,
        cpe: report.cpe,
        purls: report.purls,
        pname: report.pname,
        src_path: report.src_path,
        nixpkgs_source_store_path: report.nixpkgs_source_store_path,
    }
}

#[async_trait]
impl DerivationResolver for WorkerPoolResolver {
    async fn fingerprint(&self, eval_target: &FlakeEvalTarget) -> Result<Option<String>> {
        self.pool
            .fingerprint(&eval_target_to_flake_eval_target(eval_target))
            .await
    }

    async fn compute_flake_lock(
        &self,
        eval_target: &FlakeEvalTarget,
        updated_inputs: Vec<String>,
        dependencies: &dyn EvalDependencies,
    ) -> Result<String> {
        self.pool
            .compute_flake_lock(
                &eval_target_to_flake_eval_target(eval_target),
                updated_inputs,
                &self.make_source_dependencies(dependencies),
            )
            .await
    }

    async fn dependency_descriptions(
        &self,
        eval_target: &FlakeEvalTarget,
        query: DependencyDescriptionQuery,
        dependencies: &dyn EvalDependencies,
    ) -> Result<Vec<DerivationMetaReport>> {
        let reports = self
            .pool
            .dependency_descriptions(
                &eval_target_to_flake_eval_target(eval_target),
                protocol_query_to_ipc(query),
                &self.make_source_dependencies(dependencies),
            )
            .await?;

        Ok(reports.into_iter().map(to_protocol_report).collect())
    }

    async fn list_flake_derivations(
        &self,
        eval_target: &FlakeEvalTarget,
        wildcards: Vec<String>,
        run_overrides: Option<&str>,
        dependencies: &dyn EvalDependencies,
        found: FoundDerivations<'_>,
    ) -> Result<FlakeDiscovery> {
        let found_items = |items: Vec<ResolvedItem>| {
            found(items.into_iter().map(item_to_resolved).collect());
        };
        let discovery = self
            .pool
            .list_shards(
                &eval_target_to_flake_eval_target(eval_target),
                wildcards,
                run_overrides,
                &self.make_source_dependencies(dependencies),
                &found_items,
            )
            .await?;
        self.observe(discovery.calls);
        Ok(FlakeDiscovery {
            warnings: discovery.warnings,
            errors: discovery.errors.into_iter().map(attr_error).collect(),
            ..Default::default()
        })
    }

    async fn plan_shards(
        &self,
        eval_target: &FlakeEvalTarget,
        wildcards: Vec<String>,
        dependencies: &dyn EvalDependencies,
    ) -> Result<(Vec<ShardSpec>, Vec<AttrError>)> {
        let (shards, errors) = self
            .pool
            .plan(
                &eval_target_to_flake_eval_target(eval_target),
                wildcards,
                &self.make_source_dependencies(dependencies),
            )
            .await?;

        Ok((
            shards.into_iter().map(shard_spec).collect(),
            errors.into_iter().map(attr_error).collect(),
        ))
    }

    async fn list_given_shards(
        &self,
        eval_target: &FlakeEvalTarget,
        shards: Vec<ShardSpec>,
        wildcards: &[String],
        run_overrides: Option<&str>,
        dependencies: &dyn EvalDependencies,
        found: FoundDerivations<'_>,
    ) -> Result<FlakeDiscovery> {
        let found_items = |items: Vec<ResolvedItem>| {
            found(items.into_iter().map(item_to_resolved).collect());
        };
        let shards = shards
            .into_iter()
            .map(|shard| DiscoveryShard {
                pattern: shard.pattern,
                only: shard.only,
            })
            .collect();
        let discovery = self
            .pool
            .list_given(
                &eval_target_to_flake_eval_target(eval_target),
                shards,
                wildcards,
                run_overrides,
                &self.make_source_dependencies(dependencies),
                &found_items,
            )
            .await?;
        self.observe(discovery.calls);
        Ok(FlakeDiscovery {
            warnings: discovery.warnings,
            errors: discovery.errors.into_iter().map(attr_error).collect(),
            deferred: discovery.deferred.into_iter().map(shard_spec).collect(),
        })
    }

    async fn release_evaluators(&self) {
        self.pool.release().await;
    }

    async fn release_all_idle_evaluators(&self) {
        self.pool.release_all_idle_evaluators().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nix::worker_gc_roots::tests::{make_locked_derivation_folder, write_drv_file};
    use crate::traits::DrvReader as _;
    use crate::traits::tests::reader_without_nix_daemon;
    use gradient_eval::stats::StatsDelta;

    fn call(thunks: u64) -> CallStats {
        CallStats {
            entry_point: "packages.x86_64-linux.a".into(),
            pattern: "packages.x86_64-linux.a".into(),
            first_call: false,
            stats: Some(StatsDelta {
                nr_thunks: thunks,
                ..Default::default()
            }),
            eval_ms: 0,
            attrs: vec![],
            rss: 0,
        }
    }

    #[test]
    fn unrestricted_wire_access_maps_to_remote_scheme_prefixes_and_drops_path_and_file_prefixes() {
        let schemes: Vec<String> = ALLOWED_URI_SCHEMES_FOR_ALL_REMOTE_SOURCES
            .iter()
            .map(|scheme| (*scheme).to_owned())
            .collect();

        let unrestricted =
            map_wire_fetch_url_access_to_ipc_access_and_filter_remote_scheme_prefixes(
                &NixEvaluationFetchUrlAccess::UnrestrictedEvaluation,
            );
        let restricted = map_wire_fetch_url_access_to_ipc_access_and_filter_remote_scheme_prefixes(
            &NixEvaluationFetchUrlAccess::LockedInputsPlusExtraUrlPrefixes {
                extra_allowed_uri_prefixes: vec![
                    "path:/".into(),
                    "file:".into(),
                    "/".into(),
                    "https://example.com/".into(),
                ],
            },
        );

        assert_eq!(
            unrestricted,
            gradient_eval::ipc::NixEvaluationFetchUrlAccess::LockedInputsAndUrlPrefixes {
                allowed_uri_prefixes: schemes.clone(),
                extra_allowed_uri_prefixes: schemes.clone(),
            }
        );
        assert_eq!(
            restricted,
            gradient_eval::ipc::NixEvaluationFetchUrlAccess::LockedInputsAndUrlPrefixes {
                allowed_uri_prefixes: schemes,
                extra_allowed_uri_prefixes: vec!["https://example.com/".to_owned()],
            }
        );
    }

    #[test]
    fn package_description_types_keep_every_field_across_the_evaluator_boundary() {
        let query = protocol_query_to_ipc(DependencyDescriptionQuery {
            attribute_paths: vec!["attribute".into()],
            packages: vec![gradient_wire::types::NixpkgsPackageQuery {
                system: "system".into(),
                names: vec!["name".into()],
            }],
        });
        let report = to_protocol_report(gradient_eval::ipc::DerivationMetaReport {
            drv_path: "drv_path".into(),
            license_json: Some("license_json".into()),
            homepage: Some("homepage".into()),
            source_urls: vec!["source_url".into()],
            cpe: Some("cpe".into()),
            purls: vec!["purl".into()],
            pname: Some("pname".into()),
            src_path: Some("src_path".into()),
            nixpkgs_source_store_path: Some("nixpkgs_source_store_path".into()),
        });

        assert_eq!(
            query,
            gradient_eval::ipc::DependencyDescriptionQuery {
                attribute_paths: vec!["attribute".into()],
                packages: vec![gradient_eval::ipc::NixpkgsPackageQuery {
                    system: "system".into(),
                    names: vec!["name".into()],
                }],
            }
        );
        assert_eq!(
            report,
            DerivationMetaReport {
                drv_path: "drv_path".into(),
                license_json: Some("license_json".into()),
                homepage: Some("homepage".into()),
                source_urls: vec!["source_url".into()],
                cpe: Some("cpe".into()),
                purls: vec!["purl".into()],
                pname: Some("pname".into()),
                src_path: Some("src_path".into()),
                nixpkgs_source_store_path: Some("nixpkgs_source_store_path".into()),
            }
        );
    }

    fn single_worker_shared_resolver() -> WorkerPoolResolver {
        WorkerPoolResolver::new(
            1,
            0,
            MemoryGuard::MaxTotal(1024 * 1024 * 1024),
            String::new(),
            None,
            false,
            None,
        )
    }

    #[tokio::test]
    async fn each_evaluation_reads_the_folders_of_its_own_evaluators() {
        let parent = tempfile::tempdir().unwrap();
        let folder = Arc::new(make_locked_derivation_folder(parent.path()));
        let drv_path = write_drv_file(folder.path(), "target", &[], &[]);
        let shared = single_worker_shared_resolver();
        let [first, second] = [(), ()].map(|()| Arc::new(reader_without_nix_daemon("")));
        let evaluation = shared.evaluation_resolver_with_own_statistics(Arc::clone(&first));
        let _other = shared.evaluation_resolver_with_own_statistics(Arc::clone(&second));

        gradient_eval::pool::EvalDependencies::share_folder(
            &evaluation.make_source_dependencies(&gradient_sources::RefuseDependencies("a test")),
            &folder,
        );

        assert!(evaluation.config().drv_in_ram);
        assert!(first.read_drv(&drv_path).await.is_ok());
        assert!(second.read_drv(&drv_path).await.is_err());
    }

    #[tokio::test]
    async fn each_evaluation_takes_only_its_own_statistics() {
        let shared = single_worker_shared_resolver();
        let [first, second] = [(), ()].map(|()| {
            shared.evaluation_resolver_with_own_statistics(Arc::new(reader_without_nix_daemon("")))
        });

        first.observe(vec![call(3)]);
        second.observe(vec![call(40)]);

        assert_eq!(first.take_eval_stats().total_thunks, 3);
        assert_eq!(second.take_eval_stats().total_thunks, 40);
    }
}
