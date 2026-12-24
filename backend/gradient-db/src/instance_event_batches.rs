/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Server instances on one Postgres share in-process events through the unlogged table
//! `instance_event_batch`. Instances write their own events in numbered batches. Read tasks on each
//! instance read batches from other instances. Those tasks publish the events to the local event
//! bus and set the originating instance on each event, so instances don't write those events again.
//! A missing batch number or a read failure can hide access changes. Read tasks then ask all open
//! connections for an access recheck. Subscribers to the event bus read from Postgres only, because
//! all instances receive each event once.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gradient_types::ServerInstanceId;
use gradient_types::events::access_recheck::MissedEventsNotice;
use gradient_types::events::{Envelope, Event, EventBus, EventRx};
use sea_orm::{ConnectionTrait, DbErr, Value};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::MissedTickBehavior;
use tracing::warn;
use uuid::Uuid;

use crate::DbContext;
use crate::notifications::NotifyChannel;

const EVENT_BATCH_COLLECT_DURATION: Duration = Duration::from_millis(200);
const EVENT_RETENTION: Duration = Duration::from_secs(60);
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_EVENTS_KEPT_ON_WRITE_FAILURE: usize = 50_000;
const READ_PAGE_ROWS: usize = 256;
const ENDED_INSTANCE_REMOVAL_INTERVAL: Duration = Duration::from_secs(60);

crate::sql! {
    INSERT_EVENT_BATCH =
        "INSERT INTO instance_event_batch (server_instance, sequence_number, created_at, events) \
         VALUES ($1::uuid, $2::int8, now() AT TIME ZONE 'UTC', $3::jsonb) \
         ON CONFLICT (server_instance, sequence_number) DO NOTHING",
        params = [NewUuid, Int(1), Text("[]")];

    DELETE_OLD_EVENT_BATCHES =
        "DELETE FROM instance_event_batch WHERE server_instance = $1::uuid \
         AND created_at < (now() AT TIME ZONE 'UTC') - make_interval(secs => $2::int)",
        params = [NewUuid, Int(60)];

    DELETE_EVENT_BATCHES_FOR_INSTANCE =
        "DELETE FROM instance_event_batch WHERE server_instance = $1::uuid",
        params = [NewUuid];

    SELECT_MAX_BATCH_NUMBER_BEFORE_START =
        "SELECT server_instance, max(sequence_number) AS sequence_number FROM instance_event_batch \
         WHERE server_instance <> $1::uuid \
           AND created_at < COALESCE( \
               (SELECT started_at FROM server_instance WHERE id = $1::uuid), \
               now() AT TIME ZONE 'UTC') \
         GROUP BY server_instance",
        params = [NewUuid];

    UNREAD_EVENT_BATCHES =
        "SELECT batch.server_instance, batch.sequence_number, batch.events \
         FROM instance_event_batch batch \
         LEFT JOIN unnest($2::uuid[], $3::int8[]) AS read(server_instance, sequence_number) \
             ON read.server_instance = batch.server_instance \
         WHERE batch.server_instance <> $1::uuid \
           AND batch.sequence_number > COALESCE(read.sequence_number, 0) \
         ORDER BY batch.server_instance, batch.sequence_number \
         LIMIT 256",
        params = [NewUuid, NewUuids(2), Ints(1, 2)];

    SELECT_ENDED_INSTANCES_WITHOUT_BATCHES =
        "SELECT known.id AS server_instance FROM unnest($1::uuid[]) AS known(id) \
         WHERE NOT EXISTS (SELECT 1 FROM instance_event_batch batch WHERE batch.server_instance = known.id) \
           AND NOT EXISTS (SELECT 1 FROM server_instance live WHERE live.id = known.id AND live.ended_at IS NULL)",
        params = [NewUuids(2)];
}

#[derive(Debug, Serialize, Deserialize)]
struct PublishedEvent {
    at: DateTime<Utc>,
    event: Event,
}

pub fn start_event_replication(ctx: &DbContext) {
    let wake = ctx
        .wake
        .postgres_notify
        .subscribe(NotifyChannel::InstanceEventBatch);
    let events = ctx.events.subscribe();
    ctx.memory
        .startable_set
        .set_move_event_bus(ctx.events.clone());
    ctx.shutdown
        .spawn(write_local_events_to_postgres(ctx.clone(), events));
    ctx.shutdown.spawn(relay_instance_events(ctx.clone(), wake));
}

async fn write_local_events_to_postgres(ctx: DbContext, mut events: EventRx) {
    let own = ctx.server_instance_id;
    let mut events_for_next_batch: Vec<PublishedEvent> = Vec::new();
    let mut retry_batch: Option<Vec<PublishedEvent>> = None;
    let mut missed_events = false;
    let mut next_batch_number: i64 = 1;
    let mut flush = tokio::time::interval(EVENT_BATCH_COLLECT_DURATION);
    flush.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut prune = tokio::time::interval(EVENT_RETENTION / 4);
    prune.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = ctx.shutdown.cancelled() => return,
            received = events.recv() => match received {
                Ok(envelope)
                    if envelope.publisher_instance_id.is_none()
                        && envelope.event.sent_to_other_instances() =>
                {
                    events_for_next_batch.push(PublishedEvent {
                        at: envelope.at,
                        event: envelope.event.clone(),
                    });
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => missed_events = true,
                Err(RecvError::Closed) => return,
            },
            _ = flush.tick(), if missed_events || retry_batch.is_some() || !events_for_next_batch.is_empty() => {
                if retry_batch.is_none() && std::mem::take(&mut missed_events) {
                    next_batch_number += 1;
                }
                let batch = retry_batch.get_or_insert_with(|| std::mem::take(&mut events_for_next_batch));
                match insert_event_batch(&ctx.worker_db, own, next_batch_number, batch).await {
                    Ok(()) => {
                        retry_batch = None;
                        next_batch_number += 1;
                    }
                    Err(e) => {
                        warn!(error = %e, "Failed to write a batch of events for the other server instances. Retrying.");
                        let kept = batch.len() + events_for_next_batch.len();
                        if kept > MAX_EVENTS_KEPT_ON_WRITE_FAILURE {
                            warn!(dropped = kept, "Dropped events for the other server instances because writing them kept failing.");
                            retry_batch = None;
                            events_for_next_batch.clear();
                            missed_events = true;
                        }
                    }
                }
            }
            _ = prune.tick() => {
                if let Err(e) = delete_old_batches(&ctx.worker_db, own).await {
                    warn!(error = %e, "Failed to delete the old event batches of this server instance.");
                }
            }
        }
    }
}

async fn relay_instance_events(ctx: DbContext, wake: Arc<Notify>) {
    let own = ctx.server_instance_id;
    let mut highest_read_batch_by_instance = None;
    let mut read_failed = false;
    let mut last_ended_instance_removal = tokio::time::Instant::now();
    loop {
        if let Some(highest) = &mut highest_read_batch_by_instance
            && last_ended_instance_removal.elapsed() >= ENDED_INSTANCE_REMOVAL_INTERVAL
        {
            last_ended_instance_removal = tokio::time::Instant::now();
            if let Err(e) = remove_ended_instances_without_batches(&ctx.worker_db, highest).await {
                warn!(error = %e, "Failed to forget ended server instances in the event reader. Retrying later.");
            }
        }
        let read = match &mut highest_read_batch_by_instance {
            None => highest_batch_numbers_before_start(&ctx.worker_db, own)
                .await
                .map(|latest| {
                    highest_read_batch_by_instance = Some(latest);
                    false
                }),
            Some(highest) => publish_new_batches(&ctx.worker_db, &ctx.events, own, highest).await,
        };
        match read {
            Ok(batch_skipped) => {
                if batch_skipped || read_failed {
                    ctx.events.publish(MissedEventsNotice {});
                }
                read_failed = false;
            }
            Err(e) => {
                warn!(error = %e, "Failed to read the event batches of the other server instances. Retrying.");
                read_failed = true;
            }
        }
        tokio::select! {
            () = ctx.shutdown.cancelled() => return,
            () = wake.notified() => {}
            () = tokio::time::sleep(FALLBACK_POLL_INTERVAL) => {}
        }
    }
}

async fn insert_event_batch<C: ConnectionTrait>(
    db: &C,
    server_instance: ServerInstanceId,
    sequence_number: i64,
    events: &[PublishedEvent],
) -> Result<(), DbErr> {
    let events = serde_json::to_value(events).map_err(|e| DbErr::Custom(e.to_string()))?;
    db.execute_raw(INSERT_EVENT_BATCH.bind([
        Value::from(server_instance.into_inner()),
        Value::from(sequence_number),
        Value::from(events),
    ]))
    .await?;
    Ok(())
}

async fn delete_old_batches<C: ConnectionTrait>(
    db: &C,
    server_instance: ServerInstanceId,
) -> Result<(), DbErr> {
    let retention_secs = i32::try_from(EVENT_RETENTION.as_secs()).unwrap_or(i32::MAX);
    db.execute_raw(DELETE_OLD_EVENT_BATCHES.bind([
        Value::from(server_instance.into_inner()),
        Value::from(retention_secs),
    ]))
    .await?;
    Ok(())
}

pub async fn delete_event_batches_for_instance<C: ConnectionTrait>(
    db: &C,
    server_instance: ServerInstanceId,
) -> Result<u64, DbErr> {
    Ok(db
        .execute_raw(
            DELETE_EVENT_BATCHES_FOR_INSTANCE.bind([Value::from(server_instance.into_inner())]),
        )
        .await?
        .rows_affected())
}

async fn highest_batch_numbers_before_start<C: ConnectionTrait>(
    db: &C,
    own: ServerInstanceId,
) -> Result<HashMap<ServerInstanceId, i64>, DbErr> {
    db.query_all_raw(SELECT_MAX_BATCH_NUMBER_BEFORE_START.bind([Value::from(own.into_inner())]))
        .await?
        .into_iter()
        .map(|row| {
            Ok((
                ServerInstanceId::from(row.try_get::<Uuid>("", "server_instance")?),
                row.try_get::<i64>("", "sequence_number")?,
            ))
        })
        .collect()
}

async fn remove_ended_instances_without_batches<C: ConnectionTrait>(
    db: &C,
    highest_read_batch_by_instance: &mut HashMap<ServerInstanceId, i64>,
) -> Result<(), DbErr> {
    if highest_read_batch_by_instance.is_empty() {
        return Ok(());
    }
    let known: Vec<Uuid> = highest_read_batch_by_instance
        .keys()
        .map(|instance| instance.into_inner())
        .collect();
    for row in db
        .query_all_raw(SELECT_ENDED_INSTANCES_WITHOUT_BATCHES.bind([Value::from(known)]))
        .await?
    {
        let ended = ServerInstanceId::from(row.try_get::<Uuid>("", "server_instance")?);
        highest_read_batch_by_instance.remove(&ended);
    }
    Ok(())
}

async fn publish_new_batches<C: ConnectionTrait>(
    db: &C,
    bus: &EventBus,
    own: ServerInstanceId,
    highest_read_batch_by_instance: &mut HashMap<ServerInstanceId, i64>,
) -> Result<bool, DbErr> {
    let mut batch_skipped = false;
    loop {
        let (instances, numbers): (Vec<Uuid>, Vec<i64>) = highest_read_batch_by_instance
            .iter()
            .map(|(instance, number)| (instance.into_inner(), *number))
            .unzip();
        let rows = db
            .query_all_raw(UNREAD_EVENT_BATCHES.bind([
                Value::from(own.into_inner()),
                Value::from(instances),
                Value::from(numbers),
            ]))
            .await?;
        for row in &rows {
            let publisher = ServerInstanceId::from(row.try_get::<Uuid>("", "server_instance")?);
            let sequence_number = row.try_get::<i64>("", "sequence_number")?;
            let events = row.try_get::<serde_json::Value>("", "events")?;
            let previous = highest_read_batch_by_instance.insert(publisher, sequence_number);
            batch_skipped |= previous.is_some_and(|previous| sequence_number > previous + 1);
            let serde_json::Value::Array(events) = events else {
                continue;
            };
            for event in events {
                match serde_json::from_value::<PublishedEvent>(event) {
                    Ok(PublishedEvent { at, event }) => bus.publish_envelope(Arc::new(Envelope {
                        at,
                        event,
                        publisher_instance_id: Some(publisher),
                    })),
                    Err(e) => warn!(
                        error = %e,
                        %publisher,
                        "Skipped an event from another server instance that this server version can't read."
                    ),
                }
            }
        }
        if rows.len() < READ_PAGE_ROWS {
            return Ok(batch_skipped);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_ctx::{ctx, settle};
    use gradient_fixtures::shape::shape;
    use gradient_types::events::{build, cache};
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use tokio::time::timeout;

    const REMOTE_EVENT_WAIT: Duration = Duration::from_secs(15);

    crate::sql! {
        SELECT_DISTINCT_SERVER_INSTANCE_IDS =
            "SELECT DISTINCT server_instance FROM instance_event_batch ORDER BY server_instance",
            params = [];

        INSTANCE_BATCH_SEQUENCES_SQL =
            "SELECT sequence_number FROM instance_event_batch WHERE server_instance = $1::uuid \
             ORDER BY sequence_number",
            params = [NewUuid];
    }

    async fn written_batch_sequences<C: ConnectionTrait>(
        db: &C,
        server_instance: ServerInstanceId,
    ) -> Vec<i64> {
        db.query_all_raw(
            INSTANCE_BATCH_SEQUENCES_SQL.bind([Value::from(server_instance.into_inner())]),
        )
        .await
        .expect("the batches are read")
        .iter()
        .map(|row| {
            row.try_get::<i64>("", "sequence_number")
                .expect("the column is a number")
        })
        .collect()
    }

    fn server_instance_row(
        id: ServerInstanceId,
        ended_at: Option<chrono::NaiveDateTime>,
    ) -> gradient_entity::server_instance::Model {
        gradient_entity::server_instance::Model {
            id,
            lock_number: 1,
            started_at: gradient_types::now(),
            ended_at,
            host_name: "host".into(),
            version: "test".into(),
            storage_identity: "local:test".into(),
            secrets_fingerprint: "test".into(),
            state_file_hash: None,
            shared_database_settings: None,
        }
    }

    #[tokio::test]
    async fn a_writer_that_missed_events_skips_a_batch_number_in_its_next_write() {
        let db = shape().into_database().await;
        let conn = db.connection();
        let (writer, _) = ctx(db.connection()).await;
        let bus = EventBus::new(2);
        let events = bus.subscribe();
        for _ in 0..5 {
            bus.publish(cache::Changed {});
        }

        writer
            .shutdown
            .spawn(write_local_events_to_postgres(writer.clone(), events));
        let sequences = timeout(REMOTE_EVENT_WAIT, async {
            loop {
                let sequences = written_batch_sequences(&conn, writer.server_instance_id).await;
                if !sequences.is_empty() {
                    return sequences;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("a batch is written");
        settle(writer).await;
        db.finish().await;

        assert_eq!(sequences, [2]);
    }

    #[tokio::test]
    async fn the_reader_forgets_only_ended_instances_without_batches() {
        let db = shape().into_database().await;
        let conn = db.connection();
        let (ended, running, ended_with_batches, unregistered) = (
            ServerInstanceId::now_v7(),
            ServerInstanceId::now_v7(),
            ServerInstanceId::now_v7(),
            ServerInstanceId::now_v7(),
        );
        for row in [
            server_instance_row(ended, Some(gradient_types::now())),
            server_instance_row(running, None),
            server_instance_row(ended_with_batches, Some(gradient_types::now())),
        ] {
            crate::rows::insert::<gradient_entity::server_instance::Entity, _>(&conn, row)
                .await
                .expect("the instance is registered");
        }
        insert_empty_event_batch(&conn, ended_with_batches, 1).await;
        let mut highest: HashMap<_, _> = [ended, running, ended_with_batches, unregistered]
            .into_iter()
            .map(|instance| (instance, 1))
            .collect();

        remove_ended_instances_without_batches(&conn, &mut highest)
            .await
            .expect("the instances are read");
        db.finish().await;

        assert_eq!(
            highest.into_keys().collect::<BTreeSet<_>>(),
            BTreeSet::from([running, ended_with_batches])
        );
    }

    const EVENT_BUS_READ_ONLY_SUBSCRIBER_FILES: &[&str] = &[
        "gradient-db/src/instance_event_batches.rs",
        "gradient-scheduler/src/lib.rs",
        "gradient-ssh/src/server.rs",
        "gradient-types/src/events/bus.rs",
        "gradient-web/src/authorization/websocket_credential_recheck.rs",
        "gradient-web/src/endpoints/board.rs",
        "gradient-web/src/endpoints/board_cache.rs",
        "gradient-web/src/endpoints/events.rs",
        "gradient-web/src/endpoints/live.rs",
        "gradient-web/src/live_log_readers.rs",
    ];

    pub(crate) async fn read_distinct_instance_ids<C: ConnectionTrait>(
        db: &C,
    ) -> Vec<ServerInstanceId> {
        db.query_all_raw(SELECT_DISTINCT_SERVER_INSTANCE_IDS.stmt())
            .await
            .expect("the batches are read")
            .iter()
            .map(|row| {
                ServerInstanceId::from(
                    row.try_get::<Uuid>("", "server_instance")
                        .expect("the column is a uuid"),
                )
            })
            .collect()
    }

    pub(crate) async fn insert_empty_event_batch<C: ConnectionTrait>(
        db: &C,
        server_instance: ServerInstanceId,
        sequence_number: i64,
    ) {
        insert_event_batch(db, server_instance, sequence_number, &[])
            .await
            .expect("the batch is written");
    }

    fn progress_with_bytes_done(bytes_done: u64) -> Event {
        build::Progress {
            derivation_build: Default::default(),
            progress: build::BuildProgress {
                phase: build::BuildProgressPhase::Upload,
                bytes_done,
                bytes_total: None,
                paths_done: 0,
                paths_total: None,
            },
        }
        .into()
    }

    async fn next_event_from_other_instance(events: &mut EventRx) -> Arc<Envelope> {
        timeout(REMOTE_EVENT_WAIT, async {
            loop {
                let envelope = events.recv().await.expect("the bus stays open");
                if envelope.publisher_instance_id.is_some() {
                    return envelope;
                }
            }
        })
        .await
        .expect("the event arrives from the other instance")
    }

    #[tokio::test]
    async fn an_event_published_on_one_instance_reaches_the_other_once_and_never_comes_back() {
        let db = shape().into_database().await;
        let (sender, _) = ctx(db.connection()).await;
        let (receiver, _) = ctx(db.connection()).await;
        let mut on_sender = sender.events.subscribe();
        let mut on_receiver = receiver.events.subscribe();
        start_event_replication(&receiver);
        tokio::time::sleep(Duration::from_millis(500)).await;
        start_event_replication(&sender);

        sender.events.publish(cache::Changed {});
        let forwarded = next_event_from_other_instance(&mut on_receiver).await;
        tokio::time::sleep(FALLBACK_POLL_INTERVAL * 2).await;
        let extra_envelope_count = std::iter::from_fn(|| on_receiver.try_recv().ok()).count();
        let returned_envelope_count = std::iter::from_fn(|| on_sender.try_recv().ok())
            .filter(|envelope| envelope.publisher_instance_id.is_some())
            .count();
        let writer_instance_ids = read_distinct_instance_ids(&db.connection()).await;
        let sender_id = sender.server_instance_id;
        settle(sender).await;
        settle(receiver).await;
        db.finish().await;

        assert_eq!(forwarded.event, cache::Changed {}.into());
        assert_eq!(forwarded.publisher_instance_id, Some(sender_id));
        assert_eq!(extra_envelope_count, 0);
        assert_eq!(returned_envelope_count, 0);
        assert_eq!(writer_instance_ids, [sender_id]);
    }

    #[tokio::test]
    async fn events_that_stay_on_their_instance_never_reach_another_instance() {
        let db = shape().into_database().await;
        let (sender, _) = ctx(db.connection()).await;
        let (receiver, _) = ctx(db.connection()).await;
        let mut on_receiver = receiver.events.subscribe();
        start_event_replication(&receiver);
        tokio::time::sleep(Duration::from_millis(500)).await;
        start_event_replication(&sender);

        sender.events.publish(cache::NarSigned {
            cache: Default::default(),
            hash: "hash".into(),
            dispatched_job: None,
        });
        sender
            .events
            .publish(gradient_types::events::worker::QueueDepth {
                workers: 1,
                pending: 0,
                active: 0,
            });
        sender.events.publish(cache::Changed {});
        let first_forwarded = next_event_from_other_instance(&mut on_receiver).await;
        settle(sender).await;
        settle(receiver).await;
        db.finish().await;

        assert_eq!(first_forwarded.event, cache::Changed {}.into());
    }

    #[tokio::test]
    async fn interleaved_batches_of_two_instances_arrive_complete_and_in_order() {
        const BATCHES: u64 = 300;
        let db = shape().into_database().await;
        let conn = db.connection();
        let bus = EventBus::new(2048);
        let mut on_bus = bus.subscribe();
        let reader = ServerInstanceId::now_v7();
        let first = ServerInstanceId::now_v7();
        let second = ServerInstanceId::now_v7();
        let insert_numbered_batches = |instance| {
            let conn = conn.clone();
            async move {
                for number in 1..=BATCHES {
                    let event = PublishedEvent {
                        at: Utc::now(),
                        event: progress_with_bytes_done(number),
                    };
                    insert_event_batch(
                        &conn,
                        instance,
                        i64::try_from(number).expect("a small number"),
                        &[event],
                    )
                    .await
                    .expect("the batch is written");
                    tokio::task::yield_now().await;
                }
            }
        };
        let collect_delivered_numbers = async {
            let mut highest = HashMap::new();
            let mut events_by_sender: HashMap<ServerInstanceId, Vec<u64>> = HashMap::new();
            let mut skipped = false;
            while events_by_sender
                .values()
                .map(|numbers| numbers.len() as u64)
                .sum::<u64>()
                < 2 * BATCHES
            {
                skipped |= publish_new_batches(&conn, &bus, reader, &mut highest)
                    .await
                    .expect("the batches are read");
                while let Ok(envelope) = on_bus.try_recv() {
                    let Event::BuildProgress(progress) = &envelope.event else {
                        continue;
                    };
                    events_by_sender
                        .entry(envelope.publisher_instance_id.expect("a forwarded event"))
                        .or_default()
                        .push(progress.progress.bytes_done);
                }
                tokio::task::yield_now().await;
            }
            (events_by_sender, skipped)
        };

        let ((), (), (events_by_sender, skipped)) = timeout(Duration::from_secs(120), async {
            tokio::join!(
                insert_numbered_batches(first),
                insert_numbered_batches(second),
                collect_delivered_numbers
            )
        })
        .await
        .expect("all batches arrive");
        db.finish().await;

        let expected: Vec<u64> = (1..=BATCHES).collect();
        assert!(!skipped);
        assert_eq!(events_by_sender[&first], expected);
        assert_eq!(events_by_sender[&second], expected);
    }

    #[tokio::test]
    async fn a_missing_batch_number_counts_as_skipped_and_later_batches_still_arrive() {
        let db = shape().into_database().await;
        let conn = db.connection();
        let bus = EventBus::default();
        let mut on_bus = bus.subscribe();
        let reader = ServerInstanceId::now_v7();
        let writer = ServerInstanceId::now_v7();
        let make_one_event_batch = |number| {
            [PublishedEvent {
                at: Utc::now(),
                event: progress_with_bytes_done(number),
            }]
        };

        insert_event_batch(&conn, writer, 1, &make_one_event_batch(1))
            .await
            .expect("the batch is written");
        let mut highest = highest_batch_numbers_before_start(&conn, reader)
            .await
            .expect("the latest numbers are read");
        insert_event_batch(&conn, writer, 3, &make_one_event_batch(3))
            .await
            .expect("the batch is written");
        let skipped = publish_new_batches(&conn, &bus, reader, &mut highest)
            .await
            .expect("the batches are read");
        let delivered = on_bus.try_recv().expect("the later batch arrives");
        let nothing_else = on_bus.try_recv().is_err();
        db.finish().await;

        assert!(skipped);
        assert_eq!(delivered.event, progress_with_bytes_done(3));
        assert!(nothing_else);
    }

    #[tokio::test]
    async fn a_reader_receives_the_batches_written_after_its_instance_started() {
        let db = shape().into_database().await;
        let conn = db.connection();
        let bus = EventBus::default();
        let mut on_bus = bus.subscribe();
        let reader = ServerInstanceId::now_v7();
        let writer = ServerInstanceId::now_v7();
        crate::rows::insert::<gradient_entity::server_instance::Entity, _>(
            &conn,
            gradient_entity::server_instance::Model {
                id: reader,
                lock_number: 1,
                started_at: gradient_types::now() - chrono::Duration::minutes(1),
                ended_at: None,
                host_name: "reader".into(),
                version: "test".into(),
                storage_identity: "local:test".into(),
                secrets_fingerprint: "test".into(),
                state_file_hash: None,
                shared_database_settings: None,
            },
        )
        .await
        .expect("the reader instance is registered");

        insert_event_batch(
            &conn,
            writer,
            1,
            &[PublishedEvent {
                at: Utc::now(),
                event: progress_with_bytes_done(1),
            }],
        )
        .await
        .expect("the batch is written");
        let mut highest = highest_batch_numbers_before_start(&conn, reader)
            .await
            .expect("the batch numbers are read");
        let skipped = publish_new_batches(&conn, &bus, reader, &mut highest)
            .await
            .expect("the batches are read");
        let delivered = on_bus.try_recv().expect("the batch arrives");
        db.finish().await;

        assert!(!skipped);
        assert_eq!(delivered.event, progress_with_bytes_done(1));
    }

    fn source_before_test_module(source: &str) -> &str {
        source
            .match_indices("#[cfg(test)]\n")
            .find(|(at, marker)| {
                source[at + marker.len()..]
                    .lines()
                    .next()
                    .is_some_and(|line| line.contains("mod ") && line.trim_end().ends_with('{'))
            })
            .map_or(source, |(at, _)| &source[..at])
    }

    fn test_only_module_paths(sources: &[(PathBuf, String)]) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for (path, source) in sources {
            let parent = match path.file_stem().and_then(|stem| stem.to_str()) {
                Some("lib" | "mod" | "main") => path.parent().expect("a file has a parent").into(),
                _ => path.with_extension(""),
            };
            let lines: Vec<&str> = source.lines().collect();
            for pair in lines.windows(2) {
                let declaration = pair[1].trim();
                if pair[0].trim() != "#[cfg(test)]" || !declaration.contains("mod ") {
                    continue;
                }
                if let Some(name) = declaration
                    .strip_suffix(';')
                    .and_then(|declaration| declaration.split_whitespace().last())
                {
                    paths.push(parent.join(name));
                }
            }
        }
        paths
    }

    fn find_event_bus_subscriber_files() -> BTreeSet<String> {
        let backend = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("the crate sits in the workspace");
        let mut directories: Vec<PathBuf> = std::fs::read_dir(backend)
            .expect("the workspace is readable")
            .map(|entry| entry.expect("a directory entry").path().join("src"))
            .filter(|path| path.is_dir())
            .collect();
        let mut sources = Vec::new();
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(&directory).expect("the directory is readable") {
                let path = entry.expect("a directory entry").path();
                if path.is_dir() {
                    directories.push(path);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    let source = std::fs::read_to_string(&path).expect("the source is readable");
                    sources.push((path, source));
                }
            }
        }
        let test_only = test_only_module_paths(&sources);
        sources
            .iter()
            .filter(|(path, _)| {
                !test_only
                    .iter()
                    .any(|module| path.starts_with(module) || *path == module.with_extension("rs"))
            })
            .filter(|(_, source)| {
                let production = source_before_test_module(source);
                production.contains("events.subscribe") || production.contains("bus.subscribe")
            })
            .map(|(path, _)| {
                path.strip_prefix(backend)
                    .expect("the file sits in the workspace")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn event_bus_subscribers_are_reviewed_to_not_write_to_postgres() {
        assert_eq!(
            find_event_bus_subscriber_files(),
            EVENT_BUS_READ_ONLY_SUBSCRIBER_FILES
                .iter()
                .map(|file| (*file).to_owned())
                .collect::<BTreeSet<_>>()
        );
    }
}
