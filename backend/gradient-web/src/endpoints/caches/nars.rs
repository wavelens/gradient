/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::helpers::{content_variant_served_by_cache, delete_nar_from_cache};
use super::refusal::CacheRefusal;
use crate::access::{
    Caller, ProjectItemAccessRequirement, ProjectItemLocation, can_access_project_resource,
    can_view_cache_people,
};
use crate::api_spec::CachePath;
use crate::audit::Audit;
use crate::authorization::ApiKeyContext;
use crate::error::{WebError, WebResult};
use crate::extractors::{JsonBody, Query};
use crate::helpers::{OptionExt, ok_json};
use crate::permissions::{CachePermission, cache_mask_grants};
use crate::resource::Resource;
use crate::scope::{CacheScope, Readable, Requires, RequiresOrJobToken, can};
use crate::store_paths::{original_text, stored_hash};
use anyhow::Context;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
pub use gradient_api_types::{
    CachedPathPinStateChangeCount, MAX_HASHES_PER_MISSING_REQUEST, MissingNarsRequest,
    MissingNarsResponse, NarDetail, NarStats, ProjectTaskKeepingPath,
};
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_db::cached_paths::{NarFilter, NarOrder, NarSummary};
use gradient_db::lookup::by_id;
use gradient_db::store_path_content_variant_reader_choice::get_content_variants_served_by_binary_cache_for_store_path_hashes;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

// axum's urlencoded query decoder cannot deserialize integer fields through a flattened struct.
// Pagination is a dedicated `Query<PaginationParams>` extractor for this reason.
#[derive(Debug, Deserialize, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct NarListQuery {
    pub hash: Option<String>,
    pub package: Option<String>,
    #[serde(default)]
    pub sort: Option<String>,
    #[serde(default)]
    pub order: Option<String>,
    pub pinned: Option<bool>,
}

#[derive(Debug, Deserialize, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PinUnpinClosureQuery {
    #[serde(default)]
    pub include_referenced_paths: bool,
}

fn build_nar_detail_from_cached_path_row_with_signature_references_pinning_user_and_store_path_mapper(
    path: MCachedPath,
    signature: MCachedPathSignature,
    references: Vec<String>,
    pinned_by_username: Option<String>,
    retaining_project_tasks: Vec<ProjectTaskKeepingPath>,
    retaining_project_tasks_truncated: bool,
    mapper: &StorePathMapper,
) -> NarDetail {
    NarDetail {
        store_path: original_text(mapper, path.as_store_path().base()),
        hash: original_text(mapper, path.hash),
        package: path.package,
        nar_size: Some(path.nar_size),
        file_size: path.file_size,
        file_hash: path.file_hash,
        nar_hash: Some(path.nar_hash),
        references: references
            .into_iter()
            .map(|reference| original_text(mapper, reference))
            .collect(),
        deriver: path.deriver.map(|deriver| original_text(mapper, deriver)),
        ca: path.ca,
        created_at: path.created_at,
        last_fetched_at: signature.last_fetched_at,
        fetch_count: signature.fetch_count,
        signed: signature.present_signatures().next().is_some(),
        pinned_at: signature.pinned_at,
        pinned_by_username,
        retaining_project_tasks,
        retaining_project_tasks_truncated,
    }
}

async fn viewable_project_tasks(
    db: &DbContext,
    caller: Caller<'_>,
    api_key: Option<&ApiKeyContext>,
    pairs: Vec<(MProject, MTask)>,
) -> WebResult<Vec<ProjectTaskKeepingPath>> {
    let bound_job = api_key.and_then(|key| key.job_binding);
    let mut can_view_by_project = std::collections::HashMap::<ProjectId, bool>::new();
    let mut viewable = Vec::with_capacity(pairs.len());
    for (project, task) in pairs {
        let location = ProjectItemLocation::ItemInTask {
            task: task.id,
            parent_exec_job: None,
        };
        if bound_job.is_some_and(|binding| !binding.allows_resource(location)) {
            continue;
        }
        let can_view = match can_view_by_project.get(&project.id) {
            Some(can_view) => *can_view,
            None => {
                let can_view = can_view_project(db, caller, api_key, &project).await?;
                can_view_by_project.insert(project.id, can_view);
                can_view
            }
        };
        if can_view {
            viewable.push(ProjectTaskKeepingPath {
                project: project.name,
                project_display_name: project.display_name,
                task: task.name,
                task_display_name: task.display_name,
            });
        }
    }
    Ok(viewable)
}

async fn can_view_project(
    db: &DbContext,
    caller: Caller<'_>,
    api_key: Option<&ApiKeyContext>,
    project: &MProject,
) -> WebResult<bool> {
    match can_access_project_resource(
        &db.web_db,
        caller,
        api_key,
        project,
        ProjectItemLocation::ProjectAsWhole,
        ProjectItemAccessRequirement::PublicProjectOrCanViewProject,
        Resource::Project,
    )
    .await
    {
        Ok(()) => Ok(true),
        Err(error) if error.status() == StatusCode::NOT_FOUND => Ok(false),
        Err(error) => Err(error),
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct NarAvailable {
    pub available: bool,
}

const DEFAULT_PER_PAGE: u64 = 50;
const MAX_PER_PAGE: u64 = 200;

type PaginatedNarSummary = Paginated<NarSummary>;

#[utoipa::path(
    get,
    path = "/caches/{cache}/nars",
    operation_id = "listCacheNars",
    tag = "caches",
    summary = "List cached NARs",
    description = "Return a paginated list of NARs (cached store paths) with a current signature from this cache. Use `pinned=true` to list pinned paths only. Use `pinned=false` to list unpinned paths only. Only members of the cache see `pinned_by_username`. Public caches allow anonymous access. Other caches require `readStore`.",
    params(CachePath, NarListQuery, PaginationParams),
    responses((status = OK, description = "Paginated NAR list", body = PaginatedNarSummary), WebError)
)]
pub async fn list(
    CacheScope {
        cache,
        db,
        user,
        api_key,
        ..
    }: CacheScope<Readable>,
    Query(q): Query<NarListQuery>,
    Query(pagination): Query<PaginationParams>,
) -> WebResult<Json<BaseResponse<Paginated<NarSummary>>>> {
    let per_page = pagination
        .per_page
        .unwrap_or(DEFAULT_PER_PAGE)
        .clamp(1, MAX_PER_PAGE);
    let page = pagination.page.unwrap_or(1).max(1);
    let offset = (page - 1) * per_page;

    let ascending = matches!(q.order.as_deref(), Some("asc"));
    let order = match q.sort.as_deref().unwrap_or("created_at") {
        "package" => NarOrder::PackageName,
        "nar_size" => NarOrder::NarSize,
        "file_size" => NarOrder::FileSize,
        "last_fetched_at" => NarOrder::LastFetchedAt,
        "pinned_at" => NarOrder::PinnedAt,
        _ => NarOrder::CreatedAt,
    };
    let mapper = db.cache_mapper(cache.id);
    let hash_prefix = match q.hash.as_deref().filter(|s| !s.is_empty()) {
        Some(prefix) => match mapper.inbound_prefix(prefix) {
            Some(stored) => Some(stored),
            None => {
                return Ok(ok_json(Paginated {
                    items: Vec::new(),
                    total: 0,
                    page,
                    per_page,
                }));
            }
        },
        None => None,
    };
    let caller = Caller::from_user_and_api_key(&user, api_key.as_ref());
    let cache_mask = caller_cache_mask(&db.web_db, caller, cache.id, api_key.as_ref()).await?;
    let can_view_cache = cache_mask_grants(cache_mask, CachePermission::ViewCache);
    let filter = NarFilter {
        cache: cache.id,
        hash_prefix: hash_prefix.as_deref(),
        package: q.package.as_deref().filter(|s| !s.is_empty()),
        pinned: q.pinned,
        include_unsigned_paths: cache_mask_grants(cache_mask, CachePermission::WriteStore),
    };

    let shows_people = can_view_cache_people(
        &db.web_db,
        Caller::from_user_and_api_key(&user, api_key.as_ref()),
        api_key.as_ref(),
        cache.id,
    )
    .await?;
    let total = gradient_db::cached_paths::count_in_cache(&db.web_db, filter).await?;
    let items = gradient_db::cached_paths::page_in_cache(
        &db.web_db, filter, order, ascending, per_page, offset,
    )
    .await?
    .into_iter()
    .map(|item| NarSummary {
        hash: original_text(&mapper, item.hash),
        store_path: original_text(&mapper, item.store_path),
        pinned_by_username: item.pinned_by_username.filter(|_| shows_people),
        ..item
    })
    .collect();

    Ok(ok_json(Paginated {
        items,
        total,
        page,
        per_page,
    }))
}

#[utoipa::path(
    get,
    path = "/caches/{cache}/nars/{hash}",
    operation_id = "getCacheNar",
    tag = "caches",
    summary = "Get NAR detail",
    description = "Returns full metadata for a NAR signed by this cache, including references,\nderiver, content-addressed flag, fetch count, and signature presence.\nThe name of the pinning user is only visible with `viewCache`.\nPublic caches allow anonymous access; otherwise requires `readStore`.",
    params(CachePath, ("hash" = String, Path)),
    responses((status = OK, description = "NAR detail", body = NarDetail), WebError)
)]
pub async fn show(
    CacheScope {
        cache,
        db,
        params,
        user,
        api_key,
        ..
    }: CacheScope<Readable>,
) -> WebResult<Json<BaseResponse<NarDetail>>> {
    let hash: String = params.param("hash")?;
    let mapper = db.cache_mapper(cache.id);
    let hash = stored_hash(&mapper, &hash)?;

    let cp = content_variant_served_by_cache(&db.web_db, cache.id, &hash)
        .await?
        .or_not_found(Resource::Path)?;
    let sig = gradient_db::cached_paths::signature_in_cache(&db.web_db, cp.id, cache.id)
        .await?
        .or_not_found(Resource::Signature)?;
    let references = cp
        .references
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let caller = Caller::from_user_and_api_key(&user, api_key.as_ref());
    let shows_people =
        can_view_cache_people(&db.web_db, caller, api_key.as_ref(), cache.id).await?;
    let pinned_by_username = match sig.pinned_by_user_id.filter(|_| shows_people) {
        Some(user) => by_id::<EUser, _>(&db.web_db, user)
            .await?
            .map(|user| user.username),
        None => None,
    };
    let holders =
        gradient_db::cached_paths::projects_and_tasks_for_store_path(&db.web_db, &hash).await?;
    let retaining_project_tasks =
        viewable_project_tasks(&db, caller, api_key.as_ref(), holders.pairs).await?;
    Ok(ok_json(build_nar_detail_from_cached_path_row_with_signature_references_pinning_user_and_store_path_mapper(
        cp,
        sig,
        references,
        pinned_by_username,
        retaining_project_tasks,
        holders.truncated,
        &mapper,
    )))
}

async fn get_cache_nar_store_path_and_hashes_to_pin_or_unpin(
    db: &DbContext,
    cache: &MCache,
    hash: &str,
    include_referenced_paths: bool,
) -> WebResult<(String, Vec<String>)> {
    let stored = stored_hash(&db.cache_mapper(cache.id), hash)?;
    let cp = gradient_db::cached_paths::find_cached_path_for_cache_and_store_path_hash_ignoring_signature_and_active(
        &db.web_db, cache.id, &stored,
    )
    .await?
    .or_not_found(Resource::Path)?;
    let store_path = cp.store_path();
    if !include_referenced_paths {
        return Ok((store_path, vec![stored]));
    }

    let closure = gradient_db::cached_paths::collect_store_path_hashes_held_by_cache_for_closure(
        &db.web_db, cache.id, &stored,
    )
    .await?;
    Ok((store_path, closure))
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/nars/{hash}/pin",
    operation_id = "pinCacheNar",
    tag = "caches",
    summary = "Pin a NAR in this cache",
    description = "Mark a copy of a store path in this cache as pinned. Pinned paths survive cache garbage collection regardless of `gc.narTtlHours` and retained evaluations. Values of `include_referenced_paths=true` also pin all paths in the transitive reference set of the store path and in this cache. Already pinned paths keep their original pinning user. `writeStore` is mandatory.",
    params(CachePath, ("hash" = String, Path), PinUnpinClosureQuery),
    responses((status = OK, description = "Number of paths whose pin state changed", body = CachedPathPinStateChangeCount), WebError)
)]
pub async fn pin(
    CacheScope {
        cache,
        user,
        params,
        db,
        ..
    }: CacheScope<Requires<can::WriteStore>>,
    Query(q): Query<PinUnpinClosureQuery>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<CachedPathPinStateChangeCount>>> {
    let hash: String = params.param("hash")?;
    let (store_path, hashes) = get_cache_nar_store_path_and_hashes_to_pin_or_unpin(
        &db,
        &cache,
        &hash,
        q.include_referenced_paths,
    )
    .await?;
    let pin_state_changed_path_count =
        gradient_db::cached_paths::set_claim_pin_timestamp_and_user_for_cached_path_hashes(
            &db.web_db, cache.id, user.id, &hashes,
        )
        .await?;
    let mapper = db.cache_mapper(cache.id);
    audit.write(Action::CacheNarPin, EventOwner::cache(cache.id), serde_json::json!({ "cache_id": cache.id.to_string(), "cache_name": cache.name, "hash": hash, "store_path": original_text(&mapper, store_path), "include_referenced_paths": q.include_referenced_paths, "pin_state_changed_path_count": pin_state_changed_path_count, }))
    .await;
    Ok(ok_json(CachedPathPinStateChangeCount {
        pin_state_changed_path_count,
    }))
}

#[utoipa::path(
    delete,
    path = "/caches/{cache}/nars/{hash}/pin",
    operation_id = "unpinCacheNar",
    tag = "caches",
    summary = "Unpin the NAR in this cache",
    description = "Unpin a copy of a store path in the cache. The ``include_referenced_paths=true`` option can also unpin all paths that the store path references transitively. An unpinned path can become subject to garbage collection in the cache again. ``writeStore`` is necessary.",
    params(CachePath, ("hash" = String, Path), PinUnpinClosureQuery),
    responses((status = OK, description = "Number of paths whose pin state changed", body = CachedPathPinStateChangeCount), WebError)
)]
pub async fn remove_cache_nar_pin(
    CacheScope {
        cache, params, db, ..
    }: CacheScope<Requires<can::WriteStore>>,
    Query(q): Query<PinUnpinClosureQuery>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<CachedPathPinStateChangeCount>>> {
    let hash: String = params.param("hash")?;
    let (store_path, hashes) = get_cache_nar_store_path_and_hashes_to_pin_or_unpin(
        &db,
        &cache,
        &hash,
        q.include_referenced_paths,
    )
    .await?;
    let pin_state_changed_path_count =
        gradient_db::cached_paths::clear_cache_claim_pin_for_cached_path_hashes(
            &db.web_db, cache.id, &hashes,
        )
        .await?;
    let mapper = db.cache_mapper(cache.id);
    audit.write(Action::CacheNarUnpin, EventOwner::cache(cache.id), serde_json::json!({ "cache_id": cache.id.to_string(), "cache_name": cache.name, "hash": hash, "store_path": original_text(&mapper, store_path), "include_referenced_paths": q.include_referenced_paths, "pin_state_changed_path_count": pin_state_changed_path_count, }))
    .await;
    Ok(ok_json(CachedPathPinStateChangeCount {
        pin_state_changed_path_count,
    }))
}

#[utoipa::path(
    get,
    path = "/caches/{cache}/nars/stats",
    operation_id = "getCacheNarStats",
    tag = "caches",
    summary = "NAR aggregate statistics",
    description = "Returns aggregate counts and sizes for all NARs signed by this cache.\nCallers with `writeStore` also get unsigned paths counted.\nPublic caches allow anonymous access; otherwise requires `readStore`.",
    params(CachePath),
    responses((status = OK, description = "NAR aggregates", body = NarStats), WebError)
)]
pub async fn stats(
    CacheScope {
        cache,
        db,
        user,
        api_key,
        ..
    }: CacheScope<Readable>,
) -> WebResult<Json<BaseResponse<NarStats>>> {
    let caller = Caller::from_user_and_api_key(&user, api_key.as_ref());
    let cache_mask = caller_cache_mask(&db.web_db, caller, cache.id, api_key.as_ref()).await?;
    let row = gradient_db::cached_paths::totals_of_cache(
        &db.web_db,
        cache.id,
        cache_mask_grants(cache_mask, CachePermission::WriteStore),
    )
    .await?
    .context("stats query returned no row")?;

    Ok(ok_json(NarStats::from(row)))
}

#[utoipa::path(
    get,
    path = "/caches/{cache}/nars/available",
    operation_id = "getCacheNarAvailable",
    tag = "caches",
    summary = "Check whether a NAR is available",
    description = "Returns `{ available: true }` when this cache currently holds a signature\nrow for the given store-path hash. Cheaper than a `GET /nars/{hash}` round-trip\nfor clients that only need a yes/no answer.",
    params(CachePath, ("hash" = String, Query)),
    responses((status = OK, description = "Availability flag", body = NarAvailable), WebError)
)]
pub async fn available(
    CacheScope { cache, db, .. }: CacheScope<Readable>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> WebResult<Json<BaseResponse<NarAvailable>>> {
    let hash = q.get("hash").cloned().unwrap_or_default();
    if hash.is_empty() {
        return Err(CacheRefusal::MissingHashQuery.into());
    }
    let hash = stored_hash(&db.cache_mapper(cache.id), &hash)?;
    let available = content_variant_served_by_cache(&db.web_db, cache.id, &hash)
        .await?
        .is_some();
    Ok(ok_json(NarAvailable { available }))
}

#[utoipa::path(
    post,
    path = "/caches/{cache}/nars/missing",
    operation_id = "findMissingCacheNars",
    tag = "caches",
    summary = "List the NARs missing from the cache",
    description = "Return the hashes of the given store paths that this cache can't provide. Clients call this before an upload, so they send only the missing NARs. Limit each request to at most 1000 hashes. Requires `writeStore`.",
    params(CachePath),
    request_body = MissingNarsRequest,
    responses((status = OK, description = "Missing hashes", body = MissingNarsResponse), WebError)
)]
pub async fn find_missing_nars(
    CacheScope { cache, db, .. }: CacheScope<RequiresOrJobToken<can::WriteStore>>,
    JsonBody(MissingNarsRequest { hashes }): JsonBody<MissingNarsRequest>,
) -> WebResult<Json<BaseResponse<MissingNarsResponse>>> {
    if hashes.len() > MAX_HASHES_PER_MISSING_REQUEST {
        return Err(CacheRefusal::TooManyHashes.into());
    }
    let mapper = db.cache_mapper(cache.id);
    let stored = hashes
        .iter()
        .map(|hash| stored_hash(&mapper, hash).map_err(|_| CacheRefusal::InvalidStoreHash.into()))
        .collect::<WebResult<Vec<_>>>()?;
    let served = get_content_variants_served_by_binary_cache_for_store_path_hashes(
        &db.web_db, cache.id, &stored,
    )
    .await?;
    let missing = hashes
        .into_iter()
        .zip(stored)
        .filter(|(_, stored)| !served.contains_key(stored))
        .map(|(hash, _)| hash)
        .collect();
    Ok(ok_json(MissingNarsResponse { missing }))
}

#[utoipa::path(
    delete,
    path = "/caches/{cache}/nars/{hash}",
    operation_id = "deleteCacheNar",
    tag = "caches",
    summary = "Delete a NAR from this cache",
    description = "Delete this cache's row for the hash of the store path, along with its signatures.\nOther caches keep their copies. A background job deletes the stored file if the other\ncaches don't keep a copy. The deletion is permanent. Builds and pushes don't re-add the\npath to this cache. Only a new upload of the path to this cache can make it available\nagain. Requests need `writeStore`. Allowed on caches that come from the state file.",
    params(CachePath, ("hash" = String, Path)),
    responses((status = NO_CONTENT, description = "NAR removed from this cache"), WebError)
)]
pub async fn delete(
    CacheScope {
        cache, params, db, ..
    }: CacheScope<Requires<can::WriteStore>>,
    state: State<Arc<ServerState>>,
    audit: Audit,
) -> WebResult<impl IntoResponse> {
    let hash: String = params.param("hash")?;
    let mapper = db.cache_mapper(cache.id);
    let stored = stored_hash(&mapper, &hash)?;

    let (cp, outcome) =
        delete_nar_from_cache(&state.nar_storage, &state.graph, cache.id, &stored).await?;
    audit.write(Action::CacheNarDelete, EventOwner::cache(cache.id), serde_json::json!({ "cache_id": cache.id.to_string(), "cache_name": cache.name, "hash": hash, "store_path": original_text(&mapper, cp.store_path()), "ref_counted_others": outcome.ref_counted_others, }))
    .await;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod viewable_project_tasks_tests {
    use super::*;
    use crate::permissions::{CachePermission, Permission, cache_mask_from, mask_from};
    use gradient_test_support::state::TestState;

    fn project_and_task(name: &str, public: bool) -> (MProject, MTask) {
        let project = gradient_entity::project::Model {
            id: ProjectId::now_v7(),
            name: name.into(),
            display_name: name.to_uppercase(),
            public,
            ..Default::default()
        };
        let task = gradient_entity::task::Model {
            id: TaskId::now_v7(),
            project: project.id,
            name: "main".into(),
            display_name: "Main".into(),
            ..Default::default()
        };
        (project, task)
    }

    fn cache_only_key() -> ApiKeyContext {
        ApiKeyContext {
            all_projects_mask: 0,
            all_caches_mask: cache_mask_from(&[CachePermission::ViewCache]),
            targets: Default::default(),
            allowed_ips: Vec::new(),
            job_binding: None,
            api_key_id: None,
            project_or_cache_key_id: None,
        }
    }

    async fn viewable_names(
        caller: Caller<'_>,
        api_key: Option<&ApiKeyContext>,
        pairs: Vec<(MProject, MTask)>,
    ) -> Vec<(String, String)> {
        let state = TestState::new().build();
        viewable_project_tasks(&state.db(), caller, api_key, pairs)
            .await
            .expect("Access check")
            .into_iter()
            .map(|holder| (holder.project, holder.task))
            .collect()
    }

    #[tokio::test]
    async fn anonymous_caller_sees_public_project_task_and_not_private_one() {
        let pairs = vec![
            project_and_task("open", true),
            project_and_task("secret", false),
        ];

        assert_eq!(
            viewable_names(Caller::Anon, None, pairs).await,
            vec![("open".to_owned(), "main".to_owned())]
        );
    }

    #[tokio::test]
    async fn cache_only_api_key_sees_public_project_task_and_not_private_one() {
        let key = cache_only_key();
        let pairs = vec![
            project_and_task("open", true),
            project_and_task("secret", false),
        ];

        assert_eq!(
            viewable_names(Caller::ApiKey(&key), Some(&key), pairs).await,
            vec![("open".to_owned(), "main".to_owned())]
        );
    }

    #[tokio::test]
    async fn job_bound_api_key_sees_only_its_own_task() {
        let (project, bound_task) = project_and_task("open", true);
        let other_task = gradient_entity::task::Model {
            id: TaskId::now_v7(),
            name: "other".into(),
            ..bound_task.clone()
        };
        let key = ApiKeyContext {
            all_projects_mask: mask_from(&[Permission::ViewProject]),
            job_binding: Some(crate::authorization::JobTokenTaskAndExecJobIds {
                task: bound_task.id,
                exec_job: ExecJobId::now_v7(),
            }),
            ..cache_only_key()
        };
        let pairs = vec![(project.clone(), bound_task), (project, other_task)];

        assert_eq!(
            viewable_names(Caller::ApiKey(&key), Some(&key), pairs).await,
            vec![("open".to_owned(), "main".to_owned())]
        );
    }
}

#[cfg(test)]
mod pinning_cached_paths_tests {
    use super::*;
    use gradient_fixtures::store_path_content_variants::{
        FIRST_KEY, SHARED, UNTRUSTED, two_variants_of_one_hash_and_one_untrusted_hash,
    };
    use gradient_test_support::state::TestState;

    #[tokio::test]
    async fn pinning_store_path_with_references_pins_all_claims_of_cache_c1_on_closure_and_leaves_cache_c2_claim_on_same_hash_unpinned()
     {
        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        readers
            .db
            .execute(&format!(
                "UPDATE cached_path SET \"references\" = '{UNTRUSTED}-untrusted' \
                 WHERE nar_object_storage_key = '{FIRST_KEY}'"
            ))
            .await;
        let state = TestState::new()
            .web_db(readers.db.connection())
            .worker_db(readers.db.connection())
            .build();
        let db = state.db();
        let cache = gradient_db::lookup::by_id::<ECache, _>(&db.web_db, readers.cache_one)
            .await
            .expect("Cache Loading")
            .expect("Cache present");

        let (_, mut hashes) =
            get_cache_nar_store_path_and_hashes_to_pin_or_unpin(&db, &cache, SHARED, true)
                .await
                .expect("Closure load");
        hashes.sort();
        let pinned_by_user_id: UserId = readers
            .db
            .texts("SELECT id::text FROM \"user\" LIMIT 1")
            .await[0]
            .parse::<uuid::Uuid>()
            .expect("User ID")
            .into();
        let pinned_claim_row_count =
            gradient_db::cached_paths::set_claim_pin_timestamp_and_user_for_cached_path_hashes(
                &db.web_db,
                cache.id,
                pinned_by_user_id,
                &hashes,
            )
            .await
            .expect("Test performed pinning");
        let pinned_cached_path_nar_object_storage_keys = readers
            .db
            .texts(
                "SELECT cp.nar_object_storage_key FROM cached_path_signature s \
                 JOIN cached_path cp ON cp.id = s.cached_path WHERE s.pinned_at IS NOT NULL \
                 ORDER BY cp.hash",
            )
            .await;
        let untrusted_nar_object_storage_key = readers
            .db
            .texts(&format!(
                "SELECT nar_object_storage_key FROM cached_path WHERE hash = '{UNTRUSTED}'"
            ))
            .await
            .remove(0);

        assert_eq!(
            (
                hashes,
                pinned_claim_row_count,
                pinned_cached_path_nar_object_storage_keys
            ),
            (
                vec![SHARED.to_owned(), UNTRUSTED.to_owned()],
                2,
                vec![FIRST_KEY.to_owned(), untrusted_nar_object_storage_key]
            ),
            "Cache C1 can pin its claim to the shared hash and its claim to the referenced hash. No pin exists for the claim of cache C2 to the other copy of the shared hash."
        );
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn pin_store_path_with_references_pins_referenced_path_with_unsigned_placeholder_claim_and_garbage_collection_scan_does_not_list_it_as_deletable()
     {
        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        readers
            .db
            .execute(&format!(
                "UPDATE cached_path SET \"references\" = '{UNTRUSTED}-untrusted' \
                 WHERE nar_object_storage_key = '{FIRST_KEY}'; \
                 UPDATE cached_path_signature s SET signature = NULL \
                 FROM cached_path cp WHERE cp.id = s.cached_path \
                   AND cp.hash = '{UNTRUSTED}' AND s.cache = '{}'",
                readers.cache_one
            ))
            .await;
        let state = TestState::new()
            .web_db(readers.db.connection())
            .worker_db(readers.db.connection())
            .build();
        let db = state.db();
        let cache = gradient_db::lookup::by_id::<ECache, _>(&db.web_db, readers.cache_one)
            .await
            .expect("Cache Loading")
            .expect("Cache present");
        let pinned_by_user_id: UserId = readers
            .db
            .texts("SELECT id::text FROM \"user\" LIMIT 1")
            .await[0]
            .parse::<uuid::Uuid>()
            .expect("User ID")
            .into();

        let (_, hashes) =
            get_cache_nar_store_path_and_hashes_to_pin_or_unpin(&db, &cache, SHARED, true)
                .await
                .expect("Closure load");
        gradient_db::cached_paths::set_claim_pin_timestamp_and_user_for_cached_path_hashes(
            &db.web_db,
            cache.id,
            pinned_by_user_id,
            &hashes,
        )
        .await
        .expect("Test performed pinning");
        let referenced_claim_is_pinned = readers
            .db
            .texts(&format!(
                "SELECT (s.pinned_at IS NOT NULL)::text FROM cached_path_signature s \
                 JOIN cached_path cp ON cp.id = s.cached_path \
                 WHERE cp.hash = '{UNTRUSTED}' AND s.cache = '{}'",
                readers.cache_one
            ))
            .await;
        let deletable = gradient_db::maintenance::gc::scan_deletable_path_hashes(
            &db.worker_db,
            gradient_types::now() + chrono::Duration::days(1),
            gradient_types::now() + chrono::Duration::days(1),
        )
        .await
        .expect("Garbage collection scan");

        assert_eq!(
            (
                referenced_claim_is_pinned,
                deletable.contains(&UNTRUSTED.to_owned())
            ),
            (vec!["true".to_owned()], false),
            "Cache C1 can pin its own unsigned placeholder claim for the referenced hash. The garbage collection scan based on elapsed time does not list that hash as removable."
        );
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn pin_store_path_with_only_unsigned_claim_pins_claim_and_stored_closure() {
        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        readers
            .db
            .execute(&format!(
                "UPDATE cached_path SET \"references\" = '{UNTRUSTED}-untrusted' \
                 WHERE nar_object_storage_key = '{FIRST_KEY}'; \
                 UPDATE cached_path_signature SET signature = NULL WHERE cache = '{}'",
                readers.cache_one
            ))
            .await;
        let state = TestState::new()
            .web_db(readers.db.connection())
            .worker_db(readers.db.connection())
            .build();
        let db = state.db();
        let cache = gradient_db::lookup::by_id::<ECache, _>(&db.web_db, readers.cache_one)
            .await
            .expect("Cache Loading")
            .expect("Cache present");
        let pinned_by_user_id: UserId = readers
            .db
            .texts("SELECT id::text FROM \"user\" LIMIT 1")
            .await[0]
            .parse::<uuid::Uuid>()
            .expect("User ID")
            .into();

        let (_, hashes) =
            get_cache_nar_store_path_and_hashes_to_pin_or_unpin(&db, &cache, SHARED, true)
                .await
                .expect("Closure load");
        let pinned_claim_row_count =
            gradient_db::cached_paths::set_claim_pin_timestamp_and_user_for_cached_path_hashes(
                &db.web_db,
                cache.id,
                pinned_by_user_id,
                &hashes,
            )
            .await
            .expect("Test performed pinning");
        let pinned_hashes = readers
            .db
            .texts(&format!(
                "SELECT cp.hash FROM cached_path_signature s \
                 JOIN cached_path cp ON cp.id = s.cached_path \
                 WHERE s.pinned_at IS NOT NULL AND s.cache = '{}' ORDER BY cp.hash",
                readers.cache_one
            ))
            .await;

        assert_eq!(
            (pinned_claim_row_count, pinned_hashes),
            (2, vec![SHARED.to_owned(), UNTRUSTED.to_owned()]),
            "Cache C1 can pin the claim for the shared hash without a signature. Claims on referenced hashes also fall under that pin."
        );
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn unpin_after_deactivated_cache_removes_pin_and_gc_scan_lists_path_deletable_again() {
        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        readers
            .db
            .execute(&format!(
                "UPDATE cached_path SET \"references\" = '{UNTRUSTED}-untrusted' \
                 WHERE nar_object_storage_key = '{FIRST_KEY}'"
            ))
            .await;
        let state = TestState::new()
            .web_db(readers.db.connection())
            .worker_db(readers.db.connection())
            .build();
        let db = state.db();
        let cache = gradient_db::lookup::by_id::<ECache, _>(&db.web_db, readers.cache_one)
            .await
            .expect("Cache Loading")
            .expect("Cache present");
        let pinned_by_user_id: UserId = readers
            .db
            .texts("SELECT id::text FROM \"user\" LIMIT 1")
            .await[0]
            .parse::<uuid::Uuid>()
            .expect("User ID")
            .into();
        let (_, hashes) =
            get_cache_nar_store_path_and_hashes_to_pin_or_unpin(&db, &cache, SHARED, true)
                .await
                .expect("Closure load");
        gradient_db::cached_paths::set_claim_pin_timestamp_and_user_for_cached_path_hashes(
            &db.web_db,
            cache.id,
            pinned_by_user_id,
            &hashes,
        )
        .await
        .expect("Test performed pinning");
        readers
            .db
            .execute(&format!(
                "UPDATE cache SET active = false WHERE id = '{}'",
                readers.cache_one
            ))
            .await;

        let (_, hashes) =
            get_cache_nar_store_path_and_hashes_to_pin_or_unpin(&db, &cache, SHARED, true)
                .await
                .expect("Closure load after deactivation");
        let unpinned_claim_row_count =
            gradient_db::cached_paths::clear_cache_claim_pin_for_cached_path_hashes(
                &db.web_db, cache.id, &hashes,
            )
            .await
            .expect("Test removed pin");
        let deletable = gradient_db::maintenance::gc::scan_deletable_path_hashes(
            &db.worker_db,
            gradient_types::now() + chrono::Duration::days(1),
            gradient_types::now() + chrono::Duration::days(1),
        )
        .await
        .expect("Garbage collection scan");

        assert_eq!(
            (
                unpinned_claim_row_count,
                deletable.contains(&UNTRUSTED.to_owned())
            ),
            (2, true),
            "Cache C1 can release its pin once the cache is inactive. The scan for garbage collection can then list the referenced hash as deletable again."
        );
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn test_pin_path_on_inactive_cache_pins_claim() {
        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        readers
            .db
            .execute(&format!(
                "UPDATE cache SET active = false WHERE id = '{}'",
                readers.cache_one
            ))
            .await;
        let state = TestState::new()
            .web_db(readers.db.connection())
            .worker_db(readers.db.connection())
            .build();
        let db = state.db();
        let cache = gradient_db::lookup::by_id::<ECache, _>(&db.web_db, readers.cache_one)
            .await
            .expect("Cache Loading")
            .expect("Cache present");
        let pinned_by_user_id: UserId = readers
            .db
            .texts("SELECT id::text FROM \"user\" LIMIT 1")
            .await[0]
            .parse::<uuid::Uuid>()
            .expect("User ID")
            .into();

        let (_, hashes) =
            get_cache_nar_store_path_and_hashes_to_pin_or_unpin(&db, &cache, UNTRUSTED, false)
                .await
                .expect("Path lookup");
        let pinned_claim_row_count =
            gradient_db::cached_paths::set_claim_pin_timestamp_and_user_for_cached_path_hashes(
                &db.web_db,
                cache.id,
                pinned_by_user_id,
                &hashes,
            )
            .await
            .expect("Test performed pinning");

        assert_eq!(
            pinned_claim_row_count, 1,
            "Inactive cache C1 can pin the paths that the cache stores."
        );
        readers.db.finish().await;
    }

    #[tokio::test]
    async fn pinning_path_stored_only_in_other_cache_returns_same_not_found_status_and_message_as_path_no_cache_stores()
     {
        let readers = two_variants_of_one_hash_and_one_untrusted_hash().await;
        let state = TestState::new()
            .web_db(readers.db.connection())
            .worker_db(readers.db.connection())
            .build();
        let db = state.db();
        let cache = gradient_db::lookup::by_id::<ECache, _>(&db.web_db, readers.cache_two)
            .await
            .expect("Cache Loading")
            .expect("Cache present");

        let mut refusals = Vec::new();
        for hash in [UNTRUSTED, "44444444444444444444444444444444"] {
            let refusal =
                get_cache_nar_store_path_and_hashes_to_pin_or_unpin(&db, &cache, hash, false)
                    .await
                    .expect_err("Path lookup refused");
            refusals.push((refusal.status(), refusal.code(), refusal.public_message()));
        }

        assert_eq!(
            (refusals[0].0, &refusals[0]),
            (StatusCode::NOT_FOUND, &refusals[1]),
            "Pins by cache C2 to a path that only cache C1 can store get the same not found status and message as a path that no cache can store."
        );
        readers.db.finish().await;
    }
}
