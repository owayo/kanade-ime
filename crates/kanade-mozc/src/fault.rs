// SPDX-License-Identifier: MIT
//! A deliberate delay for the tests of worker replacement. Compiled only with
//! the `fault-injection` feature, which no shipped build enables.
//!
//! The delay is taken on the transport thread, after the real worker answered
//! and before the caller is told. The worker, its profile and the frames on
//! its pipe are untouched; only the caller's wait grows, exactly as it does
//! when a cold process under load answers late.
use super::Step;
use std::{
    cell::Cell,
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

/// Holds back the final history sync during worker startup. The value is
/// `<first>-<last>:<milliseconds>`: the live workers, counted from one as this process starts
/// them, and the delay. Probe workers are not counted.
pub const SLOW_CONFIGURATION: &str = "KANADE_FAULT_SLOW_CONFIGURATION";
/// A file that receives one line for each reply held back, so a test can tell
/// that the delay it asked for was met.
pub const RECORD: &str = "KANADE_FAULT_RECORD";
/// Makes reading the artifact of every live worker take this many
/// milliseconds longer, as a busy disk does at sign-in. The wait is taken
/// where the file is read, before any process exists.
pub const SLOW_VERIFICATION: &str = "KANADE_FAULT_SLOW_VERIFICATION";

/// Waits as `SLOW_VERIFICATION` says, if it says anything.
pub(crate) fn hold_verification() {
    let planned = std::env::var(SLOW_VERIFICATION).ok();
    if let Some(delay) = planned.and_then(|delay| delay.parse().ok()) {
        std::thread::sleep(Duration::from_millis(delay));
    }
}

thread_local! {
    static CALLS: Cell<usize> = const { Cell::new(0) };
}

/// Successful synchronous exchanges on the calling test thread. This
/// excludes parallel tests and never retains a request or reply.
pub fn worker_calls() -> usize {
    CALLS.get()
}

pub(super) fn count_call() {
    CALLS.set(CALLS.get() + 1);
}

pub(super) type ReplyHook = Box<dyn FnMut(Step, Duration) + Send + Sync>;

/// Runs on the caller's thread before a successful call returns. Tests can
/// queue a competing request while holding a reply and check the next
/// call's remaining time. The hook sees no request or response data.
pub fn on_reply(
    worker: &mut super::Mozc,
    hook: impl FnMut(Step, Duration) + Send + Sync + 'static,
) {
    worker.process.on_reply = Some(Box::new(hook));
}

pub(super) type SyncHook = Box<dyn FnOnce() + Send + Sync>;

/// Runs on the transport thread after the next successful history sync,
/// before delivering its reply. Only this worker's next sync is affected.
pub fn before_next_sync_reply(
    worker: &mut super::Mozc,
    hook: impl FnOnce() + Send + Sync + 'static,
) {
    worker.process.before_sync_reply = Some(Box::new(hook));
}

static LIVE_WORKERS: AtomicU32 = AtomicU32::new(0);

/// The delay planned for one live worker.
pub(crate) struct Delay {
    worker: u32,
    delay: Duration,
    record: Option<PathBuf>,
    spent: bool,
}
impl Delay {
    /// Counts one more live worker and returns the delay planned for it.
    pub(crate) fn for_next_live_worker() -> Option<Self> {
        let worker = LIVE_WORKERS.fetch_add(1, Ordering::Relaxed) + 1;
        let plan = std::env::var(SLOW_CONFIGURATION).ok()?;
        let record = std::env::var_os(RECORD).map(PathBuf::from);
        Self::planned(&plan, worker, record)
    }
    fn planned(plan: &str, worker: u32, record: Option<PathBuf>) -> Option<Self> {
        let (workers, delay) = plan.split_once(':')?;
        let (first, last) = workers.split_once('-')?;
        let workers = first.parse::<u32>().ok()?..=last.parse::<u32>().ok()?;
        let delay = Duration::from_millis(delay.parse().ok()?);
        workers.contains(&worker).then_some(Self {
            worker,
            delay,
            record,
            spent: false,
        })
    }
    /// Hold only a successful readiness sync, including when the saved
    /// configuration already matched and the worker skipped its write.
    pub(crate) fn hold(&mut self, step: Step, answered: bool) {
        if !self.due(step, answered) {
            return;
        }
        if let Some(record) = &self.record
            && let Ok(mut file) = std::fs::File::options()
                .create(true)
                .append(true)
                .open(record)
        {
            let _ = writeln!(
                file,
                "worker={} delay_ms={}",
                self.worker,
                self.delay.as_millis()
            );
        }
        std::thread::sleep(self.delay);
    }
    fn due(&mut self, step: Step, answered: bool) -> bool {
        if self.spent || !answered || step != Step::SyncAfterConfig {
            return false;
        }
        self.spent = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_reply_of_each_named_worker_is_held_back() {
        // Only the workers the plan names, and only a plan that is complete.
        assert!(Delay::planned("2-4:1500", 1, None).is_none());
        assert!(Delay::planned("2-4:1500", 5, None).is_none());
        for incomplete in ["", "2-4", "2:1500", "two-4:1500", "2-4:soon"] {
            assert!(
                Delay::planned(incomplete, 2, None).is_none(),
                "{incomplete}"
            );
        }
        let mut delay = Delay::planned("2-4:1500", 4, None).unwrap();
        assert_eq!(delay.delay, Duration::from_millis(1500));
        assert!(!delay.due(Step::GetConfig, true));
        assert!(!delay.due(Step::SyncBeforeConfig, true));
        assert!(!delay.due(Step::SetConfig, true));
        assert!(delay.due(Step::SyncAfterConfig, true));
        assert!(!delay.due(Step::SyncAfterConfig, true));
    }
    #[test]
    fn a_request_that_got_no_reply_is_neither_held_nor_counted() {
        let mut delay = Delay::planned("1-1:1500", 1, None).unwrap();
        assert!(!delay.due(Step::SyncAfterConfig, false));
        assert!(delay.due(Step::SyncAfterConfig, true));
    }
}
