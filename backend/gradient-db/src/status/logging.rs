/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::build_log_upload::BuildLogChunkWriter;
use crate::DbContext;
use anyhow::{Context, Result};
use gradient_types::*;
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, Iterable, PaginatorTrait,
    QueryFilter,
};
use tracing::error;

pub async fn finalize_build_log(
    ctx: &DbContext,
    log_id: gradient_entity::ids::BuildAttemptId,
) -> Result<()> {
    let logs = ctx.storage.log_storage.as_ref();
    let local = logs
        .read_inline_from(log_id, 0)
        .await
        .with_context(|| format!("read the inline build log of attempt {log_id}"))?;
    if local.is_none_or(|text| text.is_empty()) {
        return Ok(());
    }

    let mut writer = BuildLogChunkWriter::new(ctx.config.log.chunk_bytes.get());
    writer
        .begin_attempt_from_stored_chunks(&ctx.worker_db, logs, log_id)
        .await?;
    writer
        .save_and_delete_logs(&ctx.worker_db, logs)
        .await
        .with_context(|| format!("chunk the build log of attempt {log_id}"))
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
    at: chrono::NaiveDateTime,
) -> Result<(), sea_orm::DbErr> {
    let insert_chunk = 65535 / gradient_entity::phase_event::Column::iter().count();
    let rows: Vec<_> = subject_ids
        .iter()
        .map(|&subject_id| {
            gradient_entity::phase_event::Model {
                id: gradient_entity::ids::PhaseEventId::now_v7(),
                subject_kind,
                subject_id,
                phase,
                at,
                worker_id: None,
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
    use gradient_entity::ids::BuildAttemptId;
    use gradient_fixtures::mock::{empty_db, statements};

    #[tokio::test]
    async fn finalize_appends_late_text_and_removes_file() {
        use gradient_entity::build_attempt::AttemptOutcome;
        const LOGGED: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-logged.drv";
        let db = gradient_fixtures::shape::shape()
            .derivation(LOGGED)
            .attempt(AttemptOutcome::Running, None)
            .into_database()
            .await;
        let [attempt] = db.attempts(LOGGED).await.try_into().expect("one attempt");
        let (ctx, _pool) = crate::test_ctx::ctx(db.connection()).await;
        let logs = std::sync::Arc::clone(&ctx.storage.log_storage);
        let mut writer = BuildLogChunkWriter::new(1 << 16);
        writer
            .append_and_store_chunks(&ctx.worker_db, logs.as_ref(), attempt.id, "early\n")
            .await
            .unwrap();
        writer
            .save_and_delete_logs(&ctx.worker_db, logs.as_ref())
            .await
            .unwrap();
        logs.append(attempt.id, "late\n").await.unwrap();

        finalize_build_log(&ctx, attempt.id).await.unwrap();

        assert_eq!(
            (
                logs.read(attempt.id).await.unwrap(),
                logs.read_inline(attempt.id).await.unwrap(),
            ),
            ("early\nlate\n".to_owned(), String::new()),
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
