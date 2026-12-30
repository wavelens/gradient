/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::Json;
use gradient_api_types::{
    CreateFilePatternRequest, DeletedResponse, FilePatternUpdateRequest, ProjectFilePattern,
};
use gradient_db::sbom::settings_checks::check_file_pattern;
use gradient_db::sbom::settings_reads::MAX_SBOM_ENTRIES_PER_KIND;
use gradient_db::sbom::settings_reads::load_project_file_patterns;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::ConnectionTrait;

use super::lock_project_for_sbom_change;
use super::refusal::{SbomRefusal, refuse_managed_change};
use crate::api_spec::{FilePatternPath, ProjectPath};
use crate::audit::Audit;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::{OptionExt, ok_json};
use crate::refusal::Change;
use crate::resource::Resource;
use crate::scope::{ProjectScope, Readable, Requires, can};

fn pattern_response(pattern: MProjectFilePattern) -> ProjectFilePattern {
    ProjectFilePattern {
        file_pattern: pattern.file_pattern,
        executable: pattern.executable,
        archive: pattern.archive,
        managed: pattern.managed,
    }
}

fn pattern_audit_metadata(pattern: &MProjectFilePattern) -> serde_json::Value {
    serde_json::json!({
        "file_pattern": pattern.file_pattern,
        "executable": pattern.executable,
        "archive": pattern.archive,
    })
}

async fn load_pattern<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    pattern: &str,
) -> WebResult<MProjectFilePattern> {
    load_project_file_patterns(db, project)
        .await?
        .into_iter()
        .find(|row| row.file_pattern == pattern)
        .or_not_found(Resource::FilePattern)
}

#[utoipa::path(
    get,
    path = "/projects/{project}/file-patterns",
    operation_id = "listProjectFilePatterns",
    tag = "projects",
    summary = "List file patterns",
    description = "Lists the file names that count as executable files or archives in this project. Anyone with read access to the project can call this endpoint.",
    params(ProjectPath),
    responses((status = OK, description = "Patterns by name", body = Vec<ProjectFilePattern>), WebError)
)]
pub async fn list_file_patterns(
    ProjectScope { project, db, .. }: ProjectScope<Readable>,
) -> WebResult<Json<BaseResponse<Vec<ProjectFilePattern>>>> {
    let patterns = load_project_file_patterns(&db.web_db, project.id).await?;
    Ok(ok_json(
        patterns.into_iter().map(pattern_response).collect(),
    ))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/file-patterns",
    operation_id = "createProjectFilePattern",
    tag = "projects",
    summary = "Add file pattern",
    description = "Sets whether files whose names match `file_pattern` count as executables or archives in all SBOMs of the project. This setting replaces what the server detected. With both `false` the files count as neither. The caller must have `editProducts` permission.",
    params(ProjectPath),
    request_body = CreateFilePatternRequest,
    responses((status = OK, description = "The new pattern", body = ProjectFilePattern), WebError)
)]
pub async fn create_file_pattern(
    ProjectScope { project, db, .. }: ProjectScope<Requires<can::EditProducts>>,
    audit: Audit,
    JsonBody(body): JsonBody<CreateFilePatternRequest>,
) -> WebResult<Json<BaseResponse<ProjectFilePattern>>> {
    let pattern = MProjectFilePattern {
        project: project.id,
        file_pattern: check_file_pattern(&body.file_pattern)?,
        executable: body.executable,
        archive: body.archive,
        managed: false,
    };
    let tx = lock_project_for_sbom_change(&db.web_db, project.id).await?;
    let existing = load_project_file_patterns(&tx, project.id).await?;
    let name = pattern.file_pattern.to_lowercase();
    if existing
        .iter()
        .any(|other| other.file_pattern.to_lowercase() == name)
    {
        return Err(SbomRefusal::FilePatternExists(pattern.file_pattern).into());
    }
    if existing.len() >= MAX_SBOM_ENTRIES_PER_KIND {
        return Err(SbomRefusal::TooManyEntries.into());
    }
    let pattern = gradient_db::rows::insert::<EProjectFilePattern, _>(&tx, pattern).await?;
    tx.commit().await?;
    audit
        .write(
            Action::ProjectFilePatternCreate,
            EventOwner::project(project.id),
            pattern_audit_metadata(&pattern),
        )
        .await;
    Ok(ok_json(pattern_response(pattern)))
}

#[utoipa::path(
    patch,
    path = "/projects/{project}/file-patterns/{pattern}",
    operation_id = "updateProjectFilePattern",
    tag = "projects",
    summary = "Change file pattern",
    description = "Changes the fields in the request. The response is `403` for a pattern from the server configuration. The caller needs the `editProducts` permission.",
    params(FilePatternPath),
    request_body = FilePatternUpdateRequest,
    responses((status = OK, description = "The changed pattern", body = ProjectFilePattern), WebError)
)]
pub async fn change_file_pattern(
    ProjectScope {
        project,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::EditProducts>>,
    audit: Audit,
    JsonBody(body): JsonBody<FilePatternUpdateRequest>,
) -> WebResult<Json<BaseResponse<ProjectFilePattern>>> {
    let name: String = params.param("pattern")?;
    let tx = lock_project_for_sbom_change(&db.web_db, project.id).await?;
    let before = load_pattern(&tx, project.id, &name).await?;
    refuse_managed_change(before.managed, Change::Modify, Resource::FilePattern)?;
    let mut pattern = before.clone();
    pattern.executable = body.executable.unwrap_or(before.executable);
    pattern.archive = body.archive.unwrap_or(before.archive);
    if pattern != before {
        pattern = gradient_db::rows::upsert_row::<EProjectFilePattern, _>(&tx, pattern).await?;
        tx.commit().await?;
        let mut metadata = pattern_audit_metadata(&pattern);
        metadata["before"] = pattern_audit_metadata(&before);
        audit
            .write(
                Action::ProjectFilePatternUpdate,
                EventOwner::project(project.id),
                metadata,
            )
            .await;
    }
    Ok(ok_json(pattern_response(pattern)))
}

#[utoipa::path(
    delete,
    path = "/projects/{project}/file-patterns/{pattern}",
    operation_id = "deleteProjectFilePattern",
    tag = "projects",
    summary = "Delete file pattern",
    description = "Deletes a pattern. The SBOMs then use what the server detected. The response is `403` for a pattern from the server configuration. Callers need the `editProducts` permission.",
    params(FilePatternPath),
    responses((status = OK, description = "Pattern deleted", body = DeletedResponse), WebError)
)]
pub async fn delete_file_pattern(
    ProjectScope {
        project,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::EditProducts>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<DeletedResponse>>> {
    let name: String = params.param("pattern")?;
    let tx = lock_project_for_sbom_change(&db.web_db, project.id).await?;
    let pattern = load_pattern(&tx, project.id, &name).await?;
    refuse_managed_change(pattern.managed, Change::Delete, Resource::FilePattern)?;
    let metadata = pattern_audit_metadata(&pattern);
    gradient_db::rows::delete::<EProjectFilePattern, _>(&tx, pattern).await?;
    tx.commit().await?;
    audit
        .write(
            Action::ProjectFilePatternDelete,
            EventOwner::project(project.id),
            metadata,
        )
        .await;
    Ok(ok_json(DeletedResponse { deleted: true }))
}
