/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub use gradient_api_types::{
    ActionDeliveryItem, CreateWebhookResponse, DeliveryDetail, DeliveryListItem, RotatedSecret,
    WebhookDeliveryItem, WebhookResponse,
};

use gradient_db::deliveries::pending::can_send_again_row_ids;
use gradient_types::ids::PendingDeliveryId;
use sea_orm::{ConnectionTrait, DbErr};

pub(crate) async fn set_can_resend<Id: Copy + Into<uuid::Uuid>>(
    db: &impl ConnectionTrait,
    deliveries: &mut [DeliveryListItem<Id>],
    receiver_is_active: bool,
) -> Result<(), DbErr> {
    if !receiver_is_active {
        return Ok(());
    }
    let failed: Vec<PendingDeliveryId> = deliveries
        .iter()
        .filter(|delivery| !delivery.success)
        .map(|delivery| PendingDeliveryId::new(delivery.id.into()))
        .collect();
    let resendable = can_send_again_row_ids(db, &failed).await?;
    for delivery in deliveries {
        delivery.can_resend = resendable.contains(&PendingDeliveryId::new(delivery.id.into()));
    }
    Ok(())
}
