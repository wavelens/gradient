/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use axum::Json;
use gradient_api_types::{
    ChangeCustomLicenseRequest, CustomLicenseCreateRequest, DeletedResponse, ProjectLicense,
};
use gradient_db::sbom::answer_reads::packages_using_custom_license;
use gradient_db::sbom::settings_checks::{check_license_ref, check_license_text, check_name};
use gradient_db::sbom::settings_reads::MAX_SBOM_ENTRIES_PER_KIND;
use gradient_db::sbom::settings_reads::load_project_custom_licenses;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::ConnectionTrait;

use super::lock_project_for_sbom_change;
use super::refusal::{SbomRefusal, refuse_managed_change};
use crate::api_spec::{CustomLicensePath, ProjectPath};
use crate::audit::Audit;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::{OptionExt, ok_json};
use crate::refusal::Change;
use crate::resource::Resource;
use crate::scope::{ProjectScope, Readable, Requires, can};

const MAX_NAMED_PACKAGES: usize = 10;

fn license_response(license: MCustomLicense) -> ProjectLicense {
    ProjectLicense {
        id: license.id,
        license_ref: license.license_ref,
        name: license.name,
        text: license.text,
        managed: license.managed,
    }
}

pub(crate) fn license_audit_metadata(license: &MCustomLicense) -> serde_json::Value {
    serde_json::json!({
        "license_id": license.id,
        "license_ref": license.license_ref,
        "name": license.name,
    })
}

async fn load_license<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    id: CustomLicenseId,
) -> WebResult<MCustomLicense> {
    gradient_db::lookup::by_id::<ECustomLicense, _>(db, id)
        .await?
        .filter(|license| license.project == project)
        .or_not_found(Resource::CustomLicense)
}

#[utoipa::path(
    get,
    path = "/projects/{project}/custom-licenses",
    operation_id = "listProjectCustomLicenses",
    tag = "projects",
    summary = "List custom licenses",
    description = "Lists the company's own licenses. Answers can use them in addition to the licenses of the SPDX list. Anyone with read access to the project can call this endpoint.",
    params(ProjectPath),
    responses((status = OK, description = "Licenses by id", body = Vec<ProjectLicense>), WebError)
)]
pub async fn list_custom_licenses(
    ProjectScope { project, db, .. }: ProjectScope<Readable>,
) -> WebResult<Json<BaseResponse<Vec<ProjectLicense>>>> {
    let licenses = load_project_custom_licenses(&db.web_db, project.id).await?;
    Ok(ok_json(
        licenses.into_iter().map(license_response).collect(),
    ))
}

#[utoipa::path(
    post,
    path = "/projects/{project}/custom-licenses",
    operation_id = "createProjectCustomLicense",
    tag = "projects",
    summary = "Add custom license",
    description = "Add a license that isn't on the SPDX list. `license_ref` can't change after creation. The response is `409` if the project already has this id. The caller must have `editProducts` permission.",
    params(ProjectPath),
    request_body = CustomLicenseCreateRequest,
    responses((status = OK, description = "The new license", body = ProjectLicense), WebError)
)]
pub async fn create_custom_license(
    ProjectScope { project, db, .. }: ProjectScope<Requires<can::EditProducts>>,
    audit: Audit,
    JsonBody(body): JsonBody<CustomLicenseCreateRequest>,
) -> WebResult<Json<BaseResponse<ProjectLicense>>> {
    let license = MCustomLicense {
        id: CustomLicenseId::now_v7(),
        project: project.id,
        license_ref: check_license_ref(&body.license_ref)?,
        name: check_name("The name", &body.name)?,
        text: check_license_text(body.text)?,
        managed: false,
    };
    let tx = lock_project_for_sbom_change(&db.web_db, project.id).await?;
    let existing = load_project_custom_licenses(&tx, project.id).await?;
    let is_same_ref =
        |other: &MCustomLicense| other.license_ref.eq_ignore_ascii_case(&license.license_ref);
    if let Some(other) = existing.iter().find(|other| is_same_ref(other)) {
        return Err(SbomRefusal::LicenseExists(other.license_ref.clone()).into());
    }
    if existing.len() >= MAX_SBOM_ENTRIES_PER_KIND {
        return Err(SbomRefusal::TooManyEntries.into());
    }
    let license = gradient_db::rows::insert::<ECustomLicense, _>(&tx, license).await?;
    tx.commit().await?;
    audit
        .write(
            Action::ProjectCustomLicenseCreate,
            EventOwner::project(project.id),
            license_audit_metadata(&license),
        )
        .await;
    Ok(ok_json(license_response(license)))
}

#[utoipa::path(
    patch,
    path = "/projects/{project}/custom-licenses/{id}",
    operation_id = "updateProjectCustomLicense",
    tag = "projects",
    summary = "Change custom license",
    description = "Changes the name or the text of a license. Published SBOMs keep the old text. The response is `403` for a license from the server configuration. The caller needs the `editProducts` permission.",
    params(CustomLicensePath),
    request_body = ChangeCustomLicenseRequest,
    responses((status = OK, description = "The changed license", body = ProjectLicense), WebError)
)]
pub async fn change_custom_license(
    ProjectScope {
        project,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::EditProducts>>,
    audit: Audit,
    JsonBody(body): JsonBody<ChangeCustomLicenseRequest>,
) -> WebResult<Json<BaseResponse<ProjectLicense>>> {
    let id: CustomLicenseId = params.param("id")?;
    let tx = lock_project_for_sbom_change(&db.web_db, project.id).await?;
    let before = load_license(&tx, project.id, id).await?;
    refuse_managed_change(before.managed, Change::Modify, Resource::CustomLicense)?;
    let mut license = before.clone();
    if let Some(name) = body.name {
        license.name = check_name("The name", &name)?;
    }
    if let Some(text) = body.text {
        license.text = check_license_text(text)?;
    }
    if license != before {
        license = gradient_db::rows::upsert_row::<ECustomLicense, _>(&tx, license).await?;
        tx.commit().await?;
        let mut metadata = license_audit_metadata(&license);
        metadata["text_changed"] = (license.text != before.text).into();
        audit
            .write(
                Action::ProjectCustomLicenseUpdate,
                EventOwner::project(project.id),
                metadata,
            )
            .await;
    }
    Ok(ok_json(license_response(license)))
}

#[utoipa::path(
    delete,
    path = "/projects/{project}/custom-licenses/{id}",
    operation_id = "deleteProjectCustomLicense",
    tag = "projects",
    summary = "Delete custom license",
    description = "Deletes a license. The response is `409` with the names of the packages if answers use the license. The response is `403` for a license from the server configuration. The caller needs the `editProducts` permission.",
    params(CustomLicensePath),
    responses((status = OK, description = "License deleted", body = DeletedResponse), WebError)
)]
pub async fn delete_custom_license(
    ProjectScope {
        project,
        db,
        params,
        ..
    }: ProjectScope<Requires<can::EditProducts>>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<DeletedResponse>>> {
    let id: CustomLicenseId = params.param("id")?;
    let tx = lock_project_for_sbom_change(&db.web_db, project.id).await?;
    let license = load_license(&tx, project.id, id).await?;
    refuse_managed_change(license.managed, Change::Delete, Resource::CustomLicense)?;
    let packages = packages_using_custom_license(&tx, project.id, &license.license_ref).await?;
    if !packages.is_empty() {
        let mut names = packages[..packages.len().min(MAX_NAMED_PACKAGES)].join(", ");
        if packages.len() > MAX_NAMED_PACKAGES {
            names.push_str(", ...");
        }
        return Err(SbomRefusal::LicenseInUse(names).into());
    }
    let metadata = license_audit_metadata(&license);
    gradient_db::rows::delete::<ECustomLicense, _>(&tx, license).await?;
    tx.commit().await?;
    audit
        .write(
            Action::ProjectCustomLicenseDelete,
            EventOwner::project(project.id),
            metadata,
        )
        .await;
    Ok(ok_json(DeletedResponse { deleted: true }))
}
