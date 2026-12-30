/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::events::audit::Audited;
use gradient_types::events::{Event, EventBus};
use gradient_types::*;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder,
    Select,
};

use crate::deliveries::events::record_pending;

pub fn of_user(user: UserId) -> Select<EAuditLog> {
    EAuditLog::find()
        .filter(CAuditLog::UserId.eq(user))
        .order_by_desc(CAuditLog::CreatedAt)
}

pub struct AuditLogWithEvents {
    pub row: MAuditLog,
    pub events: Vec<Audited>,
}

impl AuditLogWithEvents {
    pub async fn save<C: ConnectionTrait>(&self, db: &C) -> Result<(), DbErr> {
        EAuditLog::insert(self.row.clone().into_active_model())
            .exec(db)
            .await?;
        let events: Vec<Event> = self.events.iter().cloned().map(Event::from).collect();
        record_pending(db, &events).await
    }

    pub fn log_and_emit(self, bus: &EventBus) {
        let row = self.row;
        tracing::info!(
            target: "audit",
            event = row.event,
            user_id = row.user_id.map(|id| id.to_string()),
            ip = row.ip,
            user_agent = row.user_agent,
            metadata = row.metadata.map(|metadata| metadata.to_string()),
            "security event",
        );
        for event in self.events {
            bus.publish(event);
        }
    }
}
