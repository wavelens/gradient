/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::evaluation_rows::{load_evaluation_rows, load_project_name};
use crate::context::CiContext;
use anyhow::{Context, Result};
use gradient_db::lookup::by_id;
use gradient_types::events::names::RELEASE_COLLECTION_FINISHED;
use gradient_types::events::release::CollectionFinished;
use gradient_types::input::vec_to_hex;
use gradient_types::{EEvaluation, EProduct, ETask, EvaluationId};
use serde_json::Value as JsonValue;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct EventSummary {
    pub(crate) event: String,
    pub(crate) id: String,
    pub(crate) status: String,
    pub(crate) time: String,
    pub(crate) project: Option<String>,
    pub(crate) task: Option<String>,
    pub(crate) commit: Option<String>,
    pub(crate) derivation: Option<String>,
    pub(crate) link: Option<String>,
    pub(crate) sentence: Option<String>,
}

impl EventSummary {
    pub(crate) async fn resolve(
        ctx: &CiContext,
        event: &str,
        envelope: &JsonValue,
    ) -> Result<Self> {
        let content = envelope.get("content").unwrap_or(&JsonValue::Null);
        let text = |k: &str| {
            content
                .get(k)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        };
        let mut summary = Self {
            event: event.to_owned(),
            id: text("build_id")
                .or_else(|| text("evaluation_id"))
                .or_else(|| text("id"))
                .unwrap_or_default(),
            status: status_of(event),
            time: envelope
                .get("at")
                .and_then(JsonValue::as_str)
                .unwrap_or_default()
                .to_owned(),
            derivation: text("derivation_path").map(|p| derivation_name(&p)),
            ..Default::default()
        };

        match text("evaluation_id") {
            Some(id) => {
                let id: EvaluationId = id.parse().context("invalid evaluation_id")?;
                summary.fill_from_evaluation(ctx, id).await?;
            }
            None => {
                summary.project = text("project");
                summary.task = text("task");
                summary.commit = text("sha").map(|s| short_sha(&s));
                summary.link = text("link");
            }
        }
        if event == RELEASE_COLLECTION_FINISHED
            && let Ok(finished) = serde_json::from_value(content.clone())
        {
            summary.fill_from_collection_finished(ctx, finished).await?;
        }

        Ok(summary)
    }

    async fn fill_from_collection_finished(
        &mut self,
        ctx: &CiContext,
        finished: CollectionFinished,
    ) -> Result<()> {
        let db = &ctx.db.worker_db;
        let product = by_id::<EProduct, _>(db, finished.product)
            .await
            .context("load product")?;
        let task = by_id::<ETask, _>(db, finished.task)
            .await
            .context("load task")?;
        let names = [product.map(|product| product.name), finished.version];
        let release = names.into_iter().flatten().collect::<Vec<_>>().join(" ");
        let result = match (&finished.error, finished.failed, finished.open_questions) {
            (Some(error), _, _) => format!("failed: {error}"),
            (None, true, _) => "failed".to_owned(),
            (None, false, 1) => "is ready: 1 open question".to_owned(),
            (None, false, count) => format!("is ready: {count} open questions"),
        };
        let is_incomplete =
            !finished.failed && finished.open_questions == 0 && !finished.all_packages_known;
        let note = match (finished.open_questions_can_change, is_incomplete) {
            (true, _) => {
                ". The number can still change. The server couldn't read a lock file yet, \
                 or the reader of a lock file took too long"
            }
            (false, true) => {
                ". The SBOM is incomplete because at least one store path of the release \
                 has no known package"
            }
            (false, false) => "",
        };
        self.sentence = Some(format!("SBOM of {release} {result}{note}"));
        self.id = finished.release.to_string();
        self.status = if finished.failed { "failed" } else { "ready" }.to_owned();
        self.project = load_project_name(ctx, finished.project).await;
        self.task = task.map(|task| task.name);
        Ok(())
    }

    async fn fill_from_evaluation(&mut self, ctx: &CiContext, id: EvaluationId) -> Result<()> {
        let Some(evaluation) = by_id::<EEvaluation, _>(&ctx.db.worker_db, id)
            .await
            .context("load evaluation")?
        else {
            return Ok(());
        };

        if evaluation.task.is_none() {
            return Ok(());
        }

        let rows = load_evaluation_rows(ctx, &evaluation).await?;
        let project_name = load_project_name(ctx, rows.task.project).await;
        self.task = Some(rows.task.name);
        self.commit = Some(short_sha(&vec_to_hex(&rows.commit.hash)));
        self.link = project_name.as_ref().map(|project| {
            gradient_types::frontend_page_urls::evaluation(
                &ctx.db.config.server.frontend_url,
                project,
                evaluation.id,
            )
        });
        self.project = project_name;
        Ok(())
    }

    fn headline(&self, escape: fn(&str) -> String) -> String {
        if let Some(sentence) = &self.sentence {
            return escape(sentence);
        }
        let mut line = match (&self.project, &self.task) {
            (Some(p), Some(t)) => format!("{}/{}", escape(p), escape(t)),
            (None, Some(t)) => escape(t),
            _ => escape(&self.event),
        };
        if let Some(d) = &self.derivation {
            line.push_str(&format!(": {}", escape(d)));
        }

        line.push_str(&format!(" {}", self.status));
        if let Some(c) = &self.commit {
            line.push_str(&format!(" on {}", escape(c)));
        }

        line
    }

    fn link_text(&self) -> &'static str {
        match self.event.as_str() {
            RELEASE_COLLECTION_FINISHED => "Open release",
            _ => "View evaluation",
        }
    }

    pub(crate) fn plain(&self) -> String {
        let line = self.headline(str::to_owned);
        match &self.link {
            Some(link) => format!("{line}\n{link}"),
            None => line,
        }
    }

    pub(crate) fn html(&self) -> String {
        let line = self.headline(escape_html);
        match &self.link {
            Some(link) => format!(
                "{line}<br><a href=\"{}\">{}</a>",
                escape_html(link),
                self.link_text()
            ),
            None => line,
        }
    }

    pub(crate) fn slack(&self) -> String {
        let line = self.headline(escape_slack);
        match &self.link {
            Some(link) => format!("{line} <{}|{}>", escape_slack(link), self.link_text()),
            None => line,
        }
    }

    pub(crate) fn mail_body(&self) -> String {
        format!(
            "{}\n\nEvent: {}\nTime: {}\nLink: {}\n",
            self.headline(str::to_owned),
            self.event,
            self.time,
            self.link.as_deref().unwrap_or(""),
        )
    }

    pub(crate) fn subject(&self, template: Option<&str>) -> String {
        if let (None, Some(sentence)) = (template, &self.sentence) {
            return format!("[Gradient] {sentence}");
        }
        template
            .unwrap_or("[Gradient] {event}: {task}")
            .replace("{event}", &self.event)
            .replace("{task}", self.task.as_deref().unwrap_or(""))
            .replace("{project}", self.project.as_deref().unwrap_or(""))
            .replace("{id}", &self.id)
            .replace("{status}", &self.status)
    }
}

fn status_of(event: &str) -> String {
    event
        .rsplit_once('.')
        .map_or(event, |(_, s)| s)
        .replace('_', " ")
}

fn escape_slack(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub(crate) fn escape_html(s: &str) -> String {
    escape_slack(s).replace('"', "&quot;")
}

fn derivation_name(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    let name = base.split_once('-').map_or(base, |(_, n)| n);
    name.trim_end_matches(".drv").to_owned()
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}
