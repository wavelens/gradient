/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use chrono::{NaiveDateTime, TimeDelta};
use futures::{StreamExt as _, TryStreamExt as _};
use gradient_core::upstream::{UpstreamNarinfo, UpstreamProbe, find_first_signed_upstream_narinfo};
use gradient_core::upstream_source::{
    UpstreamSource, fetch_from_upstream_caches, substitution_sources,
};
use gradient_db::caches::upstream::active_upstream_caches_by_cached_path_id;
use gradient_db::{DbContext, WorkerDb};
use gradient_entity::cache_upstream::Model as MCacheUpstream;
use gradient_entity::cached_path::{
    Column as CCachedPath, Entity as ECachedPath, Model as MCachedPath,
};
use gradient_entity::ids::CachedPathId;
use gradient_entity::nar_awaiting_store_path::{
    Column as CNarAwaiting, Entity as ENarAwaiting, Model as MNarAwaiting, Relation as RNarAwaiting,
};
use gradient_graph::{CachedNarAddedToStore, Graph};
use gradient_storage::nix_store::{
    DaemonConnection, HostNixStore, NarPathMetadata, decompress_nar, parse_nar_path_metadata,
};
use gradient_util::supervision::{Pass, PassError};
use harmonia_store_path::StorePath;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait as _, ConnectionTrait as _, EntityTrait as _, JoinType, QueryFilter as _,
    QuerySelect as _, RelationTrait as _, Value,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::{error, info, warn};

const INITIAL_DUE_IMPORT_COUNT: i64 = 256;
const MAX_NAR_IMPORTS_PER_PASS: i64 = 4096;
const MAX_IMPORT_RETRY_DELAY: TimeDelta = TimeDelta::minutes(60);
const MAX_CONCURRENT_NARINFO_LOOKUPS: usize = 16;

gradient_db::sql! {
    SELECT_DUE_IMPORT_PATHS_SQL = r#"
WITH RECURSIVE due_import(cached_path_id) AS (
    (SELECT q.cached_path_id FROM nar_awaiting_store_path q
     WHERE q.next_attempt_at <= $1
     ORDER BY q.next_attempt_at, q.cached_path_id
     LIMIT $2)
    UNION
    SELECT referenced.cached_path_id
    FROM due_import d
    JOIN cached_path dependent ON dependent.id = d.cached_path_id
    CROSS JOIN LATERAL unnest(string_to_array(dependent."references", ' ')) AS reference(token)
    JOIN cached_path provider
      ON provider.hash = left(regexp_replace(reference.token, '^.*/', ''), 32)
    JOIN nar_awaiting_store_path referenced ON referenced.cached_path_id = provider.id
    WHERE referenced.next_attempt_at <= $1
)
SELECT cp.* FROM cached_path cp
JOIN (SELECT cached_path_id FROM due_import LIMIT $3) batch ON batch.cached_path_id = cp.id
"#,
        params = [Now, Int(256), Int(4096)],
        tier = Sweep;

    INSERT_AWAITING_NAR_IMPORTS = "INSERT INTO nar_awaiting_store_path \
         (cached_path_id, attempts, next_attempt_at, created_at) \
         SELECT id, 0, $1, $1 FROM cached_path \
         WHERE nar_object_storage_key NOT LIKE '/nix/store/%' \
         ON CONFLICT DO NOTHING",
        params = [Now],
        tier = Sweep;
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImportPassCounts {
    pub imported: usize,
    pub waiting: usize,
    pub blocked: usize,
}

struct QueuedNarImport {
    cached_path: MCachedPath,
    queued: MNarAwaiting,
    metadata: NarPathMetadata,
}

enum ImportOutcome {
    Imported,
    Blocked(String),
    RetryLater(String),
    Waiting(Vec<StorePath>),
}

struct UpstreamCacheEndpoints {
    probes: Vec<UpstreamProbe>,
    sources: Vec<UpstreamSource>,
}

struct MissingReferenceDownload {
    metadata: NarPathMetadata,
    narinfo: UpstreamNarinfo,
}

type WaitingImport = (QueuedNarImport, Vec<StorePath>);

pub(crate) struct StagedNarImportLoop {
    db: DbContext,
    graph: Arc<Graph>,
    all_cached_paths_queued: AtomicBool,
}

impl StagedNarImportLoop {
    pub(crate) fn new(db: DbContext, graph: Arc<Graph>) -> Self {
        Self {
            db,
            graph,
            all_cached_paths_queued: AtomicBool::new(false),
        }
    }

    pub(crate) async fn run_once(&self) -> Result<ImportPassCounts> {
        let Some(host) = self.db.storage.nar_storage.host_store() else {
            return Ok(ImportPassCounts::default());
        };
        let db = &self.db.worker_db;
        if !self.all_cached_paths_queued.load(Ordering::Acquire) {
            backfill_nar_awaiting_store_path(db).await?;
            self.all_cached_paths_queued.store(true, Ordering::Release);
        }

        let mut counts = ImportPassCounts::default();
        let mut pending = Vec::new();
        for (cached_path, queued) in load_due_imports(db).await? {
            match parse_narinfo_fields(&cached_path) {
                Ok(metadata) => pending.push(QueuedNarImport {
                    cached_path,
                    queued,
                    metadata,
                }),
                Err(error) => {
                    let reason = format!("The stored metadata of this path is invalid: {error:#}");
                    block_import_permanently(db, cached_path.id, &reason).await?;
                    counts.blocked += 1;
                }
            }
        }
        if pending.is_empty() {
            return Ok(counts);
        }

        let pending = sort_imports_by_references(pending);
        let mut connection = host.daemon.connection().await?;
        let paths: HashSet<StorePath> = pending
            .iter()
            .flat_map(|import| {
                std::iter::once(&import.metadata.path).chain(&import.metadata.references)
            })
            .cloned()
            .collect();
        let mut valid = connection
            .valid_paths(&paths.into_iter().collect::<Vec<_>>())
            .await?;
        let mut retry_later = Vec::new();
        let mut waiting = self
            .import_queued_nars(
                host,
                &mut connection,
                pending,
                &mut valid,
                &mut counts,
                &mut retry_later,
            )
            .await?;
        if !waiting.is_empty() {
            self.fetch_unprovided_references(&mut connection, &waiting, &mut valid)
                .await?;
            let pending = waiting.into_iter().map(|(import, _)| import).collect();
            waiting = self
                .import_queued_nars(
                    host,
                    &mut connection,
                    pending,
                    &mut valid,
                    &mut counts,
                    &mut retry_later,
                )
                .await?;
        }
        counts.waiting = waiting.len() + retry_later.len();
        self.schedule_next_attempts(waiting, retry_later).await?;

        if counts.imported > 0 {
            info!(
                imported = counts.imported,
                waiting = counts.waiting,
                blocked = counts.blocked,
                "Imported queued NARs into the Nix store."
            );
        }
        Ok(counts)
    }

    async fn import_queued_nars(
        &self,
        host: &HostNixStore,
        connection: &mut DaemonConnection,
        imports: Vec<QueuedNarImport>,
        valid: &mut HashSet<StorePath>,
        counts: &mut ImportPassCounts,
        retry_later: &mut Vec<(QueuedNarImport, String)>,
    ) -> Result<Vec<WaitingImport>> {
        let mut waiting = Vec::new();
        for import in imports {
            match self.import_nar(host, connection, &import, valid).await? {
                ImportOutcome::Imported => counts.imported += 1,
                ImportOutcome::Blocked(reason) => {
                    block_import_permanently(&self.db.worker_db, import.cached_path.id, &reason)
                        .await?;
                    counts.blocked += 1;
                }
                ImportOutcome::RetryLater(error) => retry_later.push((import, error)),
                ImportOutcome::Waiting(missing) => waiting.push((import, missing)),
            }
        }
        Ok(waiting)
    }

    async fn import_nar(
        &self,
        host: &HostNixStore,
        connection: &mut DaemonConnection,
        import: &QueuedNarImport,
        valid: &mut HashSet<StorePath>,
    ) -> Result<ImportOutcome> {
        let metadata = &import.metadata;
        let path = &metadata.path;
        if valid.contains(path) {
            match connection.path_nar_hash(path).await? {
                Some(nar_hash) if nar_hash == metadata.nar_hash => {
                    connection.root_existing(path, &host.roots).await?;
                    self.cached_path_added_to_store(import).await?;
                    return Ok(ImportOutcome::Imported);
                }
                Some(_) => {
                    return Ok(ImportOutcome::Blocked(
                        "Another variant of this store path already exists in the Nix store."
                            .into(),
                    ));
                }
                None => {
                    valid.remove(path);
                }
            }
        }

        let missing: Vec<StorePath> = metadata
            .references
            .iter()
            .filter(|reference| *reference != path && !valid.contains(*reference))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Ok(ImportOutcome::Waiting(missing));
        }

        let key = &import.cached_path.nar_object_storage_key;
        let Some(nar) = self.db.storage.nar_storage.open_uncompressed(key).await? else {
            return Ok(ImportOutcome::Blocked(format!(
                "Storage has no staged NAR file {key}."
            )));
        };
        if let Err(add_error) = connection.add_nar(metadata, nar).await {
            error!(
                cached_path = %import.cached_path.id,
                error = format!("{add_error:#}"),
                "The nix daemon refused to import the queued NAR."
            );
            *connection = host.daemon.connection().await?;
            return Ok(ImportOutcome::RetryLater(format!("{add_error:#}")));
        }
        valid.insert(path.clone());
        if connection.path_nar_hash(path).await? != Some(metadata.nar_hash) {
            return Ok(ImportOutcome::Blocked(
                "Another writer added a different variant of this store path to the Nix store while the import ran."
                    .into(),
            ));
        }
        host.roots.add(path)?;
        self.cached_path_added_to_store(import).await?;
        Ok(ImportOutcome::Imported)
    }

    async fn cached_path_added_to_store(&self, import: &QueuedNarImport) -> Result<()> {
        // Staged zstd files stay in storage after an import. The orphan sweep can remove those files after the grace period for uploads, because a later upload of the same content can still write to that key.
        self.graph
            .send_cached_nar_added_to_store(CachedNarAddedToStore {
                cached_path_id: import.cached_path.id,
                store_path: format!("/nix/store/{}", import.metadata.path),
            })
            .await?;
        Ok(())
    }

    async fn fetch_unprovided_references(
        &self,
        connection: &mut DaemonConnection,
        waiting: &[WaitingImport],
        valid: &mut HashSet<StorePath>,
    ) -> Result<()> {
        let db = &self.db.worker_db;
        let awaited = load_next_retry_times(db, &missing_hashes(waiting)).await?;
        let ids: Vec<CachedPathId> = waiting
            .iter()
            .map(|(import, _)| import.cached_path.id)
            .collect();
        let upstreams_by_cached_path = active_upstream_caches_by_cached_path_id(db, &ids).await?;
        for (import, missing) in waiting {
            let Some(upstreams) = upstreams_by_cached_path.get(&import.cached_path.id) else {
                continue;
            };
            let unprovided: Vec<StorePath> = missing
                .iter()
                .filter(|path| {
                    !valid.contains(*path) && !awaited.contains_key(&path.hash().to_string())
                })
                .cloned()
                .collect();
            if unprovided.is_empty() {
                continue;
            }
            let fetched = self
                .fetch_and_import_missing_references(connection, &unprovided, upstreams)
                .await?;
            valid.extend(fetched);
        }
        Ok(())
    }

    pub(crate) async fn fetch_and_import_missing_references(
        &self,
        connection: &mut DaemonConnection,
        missing: &[StorePath],
        upstreams: &[MCacheUpstream],
    ) -> Result<HashSet<StorePath>> {
        let Some(host) = self.db.storage.nar_storage.host_store() else {
            return Ok(HashSet::new());
        };
        let endpoints =
            build_upstream_cache_endpoints(upstreams, &self.db.config.secrets.crypt_file).await;
        if endpoints.probes.is_empty() {
            return Ok(HashSet::new());
        }
        let downloads = self
            .collect_missing_narinfo(connection, missing, &endpoints.probes)
            .await?;
        self.import_nars_and_references(host, connection, downloads, &endpoints.sources)
            .await
    }

    async fn collect_missing_narinfo(
        &self,
        connection: &mut DaemonConnection,
        missing: &[StorePath],
        probes: &[UpstreamProbe],
    ) -> Result<HashMap<StorePath, MissingReferenceDownload>> {
        let mut downloads = HashMap::new();
        let mut seen: HashSet<StorePath> = missing.iter().cloned().collect();
        let mut level = missing.to_vec();
        while !level.is_empty() {
            let answers: Vec<(StorePath, Option<UpstreamNarinfo>)> = futures::stream::iter(level)
                .map(|path| async move {
                    let hash = path.hash().to_string();
                    let narinfo = find_first_signed_upstream_narinfo(
                        &self.db.worker_db,
                        &self.db.user_supplied_url_http_client,
                        probes,
                        &hash,
                    )
                    .await;
                    (path, narinfo)
                })
                .buffer_unordered(MAX_CONCURRENT_NARINFO_LOOKUPS)
                .collect()
                .await;

            let mut next_level = Vec::new();
            for (path, narinfo) in answers {
                let Some(narinfo) = narinfo else {
                    continue;
                };
                let info = &narinfo.path_info;
                if info.store_path.rsplit('/').next() != Some(path.to_string().as_str()) {
                    warn!(
                        store_path = %path,
                        answered = %info.store_path,
                        "The upstream cache answered with a narinfo for another store path. Skipping it."
                    );
                    continue;
                }
                let metadata = match parse_nar_path_metadata(
                    &info.store_path,
                    &info.nar_hash,
                    info.nar_size,
                    info.references.iter().map(String::as_str),
                    parse_deriver_path(info.deriver.as_deref()),
                    info.ca.as_deref().filter(|ca| !ca.is_empty()),
                ) {
                    Ok(metadata) => metadata,
                    Err(parse_error) => {
                        warn!(
                            store_path = %path,
                            error = format!("{parse_error:#}"),
                            "The narinfo of the upstream cache has invalid metadata. Skipping it."
                        );
                        continue;
                    }
                };
                for reference in &metadata.references {
                    if *reference != path && seen.insert(reference.clone()) {
                        next_level.push(reference.clone());
                    }
                }
                downloads.insert(path, MissingReferenceDownload { metadata, narinfo });
            }
            let present = connection.valid_paths(&next_level).await?;
            level = next_level
                .into_iter()
                .filter(|path| !present.contains(path))
                .collect();
        }
        Ok(downloads)
    }

    async fn import_nars_and_references(
        &self,
        host: &HostNixStore,
        connection: &mut DaemonConnection,
        mut downloads: HashMap<StorePath, MissingReferenceDownload>,
        sources: &[UpstreamSource],
    ) -> Result<HashSet<StorePath>> {
        let outside: Vec<StorePath> = downloads
            .values()
            .flat_map(|download| &download.metadata.references)
            .filter(|reference| !downloads.contains_key(*reference))
            .cloned()
            .collect();
        let mut present = connection.valid_paths(&outside).await?;
        let mut imported = HashSet::new();
        loop {
            let ready: Vec<StorePath> = downloads
                .iter()
                .filter(|(path, download)| {
                    download
                        .metadata
                        .references
                        .iter()
                        .all(|reference| reference == *path || present.contains(reference))
                })
                .map(|(path, _)| path.clone())
                .collect();
            if ready.is_empty() {
                return Ok(imported);
            }
            for path in ready {
                let Some(download) = downloads.remove(&path) else {
                    continue;
                };
                if self
                    .import_nar_from_cache(host, connection, &download, sources)
                    .await?
                {
                    present.insert(path.clone());
                    imported.insert(path);
                }
            }
        }
    }

    async fn import_nar_from_cache(
        &self,
        host: &HostNixStore,
        connection: &mut DaemonConnection,
        download: &MissingReferenceDownload,
        sources: &[UpstreamSource],
    ) -> Result<bool> {
        let path = &download.metadata.path;
        let info = &download.narinfo.path_info;
        let Some(source) = sources
            .iter()
            .find(|source| source.id == download.narinfo.upstream)
        else {
            return Ok(false);
        };
        let Some(object) = fetch_from_upstream_caches(
            &self.db.user_supplied_url_http_client,
            std::slice::from_ref(source),
            &info.url,
            None,
        )
        .await
        else {
            error!(
                store_path = %path,
                upstream = %source.id,
                url = %info.url,
                "The upstream cache has no NAR file at the URL its narinfo names."
            );
            return Ok(false);
        };
        let body = object.body.map_err(std::io::Error::other).boxed();
        let added = match decompress_nar(&info.compression, body) {
            Ok(nar) => connection.add_nar(&download.metadata, nar).await,
            Err(decompress_error) => Err(decompress_error),
        };
        if let Err(add_error) = added {
            warn!(
                store_path = %path,
                upstream = %source.id,
                error = format!("{add_error:#}"),
                "Can't add a reference from an upstream cache to the Nix store."
            );
            *connection = host.daemon.connection().await?;
            return Ok(false);
        }
        Ok(true)
    }

    async fn schedule_next_attempts(
        &self,
        waiting: Vec<WaitingImport>,
        retry_later: Vec<(QueuedNarImport, String)>,
    ) -> Result<()> {
        let db = &self.db.worker_db;
        let now = gradient_types::now();
        for (import, failure) in retry_later {
            schedule_retry(db, &import.queued, &failure, now).await?;
        }
        let hashes = missing_hashes(&waiting);
        let awaited = load_next_retry_times(db, &hashes).await?;
        let mut postponed = Vec::new();
        for (import, missing) in waiting {
            match missing
                .iter()
                .find(|path| !awaited.contains_key(&path.hash().to_string()))
            {
                Some(unavailable) => {
                    let failure = format!(
                        "The reference {unavailable} is not in the Nix store and no upstream cache provides it."
                    );
                    schedule_retry(db, &import.queued, &failure, now).await?;
                }
                None => postponed.push((import, missing)),
            }
        }
        if postponed.is_empty() {
            return Ok(());
        }

        let mut awaited = load_next_retry_times(db, &hashes).await?;
        for (import, missing) in postponed {
            let until = missing
                .iter()
                .filter_map(|path| awaited.get(&path.hash().to_string()))
                .max()
                .copied()
                .unwrap_or(now)
                .max(now);
            postpone_import(db, import.cached_path.id, until).await?;
            awaited.insert(import.metadata.path.hash().to_string(), until);
        }
        Ok(())
    }
}

pub(crate) async fn backfill_nar_awaiting_store_path(db: &WorkerDb) -> Result<u64> {
    let inserted = db
        .execute_raw(INSERT_AWAITING_NAR_IMPORTS.bind([Value::from(gradient_types::now())]))
        .await?;
    Ok(inserted.rows_affected())
}

async fn load_due_imports(db: &WorkerDb) -> Result<Vec<(MCachedPath, MNarAwaiting)>> {
    let cached_paths = ECachedPath::find()
        .from_raw_sql(SELECT_DUE_IMPORT_PATHS_SQL.bind([
            Value::from(gradient_types::now()),
            Value::BigInt(Some(INITIAL_DUE_IMPORT_COUNT)),
            Value::BigInt(Some(MAX_NAR_IMPORTS_PER_PASS)),
        ]))
        .all(db)
        .await?;
    let mut queued: HashMap<CachedPathId, MNarAwaiting> = ENarAwaiting::find()
        .filter(CNarAwaiting::CachedPathId.is_in(cached_paths.iter().map(|path| path.id)))
        .all(db)
        .await?
        .into_iter()
        .map(|row| (row.cached_path_id, row))
        .collect();
    let mut due: Vec<(MCachedPath, MNarAwaiting)> = cached_paths
        .into_iter()
        .filter_map(|path| {
            let row = queued.remove(&path.id)?;
            Some((path, row))
        })
        .collect();
    due.sort_by_key(|(path, row)| (row.next_attempt_at, path.id));
    Ok(due)
}

fn parse_narinfo_fields(path: &MCachedPath) -> Result<NarPathMetadata> {
    parse_nar_path_metadata(
        &format!("{}-{}", path.hash, path.package),
        &path.nar_hash,
        u64::try_from(path.nar_size)?,
        path.references.as_deref().unwrap_or_default().split(' '),
        parse_deriver_path(path.deriver.as_deref()),
        path.ca.as_deref().filter(|ca| !ca.is_empty()),
    )
}

fn parse_deriver_path(deriver: Option<&str>) -> Option<&str> {
    deriver
        .filter(|text| StorePath::from_base_path(text.rsplit('/').next().unwrap_or(text)).is_ok())
}

fn sort_imports_by_references(imports: Vec<QueuedNarImport>) -> Vec<QueuedNarImport> {
    let order = {
        let mut rows_by_path: HashMap<&StorePath, Vec<usize>> = HashMap::new();
        for (index, import) in imports.iter().enumerate() {
            rows_by_path
                .entry(&import.metadata.path)
                .or_default()
                .push(index);
        }
        let mut dependents = vec![Vec::new(); imports.len()];
        let mut unmet = vec![0_usize; imports.len()];
        for (index, import) in imports.iter().enumerate() {
            let references: HashSet<&StorePath> = import
                .metadata
                .references
                .iter()
                .filter(|reference| **reference != import.metadata.path)
                .collect();
            for &provider in references
                .into_iter()
                .filter_map(|reference| rows_by_path.get(reference))
                .flatten()
            {
                dependents[provider].push(index);
                unmet[index] += 1;
            }
        }
        let mut ready: VecDeque<usize> = (0..imports.len())
            .filter(|index| unmet[*index] == 0)
            .collect();
        let mut order = Vec::with_capacity(imports.len());
        while let Some(index) = ready.pop_front() {
            order.push(index);
            for &dependent in &dependents[index] {
                unmet[dependent] -= 1;
                if unmet[dependent] == 0 {
                    ready.push_back(dependent);
                }
            }
        }
        order.extend((0..imports.len()).filter(|index| unmet[*index] > 0));
        order
    };
    let mut slots: Vec<Option<QueuedNarImport>> = imports.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|index| slots.get_mut(index)?.take())
        .collect()
}

fn missing_hashes(waiting: &[WaitingImport]) -> Vec<String> {
    let hashes: HashSet<String> = waiting
        .iter()
        .flat_map(|(_, missing)| missing)
        .map(|path| path.hash().to_string())
        .collect();
    hashes.into_iter().collect()
}

async fn load_next_retry_times(
    db: &WorkerDb,
    hashes: &[String],
) -> Result<HashMap<String, NaiveDateTime>> {
    let mut queued_import_next_attempts: HashMap<String, NaiveDateTime> = HashMap::new();
    for chunk in hashes.chunks(1000) {
        let rows: Vec<(String, NaiveDateTime)> = ENarAwaiting::find()
            .select_only()
            .column(CCachedPath::Hash)
            .column(CNarAwaiting::NextAttemptAt)
            .join(JoinType::InnerJoin, RNarAwaiting::CachedPath.def())
            .filter(CCachedPath::Hash.is_in(chunk.iter().map(String::as_str)))
            .filter(CNarAwaiting::NextAttemptAt.is_not_null())
            .into_tuple()
            .all(db)
            .await?;
        for (hash, next_attempt_at) in rows {
            queued_import_next_attempts
                .entry(hash)
                .and_modify(|earliest| *earliest = (*earliest).min(next_attempt_at))
                .or_insert(next_attempt_at);
        }
    }
    Ok(queued_import_next_attempts)
}

async fn build_upstream_cache_endpoints(
    upstreams: &[MCacheUpstream],
    crypt_file: &str,
) -> UpstreamCacheEndpoints {
    let sources = substitution_sources(upstreams, crypt_file).await;
    let probes = sources
        .iter()
        .filter_map(|source| {
            let public_key = upstreams
                .iter()
                .find(|upstream| upstream.id == source.id)?
                .public_key
                .clone()?;
            Some(UpstreamProbe {
                id: source.id,
                url: source.url.clone(),
                public_key,
                http1_only: source.http1_only,
                credential: source.credential.clone(),
            })
        })
        .collect();
    UpstreamCacheEndpoints { probes, sources }
}

async fn block_import_permanently(
    db: &WorkerDb,
    cached_path: CachedPathId,
    reason: &str,
) -> Result<()> {
    ENarAwaiting::update_many()
        .col_expr(
            CNarAwaiting::NextAttemptAt,
            Expr::value(Option::<NaiveDateTime>::None),
        )
        .col_expr(CNarAwaiting::LastError, Expr::value(reason))
        .filter(CNarAwaiting::CachedPathId.eq(cached_path))
        .exec(db)
        .await?;
    Ok(())
}

async fn schedule_retry(
    db: &WorkerDb,
    queued: &MNarAwaiting,
    failure: &str,
    now: NaiveDateTime,
) -> Result<()> {
    let attempts = queued.attempts.saturating_add(1);
    let delay_minutes = 2_i64
        .saturating_pow(u32::try_from(attempts).unwrap_or(u32::MAX))
        .min(MAX_IMPORT_RETRY_DELAY.num_minutes());
    ENarAwaiting::update_many()
        .col_expr(CNarAwaiting::Attempts, Expr::value(attempts))
        .col_expr(CNarAwaiting::LastError, Expr::value(failure))
        .col_expr(
            CNarAwaiting::NextAttemptAt,
            Expr::value(now + TimeDelta::minutes(delay_minutes)),
        )
        .filter(CNarAwaiting::CachedPathId.eq(queued.cached_path_id))
        .exec(db)
        .await?;
    Ok(())
}

async fn postpone_import(
    db: &WorkerDb,
    cached_path: CachedPathId,
    until: NaiveDateTime,
) -> Result<()> {
    ENarAwaiting::update_many()
        .col_expr(CNarAwaiting::NextAttemptAt, Expr::value(until))
        .filter(CNarAwaiting::CachedPathId.eq(cached_path))
        .exec(db)
        .await?;
    Ok(())
}

impl Pass for StagedNarImportLoop {
    const NAME: &'static str = "nar-import";
    const BUDGET: Duration = Duration::from_secs(3600);
    const RUN_AT_START: bool = true;

    fn period(&self) -> Duration {
        Duration::from_secs(5)
    }

    async fn run(&self) -> Result<(), PassError> {
        self.run_once().await.map(|_| ()).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use gradient_daemon::mock::MockBackend;
    use gradient_entity::cache_upstream::UpstreamCredentialScheme;
    use gradient_entity::nar_awaiting_store_path;
    use gradient_entity::{cache, cache_upstream, cached_path, cached_path_signature, user};
    use gradient_fixtures::database::TestDatabase;
    use gradient_storage::NarStore;
    use gradient_storage::nix_store::{
        NarPathMetadata, make_single_file_nar_with_contents_and_metadata,
        make_single_file_nar_with_metadata, start_mock_nix_daemon_store_with_backend,
    };
    use gradient_types::ids::{CacheId, CacheUpstreamId, CachedPathId, CachedPathSignatureId};
    use harmonia_utils_hash::fmt::HashFormat as _;
    use std::io::Write as _;
    use tokio::task::JoinSet;

    const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

    fn make_test_store_path(n: usize, name: &str) -> StorePath {
        let mut hash = [b'0'; 32];
        let mut rest = n + 1;
        for slot in hash.iter_mut().rev() {
            *slot = NIX32[rest % 32];
            rest /= 32;
        }
        let hash = std::str::from_utf8(&hash).expect("nix32 is ascii");
        StorePath::from_base_path(&format!("{hash}-{name}")).expect("store path")
    }

    fn full_path(path: &StorePath) -> String {
        format!("/nix/store/{path}")
    }

    struct ImportLoopTestSetup {
        db: TestDatabase,
        backend: Arc<MockBackend>,
        nar: NarStore,
        import_loop: StagedNarImportLoop,
        cache: CacheId,
        owner: gradient_types::ids::UserId,
        crypt_file: String,
        _secret: tempfile::NamedTempFile,
        _server: JoinSet<anyhow::Result<()>>,
        _tmp: tempfile::TempDir,
    }

    impl ImportLoopTestSetup {
        async fn start() -> Self {
            let tmp = tempfile::tempdir().expect("tempdir");
            let (backend, nar, server) = start_mock_nix_daemon_store_with_backend(&tmp).await;
            let mut secret = tempfile::NamedTempFile::new().expect("secret file");
            secret
                .write_all(b"test-secret-key-32-bytes-padding!")
                .expect("secret written");
            let crypt_file = secret.path().to_string_lossy().into_owned();
            let db = TestDatabase::create().await;
            let owner = gradient_fixtures::rows::user();
            gradient_db::rows::insert::<user::Entity, _>(&db.connection(), owner.clone())
                .await
                .expect("user inserted");
            let configured_crypt_file = crypt_file.clone();
            let state = crate::test_support::build_test_server_state_with_running_graph_writer(
                nar.clone(),
                db.connection(),
                move |config| {
                    config.secrets.crypt_file = configured_crypt_file;
                    config.outbound.allowed_non_public_network_targets = vec!["127.0.0.0/8".into()];
                },
            )
            .await;
            let import_loop = StagedNarImportLoop::new(state.db(), Arc::clone(&state.graph));
            let mut setup = Self {
                db,
                backend,
                nar,
                import_loop,
                cache: CacheId::nil(),
                owner: owner.id,
                crypt_file,
                _secret: secret,
                _server: server,
                _tmp: tmp,
            };
            setup.cache = setup.insert_test_user_cache("claiming").await;
            setup
        }

        async fn insert_test_user_cache(&self, slug: &str) -> CacheId {
            let row = gradient_fixtures::rows::cache_with_id(CacheId::now_v7(), slug, self.owner);
            gradient_db::rows::insert::<cache::Entity, _>(&self.db.connection(), row)
                .await
                .expect("cache inserted")
                .id
        }

        async fn insert_active_upstream_cache(
            &self,
            cache: CacheId,
            url: &str,
            public_key: &str,
            bearer_token: Option<&str>,
        ) -> CacheUpstreamId {
            let row = cache_upstream::Model {
                active: true,
                encrypted_credential: bearer_token.map(|token| {
                    gradient_sources::encrypt_secret(&self.crypt_file, token)
                        .expect("token encrypted")
                }),
                credential_scheme: bearer_token.map(|_| UpstreamCredentialScheme::Bearer),
                ..gradient_fixtures::rows::external_upstream(
                    CacheUpstreamId::now_v7(),
                    cache,
                    url,
                    public_key,
                )
            };
            gradient_db::rows::insert::<cache_upstream::Entity, _>(&self.db.connection(), row)
                .await
                .expect("upstream inserted")
                .id
        }

        async fn insert_cached_nar_and_queued_import(
            &self,
            claiming_cache: CacheId,
            metadata: &NarPathMetadata,
            nar: &[u8],
            next_attempt_at: chrono::NaiveDateTime,
        ) -> CachedPathId {
            let id = CachedPathId::now_v7();
            let key = format!("{}-{}", metadata.path.hash(), id);
            let compressed = zstd::encode_all(nar, 1).expect("zstd");
            self.nar
                .put(&key, compressed.clone())
                .await
                .expect("staged NAR stored");
            let mut references: Vec<String> = metadata
                .references
                .iter()
                .map(ToString::to_string)
                .collect();
            references.sort();
            let row = cached_path::Model {
                id,
                hash: metadata.path.hash().to_string(),
                package: metadata.path.name().to_string(),
                nar_object_storage_key: key,
                file_hash: Some("sha256:staged".into()),
                file_size: Some(compressed.len() as i64),
                nar_size: metadata.nar_size as i64,
                nar_hash: metadata.nar_hash.as_base32().to_string(),
                references: Some(references.join(" ")),
                server_computed_hashes_and_sizes: true,
                created_at: next_attempt_at,
                ..Default::default()
            };
            let connection = self.db.connection();
            gradient_db::rows::insert::<cached_path::Entity, _>(&connection, row)
                .await
                .expect("cached path inserted");
            let claim = cached_path_signature::Model {
                id: CachedPathSignatureId::now_v7(),
                cached_path: id,
                cache: claiming_cache,
                created_at: next_attempt_at,
                ..Default::default()
            };
            gradient_db::rows::insert::<cached_path_signature::Entity, _>(&connection, claim)
                .await
                .expect("claim inserted");
            let queued = nar_awaiting_store_path::Model {
                cached_path_id: id,
                attempts: 0,
                last_error: None,
                next_attempt_at: Some(next_attempt_at),
                created_at: next_attempt_at,
            };
            gradient_db::rows::insert::<nar_awaiting_store_path::Entity, _>(&connection, queued)
                .await
                .expect("queued import inserted");
            id
        }

        async fn read_queued_nar_imports(&self) -> Vec<nar_awaiting_store_path::Model> {
            self.db.rows::<nar_awaiting_store_path::Entity>().await
        }

        async fn read_cached_path_by_id(&self, id: CachedPathId) -> cached_path::Model {
            cached_path::Entity::find_by_id(id)
                .one(&self.db.connection())
                .await
                .expect("cached path read")
                .expect("cached path exists")
        }

        fn add_to_store_nar_count(&self) -> usize {
            self.backend
                .0
                .journal
                .since(0)
                .into_iter()
                .filter(|entry| entry.op == "add_to_store_nar")
                .count()
        }

        async fn add_nar_to_host_store(
            &self,
            metadata: &NarPathMetadata,
            nar: &[u8],
            rooted: bool,
        ) {
            let host = self.nar.host_store().expect("host store");
            let mut connection = host.daemon.connection().await.expect("connection");
            if rooted {
                connection
                    .add_nar_and_root(metadata, nar, &host.roots)
                    .await
                    .expect("added with root");
            } else {
                connection.add_nar(metadata, nar).await.expect("added");
            }
        }

        fn has_gc_root(&self, path: &StorePath) -> bool {
            self.nar
                .host_store()
                .expect("host store")
                .roots
                .contains(path)
        }

        async fn finish(self) {
            self.db.finish().await;
        }
    }

    fn earlier(seconds: i64) -> chrono::NaiveDateTime {
        gradient_types::now() - chrono::Duration::seconds(seconds)
    }

    #[tokio::test]
    async fn imports_dependents_after_their_references_arrive() {
        let setup = ImportLoopTestSetup::start().await;
        let a = make_single_file_nar_with_metadata(make_test_store_path(1, "a"), vec![]);
        let b = make_single_file_nar_with_metadata(
            make_test_store_path(2, "b"),
            vec![a.0.path.clone()],
        );
        let b_id = setup
            .insert_cached_nar_and_queued_import(setup.cache, &b.0, &b.1, earlier(20))
            .await;
        let a_id = setup
            .insert_cached_nar_and_queued_import(setup.cache, &a.0, &a.1, earlier(10))
            .await;

        let counts = setup.import_loop.run_once().await.expect("pass");

        assert_eq!(counts.imported, 2);
        for (id, metadata) in [(a_id, &a.0), (b_id, &b.0)] {
            let row = setup.read_cached_path_by_id(id).await;
            assert_eq!(row.nar_object_storage_key, full_path(&metadata.path));
            assert!(setup.has_gc_root(&metadata.path));
        }
        assert!(setup.read_queued_nar_imports().await.is_empty());
        setup.finish().await;
    }

    #[tokio::test]
    async fn imports_long_chain_without_backoff() {
        const CHAIN: usize = 600;
        let setup = ImportLoopTestSetup::start().await;
        let mut chain: Vec<(NarPathMetadata, _)> = Vec::with_capacity(CHAIN);
        for n in 0..CHAIN {
            let references = chain
                .last()
                .map(|(m, _)| vec![m.path.clone()])
                .unwrap_or_default();
            chain.push(make_single_file_nar_with_metadata(
                make_test_store_path(n, "link"),
                references,
            ));
        }
        for (staged, (metadata, nar)) in chain.iter().rev().enumerate() {
            setup
                .insert_cached_nar_and_queued_import(
                    setup.cache,
                    metadata,
                    nar,
                    earlier(10_000 - staged as i64),
                )
                .await;
        }

        for _ in 0..3 {
            setup.import_loop.run_once().await.expect("pass");
            assert!(
                setup
                    .read_queued_nar_imports()
                    .await
                    .iter()
                    .all(|queued| queued.attempts == 0)
            );
        }

        assert!(setup.read_queued_nar_imports().await.is_empty());
        assert_eq!(setup.add_to_store_nar_count(), CHAIN);
        setup.finish().await;
    }

    #[tokio::test]
    async fn keeps_conflicting_variant_staged() {
        let setup = ImportLoopTestSetup::start().await;
        let path = make_test_store_path(3, "variant");
        let host =
            make_single_file_nar_with_contents_and_metadata(path.clone(), vec![], b"host".to_vec());
        let staged =
            make_single_file_nar_with_contents_and_metadata(path, vec![], b"staged".to_vec());
        setup.add_nar_to_host_store(&host.0, &host.1, true).await;
        let id = setup
            .insert_cached_nar_and_queued_import(setup.cache, &staged.0, &staged.1, earlier(10))
            .await;
        let key = setup
            .read_cached_path_by_id(id)
            .await
            .nar_object_storage_key;

        let counts = setup.import_loop.run_once().await.expect("pass");

        assert_eq!(counts.blocked, 1);
        let queued = setup.read_queued_nar_imports().await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].next_attempt_at, None);
        assert!(queued[0].last_error.is_some());
        assert_eq!(
            setup
                .read_cached_path_by_id(id)
                .await
                .nar_object_storage_key,
            key
        );
        assert!(setup.nar.exists(&key).await.expect("exists"));
        setup.finish().await;
    }

    #[tokio::test]
    async fn blocks_second_variant_of_same_path_in_one_batch() {
        let setup = ImportLoopTestSetup::start().await;
        let path = make_test_store_path(4, "twice");
        let first =
            make_single_file_nar_with_contents_and_metadata(path.clone(), vec![], b"one".to_vec());
        let second =
            make_single_file_nar_with_contents_and_metadata(path.clone(), vec![], b"two".to_vec());
        let first_id = setup
            .insert_cached_nar_and_queued_import(setup.cache, &first.0, &first.1, earlier(20))
            .await;
        let other_cache = setup.insert_test_user_cache("other").await;
        let second_id = setup
            .insert_cached_nar_and_queued_import(other_cache, &second.0, &second.1, earlier(10))
            .await;

        let counts = setup.import_loop.run_once().await.expect("pass");

        assert_eq!((counts.imported, counts.blocked), (1, 1));
        assert_eq!(
            setup
                .read_cached_path_by_id(first_id)
                .await
                .nar_object_storage_key,
            full_path(&path)
        );
        let queued = setup.read_queued_nar_imports().await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].cached_path_id, second_id);
        assert_eq!(queued[0].next_attempt_at, None);
        setup.finish().await;
    }

    #[tokio::test]
    async fn detects_variant_registered_during_add() {
        let setup = ImportLoopTestSetup::start().await;
        let path = make_test_store_path(5, "racing");
        let staged =
            make_single_file_nar_with_contents_and_metadata(path.clone(), vec![], b"ours".to_vec());
        let racing = make_single_file_nar_with_contents_and_metadata(
            path.clone(),
            vec![],
            b"theirs".to_vec(),
        );
        setup
            .backend
            .0
            .next_import_nar_by_path
            .lock()
            .expect("queued variant NARs")
            .insert(path.clone(), racing.1.to_vec());
        let id = setup
            .insert_cached_nar_and_queued_import(setup.cache, &staged.0, &staged.1, earlier(10))
            .await;
        let key = setup
            .read_cached_path_by_id(id)
            .await
            .nar_object_storage_key;

        let counts = setup.import_loop.run_once().await.expect("pass");

        assert_eq!(setup.add_to_store_nar_count(), 1);
        assert_eq!(counts.blocked, 1);
        let queued = setup.read_queued_nar_imports().await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].next_attempt_at, None);
        assert_eq!(
            setup
                .read_cached_path_by_id(id)
                .await
                .nar_object_storage_key,
            key
        );
        assert!(!setup.has_gc_root(&path));
        setup.finish().await;
    }

    #[tokio::test]
    async fn adopts_identical_path_without_transfer() {
        let setup = ImportLoopTestSetup::start().await;
        let present = make_single_file_nar_with_metadata(make_test_store_path(6, "same"), vec![]);
        setup
            .add_nar_to_host_store(&present.0, &present.1, false)
            .await;
        let adds_before = setup.add_to_store_nar_count();
        let id = setup
            .insert_cached_nar_and_queued_import(setup.cache, &present.0, &present.1, earlier(10))
            .await;

        let counts = setup.import_loop.run_once().await.expect("pass");

        assert_eq!(counts.imported, 1);
        assert_eq!(setup.add_to_store_nar_count(), adds_before);
        assert!(setup.has_gc_root(&present.0.path));
        assert_eq!(
            setup
                .read_cached_path_by_id(id)
                .await
                .nar_object_storage_key,
            full_path(&present.0.path)
        );
        setup.finish().await;
    }

    #[tokio::test]
    async fn resumes_half_finished_import() {
        let setup = ImportLoopTestSetup::start().await;
        let half = make_single_file_nar_with_metadata(make_test_store_path(7, "half"), vec![]);
        let id = setup
            .insert_cached_nar_and_queued_import(setup.cache, &half.0, &half.1, earlier(10))
            .await;
        setup.add_nar_to_host_store(&half.0, &half.1, true).await;
        assert_eq!(setup.read_queued_nar_imports().await.len(), 1);
        let adds_before = setup.add_to_store_nar_count();

        let counts = setup.import_loop.run_once().await.expect("pass");

        assert_eq!(counts.imported, 1);
        assert_eq!(setup.add_to_store_nar_count(), adds_before);
        assert!(setup.read_queued_nar_imports().await.is_empty());
        assert_eq!(
            setup
                .read_cached_path_by_id(id)
                .await
                .nar_object_storage_key,
            full_path(&half.0.path)
        );
        setup.finish().await;
    }

    fn build_signed_narinfo(
        metadata: &NarPathMetadata,
        keypair: &ed25519_compact::KeyPair,
    ) -> String {
        let nar_hash = metadata.nar_hash.as_base32().to_string();
        let full_references: Vec<String> = metadata.references.iter().map(full_path).collect();
        let fingerprint = format!(
            "1;{};{nar_hash};{};{}",
            full_path(&metadata.path),
            metadata.nar_size,
            full_references.join(",")
        );
        let signature = STANDARD.encode(*keypair.sk.sign(fingerprint, None));
        let references: Vec<String> = metadata
            .references
            .iter()
            .map(ToString::to_string)
            .collect();
        format!(
            "StorePath: {}\nURL: nar/{}.nar\nCompression: none\nFileHash: {nar_hash}\n\
             FileSize: {}\nNarHash: {nar_hash}\nNarSize: {}\nReferences: {}\n\
             Sig: upstream-1:{signature}\n",
            full_path(&metadata.path),
            metadata.path.hash(),
            metadata.nar_size,
            metadata.nar_size,
            references.join(" "),
        )
    }

    fn upstream_public_key(keypair: &ed25519_compact::KeyPair) -> String {
        format!("upstream-1:{}", STANDARD.encode(*keypair.pk))
    }

    async fn serve_path(
        server: &wiremock::MockServer,
        metadata: &NarPathMetadata,
        nar: &[u8],
        keypair: &ed25519_compact::KeyPair,
        bearer_token: &str,
    ) {
        use wiremock::matchers::{header, method, path};
        let authorized = format!("Bearer {bearer_token}");
        wiremock::Mock::given(method("GET"))
            .and(path(format!("/{}.narinfo", metadata.path.hash())))
            .and(header("authorization", authorized.as_str()))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(build_signed_narinfo(metadata, keypair)),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path(format!("/nar/{}.nar", metadata.path.hash())))
            .and(header("authorization", authorized.as_str()))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(nar.to_vec()))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn fetches_missing_reference_from_authenticated_upstream() {
        let setup = ImportLoopTestSetup::start().await;
        let keypair = ed25519_compact::KeyPair::generate();
        let server = wiremock::MockServer::start().await;
        let dependency = make_single_file_nar_with_metadata(make_test_store_path(8, "dep"), vec![]);
        let deeper = make_single_file_nar_with_metadata(
            make_test_store_path(9, "deeper"),
            vec![dependency.0.path.clone()],
        );
        let staged = make_single_file_nar_with_metadata(
            make_test_store_path(10, "top"),
            vec![deeper.0.path.clone()],
        );
        serve_path(&server, &dependency.0, &dependency.1, &keypair, "token").await;
        serve_path(&server, &deeper.0, &deeper.1, &keypair, "token").await;
        setup
            .insert_active_upstream_cache(
                setup.cache,
                &server.uri(),
                &upstream_public_key(&keypair),
                Some("token"),
            )
            .await;
        let id = setup
            .insert_cached_nar_and_queued_import(setup.cache, &staged.0, &staged.1, earlier(10))
            .await;

        let counts = setup.import_loop.run_once().await.expect("pass");

        assert_eq!(counts.imported, 1);
        assert_eq!(setup.add_to_store_nar_count(), 3);
        assert!(setup.read_queued_nar_imports().await.is_empty());
        assert_eq!(
            setup
                .read_cached_path_by_id(id)
                .await
                .nar_object_storage_key,
            full_path(&staged.0.path)
        );
        setup.finish().await;
    }

    #[tokio::test]
    async fn uses_upstreams_of_the_claiming_cache_only() {
        let setup = ImportLoopTestSetup::start().await;
        let keypair = ed25519_compact::KeyPair::generate();
        let claiming_upstream = wiremock::MockServer::start().await;
        let other_upstream = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&other_upstream)
            .await;
        let dependency =
            make_single_file_nar_with_metadata(make_test_store_path(11, "dep"), vec![]);
        let staged = make_single_file_nar_with_metadata(
            make_test_store_path(12, "top"),
            vec![dependency.0.path.clone()],
        );
        let other_cache = setup.insert_test_user_cache("other").await;
        setup
            .insert_active_upstream_cache(
                setup.cache,
                &claiming_upstream.uri(),
                &upstream_public_key(&keypair),
                None,
            )
            .await;
        setup
            .insert_active_upstream_cache(
                other_cache,
                &other_upstream.uri(),
                &upstream_public_key(&keypair),
                None,
            )
            .await;
        setup
            .insert_cached_nar_and_queued_import(setup.cache, &staged.0, &staged.1, earlier(10))
            .await;

        let counts = setup.import_loop.run_once().await.expect("pass");

        assert_eq!((counts.imported, counts.waiting), (0, 1));
        assert!(
            !claiming_upstream
                .received_requests()
                .await
                .expect("recorded")
                .is_empty()
        );
        other_upstream.verify().await;
        setup.finish().await;
    }

    #[tokio::test]
    async fn backs_off_when_reference_unavailable() {
        let setup = ImportLoopTestSetup::start().await;
        let dependency =
            make_single_file_nar_with_metadata(make_test_store_path(13, "gone"), vec![]);
        let staged = make_single_file_nar_with_metadata(
            make_test_store_path(14, "top"),
            vec![dependency.0.path.clone()],
        );
        setup
            .insert_cached_nar_and_queued_import(setup.cache, &staged.0, &staged.1, earlier(10))
            .await;

        let before = gradient_types::now();
        let counts = setup.import_loop.run_once().await.expect("pass");

        assert_eq!(counts.waiting, 1);
        let queued = setup.read_queued_nar_imports().await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].attempts, 1);
        let delay = queued[0].next_attempt_at.expect("retried later") - before;
        assert!(delay >= chrono::Duration::seconds(110) && delay <= chrono::Duration::seconds(130));
        assert!(
            queued[0]
                .last_error
                .as_deref()
                .expect("error recorded")
                .contains(&dependency.0.path.to_string())
        );
        setup.finish().await;
    }

    #[tokio::test]
    async fn backfill_adds_rows_for_zstd_keys_only() {
        let setup = ImportLoopTestSetup::start().await;
        let staged = make_single_file_nar_with_metadata(make_test_store_path(15, "zstd"), vec![]);
        let imported = make_single_file_nar_with_metadata(make_test_store_path(16, "host"), vec![]);
        let staged_id = setup
            .insert_cached_nar_and_queued_import(setup.cache, &staged.0, &staged.1, earlier(10))
            .await;
        let imported_id = setup
            .insert_cached_nar_and_queued_import(setup.cache, &imported.0, &imported.1, earlier(10))
            .await;
        setup
            .db
            .execute(&format!(
                "DELETE FROM nar_awaiting_store_path; \
                 UPDATE cached_path SET nar_object_storage_key = '{}' WHERE id = '{imported_id}';",
                full_path(&imported.0.path)
            ))
            .await;

        let worker_db = gradient_db::WorkerDb::new(setup.db.connection());
        let added = backfill_nar_awaiting_store_path(&worker_db)
            .await
            .expect("backfill");
        let added_again = backfill_nar_awaiting_store_path(&worker_db)
            .await
            .expect("backfill");

        assert_eq!((added, added_again), (1, 0));
        let queued = setup.read_queued_nar_imports().await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].cached_path_id, staged_id);
        assert_eq!(queued[0].attempts, 0);
        setup.finish().await;
    }
}
