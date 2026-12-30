/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use gradient_api_types::{CustomerPage, PublishedSbomRelease};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::lookup::by_id;
use gradient_db::sbom::publish::{
    CustomerReleaseSbomRow, find_published_sbom, list_visible_latest_release_sboms,
};
use gradient_types::*;
use sea_orm::{ColumnTrait, Condition};
use serde::Deserialize;

use crate::api_spec::Binary;
use crate::client_ip::OptionalPeer;
use crate::endpoints::caches::cache_client_ip;
use crate::endpoints::products::ReleaseListQuery;
use crate::endpoints::releases::published::{PublishedSbomFile, build_download_response};
use crate::error::{WebError, WebResult};
use crate::extractors::{Path, Query};
use crate::helpers::{OptionExt, ok_json};
use crate::resource::Resource;

const RELEASES_PER_PAGE: u8 = 10;

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PublicDownloadQuery {
    /// Number of the published SBOM. The default is the newest one.
    pub document_version: Option<i32>,
}

async fn load_published_product(db: &WebDb, product: ProductId) -> WebResult<MProduct> {
    by_id::<EProduct, _>(db, product)
        .await?
        .filter(|product| product.public_page)
        .or_not_found(Resource::PublishedSbom)
}

fn build_release(row: CustomerReleaseSbomRow) -> PublishedSbomRelease {
    PublishedSbomRelease {
        id: row.id,
        version: row.version,
        document_version: row.document_version.unsigned_abs(),
        published_at: row.published_at,
        complete: row.complete,
        open_questions: row.open_questions.unsigned_abs(),
        unknown_dependency_package_count: row.unknown_dependency_package_count.unsigned_abs(),
        reason: row.reason,
        cyclonedx_signature: row.cyclonedx_signature,
        spdx_signature: row.spdx_signature,
        public_key: row.public_key,
    }
}

#[utoipa::path(
    get,
    path = "/published-sboms/{product}",
    operation_id = "getCustomerPage",
    tag = "releases",
    summary = "Get customer page of a product",
    description = "This endpoint can display the product and the 10 most recent releases that have a published SBOM. Hidden releases don't appear. Set the id of the last release in the previous response to `before` to fetch older releases. Anyone can access this endpoint without sign-in and private projects can use this endpoint too. The response is `404` for unknown products and products with the customer page off.",
    params(("product" = ProductId, Path), ReleaseListQuery),
    responses((status = OK, description = "Product with its published releases", body = CustomerPage), WebError)
)]
pub async fn get_public_sbom_page(
    state: State<Arc<ServerState>>,
    Path(product): Path<ProductId>,
    Query(query): Query<ReleaseListQuery>,
) -> WebResult<Json<BaseResponse<CustomerPage>>> {
    let db = &state.web_db;
    let product = load_published_product(db, product).await?;
    let task = by_id::<ETask, _>(db, product.task).await?;
    let task = task.or_not_found(Resource::PublishedSbom)?;
    let manufacturer = by_id::<EManufacturer, _>(db, task.project)
        .await?
        .unwrap_or_default();
    let limit = u32::from(RELEASES_PER_PAGE) + 1;
    let mut rows = list_visible_latest_release_sboms(db, product.id, query.before, limit).await?;
    let more_releases = rows.len() > usize::from(RELEASES_PER_PAGE);
    rows.truncate(RELEASES_PER_PAGE.into());
    let security_contact = manufacturer.security_contact_or_contact();
    let report_encryption_key = manufacturer.report_encryption_key;
    Ok(ok_json(CustomerPage {
        product: product.name,
        report_encryption_key: report_encryption_key.filter(|_| security_contact.is_some()),
        security_contact,
        company: manufacturer.name,
        releases: rows.into_iter().map(build_release).collect(),
        more_releases,
    }))
}

#[utoipa::path(
    get,
    path = "/published-sboms/{product}/{version}/{format}",
    operation_id = "downloadCustomerSbom",
    tag = "releases",
    summary = "Download SBOM as a customer",
    description = "Download the latest published file for a version or the file numbered `document_version`. `format` is `cyclonedx` or `spdx`. Append `.sig` to get the file signature. The endpoint requires no sign-in. The response is `404` when the customer page is off, the release is hidden, or the file does not exist.",
    params(
        ("product" = ProductId, Path),
        ("version" = String, Path),
        ("format" = PublishedSbomFile, Path),
        PublicDownloadQuery
    ),
    responses(
        (status = OK, description = "CycloneDX file, SPDX file or signature", content((Binary = "application/vnd.cyclonedx+json"), (Binary = "application/ld+json"), (String = "text/plain"))),
        WebError
    )
)]
pub async fn download_published_sbom(
    state: State<Arc<ServerState>>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    Path((product, version, file)): Path<(ProductId, String, PublishedSbomFile)>,
    Query(query): Query<PublicDownloadQuery>,
) -> WebResult<Response> {
    let db = &state.web_db;
    let product = load_published_product(db, product).await?;
    let release = Condition::all()
        .add(CProductRelease::Product.eq(product.id))
        .add(CProductRelease::Version.eq(&version))
        .add(CProductRelease::UnlistedReason.is_null());
    let sbom = find_published_sbom(db, release, query.document_version)
        .await?
        .or_not_found(Resource::PublishedSbom)?;
    let client_ip = cache_client_ip(&state.config, &headers, peer);
    let response = build_download_response(
        db,
        (&state.memory.file_downloads, client_ip),
        (&product.name, &version),
        sbom,
        file,
    );
    let cache_control = [(header::CACHE_CONTROL, "no-cache")];
    Ok((cache_control, response.await?).into_response())
}
