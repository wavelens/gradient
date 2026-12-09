/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use arc_swap::ArcSwap;
use gradient_pool::score::{InstanceContext, ScoringPolicy};

use crate::assessment_memo::AssessmentMemo;
use crate::build_history::BuildHistory;
use crate::instance::EvalHistory;

#[derive(Clone)]
pub(crate) struct Scoring {
    pub(crate) policy: Arc<dyn ScoringPolicy>,
    pub(crate) instance: Arc<ArcSwap<InstanceContext>>,
    pub(crate) eval_history: Arc<ArcSwap<EvalHistory>>,
    pub(crate) assessments: Arc<std::sync::Mutex<AssessmentMemo>>,
    pub(crate) build_history: Arc<BuildHistory>,
}

impl Scoring {
    pub(crate) fn new(policy: Arc<dyn ScoringPolicy>, retention_days: u32) -> Self {
        Self {
            policy,
            instance: Arc::new(ArcSwap::from_pointee(InstanceContext::default())),
            eval_history: Arc::new(ArcSwap::from_pointee(EvalHistory::default())),
            assessments: Arc::default(),
            build_history: Arc::new(BuildHistory::new_with_retention_days(retention_days)),
        }
    }

    pub(crate) async fn refresh_build_history(
        &self,
        db: &impl sea_orm::ConnectionTrait,
    ) -> Result<(), sea_orm::DbErr> {
        let slowdown_per_extra_build = self.instance.load().slowdown_per_extra_build(None);
        self.build_history
            .refresh(db, slowdown_per_extra_build)
            .await
    }
}
