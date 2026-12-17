/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::ids::DerivationId;
use gradient_entity::{
    build_attempt, build_job, cache, cache_upstream, cached_path, cached_path_signature,
    cluster_attempt, cluster_job, cluster_member, commit, derivation, derivation_build,
    derivation_dependency, derivation_feature, derivation_input_source, derivation_metric,
    derivation_output, dispatched_job, dispatched_job_phase, entry_point, eval_cache_store,
    eval_split, evaluation, evaluation_flake_input_override, evaluation_input_update,
    evaluation_metric, feature, project, project_cache, project_nix_channel,
    store_path_content_producer, task, task_action, task_flake_input_override, task_trigger, team,
    team_project, team_worker, user, worker_registration,
};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, IntoActiveModel, QueryFilter,
};

use super::Shape;

const MAX_ROWS_PER_INSERT: usize = 1_000;

macro_rules! insert {
    ($db:expr, $entity:ty, $rows:expr) => {
        let mut rows = $rows;
        while !rows.is_empty() {
            let rest = rows.split_off(rows.len().min(MAX_ROWS_PER_INSERT));
            <$entity>::insert_many(rows.into_iter().map(IntoActiveModel::into_active_model))
                .exec_without_returning($db)
                .await
                .unwrap_or_else(|error| panic!("{}: {error}", stringify!($entity)));
            rows = rest;
        }
    };
}

pub(super) async fn all(shape: Shape, db: &DatabaseConnection) {
    if let Some(owner) = shape.owner {
        user::Entity::insert(owner.into_active_model())
            .on_conflict(OnConflict::column(user::Column::Id).do_nothing().to_owned())
            .exec_without_returning(db)
            .await
            .unwrap_or_else(|error| panic!("user::Entity: {error}"));
    }
    insert!(db, project::Entity, shape.projects);
    insert!(
        db,
        project_nix_channel::Entity,
        shape.project_nix_channel_rows
    );
    insert!(db, worker_registration::Entity, shape.registrations);
    insert!(db, team::Entity, shape.team_rows);
    insert!(db, team_worker::Entity, shape.team_worker_rows);
    insert!(db, team_project::Entity, shape.team_project_rows);
    insert!(db, task::Entity, shape.tasks);
    insert!(db, task_trigger::Entity, shape.triggers);
    insert!(db, task_action::Entity, shape.actions);
    insert!(db, task_flake_input_override::Entity, shape.tracked_inputs);
    insert!(db, commit::Entity, shape.commits);
    insert!(db, evaluation::Entity, shape.evaluations);
    insert!(db, derivation::Entity, shape.derivations);
    insert!(db, derivation_build::Entity, shape.shared_builds);
    insert!(db, derivation_dependency::Entity, shape.edges);
    insert!(
        db,
        derivation_input_source::Entity,
        shape.derivation_input_sources
    );
    let producers: Vec<_> = shape
        .cached_paths
        .iter()
        .zip(shape.cached_path_producer_rows)
        .map(|(path, producer)| store_path_content_producer::Model {
            created_at: path.created_at,
            ..producer
        })
        .collect();
    insert!(db, cached_path::Entity, shape.cached_paths);
    let verified: Vec<_> = shape
        .outputs
        .iter()
        .filter_map(|o| Some((o.id, o.verified_by_upstream?)))
        .collect();
    insert!(
        db,
        derivation_output::Entity,
        shape
            .outputs
            .into_iter()
            .map(|o| derivation_output::Model {
                verified_by_upstream: None,
                ..o
            })
            .collect::<Vec<_>>()
    );
    insert!(db, feature::Entity, shape.features);
    insert!(db, derivation_feature::Entity, shape.derivation_features);
    insert!(db, build_job::Entity, shape.jobs);
    insert!(db, entry_point::Entity, shape.entry_points);
    insert!(db, cache::Entity, shape.caches);
    insert!(db, project_cache::Entity, shape.project_caches);
    insert!(db, store_path_content_producer::Entity, producers);
    insert!(db, cached_path_signature::Entity, shape.signatures);
    insert!(db, cache_upstream::Entity, shape.upstreams);
    for (output, upstream) in verified {
        derivation_output::Entity::update_many()
            .col_expr(
                derivation_output::Column::VerifiedByUpstream,
                Expr::value(upstream),
            )
            .filter(derivation_output::Column::Id.eq(output))
            .exec(db)
            .await
            .unwrap_or_else(|error| panic!("derivation_output::Entity: {error}"));
    }
    insert!(db, cluster_job::Entity, shape.clusters);
    insert!(db, cluster_member::Entity, shape.members);
    insert!(db, eval_split::Entity, shape.eval_splits);
    insert!(db, cluster_attempt::Entity, shape.cluster_attempts);
    insert!(db, dispatched_job::Entity, shape.assignments);
    insert!(db, dispatched_job_phase::Entity, shape.phases);
    insert!(db, build_attempt::Entity, shape.attempts);
    insert!(
        db,
        evaluation_flake_input_override::Entity,
        shape.input_overrides
    );
    insert!(db, evaluation_input_update::Entity, shape.input_updates);
    if !shape.derivation_metrics.is_empty() {
        insert!(db, derivation_metric::Entity, shape.derivation_metrics);
        db.execute_unprepared(
            gradient_migration::COPY_DERIVATION_TRAITS_TO_OLD_DERIVATION_METRICS_SQL,
        )
        .await
        .unwrap_or_else(|error| panic!("derivation traits of the metric rows: {error}"));
    }
    insert!(db, evaluation_metric::Entity, shape.evaluation_metrics);
    insert!(db, eval_cache_store::Entity, shape.eval_caches);
    insert_store_path_references(db, &shape.runtime_references).await;
}

async fn insert_store_path_references(
    db: &DatabaseConnection,
    runtime_references: &[(DerivationId, DerivationId, Option<String>)],
) {
    let mut statements =
        vec![gradient_migration::FILL_REFERENCES_FROM_STORED_REFERENCES_SQL.to_owned()];
    if !runtime_references.is_empty() {
        let pairs = runtime_references
            .iter()
            .map(|(referrer, referenced, output_name)| {
                let output_name = output_name
                    .as_deref()
                    .map_or("NULL".to_owned(), |name| format!("'{name}'"));
                format!("('{referrer}'::uuid, '{referenced}'::uuid, {output_name}::text)")
            })
            .collect::<Vec<_>>()
            .join(", ");
        statements.push(format!(
            "INSERT INTO store_path_reference (referrer, referenced) \
             SELECT DISTINCT ro.hash, po.hash FROM (VALUES {pairs}) AS p(referrer, referenced, output_name) \
             JOIN derivation_output ro ON ro.derivation = p.referrer AND ro.hash IS NOT NULL \
             JOIN derivation_output po ON po.derivation = p.referenced AND po.hash IS NOT NULL \
              AND (p.output_name IS NULL OR po.name = p.output_name) \
             WHERE ro.hash <> po.hash ON CONFLICT DO NOTHING"
        ));
    }
    statements.push(gradient_migration::INSERT_MISSING_PATH_CLOSURE_ROWS_SQL.to_owned());
    statements.push(gradient_migration::RECOUNT_PATH_CLOSURE_COMPLETENESS_SQL.to_owned());
    for statement in statements {
        db.execute_unprepared(&statement)
            .await
            .unwrap_or_else(|error| panic!("store_path_reference: {error}"));
    }
}
