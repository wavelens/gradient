/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter,
};

const SUBSCRIPTION_REQUEST_MAIL_COOLDOWN: chrono::Duration = chrono::Duration::hours(24);

crate::sql! {
    RECORD_SUBSCRIPTION_REQUEST_MAIL =
        "INSERT INTO cache_subscription_request_mail_time AS mail (requested_by, cache, sent_at) \
         VALUES ($1::uuid, $2::uuid, $3::timestamp) \
         ON CONFLICT (requested_by, cache) DO UPDATE SET sent_at = excluded.sent_at \
         WHERE mail.sent_at < $4::timestamp",
        params = [NewUuid, NewUuid, Now, Now];
}

pub async fn count_undecided_for_user<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<u64, DbErr> {
    ECacheSubscriptionRequest::find()
        .filter(CCacheSubscriptionRequest::RequestedBy.eq(user))
        .count(db)
        .await
}

pub async fn try_record_mail_send<C: ConnectionTrait>(
    db: &C,
    user: UserId,
    cache: CacheId,
) -> Result<bool, DbErr> {
    let now = gradient_types::now();
    let written = db
        .execute_raw(RECORD_SUBSCRIPTION_REQUEST_MAIL.bind([
            user.into_inner().into(),
            cache.into_inner().into(),
            now.into(),
            (now - SUBSCRIPTION_REQUEST_MAIL_COOLDOWN).into(),
        ]))
        .await?;
    Ok(written.rows_affected() > 0)
}

pub async fn of_project<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<MCacheSubscriptionRequest>, DbErr> {
    ECacheSubscriptionRequest::find()
        .filter(CCacheSubscriptionRequest::Project.eq(project))
        .all(db)
        .await
}

pub async fn by_project_and_cache<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    cache: CacheId,
) -> Result<Option<MCacheSubscriptionRequest>, DbErr> {
    ECacheSubscriptionRequest::find()
        .filter(
            Condition::all()
                .add(CCacheSubscriptionRequest::Project.eq(project))
                .add(CCacheSubscriptionRequest::Cache.eq(cache)),
        )
        .one(db)
        .await
}

pub async fn of_caches<C: ConnectionTrait>(
    db: &C,
    caches: Vec<CacheId>,
) -> Result<Vec<MCacheSubscriptionRequest>, DbErr> {
    ECacheSubscriptionRequest::find()
        .filter(CCacheSubscriptionRequest::Cache.is_in(caches))
        .all(db)
        .await
}

pub async fn all<C: ConnectionTrait>(db: &C) -> Result<Vec<MCacheSubscriptionRequest>, DbErr> {
    ECacheSubscriptionRequest::find().all(db).await
}

pub async fn of_cache<C: ConnectionTrait>(
    db: &C,
    cache: CacheId,
) -> Result<Vec<MCacheSubscriptionRequest>, DbErr> {
    ECacheSubscriptionRequest::find()
        .filter(CCacheSubscriptionRequest::Cache.eq(cache))
        .all(db)
        .await
}
