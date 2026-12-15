/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

const COUNTER_SLOTS: usize = 64;

#[repr(align(128))]
struct CounterSlot(AtomicIsize);

pub(crate) struct ServerThreadAllocator {
    slots: [CounterSlot; COUNTER_SLOTS],
    next_slot: AtomicUsize,
}

thread_local! {
    static IS_SERVER_RUNTIME_THREAD: Cell<bool> = const { Cell::new(false) };
    static THREAD_SLOT: Cell<usize> = const { Cell::new(usize::MAX) };
}

#[global_allocator]
static SERVER_HEAP_ALLOCATOR: ServerThreadAllocator = ServerThreadAllocator {
    slots: [const { CounterSlot(AtomicIsize::new(0)) }; COUNTER_SLOTS],
    next_slot: AtomicUsize::new(0),
};

impl ServerThreadAllocator {
    #[inline]
    fn record(&self, bytes: isize) {
        if !IS_SERVER_RUNTIME_THREAD.with(Cell::get) {
            return;
        }
        let slot = THREAD_SLOT.with(|slot| {
            if slot.get() == usize::MAX {
                slot.set(self.next_slot.fetch_add(1, Ordering::Relaxed) % COUNTER_SLOTS);
            }
            slot.get()
        });
        self.slots[slot].0.fetch_add(bytes, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for ServerThreadAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let allocated = unsafe { System.alloc(layout) };
        if !allocated.is_null() {
            self.record(layout.size() as isize);
        }
        allocated
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let allocated = unsafe { System.alloc_zeroed(layout) };
        if !allocated.is_null() {
            self.record(layout.size() as isize);
        }
        allocated
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        self.record(-(layout.size() as isize));
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        if !moved.is_null() {
            self.record(new_size as isize - layout.size() as isize);
        }
        moved
    }
}

#[derive(Default)]
pub(crate) struct ServerRuntime(Option<tokio::runtime::Runtime>);

impl ServerRuntime {
    pub fn handle(&self) -> &tokio::runtime::Handle {
        self.0
            .as_ref()
            .expect("the runtime runs until drop")
            .handle()
    }
}

impl Drop for ServerRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

pub(crate) fn build_counted_runtime() -> std::io::Result<ServerRuntime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .thread_name("speed-test-server")
        .on_thread_start(|| IS_SERVER_RUNTIME_THREAD.with(|counted| counted.set(true)))
        .enable_all()
        .build()
        .map(|runtime| ServerRuntime(Some(runtime)))
}

pub(crate) fn net_heap_bytes() -> isize {
    SERVER_HEAP_ALLOCATOR
        .slots
        .iter()
        .map(|slot| slot.0.load(Ordering::Relaxed))
        .sum()
}

pub(crate) struct HeapPeakSampler {
    stop: Arc<AtomicBool>,
    sampler: JoinHandle<isize>,
}

impl HeapPeakSampler {
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let sampler = std::thread::spawn(move || {
            let mut peak = net_heap_bytes();
            while !stopped.load(Ordering::Relaxed) {
                peak = peak.max(net_heap_bytes());
                std::thread::sleep(Duration::from_millis(1));
            }
            peak.max(net_heap_bytes())
        });
        Self { stop, sampler }
    }

    pub fn stop(self) -> isize {
        self.stop.store(true, Ordering::Relaxed);
        self.sampler.join().expect("the heap sampler thread ends")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_allocations_on_the_counted_runtime_are_counted() {
        let runtime = build_counted_runtime().unwrap();
        let before = net_heap_bytes();
        let harness_buffer = vec![0u8; 32 << 20];
        assert!(net_heap_bytes() - before < 32 << 20);
        let sampler = HeapPeakSampler::start();
        let server_task = runtime.handle().spawn(async { vec![1u8; 16 << 20] });
        let server_buffer = runtime.handle().block_on(server_task).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let peak = sampler.stop();
        assert!(peak - before >= 16 << 20);
        drop((harness_buffer, server_buffer));
    }
}
