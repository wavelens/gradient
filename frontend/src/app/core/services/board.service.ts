/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Injectable, inject } from '@angular/core';
import { Observable, shareReplay } from 'rxjs';
import { ApiService } from './api.service';
import { apiPath, appendQueryParams } from './api-path';
import {
  GradientCapabilities,
  RuleDescription,
  DispatchedJobsResponse,
  PendingJobsResponse,
  PendingJobDetail,
  JobCountsResponse,
  AssignDecisionView,
  BoardWorker,
  WorkerLoad,
  WorkerLoadAverage,
  ExpensiveBuild,
  MetricMeta,
  ScoringSummary,
  BoardNetworkStats,
  BoardFleetPoint,
  BoardHealth,
  BoardStorage,
  DurationsHeatmap,
  TopProjectBuildTime,
  ExpensiveResource,
  ExpensiveEval,
  FlakeGraphNode,
  MetricPoint,
  DispatchedJobDetail,
  AssignedJobSchedulerReasoning,
  ClusterJobDetail,
} from '@core/models';

export interface Windowed { w5m: number | null; w1h: number | null; w24h: number | null; }

export interface WorkerContextView {
  architectures: string[];
  system_features: string[];
  capabilities: GradientCapabilities;
  cpu_count: number;
  cpu_core_score: number;
  ram_total_mb: number;
  ram_free_mb: number | null;
  ram_reserved_mb?: number;
  ram_reserved_unused_mb?: number | null;
  ram_reserved_for_waiting_build_mb?: number;
  cpu_usage_pct: number | null;
  disk_speed_mbps: number | null;
  upload_speed_mbps: number | null;
  download_speed_mbps: number | null;
}

export interface DerivationRef { build_id: string; drv_path: string; pname: string | null; }

export interface JobEstimateView {
  own_samples: number; cores: number; ram_mb: number | null; build_ms: number | null;
  output_nar_bytes: number | null; similar_builds: [string, number][];
  build_time_prior?: BuildTimePriorSource | null;
  own_upload_ms?: number;
  core_count_reason?: CoreCountReason;
  ram_need?: RamNeed;
}

export type CoreCountReason =
  | 'all_cores'
  | 'capped_for_out_of_memory'
  | 'predicted_ram_too_high'
  | 'fits_free_ram'
  | 'waits_for_free_ram'
  | 'waits_for_larger_worker'
  | 'runs_on_largest_ram_worker'
  | { custom_policy: string };

export type RamNeed = 'negligible' | 'unmeasured' | { predicted: number };

export type BuildTimePriorSource =
  | 'similar_builds'
  | 'architecture_features_local_outputs'
  | 'architecture_features_local'
  | 'architecture_features'
  | 'features'
  | 'architecture';

export interface JobContextView {
  kind: 'Build' | 'Eval' | 'Exec';
  architecture: string;
  missing_count: number | null;
  missing_nar_size: number | null;
  outputs_present: boolean;
  substitute_outputs?: number;
  project_work_share: number | null;
  rescore_count: number;
  queued_at: string;
  ready_at: string;
  dependency_count?: number;
  pname?: string | null;
  closure_size?: number | null;
  prefer_local_build?: boolean;
  is_fixed_output?: boolean;
  estimate?: JobEstimateView;
  derivations?: DerivationRef[];
  fetch_flake?: boolean;
}

export interface InstanceContextView {
  wait_secs: Windowed;
  build_time_ms: Windowed;
  peak_ram_mb: Windowed;
  cpu_time_ms: Windowed;
  avg_cpu_pct: Windowed;
  disk_bytes: Windowed;
  oom_rate: Windowed;
  closure_size: Windowed;
  nar_size_mb: Windowed;
  missing_paths: Windowed;
  dependency_cnt: Windowed;
  completed: Windowed;
  active_builds: number;
  pending_builds: number;
  total_workers: number;
  idle_workers: number;
  cpu_core_score_mean?: number | null;
}

export interface CpuRamStepPoint { at_ms: number; cpu_millicores: number; ram_mb: number; }

export interface RunningBuild { dispatched_job: string | null; steps: CpuRamStepPoint[]; }

export interface PhaseOverlapPeaks { peak_cpu_millicores: number; peak_ram_mb: number; effective_parallel_builds: number; }

export interface PhaseOverlapSnapshot {
  kind: 'phase_overlap';
  worker_cpu_millicores: number;
  worker_ram_mb: number;
  duration_ms: number;
  flat_reservation: boolean;
  peaks: PhaseOverlapPeaks;
  candidate_steps: CpuRamStepPoint[];
  running_builds: RunningBuild[];
}

export type FlatCoreCheckReason =
  | 'no_worker_metrics'
  | 'no_build_assigned'
  | 'no_running_build_with_phases'
  | 'policy_without_core_saturation_rule';

export interface FlatCoreCheckResult { kind: 'flat_core_check'; reason: FlatCoreCheckReason; }

export type OverlapCheck = PhaseOverlapSnapshot | FlatCoreCheckResult;

export interface AssignedJobSchedulerReasoningDetail
  extends Omit<AssignedJobSchedulerReasoning, 'score_breakdown' | 'worker_context' | 'job_context' | 'instance_context'> {
  score_breakdown: { rules: Record<string, number>; total: number; overlap_check?: OverlapCheck | null };
  worker_context: WorkerContextView;
  job_context: JobContextView;
  instance_context: InstanceContextView | null;
}

export interface AssignedJobDetail extends Omit<DispatchedJobDetail, 'assigned_scheduler_reasoning'> {
  assigned_scheduler_reasoning?: AssignedJobSchedulerReasoningDetail | null;
}

@Injectable({ providedIn: 'root' })
export class BoardService {
  private api = inject(ApiService);
  private scoringRules$?: Observable<RuleDescription[]>;

  getAssignedJobs(): Observable<DispatchedJobsResponse> {
    return this.api.get<DispatchedJobsResponse>(apiPath`board/jobs/dispatched`);
  }

  getPendingJobs(): Observable<PendingJobsResponse> {
    return this.api.get<PendingJobsResponse>(apiPath`board/jobs/pending`);
  }

  getJobCounts(): Observable<JobCountsResponse> {
    return this.api.get<JobCountsResponse>(apiPath`board/jobs/counts`);
  }

  getPendingJobByPageId(id: string): Observable<PendingJobDetail> {
    return this.api.get<PendingJobDetail>(apiPath`board/jobs/pending/${id}`);
  }

  /// Recent assignment decisions with every candidate's score, including the
  /// rejected/negative ones the scheduler passed over (superuser-only).
  getAssignmentDecisions(): Observable<AssignDecisionView[]> {
    return this.api.get<AssignDecisionView[]>(apiPath`board/jobs/decisions`);
  }

  getJob(id: string): Observable<AssignedJobDetail> {
    return this.api.get<AssignedJobDetail>(apiPath`board/jobs/${id}`);
  }

  getClusterJob(id: string): Observable<ClusterJobDetail> {
    return this.api.get<ClusterJobDetail>(apiPath`board/clusters/${id}`);
  }

  abortJob(id: string): Observable<string> {
    return this.api.post<string>(apiPath`board/jobs/${id}/abort`);
  }

  getWorkers(): Observable<BoardWorker[]> {
    return this.api.get<BoardWorker[]>(apiPath`board/workers`);
  }

  getWorkerLoad(): Observable<WorkerLoad> {
    return this.api.get<WorkerLoad>(apiPath`board/workers/load`);
  }

  getWorkerLoadAverage(windowHours: number): Observable<WorkerLoadAverage> {
    return this.api.get<WorkerLoadAverage>(apiPath`board/workers/load/average?window_hours=${windowHours}`);
  }

  getExpensive(windowDays = 30): Observable<ExpensiveBuild[]> {
    return this.api.get<ExpensiveBuild[]>(apiPath`board/jobs/expensive?window_days=${windowDays}`);
  }

  getCatalog(): Observable<MetricMeta[]> {
    return this.api.get<MetricMeta[]>(apiPath`metrics/catalog`);
  }

  getScoringSummary(windowHours = 24): Observable<ScoringSummary> {
    return this.api.get<ScoringSummary>(apiPath`board/scoring/summary?window_hours=${windowHours}`);
  }

  getScoringRules(): Observable<RuleDescription[]> {
    this.scoringRules$ ??= this.api
      .get<RuleDescription[]>(apiPath`board/scoring/rules`)
      .pipe(shareReplay({ bufferSize: 1, refCount: false }));

    return this.scoringRules$;
  }

  getNetwork(windowHours = 24): Observable<BoardNetworkStats> {
    return this.api.get<BoardNetworkStats>(apiPath`board/network?window_hours=${windowHours}`);
  }

  getFleet(windowHours = 24): Observable<BoardFleetPoint[]> {
    return this.api.get<BoardFleetPoint[]>(apiPath`board/fleet?window_hours=${windowHours}`);
  }

  getHealth(): Observable<BoardHealth> {
    return this.api.get<BoardHealth>(apiPath`board/health`);
  }

  getStorage(windowHours = 6): Observable<BoardStorage> {
    return this.api.get<BoardStorage>(apiPath`board/storage?window_hours=${windowHours}`);
  }

  getDurationsHeatmap(windowHours = 24): Observable<DurationsHeatmap> {
    return this.api.get<DurationsHeatmap>(apiPath`board/durations/heatmap?window_hours=${windowHours}`);
  }

  getTopProjects(windowDays = 30): Observable<TopProjectBuildTime[]> {
    return this.api.get<TopProjectBuildTime[]>(apiPath`board/expensive/top-projects?window_days=${windowDays}`);
  }

  getExpensiveByResource(
    metric: 'ram' | 'cpu' | 'disk',
    windowDays = 30
  ): Observable<ExpensiveResource[]> {
    return this.api.get<ExpensiveResource[]>(
      apiPath`board/jobs/expensive-by-resource?metric=${metric}&window_days=${windowDays}`
    );
  }

  getExpensiveEvalsByResource(
    metric: 'time' | 'rss' | 'thunks' | 'fncalls' | 'alloc',
    windowDays = 30
  ): Observable<ExpensiveEval[]> {
    return this.api.get<ExpensiveEval[]>(
      apiPath`board/evals/expensive-by-resource?metric=${metric}&window_days=${windowDays}`
    );
  }

  getEvalFlakeGraph(evaluationId: string): Observable<FlakeGraphNode[]> {
    return this.api.get<FlakeGraphNode[]>(apiPath`evals/${evaluationId}/flake-graph`);
  }

  getHourlyMetricPoints(metric: string): Observable<MetricPoint[]> {
    const from = new Date(Date.now() - 24 * 3_600_000).toISOString();
    return this.api.get<MetricPoint[]>(appendQueryParams(apiPath`metrics/query`, { metric, granularity: 'hour', from }));
  }
}
