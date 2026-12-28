/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod breakdown;
pub mod context;
pub mod exec;
pub mod policy;
pub mod rule;
pub mod rules;
pub mod weights;

pub use crate::estimate::{BuildEstimate, CoreChoice, CoreCountReason};
pub use breakdown::ScoreBreakdown;
pub use context::{
    ChainRank, DerivationRef, EvalContext, ExpectedUpload, FirstAssignmentDurations,
    InstanceContext, JobKindContext, RamFit, RamNeed, ScoredBuild, ScoredJob, StorageBacklog,
    TransferTimings, Windowed, WorkerMetricsView, WorkerStartSample, WorkerTransferCosts,
    is_derivation_build, slowdown_per_extra_build,
};
pub use policy::{RulePolicy, ScoringPolicy, policy_for, rule_catalog};
pub use rule::{CandidateEstimate, JobContext, ScoreRule, WorkerContext};
pub use rules::estimated_time::{BYTES_PER_MB, contention_factor, expected_build_ms};
