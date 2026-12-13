/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_fixtures::mock::empty_db;
use std::sync::Arc;

use clap::Parser as _;
use gradient_storage::{FileLogStorage, NarStore, StorageCtx};
use gradient_types::{Cli, RuntimeConfig};
use gradient_util::shutdown::Shutdown;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, Statement,
    TransactionTrait,
};

use crate::{DbContext, WebDb, WorkerDb};

#[expect(
    clippy::disallowed_methods,
    reason = "Test that counts rows with SQL the entity doesn't cover"
)]
pub(crate) async fn count(db: &impl ConnectionTrait, sql: &str) -> i64 {
    db.query_one_raw(Statement::from_string(DatabaseBackend::Postgres, sql))
        .await
        .expect("Run the count query")
        .and_then(|row| row.try_get_by_index::<i64>(0).ok())
        .expect("Expected the count query to return one integer")
}

pub(crate) async fn in_one_transaction<T>(
    db: &DatabaseConnection,
    f: impl AsyncFnOnce(&DbContext, &DatabaseTransaction) -> T,
) -> T {
    let (result, transaction) = run_in_open_transaction(db, f).await;
    transaction.commit().await.expect("Commit the transaction");
    result
}

pub(crate) async fn in_rolled_back_transaction<T>(
    db: &DatabaseConnection,
    f: impl AsyncFnOnce(&DbContext, &DatabaseTransaction) -> T,
) -> T {
    let (result, transaction) = run_in_open_transaction(db, f).await;
    transaction
        .rollback()
        .await
        .expect("Roll back the transaction");
    result
}

async fn run_in_open_transaction<T>(
    db: &DatabaseConnection,
    f: impl AsyncFnOnce(&DbContext, &DatabaseTransaction) -> T,
) -> (T, DatabaseTransaction) {
    let (ctx, _pool) = ctx(db.clone()).await;
    let transaction = Arc::new(db.begin().await.expect("Transaction opened"));
    let scoped = ctx.in_transaction(Arc::clone(&transaction));
    let result = f(&scoped, &transaction).await;
    settle(scoped).await;
    drop(ctx);
    let transaction = Arc::try_unwrap(transaction).expect("No handle can outlive the transaction.");
    (result, transaction)
}

/// Spawned tasks are holding `DbContext` clones that outlive a plain drop.
/// `WorkerDb::into_transaction_log` is requiring the builder's handle to be the last one.
pub(crate) async fn settle(ctx: DbContext) {
    ctx.shutdown
        .cancel_and_drain(std::time::Duration::from_secs(5))
        .await;
    drop(ctx);
}

pub(crate) fn inserted_phase_event() -> Vec<std::collections::BTreeMap<String, sea_orm::Value>> {
    vec![std::collections::BTreeMap::from([(
        "id".to_owned(),
        sea_orm::Value::from(uuid::Uuid::now_v7()),
    )])]
}

pub(crate) async fn ctx(db: DatabaseConnection) -> (DbContext, WorkerDb) {
    let (ctx, pool, _probes) = ctx_with_probes(db).await;
    (ctx, pool)
}

pub(crate) async fn ctx_with_probes(
    db: DatabaseConnection,
) -> (
    DbContext,
    WorkerDb,
    tokio::sync::mpsc::UnboundedReceiver<Vec<gradient_types::DerivationId>>,
) {
    let dir = std::env::temp_dir().join(format!("gradient-db-{}", uuid::Uuid::now_v7()));
    let (ctx, pool) = ctx_at(db, &dir).await;
    let probes = ctx
        .memory
        .probe_requests
        .take_inbox()
        .expect("a fresh channel has one");
    (ctx, pool, probes)
}

pub(crate) async fn ctx_at(db: DatabaseConnection, dir: &std::path::Path) -> (DbContext, WorkerDb) {
    let path = dir.to_string_lossy().into_owned();
    let cli = Cli::try_parse_from([
        "gradient-server",
        "--secrets-crypt-file",
        "test-secret",
        "--secrets-jwt-file",
        "test-jwt",
        "--serve-url",
        "http://127.0.0.1:3000",
        "--base-dir",
        &path,
    ])
    .expect("test cli");

    let worker_db = WorkerDb::new(db);
    let ctx = DbContext {
        step_isolation: crate::StepIsolation::PerStepSavepoint,
        worker_db: worker_db.clone(),
        web_db: WebDb::new(empty_db()),
        config: Arc::new(RuntimeConfig::from_cli(&cli).expect("test config")),
        storage: StorageCtx {
            nar_storage: NarStore::local(dir).expect("test NarStore"),
            log_storage: Arc::new(FileLogStorage::new(dir).await.expect("test log storage")),
        },
        shutdown: Shutdown::new(),
        server_instance_id: gradient_types::ServerInstanceId::now_v7(),
        events: gradient_types::EventBus::new(16),
        wake: Default::default(),
        memory: Default::default(),
        store_path_mapping: Arc::new(gradient_entity::IdentityMapping),
        user_supplied_url_http_client: gradient_util::http::HttpClientForUserSuppliedUrls::new(
            Default::default(),
        )
        .expect("build test HTTP client for user-supplied URLs"),
    };

    (ctx, worker_db)
}
