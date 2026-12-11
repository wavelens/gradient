/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod evaluation;
mod server;
mod workers;
mod workload;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::evaluation::{report_evaluation, wait_for_evaluation_finished};
    use super::server::SpeedTestServer;
    use super::workers::SimulatedBuildWorkers;
    use super::workload::make_synthetic_derivation_graph;

    async fn count(server: &SpeedTestServer, sql: &str) -> u64 {
        let counted = server
            .db
            .texts(&format!("SELECT ({sql})::text"))
            .await
            .remove(0);
        counted.parse().expect("a count")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tiny_graph_speed_run_completes() {
        let server = SpeedTestServer::start().await.unwrap();
        let graph = make_synthetic_derivation_graph(1, 12);
        let workers =
            SimulatedBuildWorkers::connect(&server, 1, 4, Arc::new(graph.output_nars.clone()))
                .await
                .unwrap();
        let eval = report_evaluation(&server, &graph).await.unwrap();
        wait_for_evaluation_finished(&server, eval.evaluation, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(workers.completion_times().len(), 12);
        assert!(workers.first_assignment().is_some());
        assert_eq!(
            count(
                &server,
                "SELECT count(*) FROM derivation_build WHERE status = 3"
            )
            .await,
            12
        );
        let frames = workers.stop().await;
        assert!(frames.to_server > 0 && frames.from_server > 0);
        assert!(eval.frames.to_server > 0);
        assert!(eval.reported_at >= eval.claimed_at);
        server.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_that_never_finishes_fails_within_its_deadline() {
        let server = SpeedTestServer::start().await.unwrap();
        let graph = make_synthetic_derivation_graph(1, 12);
        let eval = report_evaluation(&server, &graph).await.unwrap();
        let err = wait_for_evaluation_finished(&server, eval.evaluation, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Queued"), "{err:#}");
        server.stop().await;
    }
}
