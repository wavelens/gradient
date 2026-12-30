/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_types::{TaskId, TaskTriggerId};
use sea_orm::{ConnectionTrait, DbErr};
use serde::{Deserialize, Serialize};
use std::time::Duration;

use super::pending::{
    PendingDeliveryKind, enqueue_after, enqueue_many, enqueue_or_increment_revision,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerFire {
    pub trigger: TaskTriggerId,
    pub last_fired_at: Option<NaiveDateTime>,
    #[serde(default)]
    pub requires_force_evaluation: bool,
}

impl TriggerFire {
    pub fn key(&self) -> String {
        let last_fired = self
            .last_fired_at
            .map_or_else(|| "never".to_owned(), |at| at.to_string());
        let forced = if self.requires_force_evaluation {
            ":forced"
        } else {
            ""
        };
        format!("{}:{last_fired}{forced}", self.trigger)
    }
}

pub async fn enqueue_trigger_fires<C: ConnectionTrait>(
    db: &C,
    fires: &[TriggerFire],
) -> Result<(), DbErr> {
    let rows = fires
        .iter()
        .map(|fire| {
            let payload = serde_json::to_value(fire)
                .map_err(|e| DbErr::Custom(format!("encode a trigger fire: {e}")))?;
            Ok((fire.key(), payload))
        })
        .collect::<Result<Vec<_>, DbErr>>()?;

    enqueue_many(db, PendingDeliveryKind::TriggerFire, rows).await
}

pub async fn enqueue_or_increment_trigger_fire_for_post_request<C: ConnectionTrait>(
    db: &C,
    fire: &TriggerFire,
) -> Result<(), DbErr> {
    let payload = serde_json::to_value(fire)
        .map_err(|e| DbErr::Custom(format!("encode a trigger fire: {e}")))?;
    enqueue_or_increment_revision(db, PendingDeliveryKind::TriggerFire, fire.key(), payload).await
}

pub async fn enqueue_default_trigger_fire_for_settings_change<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<(), DbErr> {
    let Some(trigger) = crate::triggers::default_of_task(db, task).await? else {
        return Ok(());
    };
    enqueue_or_increment_trigger_fire_for_post_request(
        db,
        &TriggerFire {
            trigger: trigger.id,
            last_fired_at: trigger.last_fired_at,
            requires_force_evaluation: true,
        },
    )
    .await
}

pub async fn enqueue_delayed_trigger_fire<C: ConnectionTrait>(
    db: &C,
    fire: &TriggerFire,
    delay: Duration,
) -> Result<(), DbErr> {
    let payload = serde_json::to_value(fire)
        .map_err(|e| DbErr::Custom(format!("encode a trigger fire: {e}")))?;
    enqueue_after(
        db,
        PendingDeliveryKind::TriggerFire,
        fire.key(),
        payload,
        delay,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deliveries::pending::Outcome;
    use crate::deliveries::pending::tests::claim_and_mark_due_row;
    use gradient_entity::pending_delivery;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::mock::{all_statements, exec_ok, mock_db};

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    #[test]
    fn the_key_names_the_trigger_and_the_firing_it_answers() {
        let trigger = TaskTriggerId::now_v7();

        let first = TriggerFire {
            trigger,
            last_fired_at: None,
            requires_force_evaluation: false,
        };
        let later = TriggerFire {
            trigger,
            last_fired_at: Some(at("2026-05-06 10:00:00")),
            requires_force_evaluation: false,
        };

        assert_eq!(first.key(), format!("{trigger}:never"));
        assert_eq!(later.key(), format!("{trigger}:2026-05-06 10:00:00"));
        assert_eq!(
            TriggerFire {
                requires_force_evaluation: true,
                ..first
            }
            .key(),
            format!("{trigger}:never:forced")
        );
    }

    #[test]
    fn the_payload_decodes_to_what_was_encoded() {
        let fire = TriggerFire {
            trigger: TaskTriggerId::now_v7(),
            last_fired_at: Some(at("2026-05-06 10:00:00")),
            requires_force_evaluation: false,
        };

        let payload = serde_json::to_value(fire).unwrap();

        assert_eq!(
            serde_json::from_value::<TriggerFire>(payload).unwrap(),
            fire
        );
    }

    #[tokio::test]
    async fn a_failed_trigger_fire_keeps_its_delay_after_another_post_request() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let fire = TriggerFire {
            trigger: TaskTriggerId::now_v7(),
            last_fired_at: None,
            requires_force_evaluation: false,
        };
        enqueue_or_increment_trigger_fire_for_post_request(&conn, &fire)
            .await
            .expect("the first request is queued");
        claim_and_mark_due_row(&conn, Outcome::Retry("502".into())).await;
        let failed = db.rows::<pending_delivery::Entity>().await;

        enqueue_or_increment_trigger_fire_for_post_request(&conn, &fire)
            .await
            .expect("the second request is queued");

        let rows = db.rows::<pending_delivery::Entity>().await;
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].revision, rows[0].attempts), (1, 0));
        assert_eq!(rows[0].next_attempt_at, failed[0].next_attempt_at);
        db.finish().await;
    }

    #[tokio::test]
    async fn a_batch_of_firings_is_one_statement_keyed_per_firing() {
        let fires = [
            TriggerFire {
                trigger: TaskTriggerId::now_v7(),
                last_fired_at: None,
                requires_force_evaluation: false,
            },
            TriggerFire {
                trigger: TaskTriggerId::now_v7(),
                last_fired_at: Some(at("2026-05-06 10:00:00")),
                requires_force_evaluation: false,
            },
        ];
        let db = mock_db().append_exec_results([exec_ok()]).into_connection();

        enqueue_trigger_fires(&db, &fires).await.unwrap();

        let log = all_statements(db.into_transaction_log());
        assert_eq!(log.len(), 1);
        let mut keys: Vec<String> = fires.iter().map(TriggerFire::key).collect();
        keys.sort();
        let expected: sea_orm::Value = keys.into();
        assert_eq!(log[0].values.clone().unwrap().0[2], expected);
    }
}
