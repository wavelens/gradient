/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::helpers::{EntityLookup, ErrorCollector};
use gradient_entity::proxy_added_workers::MAX_ADDED_WORKERS_RANGE;
use std::collections::HashSet;

pub(super) fn validate(lookup: &EntityLookup, errors: &mut ErrorCollector) {
    let mut worker_ids_seen = HashSet::new();
    for worker in lookup.config.workers.values() {
        if !worker_ids_seen.insert(&worker.worker_id) {
            errors.push(
                format!("workers.{}.worker_id", worker.worker_id),
                "Duplicate worker_id",
            );
        }
        if !MAX_ADDED_WORKERS_RANGE.contains(&worker.max_added_workers) {
            errors.push(
                format!("workers.{}.max_added_workers", worker.worker_id),
                "Keep max_added_workers between 0 and 1000",
            );
        }
        match (&worker.team, worker.projects.is_empty()) {
            (Some(_), false) => errors.push(
                format!("workers.{}.team", worker.worker_id),
                "A worker belongs to a team or to projects, not both",
            ),
            (None, true) => errors.push(
                format!("workers.{}.projects", worker.worker_id),
                "Worker must belong to a team or be registered under at least one project",
            ),
            _ => {}
        }
        if let Some(team) = &worker.team
            && !lookup.team_exists(team)
        {
            errors.push(
                format!("workers.{}.team", worker.worker_id),
                format!("Team '{}' does not exist", team),
            );
        }

        for project in &worker.projects {
            if !lookup.project_exists(project) {
                errors.push(
                    format!("workers.{}.projects", worker.worker_id),
                    format!("Project '{}' does not exist", project),
                );
            }
        }
        if let Some(created_by) = &worker.created_by
            && !lookup.user_exists(created_by)
        {
            errors.push(
                format!("workers.{}.created_by", worker.worker_id),
                format!("User '{}' does not exist", created_by),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::StateConfiguration;

    fn maximum_is_refused(max: i32) -> bool {
        let state = serde_json::json!({
            "workers": { "w1": {
                "worker_id": "w1",
                "display_name": "W",
                "token_file": "/dev/null",
                "max_added_workers": max,
            } }
        });
        state
            .to_string()
            .parse::<StateConfiguration>()
            .expect("the state parses")
            .validate()
            .errors
            .iter()
            .any(|error| error.field == "workers.w1.max_added_workers")
    }

    #[test]
    fn a_maximum_outside_0_to_1000_is_refused() {
        assert!(maximum_is_refused(-1) && maximum_is_refused(1001));
        assert!(!maximum_is_refused(0) && !maximum_is_refused(1000));
    }
}
