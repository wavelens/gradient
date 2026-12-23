/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::BuildRequestRefusal;
use super::types::ManifestEntry;
use crate::access::has_permission;
use crate::authorization::{MaybeApiKey, Principal};
use crate::error::{WebError, WebResult};
use crate::extractors::{JsonBody, Path};
use crate::helpers::ok_json;
use crate::lookup::require;
use crate::permissions::Permission;
use crate::resource::Resource;
use anyhow::Context;
use axum::Extension;
use axum::Json;
use axum::extract::State;
pub use gradient_api_types::{
    BaseCommitRequest, DispatchRequest, DispatchResponse, InputOverrideBody,
};
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_db::caches::capacity::project_caches_all_full;
use gradient_db::exec_jobs::reads::{
    count_parent_job_levels, count_unfinished_exec_job_evaluations,
};
use gradient_db::lookup::by_id;
use gradient_entity::evaluation::RunOptions;
use gradient_entity::store_path_content_producer::CacheUploadChannel;
use gradient_graph::Graph;
use gradient_proto::import::{NarCommit, NarCommitContent, StoredContentProducer};
use gradient_storage::NarStore;
use gradient_storage::source_nar::{SourceNar, materialise_source_nar};
use gradient_types::RuntimeConfig;
use gradient_types::ids::{
    CommitId, EvaluationFlakeInputOverrideId, EvaluationId, UploadSessionId,
};
use gradient_types::input::check_url_has_no_login;
use gradient_types::input::{
    InputError, check_flake_input_override, check_manifest_path, decode_blake3_hex, hex_to_vec,
};
use gradient_types::{
    BaseResponse, BuildArgs, ECache, EEvaluation, EExecJob, EProject, EUploadSession, MCommit,
    MEvaluation, MEvaluationFlakeInputOverride, MProject, MUploadSession, MUser, OriginalStorePath,
    RepositoryUrl, StorePath, StorePathMapper, now,
};
use sea_orm::sea_query::LockType;
use sea_orm::{ConnectionTrait, EntityTrait, QuerySelect, TransactionTrait};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::fs;

pub(super) const COMMIT_HASH_BYTES: usize = 20;

#[utoipa::path(
    post,
    path = "/build-requests/{session}/dispatch",
    operation_id = "postBuildRequestDispatch",
    tag = "build-requests",
    summary = "Finalise an upload session and queue an evaluation",
    description = "Step 3. After all `missing` blobs have been uploaded, the client posts\nhere to materialise `/nix/store/<hash>-source` from the staged files,\nsign it with the project's cache key, lazily create the per-project reserved\n`build-request` task on first use, and queue a new evaluation\ntargeting the supplied `target` attribute path (or the task's\nwildcard when omitted).\n\nRequests from `gradient run` use `run`. All matched attributes become exec jobs. Exec apps run as declared. Jobs for `devShells.*` run bash interactively in a shell environment. Other derivations run through their main program. That field can override job resources. `interactive` can store the program of the single matched job until a terminal connects. Exec jobs in build requests need the project setting \"Allow Exec Jobs in Build-Requests\".",
    params(("session" = UploadSessionId, Path)),
    request_body = DispatchRequest,
    responses((status = OK, description = "Evaluation queued", body = DispatchResponse), WebError)
)]
pub async fn post_dispatch(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    principal: Option<Extension<Principal>>,
    Path(session_id): Path<UploadSessionId>,
    JsonBody(body): JsonBody<DispatchRequest>,
) -> WebResult<Json<BaseResponse<DispatchResponse>>> {
    let session = require::<EUploadSession>(&state.web_db, session_id).await?;

    if !has_permission(
        &state.web_db,
        user.id,
        session.project,
        Permission::TriggerEvaluation,
        api_key.as_ref(),
    )
    .await?
    {
        return Err(WebError::not_found(Resource::UploadSession));
    }

    if session.dispatched_at.is_some() {
        return Err(BuildRequestRefusal::UploadSessionAlreadyDispatched.into());
    }

    if now() > session.expires_at {
        return Err(BuildRequestRefusal::UploadSessionExpired.into());
    }

    let missing: Vec<String> =
        serde_json::from_value(session.missing.clone()).context("corrupt session.missing JSON")?;
    if !missing.is_empty() {
        return Err(BuildRequestRefusal::BlobsStillMissing {
            count: missing.len(),
        }
        .into());
    }

    let manifest: Vec<ManifestEntry> = serde_json::from_value(session.manifest.clone())
        .context("corrupt session.manifest JSON")?;

    let staging = TempDir::new().context("create staging dir")?;

    materialise_staging(
        &state.nar_storage,
        &session.project.into_inner(),
        &manifest,
        staging.path(),
    )
    .await?;

    let nar = materialise_source_nar(staging.path())
        .await
        .context("materialise source NAR")?;

    let input_overrides = body
        .input_overrides
        .into_iter()
        .map(|o| (o.input_name, o.url))
        .collect();

    let project = by_id::<EProject, _>(&state.web_db, session.project)
        .await?
        .ok_or_else(|| WebError::data_inconsistency(Resource::Project))?;
    let response = finalize_build_request(
        &state.db(),
        &state.graph,
        &project,
        &user,
        &nar,
        BuildRequestOptions {
            target: body.target,
            input_overrides,
            run: body.run,
            source: body.source,
            session: Some(session),
            parent_job: parent_job(principal),
        },
    )
    .await?;

    Ok(ok_json(response))
}

pub(super) struct BuildRequestOptions {
    pub target: Option<String>,
    pub input_overrides: Vec<(String, String)>,
    pub run: Option<RunOptions>,
    pub source: Option<BaseCommitRequest>,
    pub session: Option<MUploadSession>,
    pub parent_job: Option<gradient_types::ExecJobId>,
}

fn parse_base_commit(source: BaseCommitRequest) -> Result<(String, Vec<u8>), BuildRequestRefusal> {
    let repository: RepositoryUrl = check_url_has_no_login(&source.repository)
        .and_then(|()| source.repository.parse())
        .map_err(|e: InputError| BuildRequestRefusal::InvalidRepositoryUrl {
            reason: e.to_string(),
        })?;
    let commit_hash = hex_to_vec(&source.commit)
        .ok()
        .filter(|hash| hash.len() == COMMIT_HASH_BYTES)
        .ok_or(BuildRequestRefusal::InvalidCommitHash)?;
    Ok((repository.to_string(), commit_hash))
}

pub(crate) fn parent_job(
    principal: Option<Extension<Principal>>,
) -> Option<gradient_types::ExecJobId> {
    principal.and_then(|Extension(principal)| principal.job().map(|job| job.job))
}

pub(super) async fn finalize_build_request(
    db: &DbContext,
    graph: &Arc<Graph>,
    project: &MProject,
    user: &MUser,
    nar: &SourceNar,
    options: BuildRequestOptions,
) -> WebResult<DispatchResponse> {
    for (input_name, url) in &options.input_overrides {
        check_flake_input_override(input_name, url)?;
    }
    let base = options.source.map(parse_base_commit).transpose()?;
    refuse_when_caches_full(&db.web_db, &db.config, project.id).await?;

    let mapper = db.project_mapper(project.id).await?;
    let stored = stored_source_path(&mapper, &nar.store_path)?;
    let verified = gradient_storage::verify_zstd_nar_stream_sha256_and_sizes_against_claims(
        nar.compressed_bytes.as_slice(),
        &gradient_storage::ClientClaimedNarUploadHashesAndSizes {
            file_hash: &nar.file_hash_sri,
            file_size: nar.file_size,
            nar_hash: &nar.nar_hash_sri,
            nar_size: nar.nar_size,
            claimed_store_path_references: &[],
            uploaded_nar_with_stated_content_address_to_check: None,
        },
    )
    .await
    .context("verify source NAR")?;
    db.storage
        .nar_storage
        .put(
            &verified
                .object_storage_key_for_store_path_hash_and_compressed_file_sha256(stored.hash()),
            nar.compressed_bytes.clone(),
        )
        .await
        .context("store source NAR")?;

    graph
        .commit_nar(NarCommit {
            store_path: stored.base(),
            content: NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(verified),
            references: Vec::new(),
            deriver: None,
            ca: None,
            producer: StoredContentProducer::ProjectUserContentUpload {
                project: project.id,
                user: Some(user.id),
                channel: CacheUploadChannel::RestHttpApiUpload,
                may_be_signed: false,
            },
        })
        .await
        .context("record source NAR")?;

    let tx = db.web_db.inner().begin().await?;
    let response = queue_build_request(
        &tx,
        &db.config,
        project,
        user,
        BuildRequestSource {
            repository: stored.full(),
            commit_hash: vec![0; 20],
            commit_message: format!("Build request {}", nar.store_hash),
            target: options.target,
            input_overrides: options.input_overrides,
            run_options: options.run,
            parent_exec_job: options.parent_job,
            base,
        },
    )
    .await?;

    if let Some(session) = options.session
        && gradient_db::upload_sessions::mark_dispatched(&tx, session, now())
            .await?
            .is_none()
    {
        return Err(BuildRequestRefusal::UploadSessionAlreadyDispatched.into());
    }

    tx.commit().await?;

    Ok(response)
}

pub(super) async fn refuse_when_caches_full<C: ConnectionTrait>(
    db: &C,
    config: &RuntimeConfig,
    project: gradient_types::ids::ProjectId,
) -> WebResult<()> {
    if project_caches_all_full(db, project, config.cache.max_storage_gb).await? {
        return Err(BuildRequestRefusal::CacheStorageFull.into());
    }
    Ok(())
}

fn stored_source_path(mapper: &StorePathMapper, store_path: &str) -> anyhow::Result<StorePath> {
    let original = OriginalStorePath::parse(store_path).context("source NAR store path")?;
    Ok(mapper.inbound(&original))
}

pub(super) struct BuildRequestSource {
    pub repository: String,
    pub commit_hash: Vec<u8>,
    pub commit_message: String,
    pub target: Option<String>,
    pub input_overrides: Vec<(String, String)>,
    pub run_options: Option<RunOptions>,
    pub parent_exec_job: Option<gradient_types::ExecJobId>,
    pub base: Option<(String, Vec<u8>)>,
}

#[derive(Debug, Clone, Copy)]
struct BuildRequestTrust {
    allows_project_credentials_and_privileged_actions: bool,
    is_from_fork_pull_request: bool,
}

async fn lock_job_and_load_credentials_allowed<C: ConnectionTrait>(
    db: &C,
    job: gradient_types::ExecJobId,
) -> Result<BuildRequestTrust, sea_orm::DbErr> {
    let untrusted = BuildRequestTrust {
        allows_project_credentials_and_privileged_actions: false,
        is_from_fork_pull_request: true,
    };
    let Some(job) = EExecJob::find_by_id(job)
        .lock(LockType::NoKeyUpdate)
        .one(db)
        .await?
    else {
        return Ok(untrusted);
    };
    Ok(by_id::<EEvaluation, _>(db, job.evaluation)
        .await?
        .map_or(untrusted, |evaluation| BuildRequestTrust {
            allows_project_credentials_and_privileged_actions: evaluation
                .allows_project_credentials_and_privileged_actions,
            is_from_fork_pull_request: evaluation.is_from_fork_pull_request,
        }))
}

async fn refuse_when_build_limits_reached<C: ConnectionTrait>(
    db: &C,
    limits: &BuildArgs,
    job: gradient_types::ExecJobId,
    allows_project_credentials: bool,
) -> WebResult<()> {
    let depth = match allows_project_credentials {
        true => limits.max_build_request_depth.get(),
        false => 1,
    };
    if count_parent_job_levels(db, job).await? > u64::from(depth) {
        return Err(BuildRequestRefusal::BuildRequestTooDeep { limit: depth }.into());
    }
    let limit = limits.max_unfinished_build_requests_per_exec_job.get();
    if count_unfinished_exec_job_evaluations(db, job).await? >= u64::from(limit) {
        return Err(BuildRequestRefusal::TooManyUnfinishedBuildRequests { limit }.into());
    }
    Ok(())
}

pub(super) async fn queue_build_request<C: ConnectionTrait>(
    tx: &C,
    config: &RuntimeConfig,
    project: &MProject,
    user: &MUser,
    source: BuildRequestSource,
) -> WebResult<DispatchResponse> {
    let task = gradient_db::build_request_task::ensure_build_request_task(
        tx,
        project,
        config.eval.default_keep_evaluations(),
    )
    .await?;

    let target = source
        .target
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| task.wildcard.clone());

    let commit = gradient_db::commits::insert(
        tx,
        MCommit {
            id: CommitId::now_v7(),
            message: source.commit_message,
            hash: source.commit_hash,
            author: Some(user.id),
            author_name: user.name.clone(),
            ..Default::default()
        },
    )
    .await?;

    let BuildRequestTrust {
        allows_project_credentials_and_privileged_actions,
        is_from_fork_pull_request,
    } = match source.parent_exec_job {
        Some(job) => {
            let trust = lock_job_and_load_credentials_allowed(tx, job).await?;
            refuse_when_build_limits_reached(
                tx,
                &config.build,
                job,
                trust.allows_project_credentials_and_privileged_actions,
            )
            .await?;
            trust
        }
        None => BuildRequestTrust {
            allows_project_credentials_and_privileged_actions: true,
            is_from_fork_pull_request: false,
        },
    };
    let (base_repository, base_commit_hash) = source.base.unzip();
    let now_ts = now();
    let evaluation = gradient_db::evaluations::insert(
        tx,
        MEvaluation {
            id: EvaluationId::now_v7(),
            task: Some(task.id),
            repository: source.repository,
            commit: commit.id,
            wildcard: target,
            status: gradient_entity::evaluation::EvaluationStatus::Queued,
            concurrent: true,
            branch: gradient_types::branch_key::NO_BRANCH.to_owned(),
            parent_exec_job: source.parent_exec_job,
            run_options: source.run_options,
            allows_project_credentials_and_privileged_actions,
            is_from_fork_pull_request,
            base_repository,
            base_commit_hash,
            created_at: now_ts,
            updated_at: now_ts,
            ..Default::default()
        },
    )
    .await?;

    if !source.input_overrides.is_empty() {
        let rows: Vec<MEvaluationFlakeInputOverride> = source
            .input_overrides
            .into_iter()
            .map(|(input_name, url)| MEvaluationFlakeInputOverride {
                id: EvaluationFlakeInputOverrideId::now_v7(),
                evaluation: evaluation.id,
                input_name,
                url: Some(url),
            })
            .collect();
        gradient_db::evaluations::flake_input_overrides::insert_many(tx, rows).await?;
    }

    let cache = resolve_project_cache_name(tx, project.id).await?;

    Ok(DispatchResponse {
        evaluation: evaluation.id,
        task: task.id,
        commit: commit.id,
        cache,
    })
}

async fn resolve_project_cache_name<C: ConnectionTrait>(
    tx: &C,
    project: gradient_types::ids::ProjectId,
) -> WebResult<Option<String>> {
    let Some(link) = gradient_db::projects::caches::first_subscription_of(tx, project).await?
    else {
        return Ok(None);
    };

    Ok(by_id::<ECache, _>(tx, link.cache)
        .await?
        .filter(|c| c.active)
        .map(|c| c.name))
}

async fn materialise_staging(
    nar_storage: &NarStore,
    project_uuid: &uuid::Uuid,
    manifest: &[ManifestEntry],
    root: &std::path::Path,
) -> WebResult<()> {
    for entry in manifest {
        check_manifest_path(&entry.path)?;
        let hash_bytes = decode_blake3_hex(&entry.hash)?;
        let mut hash_array = [0u8; 32];
        hash_array.copy_from_slice(&hash_bytes);

        let data = nar_storage
            .get_blob(*project_uuid, &hash_array)
            .await
            .context("fetch blob")?
            .with_context(|| format!("blob {} disappeared from storage", entry.hash))?;

        let target = root.join(&entry.path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).await.context("create dir")?;
        }

        fs::write(&target, data)
            .await
            .with_context(|| format!("write {}", entry.path))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};
    use gradient_types::CacheId;

    #[test]
    fn a_source_nar_is_stored_under_its_mapped_path() {
        let mapper = StorePathMapper::for_cache(Arc::new(RotatedHashMapping), CacheId::nil());

        let stored = stored_source_path(
            &mapper,
            &format!("/nix/store/{EXAMPLE_ORIGINAL_HASH}-source"),
        )
        .expect("stored");

        assert_eq!(
            stored.full(),
            format!("/nix/store/{EXAMPLE_STORED_HASH}-source")
        );
    }
}
