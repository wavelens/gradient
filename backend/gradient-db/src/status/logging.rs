/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use super::build_log_upload::BuildLogChunkWriter;
use crate::DbContext;
use crate::build_log_chunks::LogAttempt;
use anyhow::{Context, Result};
use gradient_api_types::repository_login_removal::redact_credentials_in_text;
use gradient_entity::ids::BuildAttemptId;
use gradient_types::*;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveEnum, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, Iterable,
    PaginatorTrait, QueryFilter, QuerySelect, Value,
};
use tracing::{error, warn};

const MAX_MESSAGES_PER_EVALUATION: usize = 10_000;
const MAX_EVALUATION_MESSAGE_BYTES: usize = 64 * 1024;

crate::sql! {
    INSERT_EVALUATION_MESSAGES = r#"
WITH fresh AS (
    SELECT n.id, n.level, n.message, n.position
    FROM unnest($2::uuid[], $3::int[], $4::text[]) WITH ORDINALITY AS n(id, level, message, position)
    WHERE NOT EXISTS (SELECT 1 FROM evaluation_message m
                      WHERE m.evaluation = $1 AND m.level = n.level
                        AND md5(m.message) = md5(n.message) AND m.message = n.message)
), stored AS (
    INSERT INTO evaluation_message (id, evaluation, level, message, source, created_at)
    SELECT f.id, $1, f.level, f.message, $5, $6
    FROM fresh f
    ORDER BY f.position
    LIMIT (SELECT greatest(0, $7::bigint - count(*)) FROM evaluation_message WHERE evaluation = $1)
    RETURNING id
)
SELECT (SELECT count(*) FROM fresh) > (SELECT count(*) FROM stored) AS some_dropped
"#,
        params = [
            EvaluationId, NewUuids(16), Ints(1, 16), Texts("evaluation warning", 16),
            Text("nix-eval"), Now, Int(10_000),
        ];
}

fn build_log_writer(ctx: &DbContext) -> BuildLogChunkWriter {
    BuildLogChunkWriter::new(
        ctx.config.log.chunk_bytes.get(),
        ctx.memory.build_log_write_states.clone(),
    )
}

pub async fn finalize_build_log(ctx: &DbContext, attempt: impl Into<LogAttempt>) -> Result<()> {
    let attempt = attempt.into();
    build_log_writer(ctx)
        .finish_attempt_log(&ctx.worker_db, ctx.storage.log_storage.as_ref(), attempt)
        .await
        .with_context(|| format!("chunk the log of attempt {}", attempt.log_storage_key()))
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
    use gradient_entity::{build_attempt, exec_job_attempt};

    let local = ctx.storage.log_storage.list_local_attempt_ids().await?;
    let mut attempts: Vec<LogAttempt> = Vec::with_capacity(local.len());
    for ids in local.chunks(1000) {
        let build_attempts = build_attempt::Entity::find()
            .select_only()
            .column(build_attempt::Column::Id)
            .filter(build_attempt::Column::Id.is_in(ids.iter().copied()))
            .into_tuple::<BuildAttemptId>()
            .all(&ctx.worker_db)
            .await?;
        let exec_attempts = exec_job_attempt::Entity::find()
            .select_only()
            .column(exec_job_attempt::Column::Id)
            .filter(exec_job_attempt::Column::Id.is_in(ids.iter().map(|id| id.into_inner())))
            .into_tuple::<ExecJobAttemptId>()
            .all(&ctx.worker_db)
            .await?;
        attempts.extend(build_attempts.into_iter().map(LogAttempt::from));
        attempts.extend(exec_attempts.into_iter().map(LogAttempt::from));
    }
    for attempt in attempts {
        if let Err(error) = finalize_build_log(ctx, attempt).await {
            warn!(
                ?attempt,
                error = format!("{error:#}"),
                "storing a leftover local log failed"
            );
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
    let message = storable_message_text(&message);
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
    let without_url_logins =
        gradient_util::http_base_url::remove_user_name_and_password_from_urls_in_error_text(
            message,
        );
    let mut text = redact_credentials_in_text(&without_url_logins).replace('\0', "");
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
    insert_evaluation_messages(db, evaluation_id, &[(level, message)], &source).await
}

pub async fn insert_evaluation_messages<C: ConnectionTrait>(
    db: &C,
    evaluation_id: EvaluationId,
    messages: &[(MessageLevel, String)],
    source: &str,
) -> Result<(), sea_orm::DbErr> {
    let mut texts_by_level = HashSet::new();
    let (levels, texts): (Vec<i32>, Vec<String>) = messages
        .iter()
        .map(|(level, message)| (level.to_value(), storable_message_text(message)))
        .filter(|row| texts_by_level.insert(row.clone()))
        .take(MAX_MESSAGES_PER_EVALUATION + 1)
        .unzip();
    if texts.is_empty() {
        return Ok(());
    }

    let ids: Vec<uuid::Uuid> = texts
        .iter()
        .map(|_| EvaluationMessageId::now_v7().into_inner())
        .collect();
    let some_dropped = db
        .query_one_raw(INSERT_EVALUATION_MESSAGES.bind([
            evaluation_id.into_inner().into(),
            ids.into(),
            levels.into(),
            texts.into(),
            source.to_owned().into(),
            Value::ChronoDateTime(Some(gradient_types::now())),
            (MAX_MESSAGES_PER_EVALUATION as i64).into(),
        ]))
        .await?
        .map(|row| row.try_get::<bool>("", "some_dropped"))
        .transpose()?
        .unwrap_or(false);
    if some_dropped {
        insert_evaluation_message(
            db,
            evaluation_id,
            MessageLevel::Warning,
            "This evaluation has too many messages. The server dropped the rest.".to_owned(),
            Some("scheduler".to_owned()),
        )
        .await?;
    }
    Ok(())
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
    async fn messages_of_the_server_and_of_older_workers_are_stored_without_logins() {
        let evaluation = EvaluationId::now_v7();
        let db = gradient_fixtures::shape::shape()
            .evaluation(evaluation)
            .into_database()
            .await;
        let connection = db.connection();
        let refusal = |login: &str| {
            format!(
                "The server rejected the evaluation result from the worker: 'git+https://{login}h/r' \
                 and '{login}h:r' name the same input"
            )
        };

        insert_evaluation_message(
            &connection,
            evaluation,
            MessageLevel::Error,
            refusal("me:SEC/RET@"),
            None,
        )
        .await
        .unwrap();
        let warning = (MessageLevel::Warning, refusal("me:SEC?RET@"));
        insert_evaluation_messages(&connection, evaluation, &[warning], "nix-eval")
            .await
            .unwrap();

        let stored: Vec<String> = db
            .rows::<EEvaluationMessage>()
            .await
            .into_iter()
            .map(|row| row.message)
            .collect();
        assert_eq!(stored, [refusal(""), refusal("")]);
        db.finish().await;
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
