/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#[cfg(test)]
mod crash_recovery_tests;
mod evaluation;
mod fake_binary_cache;
mod measurement;
mod server;
mod server_heap_allocator;
mod workers;
mod workload;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use tokio::sync::watch;

    use gradient_util::telemetry::metric::{
        GRAPH_SAVEPOINT_COUNT, GRAPH_TRANSACTION_ATTEMPTS, GRAPH_TRANSACTION_MS,
        GRAPH_TRANSACTION_RETRIES, GRAPH_WRITER_MESSAGES_RECEIVED,
    };

    use super::evaluation::{
        count_completed_derivation_builds, report_evaluation, wait_for_evaluation_finished,
    };
    use super::measurement::{
        BusyWorkersDispatchResult, DatabaseCounters, HeapMeasurement, MostParentsMeasurement,
        PARENT_STILL_BLOCKED_ROWS_SQL, PhaseBoundarySnapshot, PhaseOffsets,
        RecordTransactionMeasurements, RunCounts, SpeedTestMeasurements, StageLatencyPercentiles,
        build_graph_measurement, capture_phase_boundary, chain_completion_gaps,
        connect_to_stats_database, derivation_with_most_parents, max_concurrent_builds,
        measure_statement_diffs, p50_p95_max, phase_timings_from_boundaries, read_counters_now,
        read_database_counters, read_statement_snapshot, record_most_parents_unblock,
        run_future_watch_phases, server_latency_percentiles, snapshot_deltas_by_label,
        steady_build_rate, sum_analyze_calls, sum_metrics_by_label_per_minute, sum_sample_count,
        summarize_cache_queries, test_binary_profile, top_statements_by_time_and_calls,
        wait_for_all_builds_probed, write_json_to_env_dir,
    };
    use super::server::SpeedTestServer;
    use super::server_heap_allocator::{HeapPeakSampler, net_heap_bytes};
    use super::workers::{
        BUILD_DURATION, CPU_REPORT_INTERVAL, CacheQueryRecorder, QueryPathSet,
        SimulatedBuildWorkers, WorkerTimings, output_path_nar,
    };
    use super::workload::{
        DependencyOutputs, SPEED_CHECK_GRAPH_PARAMETERS, SyntheticGraph, TestGraphShape,
        make_synthetic_derivation_graph, optimal_phase_wall_time,
    };

    const DEFAULT_SPEED_TEST_DEADLINE_SECS: u64 = 900;
    const DEFAULT_SPEED_TEST_WORKERS: usize = 16;
    const DEFAULT_SLOTS_PER_WORKER: u32 = 128;
    const DEFAULT_BUSY_WORKER_COUNT: usize = 32;
    const DEFAULT_BUSY_SLOTS_PER_WORKER: u32 = 4;
    const BUSY_CPU_PERCENT_PER_BUILD: f32 = 50.0;
    const MIN_WAITING_BUILDS: usize = 1000;
    const BUSY_WORKERS_WIDE_PHASE_MIN_CPU_REPORT_INTERVALS: usize = 3;

    struct WorkerSimulation {
        workers: usize,
        slots_per_worker: u32,
        cpu_percent_per_build: f32,
        hold_builds_until_cache_checked: bool,
    }

    impl WorkerSimulation {
        fn total_slots(&self) -> usize {
            self.workers * usize::try_from(self.slots_per_worker).unwrap()
        }
    }

    fn worker_simulation_from_env(
        default_workers: usize,
        default_slots_per_worker: u32,
        default_cpu_percent_per_build: f32,
    ) -> WorkerSimulation {
        WorkerSimulation {
            workers: read_env_number_or_default("SPEED_TEST_WORKERS", default_workers),
            slots_per_worker: read_env_number_or_default(
                "SPEED_TEST_SLOTS_PER_WORKER",
                default_slots_per_worker,
            ),
            cpu_percent_per_build: read_env_number_or_default(
                "SPEED_TEST_CPU_PERCENT_PER_BUILD",
                default_cpu_percent_per_build,
            ),
            hold_builds_until_cache_checked: false,
        }
    }

    // The defaults for the derivation count make at least 1,000 ready builds wait for slots
    // until the end of the steady phase (90% of completions).
    fn default_derivation_count(total_slots: usize) -> usize {
        1 + 10 * (MIN_WAITING_BUILDS + total_slots)
    }

    fn default_busy_workers_derivations(total_slots: usize) -> usize {
        let builds_per_slot_and_report =
            usize::try_from(CPU_REPORT_INTERVAL.as_millis() / BUILD_DURATION.as_millis()).unwrap();
        let at_half_the_optimal_rate = total_slots * builds_per_slot_and_report / 2;
        default_derivation_count(total_slots)
            .max(1 + BUSY_WORKERS_WIDE_PHASE_MIN_CPU_REPORT_INTERVALS * at_half_the_optimal_rate)
    }

    fn speed_test_deadline() -> Duration {
        Duration::from_secs(read_env_number_or_default(
            "SPEED_TEST_DEADLINE_SECS",
            DEFAULT_SPEED_TEST_DEADLINE_SECS,
        ))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "Read the size of the test graph and the run deadline from variables of the test harness. Server options don't set these values."
    )]
    fn read_env_number_or_default<T: std::str::FromStr>(name: &str, default: T) -> T {
        match std::env::var(name) {
            Ok(value) => value
                .parse()
                .unwrap_or_else(|_| panic!("{name} is not a number: {value}")),
            Err(_) => default,
        }
    }

    const TINY_TEST_GRAPH_SHAPE: TestGraphShape = TestGraphShape {
        chain_derivation_count: 4,
        wide_layer_count: 2,
        derivation_count: 12,
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn tiny_graph_speed_run_completes() {
        let server = SpeedTestServer::start(1).await.unwrap();
        let graph = make_synthetic_derivation_graph(1, &TINY_TEST_GRAPH_SHAPE);
        let workers = SimulatedBuildWorkers::connect(
            &server,
            1,
            4,
            0.0,
            &watch::channel(true).1,
            output_path_nar,
            cache_queries_for(&graph),
        )
        .await
        .unwrap();
        let give_up_at = Instant::now() + Duration::from_secs(60);
        let without_database_counters = async || Ok(DatabaseCounters::default());
        let started = capture_phase_boundary(Instant::now(), &without_database_counters)
            .await
            .unwrap();
        let ((eval, finished_at), observation) = run_future_watch_phases(
            &workers,
            graph.chain_derivation_count,
            &without_database_counters,
            async {
                let eval = report_evaluation(&server, &graph, give_up_at)
                    .await
                    .unwrap();
                let finished_at = wait_for_evaluation_finished(
                    &server,
                    eval.evaluation,
                    give_up_at,
                    workers.wait_for_first_failure(),
                )
                .await
                .unwrap();
                (eval, finished_at)
            },
        )
        .await
        .unwrap();
        let finished = capture_phase_boundary(finished_at, &without_database_counters)
            .await
            .unwrap();
        let phases = phase_timings_from_boundaries(
            &started,
            &observation,
            &finished,
            &workers.completion_times(),
        )
        .unwrap();
        assert!(phases.wide.completed_builds > 0);
        assert!(
            phases
                .wide
                .writer_transaction_ms_by_message_kind
                .contains_key("build_output")
        );
        assert!(phases.wide.pass_ms_by_part.contains_key("kick"));
        assert_eq!(workers.completion_times().len(), 12);
        assert_eq!(workers.first_assigned_times().len(), 12);
        let cache_queries = summarize_cache_queries(&workers.cache_queries().take_records());
        let direct = &cache_queries[&QueryPathSet::DirectInputs];
        assert_eq!(direct.failed_queries, 0);
        assert_eq!(direct.found_paths, direct.paths);
        assert!(server.upstream_cache.counts().request_count > 0);
        assert_eq!(
            count_completed_derivation_builds(&server.db.connection(), eval.evaluation)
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
        let server = SpeedTestServer::start(1).await.unwrap();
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
        let server = SpeedTestServer::start(1).await.unwrap();
        let graph = make_synthetic_derivation_graph(1, &TINY_TEST_GRAPH_SHAPE);
        let workers = SimulatedBuildWorkers::connect(
            &server,
            1,
            4,
            0.0,
            &watch::channel(true).1,
            |_| None,
            cache_queries_for(&graph),
        )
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
        let shape = TestGraphShape {
            derivation_count: read_env_number_or_default(
                "SPEED_TEST_DERIVATIONS",
                SPEED_CHECK_GRAPH_PARAMETERS.derivation_count,
            ),
            ..SPEED_CHECK_GRAPH_PARAMETERS
        };
        let simulation =
            worker_simulation_from_env(DEFAULT_SPEED_TEST_WORKERS, DEFAULT_SLOTS_PER_WORKER, 0.0);
        let server = SpeedTestServer::start(simulation.workers).await.unwrap();
        let graph = make_synthetic_derivation_graph(20261211, &shape);
        let (measurements, _) =
            run_speed_test(&server, &graph, &simulation, speed_test_deadline()).await;
        write_json_to_env_dir("measurements.json", &measurements).unwrap();
        server.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "scheduler speed check, run by the unittest derivation"]
    async fn measure_dispatch_to_busy_workers() {
        let simulation = WorkerSimulation {
            hold_builds_until_cache_checked: true,
            ..worker_simulation_from_env(
                DEFAULT_BUSY_WORKER_COUNT,
                DEFAULT_BUSY_SLOTS_PER_WORKER,
                BUSY_CPU_PERCENT_PER_BUILD,
            )
        };
        let shape = TestGraphShape {
            chain_derivation_count: 1,
            wide_layer_count: 1,
            derivation_count: read_env_number_or_default(
                "SPEED_TEST_BUSY_DERIVATIONS",
                default_busy_workers_derivations(simulation.total_slots()),
            ),
        };
        let server = SpeedTestServer::start(simulation.workers).await.unwrap();
        let graph = make_synthetic_derivation_graph(20261216, &shape);
        let (measurements, worker_timings) =
            run_speed_test(&server, &graph, &simulation, speed_test_deadline()).await;
        let result = BusyWorkersDispatchResult::new(
            measurements,
            simulation.cpu_percent_per_build,
            &worker_timings,
        );
        write_json_to_env_dir("busy_workers_dispatch.json", &result).unwrap();
        server.stop().await;
    }

    fn cache_queries_for(graph: &SyntheticGraph) -> Arc<CacheQueryRecorder> {
        Arc::new(CacheQueryRecorder::new(DependencyOutputs::from_graph(
            graph,
            graph.dependency_indexes(),
        )))
    }

    async fn run_speed_test(
        server: &SpeedTestServer,
        graph: &SyntheticGraph,
        simulation: &WorkerSimulation,
        deadline: Duration,
    ) -> (SpeedTestMeasurements, WorkerTimings) {
        let dependencies = graph.dependency_indexes();
        let graph_measurement = build_graph_measurement(graph, &dependencies);
        let optimal_wall_ms = optimal_phase_wall_time(
            &dependencies,
            graph.chain_derivation_count,
            simulation.total_slots(),
            BUILD_DURATION,
        );
        let (cache_check_sender, cache_check_done) =
            watch::channel(!simulation.hold_builds_until_cache_checked);
        let workers = SimulatedBuildWorkers::connect(
            server,
            simulation.workers,
            simulation.slots_per_worker,
            simulation.cpu_percent_per_build,
            &cache_check_done,
            output_path_nar,
            Arc::new(CacheQueryRecorder::new(DependencyOutputs::from_graph(
                graph,
                dependencies.clone(),
            ))),
        )
        .await
        .unwrap();
        let stats = connect_to_stats_database().await.unwrap();
        let read_counters =
            async || read_counters_now(&stats, server.db.name(), &server.counting_connection).await;
        let statements_before = read_statement_snapshot(server).await.unwrap();
        let counters_before = read_database_counters(server).await.unwrap();
        let messages_before = sum_sample_count(GRAPH_WRITER_MESSAGES_RECEIVED);
        let writer_transactions_before = sum_sample_count(GRAPH_TRANSACTION_ATTEMPTS);
        let retried_writer_transactions_before = sum_sample_count(GRAPH_TRANSACTION_RETRIES);
        let writer_savepoint_count_before = sum_sample_count(GRAPH_SAVEPOINT_COUNT);

        let heap_bytes_before_run = net_heap_bytes();
        let heap_peak_sampler = HeapPeakSampler::start();
        let give_up_at = Instant::now() + deadline;
        let started = capture_phase_boundary(Instant::now(), &read_counters)
            .await
            .unwrap();
        let (widest, parent_count) = derivation_with_most_parents(&dependencies);
        let (widest_hash, _) = graph.derivations[widest]
            .drv_path
            .trim_start_matches("/nix/store/")
            .split_once('-')
            .expect("a store path");
        let run_finished = AtomicBool::new(false);
        let (watched, unblock_measurements, cache_check) = tokio::join!(
            async {
                let watched = run_future_watch_phases(
                    &workers,
                    graph.chain_derivation_count,
                    &read_counters,
                    async {
                        let eval = report_evaluation(server, graph, give_up_at).await.unwrap();
                        let finished_at = wait_for_evaluation_finished(
                            server,
                            eval.evaluation,
                            give_up_at,
                            workers.wait_for_first_failure(),
                        )
                        .await
                        .unwrap();
                        (eval, finished_at)
                    },
                )
                .await;
                run_finished.store(true, Ordering::Relaxed);
                watched
            },
            record_most_parents_unblock(
                &server.counting_connection,
                widest_hash,
                parent_count,
                &run_finished,
            ),
            async {
                if simulation.hold_builds_until_cache_checked {
                    wait_for_all_builds_probed(
                        server,
                        graph.derivations.len(),
                        give_up_at,
                        &cache_check_sender,
                    )
                    .await
                } else {
                    Ok(())
                }
            },
        );
        cache_check.unwrap();
        let ((eval, finished_at), observation) = watched.unwrap();
        let peak_server_heap_bytes = heap_peak_sampler.stop();
        let metrics_at_evaluation_end = sum_metrics_by_label_per_minute();

        let counters_after = read_database_counters(server).await.unwrap();
        let finished = PhaseBoundarySnapshot {
            happened_at: finished_at,
            metric_totals: metrics_at_evaluation_end,
            database_counters: counters_after,
        };
        let all_statements = measure_statement_diffs(server, &statements_before)
            .await
            .unwrap();
        let parent_still_blocked_rows: i64 = PARENT_STILL_BLOCKED_ROWS_SQL
            .scalar(&server.db.connection(), [], "n")
            .await
            .unwrap();
        let messages_after = sum_sample_count(GRAPH_WRITER_MESSAGES_RECEIVED);
        let writer_transactions_after = sum_sample_count(GRAPH_TRANSACTION_ATTEMPTS);
        let retried_writer_transactions_after = sum_sample_count(GRAPH_TRANSACTION_RETRIES);
        let writer_savepoint_count_after = sum_sample_count(GRAPH_SAVEPOINT_COUNT);
        let builds = count_completed_derivation_builds(&server.db.connection(), eval.evaluation)
            .await
            .unwrap();
        let completions = workers.completion_times();
        let completed_at = workers.completion_time_by_path();
        let first_assignment = workers.first_assignment().expect("a build was assigned");
        let assigned = workers.first_assigned_times();
        let first_wide_assignment = graph.derivations[graph.chain_derivation_count..]
            .iter()
            .filter_map(|derivation| assigned.get(&derivation.drv_path))
            .min()
            .copied()
            .expect("a wide-phase build was assigned");
        let last_completion = *completions.iter().max().expect("a build completed");
        let cache_query_records = workers.cache_queries().take_records();
        let max_cache_queries_in_flight = workers.cache_queries().max_in_flight();
        let worker_timings = workers.worker_timings();
        let frames = workers.stop().await;

        let started = PhaseBoundarySnapshot {
            happened_at: eval.claimed_at,
            ..started
        };
        let phase_measurements =
            phase_timings_from_boundaries(&started, &observation, &finished, &completions).unwrap();
        let last_record_finished_at = observation
            .last_derivation_record_transaction_finished_at
            .expect("the writer recorded the derivations");
        let build_completion_gaps = chain_completion_gaps(
            &graph.derivations[..graph.chain_derivation_count],
            &completed_at,
        );
        let gaps_ms = |before: Instant| {
            build_completion_gaps
                .iter()
                .filter(|(at, _)| *at <= before)
                .map(|(_, gap_ms)| *gap_ms)
                .collect::<Vec<f64>>()
        };
        let (dependency_finish_to_ready_percentiles_ms, ready_to_dispatched_percentiles_ms) =
            server_latency_percentiles(server, eval.evaluation)
                .await
                .unwrap();
        let record = snapshot_deltas_by_label(
            &started.metric_totals,
            &finished.metric_totals,
            GRAPH_TRANSACTION_MS,
        )
        .remove("record")
        .unwrap_or_default();

        let since_claim = |at: Instant| at.saturating_duration_since(eval.claimed_at).as_millis();
        let measurements = SpeedTestMeasurements {
            derivations: graph.derivations.len(),
            builds: usize::try_from(builds).unwrap(),
            workers: simulation.workers,
            slots_per_worker: simulation.slots_per_worker,
            cargo_profile: test_binary_profile(&std::env::current_exe().unwrap()),
            wall_ms: since_claim(finished_at),
            simulated_build_duration_ms: BUILD_DURATION.as_millis(),
            analyze_count: sum_analyze_calls(&all_statements),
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
                retried_writer_transactions: retried_writer_transactions_after
                    - retried_writer_transactions_before,
                writer_savepoint_count: writer_savepoint_count_after
                    - writer_savepoint_count_before,
                frames_to_server: frames.to_server + eval.frames.to_server,
                frames_from_server: frames.from_server + eval.frames.from_server,
            },
            top_statements: top_statements_by_time_and_calls(&all_statements),
            all_statements,
            phase_measurements,
            latency_percentiles: StageLatencyPercentiles {
                chain_build_interval_ms: p50_p95_max(&gaps_ms(last_completion)),
                chain_hop_percentiles_before_record_end: p50_p95_max(&gaps_ms(
                    last_record_finished_at,
                )),
                dependency_finish_to_ready_percentiles_ms,
                ready_to_dispatched_percentiles_ms,
            },
            transaction_measurements: RecordTransactionMeasurements {
                writer_ms: record.sample_sum,
                record_transaction_count: record.sample_count,
                max_transaction_ms: record.max_value,
                last_record_finished_ms: since_claim(last_record_finished_at),
            },
            max_builds_in_progress: max_concurrent_builds(&assigned, &completed_at),
            unblock_measurements: MostParentsMeasurement {
                parent_still_blocked_rows,
                ..unblock_measurements.unwrap()
            },
            cache_queries: summarize_cache_queries(&cache_query_records),
            max_cache_queries_in_flight,
            heap_memory: HeapMeasurement::new(
                heap_bytes_before_run,
                peak_server_heap_bytes,
                graph.derivations.len(),
            ),
            upstream_cache: server.upstream_cache.counts(),
        };
        (measurements, worker_timings)
    }
}
