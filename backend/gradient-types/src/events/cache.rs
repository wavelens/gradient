/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::{firehose, names};
use crate::ids::{CacheId, DispatchedJobId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Changed {}
firehose!(Changed, names::CACHE_CHANGED);

/// Only a freshly uploaded NAR is announcing its signing. Backfill signing is announcing nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NarSigned {
    pub cache: CacheId,
    pub hash: String,
    #[serde(default)]
    pub dispatched_job: Option<DispatchedJobId>,
}
firehose!(
    NarSigned,
    names::CACHE_NAR_SIGNED,
    sent_to_other_instances = false
);
