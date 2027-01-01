// SPDX-License-Identifier: MIT
//! What bounds an analyzer that outlives the process that started it.
//!
//! The caller stops an analyzer at its deadline and when a job is cancelled.
//! A caller that is ended from outside can do neither.

#[cfg(windows)]
pub(crate) use windows::Job;
#[cfg(windows)]
mod windows {
    use std::{
        ffi::c_void,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
        process::Child,
        ptr::null,
    };

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimits {
        process_user_time: i64,
        job_user_time: i64,
        flags: u32,
        minimum_working_set: usize,
        maximum_working_set: usize,
        active_processes: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }
    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io: [u64; 6],
        process_memory: usize,
        job_memory: usize,
        peak_process_memory: usize,
        peak_job_memory: usize,
    }
    /// `JobObjectExtendedLimitInformation`.
    const EXTENDED_LIMITS: u32 = 9;
    const KILL_ON_JOB_CLOSE: u32 = 0x2000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(security: *const c_void, name: *const u16) -> RawHandle;
        fn SetInformationJobObject(
            job: RawHandle,
            class: u32,
            information: *const c_void,
            length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: RawHandle, process: RawHandle) -> i32;
    }

    /// A job that holds one analyzer and what it starts, and ends them when
    /// its only handle is closed. The system does that for a caller that is
    /// ended as well. Neither the caller nor any other child of it belongs to
    /// the job, and the job sets no other limit.
    pub(crate) struct Job(#[allow(dead_code)] OwnedHandle);
    impl Job {
        /// An analyzer that cannot be put into a job runs as it did without.
        ///
        /// Call this before the analyzer is sent its request. Until then a
        /// caller that ends leaves it an input that is closed, and it ends by
        /// itself. So there is no moment at which it could work unbounded,
        /// and it need not be created suspended, which could leave behind a
        /// process that never runs.
        pub(crate) fn around(analyzer: &Child) -> Option<Self> {
            #[cfg(test)]
            if super::tests::WITHOUT_JOB.get() {
                return None;
            }
            // SAFETY: both pointers may be null. Nobody inherits the handle.
            let job = unsafe { CreateJobObjectW(null(), null()) };
            if job.is_null() {
                return None;
            }
            // SAFETY: the handle was just created and has no other owner.
            let job = Self(unsafe { OwnedHandle::from_raw_handle(job) });
            let mut limits = ExtendedLimits::default();
            limits.basic.flags = KILL_ON_JOB_CLOSE;
            // SAFETY: the record has the layout that the class names, and
            // both handles stay open during the calls.
            let bounded = unsafe {
                SetInformationJobObject(
                    job.0.as_raw_handle(),
                    EXTENDED_LIMITS,
                    (&raw const limits).cast(),
                    size_of::<ExtendedLimits>() as u32,
                ) != 0
                    && AssignProcessToJobObject(job.0.as_raw_handle(), analyzer.as_raw_handle())
                        != 0
            };
            bounded.then_some(job)
        }
    }
}

/// The processor time an analyzer may use, in seconds. It gets 35 seconds on
/// two threads while its caller lives, so one that is still of use to anybody
/// never comes near this. What it bounds is an analyzer whose caller is gone.
#[cfg(unix)]
pub(crate) const PROCESSOR_SECONDS: libc::rlim_t = 120;

/// Bounds the processor time of this process and of the program it runs next.
/// A stricter limit that it was started with stays, and a system that refuses
/// leaves it without one, as before.
///
/// For a child between its creation and its program: a child of a threaded
/// process may take no lock and allocate nothing there. Both calls go straight
/// to the system.
#[cfg(unix)]
pub(crate) fn limit_processor_time(seconds: libc::rlim_t) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the record is valid for both calls and nothing else is touched.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_CPU, &mut limit) == 0 {
            // With both the same, the system ends the process outright. At
            // the lower one alone it may write a core file, which would hold
            // what the analyzer has read.
            limit.rlim_max = limit.rlim_max.min(seconds);
            limit.rlim_cur = limit.rlim_cur.min(seconds);
            libc::setrlimit(libc::RLIMIT_CPU, &limit);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #[cfg(windows)]
    thread_local! {
        /// Stands for a system that refuses to put an analyzer into a job.
        pub(crate) static WITHOUT_JOB: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[cfg(windows)]
    #[test]
    fn closing_the_job_ends_what_is_in_it_and_a_finished_process_gets_none() {
        use std::{
            process::{Command, Stdio},
            time::{Duration, Instant},
        };
        let start = |argument: &str| {
            Command::new("cmd")
                .args(["/d", "/q", argument])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        };
        let mut waiting = start("/k");
        // It would end by itself once this is closed.
        let input = waiting.stdin.take();
        let job = super::Job::around(&waiting).expect("a job");
        std::thread::sleep(Duration::from_millis(100));
        assert!(waiting.try_wait().unwrap().is_none());
        drop(job);
        let deadline = Instant::now() + Duration::from_secs(20);
        while waiting.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "closing the job ended nothing");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(input);
        let mut finished = start("/k");
        finished.wait().unwrap();
        assert!(super::Job::around(&finished).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_uses_up_its_processor_time_is_ended() {
        use std::{
            os::unix::process::{CommandExt, ExitStatusExt},
            process::Command,
            time::{Duration, Instant},
        };
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "while :; do :; done"]);
        // SAFETY: the function is made for this place.
        unsafe {
            command.pre_exec(|| {
                super::limit_processor_time(1);
                Ok(())
            });
        }
        let mut process = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = process.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = process.kill();
                let _ = process.wait();
                panic!("the limit ended nothing");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // Linux ends it with the one and macOS with the other.
        let signal = status.signal();
        assert!(
            matches!(signal, Some(libc::SIGKILL | libc::SIGXCPU)),
            "{status}"
        );
        assert!(!status.core_dumped());
    }
}
