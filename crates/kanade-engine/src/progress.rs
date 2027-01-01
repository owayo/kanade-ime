// SPDX-License-Identifier: MIT
//! Notices when the thread that owns the engine does not get on.
//!
//! One thread handles every request. While it is on one of them nobody else is
//! served, and if it never finishes, nobody is served again, although the
//! process is there and its endpoint can be opened. That thread therefore
//! publishes since when it has been on its current turn. The threads of the
//! connections read this and refuse at once what would wait for too long. One
//! more thread looks at it every few seconds. It ends the process once a turn
//! has gone on for far longer than any turn takes. The supervisor or the
//! LaunchAgent then starts another engine, as after every other end.
use crate::exit;
use kanade_ipc::{
    QUEUE_TIMEOUT,
    diagnostics::{self, Detail, Event, Turn},
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// How often the current turn is looked at. On Windows the supervisor hears
/// as often that this process runs.
pub(crate) const INTERVAL: Duration = Duration::from_secs(5);
/// A turn takes milliseconds, and what it waits for has limits of seconds. One
/// that is found again this often in a row, for a minute, will not end.
const LOOKS: u32 = 12;
/// The start reads some 60 MB and the user's own files, from a disk that can
/// be busy with a whole sign-in. Reading 22 MB has taken 37 seconds there. It
/// is given five minutes.
const LOOKS_AT_START: u32 = 60;

/// What a turn that looks long is given to end in, once.
const MOMENT: Duration = Duration::from_millis(100);

/// The interval of the engine, which the tests of the process shorten together
/// with the limits that are counted in its looks.
fn interval() -> Duration {
    #[cfg(feature = "fault-injection")]
    if let Some(interval) = crate::server::fault::watch_interval() {
        return interval;
    }
    INTERVAL
}

/// What the thread that owns the engine is on, for other threads to read
/// without waiting for it.
pub struct Progress {
    origin: Instant,
    /// Zero while the thread waits for work. Otherwise the lowest byte is the
    /// number of the turn, and the rest is when it began, in milliseconds
    /// after `origin` and one more.
    current: AtomicU64,
    /// The last turn that was found to be long.
    long: AtomicU64,
}
impl Default for Progress {
    /// The thread is in its start, which is a turn like any other.
    fn default() -> Self {
        let progress = Self {
            origin: Instant::now(),
            current: AtomicU64::new(0),
            long: AtomicU64::new(0),
        };
        progress.begin(Turn::Start);
        progress
    }
}
impl Progress {
    pub(crate) fn begin(&self, turn: Turn) {
        let began = self.origin.elapsed().as_millis() as u64 + 1;
        self.current
            .store((began << 8) | turn as u64, Ordering::Relaxed);
    }
    /// The turn has its answer, which goes out now. What is left of it counts
    /// as another: a peer that was answered late asks again at once, and is not
    /// to be refused for the turn that was its own.
    pub(crate) fn answered(&self) {
        self.begin(Turn::Other);
    }
    /// The turn is over and the thread waits for the next.
    pub(crate) fn rest(&self) {
        self.current.store(0, Ordering::Relaxed);
    }
    /// Whether the current turn has already taken longer than queued work may
    /// wait. What is queued now would most likely be refused when that turn
    /// ends, and its peer would have waited for nothing.
    ///
    /// A machine that slept during a turn wakes up in one that looks long and
    /// ends at once. So the first peer to find a turn long gives it a moment,
    /// and only those after it are told without any delay.
    pub(crate) fn overdue(&self) -> bool {
        self.overdue_after(|| std::thread::sleep(MOMENT))
    }
    fn overdue_after(&self, moment: impl FnOnce()) -> bool {
        let current = self.current.load(Ordering::Relaxed);
        let began = current >> 8;
        if began == 0 || self.origin.elapsed() < Duration::from_millis(began - 1) + QUEUE_TIMEOUT {
            return false;
        }
        if self.long.load(Ordering::Relaxed) != current {
            moment();
            if self.current.load(Ordering::Relaxed) != current {
                return false;
            }
            self.long.store(current, Ordering::Relaxed);
        }
        true
    }
    /// A thread that has been on `turn` for this long.
    #[cfg(test)]
    pub(crate) fn busy_for(turn: Turn, elapsed: Duration) -> Self {
        Self {
            origin: Instant::now() - elapsed,
            current: AtomicU64::new((1 << 8) | turn as u64),
            long: AtomicU64::new(0),
        }
    }
}

/// Counts how often in a row the same turn was found under way. The looks are
/// counted, not the time on the clock: a machine that slept gave the turn no
/// time to end in, and however long it slept, that adds one look at most.
#[derive(Default)]
struct Looks {
    current: u64,
    again: u32,
}
impl Looks {
    /// Notes one look. Returns the turn and how often it was found again, once
    /// that is as often as a turn may be.
    fn note(&mut self, current: u64) -> Option<(Turn, u32)> {
        if current == 0 || current != self.current {
            *self = Self { current, again: 0 };
            return None;
        }
        self.again += 1;
        let turn = Turn::ALL[(current & 0xff) as usize];
        let most = if turn == Turn::Start {
            LOOKS_AT_START
        } else {
            LOOKS
        };
        (self.again >= most).then_some((turn, self.again))
    }
}

/// Starts the thread that looks at `progress` for as long as the process runs.
/// It calls `alive` at once and then once in every interval, whatever the
/// engine's thread is on.
pub fn watch(progress: Arc<Progress>, alive: impl Fn() + Send + 'static) -> io::Result<()> {
    let interval = interval();
    std::thread::Builder::new()
        .name("kanade-watch".into())
        .spawn(move || {
            let mut looks = Looks::default();
            loop {
                // The look comes first. All of this code has then run once when
                // `alive` is first called, which others count from. None of it
                // is left to be read from a busy disk while they do.
                if let Some((turn, again)) = looks.note(progress.current.load(Ordering::Relaxed)) {
                    give_up(turn, interval * again);
                }
                alive();
                std::thread::sleep(interval);
            }
        })
        .map(drop)
}

/// Records the turn and ends the process without waiting for any of its
/// threads. One of them is stuck, and may hold a lock that the handlers of an
/// orderly exit take.
fn give_up(turn: Turn, seen: Duration) -> ! {
    diagnostics::record_with(Event::FatalEngineStalled, Detail::stalled(turn, seen));
    diagnostics::flush(Duration::from_secs(1));
    #[cfg(unix)]
    // SAFETY: this ends the process and touches nothing of it.
    unsafe {
        libc::_exit(exit::FAILED.into())
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn TerminateProcess(process: *mut std::ffi::c_void, code: u32) -> i32;
        }
        // SAFETY: this ends the process and touches nothing of it.
        unsafe { TerminateProcess(GetCurrentProcess(), exit::FAILED.into()) };
        // Not reached unless the system refused.
        std::process::exit(exit::FAILED.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn current(progress: &Progress) -> u64 {
        progress.current.load(Ordering::Relaxed)
    }
    #[test]
    fn only_a_turn_longer_than_the_queue_limit_is_overdue() {
        let long = QUEUE_TIMEOUT + Duration::from_millis(100);
        assert!(Progress::busy_for(Turn::Key, long).overdue());
        assert!(Progress::busy_for(Turn::Other, Duration::from_secs(60)).overdue());
        // The limit itself is far enough away for a slow test machine.
        let progress = Progress::default();
        assert!(!progress.overdue());
        // Time without work is no turn, however long it lasts.
        let progress = Progress::busy_for(Turn::Key, long);
        progress.rest();
        assert!(!progress.overdue());
        progress.begin(Turn::Close);
        assert!(!progress.overdue());
        // Neither is what is left of a turn once it was answered.
        let progress = Progress::busy_for(Turn::Key, long);
        progress.answered();
        assert!(!progress.overdue());
    }
    #[test]
    fn a_turn_that_looks_long_is_given_one_moment_to_end() {
        let long = QUEUE_TIMEOUT + Duration::from_millis(100);
        // The machine slept during this one.
        let slept = Progress::busy_for(Turn::Ack, long);
        assert!(!slept.overdue_after(|| slept.rest()));
        // This one goes on. Only the first who asks waits to find that out.
        let busy = Progress::busy_for(Turn::Key, long);
        assert!(busy.overdue_after(|| ()));
        assert!(busy.overdue_after(|| panic!("waited again")));
    }
    #[test]
    fn a_turn_found_again_for_a_minute_is_given_up_and_no_other() {
        let progress = Progress::default();
        progress.begin(Turn::Key);
        let mut looks = Looks::default();
        assert_eq!(looks.note(current(&progress)), None);
        for again in 1..LOOKS {
            assert_eq!(looks.note(current(&progress)), None, "{again}");
        }
        // It ended just in time, and the next one starts at nothing again,
        // as does one that follows a rest.
        let next = Progress::busy_for(Turn::Key, Duration::from_secs(9));
        next.begin(Turn::Poll);
        for _ in 0..LOOKS {
            assert_eq!(looks.note(current(&next)), None);
        }
        next.rest();
        for _ in 0..1000 {
            assert_eq!(looks.note(current(&next)), None);
        }
        progress.begin(Turn::Poll);
        for _ in 0..LOOKS {
            assert_eq!(looks.note(current(&progress)), None);
        }
        assert_eq!(looks.note(current(&progress)), Some((Turn::Poll, LOOKS)));
        assert_eq!(INTERVAL * LOOKS, Duration::from_secs(60));
    }
    #[test]
    fn the_start_is_given_five_minutes() {
        let progress = Progress::default();
        let mut looks = Looks::default();
        for _ in 0..LOOKS_AT_START {
            assert_eq!(looks.note(current(&progress)), None);
        }
        let stalled = Some((Turn::Start, LOOKS_AT_START));
        assert_eq!(looks.note(current(&progress)), stalled);
        assert_eq!(INTERVAL * LOOKS_AT_START, Duration::from_secs(300));
    }
}
