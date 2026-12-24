/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use super::build_log_upload::BuildLogChunkWriter;
use crate::DbContext;
use anyhow::{Context, Result};
use gradient_entity::ids::BuildAttemptId;
use gradient_types::*;
use gradient_util::error_cause_chain_formatting::truncate_error_text;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveEnum, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, Iterable,
    PaginatorTrait, QueryFilter, QuerySelect, Value,
};
use tracing::{error, warn};

pub(super) const MAX_MESSAGES_PER_LEVEL: u64 = 1000;
pub(super) const MESSAGE_LIMIT_ROW_TEXT: &str =
    "This evaluation has more messages of this kind. Gradient stores only the first 1000.";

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
    let message = truncate_error_text(
        &gradient_util::http_base_url::remove_user_name_and_password_from_urls_in_error_text(
            &message,
        ),
    );
    let recorded = EEvaluationMessage::find()
        .filter(CEvaluationMessage::Evaluation.eq(evaluation_id))
        .filter(CEvaluationMessage::Level.eq(level.clone()))
        .filter(Expr::cust_with_values(
            "md5(message) = md5($1)",
            [message.as_str()],
        ))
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

fn storable_message_text(message: &str) -> String {
    let mut text =
        gradient_util::http_base_url::remove_user_name_and_password_from_urls_in_error_text(
            message,
        )
        .replace('\0', "");
    if text.len() > MAX_EVALUATION_MESSAGE_BYTES {
        text.truncate(text.floor_char_boundary(MAX_EVALUATION_MESSAGE_BYTES));
        text.push_str(" [truncated]");
    }
    text
}

pub async fn insert_worker_message<C: ConnectionTrait>(
    db: &C,
    evaluation_id: EvaluationId,
    level: MessageLevel,
    message: String,
    source: String,
) -> Result<(), sea_orm::DbErr> {
    let limit_reached = EEvaluationMessage::find()
        .select_only()
        .column(CEvaluationMessage::Id)
        .filter(CEvaluationMessage::Evaluation.eq(evaluation_id))
        .filter(CEvaluationMessage::Level.eq(level.clone()))
        .offset(MAX_MESSAGES_PER_LEVEL - 1)
        .limit(1)
        .into_tuple::<EvaluationMessageId>()
        .one(db)
        .await?
        .is_some();
    let message = match limit_reached {
        true => MESSAGE_LIMIT_ROW_TEXT.to_owned(),
        false => message,
    };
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
    async fn messages_over_the_limit_leave_one_row_that_says_so() {
        let evaluation = EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .into_database()
            .await;
        let connection = db.connection();
        let warnings = |texts: std::ops::Range<usize>| -> Vec<(MessageLevel, String)> {
            texts
                .map(|i| (MessageLevel::Warning, format!("warning {i}")))
                .collect()
        };
        let stored = || async { db.rows::<EEvaluationMessage>().await.len() };
        let insert = |messages: Vec<(MessageLevel, String)>| {
            let connection = &connection;
            async move {
                insert_evaluation_messages(connection, evaluation, &messages, "nix-eval")
                    .await
                    .unwrap();
            }
        };

        insert(warnings(0..MAX_MESSAGES_PER_EVALUATION - 1)).await;
        insert(warnings(0..10)).await;
        assert_eq!(stored().await, MAX_MESSAGES_PER_EVALUATION - 1);

        insert(warnings(5..MAX_MESSAGES_PER_EVALUATION + 20)).await;
        assert_eq!(stored().await, MAX_MESSAGES_PER_EVALUATION + 1);

        insert(warnings(20_000..20_010)).await;
        assert_eq!(stored().await, MAX_MESSAGES_PER_EVALUATION + 1);
        db.finish().await;
    }

    #[test]
    fn a_long_message_is_cut_and_a_nul_byte_is_removed() {
        let text =
            storable_message_text(&format!("a\0{}", "é".repeat(MAX_EVALUATION_MESSAGE_BYTES)));

        assert!(text.starts_with("aé") && text.ends_with(" [truncated]"));
        assert!(text.len() <= MAX_EVALUATION_MESSAGE_BYTES + " [truncated]".len());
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
