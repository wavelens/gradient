/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use gradient_db::WorkerDb;
use gradient_db::caches::upstream::{UpstreamAccum, UpstreamEndpoint};
use gradient_db::status::EvaluationWarning;
use gradient_graph::UpstreamHit;
use gradient_types::*;
use tokio::sync::Semaphore;
use tracing::warn;

const UPSTREAM_WINDOW_MINUTES: i64 = 60;

#[derive(Debug, Default)]
pub struct ProbeAnswer {
    pub hits: HashMap<String, UpstreamHit>,
    pub unanswered: HashSet<String>,
}

impl ProbeAnswer {
    pub(crate) fn unanswered_for(to_probe: &[StorePath]) -> Self {
        Self {
            hits: HashMap::new(),
            unanswered: to_probe.iter().map(|p| p.hash().to_owned()).collect(),
        }
    }
}

pub(crate) struct EvaluationUpstreams {
    evaluation: EvaluationId,
    endpoints: Vec<UpstreamEndpoint>,
    mapper: Option<StorePathMapper>,
    url_by_upstream_id: HashMap<CacheUpstreamId, String>,
    metrics_by_url: HashMap<String, UpstreamAccum>,
}

impl EvaluationUpstreams {
    pub(crate) async fn load(
        db: &WorkerDb,
        mapping: &Arc<dyn StorePathMapping>,
        evaluation: &MEvaluation,
    ) -> Option<Self> {
        let project_id = crate::loops::project_id_for_eval(db, evaluation).await?;
        let endpoints = match gradient_db::caches::upstream::upstream_endpoints_for_project(
            db,
            project_id,
            UPSTREAM_WINDOW_MINUTES,
        )
        .await
        {
            Ok(endpoints) => endpoints,
            Err(e) => {
                warn!(error = %e, evaluation = %evaluation.id, "upstream probe: could not read the upstream caches; asking again later");
                return None;
            }
        };
        let mapper = if endpoints.is_empty() {
            None
        } else {
            match StorePathMapper::for_project(Arc::clone(mapping), project_id).await {
                Ok(mapper) => Some(mapper),
                Err(e) => {
                    warn!(error = %e, evaluation = %evaluation.id, "upstream probe: the project's store paths cannot be mapped; asking again later");
                    return None;
                }
            }
        };
        let url_by_upstream_id = endpoints
            .iter()
            .map(|e| (e.id, e.url.to_string()))
            .collect();

        Some(Self {
            evaluation: evaluation.id,
            endpoints,
            mapper,
            url_by_upstream_id,
            metrics_by_url: HashMap::new(),
        })
    }

    /// This is the only function here leaving the process. Probing is running in its own loop for
    /// that reason, never on a graph path.
    pub(crate) async fn probe(
        &mut self,
        db: &WorkerDb,
        http: &gradient_util::http::HttpClientForUserSuppliedUrls,
        upstream_query: &Arc<Semaphore>,
        to_probe: Vec<StorePath>,
    ) -> ProbeAnswer {
        let Some(mapper) = self.mapper.clone() else {
            return ProbeAnswer::default();
        };
        if to_probe.is_empty() {
            return ProbeAnswer::default();
        }

        let batch = gradient_core::upstream::probe_batch(
            http,
            self.endpoints.clone(),
            Arc::clone(upstream_query),
            mapper,
            to_probe,
        )
        .await;
        warn_unanswered(
            db,
            self.evaluation,
            &batch.unanswered,
            &self.url_by_upstream_id,
        )
        .await;

        // The same URL under different upstream ids is folding into one metric series (#417).
        for (id, accum) in &batch.stats {
            if let Some(url) = self.url_by_upstream_id.get(id) {
                self.metrics_by_url
                    .entry(url.clone())
                    .or_default()
                    .merge(accum);
            }
        }

        let mut answer = ProbeAnswer {
            hits: HashMap::new(),
            unanswered: batch.unanswered.into_keys().collect(),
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

    pub(crate) async fn flush_metrics(self, db: &WorkerDb) {
        if self.metrics_by_url.is_empty() {
            return;
        }
        let bucket = {
            use chrono::Timelike as _;
            let now = gradient_types::now();
            now.with_second(0)
                .and_then(|t: chrono::NaiveDateTime| t.with_nanosecond(0))
                .unwrap_or(now)
        };
        if let Err(e) =
            gradient_db::caches::upstream::upsert_upstream_metrics(db, bucket, &self.metrics_by_url)
                .await
        {
            warn!(error = %e, "failed to flush upstream metrics");
        }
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
