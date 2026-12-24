/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Logs are stored as plain text rather than a compressed blob. Any SQLite client can then read the
//! most useful column without extra tooling.

use anyhow::{Context as _, Result};
use gradient_entity::ids::BuildAttemptId;
use gradient_sources::strip_ansi_escape_sequences;
use gradient_storage::LogStorage;
use rusqlite::Connection;
use sea_orm::ConnectionTrait;
use sea_orm::prelude::Uuid;

use crate::redact::TokenReplacer;
use crate::schema::ManifestRow;

gradient_db::sql! {
    /// `AttemptOutcome::Failed` is 3 and `Aborted` is 4. An abort's partial log is often the only
    /// record of what a worker was doing before it went quiet.
    FAILED_ATTEMPT_SQL = "SELECT a.id FROM build_attempt a \
     WHERE a.derivation_build IN (SELECT derivation_build FROM build_job WHERE evaluation = $1) \
       AND a.outcome IN (3, 4) ORDER BY a.created_at, a.id",
        params = [EvaluationId],
        tier = Bulk,
        budget = gradient_db::sql::Budget::bulk().seq_scan_allowed();

    ALL_ATTEMPT_SQL = "SELECT count(*) AS n FROM build_attempt a \
     WHERE a.derivation_build IN (SELECT derivation_build FROM build_job WHERE evaluation = $1)",
        params = [EvaluationId],
        tier = Bulk;
}

const LOG_READS_AT_ONCE: usize = 4;
const MAX_REPORT_LOG_BYTES: usize = 2 << 20;
const MAX_TOTAL_REPORT_LOG_BYTES: usize = 32 << 20;

pub struct FailedAttempts {
    ids: Vec<BuildAttemptId>,
    all_attempts: i64,
}

#[derive(Default)]
pub struct FetchedLogs {
    pub entries: Vec<(BuildAttemptId, String)>,
    pub attempts_available: i64,
    pub shortened: usize,
    pub unreadable: usize,
    pub left_out: usize,
}

pub async fn fetch_failed_attempts<C: ConnectionTrait>(
    db: &C,
    evaluation: Uuid,
) -> Result<FailedAttempts> {
    let ids = db
        .query_all_raw(FAILED_ATTEMPT_SQL.bind([evaluation.into()]))
        .await
        .context("query failed attempts")?
        .iter()
        .map(|row| row.try_get("", "id"))
        .collect::<Result<_, _>>()
        .context("decode a failed attempt")?;
    let all_attempts = ALL_ATTEMPT_SQL
        .scalar(db, [evaluation.into()], "n")
        .await
        .context("count attempts")?;
    Ok(FailedAttempts { ids, all_attempts })
}

pub async fn fetch_failed_logs(logs: &dyn LogStorage, attempts: &FailedAttempts) -> FetchedLogs {
    let mut fetched = FetchedLogs {
        attempts_available: attempts.all_attempts,
        ..FetchedLogs::default()
    };
    let mut bytes = 0;
    for chunk in attempts.ids.chunks(LOG_READS_AT_ONCE) {
        if bytes >= MAX_TOTAL_REPORT_LOG_BYTES {
            fetched.left_out += chunk.len();
            continue;
        }
        let texts = futures::future::join_all(chunk.iter().map(|id| logs.read(*id))).await;
        for (id, text) in chunk.iter().zip(texts) {
            let text = match text {
                Ok(text) => text,
                Err(e) => {
                    tracing::warn!(attempt = %id, error = %e, "report: log unreadable, skipping");
                    fetched.unreadable += 1;
                    continue;
                }
            };
            let text = strip_ansi_escape_sequences(&text);
            let kept = last_n_bytes(&text, MAX_REPORT_LOG_BYTES);
            if kept.is_empty() {
                continue;
            }
            if bytes + kept.len() > MAX_TOTAL_REPORT_LOG_BYTES {
                bytes = MAX_TOTAL_REPORT_LOG_BYTES;
                fetched.left_out += 1;
                continue;
            }
            bytes += kept.len();
            fetched.shortened += usize::from(kept.len() < text.len());
            fetched.entries.push((*id, kept.to_owned()));
        }
    }
    fetched
}

fn last_n_bytes(text: &str, limit: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(limit))..]
}

pub fn write_failed_logs(
    conn: &Connection,
    replacer: &TokenReplacer,
    logs: &FetchedLogs,
) -> Result<ManifestRow> {
    conn.execute(
        "CREATE TABLE build_log (build_attempt TEXT PRIMARY KEY, log TEXT NOT NULL)",
        [],
    )
    .context("create build_log")?;
    for (attempt, log) in &logs.entries {
        conn.execute(
            "INSERT INTO build_log VALUES (?1, ?2)",
            rusqlite::params![attempt.to_string(), replacer.text(log)],
        )
        .context("insert build_log")?;
    }

    let mut filter = "failed attempts only".to_owned();
    for (count, what) in [
        (logs.shortened, "without their beginning"),
        (logs.unreadable, "not readable"),
        (logs.left_out, "left out for size"),
    ] {
        if count > 0 {
            filter.push_str(&format!(", {count} {what}"));
        }
    }
    Ok(ManifestRow {
        table: "build_log".to_owned(),
        rows_included: logs.entries.len() as i64,
        rows_available: logs.attempts_available,
        scope:
            "the evaluation's shared builds, so attempts made for other evaluations are included"
                .to_owned(),
        filter,
        redactions: replacer.log_redactions().to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::tests::redactor;
    use crate::schema::open_report;
    use futures::future::BoxFuture;

    #[derive(Debug)]
    struct Logs(Vec<(BuildAttemptId, Option<String>)>);

    impl LogStorage for Logs {
        fn append<'a>(&'a self, _: BuildAttemptId, _: &'a str) -> BoxFuture<'a, Result<()>> {
            unimplemented!()
        }

        fn read<'a>(&'a self, attempt: BuildAttemptId) -> BoxFuture<'a, Result<String>> {
            let log = self.0.iter().find(|(id, _)| *id == attempt).expect("log");
            let result = log.1.clone().context("storage is down");
            Box::pin(async move { result })
        }

        fn delete<'a>(&'a self, _: BuildAttemptId) -> BoxFuture<'a, Result<()>> {
            unimplemented!()
        }

        fn list_shard<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<BuildAttemptId>>> {
            unimplemented!()
        }

        fn delete_chunks<'a>(&'a self, _: BuildAttemptId) -> BoxFuture<'a, Result<()>> {
            unimplemented!()
        }

        fn write_chunk<'a>(
            &'a self,
            _: BuildAttemptId,
            _: u32,
            _: &'a [u8],
        ) -> BoxFuture<'a, Result<()>> {
            unimplemented!()
        }

        fn read_chunk<'a>(&'a self, _: BuildAttemptId, _: u32) -> BoxFuture<'a, Result<Vec<u8>>> {
            unimplemented!()
        }
    }

    async fn fetched(logs: Vec<Option<String>>) -> FetchedLogs {
        let logs = Logs(
            logs.into_iter()
                .map(|log| (BuildAttemptId::now_v7(), log))
                .collect(),
        );
        let attempts = FailedAttempts {
            ids: logs.0.iter().map(|(id, _)| *id).collect(),
            all_attempts: 50,
        };
        fetch_failed_logs(&logs, &attempts).await
    }

    fn manifest(logs: &FetchedLogs) -> ManifestRow {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = open_report(&dir.path().join("r.db")).expect("open");
        let replacer = redactor(false, false).into_text_rewriter().expect("build");
        write_failed_logs(&conn, &replacer, logs).expect("write")
    }

    #[tokio::test]
    async fn an_unreadable_log_is_counted_in_the_manifest() {
        let row = manifest(&fetched(vec![Some("error".into()), None, Some(String::new())]).await);
        assert_eq!((row.rows_included, row.rows_available), (1, 50));
        assert_eq!(row.filter, "failed attempts only, 1 not readable");
    }

    #[tokio::test]
    async fn a_long_log_keeps_its_end_and_logs_over_the_total_are_left_out() {
        let long = format!("start{}the error", "ä".repeat(MAX_REPORT_LOG_BYTES));
        let logs = fetched(vec![Some(long); 20]).await;
        let bytes: usize = logs.entries.iter().map(|(_, log)| log.len()).sum();
        assert!(bytes <= MAX_TOTAL_REPORT_LOG_BYTES);
        assert_eq!(logs.entries.len() + logs.left_out, 20);
        assert!(logs.left_out > 0);
        for (_, log) in &logs.entries {
            assert!(log.len() <= MAX_REPORT_LOG_BYTES);
            assert!(log.ends_with("the error") && !log.starts_with("start"));
        }
        let kept = logs.entries.len();
        assert_eq!(
            manifest(&logs).filter,
            format!(
                "failed attempts only, {kept} without their beginning, {} left out for size",
                logs.left_out
            )
        );
    }
}
