/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

use axum::Json;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use gradient_api_types::{
    ChangeLockFileParserRequest, CheckLockFileParserRequest, CreateLockFileParserRequest,
    DeletedResponse, LockFileParser, ReadableFileNamesResponse,
};
use gradient_db::sbom::copy_sbom_to_project::LockFileReaderCopy;
use gradient_db::sbom::settings_checks::{
    check_file_pattern, check_name, check_pname, validate_reader_settings_json,
};
use gradient_db::sbom::settings_reads::MAX_SBOM_ENTRIES_PER_KIND;
use gradient_db::sbom::settings_reads::load_project_lock_file_parsers_by_name;
use gradient_db::sbom::{
    UploadedProgramCheckError, compile_refusal_reason, wait_and_compile_wasm_file_reads,
};
use gradient_sbom::KNOWN_LOCK_FILES;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::ConnectionTrait;
use sha2::{Digest, Sha256};

use super::refusal::{SbomRefusal, refuse_managed_change};
use super::{lock_project_for_sbom_change, restart_release_reads};
use crate::api_spec::{LockFileReaderPath, ProjectPath};
use crate::audit::Audit;
use crate::error::{ErrorCode, WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::{OptionExt, ok_json};
use crate::refusal::Change;
use crate::resource::Resource;
use crate::scope::{ProjectScope, Readable, Requires, can};

pub(crate) const MAX_UPLOAD_REQUEST_BYTES: usize = 15 * 1024 * 1024;
const CHECK_BUSY_RETRY_AFTER: Duration = Duration::from_secs(10);

fn reader_response(reader: MLockFileParser) -> LockFileParser {
    LockFileParser {
        id: Some(reader.id),
        name: reader.name,
        file_pattern: reader.file_pattern,
        pname: reader.pname,
        settings: reader
            .text_settings
            .and_then(|settings| serde_json::from_value(settings).ok()),
        is_wasm: reader.wasm.is_some(),
        compile_refusal_reason: compile_refusal_reason(reader.id, reader.revision),
        built_in: false,
        managed: reader.managed,
    }
}

fn built_in_reader_response((file_pattern, name): (&str, &str)) -> LockFileParser {
    LockFileParser {
        id: None,
        name: name.to_owned(),
        file_pattern: file_pattern.to_owned(),
        pname: None,
        settings: None,
        is_wasm: true,
        compile_refusal_reason: None,
        built_in: true,
        managed: false,
    }
}

impl From<UploadedProgramCheckError> for WebError {
    fn from(error: UploadedProgramCheckError) -> Self {
        match error {
            UploadedProgramCheckError::Busy(_) => Self::ProgramCheckBusy {
                retry_after: CHECK_BUSY_RETRY_AFTER,
            },
            UploadedProgramCheckError::Refused(reason) => {
                SbomRefusal::ServerRefusedProgram(reason).into()
            }
            UploadedProgramCheckError::CompileStartFailed(error) => {
                Self::ServiceUnavailable(ErrorCode::SERVICE_UNAVAILABLE, error)
            }
            UploadedProgramCheckError::Database(error) => error.into(),
        }
    }
}

async fn decode_and_compile_uploaded_program(
    project: ProjectId,
    wasm: &str,
) -> WebResult<(Vec<u8>, Vec<String>)> {
    let refused = |reason: &str| SbomRefusal::ServerRefusedProgram(reason.to_owned());
    let program = STANDARD
        .decode(wasm)
        .map_err(|_| refused("The program is not valid base64"))?;
    let file_names = wait_and_compile_wasm_file_reads(project, &program).await?;
    Ok((program, file_names))
}

fn find_conflicting_reader<'r>(
    readers: &'r [MLockFileParser],
    changed: &MLockFileParser,
) -> Option<&'r MLockFileParser> {
    readers.iter().find(|other| {
        other.id != changed.id
            && other.pname == changed.pname
            && other.file_pattern.to_lowercase() == changed.file_pattern.to_lowercase()
    })
}

pub(crate) fn reader_audit_metadata(reader: &MLockFileParser) -> serde_json::Value {
    serde_json::json!({
        "reader_id": reader.id,
        "name": reader.name,
        "file_pattern": reader.file_pattern,
        "pname": reader.pname,
        "settings": reader.text_settings,
        "program_sha256": reader.wasm.as_ref().map(|wasm| hex::encode(Sha256::digest(wasm))),
    })
}

pub(crate) fn build_copied_reader_audit_json(copy: &LockFileReaderCopy) -> serde_json::Value {
    let mut metadata = reader_audit_metadata(&copy.reader);
    metadata["program_sha256"] = copy.program_sha256.clone().into();
    metadata
}

async fn load_reader<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    id: LockFileParserId,
) -> WebResult<MLockFileParser> {
    gradient_db::lookup::by_id::<ELockFileParser, _>(db, id)
        .await?
        .filter(|reader| reader.project == project)
        .or_not_found(Resource::LockFileReader)
}

#[utoipa::path(
    get,
    path = "/projects/{project}/lock-file-parsers",
    operation_id = "listProjectLockFileParsers",
    tag = "projects",
    summary = "List lock file readers",
    description = "Call this endpoint to list how the server can read package lists. Readers bundled with the server come first. Project readers for the same filename replace them. Anyone with read access to the project can call this endpoint.",
    params(ProjectPath),
    responses((status = OK, description = "Readers by name", body = Vec<LockFileParser>), WebError)
)]
pub async fn list_lock_file_readers(
    ProjectScope { project, db, .. }: ProjectScope<Readable>,
) -> WebResult<Json<BaseResponse<Vec<LockFileParser>>>> {
    let readers = load_project_lock_file_parsers_by_name(&db.web_db, project.id).await?;
    let built_in = KNOWN_LOCK_FILES.into_iter().map(built_in_reader_response);
    let own = readers.into_iter().map(reader_response);
    Ok(ok_json(built_in.chain(own).collect()))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/lock-file-parsers/check",
    operation_id = "checkProjectLockFileParser",
    tag = "projects",
    summary = "Check lock file reader program",
    description = "Compile the WebAssembly program without saving the program. Return the names of readable files. Use these names as candidates for `file_pattern`. Programs that import functions, miss exports, or exceed limits produce a `400` response with a reason. The response is `503` with a `Retry-After` header if the server is still checking another program. The response is `503` without this header if the server can't start the compiler. The caller must have `editProducts` permission.",
    params(ProjectPath),
    request_body = CheckLockFileParserRequest,
    responses((status = OK, description = "Names of readable files", body = ReadableFileNamesResponse), WebError)
)]
pub async fn check_lock_file_readers(
    ProjectScope { project, .. }: ProjectScope<Requires<can::EditProducts>>,
    JsonBody(body): JsonBody<CheckLockFileParserRequest>,
) -> WebResult<Json<BaseResponse<ReadableFileNamesResponse>>> {
    let (_, file_names) = decode_and_compile_uploaded_program(project.id, &body.wasm).await?;
    Ok(ok_json(ReadableFileNamesResponse { file_names }))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/lock-file-parsers",
    operation_id = "createProjectLockFileParser",
    tag = "projects",
    summary = "Add lock file reader",
    description = "Add a reader for files that match `file_pattern`. Use `settings` or a WebAssembly program in `wasm` to read the file. Files with neither option stay unresolved for the release. A reader with `pname` can apply only to that package and take precedence over other readers. The response is `409` with the names of other readers if these files already have a reader in the project. The worker can read the open release again to find the file. The response is `503` with a `Retry-After` header if the server is still checking another program. The response is `503` without this header if the server can't start the compiler. Callers need `editProducts` permission.",
    params(ProjectPath),
    request_body = CreateLockFileParserRequest,
    responses((status = OK, description = "The new reader", body = LockFileParser), WebError)
)]
pub async fn create_lock_file_reader(
    ProjectScope {
        project, user, db, ..
    }: ProjectScope<Requires<can::EditProducts>>,
    audit: Audit,
    JsonBody(body): JsonBody<CreateLockFileParserRequest>,
) -> WebResult<Json<BaseResponse<LockFileParser>>> {
    if body.wasm.is_some() && body.settings.is_some() {
        return Err(SbomRefusal::SettingsAndProgramSent.into());
    }
    let mut reader = MLockFileParser {
        id: LockFileParserId::now_v7(),
        project: project.id,
        name: check_name("The name", &body.name)?,
        file_pattern: check_file_pattern(&body.file_pattern)?,
        pname: check_pname(body.pname.as_deref())?,
        text_settings: validate_reader_settings_json(body.settings.as_ref())?,
        ..Default::default()
    };
    if let Some(wasm) = &body.wasm {
        let (program, _) = decode_and_compile_uploaded_program(project.id, wasm).await?;
        reader.wasm = Some(program);
    }
    let tx = lock_project_for_sbom_change(&db.web_db, project.id).await?;
    let existing = load_project_lock_file_parsers_by_name(&tx, project.id).await?;
    if let Some(other) = find_conflicting_reader(&existing, &reader) {
        return Err(SbomRefusal::ReaderExists(other.name.clone()).into());
    }
    if existing.len() >= MAX_SBOM_ENTRIES_PER_KIND {
        return Err(SbomRefusal::TooManyEntries.into());
    }
    let reader = gradient_db::rows::insert::<ELockFileParser, _>(&tx, reader).await?;
    restart_release_reads(&db, tx, project.id, user.id).await?;
    audit
        .write(
            Action::ProjectLockFileParserCreate,
            EventOwner::project(project.id),
            reader_audit_metadata(&reader),
        )
        .await;
    Ok(ok_json(reader_response(reader)))
}

#[utoipa::path(
    patch,
    path = "/projects/{project}/lock-file-parsers/{id}",
    operation_id = "updateProjectLockFileParser",
    tag = "projects",
    summary = "Change lock file reader",
    description = "Changes the fields in the request. The server then reads the files again with the new settings. The response is `403` for a reader from the server configuration. The response is `409` if another reader already reads the same files. The response is `503` with a `Retry-After` header if the server is still checking another program. The response is `503` without this header if the server can't start the compiler. The caller needs the `editProducts` permission.",
    params(LockFileReaderPath),
    request_body = ChangeLockFileParserRequest,
    responses((status = OK, description = "The changed reader", body = LockFileParser), WebError)
)]
pub async fn change_lock_file_reader(
    ProjectScope {
        project,
        user,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::EditProducts>>,
    audit: Audit,
    JsonBody(body): JsonBody<ChangeLockFileParserRequest>,
) -> WebResult<Json<BaseResponse<LockFileParser>>> {
    let id: LockFileParserId = params.param("id")?;
    if body.wasm.is_some() && body.settings.is_some() {
        return Err(SbomRefusal::SettingsAndProgramSent.into());
    }
    let program = match &body.wasm {
        Some(wasm) => {
            let (program, _) = decode_and_compile_uploaded_program(project.id, wasm).await?;
            Some(program)
        }
        None => None,
    };
    let tx = lock_project_for_sbom_change(&db.web_db, project.id).await?;
    let before = load_reader(&tx, project.id, id).await?;
    refuse_managed_change(before.managed, Change::Modify, Resource::LockFileReader)?;
    let mut reader = before.clone();
    if let Some(name) = body.name {
        reader.name = check_name("The name", &name)?;
    }
    if let Some(pattern) = body.file_pattern {
        reader.file_pattern = check_file_pattern(&pattern)?;
    }
    if let Some(pname) = body.pname {
        reader.pname = check_pname(pname.as_deref())?;
    }
    if body.settings.is_some() {
        reader.text_settings = validate_reader_settings_json(body.settings.as_ref())?;
        reader.wasm = None;
    }
    if program.is_some() {
        reader.wasm = program;
        reader.text_settings = None;
    }
    if reader == before {
        return Ok(ok_json(reader_response(reader)));
    }
    let existing = load_project_lock_file_parsers_by_name(&tx, project.id).await?;
    if let Some(other) = find_conflicting_reader(&existing, &reader) {
        return Err(SbomRefusal::ReaderExists(other.name.clone()).into());
    }
    reader.revision += 1;
    let reader = gradient_db::rows::upsert_row::<ELockFileParser, _>(&tx, reader).await?;
    restart_release_reads(&db, tx, project.id, user.id).await?;
    let mut metadata = reader_audit_metadata(&reader);
    metadata["before"] = reader_audit_metadata(&before);
    audit
        .write(
            Action::ProjectLockFileParserUpdate,
            EventOwner::project(project.id),
            metadata,
        )
        .await;
    Ok(ok_json(reader_response(reader)))
}

#[utoipa::path(
    delete,
    path = "/projects/{project}/lock-file-parsers/{id}",
    operation_id = "deleteProjectLockFileParser",
    tag = "projects",
    summary = "Delete lock file reader",
    description = "Deletes a reader. Its files become questions of the open releases again. The response is `403` for a reader from the server configuration. The caller needs the `editProducts` permission.",
    params(LockFileReaderPath),
    responses((status = OK, description = "Reader deleted", body = DeletedResponse), WebError)
)]
pub async fn delete_lock_file_reader(
    ProjectScope {
        project,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::EditProducts>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<DeletedResponse>>> {
    let id: LockFileParserId = params.param("id")?;
    let tx = lock_project_for_sbom_change(&db.web_db, project.id).await?;
    let reader = load_reader(&tx, project.id, id).await?;
    refuse_managed_change(reader.managed, Change::Delete, Resource::LockFileReader)?;
    let metadata = reader_audit_metadata(&reader);
    gradient_db::rows::delete::<ELockFileParser, _>(&tx, reader).await?;
    tx.commit().await?;
    audit
        .write(
            Action::ProjectLockFileParserDelete,
            EventOwner::project(project.id),
            metadata,
        )
        .await;
    Ok(ok_json(DeletedResponse { deleted: true }))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use axum::http::header::RETRY_AFTER;
    use axum::response::IntoResponse;
    use gradient_sbom::LockFileReadError;

    use super::*;

    #[test]
    fn a_compiler_that_does_not_start_is_reported_with_its_own_text() {
        let text = "The server couldn't start the compiler";
        let web_error =
            |error: LockFileReadError| WebError::from(UploadedProgramCheckError::from(error));

        let failed = web_error(LockFileReadError::CompileStartFailed(text.into()));
        assert!(
            matches!(&failed, WebError::ServiceUnavailable(_, message) if message == text),
            "{failed}"
        );
        let failed = failed.into_response();
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!failed.headers().contains_key(RETRY_AFTER));

        let busy = web_error(LockFileReadError::RunInterrupted(text.into())).into_response();
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(busy.headers().contains_key(RETRY_AFTER));
    }
}
