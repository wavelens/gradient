/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::error::Error;
use std::time::Duration;

use anyhow::{Context, Result};
use gradient_api_types::ReleaseAttachmentStatus;
use gradient_db::WorkerDb;
use gradient_db::git_host_connection_repository_grants::GitHostConnectionRepositoryGrantError;
use gradient_db::git_host_connections::tasks_using_connection;
use gradient_db::lookup::by_id;
use gradient_db::sbom::package_changes::read_product_name;
use gradient_db::sbom::publish::{
    SbomFileFormat, find_published_sbom, load_sbom_archive, newest_sbom_has_tag,
    queue_tagged_sbom_uploads, write_published_sbom_attachment_if_changed,
};
use gradient_db::sbom::sbom_zstd;
use gradient_db::sbom::settings_reads::find_writable_signing_cache;
use gradient_entity::released_sbom::ReleasedSbomListRow;
use gradient_git_host::reporter::SbomUploadError;
use gradient_sources::sbom_publish::sign_unsigned_sboms;
use gradient_types::events::release::StateChanged;
use gradient_types::flake_url::{event_repo_matches_task, parse_owner_repo};
use gradient_types::*;
use gradient_util::outbound_http_status_error::OutboundHttpNonSuccessStatusError;
use sea_orm::{
    ColumnTrait, Condition, EntityTrait, JoinType, QueryFilter, QueryOrder, QuerySelect,
    QueryTrait, RelationTrait, TransactionTrait,
};
use tracing::warn;

use crate::context::CiContext;
use crate::task_commit_status_posting::build_task_git_host_client;

const RELEASE_UPLOAD_MAX_SECS: u64 = 540;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadTemporaryErrorAction {
    ReturnError,
    StoreFailure,
}

#[derive(Debug, thiserror::Error)]
enum UploadRequestError {
    #[error(
        "Gradient can't read the owner and name of the repository from the address of the task."
    )]
    RepositoryAddressMissingOwnerOrName,
    #[error(transparent)]
    RepositoryNotGrantedGitHostConnection(#[from] GitHostConnectionRepositoryGrantError),
    #[error("The connection to the Git host doesn't work. Check the connection of the task.")]
    GitConnectionUnavailable,
    #[error("The files wait for their signature. The signing cache can't sign them yet.")]
    UnsignedSbomFiles,
    #[error("The upload to the Git host took too long.")]
    UploadTimedOut,
    #[error("Gradient can't read the stored SBOM files.")]
    StoredSbomUnreadable,
}

enum SignatureStatus {
    ReadyToUpload,
    WrittenAndRequeued,
    SignatureWriteFailed,
}

struct UploadResult {
    status: ReleaseAttachmentStatus,
    message: Option<String>,
    url: Option<String>,
}

struct ReleaseSbomUpload {
    release: MProductRelease,
    product: MProduct,
    task: MTask,
    sbom: ReleasedSbomListRow,
}

/// Files go out only after signing. Without a signature, the first action of this function is to sign. Stored signatures queue the upload again. Files go out without a signature only on the last try.
pub async fn upload_release_sbom(
    ctx: &CiContext,
    release: ProductReleaseId,
    on_temporary_error: UploadTemporaryErrorAction,
) -> Result<()> {
    let Some(upload) = ReleaseSbomUpload::load(&ctx.db.worker_db, release).await? else {
        return Ok(());
    };
    let build_tag = upload.sbom.build_git_tag_name.as_deref();
    let Some(tag) = build_tag.filter(|_| upload.product.attach_to_git_host_release) else {
        let (task, project) = (upload.task.id, upload.task.project);
        let tx = ctx.db.worker_db.begin().await?;
        queue_tagged_sbom_uploads(&tx, project, &[release]).await?;
        tx.commit().await?;
        ctx.db.events.publish(StateChanged { release, task });
        return Ok(());
    };
    let is_last_try = on_temporary_error == UploadTemporaryErrorAction::StoreFailure;
    let time_limit = Duration::from_secs(RELEASE_UPLOAD_MAX_SECS);
    let sign_and_attach = upload.sign_and_attach_files(ctx, tag, is_last_try);
    let attached = tokio::time::timeout(time_limit, sign_and_attach)
        .await
        .unwrap_or_else(|_| Err(UploadRequestError::UploadTimedOut.into()));
    let error = match attached {
        Ok(None) => return Ok(()),
        Ok(Some(result)) => {
            return upload
                .write_upload_result_and_notify_pages(ctx, result)
                .await;
        }
        Err(error) => error,
    };
    let is_final = is_last_try || upload_cannot_be_retried(&error);
    let status = match is_final {
        true => ReleaseAttachmentStatus::Failed,
        false => ReleaseAttachmentStatus::Waiting,
    };
    let result = UploadResult {
        status,
        message: Some(upload_error_user_text(&error)),
        url: None,
    };
    upload
        .write_upload_result_and_notify_pages(ctx, result)
        .await?;
    if !is_final {
        return Err(error);
    }
    warn!(error = format!("{error:#}"), release = %upload.release.id, "Failed to attach the published SBOM to the release on the Git host. The release shows the reason.");
    Ok(())
}

pub async fn queue_sbom_upload_after_release_created(
    ctx: &CiContext,
    connection: GitHostConnectionId,
    repository_urls: &[String],
    tag: &str,
) -> Result<usize> {
    let db = &ctx.db.worker_db;
    let tasks = tasks_using_connection(db, connection).await?;
    let with_tag = EReleasedSbom::find()
        .select_only()
        .column(CReleasedSbom::Release)
        .filter(CReleasedSbom::BuildGitTagName.eq(tag));
    let mut queued = 0;
    for task in tasks {
        if !event_repo_matches_task(repository_urls, &task.repository) {
            continue;
        }
        let releases: Vec<ProductReleaseId> = EProductRelease::find()
            .select_only()
            .column(CProductRelease::Id)
            .join(
                JoinType::InnerJoin,
                gradient_entity::product_release::Relation::Product.def(),
            )
            .filter(CProduct::Task.eq(task.id))
            .filter(CProductRelease::Id.in_subquery(with_tag.clone().into_query()))
            .order_by_asc(CProductRelease::Id)
            .into_tuple()
            .all(db)
            .await?;
        for release in releases {
            if !newest_sbom_has_tag(db, release, tag).await? {
                continue;
            }
            let tx = db.begin().await?;
            let waiting = queue_tagged_sbom_uploads(&tx, task.project, &[release]).await?;
            tx.commit().await?;
            queued += waiting.len();
            for release in waiting {
                let task = task.id;
                ctx.db.events.publish(StateChanged { release, task });
            }
        }
    }
    Ok(queued)
}

impl ReleaseSbomUpload {
    async fn load(db: &WorkerDb, release: ProductReleaseId) -> Result<Option<Self>> {
        let Some(release) = by_id::<EProductRelease, _>(db, release).await? else {
            return Ok(None);
        };
        let Some(product) = by_id::<EProduct, _>(db, release.product).await? else {
            return Ok(None);
        };
        let Some(task) = by_id::<ETask, _>(db, product.task).await? else {
            return Ok(None);
        };
        let of_release = CReleasedSbom::Release.eq(release.id);
        let sbom = find_published_sbom(db, of_release, None).await?;
        Ok(sbom.map(|sbom| Self {
            release,
            product,
            task,
            sbom,
        }))
    }

    async fn sign_and_attach_files(
        &self,
        ctx: &CiContext,
        tag: &str,
        is_last_try: bool,
    ) -> Result<Option<UploadResult>> {
        let signature = self
            .sign_sbom_if_signature_missing(ctx)
            .await
            .context(UploadRequestError::UnsignedSbomFiles)?;
        match signature {
            SignatureStatus::WrittenAndRequeued => return Ok(None),
            SignatureStatus::SignatureWriteFailed if !is_last_try => {
                return Err(UploadRequestError::UnsignedSbomFiles.into());
            }
            SignatureStatus::SignatureWriteFailed | SignatureStatus::ReadyToUpload => {}
        }
        let db = &ctx.db.worker_db;
        let files = self
            .published_sbom_files(db)
            .await
            .context(UploadRequestError::StoredSbomUnreadable)?;
        let files_to_delete = self
            .signature_file_names_to_delete(db, tag, &files)
            .await
            .context(UploadRequestError::StoredSbomUnreadable)?;
        let (owner, repo) = parse_owner_repo(&self.task.repository)
            .ok_or(UploadRequestError::RepositoryAddressMissingOwnerOrName)?;
        let client = build_task_git_host_client(ctx, &self.task)
            .await
            .context(UploadRequestError::GitConnectionUnavailable)?
            .map_err(UploadRequestError::from)?;
        let page = client
            .attach_sbom_to_release(&owner, &repo, tag, &files, &files_to_delete)
            .await?;
        let status = match page {
            Some(_) => ReleaseAttachmentStatus::Attached,
            None => ReleaseAttachmentStatus::NoRelease,
        };
        Ok(Some(UploadResult {
            status,
            message: None,
            url: page.map(String::from),
        }))
    }

    async fn sign_sbom_if_signature_missing(&self, ctx: &CiContext) -> Result<SignatureStatus> {
        let (db, project) = (&ctx.db.worker_db, self.task.project);
        let is_signed = |sbom: &ReleasedSbomListRow| sbom.public_key.is_some();
        if is_signed(&self.sbom) || find_writable_signing_cache(db, project).await?.is_none() {
            return Ok(SignatureStatus::ReadyToUpload);
        }
        sign_unsigned_sboms(&ctx.db, project).await?;
        let sbom = find_published_sbom(db, CReleasedSbom::Id.eq(self.sbom.id), None).await?;
        Ok(match sbom.as_ref().is_some_and(is_signed) {
            true => SignatureStatus::WrittenAndRequeued,
            false => SignatureStatus::SignatureWriteFailed,
        })
    }

    async fn published_sbom_files(&self, db: &WorkerDb) -> Result<Vec<(String, Vec<u8>)>> {
        let version = self.release.version.as_deref().unwrap_or_default();
        let mut files = Vec::new();
        for (format, signature) in [
            (SbomFileFormat::Cyclonedx, &self.sbom.cyclonedx_signature),
            (SbomFileFormat::Spdx, &self.sbom.spdx_signature),
        ] {
            let stored = load_sbom_archive(db, self.sbom.id, format)
                .await?
                .context("the published SBOM was deleted")?;
            let unpack = move || sbom_zstd::decompress(&stored);
            let document = tokio::task::spawn_blocking(unpack).await??;
            let name = format.safe_download_file_name(&self.product.name, version);
            let signature = signature.as_ref();
            let signature = signature.map(|text| (format!("{name}.sig"), text.clone().into()));
            files.push((name, document));
            files.extend(signature);
        }
        Ok(files)
    }

    async fn signature_file_names_to_delete(
        &self,
        db: &WorkerDb,
        tag: &str,
        files: &[(String, Vec<u8>)],
    ) -> Result<Vec<String>> {
        if self.sbom.public_key.is_some() {
            return Ok(Vec::new());
        }
        let signed_before = Condition::all()
            .add(CReleasedSbom::Release.eq(self.release.id))
            .add(CReleasedSbom::BuildGitTagName.eq(tag))
            .add(CReleasedSbom::PublicKey.is_not_null());
        let Some(signed_before) = find_published_sbom(db, signed_before, None).await? else {
            return Ok(Vec::new());
        };
        let stored = load_sbom_archive(db, signed_before.id, SbomFileFormat::Cyclonedx)
            .await?
            .context("the signed SBOM was deleted")?;
        let read_name = move || -> Result<String> {
            Ok(read_product_name(sbom_zstd::open_zstd_reader(&stored)?)?)
        };
        let product = tokio::task::spawn_blocking(read_name).await??;
        let version = self.release.version.as_deref().unwrap_or_default();
        let signed_before_file_names = [SbomFileFormat::Cyclonedx, SbomFileFormat::Spdx]
            .map(|format| format.safe_download_file_name(&product, version));
        let names = files.iter().map(|(name, _)| name);
        Ok(names
            .filter(|name| signed_before_file_names.contains(name))
            .map(|name| format!("{name}.sig"))
            .collect())
    }

    async fn write_upload_result_and_notify_pages(
        &self,
        ctx: &CiContext,
        result: UploadResult,
    ) -> Result<()> {
        let UploadResult {
            status,
            message,
            url,
        } = result;
        let tx = ctx.db.worker_db.begin().await?;
        let (sbom, status) = (self.sbom.id, Some(status));
        let is_changed =
            write_published_sbom_attachment_if_changed(&tx, sbom, status, message, url).await?;
        tx.commit().await?;
        if is_changed {
            ctx.db.events.publish(StateChanged {
                release: self.release.id,
                task: self.task.id,
            });
        }
        Ok(())
    }
}

fn upload_error_user_text(error: &anyhow::Error) -> String {
    let upload_error = error.downcast_ref::<SbomUploadError>();
    let request_error = error.downcast_ref::<UploadRequestError>();
    upload_error
        .map(ToString::to_string)
        .or_else(|| request_error.map(ToString::to_string))
        .unwrap_or_else(|| UploadRequestError::GitConnectionUnavailable.to_string())
}

fn upload_cannot_be_retried(error: &anyhow::Error) -> bool {
    use UploadRequestError::{
        RepositoryAddressMissingOwnerOrName, RepositoryNotGrantedGitHostConnection,
    };
    let refused_request = matches!(
        error.downcast_ref(),
        Some(RepositoryAddressMissingOwnerOrName | RepositoryNotGrantedGitHostConnection(_))
    );
    let refused_by_release = error
        .downcast_ref::<SbomUploadError>()
        .is_some_and(|error| error.source().is_none());
    let refused_by_status = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<OutboundHttpNonSuccessStatusError>())
        .is_some_and(OutboundHttpNonSuccessStatusError::is_not_retryable);
    refused_request || refused_by_release || refused_by_status
}
