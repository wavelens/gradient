/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use axum::extract::{Multipart, State};
use axum::{Extension, Json};
use gradient_api_types::{
    LockFilePreview, LockFilePreviewRequest, PreviewPackage, TextLockReadSettings,
};
use gradient_core::ServerState;
use gradient_db::sbom::answer_reads::load_file_texts_by_hex_sha256;
use gradient_db::sbom::settings_checks::{SbomCheckError, reader_settings_to_sbom};
use gradient_db::sbom::{
    MAX_PROGRAM_BYTES, UploadedProgramCheckError, run_wasm_file_read_on_sample, write_merged_sbom,
};
use gradient_sbom::{
    LockFilePackage, LockFileParser, LockFileReadResult, TextLockFile, guess_text_lock_file,
};
use gradient_scheduler::Scheduler;
use gradient_types::*;

use super::multipart_upload::{
    MAX_FORM_BYTES, parse_uploaded_file_blocking, read_upload_fields_and_file_with_size_limit,
};
use super::sbom::load_ready_merge_input;
use super::{EDIT_PRODUCTS, ReleaseAccessContext};
use crate::access::Caller;
use crate::api_spec::ProjectPath;
use crate::authorization::MaybeApiKey;
use crate::endpoints::sbom_settings::refusal::SbomRefusal;
use crate::error::{WebError, WebResult};
use crate::extractors::{DependencyClosurePermit, JsonBody, Path};
use crate::helpers::{OptionExt, ok_json};
use crate::resource::Resource;
use crate::scope::{ProjectScope, Requires, can};
use crate::upload_body::UploadBody;

const SHOWN_LINES: usize = 50;
const SHOWN_PACKAGES: usize = 50;
const MAX_LINE_CHARS: usize = 1000;
const MAX_UNREAD_LINES: usize = 1000;
pub(crate) const MAX_SAMPLE_FORM_BYTES: usize = MAX_FORM_BYTES + MAX_PROGRAM_BYTES;

#[expect(dead_code, reason = "only the API description can use this form")]
#[derive(utoipa::ToSchema)]
pub(crate) struct SampleFileForm {
    /// The sample file, at most 7 MiB.
    #[schema(value_type = String, format = Binary)]
    file: Vec<u8>,
    /// `TextLockReadSettings` as JSON.
    settings: Option<String>,
    /// The WebAssembly program of a reader, at most 10 MiB.
    #[schema(value_type = Option<String>, format = Binary)]
    program: Option<Vec<u8>>,
}

fn read_lock_file_preview(
    file_name: &str,
    bytes: &[u8],
    settings: Option<&TextLockFile>,
) -> Result<LockFilePreview, serde_json::Error> {
    let guess = guess_text_lock_file(bytes);
    let read = settings.unwrap_or(&guess).parse(file_name, bytes);
    build_lock_file_preview(bytes, read.map_err(|error| error.to_string()), &guess)
}

fn build_lock_file_preview(
    bytes: &[u8],
    read: Result<LockFileReadResult, String>,
    guess: &TextLockFile,
) -> Result<LockFilePreview, serde_json::Error> {
    let (read, error) = match read {
        Ok(read) => (read, None),
        Err(error) => (Default::default(), Some(error)),
    };
    let lines = bytes.split(|byte| *byte == b'\n').take(SHOWN_LINES);
    let lines = lines.map(|line| {
        let line = &line[..line.len().min(4 * MAX_LINE_CHARS)];
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches('\r').chars();
        line.take(MAX_LINE_CHARS).collect()
    });
    let guess: TextLockReadSettings = serde_json::from_value(serde_json::to_value(guess)?)?;
    Ok(LockFilePreview {
        lines: lines.collect(),
        package_count: u32::try_from(read.packages.len()).unwrap_or(u32::MAX),
        packages: read
            .packages
            .into_iter()
            .take(SHOWN_PACKAGES)
            .map(preview_package)
            .collect(),
        unread_lines: read
            .unread_lines
            .into_iter()
            .take(MAX_UNREAD_LINES)
            .collect(),
        error,
        guess,
    })
}

fn preview_package(package: LockFilePackage) -> PreviewPackage {
    PreviewPackage {
        name: package.name,
        version: package.version,
        license: package.license,
        creator: package.author,
        dependencies: package.dependencies,
    }
}

#[utoipa::path(
    post,
    path = "/releases/{release}/lock-file-preview",
    operation_id = "previewReleaseLockFile",
    tag = "releases",
    summary = "Preview lock file",
    description = "Reads a lock file of the release with `settings` and returns the first 50 lines and packages. Without `settings` the server suggests them. The server stores nothing. The response is `404` if the project can't read the file. The caller needs the `editProducts` permission.",
    params(("release" = ProductReleaseId, Path)),
    request_body = LockFilePreviewRequest,
    responses((status = OK, description = "Lines and packages of the file", body = LockFilePreview), WebError)
)]
pub async fn preview_lock_file(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(scheduler): Extension<Arc<Scheduler>>,
    Path(release): Path<ProductReleaseId>,
    permit: DependencyClosurePermit,
    JsonBody(body): JsonBody<LockFilePreviewRequest>,
) -> WebResult<Json<BaseResponse<LockFilePreview>>> {
    let (caller, api_key) = (Caller::User(&user), api_key.as_ref());
    let ctx =
        ReleaseAccessContext::load(&state.web_db, release, caller, api_key, EDIT_PRODUCTS).await?;
    let settings = body
        .settings
        .as_ref()
        .map(reader_settings_to_sbom)
        .transpose()?;
    let ready =
        load_ready_merge_input(&state.db(), &scheduler, ctx.project.id, release, permit).await?;
    let (_, input, _permit) = ready.map_err(SbomRefusal::NotReady)?;
    let LockFilePreviewRequest { package, file, .. } = body;
    let asked_file = file.clone();
    let checksum = write_merged_sbom(input, move |bom| {
        let mut questions = bom.questions.iter();
        let open = questions.find(|open| {
            open.file.as_ref() == Some(&asked_file)
                && open.asked_package_ids().any(|asked| asked == package)
        });
        let question = open.and_then(|open| open.question.as_ref());
        let question = question.unwrap_or(&asked_file);
        let package = open.map_or(&package, |open| &open.package);
        let package = bom.packages.iter().find(|known| known.id == *package)?;
        let texts = &package.current_texts.contents;
        texts.get(question).map(|asked| asked.text.clone())
    })
    .await?
    .or_not_found(Resource::File)?;
    let bytes = load_file_texts_by_hex_sha256(&state.web_db, std::slice::from_ref(&checksum))
        .await?
        .remove(&checksum)
        .or_not_found(Resource::File)?;
    let preview = parse_uploaded_file_blocking(move || {
        read_lock_file_preview(&file, &bytes, settings.as_ref())
    });
    Ok(ok_json(preview.await?.map_err(anyhow::Error::from)?))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/lock-file-preview",
    operation_id = "previewSampleLockFile",
    tag = "projects",
    summary = "Preview sample lock file",
    description = "Read an uploaded sample file and return the first 50 lines and packages. Use `settings` to read the file by columns, or `program` to read it with a WebAssembly program. A request with both can get response `400`. The time limit and size limit match the limits on a server release read. Failed programs report the reason in `error`. The server can suggest `settings` when neither is present. The server does not store the file or the program. The caller must have the `editProducts` permission.",
    params(ProjectPath),
    request_body(content = SampleFileForm, content_type = "multipart/form-data"),
    responses((status = OK, description = "Lines and packages of the file", body = LockFilePreview), WebError)
)]
pub async fn preview_sample_lock_file(
    scope: ProjectScope<Requires<can::EditProducts>>,
    UploadBody { content, .. }: UploadBody<Multipart>,
) -> WebResult<Json<BaseResponse<LockFilePreview>>> {
    let mut upload =
        read_upload_fields_and_file_with_size_limit(content, &["settings"], &["program"]).await?;
    if let Some(program) = upload.other_form_parts.remove("program") {
        if upload.fields.contains_key("settings") {
            return Err(SbomRefusal::SettingsAndProgramSent.into());
        }
        let file = upload.file.clone();
        let read =
            run_wasm_file_read_on_sample(scope.project.id, &program, upload.file_name, file).await;
        let read = match read {
            Ok(read) => Ok(read),
            Err(UploadedProgramCheckError::Refused(reason)) => Err(reason),
            Err(error) => return Err(error.into()),
        };
        let preview = parse_uploaded_file_blocking(move || {
            build_lock_file_preview(&upload.file, read, &guess_text_lock_file(&upload.file))
        });
        return Ok(ok_json(preview.await?.map_err(anyhow::Error::from)?));
    }
    let settings = upload
        .fields
        .get("settings")
        .map(|settings| {
            let settings: TextLockReadSettings = serde_json::from_str(settings)
                .map_err(|error| SbomCheckError::InvalidReaderSettings(error.to_string()))?;
            reader_settings_to_sbom(&settings)
        })
        .transpose()?;
    let preview = parse_uploaded_file_blocking(move || {
        read_lock_file_preview(&upload.file_name, &upload.file, settings.as_ref())
    });
    Ok(ok_json(preview.await?.map_err(anyhow::Error::from)?))
}
