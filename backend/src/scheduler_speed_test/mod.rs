/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod evaluation;
mod measurement;
mod server;
mod workers;
mod workload;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use gradient_util::telemetry::metric::{GRAPH_TRANSACTION_MS, GRAPH_WRITER_MESSAGES_RECEIVED};

    use super::evaluation::{
        count_completed_derivation_builds, report_evaluation, wait_for_evaluation_finished,
    };
    use super::measurement::{
        PhaseOffsets, RunCounts, SpeedTestMeasurements, build_graph_measurement,
        read_database_counters, read_statement_snapshot, steady_build_rate, sum_sample_count,
        top_statements, write_measurements_json,
    };
    use super::server::{SIMULATED_WORKER_COUNT, SpeedTestServer};
    use super::workers::{BUILD_DURATION, SimulatedBuildWorkers};
    use super::workload::{
        SPEED_CHECK_GRAPH_PARAMETERS, TestGraphShape, make_synthetic_derivation_graph,
        optimal_phase_wall_time,
    };

    const TINY_TEST_GRAPH_SHAPE: TestGraphShape = TestGraphShape {
        chain_derivation_count: 4,
        wide_layer_count: 2,
        derivation_count: 12,
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn tiny_graph_speed_run_completes() {
        let server = SpeedTestServer::start().await.unwrap();
        let graph = make_synthetic_derivation_graph(1, &TINY_TEST_GRAPH_SHAPE);
        let workers =
            SimulatedBuildWorkers::connect(&server, 1, 4, Arc::new(graph.output_nars.clone()))
                .await
                .unwrap();
        let give_up_at = Instant::now() + Duration::from_secs(60);
        let eval = report_evaluation(&server, &graph, give_up_at)
            .await
            .unwrap();
        wait_for_evaluation_finished(
            &server,
            eval.evaluation,
            give_up_at,
            workers.wait_for_first_failure(),
        )
        .await
        .unwrap();
        assert_eq!(workers.completion_times().len(), 12);
        assert_eq!(workers.first_assigned_times().len(), 12);
        assert_eq!(
            count_completed_derivation_builds(&server, eval.evaluation)
                .await
                .unwrap(),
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
        let graph = make_synthetic_derivation_graph(1, &TINY_TEST_GRAPH_SHAPE);
        let give_up_at = Instant::now() + Duration::from_secs(20);
        let eval = report_evaluation(&server, &graph, give_up_at)
            .await
            .unwrap();
        let err = wait_for_evaluation_finished(
            &server,
            eval.evaluation,
            give_up_at,
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("Queued"), "{err:#}");
        assert!(Instant::now() < give_up_at + Duration::from_secs(5));
        server.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_build_job_fails_the_run_at_once_and_names_the_job() {
        let server = SpeedTestServer::start().await.unwrap();
        let graph = make_synthetic_derivation_graph(1, &TINY_TEST_GRAPH_SHAPE);
        let workers = SimulatedBuildWorkers::connect(&server, 1, 4, Arc::new(HashMap::new()))
            .await
            .unwrap();
        let give_up_at = Instant::now() + Duration::from_secs(60);
        let eval = report_evaluation(&server, &graph, give_up_at)
            .await
            .unwrap();
        let started = Instant::now();
        let err = wait_for_evaluation_finished(
            &server,
            eval.evaluation,
            give_up_at,
            workers.wait_for_first_failure(),
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(20), "{err:#}");
        let message = format!("{err:#}");
        assert!(message.contains("the simulated build job"), "{message}");
        assert!(message.contains("no NAR for the output"), "{message}");
        workers.stop().await;
        server.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "scheduler speed check, run by the unittest derivation"]
    async fn measure_full_scheduler_speed() {
        const SLOTS_PER_WORKER: u32 = 128;
        let server = SpeedTestServer::start().await.unwrap();
        let graph = make_synthetic_derivation_graph(20261211, &SPEED_CHECK_GRAPH_PARAMETERS);
        let dependencies = graph.dependency_indexes();
        let graph_measurement = build_graph_measurement(&graph, &dependencies);
        let optimal_wall_ms = optimal_phase_wall_time(
            &dependencies,
            graph.chain_derivation_count,
            SIMULATED_WORKER_COUNT * usize::try_from(SLOTS_PER_WORKER).unwrap(),
            BUILD_DURATION,
        );
        let workers = SimulatedBuildWorkers::connect(
            &server,
            SIMULATED_WORKER_COUNT,
            SLOTS_PER_WORKER,
            Arc::new(graph.output_nars.clone()),
        )
        .await
        .unwrap();
        let statements_before = read_statement_snapshot(&server).await.unwrap();
        let counters_before = read_database_counters(&server).await.unwrap();
        let messages_before = sum_sample_count(GRAPH_WRITER_MESSAGES_RECEIVED);
        let writer_transactions_before = sum_sample_count(GRAPH_TRANSACTION_MS);

        let give_up_at = Instant::now() + Duration::from_secs(15 * 60);
        let eval = report_evaluation(&server, &graph, give_up_at)
            .await
            .unwrap();
        let analyze_started_at = Instant::now();
        server
            .counting_connection
            .analyze_all_tables()
            .await
            .unwrap();
        let analyze_ms = analyze_started_at.elapsed().as_millis();
        let finished_at = wait_for_evaluation_finished(
            &server,
            eval.evaluation,
            give_up_at,
            workers.wait_for_first_failure(),
        )
        .await
        .unwrap();

        let counters_after = read_database_counters(&server).await.unwrap();
        let top_statements = top_statements(&server, &statements_before).await.unwrap();
        let messages_after = sum_sample_count(GRAPH_WRITER_MESSAGES_RECEIVED);
        let writer_transactions_after = sum_sample_count(GRAPH_TRANSACTION_MS);
        let builds = count_completed_derivation_builds(&server, eval.evaluation)
            .await
            .unwrap();
        let completions = workers.completion_times();
        let first_assignment = workers.first_assignment().expect("a build was assigned");
        let assigned = workers.first_assigned_times();
        let first_wide_assignment = graph.derivations[graph.chain_derivation_count..]
            .iter()
            .filter_map(|derivation| assigned.get(&derivation.drv_path))
            .min()
            .copied()
            .expect("a wide-phase build was assigned");
        let last_completion = *completions.iter().max().expect("a build completed");
        let frames = workers.stop().await;

        let since_claim = |at: Instant| at.duration_since(eval.claimed_at).as_millis();
        let measurements = SpeedTestMeasurements {
            derivations: graph.derivations.len(),
            builds: usize::try_from(builds).unwrap(),
            workers: SIMULATED_WORKER_COUNT,
            slots_per_worker: SLOTS_PER_WORKER,
            wall_ms: since_claim(finished_at),
            simulated_build_duration_ms: BUILD_DURATION.as_millis(),
            analyze_ms,
            phases_ms: PhaseOffsets {
                eval_reported: since_claim(eval.reported_at),
                first_assignment: since_claim(first_assignment),
                first_wide_assignment: since_claim(first_wide_assignment),
                last_completion: since_claim(last_completion),
                evaluation_finished: since_claim(finished_at),
            },
            optimal_wall_ms,
            graph_measurement,
            steady_builds_per_second: steady_build_rate(&completions),
            counts: RunCounts {
                transactions: counters_after.transactions - counters_before.transactions,
                statements: counters_after.statements - counters_before.statements,
                writer_messages: messages_after - messages_before,
                writer_transactions: writer_transactions_after - writer_transactions_before,
                frames_to_server: frames.to_server + eval.frames.to_server,
                frames_from_server: frames.from_server + eval.frames.from_server,
            },
            top_statements,
        };
        write_measurements_json(&measurements).unwrap();
        server.stop().await;
    }
}
