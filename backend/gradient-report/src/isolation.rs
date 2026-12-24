/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use anyhow::{Context as _, Result};
use gradient_entity::ids::{BuildJobId, CacheUpstreamId, CachedPathId, EvaluationId, ProjectId};
use gradient_entity::{build_job, cache_upstream};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect};
use serde_json::Value;

use crate::extract::ExportAccess;
use crate::tables::{Row, TableSpec};

const PACKAGE_FIELDS_LEARNED_FROM_ALL_PROJECTS: [&str; 2] = ["similar_builds", "build_time_prior"];

fn column(spec: &TableSpec, name: &str) -> usize {
    spec.column_names()
        .position(|column| column == name)
        .unwrap_or_else(|| panic!("no column {}.{name}", spec.name))
}

fn blank_unless_own(
    rows: &mut [Row],
    spec: &TableSpec,
    owner: &str,
    own: &HashSet<String>,
    names: &[&str],
) {
    let owner = column(spec, owner);
    for row in rows {
        if !row[owner].as_ref().is_some_and(|value| own.contains(value)) {
            for name in names {
                row[column(spec, name)] = None;
            }
        }
    }
}

fn strip_other_project_package_fields(json: &str) -> Option<String> {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                fields.retain(|name, _| {
                    !PACKAGE_FIELDS_LEARNED_FROM_ALL_PROJECTS.contains(&name.as_str())
                });
                fields.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }

    let mut value = serde_json::from_str(json).ok()?;
    strip(&mut value);
    Some(value.to_string())
}

async fn retain_trusted_paths<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    rows: &mut Vec<Row>,
    at: usize,
) -> Result<()> {
    let stored: Vec<CachedPathId> = rows
        .iter()
        .filter_map(|row| row[at].as_ref()?.parse().ok())
        .map(CachedPathId::new)
        .collect();
    let trusted: HashSet<String> =
        gradient_db::store_path_content_variant_trust::trusted_path_ids(db, project, &stored)
            .await
            .context("query the paths that the project trusts")?
            .into_iter()
            .map(|id| id.to_string())
            .collect();
    rows.retain(|row| row[at].as_ref().is_some_and(|id| trusted.contains(id)));
    Ok(())
}

async fn clear_unshared_upstream_in_derivation_output<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    spec: &TableSpec,
    rows: &mut [Row],
) -> Result<()> {
    let caches = gradient_db::cache_paths::project_read_caches(db, project)
        .await
        .context("query the caches that the project reads")?;
    let upstreams = cache_upstream::Entity::find()
        .select_only()
        .column(cache_upstream::Column::Id)
        .filter(cache_upstream::Column::Cache.is_in(caches))
        .into_tuple::<CacheUpstreamId>()
        .all(db)
        .await
        .context("query the upstream caches that the project uses")?
        .into_iter()
        .map(|id| id.to_string())
        .collect();
    blank_unless_own(
        rows,
        spec,
        "verified_by_upstream",
        &upstreams,
        &["external_url", "verified_by_upstream"],
    );
    Ok(())
}

pub(crate) async fn remove_other_projects<C: ConnectionTrait>(
    db: &C,
    access: &ExportAccess,
    spec: &TableSpec,
    rows: &mut Vec<Row>,
) -> Result<()> {
    let project = ProjectId::new(access.project);
    match spec.name {
        "cached_path" => retain_trusted_paths(db, project, rows, column(spec, "id")).await?,
        "cached_path_signature" => {
            retain_trusted_paths(db, project, rows, column(spec, "cached_path")).await?;
        }
        "derivation_output" => {
            clear_unshared_upstream_in_derivation_output(db, project, spec, rows).await?;
        }
        "build_attempt" => {
            let own_jobs = build_job::Entity::find()
                .select_only()
                .column(build_job::Column::Id)
                .filter(build_job::Column::Evaluation.eq(EvaluationId::new(access.evaluation)))
                .into_tuple::<BuildJobId>()
                .all(db)
                .await
                .context("query the jobs of the evaluation")?
                .into_iter()
                .map(|id| id.to_string())
                .collect();
            blank_unless_own(
                rows,
                spec,
                "build_job",
                &own_jobs,
                &[
                    "build_job",
                    "dispatched_job",
                    "failure_message",
                    "build_context",
                ],
            );
        }
        "cluster_member" => blank_unless_own(
            rows,
            spec,
            "evaluation",
            &HashSet::from([access.evaluation.to_string()]),
            &["evaluation", "exec_job"],
        ),
        "dispatched_job" => {
            let at = column(spec, "job_context");
            for row in rows {
                row[at] = row[at]
                    .as_deref()
                    .and_then(strip_other_project_package_fields);
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{eval_scope_tables, fetch_rows};
    use gradient_entity::build_attempt::AttemptOutcome;
    use gradient_fixtures::shape::shape;

    #[test]
    fn an_estimate_keeps_its_own_values_but_no_package_of_another_project() {
        let context = r#"{"estimate":{"ram_mb":900,"similar_builds":[["customer-x",0.4]],"build_time_prior":"x"}}"#;
        assert_eq!(
            strip_other_project_package_fields(context).as_deref(),
            Some(r#"{"estimate":{"ram_mb":900}}"#)
        );
        assert_eq!(strip_other_project_package_fields("not json"), None);
    }

    #[tokio::test]
    async fn isolated_report_names_only_upstream_caches_that_the_project_uses() {
        let evaluation = EvaluationId::now_v7();
        let upstream = CacheUpstreamId::now_v7();
        let drv = format!("{}-a.drv", "a".repeat(32));
        let db = shape()
            .evaluation(evaluation)
            .derivation(&drv)
            .job()
            .output(&"1".repeat(32))
            .into_cache(gradient_entity::ids::CacheId::now_v7())
            .upstream(
                upstream,
                "https://upstream.example",
                "upstream-1:key",
                gradient_entity::cache_upstream::CacheUpstreamKind::Http,
                gradient_entity::project_cache::CacheSubscriptionMode::ReadOnly,
                true,
            )
            .verified_by(upstream)
            .into_database()
            .await;
        db.execute("UPDATE derivation_output SET external_url = 'https://upstream.example/nar/a'")
            .await;
        let access = ExportAccess {
            evaluation: evaluation.into_inner(),
            project: db.project_of(evaluation).await.into_inner(),
            superuser: false,
            readable_caches: Vec::new(),
        };
        let connection = db.connection();
        let spec = eval_scope_tables()
            .iter()
            .find(|spec| spec.name == "derivation_output")
            .expect("table");
        let named = async || {
            let mut rows = fetch_rows(&connection, spec, &access).await.expect("rows");
            remove_other_projects(&connection, &access, spec, &mut rows)
                .await
                .expect("filter");
            ["external_url", "verified_by_upstream"]
                .map(|name| rows[0][column(spec, name)].is_some())
        };

        assert_eq!(named().await, [true, true]);
        db.execute("DELETE FROM project_cache").await;
        assert_eq!(named().await, [false, false]);
        db.finish().await;
    }

    #[tokio::test]
    async fn isolated_report_names_no_job_failure_or_path_of_another_project() {
        let (own, other) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let drv = format!("{}-a.drv", "a".repeat(32));
        let stored = "1".repeat(32);
        let db = shape()
            .evaluation(other)
            .derivation(&drv)
            .output(&stored)
            .job()
            .attempt(AttemptOutcome::Built, None)
            .cached_path(&stored, "a")
            .evaluation(own)
            .derivation(&drv)
            .job()
            .attempt(AttemptOutcome::Built, None)
            .into_database()
            .await;
        db.execute("UPDATE build_attempt SET failure_message = 'text'")
            .await;
        let access = ExportAccess {
            evaluation: own.into_inner(),
            project: db.project_of(own).await.into_inner(),
            superuser: false,
            readable_caches: Vec::new(),
        };
        let connection = db.connection();
        let export = async |table: &str| {
            let spec = eval_scope_tables()
                .iter()
                .find(|spec| spec.name == table)
                .expect("table");
            let all = fetch_rows(&connection, spec, &access).await.expect("rows");
            let mut filtered = all.clone();
            remove_other_projects(&connection, &access, spec, &mut filtered)
                .await
                .expect("filter");
            (spec, all, filtered)
        };

        let (_, all, filtered) = export("cached_path").await;
        assert_eq!((all.len(), filtered.len()), (1, 0));

        let (spec, all, filtered) = export("build_attempt").await;
        assert_eq!((all.len(), filtered.len()), (2, 2));
        let own_job = db.job(own, &drv).await.expect("own job").id.to_string();
        let own_rows: Vec<_> = filtered
            .iter()
            .filter(|row| row[column(spec, "build_job")].as_ref() == Some(&own_job))
            .collect();
        assert_eq!(own_rows.len(), 1);
        let messages = filtered
            .iter()
            .filter(|row| row[column(spec, "failure_message")].is_some());
        assert_eq!(messages.count(), 1);
        db.finish().await;
    }
}
