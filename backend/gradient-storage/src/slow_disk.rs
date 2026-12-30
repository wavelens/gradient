/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;
use tracing::warn;

const SLOW_SAVE_DURATION: Duration = Duration::from_secs(5);
const SLOW_DISK_WARNING_INTERVAL: Duration = Duration::from_secs(60);
#[cfg(not(test))]
static LAST_SLOW_DISK_WARNING: Mutex<Option<Instant>> = Mutex::new(None);

#[cfg(test)]
thread_local! {
    static LAST_SLOW_DISK_WARNING: Mutex<Option<Instant>> = const { Mutex::new(None) };
    static DISK_DELAY: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(Duration::ZERO) };
}

pub(crate) async fn warn_when_saving_is_slow<T>(save: impl Future<Output = T>) -> T {
    let started = Instant::now();
    #[cfg(test)]
    tokio::time::sleep(DISK_DELAY.get()).await;
    let saved = save.await;
    let waited = started.elapsed();
    if waited > SLOW_SAVE_DURATION {
        #[cfg(not(test))]
        let is_due = slow_disk_warning_is_due(&LAST_SLOW_DISK_WARNING, Instant::now());
        #[cfg(test)]
        let is_due =
            LAST_SLOW_DISK_WARNING.with(|last| slow_disk_warning_is_due(last, Instant::now()));
        if is_due {
            warn!(
                seconds = waited.as_secs(),
                "Saving an upload took longer than 5 seconds because the disk of this server is slow. Uploads and builds wait for the disk."
            );
        }
    }
    saved
}

fn slow_disk_warning_is_due(last: &Mutex<Option<Instant>>, now: Instant) -> bool {
    let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
    let due = last.is_none_or(|at| now.duration_since(at) >= SLOW_DISK_WARNING_INTERVAL);
    if due {
        *last = Some(now);
    }
    due
}

#[cfg(test)]
mod tests {
    use super::{DISK_DELAY, warn_when_saving_is_slow};
    use crate::{NarStore, PartialStore};
    use bytes::Bytes;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Clone, Default)]
    struct LogLines(Arc<Mutex<Vec<String>>>);

    impl std::io::Write for LogLines {
        fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(line).into_owned());
            Ok(line.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl LogLines {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn each_slow_way_to_save_an_upload_warns_at_most_once_a_minute() {
        let directory = tempfile::TempDir::new().unwrap();
        let store = NarStore::local(&directory.path().join("store")).unwrap();
        let partials = PartialStore::new(directory.path().join("partial")).unwrap();
        let lines = LogLines::default();
        let writer = lines.clone();
        // With a single subscriber, tracing only asks the thread that reaches a log line first.
        // A slow save in another test could then disable the warning here.
        let _second_subscriber = tracing::Dispatch::new(tracing_subscriber::registry());
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .with_writer(move || writer.clone())
                .finish(),
        );
        let save_batch = async |key: &str| {
            store
                .write_batch_and_sync(vec![(key.repeat(32), Bytes::from_static(b"nar"))])
                .await
                .unwrap();
        };
        let assert_one_warning = |name: &str, seconds: &str| {
            let logged = lines.take();
            assert_eq!(logged.len(), 1, "{name}: {logged:?}");
            assert!(
                logged[0].contains("WARN") && logged[0].contains("disk"),
                "{name}: {logged:?}"
            );
            assert!(
                logged[0].contains(&format!("seconds={seconds}")),
                "{name}: {logged:?}"
            );
        };

        DISK_DELAY.set(Duration::from_secs(4));
        save_batch("a").await;
        assert_eq!(lines.take(), Vec::<String>::new());

        std::thread::spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .unwrap();
            DISK_DELAY.set(Duration::from_secs(7));
            runtime.block_on(warn_when_saving_is_slow(async {}));
        })
        .join()
        .unwrap();

        DISK_DELAY.set(Duration::from_secs(7));
        save_batch("b").await;
        assert_one_warning("batch", "7");
        save_batch("c").await;
        assert_eq!(lines.take(), Vec::<String>::new());

        tokio::time::advance(Duration::from_secs(60)).await;
        let mut partial = partials.open_writer("d", "token", 0, 0).await.unwrap();
        partial.append(0, b"nar").await.unwrap();
        let staged = partial.finish().await.unwrap();
        assert_one_warning("partial file", "7");

        tokio::time::advance(Duration::from_secs(60)).await;
        store
            .adopt_file(&"d".repeat(32), &staged.path)
            .await
            .unwrap();
        assert_one_warning("adopted file", "7");
    }
}
