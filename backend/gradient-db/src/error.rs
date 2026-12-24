/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::ids::EvaluationId;
use sea_orm::{DbErr, RuntimeErr, SqlxError};
use thiserror::Error;

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum MissingRow {
    #[error("evaluation {id} not found")]
    Evaluation { id: EvaluationId },
    #[error("unique violation but no active row found")]
    ActiveAdminTask,
}

/// Warning logs omit the Postgres message, since that message can contain a literal value
/// written into the SQL statement.
pub fn database_error_kind_text_and_sqlstate_for_warning_log(
    err: &anyhow::Error,
) -> (&'static str, Option<String>) {
    let Some(db_err) = err.chain().find_map(|cause| cause.downcast_ref::<DbErr>()) else {
        return ("not a database error", None);
    };
    let kind = match db_err {
        DbErr::ConnectionAcquire(_) => "database connection acquire error",
        DbErr::Conn(_) => "database connection failed",
        DbErr::Exec(_) => "database statement failed",
        DbErr::Query(_) => "error for database query",
        _ => "other database errors",
    };

    (kind, postgres_sqlstate(db_err))
}

pub fn is_retryable_connection_failure(err: &anyhow::Error) -> bool {
    let Some(err) = err.chain().find_map(|cause| cause.downcast_ref::<DbErr>()) else {
        return false;
    };
    if let Some(code) = postgres_sqlstate(err) {
        return code == "25006"
            || ["08", "53", "57P"]
                .iter()
                .any(|class| code.starts_with(class));
    }

    match err {
        DbErr::ConnectionAcquire(_) => true,
        DbErr::Conn(RuntimeErr::SqlxError(e))
        | DbErr::Exec(RuntimeErr::SqlxError(e))
        | DbErr::Query(RuntimeErr::SqlxError(e)) => matches!(
            &**e,
            SqlxError::Io(_) | SqlxError::PoolTimedOut | SqlxError::WorkerCrashed
        ),
        _ => false,
    }
}

/// Postgres 18 and later report a delete blocked by `ON DELETE RESTRICT` as 23001.
pub(crate) fn is_foreign_key_violation(err: &DbErr) -> bool {
    matches!(postgres_sqlstate(err).as_deref(), Some("23503" | "23001"))
}

pub(crate) fn is_lock_conflict(err: &DbErr) -> bool {
    matches!(
        postgres_sqlstate(err).as_deref(),
        Some("40P01" | "40001" | "55P03")
    )
}

fn postgres_sqlstate(err: &DbErr) -> Option<String> {
    match err {
        DbErr::Conn(RuntimeErr::SqlxError(e))
        | DbErr::Exec(RuntimeErr::SqlxError(e))
        | DbErr::Query(RuntimeErr::SqlxError(e)) => e
            .as_database_error()
            .and_then(|e| e.code())
            .map(|code| code.into_owned()),
        _ => None,
    }
}
