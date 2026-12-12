/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::build_log_upload::BuildLogChunkWriter;
use crate::DbContext;
use anyhow::{Context, Result};
use gradient_entity::ids::BuildAttemptId;
use gradient_types::*;
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, Iterable, PaginatorTrait,
    QueryFilter, QuerySelect,
};
use tracing::{error, warn};

fn build_log_writer(ctx: &DbContext) -> BuildLogChunkWriter {
    BuildLogChunkWriter::new(
        ctx.config.log.chunk_bytes.get(),
        ctx.memory.build_log_write_states.clone(),
    )
}

pub async fn finalize_build_log(ctx: &DbContext, log_id: BuildAttemptId) -> Result<()> {
    build_log_writer(ctx)
        .finish_attempt_log(&ctx.worker_db, ctx.storage.log_storage.as_ref(), log_id)
        .await
        .with_context(|| format!("chunk the build log of attempt {log_id}"))
}

pub async fn append_to_log_chunks(
    ctx: &DbContext,
    log_id: BuildAttemptId,
    text: &str,
) -> Result<()> {
    build_log_writer(ctx)
        .append_to_log_chunks(
            &ctx.worker_db,
            ctx.storage.log_storage.as_ref(),
            log_id,
            text,
        )
        .await
        .with_context(|| format!("append to the build log of attempt {log_id}"))
}

pub async fn store_and_delete_leftover_logs(ctx: &DbContext) -> Result<()> {
    let local = ctx.storage.log_storage.list_local_attempt_ids().await?;
    let mut build_attempts = Vec::with_capacity(local.len());
    for ids in local.chunks(1000) {
        build_attempts.extend(
            gradient_entity::build_attempt::Entity::find()
                .select_only()
                .column(gradient_entity::build_attempt::Column::Id)
                .filter(gradient_entity::build_attempt::Column::Id.is_in(ids.iter().copied()))
                .into_tuple::<BuildAttemptId>()
                .all(&ctx.worker_db)
                .await?,
        );
    }
    for attempt in build_attempts {
        if let Err(error) = finalize_build_log(ctx, attempt).await {
            warn!(%attempt, error = format!("{error:#}"), "storing a leftover local build log failed");
        }
    }
    Ok(())
}

pub async fn enqueue_log_finalize(
    db: &impl ConnectionTrait,
    attempts: impl IntoIterator<Item = gradient_entity::ids::BuildAttemptId>,
) -> Result<(), sea_orm::DbErr> {
    let rows = attempts
        .into_iter()
        .map(|a| (a.to_string(), serde_json::json!({ "attempt": a })))
        .collect();
    crate::deliveries::pending::enqueue_many(
        db,
        crate::deliveries::pending::PendingDeliveryKind::LogFinalize,
        rows,
    )
    .await
}

pub use gradient_entity::phase_event::PhaseSubjectKind;

pub async fn record_phase_event(
    db: &impl ConnectionTrait,
    subject_kind: PhaseSubjectKind,
    subject_id: uuid::Uuid,
    phase: i16,
    worker_id: Option<String>,
    at: chrono::NaiveDateTime,
) -> Result<(), sea_orm::DbErr> {
    let ev = gradient_entity::phase_event::Model {
        id: gradient_entity::ids::PhaseEventId::now_v7(),
        subject_kind,
        subject_id,
        phase,
        at,
        worker_id,
        ..Default::default()
    }
    .into_active_model();
    gradient_entity::phase_event::Entity::insert(ev)
        .exec(db)
        .await?;

    Ok(())
}

pub async fn record_phase_events(
    db: &impl ConnectionTrait,
    subject_kind: PhaseSubjectKind,
    subject_ids: &[uuid::Uuid],
    phase: i16,
    worker_id: Option<&str>,
    at: chrono::NaiveDateTime,
) -> Result<(), sea_orm::DbErr> {
    let subjects: Vec<(uuid::Uuid, Option<&str>)> =
        subject_ids.iter().map(|&id| (id, worker_id)).collect();
    insert_phase_event_rows(db, subject_kind, &subjects, phase, at).await
}

pub async fn record_phase_events_for_build_workers(
    db: &impl ConnectionTrait,
    builds_by_worker: &[(uuid::Uuid, &str)],
    phase: i16,
    at: chrono::NaiveDateTime,
) -> Result<(), sea_orm::DbErr> {
    let subjects: Vec<(uuid::Uuid, Option<&str>)> = builds_by_worker
        .iter()
        .map(|&(build, worker_id)| (build, Some(worker_id)))
        .collect();
    insert_phase_event_rows(db, PhaseSubjectKind::Build, &subjects, phase, at).await
}

async fn insert_phase_event_rows(
    db: &impl ConnectionTrait,
    subject_kind: PhaseSubjectKind,
    subjects: &[(uuid::Uuid, Option<&str>)],
    phase: i16,
    at: chrono::NaiveDateTime,
) -> Result<(), sea_orm::DbErr> {
    let insert_chunk = 65535 / gradient_entity::phase_event::Column::iter().count();
    let rows: Vec<_> = subjects
        .iter()
        .map(|&(subject_id, worker_id)| {
            gradient_entity::phase_event::Model {
                id: gradient_entity::ids::PhaseEventId::now_v7(),
                subject_kind,
                subject_id,
                phase,
                at,
                worker_id: worker_id.map(str::to_owned),
                ..Default::default()
            }
            .into_active_model()
        })
        .collect();

    for chunk in rows.chunks(insert_chunk) {
        gradient_entity::phase_event::Entity::insert_many(chunk.to_vec())
            .exec(db)
            .await?;
    }

    Ok(())
}

pub(super) async fn insert_evaluation_message<C: ConnectionTrait>(
    db: &C,
    evaluation_id: EvaluationId,
    level: MessageLevel,
    message: String,
    source: Option<String>,
) -> Result<(), sea_orm::DbErr> {
    let message =
        gradient_util::http_base_url::remove_user_name_and_password_from_urls_in_error_text(
            &message,
        );
    let recorded = EEvaluationMessage::find()
        .filter(CEvaluationMessage::Evaluation.eq(evaluation_id))
        .filter(CEvaluationMessage::Level.eq(level.clone()))
        .filter(CEvaluationMessage::Message.eq(message.as_str()))
        .count(db)
        .await?;
    if recorded > 0 {
        return Ok(());
    }

    let msg = MEvaluationMessage {
        id: EvaluationMessageId::now_v7(),
        evaluation: evaluation_id,
        level,
        message,
        source,
        created_at: gradient_types::now(),
    }
    .into_active_model();

    EEvaluationMessage::insert(msg).exec(db).await?;
    Ok(())
}

pub async fn insert_worker_message<C: ConnectionTrait>(
    db: &C,
    evaluation_id: EvaluationId,
    level: MessageLevel,
    message: String,
    source: String,
) -> Result<(), sea_orm::DbErr> {
    insert_evaluation_message(db, evaluation_id, level, message, Some(source)).await
}

pub async fn report_worker_message(
    ctx: &DbContext,
    evaluation_id: EvaluationId,
    level: MessageLevel,
    message: String,
    source: String,
) {
    if let Err(e) =
        insert_worker_message(&ctx.worker_db, evaluation_id, level, message, source).await
    {
        error!(error = %e, %evaluation_id, "Failed to insert evaluation_message");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{empty_db, statements};

    const LOGGED: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-logged.drv";

    async fn running_attempt() -> (gradient_fixtures::database::TestDatabase, BuildAttemptId) {
        use gradient_entity::build_attempt::AttemptOutcome;
        let db = gradient_fixtures::shape::shape()
            .derivation(LOGGED)
            .attempt(AttemptOutcome::Running, None)
            .into_database()
            .await;
        let [attempt] = db.attempts(LOGGED).await.try_into().expect("one attempt");
        (db, attempt.id)
    }

    #[tokio::test]
    async fn late_text_after_finalize_is_appended_to_the_chunks() {
        let (db, attempt) = running_attempt().await;
        let (ctx, _pool) = crate::test_ctx::ctx(db.connection()).await;
        let logs = std::sync::Arc::clone(&ctx.storage.log_storage);
        build_log_writer(&ctx)
            .append_and_store_chunks(&ctx.worker_db, logs.as_ref(), attempt, "early\n")
            .await
            .unwrap();
        finalize_build_log(&ctx, attempt).await.unwrap();

        append_to_log_chunks(&ctx, attempt, "late\n").await.unwrap();

        assert_eq!(
            (
                logs.read(attempt).await.unwrap(),
                logs.read_inline(attempt).await.unwrap(),
                ctx.memory.build_log_write_states.len(),
            ),
            ("early\nlate\n".to_owned(), String::new(), 0),
        );
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn startup_stores_leftover_build_logs_and_keeps_other_logs() {
        let (db, attempt) = running_attempt().await;
        let (ctx, _pool) = crate::test_ctx::ctx(db.connection()).await;
        let logs = std::sync::Arc::clone(&ctx.storage.log_storage);
        let exec_log = BuildAttemptId::now_v7();
        logs.append(attempt, "left over\n").await.unwrap();
        logs.append(exec_log, "exec output\n").await.unwrap();

        store_and_delete_leftover_logs(&ctx).await.unwrap();

        assert_eq!(
            (
                logs.read(attempt).await.unwrap(),
                logs.read_inline(attempt).await.unwrap(),
                logs.read_inline(exec_log).await.unwrap(),
            ),
            (
                "left over\n".to_owned(),
                String::new(),
                "exec output\n".to_owned(),
            ),
        );
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn finalize_without_an_inline_log_leaves_the_chunks_and_index_alone() {
        let (ctx, pool) = crate::test_ctx::ctx(empty_db()).await;

        finalize_build_log(&ctx, BuildAttemptId::now_v7())
            .await
            .unwrap();

        crate::test_ctx::settle(ctx).await;
        assert!(statements(pool.into_transaction_log()).is_empty());
    }
}
