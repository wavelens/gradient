/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use gradient_core::upstream::UpstreamQueryLimits;
use gradient_db::WorkerDb;
use gradient_db::caches::upstream::UpstreamAccum;
use gradient_db::status::EvaluationWarning;
use gradient_graph::UpstreamHit;
use gradient_types::*;
use tracing::warn;

const UPSTREAM_WINDOW_MINUTES: i64 = 60;

#[derive(Debug, Default)]
pub struct ProbeAnswer {
    pub hits: HashMap<String, UpstreamHit>,
    pub unanswered: HashMap<String, Vec<CacheUpstreamId>>,
}

impl ProbeAnswer {
    pub(crate) fn unanswered_for(to_probe: &[StorePath]) -> Self {
        Self {
            hits: HashMap::new(),
            unanswered: to_probe
                .iter()
                .map(|p| (p.hash().to_owned(), Vec::new()))
                .collect(),
        }
    }
}

pub(crate) struct EvaluationUpstreams {
    evaluation: EvaluationId,
    project: ProjectId,
    mapper: Option<StorePathMapper>,
}

impl EvaluationUpstreams {
    pub(crate) async fn load(db: &WorkerDb, evaluation: &MEvaluation) -> Option<Self> {
        Some(Self {
            evaluation: evaluation.id,
            project: crate::loops::project_id_for_eval(db, evaluation).await?,
            mapper: None,
        })
    }

    /// This is the only function here leaving the process. Probing is running in its own loop for
    /// that reason, never on a graph path.
    pub(crate) async fn probe(
        &mut self,
        db: &WorkerDb,
        mapping: &Arc<dyn StorePathMapping>,
        http: &gradient_util::http::HttpClientForUserSuppliedUrls,
        upstream_query: &Arc<UpstreamQueryLimits>,
        to_probe: Vec<StorePath>,
    ) -> ProbeAnswer {
        if to_probe.is_empty() {
            return ProbeAnswer::default();
        }

        let mut endpoints = match gradient_db::caches::upstream::upstream_endpoints_for_project(
            db,
            self.project,
            UPSTREAM_WINDOW_MINUTES,
        )
        .await
        {
            Ok(endpoints) => endpoints,
            Err(e) => {
                warn!(error = %e, evaluation = %self.evaluation, "upstream probe: could not read the upstream caches; asking again later");
                return ProbeAnswer::unanswered_for(&to_probe);
            }
        };
        if endpoints.is_empty() {
            return ProbeAnswer::default();
        }
        gradient_core::upstream_source::refresh_stale_upstream_cache_info(db, http, &mut endpoints)
            .await;

        let mapper = match self.mapper.clone() {
            Some(mapper) => mapper,
            None => match StorePathMapper::for_project(Arc::clone(mapping), self.project).await {
                Ok(mapper) => self.mapper.insert(mapper).clone(),
                Err(e) => {
                    warn!(error = %e, evaluation = %self.evaluation, "upstream probe: the project's store paths cannot be mapped; asking again later");
                    return ProbeAnswer::unanswered_for(&to_probe);
                }
            },
        };
        let url_by_upstream_id: HashMap<CacheUpstreamId, String> = endpoints
            .iter()
            .map(|e| (e.id, e.url.to_string()))
            .collect();

        let batch = gradient_core::upstream::probe_batch_cached(
            db,
            http,
            endpoints,
            Arc::clone(upstream_query),
            mapper,
            to_probe,
        )
        .await;
        warn_unanswered(db, self.evaluation, &batch.unanswered, &url_by_upstream_id).await;

        // The same URL under different upstream ids is folding into one metric series (#417).
        let mut metrics_by_url: HashMap<String, UpstreamAccum> = HashMap::new();
        for (id, accum) in &batch.stats {
            if let Some(url) = url_by_upstream_id.get(id) {
                metrics_by_url.entry(url.clone()).or_default().merge(accum);
            }
        }
        if !metrics_by_url.is_empty() {
            let bucket = {
                use chrono::Timelike as _;
                let now = gradient_types::now();
                now.with_second(0)
                    .and_then(|t: chrono::NaiveDateTime| t.with_nanosecond(0))
                    .unwrap_or(now)
            };
            if let Err(e) =
                gradient_db::caches::upstream::upsert_upstream_metrics(db, bucket, &metrics_by_url)
                    .await
            {
                warn!(error = %e, "failed to flush upstream metrics");
            }
        }

        let mut answer = ProbeAnswer {
            hits: HashMap::new(),
            unanswered: batch.unanswered,
        };
        for (hash, found) in batch.found {
            let cp = found.path;
            answer.hits.insert(
                hash,
                UpstreamHit {
                    url: cp
                        .url
                        .as_ref()
                        .map(|url| url.as_full_url_with_access_credential_query().to_owned()),
                    verified_by: Some(found.verified_by),
                    nar_hash: cp.nar_hash.clone(),
                    file_hash: cp.file_hash.clone(),
                    file_size: cp.file_size.map(|v| v as i64),
                    nar_size: cp.nar_size.map(|v| v as i64),
                    references: cp.references.as_ref().map(|r| r.join(" ")),
                    deriver: cp.deriver.clone(),
                    ca: cp.ca.clone(),
                },
            );
        }

        answer
    }
}

async fn warn_unanswered(
    db: &WorkerDb,
    evaluation: EvaluationId,
    unanswered: &HashMap<String, Vec<CacheUpstreamId>>,
    url_by_upstream_id: &HashMap<CacheUpstreamId, String>,
) {
    let urls: BTreeSet<&str> = unanswered
        .values()
        .flatten()
        .filter_map(|id| url_by_upstream_id.get(id))
        .map(String::as_str)
        .collect();

    for url in urls {
        EvaluationWarning::UpstreamUnanswered { url }
            .report(db, evaluation)
            .await;
    }
}
