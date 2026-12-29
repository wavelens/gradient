/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use tokio::task::JoinHandle;

use super::measurement::FakeUpstreamCacheCounts;
use super::workload::SeededRandom;

const ONE_IN_N_REQUESTS_WAITS_TWO_SECONDS: usize = 100;
const CACHE_INFO: &str = "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 40\n";

#[derive(Default)]
struct RequestCounts {
    request_count: AtomicU64,
    two_second_delay_count: AtomicU64,
}

pub(crate) struct FakeCacheServer {
    pub url: String,
    counts: Arc<RequestCounts>,
    task: JoinHandle<()>,
}

impl FakeCacheServer {
    pub async fn start() -> anyhow::Result<Self> {
        let counts = Arc::new(RequestCounts::default());
        let random = Arc::new(Mutex::new(SeededRandom::new(20261215)));
        let handler_counts = Arc::clone(&counts);
        let router = axum::Router::new()
            .route(
                "/nix-cache-info",
                axum::routing::get(|| async { CACHE_INFO }),
            )
            .fallback(move || {
                let counts = Arc::clone(&handler_counts);
                let delay = answer_delay(&random, &counts);
                async move {
                    tokio::time::sleep(delay).await;
                    StatusCode::NOT_FOUND
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let task = tokio::runtime::Handle::current().spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok(Self { url, counts, task })
    }

    pub fn counts(&self) -> FakeUpstreamCacheCounts {
        FakeUpstreamCacheCounts {
            request_count: self.counts.request_count.load(Ordering::Relaxed),
            two_second_delay_count: self.counts.two_second_delay_count.load(Ordering::Relaxed),
        }
    }
}

impl Drop for FakeCacheServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn answer_delay(random: &Mutex<SeededRandom>, counts: &RequestCounts) -> Duration {
    counts.request_count.fetch_add(1, Ordering::Relaxed);
    let mut random = random.lock().expect("the delay random is not poisoned");
    if random.next_below_bound(ONE_IN_N_REQUESTS_WAITS_TWO_SECONDS) == 0 {
        counts
            .two_second_delay_count
            .fetch_add(1, Ordering::Relaxed);
        return Duration::from_secs(2);
    }
    Duration::from_millis(100 + random.next_below_bound(101) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn get(cache: &FakeCacheServer, path: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(cache.url.trim_start_matches("http://"))
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(
            &mut stream,
            format!("GET {path} HTTP/1.1\r\nhost: cache\r\nconnection: close\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
        let mut response = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stream, &mut response)
            .await
            .unwrap();
        response
    }

    #[tokio::test(start_paused = true)]
    async fn cache_info_answered_at_once_and_not_counted_as_narinfo() {
        let cache = FakeCacheServer::start().await.unwrap();

        let started = tokio::time::Instant::now();
        let response = get(&cache, "/nix-cache-info").await;

        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("WantMassQuery: 1"), "{response}");
        assert_eq!(cache.counts().request_count, 0);
    }

    #[tokio::test]
    async fn every_path_is_missing_after_a_delay() {
        let cache = FakeCacheServer::start().await.unwrap();
        let started = std::time::Instant::now();
        let response = get(&cache, "/abc.narinfo").await;

        assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(cache.counts().request_count, 1);
    }

    #[test]
    fn about_one_in_a_hundred_answers_waits_two_seconds() {
        let random = Mutex::new(SeededRandom::new(20261215));
        let counts = RequestCounts::default();
        let delays: Vec<Duration> = (0..10_000)
            .map(|_| answer_delay(&random, &counts))
            .collect();

        let slow = counts.two_second_delay_count.load(Ordering::Relaxed);
        assert!((50..200).contains(&slow), "{slow} slow answers");
        assert!(delays.iter().all(|delay| *delay == Duration::from_secs(2)
            || (Duration::from_millis(100)..=Duration::from_millis(200)).contains(delay)));
    }
}
