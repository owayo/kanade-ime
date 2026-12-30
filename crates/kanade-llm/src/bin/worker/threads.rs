// SPDX-License-Identifier: MIT
//! CPU budget shared by qualification and live inference.
use kanade_llm::limits;
use std::time::{Duration, Instant};

/// A delayed pool thread can stall each layer of every subsequent decode.
/// Avoid the barriers for the rest of this request and nearby requests.
/// Only timings survive a request, never the batch or its contents.
pub(super) struct Backoff {
    normal: u8,
    serial: Option<Serial>,
}

struct Serial {
    since: Instant,
    last_batch: Instant,
}

impl Backoff {
    pub(super) fn new(normal: u8) -> Self {
        Self {
            normal,
            serial: None,
        }
    }

    /// A slow cold start can leave little time for the first decode.
    /// Avoid waiting for a second stall in that request.
    pub(super) fn loaded(&mut self, setup: Duration, now: Instant) -> Option<u8> {
        if self.normal > 1 && setup >= Duration::from_millis(125) {
            self.enter_serial(now)
        } else {
            None
        }
    }

    /// Restore parallelism between requests only. If the probe stalls,
    /// the very next batch can switch back to serial execution.
    pub(super) fn begin(&mut self, now: Instant) -> Option<u8> {
        let serial = self.serial.as_ref()?;
        let elapsed = now.duration_since(serial.since);
        // Probing every three seconds can repeatedly stall a busy queue.
        // Prefer a gap between conversions, but still probe on long bursts.
        if elapsed < Duration::from_secs(3)
            || (elapsed < Duration::from_secs(30)
                && now.duration_since(serial.last_batch) < Duration::from_millis(400))
        {
            return None;
        }
        self.serial = None;
        Some(self.normal)
    }

    pub(super) fn observe(&mut self, started: Instant, now: Instant, tokens: usize) -> Option<u8> {
        if let Some(serial) = self.serial.as_mut() {
            serial.last_batch = now;
            return None;
        }
        if self.normal <= 1 {
            return None;
        }
        // A long prompt can take longer than a search step even on an idle
        // host. Keep the threshold well below a full scoring budget.
        let stall = if tokens > 16 { 70 } else { 32 };
        if now.duration_since(started) < Duration::from_millis(stall) {
            return None;
        }
        self.enter_serial(now)
    }

    fn enter_serial(&mut self, now: Instant) -> Option<u8> {
        self.serial = Some(Serial {
            since: now,
            last_batch: now,
        });
        Some(1)
    }
}

pub(super) fn for_worker(requested: u8) -> u8 {
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    #[cfg(windows)]
    let available = available.min(process_affinity_count().unwrap_or(available));
    for_cpu_count(requested, available)
}

fn for_cpu_count(requested: u8, available: usize) -> u8 {
    // The IME and the foreground application share these CPUs with inference.
    // A four-thread ggml pool on three logical CPUs can exhaust the scoring budget
    // waiting for other pool threads even when one thread finishes in time.
    let limit = (available / 2).clamp(1, usize::from(limits::THREADS));
    requested.clamp(1, limit as u8)
}

#[cfg(windows)]
fn process_affinity_count() -> Option<usize> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessAffinityMask(
            process: *mut c_void,
            mask: *mut usize,
            system: *mut usize,
        ) -> i32;
    }
    // available_parallelism can report the entire machine for a process
    // confined to a smaller mask. A process spanning groups can have no mask.
    let (mut mask, mut system) = (0, 0);
    // SAFETY: the pseudo-handle names this process and both outputs are live.
    let ok = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut mask, &mut system) };
    (ok != 0 && mask != 0).then_some(mask.count_ones() as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_batch_reduces_threads_until_a_later_request() {
        let mut policy = Backoff::new(3);
        let start = Instant::now();
        let slow = start + Duration::from_millis(40);
        assert_eq!(policy.begin(start), None);
        assert_eq!(policy.observe(start, slow, 40), None);
        assert_eq!(policy.observe(start, slow, 2), Some(1));
        assert_eq!(policy.begin(slow), None);
        let next = slow + Duration::from_secs(3);
        assert_eq!(policy.begin(next - Duration::from_millis(1)), None);
        assert_eq!(policy.begin(next), Some(3));
        assert_eq!(policy.begin(next), None);
        assert_eq!(policy.observe(start, slow, 2), Some(1));
    }

    #[test]
    fn serial_batches_defer_the_probe_until_a_pause_or_the_limit() {
        let start = Instant::now();
        let slow = start + Duration::from_millis(80);
        for (seconds, pause) in [(5, 400), (30, 1)] {
            let mut policy = Backoff::new(2);
            assert_eq!(policy.observe(start, slow, 32), Some(1));
            let probe = slow + Duration::from_secs(seconds);
            let last = probe - Duration::from_millis(pause);
            assert_eq!(policy.observe(slow, last, 2), None);
            assert_eq!(policy.begin(probe - Duration::from_millis(1)), None);
            assert_eq!(policy.begin(probe), Some(2));
            assert_eq!(policy.begin(probe), None);
        }
    }

    #[test]
    fn only_a_slow_cold_start_reduces_the_first_request() {
        let start = Instant::now();
        let mut policy = Backoff::new(2);
        let slow = start + Duration::from_millis(125);
        let setup = Duration::from_millis(50);
        let ready = start + setup + Duration::from_millis(100);
        assert_eq!(policy.loaded(setup, ready), None);
        assert_eq!(policy.begin(ready), None);

        let setup = slow.duration_since(start);
        assert_eq!(Backoff::new(1).loaded(setup, slow), None);
        assert_eq!(policy.loaded(setup, slow), Some(1));
        assert_eq!(policy.begin(slow), None);
        assert_eq!(policy.begin(slow + Duration::from_secs(3)), Some(2));
    }

    #[test]
    fn fast_batches_and_serial_workers_leave_the_pool_alone() {
        let start = Instant::now();
        let slow = start + Duration::from_millis(80);
        assert_eq!(Backoff::new(1).observe(start, slow, 1), None);
        let mut policy = Backoff::new(2);
        assert_eq!(policy.observe(start, start, 1), None);
        assert_eq!(policy.observe(start, slow, 32), Some(1));
    }

    #[test]
    fn inference_respects_the_host_and_the_requested_limit() {
        for (available, expected) in [(1, 1), (2, 1), (3, 1), (4, 2), (6, 3), (8, 4), (128, 4)] {
            assert_eq!(for_cpu_count(4, available), expected);
        }
        assert_eq!(for_cpu_count(1, 16), 1);
        assert_eq!(for_cpu_count(0, 16), 1);
        assert_eq!(for_cpu_count(u8::MAX, 16), limits::THREADS);
    }
}
