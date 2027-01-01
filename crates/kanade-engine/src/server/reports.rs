use kanade_ipc::{
    FrontendPanic,
    diagnostics::{Detail, Event, record_with},
};
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

/// What is recorded of the panics that input methods say they have caught.
///
/// A report is a claim: every application of the user may connect and send
/// one. A sandboxed application is not taken at its word about the place, and
/// any other names only a place that this version can have. A flood of reports
/// must not push the rest out of the log, so a few of all connections together
/// are recorded in ten minutes. Those with a place and those without are
/// counted apart, and neither kind can use up the room of the other.
#[derive(Default)]
pub(super) struct FrontendPanics {
    placed: Mutex<Quota<3>>,
    bare: Mutex<Quota<1>>,
}

impl FrontendPanics {
    pub(super) fn record(&self, report: &FrontendPanic, sandboxed: bool) {
        if let Some(detail) = self.accept(report, sandboxed, Instant::now()) {
            record_with(Event::FrontendPanicked, detail);
        }
    }

    fn accept(&self, report: &FrontendPanic, sandboxed: bool, now: Instant) -> Option<Detail> {
        match report.place().filter(|_| !sandboxed) {
            Some(place) => {
                let free = self.placed.lock().is_ok_and(|mut quota| quota.take(now));
                free.then_some(Detail::Place(place))
            }
            None => {
                let free = self.bare.lock().is_ok_and(|mut quota| quota.take(now));
                free.then_some(Detail::None)
            }
        }
    }
}

/// Lets through at most `MOST` in any ten minutes.
#[derive(Default)]
struct Quota<const MOST: usize>(VecDeque<Instant>);

impl<const MOST: usize> Quota<MOST> {
    const SPAN: Duration = Duration::from_secs(600);

    fn take(&mut self, now: Instant) -> bool {
        self.0
            .retain(|taken| now.saturating_duration_since(*taken) < Self::SPAN);
        let free = self.0.len() < MOST;
        if free {
            self.0.push_back(now);
        }
        free
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A report of this version about the `file`th file of the input DLL.
    fn report(file: u32, line: u32) -> FrontendPanic {
        FrontendPanic {
            file,
            line,
            ..FrontendPanic::at(None)
        }
    }
    fn place(detail: Option<Detail>) -> Option<(&'static str, u32)> {
        match detail {
            Some(Detail::Place(place)) => Some((place.file(), place.line())),
            _ => None,
        }
    }

    #[test]
    fn a_place_is_recorded_only_if_it_can_be_true_and_the_peer_is_not_sandboxed() {
        let now = Instant::now();
        let good = report(2, 40);
        let taken = FrontendPanics::default().accept(&good, false, now);
        assert_eq!(place(taken), Some(("kanade-tip/src/native.rs", 40)));
        for (claim, sandboxed) in [
            (good, true),
            (report(0, 40), false),
            (report(u32::MAX, 40), false),
            (report(2, 0), false),
            (report(2, u32::MAX), false),
            (
                FrontendPanic {
                    build: good.build + 1,
                    ..good
                },
                false,
            ),
        ] {
            let taken = FrontendPanics::default().accept(&claim, sandboxed, now);
            assert_eq!(taken, Some(Detail::None), "{claim:?} {sandboxed}");
        }
    }

    #[test]
    fn a_flood_of_reports_leaves_a_few_records_in_ten_minutes() {
        let panics = FrontendPanics::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let recorded = |sandboxed, from: u64| {
            (from..from + 100)
                .filter(|second| {
                    panics
                        .accept(&report(2, 1), sandboxed, at(*second))
                        .is_some()
                })
                .count()
        };
        // A sandboxed application floods first. It takes the one place of the
        // reports that name none, and keeps no other report out.
        assert_eq!(recorded(true, 0), 1);
        assert_eq!(recorded(false, 100), 3);
        assert_eq!(recorded(false, 499), 0);
        // Ten minutes after the first of each kind there is room for one more.
        assert_eq!(recorded(true, 600), 1);
        assert!(panics.accept(&report(2, 1), false, at(700)).is_some());
    }
}
