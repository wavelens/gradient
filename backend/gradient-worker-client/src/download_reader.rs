/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Read a NAR from the file of a download that's still in progress. The reader can wait for bytes
//! that are not yet written to disk. A download that restarts after the first read can produce a
//! new file with different bytes than the ones already read. The reader then fails. Nothing checks
//! the bytes while the download runs. The consumer has to verify the NAR hash at the end.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt as _;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::nar_recv::NarPayload;

const MAX_DOWNLOAD_REMAINING_SECS_FOR_UPLOAD: u64 = 60;

/// The maximum total time for an upload that has already started to wait for download bytes. This
/// limit is shorter than the 300 seconds after which the server can abandon a silent upload.
const MAX_UPLOAD_WAIT_SECS: u64 = 120;

#[derive(Clone, Debug)]
pub struct SharedDownloadError(Arc<anyhow::Error>);

impl From<anyhow::Error> for SharedDownloadError {
    fn from(error: anyhow::Error) -> Self {
        Self(Arc::new(error))
    }
}

impl std::fmt::Display for SharedDownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the NAR download failed")
    }
}

impl std::error::Error for SharedDownloadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref().as_ref())
    }
}

#[derive(Clone, Default)]
struct DownloadState {
    file: Option<Arc<File>>,
    file_opened_at: Option<Instant>,
    start_count: u64,
    stored_bytes: u64,
    result: Option<Result<NarPayload, SharedDownloadError>>,
}

impl DownloadState {
    fn at_most_one_minute_left(&self, total_bytes: u64) -> bool {
        let Some(opened_at) = self.file_opened_at.filter(|_| self.stored_bytes > 0) else {
            return false;
        };
        let missing_bytes = total_bytes.saturating_sub(self.stored_bytes);
        opened_at.elapsed().as_secs_f64() * missing_bytes as f64
            <= MAX_DOWNLOAD_REMAINING_SECS_FOR_UPLOAD as f64 * self.stored_bytes as f64
    }
}

#[derive(Clone)]
pub struct DownloadStateSender(watch::Sender<DownloadState>);

impl DownloadStateSender {
    pub(crate) fn send_opened_file(&self, file: File) {
        self.0.send_modify(|state| {
            state.file = Some(Arc::new(file));
            state.file_opened_at = Some(Instant::now());
            state.start_count += 1;
            state.stored_bytes = 0;
        });
    }

    pub(crate) fn send_stored_bytes(&self, stored_bytes: u64) {
        self.0
            .send_modify(|state| state.stored_bytes = stored_bytes);
    }

    pub fn publish_final_result(&self, result: Result<NarPayload, SharedDownloadError>) {
        self.0.send_modify(|state| state.result = Some(result));
    }
}

#[derive(Clone)]
pub struct RunningDownload {
    states: watch::Receiver<DownloadState>,
    reader_blocked: watch::Sender<bool>,
}

pub fn create_download_pair() -> (DownloadStateSender, RunningDownload) {
    let (sender, receiver) = watch::channel(DownloadState::default());
    let download = RunningDownload {
        states: receiver,
        reader_blocked: watch::Sender::new(false),
    };
    (DownloadStateSender(sender), download)
}

impl RunningDownload {
    pub async fn wait_for_download(&self) -> Result<()> {
        self.wait_until(|_| false).await
    }

    pub async fn wait_until_at_most_one_minute_left(&self, total_bytes: u64) -> Result<()> {
        self.wait_until(|state| state.at_most_one_minute_left(total_bytes))
            .await
    }

    async fn wait_until(&self, reached: impl Fn(&DownloadState) -> bool) -> Result<()> {
        let mut states = self.states.clone();
        let state = states
            .wait_for(|state| state.result.is_some() || reached(state))
            .await
            .context("the NAR download ended without a result")?;
        match &state.result {
            Some(Err(e)) => Err(e.clone().into()),
            _ => Ok(()),
        }
    }

    pub fn start_count(&self) -> u64 {
        self.states.borrow().start_count
    }

    pub fn reader_blocked(&self) -> watch::Receiver<bool> {
        self.reader_blocked.subscribe()
    }

    pub fn reader(&self) -> RunningDownloadReader {
        RunningDownloadReader {
            states: self.states.clone(),
            reader_blocked: self.reader_blocked.clone(),
            start_count: 0,
            offset: 0,
            remaining_wait: Duration::from_secs(MAX_UPLOAD_WAIT_SECS),
        }
    }
}

pub struct RunningDownloadReader {
    states: watch::Receiver<DownloadState>,
    reader_blocked: watch::Sender<bool>,
    start_count: u64,
    offset: u64,
    remaining_wait: Duration,
}

impl RunningDownloadReader {
    fn wait_for_new_bytes(&mut self) -> io::Result<DownloadState> {
        let (offset, start_count) = (self.offset, self.start_count);
        let has_news = |state: &DownloadState| {
            state.result.is_some()
                || state.stored_bytes > offset
                || (offset > 0 && state.start_count != start_count)
        };
        let state = self.states.borrow().clone();
        if has_news(&state) {
            return Ok(state);
        }
        self.reader_blocked.send_replace(true);
        let waiting_since = Instant::now();
        let waited = Handle::current().block_on(async {
            tokio::time::timeout(self.remaining_wait, self.states.wait_for(has_news))
                .await
                .map(|state| state.map(|state| state.clone()))
        });
        self.reader_blocked.send_replace(false);
        self.remaining_wait = self.remaining_wait.saturating_sub(waiting_since.elapsed());
        waited
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "the upload waited more than {MAX_UPLOAD_WAIT_SECS} seconds for the NAR download"
                    ),
                )
            })?
            .map_err(|_| io::Error::other("the NAR download ended without a result"))
    }
}

impl Read for RunningDownloadReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let state = self.wait_for_new_bytes()?;
        if let Some(Err(e)) = &state.result {
            return Err(io::Error::other(e.clone()));
        }
        if self.offset > 0 && state.start_count != self.start_count {
            return Err(io::Error::other(
                "the NAR download started again during the upload",
            ));
        }
        self.start_count = state.start_count;
        let read = match (&state.result, &state.file) {
            (Some(Ok(NarPayload::Bytes(bytes))), _) => {
                let start = usize::try_from(self.offset).unwrap_or(usize::MAX);
                bytes.get(start..).unwrap_or_default().read(buf)?
            }
            (_, Some(file)) => file.read_at(buf, self.offset)?,
            (_, None) => return Err(io::ErrorKind::NotFound.into()),
        };
        if read == 0 && state.result.is_none() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.offset += read as u64;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "tests stand in for their peers by hand"
    )]

    use super::*;
    use crate::nar_recv::NarReceiver;

    const STORE_PATH: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-out";

    #[derive(Debug)]
    struct UpstreamGone;

    impl std::fmt::Display for UpstreamGone {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("upstream is gone")
        }
    }

    impl std::error::Error for UpstreamGone {}

    fn receiver(dir: &tempfile::TempDir) -> NarReceiver {
        NarReceiver::with_partial_store(gradient_storage::PartialStore::new(dir.path()).unwrap())
    }

    async fn read_some(
        mut reader: RunningDownloadReader,
        len: usize,
    ) -> (RunningDownloadReader, io::Result<Vec<u8>>) {
        tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::new();
            let read = (&mut reader).take(len as u64).read_to_end(&mut bytes);
            (reader, read.map(|_| bytes))
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn stored_bytes_are_readable_before_the_download_ends() {
        let dir = tempfile::tempdir().unwrap();
        let (sender, download) = create_download_pair();
        let mut sink = receiver(&dir)
            .stage_download("job", STORE_PATH)
            .await
            .unwrap();
        sink.announce_file_and_byte_counts(sender.clone())
            .await
            .unwrap();

        sink.append(b"first ").await.unwrap();
        let (reader, first) = read_some(download.reader(), 6).await;
        assert_eq!(first.unwrap(), b"first ");

        let waiting = tokio::spawn(read_some(reader, 100));
        sink.append(b"second").await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "the end is unknown");
        sender.publish_final_result(Ok(sink.finish().await.unwrap()));
        assert_eq!(waiting.await.unwrap().1.unwrap(), b"second");

        let (_, again) = read_some(download.reader(), 100).await;
        assert_eq!(again.unwrap(), b"first second");
    }

    #[tokio::test]
    async fn a_repeated_download_ends_a_reader_that_has_read_the_first_file() {
        let dir = tempfile::tempdir().unwrap();
        let (sender, download) = create_download_pair();
        let receiver = receiver(&dir);
        let mut broken = receiver.stage_download("job", STORE_PATH).await.unwrap();
        broken
            .announce_file_and_byte_counts(sender.clone())
            .await
            .unwrap();
        broken.append(b"0123456").await.unwrap();
        let (reader, _) = read_some(download.reader(), 7).await;
        broken.remove_partial_file().await;

        let mut whole = receiver.stage_download("job", STORE_PATH).await.unwrap();
        whole
            .announce_file_and_byte_counts(sender.clone())
            .await
            .unwrap();
        whole.append(b"0123").await.unwrap();
        assert!(read_some(reader, 3).await.1.is_err());

        assert_eq!(download.start_count(), 2);
        assert_eq!(read_some(download.reader(), 4).await.1.unwrap(), b"0123");
    }

    #[tokio::test]
    async fn a_repeated_download_that_already_ended_is_no_end_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (sender, download) = create_download_pair();
        let receiver = receiver(&dir);
        let mut broken = receiver.stage_download("job", STORE_PATH).await.unwrap();
        broken
            .announce_file_and_byte_counts(sender.clone())
            .await
            .unwrap();
        broken.append(b"0123456").await.unwrap();
        let (reader, _) = read_some(download.reader(), 7).await;
        broken.remove_partial_file().await;

        let mut whole = receiver.stage_download("job", STORE_PATH).await.unwrap();
        whole
            .announce_file_and_byte_counts(sender.clone())
            .await
            .unwrap();
        whole.append(b"0123").await.unwrap();
        sender.publish_final_result(Ok(whole.finish().await.unwrap()));

        assert!(read_some(reader, 1).await.1.is_err());
        assert_eq!(read_some(download.reader(), 9).await.1.unwrap(), b"0123");
    }

    #[tokio::test]
    async fn a_download_in_memory_is_read_after_its_end() {
        let (sender, download) = create_download_pair();
        let mut sink = NarReceiver::new()
            .stage_download("job", STORE_PATH)
            .await
            .unwrap();
        sink.announce_file_and_byte_counts(sender.clone())
            .await
            .unwrap();
        sink.append(b"nar").await.unwrap();
        let waiting = tokio::spawn({
            let download = download.clone();
            async move { download.wait_until_at_most_one_minute_left(3).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());

        sender.publish_final_result(Ok(sink.finish().await.unwrap()));

        waiting.await.unwrap().unwrap();
        assert_eq!(
            read_some(download.reader(), 10).await.1.unwrap(),
            b"nar".to_vec()
        );
    }

    #[tokio::test]
    async fn every_reader_gets_the_cause_of_a_failed_download() {
        let (sender, download) = create_download_pair();
        let waiting = tokio::spawn(read_some(download.reader(), 1));
        let error = anyhow::Error::new(UpstreamGone).context("download");
        sender.publish_final_result(Err(error.into()));

        let read = anyhow::Error::new(waiting.await.unwrap().1.unwrap_err());
        assert!(read.chain().any(|c| c.is::<UpstreamGone>()), "{read:?}");
        for _ in 0..2 {
            let error = download.wait_for_download().await.unwrap_err();
            assert_eq!(
                format!("{error:#}"),
                "the NAR download failed: download: upstream is gone"
            );
            assert!(error.chain().any(|c| c.is::<UpstreamGone>()));
        }
    }

    #[tokio::test]
    async fn an_abandoned_download_wakes_its_readers() {
        let (sender, download) = create_download_pair();
        let waiting = tokio::spawn(read_some(download.reader(), 1));
        drop(sender);

        assert!(waiting.await.unwrap().1.is_err());
        assert!(download.wait_for_download().await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn an_upload_starts_only_when_at_most_one_minute_is_left() {
        let (sender, download) = create_download_pair();
        sender.send_opened_file(tempfile::tempfile().unwrap());
        let mut waiting = std::pin::pin!(download.wait_until_at_most_one_minute_left(1000));

        for (secs, stored_bytes, starts) in [
            (10, 100, false),
            (10, 200, false),
            (60, 400, false),
            (60, 750, true),
        ] {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            sender.send_stored_bytes(stored_bytes);
            let started = tokio::time::timeout(Duration::from_millis(1), waiting.as_mut()).await;
            assert_eq!(started.is_ok(), starts, "{stored_bytes} bytes");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_waits_a_limited_time_in_total() {
        let (sender, download) = create_download_pair();
        let mut file = tempfile::tempfile().unwrap();
        io::Write::write_all(&mut file, b"ab").unwrap();
        sender.send_opened_file(file);

        let reading = tokio::spawn(read_some(download.reader(), 3));
        for stored_bytes in [1, 2] {
            tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(50)))
                .await
                .unwrap();
            tokio::time::advance(Duration::from_secs(50)).await;
            assert!(!reading.is_finished());
            sender.send_stored_bytes(stored_bytes);
        }
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(50)))
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(21)).await;

        let error = reading.await.unwrap().1.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
