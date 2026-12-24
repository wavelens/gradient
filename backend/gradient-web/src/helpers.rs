/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::{WebError, WebResult};
use crate::resource::Resource;
use axum::Json;
pub use gradient_api_types::CreatedEntityResponse;
use gradient_db::lookup::by_ids;
use gradient_types::ids::RoleId;
use gradient_types::{BaseResponse, ERole, MUser, Paginated, PaginationParams, RuntimeConfig};
use sea_orm::{ConnectionTrait, PaginatorTrait, SelectorTrait};
use std::collections::HashMap;

#[inline]
pub fn ok_json<T>(message: T) -> Json<BaseResponse<T>> {
    Json(BaseResponse {
        error: false,
        message,
    })
}

pub fn listings_restricted_for_user(config: &RuntimeConfig, user: &MUser) -> bool {
    config.trust.restrict_listings && !user.superuser
}

pub trait OptionExt<T> {
    fn or_not_found(self, resource: Resource) -> WebResult<T>;
}

impl<T> OptionExt<T> for Option<T> {
    fn or_not_found(self, resource: Resource) -> WebResult<T> {
        self.ok_or_else(|| WebError::not_found(resource))
    }
}

pub async fn paginate<'db, C, P>(
    query: P,
    db: &'db C,
    params: &PaginationParams,
) -> WebResult<Paginated<<P::Selector as SelectorTrait>::Item>>
where
    C: ConnectionTrait,
    P: PaginatorTrait<'db, C>,
{
    let page = params.page();
    let per_page = params.per_page();
    let paginator = query.paginate(db, per_page);
    let total = paginator.num_items().await?;
    let items = paginator.fetch_page(page - 1).await?;

    Ok(Paginated {
        items,
        total,
        page,
        per_page,
    })
}

pub async fn role_names<C: ConnectionTrait>(
    db: &C,
    role_ids: Vec<RoleId>,
) -> WebResult<HashMap<RoleId, String>> {
    Ok(by_ids::<ERole, _>(db, &role_ids)
        .await?
        .into_iter()
        .map(|(id, role)| (id, role.name))
        .collect())
}
