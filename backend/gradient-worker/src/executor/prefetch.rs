/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_wire::messages::{BuildSpecKind, BuildStage, JobPhase};

use super::compute::RunningComputeJob;
use super::{failure, fully_realised};

pub(super) async fn run_step(job: &mut RunningComputeJob<'_>) -> Result<()> {
    if job.build.kind != BuildSpecKind::Build {
        return Ok(());
    }
    let (realised, missing) = job.local_output_presence().await;
    if fully_realised(&realised, &missing) {
        return Ok(());
    }
    let (executor, build) = (job.executor, job.build);
    job.gc_handles
        .push(executor.gcroots.add(&build.drv_path).await);

    let updater = &mut *job.updater;
    updater.report_stage(BuildStage::Prefetch).await?;
    let mut prefetch = updater.phase(JobPhase::Prefetch);
    let fetched = crate::proto::prefetch::prefetch_inputs(&executor.store, build, updater)
        .await
        .map_err(|e| failure::classify_prefetch_error(&build.build_id, e))?;
    prefetch.record(fetched.paths, fetched.bytes);
    Ok(())
}
