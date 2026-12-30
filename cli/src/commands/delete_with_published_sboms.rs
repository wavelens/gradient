/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::input::confirm_change;
use crate::output::{ExitKind, Output};
use connector::ConnectorError;

const MAX_DELETE_REQUESTS_WHILE_PUBLISHED_SBOMS_CHANGE: usize = 5;

pub async fn delete_with_published_sboms(
    delete: impl AsyncFn(Option<u64>) -> Result<String, ConnectorError>,
    name: &str,
    delete_published_sboms: bool,
    yes: bool,
    out: Output,
) -> bool {
    let mut confirmed_count = None;
    for request in 1.. {
        let error = match delete(confirmed_count).await {
            Ok(_) => return true,
            Err(e) => e,
        };
        let current_count = match error.blocking_sbom_count() {
            Some(count) => (count > 0).then_some(count),
            None => out.fail(error),
        };
        if current_count == confirmed_count
            || request == MAX_DELETE_REQUESTS_WHILE_PUBLISHED_SBOMS_CHANGE
        {
            out.fail(error);
        }
        if let Some(count) = current_count {
            if !delete_published_sboms {
                out.err(
                    ExitKind::Api,
                    format!(
                        "{name} has {count} published SBOMs. Pass `--delete-published-sboms` to delete them too."
                    ),
                );
            }
            let question = format!(
                "Also delete {count} published SBOMs? Customers can no longer download them."
            );
            if !confirm_change(&question, yes, out) {
                return false;
            }
        }
        confirmed_count = current_count;
    }
    false
}
