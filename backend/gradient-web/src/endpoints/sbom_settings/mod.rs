/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub(crate) mod custom_licenses;
pub(crate) mod file_patterns;
pub(crate) mod lock_file_readers;
pub(crate) mod refusal;

use axum::Json;
use gradient_api_types::{ManufacturerRequest, ManufacturerResponse};
use gradient_ci::product_releases::{
    publish_state, reread_project_release_store_paths_without_sbom,
};
use gradient_db::DbContext;
use gradient_db::deliveries::release_sbom::enqueue_sign_release_sboms;
use gradient_db::products::lock_project_rows;
use gradient_db::sbom::pgp_key_check::check_public_key;
use gradient_db::sbom::settings_checks::{check_contact, check_name};
use gradient_db::sbom::settings_reads::find_writable_cache;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DatabaseTransaction, TransactionTrait};
use sha2::{Digest, Sha256};

use self::refusal::{SbomRefusal, refuse_managed_change};
use crate::access::require_permission;
use crate::api_spec::ProjectPath;
use crate::audit::Audit;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::ok_json;
use crate::permissions::Permission;
use crate::refusal::Change;
use crate::resource::Resource;
use crate::scope::{Member, ProjectScope, Readable};

async fn lock_project_for_sbom_change(
    db: &gradient_db::WebDb,
    project: ProjectId,
) -> WebResult<DatabaseTransaction> {
    let tx = db.begin().await?;
    lock_project_rows(&tx, &[project]).await?;
    Ok(tx)
}

pub(crate) async fn restart_release_reads(
    db: &DbContext,
    tx: DatabaseTransaction,
    project: ProjectId,
    user: UserId,
) -> WebResult<()> {
    let changed = reread_project_release_store_paths_without_sbom(
        &tx,
        project,
        Some(UserOrApiKey::User(user)),
        &[],
    )
    .await?;
    tx.commit().await?;
    for (product, release) in changed {
        publish_state(db, &product, &[release]);
    }
    Ok(())
}

pub(crate) async fn manufacturer_response<C: ConnectionTrait>(
    db: &C,
    manufacturer: Option<MManufacturer>,
) -> WebResult<ManufacturerResponse> {
    let manufacturer = manufacturer.unwrap_or_default();
    let signing_cache = match manufacturer.signing_cache {
        Some(cache) => gradient_db::lookup::by_id::<ECache, _>(db, cache).await?,
        None => None,
    };
    Ok(ManufacturerResponse {
        name: manufacturer.name,
        contact: manufacturer.contact,
        security_contact: manufacturer.security_contact,
        report_encryption_key: manufacturer.report_encryption_key,
        signing_cache: signing_cache.map(|cache| cache.name),
        managed: manufacturer.managed,
    })
}

pub(crate) fn manufacturer_audit_metadata(
    before: &ManufacturerResponse,
    after: &ManufacturerResponse,
) -> serde_json::Value {
    let [before, after] = [before, after].map(|manufacturer| {
        let key = manufacturer.report_encryption_key.as_ref();
        serde_json::json!({
            "name": manufacturer.name,
            "contact": manufacturer.contact,
            "security_contact": manufacturer.security_contact,
            "report_encryption_key_sha256": key.map(|key| hex::encode(Sha256::digest(key))),
            "signing_cache": manufacturer.signing_cache,
            "managed": manufacturer.managed,
        })
    });
    serde_json::json!({ "manufacturer": after, "before": before })
}

#[utoipa::path(
    get,
    path = "/projects/{project}/manufacturer",
    operation_id = "getProjectManufacturer",
    tag = "projects",
    summary = "Get manufacturer",
    description = "Shows the manufacturer in the SBOMs of this project, its contact details and the cache whose key signs published SBOMs. All values stay null until users set them. Anyone with read access to the project can call this endpoint.",
    params(ProjectPath),
    responses((status = OK, description = "Manufacturer of the products", body = ManufacturerResponse), WebError)
)]
pub async fn get_project_manufacturer(
    ProjectScope { project, db, .. }: ProjectScope<Readable>,
) -> WebResult<Json<BaseResponse<ManufacturerResponse>>> {
    let row = gradient_db::lookup::by_id::<EManufacturer, _>(&db.web_db, project.id).await?;
    Ok(ok_json(manufacturer_response(&db.web_db, row).await?))
}

#[utoipa::path(
    put,
    path = "/projects/{project}/manufacturer",
    operation_id = "putProjectManufacturer",
    tag = "projects",
    summary = "Set manufacturer",
    description = "Changes only the fields in the request. Set a field to null to clear it. Contact fields need an email address or website address. The fields `name`, `contact`, `security_contact` and `report_encryption_key` need the `editProducts` permission, `signing_cache` needs `manageProjectSettings`. A new signing cache can sign published SBOMs that lack signatures. The rest keep their existing signatures. The response is `403` if the server configuration manages the manufacturer.",
    params(ProjectPath),
    request_body = ManufacturerRequest,
    responses((status = OK, description = "The changed manufacturer", body = ManufacturerResponse), WebError)
)]
pub async fn update_project_manufacturer(
    ProjectScope {
        project,
        user,
        api_key,
        db,
        ..
    }: ProjectScope<Member>,
    audit: Audit,
    JsonBody(body): JsonBody<ManufacturerRequest>,
) -> WebResult<Json<BaseResponse<ManufacturerResponse>>> {
    if body.signing_cache.is_some() {
        let permission = Permission::ManageProjectSettings;
        require_permission(&db.web_db, &user, api_key.as_ref(), project.id, permission).await?;
    }
    if body.name.is_some()
        || body.contact.is_some()
        || body.security_contact.is_some()
        || body.report_encryption_key.is_some()
        || body.signing_cache.is_none()
    {
        let permission = Permission::EditProducts;
        require_permission(&db.web_db, &user, api_key.as_ref(), project.id, permission).await?;
    }

    let is_signing_cache_chosen = matches!(body.signing_cache, Some(Some(_)));
    let tx = lock_project_for_sbom_change(&db.web_db, project.id).await?;
    let before = gradient_db::lookup::by_id::<EManufacturer, _>(&tx, project.id).await?;
    let mut row = before.clone().unwrap_or(MManufacturer {
        project: project.id,
        ..Default::default()
    });
    refuse_managed_change(row.managed, Change::Modify, Resource::Manufacturer)?;
    if let Some(name) = body.name {
        row.name = name.map(|name| check_name("The name", &name)).transpose()?;
    }
    if let Some(contact) = body.contact {
        let check = |contact: String| check_contact("The contact", &contact);
        row.contact = contact.map(check).transpose()?;
    }
    if let Some(contact) = body.security_contact {
        let check = |contact: String| check_contact("The security contact", &contact);
        row.security_contact = contact.map(check).transpose()?;
    }
    if let Some(key) = body.report_encryption_key {
        row.report_encryption_key = key.as_deref().map(check_public_key).transpose()?;
    }
    if let Some(cache) = body.signing_cache {
        row.signing_cache = match cache {
            Some(name) => {
                let name = check_name("The signing cache", &name)?;
                let cache = find_writable_cache(&tx, project.id, &name).await?;
                Some(cache.ok_or(SbomRefusal::SigningCacheNotWritable(name))?.id)
            }
            None => None,
        };
    }
    let row = gradient_db::rows::upsert_row::<EManufacturer, _>(&tx, row).await?;
    let is_changed = before.as_ref() != Some(&row);
    let after = manufacturer_response(&tx, Some(row)).await?;
    let before = manufacturer_response(&tx, before).await?;
    if is_signing_cache_chosen {
        enqueue_sign_release_sboms(&tx, project.id).await?;
    }
    tx.commit().await?;

    if is_changed {
        audit
            .write(
                Action::ProjectManufacturerUpdate,
                EventOwner::project(project.id),
                manufacturer_audit_metadata(&before, &after),
            )
            .await;
    }
    Ok(ok_json(after))
}
