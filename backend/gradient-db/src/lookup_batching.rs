/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_util::shutdown::Shutdown;
use sea_orm::DbErr;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::{Semaphore, oneshot};

const MAX_KEYS_PER_QUERY: usize = 512;
const QUERY_STOPPED: &str =
    "The database query for this lookup stopped before it returned an answer.";

type Answer<V> = Result<Option<V>, DbErr>;
type PendingQueries<K, V> = Vec<(K, oneshot::Sender<Answer<V>>)>;

#[derive(Debug)]
pub struct LookupBatcher<K, V> {
    pending_queries: Mutex<PendingQueries<K, V>>,
    join_query_slots: Arc<Semaphore>,
    shutdown: Shutdown,
}

impl<K, V> LookupBatcher<K, V>
where
    K: Clone + Eq + Hash + Send + 'static,
    V: Clone + Send + 'static,
{
    pub fn new(shutdown: Shutdown, join_query_slots: Arc<Semaphore>) -> Self {
        Self {
            pending_queries: Mutex::default(),
            join_query_slots,
            shutdown,
        }
    }

    pub async fn lookup_key_batched<F, Fut>(&self, key: K, query: F) -> Answer<V>
    where
        F: Fn(Vec<K>) -> Fut,
        Fut: Future<Output = Result<HashMap<K, V>, DbErr>> + Send + 'static,
    {
        let (sender, mut answer) = oneshot::channel();
        self.lock_pending_queries().push((key, sender));

        loop {
            let slot = tokio::select! {
                biased;
                answered = &mut answer => return answered.unwrap_or_else(|_| Err(DbErr::Custom(QUERY_STOPPED.into()))),
                slot = Arc::clone(&self.join_query_slots).acquire_owned() => slot,
            };
            let batch = self.take_batch();
            if batch.is_empty() {
                drop(slot);
                return answer
                    .await
                    .unwrap_or_else(|_| Err(DbErr::Custom(QUERY_STOPPED.into())));
            }

            let keys: HashSet<K> = batch.iter().map(|(key, _)| key.clone()).collect();
            let rows = query(keys.into_iter().collect());
            self.shutdown.spawn(async move {
                let rows = rows.await;
                drop(slot);
                for (key, sender) in batch {
                    let answer = match &rows {
                        Ok(rows) => Ok(rows.get(&key).cloned()),
                        Err(error) => Err(error.clone()),
                    };
                    let _ = sender.send(answer);
                }
            });
        }
    }

    fn take_batch(&self) -> PendingQueries<K, V> {
        let mut pending = self.lock_pending_queries();
        pending.retain(|(_, sender)| !sender.is_closed());
        let count = pending.len().min(MAX_KEYS_PER_QUERY);
        pending.drain(..count).collect()
    }

    fn lock_pending_queries(&self) -> MutexGuard<'_, PendingQueries<K, V>> {
        self.pending_queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::join_all;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn echo(keys: Vec<usize>) -> Result<HashMap<usize, usize>, DbErr> {
        Ok(keys
            .into_iter()
            .filter(|key| key % 2 == 0)
            .map(|key| (key, key * 10))
            .collect())
    }

    #[tokio::test]
    async fn every_caller_gets_the_answer_for_its_own_key() {
        let lookups = LookupBatcher::new(Shutdown::new(), Arc::new(Semaphore::new(4)));
        let answers = join_all((0..5_000).map(|key| lookups.lookup_key_batched(key, echo))).await;

        for (key, answer) in answers.into_iter().enumerate() {
            assert_eq!(answer.unwrap(), (key % 2 == 0).then_some(key * 10));
        }
    }

    #[tokio::test]
    async fn keys_that_arrive_while_queries_run_share_the_next_query() {
        let lookups = LookupBatcher::new(Shutdown::new(), Arc::new(Semaphore::new(4)));
        let queries = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Semaphore::new(0));
        let query = |keys: Vec<usize>| {
            queries.fetch_add(1, Ordering::SeqCst);
            let release = Arc::clone(&release);
            async move {
                let _released = release.acquire().await;
                echo(keys).await
            }
        };

        let first = join_all((0..4).map(|key| lookups.lookup_key_batched(key, query)));
        let later = join_all((4..100).map(|key| lookups.lookup_key_batched(key, query)));
        let releasing = async {
            tokio::task::yield_now().await;
            release.add_permits(1);
        };
        let (first, later, ()) = tokio::join!(first, later, releasing);

        assert_eq!(first.len() + later.len(), 100);
        assert!(queries.load(Ordering::SeqCst) <= 5);
    }

    #[tokio::test]
    async fn a_failed_query_answers_every_caller_with_the_error() {
        let lookups: LookupBatcher<usize, usize> =
            LookupBatcher::new(Shutdown::new(), Arc::new(Semaphore::new(4)));
        let failing = |_: Vec<usize>| async { Err(DbErr::Custom("database is gone".into())) };
        let answers = join_all((0..10).map(|key| lookups.lookup_key_batched(key, failing))).await;

        assert!(answers.iter().all(|answer| matches!(
            answer,
            Err(DbErr::Custom(message)) if message == "database is gone"
        )));
        assert_eq!(lookups.lookup_key_batched(2, echo).await.unwrap(), Some(20));
    }

    #[tokio::test]
    async fn a_cancelled_caller_does_not_block_the_others() {
        let lookups = LookupBatcher::new(Shutdown::new(), Arc::new(Semaphore::new(4)));
        let mut cancelled = Box::pin(lookups.lookup_key_batched(6, |_| std::future::pending()));
        assert!(futures::poll!(&mut cancelled).is_pending());
        drop(cancelled);

        assert_eq!(lookups.lookup_key_batched(8, echo).await.unwrap(), Some(80));
    }
}
