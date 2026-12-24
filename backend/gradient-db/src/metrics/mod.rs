/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod build_times;
pub mod cache_traffic;
pub mod infra;
pub mod observations;
pub mod projects_trusting_worker_credentials;
pub mod resource_usage;
pub mod rollup;
pub mod rollup_backfill;
pub mod series;
pub mod worker_load;
pub mod worker_samples;

pub(crate) fn project_visibility_condition(
    project_column: &str,
    visible_projects: Option<&str>,
) -> String {
    visible_projects
        .map(|list| {
            format!(
                " AND (NOT {} OR {project_column} IN ({list}))",
                crate::store_path_content_variant_trust::project_isolation_enabled_sql()
            )
        })
        .unwrap_or_default()
}
