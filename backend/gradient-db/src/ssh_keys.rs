/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};

pub async fn of_user<C: ConnectionTrait>(db: &C, user: UserId) -> Result<Vec<MSshKey>, DbErr> {
    ESshKey::find()
        .filter(CSshKey::OwnedBy.eq(user))
        .order_by_desc(CSshKey::CreatedAt)
        .all(db)
        .await
}

pub async fn of_project<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<MSshKey>, DbErr> {
    ESshKey::find()
        .filter(CSshKey::OwnedByProject.eq(project))
        .order_by_desc(CSshKey::CreatedAt)
        .all(db)
        .await
}
