/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::commands::logstream::reconnect_notice;
use crate::commands::poll_evaluation_until_finished::print_status_changes_and_exit;
use crate::error::CliError;
use crate::input::{client_from_config, evaluation_uuid_from_reference, is_interactive};
use crate::output::Output;
use crate::tui::watch::{Dashboard, WatchEvent, eval_is_terminal};
use connector::evals::EvalsApi;
use connector::task_evaluation_build_reference_parser::TaskOrEvaluationReference;
use connector::{Client, ConnectorError};
use futures::future::OptionFuture;
use futures::{StreamExt, pin_mut};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{MissedTickBehavior, interval};

const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const RECHECK_INTERVAL: Duration = Duration::from_secs(15);

pub async fn handle_watch(reference: &TaskOrEvaluationReference, out: Output) {
    let client = client_from_config(out);
    let eval_id = evaluation_uuid_from_reference(&client, reference, out).await;

    if let Err(e) = client.evals().get(&eval_id).await {
        out.fail(e);
    }

    if !is_interactive(out) {
        print_status_changes_and_exit(&client, &eval_id, None, out).await;
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<WatchEvent>();
    tokio::spawn(poll_metadata(client.clone(), eval_id.clone(), tx.clone()));
    tokio::spawn(stream_logs(client.clone(), eval_id.clone(), tx));

    crate::tui::run(Dashboard::new(eval_id, rx))
        .unwrap_or_else(|e| out.fail(CliError::TerminalUi(e)));
}

async fn poll_metadata(client: Client, eval_id: String, tx: UnboundedSender<WatchEvent>) {
    let evals = client.evals();
    let mut events = evals.live(&eval_id).await.ok().map(Box::pin);
    let mut changed = true;
    let mut refresh = interval(REFRESH_INTERVAL);
    let mut recheck = interval(RECHECK_INTERVAL);
    refresh.set_missed_tick_behavior(MissedTickBehavior::Delay);
    while !tx.is_closed() {
        tokio::select! {
            Some(event) = OptionFuture::from(events.as_mut().map(StreamExt::next)) => match event {
                Some(Ok(event)) => changed |= !event.event.ends_with(".activity"),
                Some(Err(_)) | None => events = None,
            },
            _ = refresh.tick(), if changed => match read_and_send(&evals, &eval_id, &tx).await {
                Ok(true) => return,
                Ok(false) => changed = false,
                Err(e) if e.is_transient() => {}
                Err(e) => {
                    let _ = tx.send(WatchEvent::ReadFailed(e.to_string()));
                    return;
                }
            },
            _ = recheck.tick() => {
                changed = true;
                if events.is_none() {
                    events = evals.live(&eval_id).await.ok().map(Box::pin);
                }
            }
        }
    }
}

async fn read_and_send(
    evals: &EvalsApi<'_>,
    eval_id: &str,
    tx: &UnboundedSender<WatchEvent>,
) -> Result<bool, ConnectorError> {
    let eval = evals.get(eval_id).await?;
    let terminal = eval_is_terminal(eval.status);
    let _ = tx.send(WatchEvent::Eval(Box::new(eval)));
    let _ = tx.send(WatchEvent::Builds(evals.builds(eval_id).await?.builds));
    for message in evals.messages(eval_id).await? {
        let _ = tx.send(WatchEvent::Message(message));
    }
    Ok(terminal)
}

async fn stream_logs(client: Client, eval_id: String, tx: UnboundedSender<WatchEvent>) {
    let notices = tx.clone();
    let evals = client.evals();
    let stream = evals
        .stream_builds(&eval_id, move |e| {
            let _ = notices.send(WatchEvent::Log(format!("{}\n", reconnect_notice(e))));
        })
        .await;
    let stream = match stream {
        Ok(stream) => stream,
        Err(e) => {
            let _ = tx.send(WatchEvent::ReadFailed(e.to_string()));
            return;
        }
    };
    pin_mut!(stream);
    while let Some(item) = stream.next().await {
        let event = match item {
            Ok(text) => WatchEvent::Log(text),
            Err(e) => WatchEvent::ReadFailed(e.to_string()),
        };
        if tx.send(event).is_err() {
            break;
        }
    }
}
