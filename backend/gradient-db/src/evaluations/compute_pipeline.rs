/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use async_trait::async_trait;
use gradient_types::{DerivationId, EvaluationId, ProjectId};
use gradient_wire::types::{ComputeStep, DerivationOutput, StepResult};
use sea_orm::{DatabaseTransaction, DbErr, TransactionTrait};

use super::build_output_hash_pipeline::{BuildOutputHashPipeline, insert_reported_hashes};
use crate::WorkerDb;

pub const SBOM_EVALUATION_PIPELINES: &[&dyn ComputePipeline] = &[&BuildOutputHashPipeline];

/// Find build outputs that are missing certain data, such as hashes and list the steps that collect this data. Each implementation must be part of `SBOM_EVALUATION_PIPELINES`.
#[async_trait]
pub trait ComputePipeline: Sync {
    async fn pending_derivations(
        &self,
        db: &WorkerDb,
        target: MissingResultTarget<'_>,
    ) -> Result<Vec<DerivationToCompute>, DbErr>;

    async fn has_missing_result(
        &self,
        db: &WorkerDb,
        evaluation: EvaluationId,
    ) -> Result<bool, DbErr>;
}

#[derive(Debug, Clone, Copy)]
pub enum MissingResultTarget<'a> {
    Evaluations(&'a [EvaluationId]),
    Derivation {
        evaluation: EvaluationId,
        derivation: DerivationId,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct DerivationToCompute {
    pub evaluation: EvaluationId,
    pub project: ProjectId,
    pub derivation: DerivationId,
    pub outputs: Vec<DerivationOutput>,
    pub steps: Vec<ComputeStep>,
}

impl DerivationToCompute {
    fn merge(&mut self, other: Self) {
        for output in other.outputs {
            if !self.outputs.contains(&output) {
                self.outputs.push(output);
            }
        }
        self.steps.extend(other.steps);
    }
}

pub async fn collect_pending_derivations(
    db: &WorkerDb,
    target: MissingResultTarget<'_>,
) -> Result<Vec<DerivationToCompute>, DbErr> {
    if matches!(target, MissingResultTarget::Evaluations([])) {
        return Ok(Vec::new());
    }
    let mut derivations: BTreeMap<(EvaluationId, DerivationId), DerivationToCompute> =
        BTreeMap::new();
    for pipeline in SBOM_EVALUATION_PIPELINES {
        for pending in pipeline.pending_derivations(db, target).await? {
            match derivations.entry((pending.evaluation, pending.derivation)) {
                Entry::Vacant(entry) => {
                    entry.insert(pending);
                }
                Entry::Occupied(mut entry) => entry.get_mut().merge(pending),
            }
        }
    }
    Ok(derivations.into_values().collect())
}

pub async fn any_missing_result(db: &WorkerDb, evaluation: EvaluationId) -> Result<bool, DbErr> {
    for pipeline in SBOM_EVALUATION_PIPELINES {
        if pipeline.has_missing_result(db, evaluation).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub async fn store_compute_result<C>(
    db: &C,
    evaluation: EvaluationId,
    derivation: DerivationId,
    result: &StepResult,
) -> Result<(), DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    match result {
        StepResult::OutputHashes(reports) => {
            insert_reported_hashes(db, evaluation, derivation, reports)
                .await
                .map(|_| ())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::types::HashAlgorithm;

    fn output(name: &str) -> DerivationOutput {
        DerivationOutput {
            name: name.to_owned(),
            path: format!("/nix/store/{name}"),
        }
    }

    #[test]
    fn merged_derivation_keeps_each_output_once_and_every_step() {
        let nar = ComputeStep::HashNarOutputs(vec![HashAlgorithm::Blake3]);
        let files = ComputeStep::HashOutputFiles(vec![HashAlgorithm::Md5]);
        let mut derivation = DerivationToCompute {
            evaluation: EvaluationId::now_v7(),
            project: ProjectId::now_v7(),
            derivation: DerivationId::now_v7(),
            outputs: vec![output("out")],
            steps: vec![nar.clone()],
        };
        let other = DerivationToCompute {
            outputs: vec![output("out"), output("dev")],
            steps: vec![files.clone()],
            ..derivation.clone()
        };

        derivation.merge(other);

        assert_eq!(derivation.outputs, vec![output("out"), output("dev")]);
        assert_eq!(derivation.steps, vec![nar, files]);
    }
}
