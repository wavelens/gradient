/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::logstream::{print_log, reconnect_notice};
use crate::error::CliError;
use crate::input::client_from_config;
use crate::logfmt::{
    StreamingTerminalEscapeSequenceFilter, TerminalColorOrPlainText, stdout_filter_mode,
};
use crate::output::{ExitKind, Output};
use futures::{StreamExt, pin_mut};

fn parse_lines(arg: &str) -> Option<(u64, Option<u64>)> {
    let cleaned = arg.replace(['L', 'l'], "");
    if let Some((lo, hi)) = cleaned.split_once('-') {
        Some((lo.trim().parse().ok()?, Some(hi.trim().parse().ok()?)))
    } else {
        Some((cleaned.trim().parse().ok()?, None))
    }
}

pub struct BuildsLogCommandFlags {
    pub interactive: bool,
    pub lines: Option<String>,
    pub search: Option<String>,
    pub case: bool,
    pub attempt: Option<u32>,
}

pub async fn handle_log(id: &str, flags: BuildsLogCommandFlags, out: Output) {
    let BuildsLogCommandFlags {
        interactive,
        lines,
        search,
        case,
        attempt,
    } = flags;
    let client = client_from_config(out);

    if let Some(arg) = lines {
        let Some((start, end)) = parse_lines(&arg) else {
            out.err(ExitKind::Api, "invalid --lines range (use L120-L130)");
        };
        match client.builds().log_lines(id, start, end, attempt).await {
            Ok(text) => {
                if out.is_json() {
                    out.print_serializable_value_as_json_line(
                        &serde_json::json!({"error": false, "message": text}),
                    );
                } else {
                    out.write_filtered_log_text_to_stdout_and_flush(&text);
                }
            }
            Err(e) => out.fail(e),
        }
        return;
    }

    if let Some(q) = search {
        let stream = match client.builds().log_search(id, &q, case, attempt).await {
            Ok(s) => s,
            Err(e) => out.fail(e),
        };
        pin_mut!(stream);
        while let Some(item) = stream.next().await {
            match item {
                Ok(value) => {
                    if value.get("done").and_then(|d| d.as_bool()) == Some(true) {
                        if !out.is_json() {
                            let n = value
                                .get("total_matches")
                                .and_then(|n| n.as_u64())
                                .unwrap_or(0);
                            out.human(format!("{n} match(es)"));
                        }
                        break;
                    }
                    if out.is_json() {
                        out.print_serializable_value_as_json_line(&value);
                    } else {
                        let line = value
                            .get("line_number")
                            .and_then(|n| n.as_u64())
                            .unwrap_or(0);
                        let preview = value.get("preview").and_then(|p| p.as_str()).unwrap_or("");
                        out.human(format!("{line}: {preview}"));
                    }
                }
                Err(e) => out.fail(e),
            }
        }
        return;
    }

    if attempt.is_some() {
        match client
            .builds()
            .get_build_log_without_color_codes(id, attempt)
            .await
        {
            Ok(text) if out.is_json() => out.print_serializable_value_as_json_line(
                &serde_json::json!({"error": false, "message": text}),
            ),
            Ok(text) => out.write_filtered_log_text_to_stdout_and_flush(&text),
            Err(e) => out.fail(e),
        }
        return;
    }

    if interactive && !out.is_json() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let notices = tx.clone();
        let stream = client
            .builds()
            .log_stream(id, move |e| {
                let _ = notices.send(reconnect_notice(e));
            })
            .await
            .unwrap_or_else(|e| out.fail(e));
        tokio::spawn(async move {
            pin_mut!(stream);
            let mut filter = StreamingTerminalEscapeSequenceFilter::new(
                TerminalColorOrPlainText::KeepSgrColorSequences,
            );
            while let Some(item) = stream.next().await {
                let chunk = match item {
                    Ok(chunk) => filter.filter_text_chunk_holding_incomplete_escape(&chunk),
                    Err(e) => e.to_string(),
                };
                if chunk.lines().any(|line| tx.send(line.to_owned()).is_err()) {
                    return;
                }
            }
            let last_line = filter.take_unfinished_line();
            if !last_line.is_empty() {
                let _ = tx.send(last_line);
            }
        });
        crate::tui::run(crate::tui::log_view::LogView::streaming(rx))
            .unwrap_or_else(|e| out.fail(CliError::TerminalUi(e)));
        return;
    }

    let stream = client
        .builds()
        .log_stream(id, |e| out.progress(reconnect_notice(e)))
        .await
        .unwrap_or_else(|e| out.fail(e));
    pin_mut!(stream);
    let mut filter = StreamingTerminalEscapeSequenceFilter::new(stdout_filter_mode());
    let mut failure = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(text) => print_log(&text, &mut filter, out),
            Err(e) => failure = Some(e),
        }
    }
    out.write_unfinished_last_line_and_flush(&mut filter);
    if let Some(e) = failure {
        out.fail(e);
    }
}
