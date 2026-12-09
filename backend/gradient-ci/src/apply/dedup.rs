/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::ApplyInput;
use gradient_types::*;

pub(super) fn skip_for_same_commit(
    input: &ApplyInput,
    evaluation_for_commit: Option<&MEvaluation>,
) -> bool {
    !input.manual
        && !input.trigger_type.starts_evaluation_on_evaluated_head()
        && evaluation_for_commit.is_some()
}
