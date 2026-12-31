/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::time::Duration;

pub use gradient_entity::pending_delivery::{DeliveryLocation, PendingDeliveryKind};
use gradient_types::ids::{PendingDeliveryId, ServerInstanceId};
use sea_orm::{ConnectionTrait, DbErr, Value};

pub const GIVE_UP_AFTER_SECONDS: i64 = 24 * 60 * 60;
pub const CLAIM_LEASE_SECS: i64 = 600;
const MAX_RETRY_WAIT_SECONDS: u64 = 900;
/// The most deliveries of one project, cache or team that call outside services at the same time.
pub const MAX_CONCURRENT_OUTSIDE_CALLS: i64 = 4;

crate::sql! {
    PENDING_DELIVERY_ENQUEUE = "INSERT INTO pending_delivery (id, kind, key, payload, created_at, next_attempt_at) \
         VALUES ($1, $2::smallint, $3, $4::jsonb, (now() AT TIME ZONE 'UTC'), (now() AT TIME ZONE 'UTC')) \
         ON CONFLICT (kind, key) WHERE delivered_at IS NULL AND failed_at IS NULL DO NOTHING",
        params = [NewUuid, Int(3), Text("pending-delivery-gate-probe"), Text("{}")];

    PENDING_DELIVERY_ENQUEUE_AFTER = "INSERT INTO pending_delivery (id, kind, key, payload, created_at, next_attempt_at) \
         VALUES ($1, $2::smallint, $3, $4::jsonb, (now() AT TIME ZONE 'UTC'), (now() AT TIME ZONE 'UTC') + make_interval(secs => $5::int)) \
         ON CONFLICT (kind, key) WHERE delivered_at IS NULL AND failed_at IS NULL DO NOTHING",
        params = [NewUuid, Int(7), Text("pending-delivery-gate-probe"), Text("{}"), Int(900)];

    PENDING_DELIVERY_UPSERT_UNSETTLED = "INSERT INTO pending_delivery (id, kind, key, payload, created_at, next_attempt_at) \
         VALUES ($1, $2::smallint, $3, $4::jsonb, (now() AT TIME ZONE 'UTC'), (now() AT TIME ZONE 'UTC')) \
         ON CONFLICT (kind, key) WHERE delivered_at IS NULL AND failed_at IS NULL \
         DO UPDATE SET revision = pending_delivery.revision + 1, payload = EXCLUDED.payload, attempts = 0, first_failed_at = NULL",
        params = [NewUuid, Int(8), Text("pending-delivery-gate-probe"), Text("{}")];

    PENDING_DELIVERY_ENQUEUE_MANY = "INSERT INTO pending_delivery (id, kind, key, payload, created_at, next_attempt_at, event_owner_id) \
         SELECT r.id, $2::smallint, r.key, r.payload::jsonb, (now() AT TIME ZONE 'UTC'), (now() AT TIME ZONE 'UTC'), NULLIF(r.event_owner_id, '00000000-0000-0000-0000-000000000000') \
         FROM unnest($1::uuid[], $3::text[], $4::text[], $5::uuid[]) AS r(id, key, payload, event_owner_id) \
         ON CONFLICT (kind, key) WHERE delivered_at IS NULL AND failed_at IS NULL DO NOTHING",
        params = [NewUuids(64), Int(3), Texts("pending-delivery-gate-probe", 64), Texts("{}", 64), NewUuids(64)];

    CLAIM_DUE_INTERNAL_DELIVERIES = "UPDATE pending_delivery o SET next_attempt_at = (now() AT TIME ZONE 'UTC') + make_interval(secs => $2::int), claimed_by = $3 \
         WHERE o.id IN ( \
             SELECT id FROM pending_delivery \
             WHERE delivered_at IS NULL AND failed_at IS NULL \
               AND next_attempt_at <= (now() AT TIME ZONE 'UTC') \
               AND kind IN (2, 4, 6, 7, 8, 10, 14, 15, 16) \
             ORDER BY next_attempt_at, id LIMIT $1 FOR UPDATE SKIP LOCKED) \
         RETURNING o.id, o.kind, o.key, o.payload, o.attempts, o.revision",
        params = [Int(8), Int(CLAIM_LEASE_SECS), NewUuid];

    CLAIM_DUE_EXTERNAL_DELIVERIES = "WITH running AS MATERIALIZED ( \
             SELECT event_owner_id, count(*) AS deliveries FROM pending_delivery \
             WHERE delivered_at IS NULL AND failed_at IS NULL AND kind IN (3, 5, 9, 11, 12, 13, 17, 18) \
               AND claimed_by IS NOT NULL AND next_attempt_at > (now() AT TIME ZONE 'UTC') \
             GROUP BY event_owner_id), \
         due AS MATERIALIZED ( \
             SELECT d.id, COALESCE(r.deliveries, 0) + row_number() OVER ( \
                 PARTITION BY COALESCE(d.event_owner_id, d.id) ORDER BY d.next_attempt_at, d.id) AS place \
             FROM pending_delivery d LEFT JOIN running r ON r.event_owner_id = d.event_owner_id \
             WHERE d.delivered_at IS NULL AND d.failed_at IS NULL AND d.kind IN (3, 5, 9, 11, 12, 13, 17, 18) \
               AND d.next_attempt_at <= (now() AT TIME ZONE 'UTC')), \
         picked AS MATERIALIZED ( \
             SELECT p.id FROM pending_delivery p JOIN due ON due.id = p.id \
             WHERE due.place <= $4 AND p.delivered_at IS NULL AND p.failed_at IS NULL \
               AND p.next_attempt_at <= (now() AT TIME ZONE 'UTC') \
             ORDER BY p.next_attempt_at, p.id LIMIT $1 FOR UPDATE OF p SKIP LOCKED) \
         UPDATE pending_delivery o SET next_attempt_at = (now() AT TIME ZONE 'UTC') + make_interval(secs => $2::int), claimed_by = $3 \
         FROM picked WHERE o.id = picked.id \
         RETURNING o.id, o.kind, o.key, o.payload, o.attempts, o.revision",
        params = [Int(8), Int(CLAIM_LEASE_SECS), NewUuid, Int(MAX_CONCURRENT_OUTSIDE_CALLS)];

    PENDING_DELIVERY_UPSERT_MANY_UNSETTLED = "INSERT INTO pending_delivery (id, kind, key, payload, created_at, next_attempt_at, event_owner_id) \
         SELECT r.id, $2::smallint, r.key, r.payload::jsonb, (now() AT TIME ZONE 'UTC'), (now() AT TIME ZONE 'UTC'), NULLIF(r.event_owner_id, '00000000-0000-0000-0000-000000000000') \
         FROM unnest($1::uuid[], $3::text[], $4::text[], $5::uuid[]) AS r(id, key, payload, event_owner_id) \
         ON CONFLICT (kind, key) WHERE delivered_at IS NULL AND failed_at IS NULL \
         DO UPDATE SET revision = pending_delivery.revision + 1, payload = EXCLUDED.payload, attempts = 0, first_failed_at = NULL",
        params = [NewUuids(1), Int(8), Texts("pending-delivery-gate-probe", 1), Texts("{}", 1), NewUuids(1)];

    /// Attempt count, dead-letter check and next attempt happen in one statement. Any separate write after the read of `attempts` can drop concurrent retries on the same row.
    RECORD_CLAIMED_PENDING_DELIVERY_OUTCOMES = "WITH locked AS MATERIALIZED ( \
             SELECT id FROM pending_delivery WHERE id = ANY($1::uuid[]) \
             ORDER BY kind DESC, key COLLATE \"C\" FOR NO KEY UPDATE) \
         UPDATE pending_delivery p SET \
             claimed_by = NULL, \
             attempts = CASE WHEN r.outcome = 'delivered' THEN p.attempts ELSE p.attempts + 1 END, \
             last_error = CASE WHEN r.outcome = 'delivered' THEN p.last_error WHEN r.outcome = 'waiting' THEN NULL ELSE r.error END, \
             first_failed_at = CASE WHEN r.outcome = 'delivered' THEN p.first_failed_at \
                 ELSE COALESCE(p.first_failed_at, (now() AT TIME ZONE 'UTC')) END, \
             delivered_at = CASE WHEN r.outcome = 'delivered' AND p.revision = r.revision THEN (now() AT TIME ZONE 'UTC') END, \
             failed_at = CASE WHEN r.outcome <> 'delivered' \
                 AND (p.first_failed_at <= (now() AT TIME ZONE 'UTC') - make_interval(secs => $6::int) \
                      OR (r.outcome = 'failed' AND p.revision = r.revision)) \
                 THEN (now() AT TIME ZONE 'UTC') END, \
             next_attempt_at = CASE \
                 WHEN p.revision <> r.revision OR r.outcome = 'failed' THEN (now() AT TIME ZONE 'UTC') \
                 WHEN r.outcome IN ('retry', 'waiting') THEN (now() AT TIME ZONE 'UTC') + make_interval(secs => r.retry_after_secs) \
                 ELSE p.next_attempt_at END \
         FROM unnest($1::uuid[], $2::int[], $3::text[], $4::text[], $5::int[]) AS r(id, revision, outcome, error, retry_after_secs) \
         JOIN locked ON locked.id = r.id \
         WHERE p.id = r.id AND p.delivered_at IS NULL AND p.failed_at IS NULL",
        params = [NewUuids(64), Ints(0, 64), Texts("retry", 64), Texts("probe", 64), Ints(30, 64), Int(GIVE_UP_AFTER_SECONDS)];

    PENDING_DELIVERY_IS_LAST_TRY = "SELECT EXISTS (SELECT 1 FROM pending_delivery WHERE id = $1 \
             AND first_failed_at <= (now() AT TIME ZONE 'UTC') - make_interval(secs => $2::int)) AS is_last_try",
        params = [NewUuid, Int(GIVE_UP_AFTER_SECONDS - MAX_RETRY_WAIT_SECONDS as i64)];

    MARK_PENDING_DELIVERIES_DELIVERED = "UPDATE pending_delivery \
         SET delivered_at = (now() AT TIME ZONE 'UTC'), claimed_by = NULL \
         WHERE id = ANY($1::uuid[]) AND delivered_at IS NULL AND failed_at IS NULL \
         RETURNING id",
        params = [NewUuids(64)];

    SEND_PENDING_DELIVERY_AGAIN = "UPDATE pending_delivery p SET attempts = 0, first_failed_at = NULL, failed_at = NULL, \
             next_attempt_at = (now() AT TIME ZONE 'UTC') \
         WHERE p.id = $1 AND p.delivered_at IS NULL AND p.claimed_by IS NULL \
           AND NOT EXISTS (SELECT 1 FROM pending_delivery newer \
               WHERE newer.kind = p.kind AND newer.key = p.key AND newer.id <> p.id \
                 AND newer.delivered_at IS NULL AND newer.failed_at IS NULL)",
        params = [NewUuid];

    PENDING_DELIVERIES_THAT_CAN_BE_SENT_AGAIN = "SELECT p.id FROM pending_delivery p \
         WHERE p.id = ANY($1::uuid[]) AND p.delivered_at IS NULL AND p.claimed_by IS NULL \
           AND NOT EXISTS (SELECT 1 FROM pending_delivery newer \
               WHERE newer.kind = p.kind AND newer.key = p.key AND newer.id <> p.id \
                 AND newer.delivered_at IS NULL AND newer.failed_at IS NULL)",
        params = [NewUuids(64)];

    RELEASE_DEAD_INSTANCE_PENDING_DELIVERY_CLAIMS = "UPDATE pending_delivery \
         SET next_attempt_at = (now() AT TIME ZONE 'UTC'), claimed_by = NULL \
         WHERE claimed_by = $1 AND delivered_at IS NULL AND failed_at IS NULL",
        params = [NewUuid];

    PENDING_DELIVERY_PENDING_COUNTS ="SELECT count(*) FILTER (WHERE delivered_at IS NULL AND failed_at IS NULL) AS pending, \
         count(*) FILTER (WHERE failed_at IS NOT NULL) AS failed FROM pending_delivery",
        params = [],
        tier = Sweep;
}

pub fn backoff(attempts: i32) -> Duration {
    let shift = u32::try_from(attempts.clamp(0, 20)).unwrap_or(0);
    Duration::from_secs(
        30u64
            .saturating_mul(1u64 << shift)
            .min(MAX_RETRY_WAIT_SECONDS),
    )
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingDelivery {
    pub id: PendingDeliveryId,
    pub kind: PendingDeliveryKind,
    pub key: String,
    pub payload: serde_json::Value,
    pub attempts: i32,
    pub revision: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewPendingDelivery {
    pub key: String,
    pub payload: serde_json::Value,
    pub event_owner_id: Option<uuid::Uuid>,
}

impl From<(String, serde_json::Value)> for NewPendingDelivery {
    fn from((key, payload): (String, serde_json::Value)) -> Self {
        Self {
            key,
            payload,
            event_owner_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Delivered,
    Retry(String),
    RetryAfterDelay(String, Duration),
    PermanentFailure(String),
    Waiting(Duration),
    WaitingForLockReader,
}

pub async fn enqueue<C: ConnectionTrait>(
    db: &C,
    kind: PendingDeliveryKind,
    key: String,
    payload: serde_json::Value,
) -> Result<(), DbErr> {
    db.execute_raw(PENDING_DELIVERY_ENQUEUE.bind([
        Value::Uuid(Some(PendingDeliveryId::now_v7().into_inner())),
        Value::SmallInt(Some(i16::from(kind))),
        Value::String(Some(key)),
        Value::String(Some(payload.to_string())),
    ]))
    .await?;

    Ok(())
}

pub async fn enqueue_or_increment_revision<C: ConnectionTrait>(
    db: &C,
    kind: PendingDeliveryKind,
    key: String,
    payload: serde_json::Value,
) -> Result<(), DbErr> {
    db.execute_raw(PENDING_DELIVERY_UPSERT_UNSETTLED.bind([
        Value::Uuid(Some(PendingDeliveryId::now_v7().into_inner())),
        Value::SmallInt(Some(i16::from(kind))),
        Value::String(Some(key)),
        Value::String(Some(payload.to_string())),
    ]))
    .await?;

    Ok(())
}

pub async fn enqueue_after<C: ConnectionTrait>(
    db: &C,
    kind: PendingDeliveryKind,
    key: String,
    payload: serde_json::Value,
    delay: Duration,
) -> Result<(), DbErr> {
    db.execute_raw(PENDING_DELIVERY_ENQUEUE_AFTER.bind([
        Value::Uuid(Some(PendingDeliveryId::now_v7().into_inner())),
        Value::SmallInt(Some(i16::from(kind))),
        Value::String(Some(key)),
        Value::String(Some(payload.to_string())),
        Value::BigInt(Some(delay.as_secs() as i64)),
    ]))
    .await?;

    Ok(())
}

pub async fn enqueue_many<C: ConnectionTrait>(
    db: &C,
    kind: PendingDeliveryKind,
    rows: Vec<impl Into<NewPendingDelivery>>,
) -> Result<(), DbErr> {
    if rows.is_empty() {
        return Ok(());
    }

    let mut rows: Vec<NewPendingDelivery> = rows.into_iter().map(Into::into).collect();
    rows.sort_by(|a, b| a.key.cmp(&b.key));
    rows.dedup_by(|a, b| a.key == b.key);

    db.execute_raw(
        PENDING_DELIVERY_ENQUEUE_MANY.bind(build_pending_delivery_insert_bind_values(kind, rows)),
    )
    .await?;

    Ok(())
}

/// Repeated keys use the last payload. Keys go in sorted order, so overlapping concurrent batches lock rows in the same order.
pub async fn enqueue_or_increment_revision_many<C: ConnectionTrait>(
    db: &C,
    kind: PendingDeliveryKind,
    rows: Vec<impl Into<NewPendingDelivery>>,
) -> Result<(), DbErr> {
    if rows.is_empty() {
        return Ok(());
    }

    let mut rows: Vec<NewPendingDelivery> = rows.into_iter().map(Into::into).collect();
    rows.reverse();
    rows.sort_by(|a, b| a.key.cmp(&b.key));
    rows.dedup_by(|a, b| a.key == b.key);

    db.execute_raw(
        PENDING_DELIVERY_UPSERT_MANY_UNSETTLED
            .bind(build_pending_delivery_insert_bind_values(kind, rows)),
    )
    .await?;

    Ok(())
}

pub async fn should_stop_retrying<C: ConnectionTrait>(
    db: &C,
    delivery: PendingDeliveryId,
) -> Result<bool, DbErr> {
    let before_give_up = GIVE_UP_AFTER_SECONDS - MAX_RETRY_WAIT_SECONDS as i64;
    let row = db
        .query_one_raw(PENDING_DELIVERY_IS_LAST_TRY.bind([
            Value::Uuid(Some(delivery.into_inner())),
            Value::BigInt(Some(before_give_up)),
        ]))
        .await?;
    row.map_or(Ok(false), |row| row.try_get("", "is_last_try"))
}

fn build_pending_delivery_insert_bind_values(
    kind: PendingDeliveryKind,
    rows: Vec<NewPendingDelivery>,
) -> [Value; 5] {
    let ids: Vec<uuid::Uuid> = rows
        .iter()
        .map(|_| PendingDeliveryId::now_v7().into_inner())
        .collect();
    let owners: Vec<uuid::Uuid> = rows
        .iter()
        .map(|row| row.event_owner_id.unwrap_or_default())
        .collect();
    let (keys, payloads): (Vec<String>, Vec<String>) = rows
        .into_iter()
        .map(|row| (row.key, row.payload.to_string()))
        .unzip();
    [
        ids.into(),
        Value::SmallInt(Some(i16::from(kind))),
        keys.into(),
        payloads.into(),
        owners.into(),
    ]
}

pub async fn claim_due<C: ConnectionTrait>(
    db: &C,
    location: DeliveryLocation,
    limit: usize,
    server_instance: ServerInstanceId,
) -> Result<Vec<PendingDelivery>, DbErr> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let limit = Value::BigInt(Some(limit as i64));
    let lease = Value::BigInt(Some(CLAIM_LEASE_SECS));
    let claimed_by = Value::Uuid(Some(server_instance.into_inner()));
    let claim = match location {
        DeliveryLocation::Internal => {
            CLAIM_DUE_INTERNAL_DELIVERIES.bind([limit, lease, claimed_by])
        }
        DeliveryLocation::ExternalDelivery => CLAIM_DUE_EXTERNAL_DELIVERIES.bind([
            limit,
            lease,
            claimed_by,
            Value::BigInt(Some(MAX_CONCURRENT_OUTSIDE_CALLS)),
        ]),
    };
    let rows = db.query_all_raw(claim).await?;

    rows.iter()
        .map(|r| {
            let kind = r.try_get::<i16>("", "kind")?;
            Ok(PendingDelivery {
                id: PendingDeliveryId::new(r.try_get::<uuid::Uuid>("", "id")?),
                kind: PendingDeliveryKind::try_from(kind)
                    .map_err(|_| DbErr::Custom(format!("unknown pending delivery kind {kind}")))?,
                key: r.try_get("", "key")?,
                payload: r.try_get("", "payload")?,
                attempts: r.try_get("", "attempts")?,
                revision: r.try_get("", "revision")?,
            })
        })
        .collect()
}

pub async fn mark<C: ConnectionTrait>(
    db: &C,
    settled: &[(PendingDelivery, Outcome)],
) -> Result<(), DbErr> {
    if settled.is_empty() {
        return Ok(());
    }

    let mut ids = Vec::with_capacity(settled.len());
    let mut revisions = Vec::with_capacity(settled.len());
    let mut outcomes = Vec::with_capacity(settled.len());
    let mut errors = Vec::with_capacity(settled.len());
    let mut retry_after_secs = Vec::with_capacity(settled.len());
    for (row, outcome) in settled {
        let (name, error, delay) = match outcome {
            Outcome::Delivered => ("delivered", "", Duration::ZERO),
            Outcome::Retry(error) => ("retry", error.as_str(), backoff(row.attempts)),
            Outcome::RetryAfterDelay(error, delay) => {
                ("retry", error.as_str(), backoff(row.attempts).max(*delay))
            }
            Outcome::PermanentFailure(error) => ("failed", error.as_str(), Duration::ZERO),
            Outcome::Waiting(delay) => ("waiting", "", *delay),
            Outcome::WaitingForLockReader => ("waiting", "", backoff(row.attempts)),
        };
        ids.push(row.id.into_inner());
        revisions.push(row.revision);
        outcomes.push(name.to_owned());
        errors.push(truncate_delivery_error_message(error));
        retry_after_secs.push(i32::try_from(delay.as_secs()).unwrap_or(i32::MAX));
    }

    db.execute_raw(RECORD_CLAIMED_PENDING_DELIVERY_OUTCOMES.bind([
        ids.into(),
        revisions.into(),
        outcomes.into(),
        errors.into(),
        retry_after_secs.into(),
        Value::BigInt(Some(GIVE_UP_AFTER_SECONDS)),
    ]))
    .await?;

    Ok(())
}

pub async fn mark_delivered<C: ConnectionTrait>(
    db: &C,
    ids: &[PendingDeliveryId],
) -> Result<HashSet<PendingDeliveryId>, DbErr> {
    row_ids(db, &MARK_PENDING_DELIVERIES_DELIVERED, ids).await
}

pub async fn send_again<C: ConnectionTrait>(db: &C, id: PendingDeliveryId) -> Result<bool, DbErr> {
    let updated = db
        .execute_raw(SEND_PENDING_DELIVERY_AGAIN.bind([Value::Uuid(Some(id.into_inner()))]))
        .await?;
    Ok(updated.rows_affected() == 1)
}

pub async fn can_send_again_row_ids<C: ConnectionTrait>(
    db: &C,
    ids: &[PendingDeliveryId],
) -> Result<HashSet<PendingDeliveryId>, DbErr> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    row_ids(db, &PENDING_DELIVERIES_THAT_CAN_BE_SENT_AGAIN, ids).await
}

async fn row_ids<C: ConnectionTrait>(
    db: &C,
    statement: &crate::sql::Query,
    ids: &[PendingDeliveryId],
) -> Result<HashSet<PendingDeliveryId>, DbErr> {
    let ids: Vec<uuid::Uuid> = ids.iter().map(|id| id.into_inner()).collect();
    db.query_all_raw(statement.bind([ids.into()]))
        .await?
        .iter()
        .map(|row| {
            row.try_get::<uuid::Uuid>("", "id")
                .map(PendingDeliveryId::new)
        })
        .collect()
}

pub async fn release_dead_instance_claims<C: ConnectionTrait>(
    db: &C,
    server_instance: ServerInstanceId,
) -> Result<u64, DbErr> {
    Ok(db
        .execute_raw(
            RELEASE_DEAD_INSTANCE_PENDING_DELIVERY_CLAIMS
                .bind([Value::Uuid(Some(server_instance.into_inner()))]),
        )
        .await?
        .rows_affected())
}

fn truncate_delivery_error_message(error: &str) -> String {
    error.chars().filter(|c| *c != '\0').take(4000).collect()
}

pub async fn pending_counts<C: ConnectionTrait>(db: &C) -> Result<(i64, i64), DbErr> {
    let row = db
        .query_one_raw(PENDING_DELIVERY_PENDING_COUNTS.stmt())
        .await?;

    Ok(row
        .map(|r| {
            (
                r.try_get("", "pending").unwrap_or(0),
                r.try_get("", "failed").unwrap_or(0),
            )
        })
        .unwrap_or((0, 0)))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use gradient_entity::pending_delivery;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::mock::{empty_db, mock_db};
    use sea_orm::{DatabaseConnection, MockExecResult, TransactionTrait};

    #[test]
    fn backoff_doubles_from_thirty_seconds_and_caps_at_fifteen_minutes() {
        assert_eq!(backoff(0), Duration::from_secs(30));
        assert_eq!(backoff(1), Duration::from_secs(60));
        assert_eq!(backoff(4), Duration::from_secs(480));
        assert_eq!(backoff(5), Duration::from_secs(900));
        assert_eq!(backoff(20), Duration::from_secs(900));
    }

    #[tokio::test]
    async fn claim_due_returns_only_known_delivery_kinds_and_leases_rows() {
        use sea_orm::Iterable;

        let db = TestDatabase::create().await;
        let conn = db.connection();
        for kind in PendingDeliveryKind::iter() {
            enqueue(&conn, kind, "k".into(), serde_json::json!({}))
                .await
                .expect("the delivery enters the queue");
        }
        db.execute(
            "INSERT INTO pending_delivery (id, kind, key, payload, created_at, next_attempt_at) \
             VALUES (gen_random_uuid(), 32000, 'unknown', '{}', now(), now())",
        )
        .await;

        let mut claimed = Vec::new();
        let mut claimed_again = Vec::new();
        for location in [
            DeliveryLocation::Internal,
            DeliveryLocation::ExternalDelivery,
        ] {
            let rows = claim_due(&conn, location, 64, ServerInstanceId::now_v7())
                .await
                .unwrap();
            assert!(
                rows.iter()
                    .all(|row| row.kind.delivery_location() == location)
            );
            claimed.extend(rows);
            claimed_again.extend(
                claim_due(&conn, location, 64, ServerInstanceId::now_v7())
                    .await
                    .unwrap(),
            );
        }

        let mut kinds: Vec<i16> = claimed.iter().map(|row| i16::from(row.kind)).collect();
        kinds.sort_unstable();
        let mut known: Vec<i16> = PendingDeliveryKind::iter().map(i16::from).collect();
        known.sort_unstable();
        assert_eq!(kinds, known);
        assert!(claimed_again.is_empty(), "a claimed row is leased");
        assert_eq!(
            db.texts("SELECT count(*)::text FROM pending_delivery")
                .await,
            [(known.len() + 1).to_string()]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn claim_due_asks_for_nothing_when_there_is_no_room() {
        let db = empty_db();

        assert!(
            claim_due(
                &db,
                DeliveryLocation::Internal,
                0,
                ServerInstanceId::now_v7()
            )
            .await
            .unwrap()
            .is_empty()
        );
        assert!(db.into_transaction_log().is_empty());
    }

    #[tokio::test]
    async fn mark_records_a_whole_set_of_outcomes_in_one_statement() {
        let db = mock_db()
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 4,
            }])
            .into_connection();
        let row = || PendingDelivery {
            id: PendingDeliveryId::now_v7(),
            kind: PendingDeliveryKind::ActionDelivery,
            key: "k".into(),
            payload: serde_json::json!({}),
            attempts: 0,
            revision: 0,
        };

        mark(
            &db,
            &[
                (row(), Outcome::Delivered),
                (row(), Outcome::Retry("502".into())),
                (
                    row(),
                    Outcome::RetryAfterDelay("429".into(), Duration::from_secs(1200)),
                ),
                (row(), Outcome::PermanentFailure("422".into())),
            ],
        )
        .await
        .unwrap();

        let log = db.into_transaction_log();
        assert_eq!(log.len(), 1, "Three results, one SQL statement");
        let values = log[0].statements()[0].values.clone().unwrap().0;
        assert_eq!(
            values[2],
            Value::from(
                ["delivered", "retry", "retry", "failed"]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
        assert_eq!(
            values[4],
            Value::from(vec![0i32, 30, 1200, 0]),
            "The first retry can wait one backoff step. A rate-limited row can wait for its own delay."
        );
    }

    #[tokio::test]
    async fn mark_of_a_mixed_set_settles_retries_and_dead_letters_each_row() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        for key in ["a", "b", "c"] {
            enqueue(
                &conn,
                PendingDeliveryKind::ActionDelivery,
                key.into(),
                serde_json::json!({}),
            )
            .await
            .expect("the delivery enters the queue");
        }
        let claimed = claim_due_rows_or_panic(&conn).await;
        let by_key = |key: &str| {
            claimed
                .iter()
                .find(|r| r.key == key)
                .expect("every row is claimed")
                .clone()
        };

        mark(
            &conn,
            &[
                (by_key("a"), Outcome::Delivered),
                (by_key("b"), Outcome::Retry("502".into())),
                (by_key("c"), Outcome::PermanentFailure("422".into())),
            ],
        )
        .await
        .expect("mark() recorded the set");

        mark(
            &conn,
            &[
                (by_key("a"), Outcome::Retry("late".into())),
                (by_key("c"), Outcome::Delivered),
            ],
        )
        .await
        .expect("late results are accepted");

        let mut rows = db.rows::<pending_delivery::Entity>().await;
        rows.sort_by(|x, y| x.key.cmp(&y.key));
        assert_eq!(
            rows.iter()
                .map(|r| (
                    r.key.as_str(),
                    r.delivered_at.is_some(),
                    r.failed_at.is_some(),
                    r.attempts,
                    r.last_error.as_deref()
                ))
                .collect::<Vec<_>>(),
            vec![
                ("a", true, false, 0, None),
                ("b", false, false, 1, Some("502")),
                ("c", false, true, 1, Some("422")),
            ],
            "Finalize delivered rows, schedule retries and dead-letter permanent failures in one statement."
        );
        assert!(
            claim_due_rows_or_panic(&conn).await.is_empty(),
            "Retried rows wait for backoff. The remaining two rows finished."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn mark_records_an_error_text_with_a_null_character() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        enqueue(
            &conn,
            PendingDeliveryKind::ActionDelivery,
            "a".into(),
            serde_json::json!({}),
        )
        .await
        .expect("the delivery enters the queue");
        let claimed = claim_due_rows_or_panic(&conn).await;

        mark(
            &conn,
            &[(claimed[0].clone(), Outcome::Retry("500: a\0b".into()))],
        )
        .await
        .expect("mark() recorded the retry");

        let rows = db.rows::<pending_delivery::Entity>().await;
        assert_eq!(
            (rows[0].attempts, rows[0].last_error.as_deref()),
            (1, Some("500: ab"))
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn claim_due_limits_external_deliveries_of_one_owner_and_takes_those_of_others() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let slow = uuid::Uuid::now_v7();
        let other = uuid::Uuid::now_v7();
        let rows = |owner: uuid::Uuid, count: usize| -> Vec<NewPendingDelivery> {
            (0..count)
                .map(|n| NewPendingDelivery {
                    key: format!("{owner}:{n}"),
                    payload: serde_json::json!({}),
                    event_owner_id: Some(owner),
                })
                .collect()
        };
        enqueue_many(&conn, PendingDeliveryKind::WebhookDelivery, rows(slow, 20))
            .await
            .expect("the deliveries enter the queue");
        enqueue_many(&conn, PendingDeliveryKind::WebhookDelivery, rows(other, 1))
            .await
            .expect("the delivery enters the queue");
        let keys_of = |claimed: &[PendingDelivery], owner: uuid::Uuid| {
            claimed
                .iter()
                .filter(|row| row.key.starts_with(&owner.to_string()))
                .count()
        };
        let limit = usize::try_from(MAX_CONCURRENT_OUTSIDE_CALLS).expect("small limit");

        let first = claim_due_rows_or_panic(&conn).await;
        let while_running = claim_due_rows_or_panic(&conn).await;
        mark(&conn, &[(first[0].clone(), Outcome::Delivered)])
            .await
            .expect("mark() recorded the delivery");
        let after_one_ended = claim_due_rows_or_panic(&conn).await;

        assert_eq!((keys_of(&first, slow), keys_of(&first, other)), (limit, 1));
        assert!(while_running.is_empty());
        assert_eq!(keys_of(&after_one_ended, slow), 1);
        db.finish().await;
    }

    #[tokio::test]
    async fn failed_deliveries_that_wait_for_a_retry_block_neither_their_owner_nor_others() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let failing = uuid::Uuid::now_v7();
        let other = uuid::Uuid::now_v7();
        let rows = |owner: uuid::Uuid, count: usize| -> Vec<NewPendingDelivery> {
            (0..count)
                .map(|n| NewPendingDelivery {
                    key: format!("{owner}:{n}"),
                    payload: serde_json::json!({}),
                    event_owner_id: Some(owner),
                })
                .collect()
        };
        enqueue_many(
            &conn,
            PendingDeliveryKind::WebhookDelivery,
            rows(failing, 10),
        )
        .await
        .expect("the deliveries enter the queue");
        let limit = usize::try_from(MAX_CONCURRENT_OUTSIDE_CALLS).expect("small limit");
        let mut attempted = HashSet::new();

        for expected in [limit, limit, 2] {
            let claimed = claim_due_rows_or_panic(&conn).await;
            assert_eq!(claimed.len(), expected);
            attempted.extend(claimed.iter().map(|row| row.id));
            let failed: Vec<_> = claimed
                .into_iter()
                .map(|row| (row, Outcome::Retry("502".into())))
                .collect();
            mark(&conn, &failed)
                .await
                .expect("mark() recorded the retries");
        }
        enqueue_many(&conn, PendingDeliveryKind::ActionDelivery, rows(other, 1))
            .await
            .expect("the delivery enters the queue");

        assert_eq!(attempted.len(), 10, "each delivery had its first attempt");
        let claimed = claim_due_rows_or_panic(&conn).await;
        assert_eq!(
            claimed.iter().map(|row| &row.key).collect::<Vec<_>>(),
            [&format!("{other}:0")]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn enqueue_or_increment_revision_many_keeps_the_last_payload_of_a_repeated_key() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        enqueue_commit_status_post_with_event_name(&conn, "queued").await;

        enqueue_or_increment_revision_many(
            &conn,
            PendingDeliveryKind::CommitStatusCheckDelivery,
            vec![
                (
                    TEST_BUILD_PENDING_DELIVERY_KEY.into(),
                    serde_json::json!({ "event": "started" }),
                ),
                (
                    TEST_BUILD_PENDING_DELIVERY_KEY.into(),
                    serde_json::json!({ "event": "completed" }),
                ),
            ],
        )
        .await
        .expect("the deliveries enter the queue");

        let rows = db.rows::<pending_delivery::Entity>().await;
        assert_eq!(
            rows.iter()
                .map(|r| (r.revision, r.payload.clone()))
                .collect::<Vec<_>>(),
            vec![(1, serde_json::json!({ "event": "completed" }))],
            "Duplicate keys keep the last payload and increment the revision once."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn outcomes_lock_deliveries_in_the_order_of_a_change_that_queues_both() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let kinds = [
            PendingDeliveryKind::CreateReleases,
            PendingDeliveryKind::FinishReleaseSbom,
        ];
        for kind in kinds {
            enqueue(&conn, kind, "build".into(), serde_json::json!({}))
                .await
                .expect("the delivery enters the queue");
        }
        let instance = ServerInstanceId::now_v7();
        let mut claimed = claim_due(&conn, DeliveryLocation::Internal, 8, instance)
            .await
            .expect("both deliveries are claimed");
        claimed.sort_by_key(|row| i16::from(row.kind));
        let settled: Vec<_> = claimed
            .into_iter()
            .map(|row| (row, Outcome::Delivered))
            .collect();

        let tx = conn.begin().await.expect("a transaction");
        enqueue_or_increment_revision(&tx, kinds[1], "build".into(), serde_json::json!({}))
            .await
            .expect("the first delivery is locked");
        let queue_both = async {
            db.wait_for_row_lock_waiter().await;
            enqueue_or_increment_revision(&tx, kinds[0], "build".into(), serde_json::json!({}))
                .await
                .expect("the second delivery is locked");
            tx.commit().await.expect("the change is stored");
        };
        let (marked, ()) = tokio::join!(mark(&conn, &settled), queue_both);
        marked.expect("the outcomes are stored");
        let delivered = db.rows::<pending_delivery::Entity>().await;
        assert!(delivered.iter().all(|row| row.delivered_at.is_none()));
        db.finish().await;
    }

    const TEST_BUILD_PENDING_DELIVERY_KEY: &str = "task:build:7";

    async fn enqueue_commit_status_post_with_event_name(db: &DatabaseConnection, event: &str) {
        enqueue_or_increment_revision(
            db,
            PendingDeliveryKind::CommitStatusCheckDelivery,
            TEST_BUILD_PENDING_DELIVERY_KEY.into(),
            serde_json::json!({ "event": event }),
        )
        .await
        .expect("the delivery enters the queue");
    }

    pub(in crate::deliveries) async fn claim_and_mark_due_row(
        db: &DatabaseConnection,
        outcome: Outcome,
    ) {
        let claimed = claim_due(
            db,
            DeliveryLocation::Internal,
            8,
            ServerInstanceId::now_v7(),
        )
        .await
        .expect("claim_due leases a due delivery");
        let [row] = <[PendingDelivery; 1]>::try_from(claimed).expect("one delivery is due");
        mark(db, &[(row, outcome)])
            .await
            .expect("mark() records the outcome");
    }

    async fn claim_due_rows_or_panic(db: &DatabaseConnection) -> Vec<PendingDelivery> {
        claim_due(
            db,
            DeliveryLocation::ExternalDelivery,
            8,
            ServerInstanceId::now_v7(),
        )
        .await
        .expect("claim_due leased a due delivery")
    }

    #[tokio::test]
    async fn enqueue_twice_with_same_key_keeps_one_row_with_revision_one_and_second_payload() {
        let db = TestDatabase::create().await;
        let conn = db.connection();

        enqueue_commit_status_post_with_event_name(&conn, "queued").await;
        enqueue_commit_status_post_with_event_name(&conn, "started").await;

        let rows = db.rows::<pending_delivery::Entity>().await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].revision, 1);
        assert_eq!(rows[0].payload, serde_json::json!({ "event": "started" }));
        db.finish().await;
    }

    #[tokio::test]
    async fn mark_delivered_keeps_row_unsettled_when_revision_changed_since_claim_and_makes_it_due_again()
     {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        enqueue_commit_status_post_with_event_name(&conn, "queued").await;
        let claimed = claim_due_rows_or_panic(&conn).await;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].revision, 0);

        enqueue_commit_status_post_with_event_name(&conn, "started").await;
        mark(&conn, &[(claimed[0].clone(), Outcome::Delivered)])
            .await
            .expect("mark() recorded the delivery");

        let rows = db.rows::<pending_delivery::Entity>().await;
        assert_eq!(
            rows[0].delivered_at, None,
            "change during claim must trigger a repost of the row"
        );
        let again = claim_due_rows_or_panic(&conn).await;
        assert_eq!(
            again.iter().map(|r| r.revision).collect::<Vec<_>>(),
            vec![1],
            "the released row is due at once with the newer revision"
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn mark_failed_does_not_dead_letter_row_when_revision_changed_since_claim_and_makes_it_due_again()
     {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        enqueue_commit_status_post_with_event_name(&conn, "queued").await;
        let claimed = claim_due_rows_or_panic(&conn).await;

        enqueue_commit_status_post_with_event_name(&conn, "started").await;
        mark(
            &conn,
            &[(claimed[0].clone(), Outcome::PermanentFailure("422".into()))],
        )
        .await
        .expect("mark() recorded a permanent failure");

        let rows = db.rows::<pending_delivery::Entity>().await;
        assert_eq!(
            (
                rows[0].failed_at,
                rows[0].attempts,
                rows[0].last_error.as_deref()
            ),
            (None, 1, Some("422")),
            "Post the newer state for a change after claim. Don't abandon."
        );
        let again = claim_due_rows_or_panic(&conn).await;
        assert_eq!(
            again.iter().map(|r| r.revision).collect::<Vec<_>>(),
            vec![1],
            "the released row is due at once with the newer revision"
        );
        db.finish().await;
    }

    async fn move_first_failure_back(db: &TestDatabase, hours: i32) {
        db.execute(&format!(
            "UPDATE pending_delivery SET first_failed_at = first_failed_at - interval '{hours} hours'"
        ))
        .await;
    }

    #[tokio::test]
    async fn a_delivery_is_retried_for_24_hours_after_its_first_failure() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        enqueue_commit_status_post_with_event_name(&conn, "queued").await;
        let claimed = claim_due_rows_or_panic(&conn).await;
        let retry = [(claimed[0].clone(), Outcome::Retry("502".into()))];
        for _ in 0..20 {
            mark(&conn, &retry)
                .await
                .expect("mark() recorded the retry");
        }
        move_first_failure_back(&db, 23).await;
        mark(&conn, &retry)
            .await
            .expect("mark() recorded the retry");
        let rows = db.rows::<pending_delivery::Entity>().await;
        assert_eq!((rows[0].attempts, rows[0].failed_at), (21, None));

        move_first_failure_back(&db, 1).await;
        mark(&conn, &retry)
            .await
            .expect("mark() recorded the retry");

        let rows = db.rows::<pending_delivery::Entity>().await;
        assert!(rows[0].failed_at.is_some(), "the delivery is given up");
        db.finish().await;
    }

    #[tokio::test]
    async fn a_newer_payload_gets_its_own_24_hours() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        enqueue_commit_status_post_with_event_name(&conn, "queued").await;
        let claimed = claim_due_rows_or_panic(&conn).await;
        let retry = [(claimed[0].clone(), Outcome::Retry("502".into()))];
        mark(&conn, &retry)
            .await
            .expect("mark() recorded the retry");
        move_first_failure_back(&db, 25).await;

        enqueue_commit_status_post_with_event_name(&conn, "completed").await;
        mark(&conn, &retry)
            .await
            .expect("mark() recorded the retry");

        let rows = db.rows::<pending_delivery::Entity>().await;
        assert_eq!((rows[0].attempts, rows[0].failed_at), (1, None));
        db.finish().await;
    }

    #[tokio::test]
    async fn mark_delivered_returns_each_row_once() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        enqueue_commit_status_post_with_event_name(&conn, "queued").await;
        let id = claim_due_rows_or_panic(&conn).await[0].id;

        let first = mark_delivered(&conn, &[id]).await.unwrap();
        let second = mark_delivered(&conn, &[id]).await.unwrap();

        assert_eq!((first, second), (HashSet::from([id]), HashSet::new()));
        db.finish().await;
    }

    #[tokio::test]
    async fn only_a_failed_delivery_without_a_newer_one_can_be_sent_again() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        enqueue_commit_status_post_with_event_name(&conn, "queued").await;
        let failed = claim_due_rows_or_panic(&conn).await[0].clone();
        assert!(
            !send_again(&conn, failed.id).await.unwrap(),
            "a delivery that is being sent stays untouched"
        );
        mark(
            &conn,
            &[(failed.clone(), Outcome::PermanentFailure("422".into()))],
        )
        .await
        .unwrap();

        enqueue_commit_status_post_with_event_name(&conn, "started").await;
        assert!(!send_again(&conn, failed.id).await.unwrap());
        assert!(
            can_send_again_row_ids(&conn, &[failed.id])
                .await
                .unwrap()
                .is_empty()
        );
        let newer = claim_due_rows_or_panic(&conn).await;
        mark(&conn, &[(newer[0].clone(), Outcome::Delivered)])
            .await
            .unwrap();

        assert_eq!(
            can_send_again_row_ids(&conn, &[failed.id, newer[0].id])
                .await
                .unwrap(),
            HashSet::from([failed.id])
        );
        assert!(send_again(&conn, failed.id).await.unwrap());
        let due = claim_due_rows_or_panic(&conn).await;
        assert_eq!(
            due.iter().map(|r| (r.id, r.attempts)).collect::<Vec<_>>(),
            [(failed.id, 0)]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn test_retry_is_due_immediately_after_revision_bump() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        enqueue_commit_status_post_with_event_name(&conn, "queued").await;
        let claimed = claim_due_rows_or_panic(&conn).await;

        enqueue_commit_status_post_with_event_name(&conn, "started").await;
        mark(&conn, &[(claimed[0].clone(), Outcome::Retry("502".into()))])
            .await
            .expect("Expected `mark()` to record the retry");

        let again = claim_due_rows_or_panic(&conn).await;
        assert_eq!(
            again.iter().map(|r| r.revision).collect::<Vec<_>>(),
            vec![1],
            "Retries of an old claim set the newer payload due immediately."
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn claim_and_mark_delivered_with_unchanged_revision_sets_delivered_at() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        enqueue_commit_status_post_with_event_name(&conn, "queued").await;
        let claimed = claim_due_rows_or_panic(&conn).await;

        mark(&conn, &[(claimed[0].clone(), Outcome::Delivered)])
            .await
            .expect("mark() recorded the delivery");

        let rows = db.rows::<pending_delivery::Entity>().await;
        assert!(
            rows[0].delivered_at.is_some(),
            "row settled with unchanged revision"
        );
        assert!(
            claim_due_rows_or_panic(&conn).await.is_empty(),
            "no second fetch for settled rows"
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn plain_enqueue_keeps_unsettled_row_revision_and_payload_unchanged() {
        let db = TestDatabase::create().await;
        let conn = db.connection();

        for event in ["queued", "started"] {
            enqueue(
                &conn,
                PendingDeliveryKind::CommitStatusCheckDelivery,
                TEST_BUILD_PENDING_DELIVERY_KEY.into(),
                serde_json::json!({ "event": event }),
            )
            .await
            .expect("the delivery enters the queue");
        }

        let rows = db.rows::<pending_delivery::Entity>().await;
        assert_eq!(
            rows.iter()
                .map(|r| (r.revision, r.payload.clone()))
                .collect::<Vec<_>>(),
            vec![(0, serde_json::json!({ "event": "queued" }))],
            "plain enqueue operations keep the first payload and revision"
        );
        db.finish().await;
    }
}
