/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::{EventKind, EventOwner, firehose, names};
use crate::ids::{ProductId, ProductReleaseId, ProjectId, TaskId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateChanged {
    pub release: ProductReleaseId,
    pub task: TaskId,
}

firehose!(StateChanged, names::RELEASE_STATE_CHANGED);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionFinished {
    pub release: ProductReleaseId,
    pub product: ProductId,
    pub version: Option<String>,
    pub project: ProjectId,
    pub task: TaskId,
    pub link: String,
    pub open_questions: u32,
    #[serde(default)]
    pub open_questions_can_change: bool,
    #[serde(default)]
    pub all_packages_known: bool,
    pub failed: bool,
    pub error: Option<String>,
}

impl EventKind for CollectionFinished {
    const NAME: &'static str = names::RELEASE_COLLECTION_FINISHED;
    const DURABLE: bool = true;

    fn owner(&self) -> EventOwner {
        EventOwner::task(self.project, self.task)
    }
}
