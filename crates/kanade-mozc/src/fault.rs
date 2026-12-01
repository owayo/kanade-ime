// SPDX-License-Identifier: MIT
//! A deliberate delay for the tests of worker replacement. Compiled only with
//! the `fault-injection` feature, which no shipped build enables.
//!
//! The delay is taken on the transport thread, after the real worker answered
//! and before the caller is told. The worker, its profile and the frames on
//! its pipe are untouched; only the caller's wait grows, exactly as it does
//! when a cold process under load answers late.
use super::{Op, pb};
use prost::Message;
use std::{
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

/// Holds back the reply to the sync that follows a worker's first
/// configuration write. The value is `<first>-<last>:<milliseconds>`: the live
/// workers it applies to, counted from one in the order this process starts
/// them, and the delay. Probe workers are not counted.
pub const SLOW_CONFIGURATION: &str = "KANADE_FAULT_SLOW_CONFIGURATION";
/// A file that receives one line for each reply held back, so a test can tell
/// that the delay it asked for was met.
pub const RECORD: &str = "KANADE_FAULT_RECORD";

static LIVE_WORKERS: AtomicU32 = AtomicU32::new(0);

/// The delay planned for one live worker.
pub(crate) struct Delay {
    worker: u32,
    delay: Duration,
    record: Option<PathBuf>,
    configured: bool,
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
            configured: false,
            spent: false,
        })
    }
    /// Called with each request once its exchange ended, and with whether a
    /// reply was read. Sleeps before the reply to the first sync that follows
    /// a configuration write is passed on. An exchange that read no reply is
    /// passed on at once: the worker ended or its pipe failed, and no record
    /// may name a delay as the cause of that.
    pub(crate) fn hold(&mut self, request: &[u8], answered: bool) {
        if !self.due(request, answered) {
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
    /// Whether the reply to this request is the one to hold back. A request
    /// that got no reply is neither held nor counted.
    fn due(&mut self, request: &[u8], answered: bool) -> bool {
        if self.spent || !answered {
            return false;
        }
        // A dictionary control frame is not a command and decodes as none.
        let kind = pb::Input::decode(request).ok().map(|input| input.r#type);
        if kind == Some(Op::SetConfig as i32) {
            self.configured = true;
        } else if self.configured && kind == Some(Op::SyncData as i32) {
            self.spent = true;
        }
        self.spent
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
        let request = |op: Op| {
            let input = pb::Input {
                r#type: op as i32,
                ..Default::default()
            };
            input.encode_to_vec()
        };
        // The sync before the configuration write passes, the one after it
        // is held, and nothing after that: a later change of learning is made
        // inside the limit of a key.
        assert!(!delay.due(b"\0KANADE\x01\x02\0\0\0\0\0\0\0\0", true));
        for (op, held) in [
            (Op::GetServerVersion, false),
            (Op::GetConfig, false),
            (Op::SyncData, false),
            (Op::SetConfig, false),
            (Op::SyncData, true),
            (Op::GetConfig, false),
            (Op::SyncData, false),
            (Op::SetConfig, false),
            (Op::SyncData, false),
        ] {
            assert_eq!(delay.due(&request(op), true), held, "{op:?}");
        }
    }
    #[test]
    fn a_request_that_got_no_reply_is_neither_held_nor_counted() {
        let request = |op: Op| {
            let input = pb::Input {
                r#type: op as i32,
                ..Default::default()
            };
            input.encode_to_vec()
        };
        // The worker ended on its configuration write. The sync that follows
        // on another exchange is not the one after a write it answered.
        let mut delay = Delay::planned("1-1:1500", 1, None).unwrap();
        assert!(!delay.due(&request(Op::SetConfig), false));
        assert!(!delay.due(&request(Op::SyncData), true));
        // It answered the write and ended on the sync: there is no reply to
        // hold back, and the delay is not used up.
        assert!(!delay.due(&request(Op::SetConfig), true));
        assert!(!delay.due(&request(Op::SyncData), false));
        assert!(delay.due(&request(Op::SyncData), true));
    }
}
