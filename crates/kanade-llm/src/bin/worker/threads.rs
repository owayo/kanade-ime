// SPDX-License-Identifier: MIT
//! CPU budget shared by qualification and live inference.
use kanade_llm::limits;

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
    fn inference_respects_the_host_and_the_requested_limit() {
        for (available, expected) in [(1, 1), (2, 1), (3, 1), (4, 2), (6, 3), (8, 4), (128, 4)] {
            assert_eq!(for_cpu_count(4, available), expected);
        }
        assert_eq!(for_cpu_count(1, 16), 1);
        assert_eq!(for_cpu_count(0, 16), 1);
        assert_eq!(for_cpu_count(u8::MAX, 16), limits::THREADS);
    }
}
