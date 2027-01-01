/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::lookup::by_ids;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gradient_db::CacheDb;
use gradient_db::metrics::cache_traffic::StorePathReader;
use gradient_db::store_path_content_variant_reader_choice::StorePathContentVariantReader;
use gradient_pool::{AllowedJobs, WorkerJob};
use gradient_storage::NarStore;
use gradient_types::ids::{CacheId, CacheUpstreamId, CachedPathId, ProjectId};
use gradient_types::*;
use gradient_wire::transport::{
    Transport, external_arity_ok, may_consult_upstream_caches, pull_transport,
};
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter};
use tracing::warn;

use super::SessionHandles;
use super::store_paths::project_mapper;

type ContentVariantByStoreHash = HashMap<String, gradient_entity::cached_path::Model>;

#[derive(Debug, Clone)]
pub(super) struct CacheQueryJob {
    pub(super) project: ProjectId,
    pub(super) content_variant_reader: StorePathContentVariantReader,
    pub(super) mapper: Option<StorePathMapper>,
    pub(super) upload_never_copy_paths: bool,
    pub(super) proxy_worker_id: Option<String>,
}

impl CacheQueryJob {
    #[cfg(test)]
    pub(super) fn for_test_project(project: ProjectId) -> Self {
        Self {
            project,
            content_variant_reader: StorePathContentVariantReader::Project(project),
            mapper: None,
            upload_never_copy_paths: false,
            proxy_worker_id: None,
        }
    }
}

/// A reply is carrying up to `CACHE_QUERY_MAX_PATHS` paths. Per-path lookups were putting about
/// 4000 sequential round trips in front of the 75 s deadline.
#[derive(Default)]
struct PullMetadata {
    signatures: HashMap<CachedPathId, Vec<(CacheId, String)>>,
}

impl PullMetadata {
    async fn load(
        db: &CacheDb,
        config: &RuntimeConfig,
        ids: &[CachedPathId],
        readable_binary_cache_ids: &[CacheId],
    ) -> Result<Self, DbErr> {
        if ids.is_empty() || readable_binary_cache_ids.is_empty() {
            return Ok(Self::default());
        }

        let signature_rows = gradient_db::fetch_in_chunks(ids, |chunk| async move {
            ECachedPathSignature::find()
                .filter(CCachedPathSignature::CachedPath.is_in(chunk))
                .filter(CCachedPathSignature::Cache.is_in(readable_binary_cache_ids.to_vec()))
                .all(db)
                .await
        })
        .await?;

        let cache_ids: Vec<CacheId> = signature_rows.iter().map(|r| r.cache).collect();
        let cache_names: HashMap<CacheId, String> = by_ids::<ECache, _>(db, &cache_ids)
            .await?
            .into_iter()
            .map(|(id, cache)| (id, cache.name))
            .collect();

        let serve_url = &config.server.serve_url;
        let mut signatures: HashMap<CachedPathId, Vec<(CacheId, String)>> = HashMap::new();
        for row in signature_rows {
            let Some(cache_name) = cache_names.get(&row.cache) else {
                continue;
            };
            for stored in row.present_signatures() {
                signatures.entry(row.cached_path).or_default().push((
                    row.cache,
                    gradient_sources::full_signature_token(stored, serve_url, cache_name),
                ));
            }
        }

        Ok(Self { signatures })
    }

    fn filter_by_caches(&self, caches: &[CacheId]) -> Self {
        let signatures = self
            .signatures
            .iter()
            .filter_map(|(id, signed)| {
                let readable: Vec<(CacheId, String)> = signed
                    .iter()
                    .filter(|(cache, _)| caches.contains(cache))
                    .cloned()
                    .collect();
                (!readable.is_empty()).then_some((*id, readable))
            })
            .collect();
        Self { signatures }
    }

    fn signatures(&self, id: CachedPathId) -> Option<Vec<String>> {
        self.signatures
            .get(&id)
            .map(|signed| signed.iter().map(|(_, token)| token.clone()).collect())
    }
}

#[derive(Default)]
struct PullFields {
    nar_hash: Option<String>,
    file_hash: Option<String>,
    references: Option<Vec<String>>,
    signatures: Option<Vec<String>>,
    deriver: Option<String>,
    ca: Option<String>,
}

fn pull_fields(row: &gradient_entity::cached_path::Model, meta: &PullMetadata) -> PullFields {
    PullFields {
        nar_hash: Some(row.nar_hash.clone()),
        file_hash: row.file_hash.clone(),
        references: expand_references(row.references.as_deref()),
        signatures: meta.signatures(row.id),
        deriver: row.deriver.clone(),
        ca: row.ca.clone(),
    }
}

async fn build_cached_entry(
    handles: &SessionHandles,
    reader: StorePathReader,
    path: &str,
    mode: gradient_wire::types::QueryMode,
    expire: std::time::Duration,
    row: &gradient_entity::cached_path::Model,
    meta: &PullMetadata,
) -> gradient_wire::types::CachedPath {
    use gradient_wire::types::{CachedPath, QueryMode};

    if matches!(mode, QueryMode::Push) {
        return cached_path_without_metadata(path, true);
    }

    let (url, fields) = match mode {
        QueryMode::Pull => {
            let nar_storage: &NarStore = &handles.db.storage.nar_storage;
            let size = row.file_size.unwrap_or(0).max(0) as u64;
            let transport = pull_transport(
                size,
                handles.db.config.nar.small_bytes,
                nar_storage.presigner_available(),
            );
            let key = &row.nar_object_storage_key;
            let url = match transport {
                Transport::Passthrough => None,
                Transport::Presigned => match nar_storage.presigned_get_url(key, expire).await {
                    Ok(u) => u,
                    Err(e) => {
                        warn!(%key, error = %e, "failed to generate presigned GET URL");
                        None
                    }
                },
            };
            if url.is_some() {
                handles.cache_traffic.record_path_read(reader, &row.hash);
            }
            (url, pull_fields(row, meta))
        }
        _ => (None, PullFields::default()),
    };

    CachedPath {
        path: path.to_string(),
        cached: true,
        file_size: row.file_size.map(|v| v as u64),
        nar_size: Some(row.nar_size as u64),
        url,
        nar_hash: fields.nar_hash,
        file_hash: fields.file_hash,
        references: fields.references,
        signatures: fields.signatures,
        deriver: fields.deriver,
        ca: fields.ca,
    }
}

fn cached_path_without_metadata(path: &str, cached: bool) -> gradient_wire::types::CachedPath {
    gradient_wire::types::CachedPath {
        path: path.to_string(),
        cached,
        file_size: None,
        nar_size: None,
        url: None,
        nar_hash: None,
        file_hash: None,
        references: None,
        signatures: None,
        deriver: None,
        ca: None,
    }
}

#[derive(Clone, Copy)]
struct AllowedUpstreams<'a>(&'a AllowedJobs);

impl AllowedUpstreams<'_> {
    fn allow(&self, public_key: Option<&str>) -> bool {
        self.0.contains(WorkerJob::Substitution {
            verifying_keys: &[public_key.map(str::to_owned)],
        })
    }
}

async fn extend_with_upstream_results(
    handles: &SessionHandles,
    allowed: AllowedUpstreams<'_>,
    project_id: ProjectId,
    mapper: &StorePathMapper,
    uncached_pairs: &[(String, String)],
    result: &mut Vec<gradient_wire::types::CachedPath>,
) -> Result<(), DbErr> {
    let endpoints = load_upstream_cache_endpoints(handles, project_id, |e| {
        allowed.allow(e.public_key.as_deref())
    })
    .await?;
    if endpoints.is_empty() {
        return Ok(());
    }

    let requested_store_paths_by_hash = requested_store_paths_by_hash(uncached_pairs);
    let batch = probe_upstreams_and_record_metrics(
        handles,
        endpoints,
        mapper,
        parse_requested_store_paths(uncached_pairs),
    )
    .await;
    result.extend(batch.found.into_iter().map(|(hash, found)| {
        restore_requested_path(&requested_store_paths_by_hash, &hash, found.path)
    }));
    Ok(())
}

const UPSTREAM_WINDOW_MINUTES: i64 = 60;

async fn load_upstream_cache_endpoints(
    handles: &SessionHandles,
    project_id: ProjectId,
    keep: impl Fn(&gradient_db::caches::upstream::UpstreamEndpoint) -> bool,
) -> Result<Vec<gradient_db::caches::upstream::UpstreamEndpoint>, DbErr> {
    let endpoints = gradient_db::caches::upstream::upstream_endpoints_for_project(
        &handles.cache_db,
        project_id,
        UPSTREAM_WINDOW_MINUTES,
    )
    .await?;
    Ok(endpoints.into_iter().filter(keep).collect())
}

fn requested_store_paths_by_hash(uncached_pairs: &[(String, String)]) -> HashMap<&str, &str> {
    uncached_pairs
        .iter()
        .map(|(hash, path)| (hash.as_str(), path.as_str()))
        .collect()
}

fn parse_requested_store_paths(uncached_pairs: &[(String, String)]) -> Vec<StorePath> {
    uncached_pairs
        .iter()
        .filter_map(|(_, path)| StorePath::parse_stored(path).ok())
        .collect()
}

fn restore_requested_path(
    requested_store_paths_by_hash: &HashMap<&str, &str>,
    hash: &str,
    found: gradient_wire::types::CachedPath,
) -> gradient_wire::types::CachedPath {
    gradient_wire::types::CachedPath {
        path: requested_store_paths_by_hash
            .get(hash)
            .map_or(found.path.clone(), |p| (*p).to_owned()),
        ..found
    }
}

async fn probe_upstreams_and_record_metrics(
    handles: &SessionHandles,
    endpoints: Vec<gradient_db::caches::upstream::UpstreamEndpoint>,
    mapper: &StorePathMapper,
    targets: Vec<StorePath>,
) -> gradient_core::upstream::BatchProbe {
    let db = &handles.cache_db;
    let id_to_url: HashMap<_, String> = endpoints
        .iter()
        .map(|e| (e.id, e.url.to_string()))
        .collect();
    let batch = gradient_core::upstream::probe_batch_cached(
        db,
        &handles.db.user_supplied_url_http_client,
        endpoints,
        Arc::clone(&handles.upstream_query),
        mapper.clone(),
        targets,
    )
    .await;

    let mut by_url: HashMap<String, gradient_db::caches::upstream::UpstreamAccum> = HashMap::new();
    for (id, accum) in &batch.stats {
        if let Some(url) = id_to_url.get(id) {
            by_url.entry(url.clone()).or_default().merge(accum);
        }
    }

    if !by_url.is_empty() {
        let bucket = gradient_db::metrics::cache_traffic::minute_bucket(gradient_types::now());
        handles.cache_traffic.record_upstream_accum(bucket, by_url);
    }

    batch
}

async fn end_unused_upstream_holds(
    handles: &SessionHandles,
    project_id: ProjectId,
    held: Vec<(String, CacheUpstreamId)>,
) -> anyhow::Result<Vec<(String, CacheUpstreamId)>> {
    if held.is_empty() {
        return Ok(held);
    }
    let used: HashSet<CacheUpstreamId> =
        gradient_db::caches::upstream::upstream_endpoints_for_project(
            &handles.cache_db,
            project_id,
            UPSTREAM_WINDOW_MINUTES,
        )
        .await?
        .into_iter()
        .map(|endpoint| endpoint.id)
        .collect();
    let (held, unused): (Vec<_>, Vec<_>) = held
        .into_iter()
        .partition(|(_, upstream)| used.contains(upstream));

    let mut unused_hashes_by_upstream: HashMap<CacheUpstreamId, Vec<String>> = HashMap::new();
    for (hash, upstream) in unused {
        unused_hashes_by_upstream
            .entry(upstream)
            .or_default()
            .push(hash);
    }
    for (upstream, hashes) in unused_hashes_by_upstream {
        gradient_db::caches::demotion::end_upstream_hold(&handles.db, upstream, Some(&hashes))
            .await?;
    }

    Ok(held)
}

async fn pull_upstream_nar_urls(
    handles: &SessionHandles,
    allowed: AllowedUpstreams<'_>,
    project_id: ProjectId,
    mapper: &StorePathMapper,
    uncached_pairs: &[(String, String)],
    result: &mut Vec<gradient_wire::types::CachedPath>,
) -> Result<(), DbErr> {
    let hashes: Vec<String> = uncached_pairs.iter().map(|(h, _)| h.clone()).collect();
    let held =
        gradient_db::caches::upstream::held_outputs_for_store_hashes(&handles.cache_db, &hashes)
            .await?;
    let held = if handles.db.config.trust.isolate_projects {
        end_unused_upstream_holds(handles, project_id, held)
            .await
            .map_err(|e| DbErr::Custom(format!("{e:#}")))?
    } else {
        held
    };
    let mut held_hashes_by_upstream: HashMap<CacheUpstreamId, HashSet<&str>> = HashMap::new();
    for (hash, upstream) in &held {
        held_hashes_by_upstream
            .entry(*upstream)
            .or_default()
            .insert(hash.as_str());
    }

    let upstream_cache_ids: Vec<CacheUpstreamId> =
        held_hashes_by_upstream.keys().copied().collect();
    let mut allowed_never_copy_endpoints: HashMap<CacheUpstreamId, _> =
        gradient_db::caches::upstream::upstream_endpoints_by_ids(
            &handles.cache_db,
            &upstream_cache_ids,
        )
        .await?
        .into_iter()
        .filter(|e| e.never_copy_to_cache && allowed.allow(e.public_key.as_deref()))
        .map(|e| (e.id, e))
        .collect();

    let requested_store_paths_by_hash = requested_store_paths_by_hash(uncached_pairs);
    for (upstream, held_hashes) in held_hashes_by_upstream {
        let Some(endpoint) = allowed_never_copy_endpoints.remove(&upstream) else {
            continue;
        };

        let answered_paths: HashSet<String> = result.iter().map(|c| c.path.clone()).collect();
        let unanswered_queries: Vec<(String, String)> = uncached_pairs
            .iter()
            .filter(|(h, p)| held_hashes.contains(h.as_str()) && !answered_paths.contains(p))
            .cloned()
            .collect();
        let batch = probe_upstreams_and_record_metrics(
            handles,
            vec![endpoint],
            mapper,
            parse_requested_store_paths(&unanswered_queries),
        )
        .await;
        result.extend(batch.found.into_iter().map(|(hash, found)| {
            restore_requested_path(&requested_store_paths_by_hash, &hash, found.path)
        }));

        let missed: Vec<String> = batch.missed.into_iter().collect();
        if missed.is_empty() {
            continue;
        }
        if let Err(e) =
            gradient_db::caches::demotion::end_upstream_hold(&handles.db, upstream, Some(&missed))
                .await
        {
            warn!(%upstream, error = %e, "failed to end the hold of a missing never-copy output");
        }
    }
    Ok(())
}

fn probe_answer_to_narinfo(
    hash: String,
    found: gradient_core::upstream::VerifiedPath,
) -> Option<gradient_db::caches::upstream::VerifiedUpstreamNarInfo> {
    let path = found.path;
    Some(gradient_db::caches::upstream::VerifiedUpstreamNarInfo {
        hash,
        upstream: found.verified_by,
        url: path
            .url?
            .as_full_url_with_access_credential_query()
            .to_owned(),
        nar_hash: path.nar_hash,
        file_hash: path.file_hash,
        file_size: path.file_size.and_then(|v| i64::try_from(v).ok()),
        nar_size: path.nar_size.and_then(|v| i64::try_from(v).ok()),
        references: path.references.map(|r| r.join(" ")),
        deriver: path.deriver,
        ca: path.ca,
    })
}

async fn extend_with_upstream_cache_hits(
    handles: &SessionHandles,
    allowed: AllowedUpstreams<'_>,
    project_id: ProjectId,
    mapper: &StorePathMapper,
    uncached_pairs: &[(String, String)],
    mode: gradient_wire::types::QueryMode,
    result: &mut Vec<gradient_wire::types::CachedPath>,
) -> Result<(), DbErr> {
    use gradient_wire::types::QueryMode;

    let requested_non_derivation_paths: Vec<(String, String)> = uncached_pairs
        .iter()
        .filter(|(_, path)| !path.ends_with(".drv"))
        .cloned()
        .collect();
    if requested_non_derivation_paths.is_empty() {
        return Ok(());
    }

    match mode {
        QueryMode::Pull => {
            pull_upstream_nar_urls(
                handles,
                allowed,
                project_id,
                mapper,
                &requested_non_derivation_paths,
                result,
            )
            .await
        }
        QueryMode::Push => {
            probe_never_copy_upstream(
                handles,
                allowed,
                project_id,
                mapper,
                &requested_non_derivation_paths,
                result,
            )
            .await
        }
        QueryMode::Normal => Ok(()),
    }
}

async fn probe_never_copy_upstream(
    handles: &SessionHandles,
    allowed: AllowedUpstreams<'_>,
    project_id: ProjectId,
    mapper: &StorePathMapper,
    requested_non_derivation_paths: &[(String, String)],
    result: &mut [gradient_wire::types::CachedPath],
) -> Result<(), DbErr> {
    let endpoints = load_upstream_cache_endpoints(handles, project_id, |e| {
        e.never_copy_to_cache && allowed.allow(e.public_key.as_deref())
    })
    .await?;
    if endpoints.is_empty() {
        return Ok(());
    }

    let batch = probe_upstreams_and_record_metrics(
        handles,
        endpoints,
        mapper,
        parse_requested_store_paths(requested_non_derivation_paths),
    )
    .await;
    let upstream_never_copy_paths: Vec<gradient_db::caches::upstream::VerifiedUpstreamNarInfo> =
        batch
            .found
            .into_iter()
            .filter_map(|(hash, found)| probe_answer_to_narinfo(hash, found))
            .collect();
    if upstream_never_copy_paths.is_empty() {
        return Ok(());
    }

    let never_copy_store_hashes: HashSet<String> =
        gradient_db::caches::upstream::write_never_copy_outputs(
            &handles.db,
            &upstream_never_copy_paths,
        )
        .await?
        .into_iter()
        .collect();
    let requested_store_paths_by_hash =
        requested_store_paths_by_hash(requested_non_derivation_paths);
    let upstream_cached_paths: HashSet<&str> = never_copy_store_hashes
        .iter()
        .filter_map(|hash| requested_store_paths_by_hash.get(hash.as_str()).copied())
        .collect();
    for entry in result.iter_mut() {
        if upstream_cached_paths.contains(entry.path.as_str()) {
            entry.cached = true;
        }
    }
    Ok(())
}

async fn extend_with_gradient_proto_results(
    handles: &SessionHandles,
    allowed: AllowedUpstreams<'_>,
    project_id: ProjectId,
    mapper: &StorePathMapper,
    uncached_pairs: &[(String, String)],
    result: &mut Vec<gradient_wire::types::CachedPath>,
) -> Result<(), DbErr> {
    let mut upstream_caches =
        gradient_db::caches::upstream::gradient_proto_upstream_caches_for_project(
            &handles.cache_db,
            project_id,
        )
        .await?;
    upstream_caches.retain(|upstream| allowed.allow(upstream.public_key.as_deref()));
    if upstream_caches.is_empty() {
        return Ok(());
    }

    let already: HashSet<String> = result.iter().map(|c| c.path.clone()).collect();
    let want: Vec<StorePath> = uncached_pairs
        .iter()
        .filter(|(_, p)| !already.contains(p))
        .filter_map(|(_, p)| StorePath::parse_stored(p).ok())
        .collect();
    if want.is_empty() {
        return Ok(());
    }

    let want = &want;
    let answers = futures::future::join_all(upstream_caches.iter().map(|up| async move {
        let api_key = match up.encrypted_credential.as_deref() {
            Some(encrypted) => {
                let crypt_file = &handles.db.config.secrets.crypt_file;
                match gradient_sources::decrypt_secret(crypt_file, encrypted) {
                    Ok(key) => Some(key),
                    Err(error) => {
                        warn!(upstream = %up.id, %error, "Skip the upstream cache. The stored API key can't be decrypted.");
                        return vec![];
                    }
                }
            }
            None => None,
        };
        super::cache_consumer::pull_paths(
            up,
            api_key.as_ref().map(SecretString::expose),
            handles.db.user_supplied_url_http_client.allowlist(),
            mapper,
            want,
        )
        .await
    }))
    .await;

    let mut found = already;
    result.extend(
        answers
            .into_iter()
            .flatten()
            .filter(|cp| found.insert(cp.path.clone())),
    );

    Ok(())
}

async fn query(
    handles: &SessionHandles,
    worker: &str,
    job: CacheQueryJob,
    paths: &[String],
    nar_sizes: &[Option<u64>],
    mode: gradient_wire::types::QueryMode,
    external: bool,
) -> Result<Vec<gradient_wire::types::CachedPath>, DbErr> {
    use gradient_wire::types::QueryMode;

    let project_id = job.project;
    if matches!(mode, QueryMode::Push) && nar_sizes.len() != paths.len() {
        return Err(DbErr::Custom(format!(
            "nar_sizes has {} entries for {} paths",
            nar_sizes.len(),
            paths.len()
        )));
    }

    if !external_arity_ok(external, paths.len()) {
        return Err(DbErr::Custom(
            "an external CacheQuery names exactly one path".to_owned(),
        ));
    }

    let parsed = parse_stored_paths(paths);
    let hash_path_pairs: Vec<(&str, &str)> = parsed
        .iter()
        .map(|(stored, path)| (stored.hash(), *path))
        .collect();

    if hash_path_pairs.is_empty() {
        return Ok(vec![]);
    }

    let hashes: Vec<String> = hash_path_pairs
        .iter()
        .map(|(h, _)| (*h).to_owned())
        .collect();

    let mapper = match job.mapper {
        Some(mapper) => Some(mapper),
        None => project_mapper(&handles.db, project_id).await,
    };
    let unapproved_fork_evaluation = job.content_variant_reader.is_unapproved_fork_evaluation();
    let find_trusted = || {
        gradient_db::store_path_content_variant_reader_choice::get_trusted_content_variant_for_each_store_path_hash_for_project_shared_build_or_binary_cache(
            &handles.cache_db,
            job.content_variant_reader.clone(),
            &hashes,
        )
    };
    let mut trusted = find_trusted().await?;
    let missing_drv_paths: Vec<String> = parsed
        .iter()
        .filter(|(stored, _)| stored.is_derivation() && !trusted.contains_key(stored.hash()))
        .map(|(stored, _)| stored.full())
        .collect();
    if !matches!(mode, QueryMode::Push)
        && !missing_drv_paths.is_empty()
        && let Some(mapper) = &mapper
    {
        if let Err(error) = gradient_graph::write_drv_on_request(
            &handles.graph,
            &handles.db,
            mapper,
            project_id,
            &missing_drv_paths,
        )
        .await
        {
            warn!(
                "The server can't write the requested derivation files of project {project_id} as cache objects. {error:#}"
            );
        }
        trusted = find_trusted().await?;
    }

    if matches!(mode, QueryMode::Push) && !unapproved_fork_evaluation {
        handles
            .db
            .queue_store_path_hashes_for_unsigned_signature_placeholder_insertion(
                project_id,
                trusted.keys().cloned(),
            );
        super::nar::commit_existing_paths(
            handles,
            worker,
            project_id,
            trusted.values().cloned().collect(),
        );
    }

    let meta = match mode {
        QueryMode::Pull if !trusted.is_empty() => {
            let readable_binary_cache_ids =
                gradient_db::cache_paths::project_read_caches(&handles.cache_db, project_id)
                    .await?;
            PullMetadata::load(
                &handles.cache_db,
                &handles.db.config,
                &cached_path_ids(&trusted),
                &readable_binary_cache_ids,
            )
            .await?
        }
        _ => PullMetadata::default(),
    };

    let expire = gradient_wire::messages::PRESIGN_TTL;
    let mut result: Vec<gradient_wire::types::CachedPath> = Vec::new();

    for (hash, path) in &hash_path_pairs {
        if let Some(row) = trusted.get(*hash) {
            result.push(
                build_cached_entry(
                    handles,
                    StorePathReader::Project(project_id),
                    path,
                    mode,
                    expire,
                    row,
                    &meta,
                )
                .await,
            );
        } else if matches!(mode, QueryMode::Push) {
            result.push(cached_path_without_metadata(path, false));
        }
    }

    let uncached_pairs: Vec<(String, String)> = hash_path_pairs
        .iter()
        .filter(|(hash, _)| !trusted.contains_key(*hash))
        .map(|(h, p)| (h.to_string(), p.to_string()))
        .collect();
    if uncached_pairs.is_empty() {
        return Ok(result);
    }

    let allowed_jobs = AllowedJobs::of(
        worker,
        job.proxy_worker_id.as_deref(),
        &handles.worker_job_policy,
    );
    let allowed = AllowedUpstreams(&allowed_jobs);
    if !may_consult_upstream_caches(mode, external) {
        let asks_upstreams = match mode {
            QueryMode::Pull => true,
            QueryMode::Push => !job.upload_never_copy_paths,
            QueryMode::Normal => false,
        };
        if asks_upstreams && let Some(mapper) = mapper {
            extend_with_upstream_cache_hits(
                handles,
                allowed,
                project_id,
                &mapper,
                &uncached_pairs,
                mode,
                &mut result,
            )
            .await?;
        }
        return Ok(result);
    }

    if let Some(mapper) = mapper {
        extend_with_upstream_results(
            handles,
            allowed,
            project_id,
            &mapper,
            &uncached_pairs,
            &mut result,
        )
        .await?;
        if !unapproved_fork_evaluation {
            extend_with_gradient_proto_results(
                handles,
                allowed,
                project_id,
                &mapper,
                &uncached_pairs,
                &mut result,
            )
            .await?;
        }
    }

    Ok(result)
}

pub(super) async fn query_for_cache(
    handles: &SessionHandles,
    cache_id: CacheId,
    paths: &[String],
    mode: gradient_wire::types::QueryMode,
) -> Result<Vec<gradient_wire::types::CachedPath>, DbErr> {
    use gradient_wire::types::QueryMode;

    if matches!(mode, QueryMode::Push) {
        return Ok(vec![]);
    }

    let parsed = parse_stored_paths(paths);
    let hash_path_pairs: Vec<(&str, &str)> = parsed
        .iter()
        .map(|(stored, path)| (stored.hash(), *path))
        .collect();

    if hash_path_pairs.is_empty() {
        return Ok(vec![]);
    }

    let hashes: Vec<String> = hash_path_pairs
        .iter()
        .map(|(h, _)| (*h).to_owned())
        .collect();
    let served = gradient_db::store_path_content_variant_reader_choice::get_content_variants_served_by_binary_cache_for_store_path_hashes(
        &handles.cache_db,
        cache_id,
        &hashes,
    )
    .await?;

    let meta = match mode {
        QueryMode::Pull => {
            PullMetadata::load(
                &handles.cache_db,
                &handles.db.config,
                &cached_path_ids(&served),
                &[cache_id],
            )
            .await?
        }
        _ => PullMetadata::default(),
    };

    Ok(cached_paths_in_request_order(
        handles,
        StorePathReader::Cache(cache_id),
        &hash_path_pairs,
        |hash| served.get(hash),
        &meta,
        mode,
    )
    .await)
}

fn cached_path_ids(rows: &ContentVariantByStoreHash) -> Vec<CachedPathId> {
    rows.values().map(|row| row.id).collect()
}

pub(super) struct SharedBuildRequest {
    pub(super) derivation_build: DerivationBuildId,
    pub(super) project: ProjectId,
    pub(super) paths: Vec<String>,
}

type TrustedInputEntries =
    HashMap<(DerivationBuildId, String), gradient_entity::cached_path::Model>;

async fn read_trusted_input_entries(
    handles: &SessionHandles,
    requests: &[SharedBuildRequest],
    parsed: &[Vec<(StorePath, &str)>],
) -> Result<TrustedInputEntries, DbErr> {
    let mut trusted = HashMap::new();
    if handles.db.config.trust.isolate_projects {
        for (request, paths) in requests.iter().zip(parsed) {
            let hashes: Vec<String> = paths
                .iter()
                .map(|(stored, _)| stored.hash().to_owned())
                .collect();
            trusted.extend(
                gradient_db::store_path_content_variant_reader_choice::highest_ranked_trusted_content_variant_by_store_path_hash_for_project(
                    &handles.cache_db,
                    request.project,
                    &hashes,
                )
                .await?
                .into_iter()
                .map(|(hash, row)| ((request.derivation_build, hash), row)),
            );
        }
    } else {
        let wanted: Vec<(DerivationBuildId, String)> = requests
            .iter()
            .zip(parsed)
            .flat_map(|(request, paths)| {
                paths
                    .iter()
                    .map(|(stored, _)| (request.derivation_build, stored.hash().to_owned()))
            })
            .collect();
        trusted = gradient_db::store_path_content_variant_reader_choice::fetch_best_stored_build_input_copies_for_shared_build_store_path_hashes(
            &handles.cache_db,
            &wanted,
        )
        .await?;
    }
    Ok(trusted)
}

pub(super) async fn query_committed_input_cache_paths_for_builds(
    handles: &SessionHandles,
    requests: &[SharedBuildRequest],
) -> Result<HashMap<DerivationBuildId, Vec<gradient_wire::types::CachedPath>>, DbErr> {
    let parsed: Vec<Vec<(StorePath, &str)>> = requests
        .iter()
        .map(|request| parse_stored_paths(&request.paths))
        .collect();
    let trusted = read_trusted_input_entries(handles, requests, &parsed).await?;
    Ok(requests
        .iter()
        .zip(&parsed)
        .map(|(request, paths)| {
            let build = request.derivation_build;
            let entries = paths
                .iter()
                .filter_map(|(stored, path)| {
                    let row = trusted.get(&(build, stored.hash().to_owned()))?;
                    Some(gradient_wire::types::CachedPath {
                        nar_hash: Some(row.nar_hash.clone()),
                        ..cached_path_without_metadata(path, true)
                    })
                })
                .collect();
            (build, entries)
        })
        .collect())
}

pub(super) async fn query_local_cache_entries_for_builds(
    handles: &SessionHandles,
    requests: &[SharedBuildRequest],
) -> Result<HashMap<DerivationBuildId, Vec<gradient_wire::types::CachedPath>>, DbErr> {
    let parsed: Vec<Vec<(StorePath, &str)>> = requests
        .iter()
        .map(|request| parse_stored_paths(&request.paths))
        .collect();
    let trusted = read_trusted_input_entries(handles, requests, &parsed).await?;
    if trusted.is_empty() {
        return Ok(HashMap::new());
    }

    let projects: Vec<ProjectId> = requests
        .iter()
        .map(|request| request.project)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let caches_by_project =
        gradient_db::cache_paths::read_caches_for_projects(&handles.cache_db, &projects).await?;
    let readable_by_any_project: Vec<CacheId> = caches_by_project
        .values()
        .flatten()
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let ids: Vec<CachedPathId> = trusted.values().map(|row| row.id).collect();
    let meta = PullMetadata::load(
        &handles.cache_db,
        &handles.db.config,
        &ids,
        &readable_by_any_project,
    )
    .await?;

    let mut found = HashMap::new();
    for (request, paths) in requests.iter().zip(&parsed) {
        let readable = caches_by_project
            .get(&request.project)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let hash_path_pairs: Vec<(&str, &str)> = paths
            .iter()
            .map(|(stored, path)| (stored.hash(), *path))
            .collect();
        let entries = cached_paths_in_request_order(
            handles,
            StorePathReader::Project(request.project),
            &hash_path_pairs,
            |hash| trusted.get(&(request.derivation_build, hash.to_owned())),
            &meta.filter_by_caches(readable),
            gradient_wire::types::QueryMode::Pull,
        )
        .await;
        found.insert(request.derivation_build, entries);
    }
    Ok(found)
}

async fn cached_paths_in_request_order<'a>(
    handles: &SessionHandles,
    reader: StorePathReader,
    hash_path_pairs: &[(&str, &str)],
    row_for_hash: impl Fn(&str) -> Option<&'a gradient_entity::cached_path::Model>,
    meta: &PullMetadata,
    mode: gradient_wire::types::QueryMode,
) -> Vec<gradient_wire::types::CachedPath> {
    let expire = gradient_wire::messages::PRESIGN_TTL;
    let mut result = Vec::new();
    for (hash, path) in hash_path_pairs {
        if let Some(row) = row_for_hash(hash) {
            result.push(build_cached_entry(handles, reader, path, mode, expire, row, meta).await);
        }
    }
    result
}

fn parse_stored_paths(paths: &[String]) -> Vec<(StorePath, &str)> {
    paths
        .iter()
        .filter_map(|path| Some((StorePath::parse_stored(path).ok()?, path.as_str())))
        .collect()
}

pub(super) async fn handle_cache_query(
    handles: &SessionHandles,
    worker: &str,
    job: CacheQueryJob,
    paths: &[String],
    nar_sizes: &[Option<u64>],
    mode: gradient_wire::types::QueryMode,
    external: bool,
) -> Result<Vec<gradient_wire::types::CachedPath>, DbErr> {
    query(handles, worker, job, paths, nar_sizes, mode, external).await
}

fn expand_references(raw: Option<&str>) -> Option<Vec<String>> {
    raw.map(|s| {
        s.split_whitespace()
            .map(|r| {
                if r.starts_with("/nix/store/") {
                    r.to_owned()
                } else {
                    format!("/nix/store/{}", r)
                }
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_core::{ServerState, WorkerJobPolicy};
    use gradient_fixtures::mock::mock_db;
    use gradient_test_support::state::TestState;
    use gradient_wire::types::QueryMode;
    use std::sync::Arc;

    fn cache_state_builder() -> TestState {
        let db = mock_db()
            .append_query_results(vec![
                Vec::<gradient_entity::derivation_output::Model>::new();
                8
            ])
            .into_connection();
        TestState::new().cache_db(db)
    }

    fn make_state() -> Arc<ServerState> {
        cache_state_builder().build()
    }

    #[derive(Debug)]
    struct TrustedUpstreamOnly(String);

    impl WorkerJobPolicy for TrustedUpstreamOnly {
        fn allows(&self, worker: &str, job: WorkerJob<'_>) -> bool {
            worker != "restricted"
                || matches!(job, WorkerJob::Substitution { verifying_keys }
                    if verifying_keys.iter().all(|key| key.as_deref() == Some(self.0.as_str())))
        }
    }

    const A_OUT: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";
    const B_OUT: &str = "b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";

    fn signed_narinfo_with_public_key(store_path: &str) -> (String, String) {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let keypair = ed25519_compact::KeyPair::generate();
        let nar_hash = "sha256:1bnnhb0pfx49mg15fmk3jx34wj8j24ygqcq7xww9g8qcyaf23rkf";
        let fingerprint = format!("1;{store_path};{nar_hash};120;");
        let sig = STANDARD.encode(*keypair.sk.sign(fingerprint, None));
        let body = format!(
            "StorePath: {store_path}\nURL: nar/x.nar.xz\nCompression: xz\nFileHash: {nar_hash}\n\
             FileSize: 100\nNarHash: {nar_hash}\nNarSize: 120\nReferences: \n\
             Sig: upstream-1:{sig}\n"
        );
        (body, format!("upstream-1:{}", STANDARD.encode(*keypair.pk)))
    }

    async fn insert_upstream_narinfo(
        db: &gradient_fixtures::database::TestDatabase,
        answers: &[(CacheUpstreamId, &str, Option<&str>)],
    ) {
        use gradient_db::caches::upstream_narinfo::{
            StoredNarinfoAnswer, store_upstream_narinfo_answers,
        };
        let answers: Vec<StoredNarinfoAnswer> = answers
            .iter()
            .map(|&(upstream, hash, narinfo)| StoredNarinfoAnswer {
                upstream,
                store_hash: hash.to_owned(),
                narinfo: narinfo.map(str::to_owned),
            })
            .collect();
        store_upstream_narinfo_answers(&db.connection(), &answers)
            .await
            .expect("the answers are stored");
    }

    async fn fixture_project_id(db: &gradient_fixtures::database::TestDatabase) -> ProjectId {
        db.rows::<gradient_entity::project::Entity>().await[0].id
    }

    #[tokio::test]
    async fn a_restricted_worker_hears_only_of_upstream_hits_its_job_policy_allows() {
        use gradient_entity::cache_upstream::CacheUpstreamKind;
        use gradient_entity::project_cache::CacheSubscriptionMode;
        use gradient_fixtures::shape::shape;

        let (trusted, other) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
        let (a_narinfo, trusted_key) =
            signed_narinfo_with_public_key(&format!("/nix/store/{A_OUT}-a"));
        let (b_narinfo, other_key) =
            signed_narinfo_with_public_key(&format!("/nix/store/{B_OUT}-b"));
        let db = shape()
            .evaluation(gradient_types::ids::EvaluationId::now_v7())
            .into_cache(CacheId::now_v7())
            .upstream(
                trusted,
                "https://trusted.invalid",
                &trusted_key,
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadWrite,
                true,
            )
            .upstream(
                other,
                "https://other.invalid",
                &other_key,
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadWrite,
                true,
            )
            .into_database()
            .await;
        insert_upstream_narinfo(
            &db,
            &[
                (trusted, A_OUT, Some(&a_narinfo)),
                (trusted, B_OUT, None),
                (other, A_OUT, None),
                (other, B_OUT, Some(&b_narinfo)),
            ],
        )
        .await;
        let project = fixture_project_id(&db).await;
        let state = TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(db.connection())
            .worker_job_policy(Arc::new(TrustedUpstreamOnly(trusted_key)))
            .build();
        let handles = SessionHandles::from_state(&state);
        let mut answered = Vec::new();
        for (worker, proxy) in [
            ("restricted", None),
            ("other", None),
            ("added by restricted", Some("restricted")),
        ] {
            for (hash, name) in [(A_OUT, "a"), (B_OUT, "b")] {
                let path = format!("/nix/store/{hash}-{name}");
                let found = query(
                    &handles,
                    worker,
                    CacheQueryJob {
                        proxy_worker_id: proxy.map(str::to_owned),
                        ..CacheQueryJob::for_test_project(project)
                    },
                    &[path],
                    &[],
                    QueryMode::Pull,
                    true,
                )
                .await
                .unwrap()
                .iter()
                .any(|c| c.cached && c.url.is_some());
                answered.push((worker, name, found));
            }
        }

        assert_eq!(
            answered,
            vec![
                ("restricted", "a", true),
                ("restricted", "b", false),
                ("other", "a", true),
                ("other", "b", true),
                ("added by restricted", "a", true),
                ("added by restricted", "b", false),
            ]
        );
        drop((handles, state));
        db.finish().await;
    }

    #[tokio::test]
    async fn worker_receives_persisted_nar_urls_only_from_active_upstream_caches_without_credential()
     {
        use gradient_entity::cache_upstream::{
            ActiveModel as ACacheUpstream, CacheUpstreamKind, UpstreamCredentialScheme,
        };
        use gradient_entity::project_cache::CacheSubscriptionMode;
        use gradient_fixtures::shape::shape;
        use sea_orm::ActiveValue::Set;

        const C_OUT: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";
        const D_OUT: &str = "d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0";
        let (open, private, inactive) = (
            CacheUpstreamId::now_v7(),
            CacheUpstreamId::now_v7(),
            CacheUpstreamId::now_v7(),
        );
        let (a_narinfo, open_key) =
            signed_narinfo_with_public_key(&format!("/nix/store/{A_OUT}-a"));
        let (b_narinfo, private_key) =
            signed_narinfo_with_public_key(&format!("/nix/store/{B_OUT}-b"));
        let (c_narinfo, inactive_key) =
            signed_narinfo_with_public_key(&format!("/nix/store/{C_OUT}-c"));
        let db = shape()
            .evaluation(gradient_types::ids::EvaluationId::now_v7())
            .into_cache(CacheId::now_v7())
            .upstream(
                open,
                "https://open.invalid",
                &open_key,
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            )
            .upstream(
                private,
                "https://private.invalid",
                &private_key,
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            )
            .upstream(
                inactive,
                "https://inactive.invalid",
                &inactive_key,
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                false,
            )
            .into_database()
            .await;
        gradient_db::rows::update::<ECacheUpstream, _>(
            &db.connection(),
            ACacheUpstream {
                id: Set(private),
                encrypted_credential: Set(Some("c2VjcmV0LWNpcGhlcnRleHQ=".into())),
                credential_scheme: Set(Some(UpstreamCredentialScheme::Basic)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        insert_upstream_narinfo(
            &db,
            &[
                (open, A_OUT, Some(&a_narinfo)),
                (open, B_OUT, None),
                (open, C_OUT, None),
                (open, D_OUT, None),
                (private, B_OUT, Some(&b_narinfo)),
                (inactive, C_OUT, Some(&c_narinfo)),
            ],
        )
        .await;
        let project = fixture_project_id(&db).await;
        let state = TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(db.connection())
            .build();
        let handles = SessionHandles::from_state(&state);

        let mut answered = Vec::new();
        for (hash, name) in [(A_OUT, "a"), (B_OUT, "b"), (C_OUT, "c"), (D_OUT, "d")] {
            let path = format!("/nix/store/{hash}-{name}");
            let url = query(
                &handles,
                "worker",
                CacheQueryJob::for_test_project(project),
                &[path],
                &[],
                QueryMode::Pull,
                true,
            )
            .await
            .unwrap()
            .into_iter()
            .find_map(|c| c.url);
            answered.push((name, url));
        }

        assert_eq!(
            answered,
            vec![
                (
                    "a",
                    Some("https://open.invalid/nar/x.nar.xz".to_owned().into())
                ),
                ("b", None),
                ("c", None),
                ("d", None),
            ]
        );
        drop((handles, state));
        db.finish().await;
    }

    #[tokio::test]
    async fn an_external_url_alone_no_longer_answers_an_external_query() {
        use gradient_entity::cache_upstream::CacheUpstreamKind;
        use gradient_entity::project_cache::CacheSubscriptionMode;
        use gradient_fixtures::shape::shape;

        let unreachable = CacheUpstreamId::now_v7();
        let (_, key) = signed_narinfo_with_public_key(&format!("/nix/store/{A_OUT}-a"));
        let db = shape()
            .evaluation(gradient_types::ids::EvaluationId::now_v7())
            .derivation("d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0-a.drv")
            .cache_available()
            .output(A_OUT)
            .verified_by(unreachable)
            .into_cache(CacheId::now_v7())
            .upstream(
                unreachable,
                "https://unreachable.invalid",
                &key,
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            )
            .into_database()
            .await;
        insert_upstream_narinfo(&db, &[(unreachable, A_OUT, None)]).await;
        let output = &db
            .rows::<gradient_entity::derivation_output::Entity>()
            .await[0];
        assert!(output.external_url.is_some(), "{output:?}");
        let project = fixture_project_id(&db).await;
        let state = TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(db.connection())
            .build();
        let handles = SessionHandles::from_state(&state);

        let answer = query(
            &handles,
            "worker",
            CacheQueryJob::for_test_project(project),
            &[format!("/nix/store/{A_OUT}-a")],
            &[],
            QueryMode::Pull,
            true,
        )
        .await
        .unwrap();

        assert!(answer.is_empty(), "{answer:?}");
        drop((handles, state));
        db.finish().await;
    }

    const HELD_OUT: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";
    const FRESH_OUT: &str = "d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0";
    const DEPENDENT_DERIVATION_STORE_HASH: &str = "b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";

    fn never_copy_upstream_drv_path() -> String {
        format!("{}-held.drv", "h".repeat(32))
    }

    fn runtime_dependent_drv_path() -> String {
        format!("{}-dependent.drv", "g".repeat(32))
    }

    async fn shared_build_fetchable_and_missing_runtime_deps(
        db: &gradient_fixtures::database::TestDatabase,
        drv_path: &str,
    ) -> String {
        let (hash, _) = drv_path.split_once('-').expect("a drv path");
        db.texts(&format!(
            "SELECT b.fetchable::text || ' ' || b.missing_runtime_deps::text \
             FROM derivation_build b JOIN derivation d ON d.id = b.derivation \
             WHERE d.hash = '{hash}'"
        ))
        .await
        .concat()
    }

    fn held_path() -> String {
        format!("/nix/store/{HELD_OUT}-held")
    }

    fn fresh_path() -> String {
        format!("/nix/store/{FRESH_OUT}-fresh")
    }

    async fn upstream_serving_held_narinfo() -> (wiremock::MockServer, String) {
        let server = wiremock::MockServer::start().await;
        let (body, key) = signed_narinfo_with_public_key(&held_path());
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/{HELD_OUT}.narinfo")))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        (server, key)
    }

    async fn upstream_never_asked() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(404))
            .expect(0)
            .mount(&server)
            .await;
        server
    }

    struct SeededUpstream<'a> {
        id: CacheUpstreamId,
        url: &'a str,
        key: &'a str,
        never_copy_to_cache: bool,
    }

    async fn database_with_outputs(
        held_by: Option<CacheUpstreamId>,
        upstreams: &[SeededUpstream<'_>],
    ) -> gradient_fixtures::database::TestDatabase {
        use gradient_entity::build::BuildStatus;
        use gradient_entity::cache_upstream::CacheUpstreamKind;
        use gradient_entity::project_cache::CacheSubscriptionMode;
        use gradient_fixtures::shape::shape;

        let mut seed = shape()
            .evaluation(gradient_types::ids::EvaluationId::now_v7())
            .derivation(&never_copy_upstream_drv_path())
            .output(HELD_OUT)
            .build_status(BuildStatus::Completed);
        if let Some(upstream) = held_by {
            seed = seed.cache_available().verified_by(upstream);
        }
        seed = seed
            .derivation(&runtime_dependent_drv_path())
            .output(DEPENDENT_DERIVATION_STORE_HASH)
            .build_status(BuildStatus::Completed)
            .runtime_depends_on(&never_copy_upstream_drv_path())
            .cached_output(&runtime_dependent_drv_path())
            .derivation(&format!("{}-fresh.drv", "f".repeat(32)))
            .output(FRESH_OUT)
            .into_cache(CacheId::now_v7());
        for upstream in upstreams {
            seed = seed.upstream(
                upstream.id,
                upstream.url,
                upstream.key,
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            );
            if upstream.never_copy_to_cache {
                seed = seed.never_copy_to_cache();
            }
        }
        seed.into_database().await
    }

    fn state_allowing_loopback_upstreams(
        db: &gradient_fixtures::database::TestDatabase,
        policy: Option<Arc<dyn WorkerJobPolicy>>,
    ) -> Arc<ServerState> {
        let mut state = TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(db.connection())
            .config(|c| {
                c.outbound.allowed_non_public_network_targets =
                    vec!["127.0.0.0/8".to_owned(), "::1/128".to_owned()]
            });
        if let Some(policy) = policy {
            state = state.worker_job_policy(policy);
        }
        state.build()
    }

    fn state_allowing_loopback_with_project_isolation(
        db: &gradient_fixtures::database::TestDatabase,
    ) -> Arc<ServerState> {
        TestState::new()
            .worker_db(db.connection())
            .web_db(db.connection())
            .cache_db(db.connection())
            .config(|c| {
                c.trust.isolate_projects = true;
                c.outbound.allowed_non_public_network_targets =
                    vec!["127.0.0.0/8".to_owned(), "::1/128".to_owned()]
            })
            .build()
    }

    async fn ask(
        handles: &SessionHandles,
        worker: &str,
        project: ProjectId,
        paths: &[String],
        mode: QueryMode,
    ) -> Vec<gradient_wire::types::CachedPath> {
        let sizes = vec![Some(1); paths.len()];
        query(
            handles,
            worker,
            CacheQueryJob::for_test_project(project),
            paths,
            if matches!(mode, QueryMode::Push) {
                &sizes
            } else {
                &[]
            },
            mode,
            false,
        )
        .await
        .unwrap()
    }

    async fn output_hold(
        db: &gradient_fixtures::database::TestDatabase,
        hash: &str,
    ) -> (Option<String>, Option<CacheUpstreamId>) {
        let output = db
            .rows::<gradient_entity::derivation_output::Entity>()
            .await
            .into_iter()
            .find(|o| o.hash.as_deref() == Some(hash))
            .expect("the output exists");
        (output.external_url, output.verified_by_upstream)
    }

    #[tokio::test]
    async fn pull_falls_back_to_the_upstream_holding_a_missing_input() {
        let (never_copy, normal) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
        let (server, key) = upstream_serving_held_narinfo().await;
        let unused = upstream_never_asked().await;
        let db = database_with_outputs(
            Some(never_copy),
            &[
                SeededUpstream {
                    id: never_copy,
                    url: &server.uri(),
                    key: &key,
                    never_copy_to_cache: true,
                },
                SeededUpstream {
                    id: normal,
                    url: &unused.uri(),
                    key: &key,
                    never_copy_to_cache: false,
                },
            ],
        )
        .await;
        let project = fixture_project_id(&db).await;
        let state = state_allowing_loopback_upstreams(&db, None);
        let handles = SessionHandles::from_state(&state);

        let answer = ask(&handles, "worker", project, &[held_path()], QueryMode::Pull).await;

        assert!(
            answer.len() == 1
                && answer[0].cached
                && answer[0].path == held_path()
                && answer[0].url.as_ref().is_some_and(|url| url
                    .as_full_url_with_access_credential_query()
                    .starts_with(&server.uri())),
            "{answer:?}"
        );
        drop((handles, state));
        db.finish().await;
        unused.verify().await;
    }

    #[tokio::test]
    async fn pull_uses_the_holding_upstream_even_if_the_project_does_not_list_it() {
        let never_copy = CacheUpstreamId::now_v7();
        let (server, key) = upstream_serving_held_narinfo().await;
        let db = database_with_outputs(
            Some(never_copy),
            &[SeededUpstream {
                id: never_copy,
                url: &server.uri(),
                key: &key,
                never_copy_to_cache: true,
            }],
        )
        .await;
        db.execute("DELETE FROM project_cache").await;
        let project = fixture_project_id(&db).await;
        let state = state_allowing_loopback_upstreams(&db, None);
        let handles = SessionHandles::from_state(&state);

        let answer = ask(&handles, "worker", project, &[held_path()], QueryMode::Pull).await;

        assert!(
            answer.len() == 1 && answer[0].cached && answer[0].url.is_some(),
            "{answer:?}"
        );
        drop((handles, state));
        db.finish().await;
    }

    #[tokio::test]
    async fn isolated_pull_ignores_unlisted_upstream_hold_and_releases_it() {
        let never_copy = CacheUpstreamId::now_v7();
        let (server, key) = upstream_serving_held_narinfo().await;
        let db = database_with_outputs(
            Some(never_copy),
            &[SeededUpstream {
                id: never_copy,
                url: &server.uri(),
                key: &key,
                never_copy_to_cache: true,
            }],
        )
        .await;
        let project = fixture_project_id(&db).await;
        let state = state_allowing_loopback_with_project_isolation(&db);
        let handles = SessionHandles::from_state(&state);

        let listed = ask(&handles, "worker", project, &[held_path()], QueryMode::Pull).await;
        assert!(listed.len() == 1 && listed[0].cached, "{listed:?}");

        db.execute("DELETE FROM project_cache").await;
        let unlisted = ask(&handles, "worker", project, &[held_path()], QueryMode::Pull).await;
        assert!(unlisted.iter().all(|path| !path.cached), "{unlisted:?}");
        assert_eq!(output_hold(&db, HELD_OUT).await, (None, None));

        ask(
            &handles,
            "worker",
            project,
            &[fresh_path()],
            QueryMode::Push,
        )
        .await;
        assert_eq!(output_hold(&db, FRESH_OUT).await, (None, None));
        drop((handles, state));
        db.finish().await;
    }

    async fn push_of_a_path_that_a_never_copy_upstream_has(
        upload_never_copy_paths: bool,
    ) -> (bool, Option<CacheUpstreamId>) {
        let never_copy = CacheUpstreamId::now_v7();
        let (server, key) = upstream_serving_held_narinfo().await;
        let db = database_with_outputs(
            None,
            &[SeededUpstream {
                id: never_copy,
                url: &server.uri(),
                key: &key,
                never_copy_to_cache: true,
            }],
        )
        .await;
        let project = fixture_project_id(&db).await;
        let state = state_allowing_loopback_upstreams(&db, None);
        let handles = SessionHandles::from_state(&state);

        let answer = query(
            &handles,
            "worker",
            CacheQueryJob {
                upload_never_copy_paths,
                ..CacheQueryJob::for_test_project(project)
            },
            &[held_path()],
            &[Some(1)],
            QueryMode::Push,
            false,
        )
        .await
        .unwrap();

        assert_eq!(answer.len(), 1, "{answer:?}");
        let (_, verified_by) = output_hold(&db, HELD_OUT).await;
        drop((handles, state));
        db.finish().await;
        (answer[0].cached, verified_by.filter(|id| *id == never_copy))
    }

    #[tokio::test]
    async fn a_push_query_of_an_sbom_job_reports_a_path_of_a_never_copy_upstream_as_not_cached() {
        let (cached, verified_by) = push_of_a_path_that_a_never_copy_upstream_has(true).await;
        assert!(!cached);
        assert_eq!(verified_by, None);
    }

    #[tokio::test]
    async fn a_build_job_still_does_not_copy_a_path_of_a_never_copy_upstream() {
        let (cached, verified_by) = push_of_a_path_that_a_never_copy_upstream_has(false).await;
        assert!(cached);
        assert!(verified_by.is_some());
    }

    #[tokio::test]
    async fn push_query_fails_when_the_never_copy_output_cannot_be_recorded() {
        let never_copy = CacheUpstreamId::now_v7();
        let (server, key) = upstream_serving_held_narinfo().await;
        let db = database_with_outputs(
            None,
            &[SeededUpstream {
                id: never_copy,
                url: &server.uri(),
                key: &key,
                never_copy_to_cache: true,
            }],
        )
        .await;
        db.execute("DROP FUNCTION recompute_missing_runtime_deps(text[])")
            .await;
        let project = fixture_project_id(&db).await;
        let state = state_allowing_loopback_upstreams(&db, None);
        let handles = SessionHandles::from_state(&state);

        let answer = query(
            &handles,
            "worker",
            CacheQueryJob::for_test_project(project),
            &[held_path()],
            &[Some(1)],
            QueryMode::Push,
            false,
        )
        .await;

        assert!(answer.is_err(), "{answer:?}");
        drop((handles, state));
        db.finish().await;
    }

    #[tokio::test]
    async fn pull_does_not_ask_normal_upstreams() {
        let normal = CacheUpstreamId::now_v7();
        let unused = upstream_never_asked().await;
        let (_, key) = signed_narinfo_with_public_key(&held_path());
        let db = database_with_outputs(
            Some(normal),
            &[SeededUpstream {
                id: normal,
                url: &unused.uri(),
                key: &key,
                never_copy_to_cache: false,
            }],
        )
        .await;
        let project = fixture_project_id(&db).await;
        let state = state_allowing_loopback_upstreams(&db, None);
        let handles = SessionHandles::from_state(&state);

        let answer = ask(&handles, "worker", project, &[held_path()], QueryMode::Pull).await;

        assert!(answer.is_empty(), "{answer:?}");
        drop((handles, state));
        db.finish().await;
        unused.verify().await;
    }

    #[tokio::test]
    async fn a_pull_miss_clears_the_hold() {
        let never_copy = CacheUpstreamId::now_v7();
        let server = wiremock::MockServer::start().await;
        let (_, key) = signed_narinfo_with_public_key(&held_path());
        let db = database_with_outputs(
            Some(never_copy),
            &[SeededUpstream {
                id: never_copy,
                url: &server.uri(),
                key: &key,
                never_copy_to_cache: true,
            }],
        )
        .await;
        let project = fixture_project_id(&db).await;
        let state = state_allowing_loopback_upstreams(&db, None);
        let handles = SessionHandles::from_state(&state);
        let closure = || async {
            (
                shared_build_fetchable_and_missing_runtime_deps(
                    &db,
                    &never_copy_upstream_drv_path(),
                )
                .await,
                shared_build_fetchable_and_missing_runtime_deps(&db, &runtime_dependent_drv_path())
                    .await,
            )
        };
        gradient_db::graph::consistency::graph_consistency_report(&handles.db)
            .await
            .expect("the seed settles");
        let before = closure().await;

        let answer = ask(&handles, "worker", project, &[held_path()], QueryMode::Pull).await;

        let after = closure().await;
        let hold = output_hold(&db, HELD_OUT).await;
        let answers = db
            .texts(&format!(
                "SELECT store_hash FROM upstream_narinfo WHERE store_hash = '{HELD_OUT}'"
            ))
            .await;
        drop((handles, state));
        db.finish().await;
        assert!(answer.is_empty(), "{answer:?}");
        assert_eq!(hold, (None, None));
        assert!(answers.is_empty(), "{answers:?}");
        assert_eq!(
            before,
            ("true 0".to_owned(), "true 0".to_owned()),
            "before: the held producer and its runtime dependent"
        );
        assert_eq!(
            after,
            ("false 0".to_owned(), "false 1".to_owned()),
            "after: the held producer and its runtime dependent"
        );
    }

    #[tokio::test]
    async fn push_reports_cached_only_for_paths_a_never_copy_upstream_holds() {
        let (never_copy, normal) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
        let (server, key) = upstream_serving_held_narinfo().await;
        let unused = upstream_never_asked().await;
        let db = database_with_outputs(
            None,
            &[
                SeededUpstream {
                    id: never_copy,
                    url: &server.uri(),
                    key: &key,
                    never_copy_to_cache: true,
                },
                SeededUpstream {
                    id: normal,
                    url: &unused.uri(),
                    key: &key,
                    never_copy_to_cache: false,
                },
            ],
        )
        .await;
        let project = fixture_project_id(&db).await;
        let state = state_allowing_loopback_upstreams(&db, None);
        let handles = SessionHandles::from_state(&state);

        let answer = ask(
            &handles,
            "worker",
            project,
            &[held_path(), fresh_path()],
            QueryMode::Push,
        )
        .await;

        let cached: Vec<(String, bool)> = answer
            .iter()
            .map(|entry| (entry.path.clone(), entry.cached))
            .collect();
        let hold = output_hold(&db, HELD_OUT).await;
        let placeholders = state
            .memory
            .db
            .store_path_hashes_awaiting_unsigned_signature_placeholder
            .take_queued_store_path_hashes(project);
        drop((handles, state));
        db.finish().await;
        unused.verify().await;
        assert_eq!(cached, vec![(held_path(), true), (fresh_path(), false)]);
        assert!(
            hold.0
                .as_deref()
                .is_some_and(|url| url.starts_with(&server.uri()))
                && hold.1 == Some(never_copy),
            "{hold:?}"
        );
        assert!(placeholders.hashes().is_empty(), "{placeholders:?}");
    }

    #[tokio::test]
    async fn push_never_answers_drv_paths_from_an_upstream() {
        let never_copy = CacheUpstreamId::now_v7();
        let server = upstream_never_asked().await;
        let (_, key) = signed_narinfo_with_public_key(&held_path());
        let db = database_with_outputs(
            None,
            &[SeededUpstream {
                id: never_copy,
                url: &server.uri(),
                key: &key,
                never_copy_to_cache: true,
            }],
        )
        .await;
        let project = fixture_project_id(&db).await;
        let state = state_allowing_loopback_upstreams(&db, None);
        let handles = SessionHandles::from_state(&state);
        let drv = format!("/nix/store/{HELD_OUT}-held.drv");

        let answer = ask(
            &handles,
            "worker",
            project,
            std::slice::from_ref(&drv),
            QueryMode::Push,
        )
        .await;

        drop((handles, state));
        db.finish().await;
        server.verify().await;
        assert!(
            answer.len() == 1 && answer[0].path == drv && !answer[0].cached,
            "{answer:?}"
        );
    }

    #[tokio::test]
    async fn a_restricted_worker_gets_no_never_copy_url_its_policy_refuses() {
        let never_copy = CacheUpstreamId::now_v7();
        let server = upstream_never_asked().await;
        let (_, key) = signed_narinfo_with_public_key(&held_path());
        let db = database_with_outputs(
            Some(never_copy),
            &[SeededUpstream {
                id: never_copy,
                url: &server.uri(),
                key: &key,
                never_copy_to_cache: true,
            }],
        )
        .await;
        let project = fixture_project_id(&db).await;
        let state = state_allowing_loopback_upstreams(
            &db,
            Some(Arc::new(TrustedUpstreamOnly("other-1:key".to_owned()))),
        );
        let handles = SessionHandles::from_state(&state);

        let pulled = ask(
            &handles,
            "restricted",
            project,
            &[held_path()],
            QueryMode::Pull,
        )
        .await;
        let pushed = ask(
            &handles,
            "restricted",
            project,
            &[held_path()],
            QueryMode::Push,
        )
        .await;

        let hold = output_hold(&db, HELD_OUT).await;
        drop((handles, state));
        db.finish().await;
        server.verify().await;
        assert!(pulled.is_empty(), "{pulled:?}");
        assert!(pushed.len() == 1 && !pushed[0].cached, "{pushed:?}");
        assert_eq!(hold.1, Some(never_copy));
    }

    #[tokio::test]
    async fn a_project_or_cache_is_answered_only_with_the_content_variant_it_trusts() {
        use gradient_fixtures::store_path_content_variants::{
            SECOND_KEY, SHARED, UNTRUSTED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        readers
            .db
            .execute("UPDATE cached_path SET file_size = 1099511627776")
            .await;
        let state = TestState::new()
            .worker_db(readers.db.connection())
            .web_db(readers.db.connection())
            .cache_db(readers.db.connection())
            .nar_storage(s3_nar_storage())
            .build();
        let handles = SessionHandles::from_state(&state);
        let shared = format!("/nix/store/{SHARED}-shared");
        let untrusted = format!("/nix/store/{UNTRUSTED}-untrusted");
        let ask = async |path: &str, mode: QueryMode| {
            query(
                &handles,
                "w1",
                CacheQueryJob::for_test_project(readers.project_b),
                &[path.to_owned()],
                &[Some(1)],
                mode,
                false,
            )
            .await
            .unwrap()
        };

        let pulled = ask(&shared, QueryMode::Pull).await;
        assert!(
            pulled.len() == 1
                && pulled[0].nar_hash.as_deref() == Some("sha256:second")
                && pulled[0]
                    .url
                    .as_ref().map(gradient_wire::types::UrlWithSecretQuery::as_full_url_with_access_credential_query)
                    .is_some_and(|url| url.contains(&SECOND_KEY[2..])),
            "Project B trusts only its own variant of the shared hash, so the answer carries the NAR hash and the download link of that variant: {pulled:?}"
        );
        let pulled_untrusted = ask(&untrusted, QueryMode::Pull).await;
        let pushed_untrusted = ask(&untrusted, QueryMode::Push).await;
        assert!(
            pulled_untrusted.is_empty()
                && pushed_untrusted.len() == 1
                && !pushed_untrusted[0].cached
                && pushed_untrusted[0].url.is_none(),
            "Project B trusts no variant of this hash, so a pull gets no entry and a push hears that the path is not cached: {pulled_untrusted:?} {pushed_untrusted:?}"
        );

        let mut served = Vec::new();
        for cache in [readers.cache_one, readers.cache_two] {
            let answer = query_for_cache(
                &handles,
                cache,
                std::slice::from_ref(&shared),
                QueryMode::Pull,
            )
            .await
            .unwrap();
            served.push(answer.first().and_then(|entry| entry.nar_hash.clone()));
        }
        assert!(
            served[0].is_some()
                && served[0].as_deref() != Some("sha256:second")
                && served[1].as_deref() == Some("sha256:second"),
            "Each cache answers with the variant it serves: cache C1 with the variant of project A, cache C2 with the variant of project B: {served:?}"
        );
        drop((handles, state));
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn push_cache_query_answers_during_cached_path_signature_insert_lock_and_stored_hash_enters_placeholder_queue()
     {
        use gradient_fixtures::store_path_content_variants::{
            SHARED, two_variants_of_one_hash_and_one_untrusted_hash,
        };
        use sea_orm::{ConnectionTrait, TransactionTrait};

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let state = TestState::new()
            .worker_db(readers.db.connection())
            .web_db(readers.db.connection())
            .cache_db(readers.db.connection())
            .build();
        let handles = SessionHandles::from_state(&state);
        let insert_lock = readers
            .db
            .connection()
            .begin()
            .await
            .expect("a transaction starts");
        insert_lock
            .execute_unprepared("LOCK TABLE cached_path_signature IN EXCLUSIVE MODE")
            .await
            .expect("the lock is taken");

        let pushed = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            query(
                &handles,
                "w1",
                CacheQueryJob::for_test_project(readers.project_b),
                &[format!("/nix/store/{SHARED}-shared")],
                &[Some(1)],
                QueryMode::Push,
                false,
            ),
        )
        .await
        .expect("the push answer does not wait for the placeholder insert")
        .unwrap();
        insert_lock.rollback().await.expect("the lock is released");

        assert_eq!(
            (
                pushed.iter().map(|entry| entry.cached).collect::<Vec<_>>(),
                state
                    .memory
                    .db
                    .store_path_hashes_awaiting_unsigned_signature_placeholder
                    .take_queued_store_path_hashes(readers.project_b)
                    .hashes(),
            ),
            (vec![true], HashSet::from([SHARED.to_owned()]))
        );
        drop((handles, state));
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn pull_answer_does_not_include_signature_of_other_projects_private_cache() {
        use gradient_fixtures::store_path_content_variants::{
            SECOND_KEY, SHARED, two_variants_of_one_hash_and_one_untrusted_hash,
        };

        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        readers
            .db
            .execute(&format!(
                "CREATE TEMP TABLE private_cache AS SELECT * FROM cache WHERE id = '{}'; \
                 UPDATE private_cache SET id = uuidv7(), name = 'private-cache-of-another-project'; \
                 INSERT INTO cache SELECT * FROM private_cache; \
                 INSERT INTO cached_path_signature (id, cached_path, cache, signature, signing_allowed_at, fetch_count, created_at) \
                 SELECT uuidv7(), signed.id, private_cache.id, convert_to('signature', 'UTF8'), now(), 0, now() \
                 FROM cached_path signed, private_cache WHERE signed.nar_object_storage_key = '{SECOND_KEY}'",
                readers.cache_one,
            ))
            .await;
        let state = TestState::new()
            .worker_db(readers.db.connection())
            .web_db(readers.db.connection())
            .cache_db(readers.db.connection())
            .nar_storage(s3_nar_storage())
            .build();
        let handles = SessionHandles::from_state(&state);
        let shared = format!("/nix/store/{SHARED}-shared");

        let pulled_by_project_b = query(
            &handles,
            "w1",
            CacheQueryJob::for_test_project(readers.project_b),
            std::slice::from_ref(&shared),
            &[Some(1)],
            QueryMode::Pull,
            false,
        )
        .await
        .unwrap();
        let pulled_from_cache_two = query_for_cache(
            &handles,
            readers.cache_two,
            std::slice::from_ref(&shared),
            QueryMode::Pull,
        )
        .await
        .unwrap();

        for answer in [&pulled_by_project_b, &pulled_from_cache_two] {
            let signatures = answer
                .first()
                .and_then(|entry| entry.signatures.clone())
                .unwrap_or_default();
            assert!(
                signatures.len() == 1
                    && !signatures
                        .iter()
                        .any(|signature| signature.contains("private-cache-of-another-project")),
                "Neither Project B nor cache C2 can read the private cache. Only the signatures of cache C2 appear in the answer: {signatures:?}"
            );
        }

        readers
            .db
            .execute("UPDATE cached_path_signature SET previous_signing_key_signature = signature, signature = NULL")
            .await;
        let pulled_after_key_rotation = query_for_cache(
            &handles,
            readers.cache_two,
            std::slice::from_ref(&shared),
            QueryMode::Pull,
        )
        .await
        .unwrap();
        assert_eq!(
            pulled_after_key_rotation[0].signatures, pulled_from_cache_two[0].signatures,
            "The answer keeps the signature of the previous key until the path is signed again"
        );
        drop((handles, state));
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn a_push_query_with_mismatched_sizes_is_an_error() {
        let state = make_state();
        let paths = vec!["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo".to_string()];
        assert!(
            query(
                &SessionHandles::from_state(&state),
                "w1",
                CacheQueryJob::for_test_project(ProjectId::nil()),
                &paths,
                &[],
                QueryMode::Push,
                false
            )
            .await
            .is_err(),
            "a Push query must carry one size per path"
        );
    }

    fn s3_nar_storage() -> gradient_storage::NarStore {
        gradient_storage::NarStore::s3(
            "bucket",
            "us-east-1",
            Some("http://127.0.0.1:1"),
            Some("key"),
            Some("secret"),
            "",
            false,
            gradient_storage::S3Timeouts::default(),
        )
        .expect("an S3 client builds and presigns without a network")
    }

    fn make_s3_state() -> Arc<ServerState> {
        cache_state_builder().nar_storage(s3_nar_storage()).build()
    }

    #[tokio::test]
    async fn a_download_link_counts_as_a_read_of_the_path() {
        let hash = "a".repeat(32);
        let stored = gradient_entity::cached_path::Model {
            hash: hash.clone(),
            nar_object_storage_key: hash.clone(),
            file_hash: Some("sha256:f".into()),
            file_size: Some(8 * 1024 * 1024 * 1024),
            ..Default::default()
        };
        let empty = Vec::<gradient_entity::cached_path::Model>::new;
        let db = mock_db()
            .append_query_results([
                vec![stored.clone()],
                vec![stored],
                empty(),
                empty(),
                empty(),
            ])
            .into_connection();
        let state = TestState::new()
            .cache_db(db)
            .nar_storage(s3_nar_storage())
            .build();
        let handles = SessionHandles::from_state(&state);
        let paths = [format!("/nix/store/{hash}-large")];
        let cache = CacheId::nil();

        query_for_cache(&handles, cache, &paths, QueryMode::Normal)
            .await
            .unwrap();
        assert!(handles.cache_traffic.pending_reads().is_empty());

        let found = query_for_cache(&handles, cache, &paths, QueryMode::Pull)
            .await
            .unwrap();
        assert!(found[0].url.is_some());
        assert_eq!(
            handles.cache_traffic.pending_reads(),
            [(StorePathReader::Cache(cache), hash, 1)]
        );
    }

    #[tokio::test]
    async fn push_answers_uncached_paths_without_any_grant() {
        let state = make_s3_state();
        let paths = vec![
            format!("/nix/store/{}-small", "a".repeat(32)),
            format!("/nix/store/{}-large", "b".repeat(32)),
        ];
        let sizes = [Some(1024), Some(8 * 1024 * 1024 * 1024)];
        let result = query(
            &SessionHandles::from_state(&state),
            "w1",
            CacheQueryJob::for_test_project(ProjectId::nil()),
            &paths,
            &sizes,
            QueryMode::Push,
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|c| !c.cached && c.url.is_none()));
    }

    #[tokio::test]
    async fn cache_query_propagates_db_error_as_err() {
        use sea_orm::{DbErr, RuntimeErr};
        let db = mock_db()
            .append_query_errors(vec![DbErr::Conn(RuntimeErr::Internal(
                "Connection pool timed out".to_string(),
            ))])
            .into_connection();
        let state = TestState::new().cache_db(db).build();
        let paths = vec!["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo".to_string()];
        assert!(
            query(
                &SessionHandles::from_state(&state),
                "w1",
                CacheQueryJob::for_test_project(ProjectId::nil()),
                &paths,
                &[],
                QueryMode::Pull,
                false
            )
            .await
            .is_err(),
            "DB error must propagate as Err, not a confident uncached result"
        );
    }

    #[tokio::test]
    async fn the_handler_refuses_a_two_path_external_query() {
        let state = make_state();
        let err = handle_cache_query(
            &SessionHandles::from_state(&state),
            "w1",
            CacheQueryJob::for_test_project(ProjectId::nil()),
            &["/nix/store/a-a".to_owned(), "/nix/store/b-b".to_owned()],
            &[],
            QueryMode::Pull,
            true,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("exactly one path"), "{err}");
    }

    #[tokio::test]
    async fn cache_query_empty_paths_returns_empty() {
        let state = make_state();

        assert!(
            query(
                &SessionHandles::from_state(&state),
                "w1",
                CacheQueryJob::for_test_project(ProjectId::nil()),
                &[],
                &[],
                QueryMode::Normal,
                false
            )
            .await
            .unwrap()
            .is_empty()
        );
        assert!(
            query(
                &SessionHandles::from_state(&state),
                "w1",
                CacheQueryJob::for_test_project(ProjectId::nil()),
                &[],
                &[],
                QueryMode::Push,
                false
            )
            .await
            .unwrap()
            .is_empty()
        );
        assert!(
            query(
                &SessionHandles::from_state(&state),
                "w1",
                CacheQueryJob::for_test_project(ProjectId::nil()),
                &[],
                &[],
                QueryMode::Pull,
                false
            )
            .await
            .unwrap()
            .is_empty()
        );
    }

    #[tokio::test]
    async fn cache_query_normal_uncached_returns_empty() {
        let state = make_state();
        let paths = vec!["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello".to_string()];
        let result = query(
            &SessionHandles::from_state(&state),
            "w1",
            CacheQueryJob::for_test_project(ProjectId::nil()),
            &paths,
            &[],
            QueryMode::Normal,
            false,
        )
        .await
        .unwrap();
        assert!(
            result.is_empty(),
            "Normal mode should not return uncached paths"
        );
    }

    #[tokio::test]
    async fn cache_query_pull_returns_only_what_it_can_serve() {
        let state = make_state();
        let paths = vec![
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo".to_string(),
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-bar".to_string(),
        ];

        let result = query(
            &SessionHandles::from_state(&state),
            "w1",
            CacheQueryJob::for_test_project(ProjectId::nil()),
            &paths,
            &[],
            QueryMode::Pull,
            false,
        )
        .await
        .unwrap();

        assert!(
            result.is_empty(),
            "an unserveable path is an omission, not an empty entry: {result:?}"
        );
    }

    #[tokio::test]
    async fn cache_query_push_uncached_returns_all_with_cached_false() {
        let state = make_state();
        let paths = vec![
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo".to_string(),
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-bar".to_string(),
        ];
        let result = query(
            &SessionHandles::from_state(&state),
            "w1",
            CacheQueryJob::for_test_project(ProjectId::nil()),
            &paths,
            &[None; 2],
            QueryMode::Push,
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.len(), 2, "Push should return all queried paths");
        for cp in &result {
            assert!(!cp.cached, "all should be uncached (empty DB): {}", cp.path);
            assert!(cp.url.is_none(), "local store -> no presigned URL");
            assert!(cp.file_size.is_none(), "Push carries no file_size");
            assert!(cp.nar_size.is_none(), "Push carries no nar_size");
            assert!(cp.nar_hash.is_none(), "Push carries no nar_hash");
            assert!(cp.references.is_none(), "Push carries no references");
            assert!(cp.signatures.is_none(), "Push carries no signatures");
            assert!(cp.deriver.is_none(), "Push carries no deriver");
            assert!(cp.ca.is_none(), "Push carries no ca");
        }
        let returned_paths: Vec<&str> = result.iter().map(|c| c.path.as_str()).collect();
        assert!(returned_paths.contains(&paths[0].as_str()));
        assert!(returned_paths.contains(&paths[1].as_str()));
    }

    #[tokio::test]
    async fn cache_scoped_query_rejects_push() {
        let state = make_state();
        let cache = CacheId::new(uuid::Uuid::now_v7());
        let paths = vec!["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo".to_string()];
        assert!(
            query_for_cache(
                &SessionHandles::from_state(&state),
                cache,
                &paths,
                QueryMode::Push
            )
            .await
            .unwrap()
            .is_empty()
        );
    }

    #[tokio::test]
    async fn cache_scoped_query_empty_returns_empty() {
        let state = make_state();
        let cache = CacheId::new(uuid::Uuid::now_v7());
        assert!(
            query_for_cache(
                &SessionHandles::from_state(&state),
                cache,
                &[],
                QueryMode::Normal
            )
            .await
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn expand_references_none_passthrough() {
        assert_eq!(expand_references(None), None);
    }

    #[test]
    fn expand_references_empty_string_empty_vec() {
        assert_eq!(expand_references(Some("")), Some(vec![]));
    }

    #[test]
    fn expand_references_mixed_forms() {
        let out = expand_references(Some("aaaa-a /nix/store/bbbb-b")).unwrap();
        assert_eq!(
            out,
            vec![
                "/nix/store/aaaa-a".to_string(),
                "/nix/store/bbbb-b".to_string(),
            ]
        );
    }

    #[test]
    fn expand_references_collapses_multiple_whitespace() {
        let out = expand_references(Some("aaaa-a   \t bbbb-b")).unwrap();
        assert_eq!(out.len(), 2);
    }
}
