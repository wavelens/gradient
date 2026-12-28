/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::count::clamp_to_u32;
use gradient_util::sync::Mutex;
use gradient_wire::types::{JobPhase, JobPhaseSpan};
use gradient_worker_client::throughput::AllWaitingTimer;

/// A large eval is pushing one NAR per closure member. An uncapped timeline would put tens of
/// thousands of spans into the terminal message and the database.
const MAX_SPANS: usize = 2_000;

pub struct JobTimeline {
    shared: Arc<SharedSpans>,
    nesting: Mutex<Vec<u32>>,
}

struct SharedSpans {
    start: Instant,
    spans: Mutex<Vec<JobPhaseSpan>>,
    open: Mutex<Vec<u32>>,
    dropped: Mutex<u64>,
    uploads: Mutex<AllWaitingTimer>,
}

impl SharedSpans {
    fn phase_elapsed_without_upload_wait_ms(&self, phase: JobPhase, now: Instant) -> u64 {
        let mut elapsed = now.saturating_duration_since(self.start);
        if is_upload_phase(phase) {
            elapsed = elapsed.saturating_sub(self.uploads.lock().total_at(now));
        }
        clamp_to_ms(elapsed)
    }
}

fn clamp_to_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn is_upload_phase(phase: JobPhase) -> bool {
    matches!(
        phase,
        JobPhase::Compress
            | JobPhase::UploadWait
            | JobPhase::NarPush
            | JobPhase::NarCompress
            | JobPhase::SendingNarBytes
            | JobPhase::NarStoreWait
    )
}

impl JobTimeline {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::new(SharedSpans {
                start: Instant::now(),
                spans: Mutex::new(Vec::new()),
                open: Mutex::new(Vec::new()),
                dropped: Mutex::new(0),
                uploads: Mutex::default(),
            }),
            nesting: Mutex::new(Vec::new()),
        })
    }

    pub fn concurrent(&self) -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::clone(&self.shared),
            nesting: Mutex::new(self.nesting.lock().clone()),
        })
    }

    pub fn enter(self: &Arc<Self>, phase: JobPhase) -> PhaseGuard {
        let start_ms = self
            .shared
            .phase_elapsed_without_upload_wait_ms(phase, Instant::now());
        let parent = self.nesting.lock().last().copied();
        let index = {
            let mut spans = self.shared.spans.lock();
            if spans.len() >= MAX_SPANS {
                *self.shared.dropped.lock() += 1;
                None
            } else {
                spans.push(JobPhaseSpan {
                    phase,
                    start_ms,
                    end_ms: start_ms,
                    parent,
                    ..Default::default()
                });
                Some(clamp_to_u32(spans.len() - 1))
            }
        };
        if let Some(index) = index {
            self.shared.open.lock().push(index);
            self.nesting.lock().push(index);
        }

        PhaseGuard {
            timeline: Arc::clone(self),
            index,
            paths: 0,
            bytes: 0,
        }
    }

    pub(crate) fn track_unfinished_upload(&self) -> PendingUpload {
        self.shared.uploads.lock().start_transfer(Instant::now());
        PendingUpload {
            shared: Arc::clone(&self.shared),
            waiting: false,
        }
    }

    pub fn dropped(&self) -> u64 {
        *self.shared.dropped.lock()
    }

    pub fn snapshot(&self) -> TimelineSnapshot {
        let now = Instant::now();
        let shared = &self.shared;
        let elapsed_ms = clamp_to_ms(now.saturating_duration_since(shared.start));
        let upload_wait_ms = clamp_to_ms(shared.uploads.lock().total_at(now));
        let open = shared.open.lock().clone();
        let mut spans = shared.spans.lock().clone();
        for index in open {
            if let Some(span) = spans.get_mut(index as usize) {
                span.end_ms = shared.phase_elapsed_without_upload_wait_ms(span.phase, now);
            }
        }
        // The recorded times for the upload phases don't include the time that all incomplete
        // uploads waited for their download. That total time is added to the start and end of these
        // phases, so their length and nesting stay correct.
        for span in &mut spans {
            if is_upload_phase(span.phase) {
                span.start_ms += upload_wait_ms;
                span.end_ms += upload_wait_ms;
            }
        }

        TimelineSnapshot { spans, elapsed_ms }
    }
}

pub struct TimelineSnapshot {
    pub spans: Vec<JobPhaseSpan>,
    pub elapsed_ms: u64,
}

pub struct PhaseGuard {
    timeline: Arc<JobTimeline>,
    index: Option<u32>,
    paths: u32,
    bytes: u64,
}

impl PhaseGuard {
    pub fn record(&mut self, paths: u32, bytes: u64) {
        self.paths = self.paths.saturating_add(paths);
        self.bytes = self.bytes.saturating_add(bytes);
    }
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        let Some(index) = self.index else {
            return;
        };

        let shared = &self.timeline.shared;
        if let Some(span) = shared.spans.lock().get_mut(index as usize) {
            span.end_ms = shared.phase_elapsed_without_upload_wait_ms(span.phase, Instant::now());
            span.paths = self.paths;
            span.bytes = self.bytes;
        }

        // Spans are removed by identity rather than popped. Concurrent phases inside one job would
        // otherwise close each other's spans.
        self.timeline.shared.open.lock().retain(|i| *i != index);
        self.timeline.nesting.lock().retain(|i| *i != index);
    }
}

pub(crate) struct PendingUpload {
    shared: Arc<SharedSpans>,
    waiting: bool,
}

impl PendingUpload {
    pub(crate) fn set_waiting_for_download(&mut self, waiting: bool) {
        let was_waiting = std::mem::replace(&mut self.waiting, waiting);
        self.shared
            .uploads
            .lock()
            .set_waiting_for_download(was_waiting, waiting, Instant::now());
    }
}

impl Drop for PendingUpload {
    fn drop(&mut self) {
        self.shared
            .uploads
            .lock()
            .finish_transfer(self.waiting, Instant::now());
    }
}

pub(crate) struct PhaseSpan {
    timeline: Arc<JobTimeline>,
    phase: JobPhase,
    pub(crate) running: usize,
    span: Option<PhaseGuard>,
}

impl PhaseSpan {
    pub(crate) fn new(timeline: &JobTimeline, phase: JobPhase) -> Self {
        Self {
            timeline: timeline.concurrent(),
            phase,
            running: 0,
            span: None,
        }
    }

    pub(crate) fn begin_step(&mut self) {
        self.running += 1;
        self.span
            .get_or_insert_with(|| self.timeline.enter(self.phase));
    }

    pub(crate) fn finish_step(&mut self, paths: usize, bytes: u64) {
        self.running -= 1;
        if let Some(span) = &mut self.span {
            span.record(clamp_to_u32(paths), bytes);
        }
        if self.running == 0 {
            self.span = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_inner_span_records_its_parent() {
        let t = JobTimeline::new();
        {
            let _outer = t.enter(JobPhase::Compress);
            let _inner = t.enter(JobPhase::NarPush);
        }

        let spans = t.snapshot().spans;
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].phase, JobPhase::Compress);
        assert_eq!(spans[0].parent, None);
        assert_eq!(spans[1].phase, JobPhase::NarPush);
        assert_eq!(spans[1].parent, Some(0));
    }

    #[test]
    fn siblings_share_the_enclosing_parent() {
        let t = JobTimeline::new();
        let _outer = t.enter(JobPhase::Compress);
        drop(t.enter(JobPhase::NarPush));
        drop(t.enter(JobPhase::NarPush));

        let spans = t.snapshot().spans;
        assert_eq!(spans[1].parent, Some(0));
        assert_eq!(spans[2].parent, Some(0));
    }

    #[test]
    fn concurrent_work_nests_its_phases_apart_from_the_caller() {
        let t = JobTimeline::new();
        let push = t.concurrent();
        let _upload = push.enter(JobPhase::PushInputs);
        let _eval = t.enter(JobPhase::EvalDerivations);
        let _nar = push.enter(JobPhase::NarPush);
        let _drv = t.enter(JobPhase::DrvClosurePush);

        let spans = t.snapshot().spans;
        assert_eq!(spans.len(), 4);
        assert_eq!(spans[0].parent, None);
        assert_eq!(spans[1].parent, None);
        assert_eq!(spans[2].parent, Some(0));
        assert_eq!(spans[3].parent, Some(1));
    }

    #[test]
    fn the_snapshot_closes_open_spans_of_concurrent_work() {
        let t = JobTimeline::new();
        let push = t.concurrent();
        let _upload = push.enter(JobPhase::PushInputs);
        std::thread::sleep(std::time::Duration::from_millis(2));

        let snapshot = t.snapshot();
        assert_eq!(snapshot.spans[0].end_ms, snapshot.elapsed_ms);
    }

    #[test]
    fn upload_phases_leave_out_the_time_in_which_every_upload_waits() {
        let pause = Duration::from_millis(50);
        let t = JobTimeline::new();
        let fetch = t.concurrent().enter(JobPhase::SubstituteFetch);
        let compress = t.enter(JobPhase::Compress);
        let push = t.enter(JobPhase::NarPush);
        let mut first = t.track_unfinished_upload();
        let mut second = t.track_unfinished_upload();
        first.set_waiting_for_download(true);
        std::thread::sleep(pause);
        second.set_waiting_for_download(true);
        std::thread::sleep(pause * 4);
        drop(first);
        second.set_waiting_for_download(false);
        std::thread::sleep(pause);
        drop((second, push, compress, fetch));

        let TimelineSnapshot { spans, elapsed_ms } = t.snapshot();
        let duration = |i: usize| spans[i].end_ms - spans[i].start_ms;
        assert!(duration(0) >= 300, "{spans:?}");
        for upload in [1, 2] {
            assert!(duration(upload) >= 98, "{spans:?}");
            assert!(duration(0) - duration(upload) >= 198, "{spans:?}");
        }
        assert!(spans[1].start_ms <= spans[2].start_ms);
        assert!(spans[2].end_ms <= spans[1].end_ms && spans[1].end_ms <= elapsed_ms);
    }

    #[test]
    fn an_open_span_is_closed_by_the_snapshot() {
        let t = JobTimeline::new();
        let _open = t.enter(JobPhase::Build);

        let spans = t.snapshot().spans;
        assert_eq!(spans.len(), 1);
        assert!(spans[0].end_ms >= spans[0].start_ms);
    }

    #[test]
    fn offsets_are_monotonic_from_job_start() {
        let t = JobTimeline::new();
        let first = {
            drop(t.enter(JobPhase::Fetch));
            t.snapshot().spans[0]
        };
        std::thread::sleep(std::time::Duration::from_millis(5));
        drop(t.enter(JobPhase::EvalFlake));

        let spans = t.snapshot().spans;
        assert_eq!(spans[0].start_ms, first.start_ms);
        assert!(spans[1].start_ms >= spans[0].end_ms);
    }

    #[test]
    fn the_span_cap_bounds_the_timeline() {
        let t = JobTimeline::new();
        for _ in 0..MAX_SPANS + 10 {
            drop(t.enter(JobPhase::NarPush));
        }

        assert_eq!(t.snapshot().spans.len(), MAX_SPANS);
        assert_eq!(t.dropped(), 10);
    }

    #[test]
    fn the_snapshot_clock_covers_every_span() {
        let t = JobTimeline::new();
        drop(t.enter(JobPhase::Prefetch));
        let _open = t.enter(JobPhase::Build);
        std::thread::sleep(std::time::Duration::from_millis(2));

        let snapshot = t.snapshot();
        let last_end = snapshot.spans.iter().map(|s| s.end_ms).max().unwrap();
        assert_eq!(snapshot.elapsed_ms, last_end);
    }

    #[test]
    fn a_capped_guard_leaves_nesting_intact() {
        let t = JobTimeline::new();
        let _outer = t.enter(JobPhase::Compress);
        for _ in 0..MAX_SPANS + 5 {
            drop(t.enter(JobPhase::NarPush));
        }
        drop(t.enter(JobPhase::NarPush));

        let spans = t.snapshot().spans;
        assert_eq!(spans.len(), MAX_SPANS);
        assert!(
            spans[1..].iter().all(|s| s.parent == Some(0)),
            "a dropped span must not become a parent"
        );
    }
}
