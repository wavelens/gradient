/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use gradient_api_types::{
    ChangedSbomPage, ComparedSbom, PackageRow, ReleaseSbomResponse, ReleaseState, ReleaseVersion,
    SbomComparisonReply, SbomPackageDetails,
};
use gradient_ci::product_releases::requeue_question_count_after_reader_timeout;
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_db::product_releases::{latest_released_sbom_number_and_date, of_products};
use gradient_db::sbom::answer_reads::{
    load_active_release_only_answers, load_file_texts_by_hex_sha256,
};
use gradient_db::sbom::answer_releases::{scope_of_new_answer, sort_releases_by_version};
use gradient_db::sbom::package_changes::read_package_changes;
use gradient_db::sbom::publish::{
    SbomFileFormat, find_previous_published_sbom, load_compressed_cyclonedx,
};
use gradient_db::sbom::release_values::{
    hash_release_dependencies, is_counted_with_rules_of, split_change_key,
};
use gradient_db::sbom::{
    SbomComparisonPermit, SbomPurpose, compare_merged_sbom, load_release_inputs_from_earlier_runs,
    load_release_inputs_with_permit, packages_still_being_read, sbom_zstd, write_merged_sbom,
};
use gradient_sbom::{
    BillOfMaterials, DocumentFields, MergeSbomInput, SERVER_VERSION, write_cyclonedx_json,
    write_spdx_3_json_ld,
};
use gradient_scheduler::Scheduler;
use gradient_types::*;
use sea_orm::ConnectionTrait;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::package_origins::{PackageRegistries, select_license_lookup_packages};
use super::published::SIGNED_IN_SBOM_CACHE_CONTROL;
use super::release_summary::build_release_summary;
use super::sbom_page::{
    build_package_change_response, build_package_details, build_release_sbom_page,
    build_unread_release_sbom_page,
};
use super::{READ, ReleaseAccessContext};
use crate::access::{Caller, has_permission};
use crate::api_spec::Binary;
use crate::authorization::{MaybeApiKey, MaybeUser};
use crate::endpoints::hardened;
use crate::endpoints::sbom_settings::refusal::SbomRefusal;
use crate::error::{WebError, WebResult};
use crate::extractors::{DEPENDENCY_CLOSURE_PERMIT_WAIT, DependencyClosurePermit, Path, Query};
use crate::helpers::{OptionExt, ok_json};
use crate::lookup::require;
use crate::permissions::Permission;
use crate::resource::Resource;

const PACKAGE_READING_KEY_PREFIX: &str = "reading:";

pub(super) type ReadyRelease = (MProductRelease, MergeSbomInput, DependencyClosurePermit);

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PackageValuesQuery {
    /// Id of the package in `packages` of the release SBOM.
    pub id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SbomFormat {
    Cyclonedx,
    Spdx,
}

impl From<SbomFormat> for SbomFileFormat {
    fn from(format: SbomFormat) -> Self {
        match format {
            SbomFormat::Cyclonedx => Self::Cyclonedx,
            SbomFormat::Spdx => Self::Spdx,
        }
    }
}

async fn load_release_or_state(
    db: &DbContext,
    scheduler: &Scheduler,
    project: ProjectId,
    release: ProductReleaseId,
) -> WebResult<Result<MProductRelease, ReleaseState>> {
    let summary = build_release_summary(db, scheduler, project, release, false).await?;
    if !matches!(summary.state, ReleaseState::Ready { .. }) {
        return Ok(Err(summary.state));
    }
    Ok(Ok(require::<EProductRelease>(&db.web_db, release).await?))
}

pub(super) async fn load_ready_merge_input(
    db: &DbContext,
    scheduler: &Scheduler,
    project: ProjectId,
    release: ProductReleaseId,
    permit: DependencyClosurePermit,
) -> WebResult<Result<ReadyRelease, ReleaseState>> {
    let release = match load_release_or_state(db, scheduler, project, release).await? {
        Ok(release) => release,
        Err(state) => return Ok(Err(state)),
    };
    let mapping = &db.store_path_mapping;
    let purpose = SbomPurpose::Release(&release);
    let permits = permit.semaphore();
    let acquire = async || DependencyClosurePermit::acquire(&permits).await;
    let (input, permit) =
        load_release_inputs_with_permit(&db.web_db, mapping, purpose, permit, acquire).await?;
    Ok(input
        .map(|input| (release, input, permit))
        .ok_or(ReleaseState::Waiting { no_worker: false }))
}

pub(super) async fn load_ready_merge_input_from_earlier_runs(
    db: &DbContext,
    scheduler: &Scheduler,
    project: ProjectId,
    release: ProductReleaseId,
) -> WebResult<Result<(MProductRelease, MergeSbomInput), ReleaseState>> {
    let release = match load_release_or_state(db, scheduler, project, release).await? {
        Ok(release) => release,
        Err(state) => return Ok(Err(state)),
    };
    let mapping = &db.store_path_mapping;
    let purpose = SbomPurpose::Release(&release);
    let input = load_release_inputs_from_earlier_runs(&db.web_db, mapping, purpose).await?;
    Ok(input
        .map(|input| (release, input))
        .ok_or(ReleaseState::Waiting { no_worker: false }))
}

/// Compare the hash of one snapshot. Changes that a background job did after the load then don't count as changes from this write.
pub(super) struct ReleasePackagesSnapshot {
    release: MProductRelease,
    packages_being_read: bool,
}

impl ReleasePackagesSnapshot {
    pub(super) async fn load<C: ConnectionTrait>(
        db: &C,
        release: ProductReleaseId,
    ) -> WebResult<Self> {
        let release = require::<EProductRelease>(db, release).await?;
        let packages_being_read = packages_still_being_read(db, &release).await?;
        Ok(Self {
            release,
            packages_being_read,
        })
    }

    pub(super) async fn with_restarted_reading<C: ConnectionTrait>(
        self,
        db: &C,
    ) -> WebResult<Self> {
        let restarted = Self::load(db, self.release.id).await?;
        if restarted.release.sbom_evaluation == self.release.sbom_evaluation {
            return Ok(self);
        }
        Ok(Self {
            release: MProductRelease {
                sbom_evaluation: restarted.release.sbom_evaluation,
                ..self.release
            },
            ..restarted
        })
    }

    pub(super) async fn release_dependency_hash<C: ConnectionTrait>(
        &self,
        db: &C,
    ) -> WebResult<String> {
        let hashes = hash_release_dependencies(db, std::slice::from_ref(&self.release)).await?;
        let hash = hashes
            .get(&self.release.id)
            .or_not_found(Resource::Release)?;
        let prefix = if self.packages_being_read {
            PACKAGE_READING_KEY_PREFIX
        } else {
            ""
        };
        Ok(format!("{prefix}{hash}"))
    }
}

#[derive(Default)]
pub(super) struct PageBeforeChange {
    pub packages: Vec<PackageRow>,
    pub unread_lock_files_checksum: String,
}

pub(super) struct ReleaseDependencyHashes {
    pub before: String,
    pub after: String,
}

/// A response can hand out a new `change_key` if the client already got every change other than its own. Otherwise, return all packages in the response, because publishing can accept a new key.
fn client_needs_only_own_change(
    sent: Option<&str>,
    before: &PageBeforeChange,
    own_change: &ReleaseDependencyHashes,
    page: &ReleaseSbomResponse,
) -> bool {
    let unread = &before.unread_lock_files_checksum;
    let key_before = build_change_key(&own_change.before, unread, &before.packages);
    let new = page.change_key.as_deref().map(split_change_key);
    sent == Some(key_before.as_str())
        && new.is_some_and(|key| {
            key.dependencies == own_change.after && key.unread_lock_files_checksum == unread
        })
}

fn build_change_key(
    dependencies: &str,
    unread_lock_files_checksum: &str,
    rows: &[PackageRow],
) -> String {
    let shown = serde_json::json!(rows).to_string();
    let shown = hex::encode(Sha256::digest(shown));
    format!("{dependencies}-{unread_lock_files_checksum}-{shown}")
}

pub(super) async fn load_sbom_package_changes(
    db: &DbContext,
    scheduler: &Scheduler,
    project: ProjectId,
    release: ProductReleaseId,
    sent: Option<&str>,
    (before, own_change): (PageBeforeChange, ReleaseDependencyHashes),
    permit: DependencyClosurePermit,
) -> WebResult<ChangedSbomPage> {
    let mut page =
        build_release_sbom_page_after_save(db, scheduler, project, release, permit).await?;
    page.license_lookup_host = license_db_host(db);
    let only_own = client_needs_only_own_change(sent, &before, &own_change, &page);
    let rows_before = only_own.then_some(&*before.packages);
    Ok(build_package_change_response(rows_before, page))
}

fn license_db_host(db: &DbContext) -> Option<String> {
    let address = db.config.sbom.license_lookup_url()?;
    address.host_str().map(str::to_owned)
}

pub(super) async fn load_release_sbom_page(
    db: &DbContext,
    scheduler: &Scheduler,
    project: ProjectId,
    release: ProductReleaseId,
    permit: DependencyClosurePermit,
) -> WebResult<ReleaseSbomResponse> {
    let shown = ReleasePackagesSnapshot::load(&db.web_db, release).await?;
    let dependencies = shown.release_dependency_hash(&db.web_db).await?;
    let ready = load_ready_merge_input(db, scheduler, project, release, permit).await?;
    build_loaded_release_sbom_page(db, project, (shown, dependencies), ready).await
}

async fn build_release_sbom_page_after_save(
    db: &DbContext,
    scheduler: &Scheduler,
    project: ProjectId,
    release: ProductReleaseId,
    permit: DependencyClosurePermit,
) -> WebResult<ReleaseSbomResponse> {
    let shown = ReleasePackagesSnapshot::load(&db.web_db, release).await?;
    let dependencies = shown.release_dependency_hash(&db.web_db).await?;
    let ready = load_ready_merge_input_from_earlier_runs(db, scheduler, project, release).await?;
    let ready = ready.map(|(release, input)| (release, input, permit));
    build_loaded_release_sbom_page(db, project, (shown, dependencies), ready).await
}

async fn build_loaded_release_sbom_page(
    db: &DbContext,
    project: ProjectId,
    (shown, dependencies): (ReleasePackagesSnapshot, String),
    ready: Result<ReadyRelease, ReleaseState>,
) -> WebResult<ReleaseSbomResponse> {
    let releases = of_products(&db.web_db, &[shown.release.product]).await?;
    let release_scope = scope_of_new_answer(&releases, &shown.release);
    let releases_by_version = sort_releases_by_version(&releases)
        .into_iter()
        .map(|release| ReleaseVersion {
            id: release.id,
            version: release.version.clone(),
        })
        .collect();
    let (release, input, _permit) = match ready {
        Ok(ready) => ready,
        Err(state) => {
            return Ok(build_unread_release_sbom_page(
                state,
                shown.release.evaluation,
                &release_scope,
                releases_by_version,
            ));
        }
    };
    let public = select_license_lookup_packages(db, &input);
    let mut next_answers = Vec::new();
    if release.version.is_some()
        && let Some(next) = releases.iter().find(|other| other.version.is_none())
    {
        next_answers = load_active_release_only_answers(&db.web_db, project, next.id).await?;
    }
    let merged = write_merged_sbom(input, move |bom| {
        let page = build_release_sbom_page(
            bom,
            &release,
            &release_scope,
            releases_by_version,
            &next_answers,
            &public,
        );
        let unread = bom.unread_lock_files_checksum.clone();
        (page, unread, !bom.timed_out_lock_paths.is_empty())
    });
    let (page, unread, lock_reader_timed_out) = merged.await?;
    let numbers_key = shown.release.numbers_key.as_deref();
    if lock_reader_timed_out && is_counted_with_rules_of(numbers_key, &dependencies) {
        requeue_question_count_after_reader_timeout(&db.web_db, &shown.release).await?;
    }
    Ok(ReleaseSbomResponse {
        packages_being_read: shown.packages_being_read,
        change_key: Some(build_change_key(&dependencies, &unread, &page.packages)),
        ..page
    })
}

#[utoipa::path(
    get,
    path = "/releases/{release}/sbom",
    operation_id = "getReleaseSbom",
    tag = "releases",
    summary = "Get SBOM of a release",
    description = "Returns all packages of a release, the open questions and the licenses in use. While the server hasn't read all packages yet, the lists are empty and `state` shows the reason. Anyone with read access to the task can call this endpoint.",
    params(("release" = ProductReleaseId, Path)),
    responses((status = OK, description = "Packages and open questions", body = ReleaseSbomResponse), WebError)
)]
pub async fn get_release_sbom_page(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(release): Path<ProductReleaseId>,
    permit: DependencyClosurePermit,
) -> WebResult<Json<BaseResponse<ReleaseSbomResponse>>> {
    let db = state.db();
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&db.web_db, release, caller, api_key.as_ref(), READ).await?;
    let project = ctx.project.id;
    let mut page = load_release_sbom_page(&db, &scheduler, project, release, permit).await?;
    if let Some(user) = &maybe_user
        && has_permission(
            &db.web_db,
            user.id,
            project,
            Permission::EditProducts,
            api_key.as_ref(),
        )
        .await?
    {
        page.license_lookup_host = license_db_host(&db);
    }
    Ok(ok_json(page))
}

#[utoipa::path(
    get,
    path = "/releases/{release}/packages",
    operation_id = "getReleasePackage",
    tag = "releases",
    summary = "Get package of a release",
    description = "Shows every value of one package with its source, its files, the shortest path from the product to the package and the text of its license files. The server returns at most 1000 files. Any user with read access to the task can call this endpoint.",
    params(("release" = ProductReleaseId, Path), PackageValuesQuery),
    responses((status = OK, description = "Values of the package", body = SbomPackageDetails), WebError)
)]
pub async fn package_values(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(release): Path<ProductReleaseId>,
    Query(query): Query<PackageValuesQuery>,
    permit: DependencyClosurePermit,
) -> WebResult<Json<BaseResponse<SbomPackageDetails>>> {
    let db = state.db();
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&db.web_db, release, caller, api_key.as_ref(), READ).await?;
    let ready = load_ready_merge_input(&db, &scheduler, ctx.project.id, release, permit).await?;
    let (_, mut input, _permit) = ready.map_err(SbomRefusal::NotReady)?;
    if !ctx.show_people {
        for answer in &mut input.overrides {
            answer.user = None;
        }
    }
    let releases = of_products(&db.web_db, &[ctx.product.id]).await?;
    let release_scope = scope_of_new_answer(&releases, &ctx.release);
    let answers = input.overrides.clone();
    let registries = PackageRegistries::from_lock_files(&input);
    let mut package = write_merged_sbom(input, move |bom| {
        build_package_details(bom, &query.id, &answers, &registries, &release_scope)
    })
    .await?
    .or_not_found(Resource::Package)?;

    let license_files = package.license_files.iter();
    let checksums: Vec<String> = license_files.map(|file| file.text.clone()).collect();
    let texts = load_file_texts_by_hex_sha256(&db.web_db, &checksums).await?;
    for file in &mut package.license_files {
        let text = texts.get(&file.text).map(Vec::as_slice);
        file.text = String::from_utf8_lossy(text.unwrap_or_default()).into_owned();
    }
    Ok(ok_json(package))
}

fn build_draft_document_fields(
    release: &MProductRelease,
    newest_document_version: Option<i32>,
) -> DocumentFields {
    DocumentFields {
        serial: release.serial,
        document_version: newest_document_version.map_or(0, i32::unsigned_abs) + 1,
        created: chrono::Utc::now(),
        draft: true,
        reason_for_missing: None,
        exchange_reason: release.exchange_reason.clone(),
        server_version: SERVER_VERSION.into(),
    }
}

pub(super) async fn acquire_comparison_permit() -> WebResult<SbomComparisonPermit> {
    let retry_after = DEPENDENCY_CLOSURE_PERMIT_WAIT;
    let permit = tokio::time::timeout(retry_after, SbomComparisonPermit::acquire()).await;
    Ok(permit.map_err(|_| WebError::DependencyWalkBusy { retry_after })??)
}

#[utoipa::path(
    get,
    path = "/releases/{release}/sbom/changes",
    operation_id = "getSbomDiff",
    tag = "releases",
    summary = "Compare current SBOM with published SBOM",
    description = "Return the diff between the current SBOM of a release and the last published SBOM of the same release. Releases without a published SBOM compare against the previous release. The previous release is the highest lower version in the same product with a published SBOM. The highest version is the comparison target for the next release. The compared release and SBOM number appear in `compared_with`. The response is a `409` with a reason while packages still load or after a package load failure. Any user with read access to the task can call this endpoint.",
    params(("release" = ProductReleaseId, Path)),
    responses((status = OK, description = "Compared SBOM and changes", body = SbomComparisonReply), WebError)
)]
pub async fn get_sbom_diff(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(release): Path<ProductReleaseId>,
) -> WebResult<Json<BaseResponse<SbomComparisonReply>>> {
    let db = state.db();
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&db.web_db, release, caller, api_key.as_ref(), READ).await?;
    let Some(before) = find_previous_published_sbom(&db.web_db, &ctx.release).await? else {
        return Ok(ok_json(SbomComparisonReply::default()));
    };
    let comparison_permit = acquire_comparison_permit().await?;
    let permit = DependencyClosurePermit::acquire(&state.memory.dependency_closure_permits).await?;
    let ready = load_ready_merge_input(&db, &scheduler, ctx.project.id, release, permit).await?;
    let (release, input, _permit) = ready.map_err(SbomRefusal::NotReady)?;
    let Some(cyclonedx) = load_compressed_cyclonedx(&db.web_db, &before).await? else {
        return Ok(ok_json(SbomComparisonReply::default()));
    };
    let fields = build_draft_document_fields(&release, None);
    let compared_with = ComparedSbom {
        version: before.version,
        document_version: before.document_version.unsigned_abs(),
    };
    let write =
        move |bom: &BillOfMaterials| -> WebResult<_> { Ok(write_cyclonedx_json(bom, &fields)?) };
    let compare = move |current: Vec<u8>| {
        let changes = sbom_zstd::open_zstd_reader(&cyclonedx)
            .map_err(serde_json::Error::io)
            .and_then(|before| read_package_changes(before, &current));
        Ok(changes.map_err(anyhow::Error::new)?)
    };
    let changes = compare_merged_sbom(comparison_permit, input, write, compare).await?;
    Ok(ok_json(SbomComparisonReply {
        compared_with: Some(compared_with),
        changes: Some(changes),
    }))
}

#[utoipa::path(
    get,
    path = "/releases/{release}/sbom/{format}",
    operation_id = "downloadReleaseDraftSbom",
    tag = "releases",
    summary = "Download draft SBOM",
    description = "Download the current SBOM as a draft. Unresolved questions appear in the file. The server can return `409` with a reason when packages still load, when reading the packages failed, or when the SBOM is too large for one file. Lock files that the server hasn't loaded yet don't block the download, but those packages don't appear in the draft. Any user with read access to the task can call this endpoint.",
    params(("release" = ProductReleaseId, Path), ("format" = SbomFormat, Path)),
    responses(
        (status = OK, description = "CycloneDX or SPDX file", content((Binary = "application/vnd.cyclonedx+json"), (Binary = "application/ld+json"))),
        WebError
    )
)]
pub async fn get_draft_sbom(
    state: State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path((release, format)): Path<(ProductReleaseId, SbomFormat)>,
    permit: DependencyClosurePermit,
) -> WebResult<Response> {
    let db = state.db();
    let caller = Caller::from_user_and_api_key(&maybe_user, api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&db.web_db, release, caller, api_key.as_ref(), READ).await?;
    let ready = load_ready_merge_input(&db, &scheduler, ctx.project.id, release, permit).await?;
    let (release, input, _permit) = ready.map_err(SbomRefusal::NotReady)?;
    let published = latest_released_sbom_number_and_date(&db.web_db, &[release.id]).await?;
    let newest = published.get(&release.id);
    let fields =
        build_draft_document_fields(&release, newest.map(|newest| newest.document_version));
    let body = write_merged_sbom(input, move |bom| match format {
        SbomFormat::Cyclonedx => write_cyclonedx_json(bom, &fields),
        SbomFormat::Spdx => write_spdx_3_json_ld(bom, &fields),
    })
    .await??;

    let format = SbomFileFormat::from(format);
    let version = format!("{}-draft", release.version.as_deref().unwrap_or("next"));
    let name = format.safe_download_file_name(&ctx.product.name, &version);
    let disposition = format!("attachment; filename=\"{name}\"");
    let headers = hardened(format.mime_type(), disposition);
    let cache_control = [(header::CACHE_CONTROL, SIGNED_IN_SBOM_CACHE_CONTROL)];
    Ok((headers, cache_control, body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str) -> PackageRow {
        PackageRow {
            id: id.to_owned(),
            name: id.to_owned(),
            version: None,
            license: None,
            creator: None,
            depends_on: Vec::new(),
            question_count: 0,
            delivered: true,
            from_product_settings: false,
            license_lookup_available: false,
            dependencies_unknown: false,
            lacks_cpe_and_registry: false,
        }
    }

    #[test]
    fn save_response_contains_all_packages_after_unread_lock_files_change() {
        let own_change = ReleaseDependencyHashes {
            before: "a1".to_owned(),
            after: "b2".to_owned(),
        };
        let before = PageBeforeChange {
            packages: vec![row("gateway"), row("libacme")],
            unread_lock_files_checksum: "c3".to_owned(),
        };
        let page = |unread: &str| {
            let packages = vec![row("gateway")];
            ReleaseSbomResponse {
                change_key: Some(build_change_key("b2", unread, &packages)),
                packages,
                ..build_unread_release_sbom_page(
                    ReleaseState::Waiting { no_worker: false },
                    None,
                    &gradient_api_types::AnswerScope::ThisReleaseOnly,
                    Vec::new(),
                )
            }
        };
        let sent = build_change_key("a1", "c3", &before.packages);
        let only_own = |page: ReleaseSbomResponse| {
            client_needs_only_own_change(Some(&sent), &before, &own_change, &page)
        };
        assert!(only_own(page("c3")));
        assert!(!only_own(page("d4")));
    }
}
