/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{
    AccessMode, ConnectionTrait, DatabaseConnection, DatabaseConnectionType, DatabaseTransaction,
    DbBackend, DbErr, ExecResult, IsolationLevel, QueryResult, SqlxPostgresConnector, Statement,
    TransactionError, TransactionOptions, TransactionTrait,
};

const SEPARATE_DATABASE_POOL_STATEMENT_CACHE_CAPACITY: usize = 1024;

#[derive(Debug, Clone)]
pub struct WebDb(Arc<DatabaseConnection>);

#[derive(Debug, Clone)]
pub struct WorkerDb(WorkerConn);

#[derive(Debug, Clone)]
enum WorkerConn {
    Pool(Arc<DatabaseConnection>),
    Transaction {
        tx: Arc<DatabaseTransaction>,
        pool: Arc<DatabaseConnection>,
    },
}

#[derive(Debug, Clone)]
pub struct CacheDb(Arc<DatabaseConnection>);

impl WebDb {
    pub fn new(conn: DatabaseConnection) -> Self {
        Self(Arc::new(conn))
    }

    pub fn inner(&self) -> &DatabaseConnection {
        self.0.as_ref()
    }
}

impl WorkerDb {
    pub fn new(conn: DatabaseConnection) -> Self {
        Self(WorkerConn::Pool(Arc::new(conn)))
    }

    pub fn in_transaction(&self, tx: Arc<DatabaseTransaction>) -> Self {
        Self(WorkerConn::Transaction {
            tx,
            pool: Arc::clone(self.pool()),
        })
    }

    pub fn detached(&self) -> Self {
        Self(WorkerConn::Pool(Arc::clone(self.pool())))
    }

    /// Mock connections have no server to apply the settings. Calls on a mock connection always
    /// get back the same handle unchanged.
    pub fn new_with_separate_connection_pool_and_session_settings(
        &self,
        max_connections: u32,
        settings: &[(&str, &str)],
    ) -> Self {
        let DatabaseConnectionType::SqlxPostgresPoolConnection(_) = &self.pool().inner else {
            return self.detached();
        };
        let shared = self.pool().get_postgres_connection_pool();
        let connect_options = (*shared.connect_options())
            .clone()
            .statement_cache_capacity(SEPARATE_DATABASE_POOL_STATEMENT_CACHE_CAPACITY)
            .options(settings.iter().copied());
        let pool = shared
            .options()
            .clone()
            .max_connections(max_connections)
            .min_connections(0)
            .connect_lazy_with(connect_options);
        Self::new(SqlxPostgresConnector::from_sqlx_postgres_pool(pool))
    }

    /// A pooled handle is releasing every lock at the end of the statement taking it.
    /// A caller depending on a lock outliving its statement must use this transaction.
    pub fn as_transaction(&self) -> Option<&DatabaseTransaction> {
        match &self.0 {
            WorkerConn::Pool(_) => None,
            WorkerConn::Transaction { tx, .. } => Some(tx.as_ref()),
        }
    }

    pub(crate) fn postgres_pool(&self) -> Option<&sea_orm::sqlx::PgPool> {
        match &self.pool().inner {
            DatabaseConnectionType::SqlxPostgresPoolConnection(_) => {
                Some(self.pool().get_postgres_connection_pool())
            }
            _ => None,
        }
    }

    fn pool(&self) -> &Arc<DatabaseConnection> {
        match &self.0 {
            WorkerConn::Pool(pool) | WorkerConn::Transaction { pool, .. } => pool,
        }
    }

    pub fn into_transaction_log(self) -> Vec<sea_orm::Transaction> {
        match self.0 {
            WorkerConn::Pool(pool) => Arc::try_unwrap(pool)
                .expect("the pool handle is unique in tests")
                .into_transaction_log(),
            WorkerConn::Transaction { .. } => panic!("not a pool"),
        }
    }
}

pub async fn begin_read_only_transaction_and_set_statement_timeout(
    db: &WorkerDb,
    statement_timeout: Duration,
) -> Result<DatabaseTransaction, DbErr> {
    let transaction = db
        .begin_with_config(None, Some(AccessMode::ReadOnly))
        .await?;
    transaction
        .execute_unprepared(&format!(
            "SET LOCAL statement_timeout = {}",
            statement_timeout.as_millis()
        ))
        .await?;
    Ok(transaction)
}

impl CacheDb {
    pub fn new(conn: DatabaseConnection) -> Self {
        Self(Arc::new(conn))
    }

    pub fn inner(&self) -> &DatabaseConnection {
        self.0.as_ref()
    }
}

macro_rules! impl_connection_trait {
    ($ty:ty) => {
        #[async_trait::async_trait]
        impl ConnectionTrait for $ty {
            fn get_database_backend(&self) -> DbBackend {
                self.0.get_database_backend()
            }

            async fn execute_raw(&self, stmt: Statement) -> Result<ExecResult, DbErr> {
                self.0.execute_raw(stmt).await
            }

            async fn execute_unprepared(&self, sql: &str) -> Result<ExecResult, DbErr> {
                self.0.execute_unprepared(sql).await
            }

            async fn query_one_raw(&self, stmt: Statement) -> Result<Option<QueryResult>, DbErr> {
                self.0.query_one_raw(stmt).await
            }

            async fn query_all_raw(&self, stmt: Statement) -> Result<Vec<QueryResult>, DbErr> {
                self.0.query_all_raw(stmt).await
            }

            fn support_returning(&self) -> bool {
                self.0.support_returning()
            }

            fn is_mock_connection(&self) -> bool {
                self.0.is_mock_connection()
            }
        }
    };
}

macro_rules! impl_transaction_trait {
    ($ty:ty) => {
        #[async_trait::async_trait]
        impl TransactionTrait for $ty {
            type Transaction = DatabaseTransaction;

            async fn begin(&self) -> Result<DatabaseTransaction, DbErr> {
                self.0.begin().await
            }

            async fn begin_with_config(
                &self,
                isolation_level: Option<IsolationLevel>,
                access_mode: Option<AccessMode>,
            ) -> Result<DatabaseTransaction, DbErr> {
                self.0.begin_with_config(isolation_level, access_mode).await
            }

            async fn begin_with_options(
                &self,
                options: TransactionOptions,
            ) -> Result<DatabaseTransaction, DbErr> {
                self.0.begin_with_options(options).await
            }

            async fn transaction<F, T, E>(&self, callback: F) -> Result<T, TransactionError<E>>
            where
                F: for<'c> FnOnce(
                        &'c DatabaseTransaction,
                    )
                        -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'c>>
                    + Send,
                T: Send,
                E: std::fmt::Display + std::fmt::Debug + Send,
            {
                self.0.transaction(callback).await
            }

            async fn transaction_with_config<F, T, E>(
                &self,
                callback: F,
                isolation_level: Option<IsolationLevel>,
                access_mode: Option<AccessMode>,
            ) -> Result<T, TransactionError<E>>
            where
                F: for<'c> FnOnce(
                        &'c DatabaseTransaction,
                    )
                        -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'c>>
                    + Send,
                T: Send,
                E: std::fmt::Display + std::fmt::Debug + Send,
            {
                self.0
                    .transaction_with_config(callback, isolation_level, access_mode)
                    .await
            }
        }
    };
}

impl_connection_trait!(WebDb);
impl_connection_trait!(CacheDb);
impl_transaction_trait!(WebDb);
impl_transaction_trait!(CacheDb);

#[async_trait::async_trait]
impl ConnectionTrait for WorkerDb {
    fn get_database_backend(&self) -> DbBackend {
        match &self.0 {
            WorkerConn::Pool(pool) => pool.get_database_backend(),
            WorkerConn::Transaction { tx, .. } => tx.get_database_backend(),
        }
    }

    async fn execute_raw(&self, stmt: Statement) -> Result<ExecResult, DbErr> {
        match &self.0 {
            WorkerConn::Pool(pool) => pool.execute_raw(stmt).await,
            WorkerConn::Transaction { tx, .. } => tx.execute_raw(stmt).await,
        }
    }

    async fn execute_unprepared(&self, sql: &str) -> Result<ExecResult, DbErr> {
        match &self.0 {
            WorkerConn::Pool(pool) => pool.execute_unprepared(sql).await,
            WorkerConn::Transaction { tx, .. } => tx.execute_unprepared(sql).await,
        }
    }

    async fn query_one_raw(&self, stmt: Statement) -> Result<Option<QueryResult>, DbErr> {
        match &self.0 {
            WorkerConn::Pool(pool) => pool.query_one_raw(stmt).await,
            WorkerConn::Transaction { tx, .. } => tx.query_one_raw(stmt).await,
        }
    }

    async fn query_all_raw(&self, stmt: Statement) -> Result<Vec<QueryResult>, DbErr> {
        match &self.0 {
            WorkerConn::Pool(pool) => pool.query_all_raw(stmt).await,
            WorkerConn::Transaction { tx, .. } => tx.query_all_raw(stmt).await,
        }
    }

    fn support_returning(&self) -> bool {
        self.pool().support_returning()
    }

    fn is_mock_connection(&self) -> bool {
        self.pool().is_mock_connection()
    }
}

#[async_trait::async_trait]
impl TransactionTrait for WorkerDb {
    type Transaction = DatabaseTransaction;

    async fn begin(&self) -> Result<DatabaseTransaction, DbErr> {
        match &self.0 {
            WorkerConn::Pool(pool) => pool.begin().await,
            WorkerConn::Transaction { tx, .. } => {
                gradient_util::telemetry::STATS.record(
                    gradient_util::telemetry::metric::GRAPH_SAVEPOINT_COUNT,
                    "nested",
                    1.0,
                );
                tx.begin().await
            }
        }
    }

    async fn begin_with_config(
        &self,
        isolation_level: Option<IsolationLevel>,
        access_mode: Option<AccessMode>,
    ) -> Result<DatabaseTransaction, DbErr> {
        match &self.0 {
            WorkerConn::Pool(pool) => pool.begin_with_config(isolation_level, access_mode).await,
            WorkerConn::Transaction { tx, .. } => {
                tx.begin_with_config(isolation_level, access_mode).await
            }
        }
    }

    async fn begin_with_options(
        &self,
        options: TransactionOptions,
    ) -> Result<DatabaseTransaction, DbErr> {
        match &self.0 {
            WorkerConn::Pool(pool) => pool.begin_with_options(options).await,
            WorkerConn::Transaction { tx, .. } => tx.begin_with_options(options).await,
        }
    }

    async fn transaction<F, T, E>(&self, callback: F) -> Result<T, TransactionError<E>>
    where
        F: for<'c> FnOnce(
                &'c DatabaseTransaction,
            ) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'c>>
            + Send,
        T: Send,
        E: std::fmt::Display + std::fmt::Debug + Send,
    {
        match &self.0 {
            WorkerConn::Pool(pool) => pool.transaction(callback).await,
            WorkerConn::Transaction { tx, .. } => tx.transaction(callback).await,
        }
    }

    async fn transaction_with_config<F, T, E>(
        &self,
        callback: F,
        isolation_level: Option<IsolationLevel>,
        access_mode: Option<AccessMode>,
    ) -> Result<T, TransactionError<E>>
    where
        F: for<'c> FnOnce(
                &'c DatabaseTransaction,
            ) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'c>>
            + Send,
        T: Send,
        E: std::fmt::Display + std::fmt::Debug + Send,
    {
        match &self.0 {
            WorkerConn::Pool(pool) => {
                pool.transaction_with_config(callback, isolation_level, access_mode)
                    .await
            }
            WorkerConn::Transaction { tx, .. } => {
                tx.transaction_with_config(callback, isolation_level, access_mode)
                    .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{empty_db, mock_db, statements};
    use sea_orm::MockExecResult;

    crate::sql! {
        TEST_TRANSACTIONAL_UPDATE = "UPDATE derivation_build SET status = 1",
            params = [],
            status_write = crate::sql::StatusWrite::build(gradient_entity::build::BuildStatus::QUEUE);

        TEST_NUMBERED_SELECT = "SELECT $1::int AS number",
            params = [Int(1)];

        TEST_PREPARED_STATEMENT_COUNT = "SELECT count(*) AS prepared FROM pg_prepared_statements",
            params = [];
    }

    #[tokio::test]
    async fn a_separate_pool_keeps_more_statements_prepared_than_the_sqlx_default_of_one_hundred() {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let separate = WorkerDb::new(db.connection())
            .new_with_separate_connection_pool_and_session_settings(1, &[]);

        for number in 0..150 {
            separate
                .query_one_raw(
                    TEST_NUMBERED_SELECT
                        .bind_built(format!("SELECT {number} + $1::int AS number"), [1.into()]),
                )
                .await
                .unwrap();
        }

        let prepared: i64 = separate
            .query_one_raw(TEST_PREPARED_STATEMENT_COUNT.stmt())
            .await
            .unwrap()
            .unwrap()
            .try_get("", "prepared")
            .unwrap();
        assert!(prepared > 150, "{prepared} statements stay prepared");
        db.finish().await;
    }

    #[tokio::test]
    async fn a_transactional_handle_runs_inside_the_transaction_and_detaches_to_the_pool() {
        let mock = mock_db()
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let pool = WorkerDb::new(mock);
        let tx = Arc::new(pool.begin().await.expect("begin"));
        let scoped = pool.in_transaction(Arc::clone(&tx));
        assert!(scoped.as_transaction().is_some());
        assert!(scoped.detached().as_transaction().is_none());

        scoped
            .execute_raw(TEST_TRANSACTIONAL_UPDATE.stmt())
            .await
            .expect("statement on the transaction");
        drop(scoped);

        let tx = Arc::try_unwrap(tx).expect("no handle outlives the scope");
        tx.commit().await.expect("commit");

        let log = pool.into_transaction_log();
        assert_eq!(log.len(), 1, "one transaction: {log:?}");
        let stmts = statements(log);
        assert_eq!(
            stmts.len(),
            1,
            "the synthetic BEGIN/COMMIT must not be counted: {stmts:?}"
        );
        assert!(stmts[0].contains("UPDATE derivation_build"), "{stmts:?}");
    }

    #[tokio::test]
    async fn begin_on_a_transactional_handle_is_a_savepoint() {
        let pool = WorkerDb::new(empty_db());
        let outer = Arc::new(pool.begin().await.expect("begin"));
        let scoped = pool.in_transaction(Arc::clone(&outer));
        let inner = scoped.begin().await.expect("savepoint");
        inner.rollback().await.expect("rollback to savepoint");
        drop(scoped);
        Arc::try_unwrap(outer)
            .expect("unique")
            .commit()
            .await
            .expect("commit");

        let stmts = statements(pool.into_transaction_log());
        assert!(
            stmts.is_empty(),
            "savepoint control is transaction control: {stmts:?}"
        );
    }
}
