/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::{self, EvaluationStatus};
use gradient_types::*;
use uuid::Uuid;

pub fn make_task() -> MTask {
    MTask {
        id: TaskId::new(Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap()),
        project: ProjectId::nil(),
        name: "test-task".into(),
        active: true,
        display_name: "Test Task".into(),
        repository: "https://github.com/test/repo".into(),
        wildcard: "*".into(),
        created_by: Some(UserId::nil()),
        keep_evaluations: 10,
        concurrency: ConcurrencyPolicy::Skip,
        ..Default::default()
    }
}

pub fn make_eval(id: EvaluationId, status: EvaluationStatus) -> evaluation::Model {
    evaluation::Model {
        id,
        task: Some(TaskId::new(
            Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap(),
        )),
        repository: "https://github.com/test/repo".into(),
        commit: CommitId::nil(),
        wildcard: "*".into(),
        status,
        ..Default::default()
    }
}

pub fn make_entry_point(eval_id: EvaluationId, derivation: DerivationId) -> MEntryPoint {
    MEntryPoint {
        id: EntryPointId::now_v7(),
        task: TaskId::new(Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap()),
        evaluation: eval_id,
        derivation,
        eval: "default".into(),
        ..Default::default()
    }
}

pub fn no_evaluation_errors() -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
    vec![[("num_items", sea_orm::Value::BigInt(Some(0)))].into()]
}

pub fn make_shared_build(derivation: DerivationId, status: BuildStatus) -> MDerivationBuild {
    MDerivationBuild {
        id: DerivationBuildId::now_v7(),
        derivation,
        status,
        ..Default::default()
    }
}
