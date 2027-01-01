// SPDX-License-Identifier: MIT
//! How project dictionaries reach the engine.
//!
//! A load looks at every approved folder, and such a folder can be on a volume
//! that answers slowly or not at all. So loads have a thread of their own,
//! which exists while there is a load to run or to repeat, and whoever wants
//! to know what came of one waits for a limited time only.
//!
//! Loads run one after another. Each is a numbered round that serves every
//! request made before it began. What it read reaches the engine only if the
//! setting has stayed on and the approvals are still the ones it began with.
//!
//! An approval that is taken back does not wait for that. A request first
//! hands the engine what the approvals still allow of the terms in use, which
//! needs no look at a folder.
use super::*;
use kanade_indexer::{
    Catalog, LoadEnded, Registry,
    failure::FailureKind,
    workflow::{Failed, Service},
};
use kanade_ipc::diagnostics::IndexFailure;
use std::sync::{Condvar, MutexGuard, PoisonError};

/// How long a management request waits for the load it asked for. The program
/// that asks gives up after five seconds at the earliest.
pub(super) const REQUEST_WAIT: Duration = Duration::from_secs(3);
/// How long an index job waits before it ends as one whose dictionary may not
/// be in use yet. The next job waits behind it.
const JOB_WAIT: Duration = Duration::from_secs(60);
/// How long the engine may take to answer for a catalogue in its queue.
const ENGINE_WAIT: Duration = Duration::from_secs(5);

/// What came of the latest load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// Every dictionary that could be expected is in use. One whose folder is
    /// away, or is not the approved one any more, is none of these.
    Loaded,
    /// Project candidates are switched off, so there is nothing to load.
    Off,
    /// A dictionary that is there could not be read.
    DictionariesUnreadable,
    /// The approvals could not be read, and no project term is offered.
    ApprovalsUnreadable,
    /// The engine did not answer for the catalogue it was handed.
    Unconfirmed,
}
impl Outcome {
    pub(super) fn reloaded(self) -> bool {
        matches!(self, Self::Loaded | Self::Off)
    }
    /// Why a reload is not confirmed, for the answer to a request. `None`
    /// stands for a load that goes on.
    pub(super) fn reason(outcome: Option<Self>) -> Option<&'static str> {
        match outcome {
            Some(Self::Loaded | Self::Off) => None,
            Some(Self::DictionariesUnreadable) => Some("dictionaries_unreadable"),
            Some(Self::ApprovalsUnreadable) => Some("approvals_unreadable"),
            Some(Self::Unconfirmed) => Some("unconfirmed"),
            None => Some("loading"),
        }
    }
}

/// When a load is repeated that left out something which may come back by
/// itself: a folder that is away for now, or a file that cannot be read.
#[derive(Clone, Copy)]
pub(super) struct Pace {
    /// The first pause. Each further one is twice as long.
    first: Duration,
    longest: Duration,
    /// How long after the load that was asked for this goes on.
    span: Duration,
}
impl Pace {
    /// Soon after signing in, when a volume is about to be connected, and then
    /// every five minutes of that day.
    const USUAL: Self = Self {
        first: Duration::from_secs(5),
        longest: Duration::from_secs(300),
        span: Duration::from_secs(24 * 60 * 60),
    };
    /// For tests that decide themselves when something is loaded.
    #[cfg(test)]
    pub(super) const NEVER: Self = Self {
        span: Duration::ZERO,
        ..Self::USUAL
    };
    /// The look after a round that ended at `now`, which was `last` unless it
    /// was asked for.
    fn next(&self, last: Option<Look>, now: Instant) -> Option<Look> {
        let (pause, until) = match last {
            Some(look) => ((look.pause * 2).min(self.longest), look.until),
            None => (self.first, now + self.span),
        };
        let at = now + pause;
        (at <= until).then_some(Look { at, pause, until })
    }
}
/// A load that is due without a request.
#[derive(Clone, Copy)]
struct Look {
    at: Instant,
    pause: Duration,
    until: Instant,
}

/// What a load left out, as far as the log tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Left {
    Approvals,
    Dictionaries(u32),
}
impl Left {
    const NOTHING: Self = Self::Dictionaries(0);
    /// A load that was asked for is recorded whenever it left something out.
    /// One that only looks again is recorded when that has changed, and so is
    /// the first load that leaves out nothing any more.
    fn is_news(self, before: Self, look: bool) -> bool {
        self != before || (!look && self != Self::NOTHING)
    }
    fn record(self) {
        match self {
            Self::Approvals => record(Event::ProjectApprovalsUnreadable),
            Self::Dictionaries(count) => {
                record_with(Event::ProjectDictionariesLeftOut, Detail::Count(count));
            }
        }
    }
}

struct State {
    /// The setting. While it is off, no folder and no dictionary is touched.
    enabled: bool,
    /// How often the setting was switched. A round that began before the
    /// latest time is of no use any more, even if it is on again.
    switched: u64,
    /// The latest round that was asked for, and the latest that ended.
    asked: u64,
    ended: u64,
    outcome: Outcome,
    /// What the engine was handed last.
    catalog: Arc<Catalog>,
    /// What it was handed before, until it has answered for a later one. Its
    /// thread has keys to answer and is not to release them.
    replaced: Vec<Arc<Catalog>>,
    look: Option<Look>,
    /// What the log was told last.
    told: Left,
    /// There is a thread that runs the rounds.
    running: bool,
    stopped: bool,
}
struct Round {
    number: u64,
    switched: u64,
    look: Option<Look>,
}
struct Shared {
    folder: PathBuf,
    pace: Pace,
    state: Mutex<State>,
    /// A round has ended, or the thread that runs them has something to do.
    turned: Condvar,
}
/// The project dictionaries of one engine. Clones are the same.
#[derive(Clone)]
pub(super) struct Projects(Arc<Shared>);
impl Projects {
    /// `data` is the engine's data directory. Nothing is loaded before it is
    /// asked for.
    pub(super) fn new(data: &Path, enabled: bool) -> Self {
        Self::at_pace(data, enabled, Pace::USUAL)
    }
    pub(super) fn at_pace(data: &Path, enabled: bool, pace: Pace) -> Self {
        Self(Arc::new(Shared {
            // With the separators of the system: an answer can name a file in
            // it, which a user then looks for.
            folder: data.join("kanade").join("projects"),
            pace,
            state: Mutex::new(State {
                enabled,
                switched: 0,
                asked: 0,
                ended: 0,
                outcome: Outcome::Off,
                catalog: Arc::default(),
                replaced: vec![],
                look: None,
                told: Left::NOTHING,
                running: false,
                stopped: false,
            }),
            turned: Condvar::new(),
        }))
    }
    pub(super) fn folder(&self) -> &Path {
        &self.0.folder
    }
    /// Takes away what is not approved any more, and asks for a load that
    /// begins after this call. Does not wait for it.
    pub(super) fn request(&self, tx: &SyncSender<Work>) {
        let mut state = self.0.lock();
        // Nothing is read while the setting is off, not even a damaged file.
        if state.enabled {
            if let Some(allowed) = self.0.narrowed(&state.catalog) {
                // Nobody waits for the answer to this. The load asked for
                // below hands over another one after it.
                let (ack, _) = mpsc::sync_channel(1);
                state.hand(Arc::new(allowed), ack, tx);
            }
            self.ask(&mut state, tx);
        }
    }
    /// What came of the loads asked for so far. `None` if one goes on after
    /// `limit`; its result still reaches the engine.
    pub(super) fn settled(&self, limit: Duration) -> Option<Outcome> {
        let state = self.0.lock();
        let asked = state.asked;
        let (state, _) = self
            .0
            .turned
            .wait_timeout_while(state, limit, |state| state.ended < asked)
            .unwrap_or_else(PoisonError::into_inner);
        (state.ended >= asked).then_some(state.outcome)
    }
    pub(super) fn reload(&self, tx: &SyncSender<Work>, limit: Duration) -> Option<Outcome> {
        self.request(tx);
        self.settled(limit)
    }
    /// Switches project candidates on or off. `configure` hands the engine the
    /// settings, and the empty catalogue if they are off now. No load that
    /// began before reaches the engine after that. Switching on asks for a
    /// load, whose catalogue follows the settings.
    ///
    /// Returns the catalogues that were in use. Keep them until the engine has
    /// answered: its thread has keys to answer and is not to release them.
    pub(super) fn switch(
        &self,
        enabled: bool,
        tx: &SyncSender<Work>,
        configure: impl FnOnce(Option<Arc<Catalog>>) -> io::Result<()>,
    ) -> io::Result<Vec<Arc<Catalog>>> {
        // The lock keeps a round from handing over its catalogue in between.
        let mut state = self.0.lock();
        configure((!enabled).then(Arc::default))?;
        state.enabled = enabled;
        state.switched += 1;
        state.look = None;
        let mut before = std::mem::take(&mut state.replaced);
        before.push(std::mem::take(&mut state.catalog));
        if enabled {
            self.ask(&mut state, tx);
        } else {
            state.ended = state.asked;
            state.outcome = Outcome::Off;
            self.0.turned.notify_all();
        }
        Ok(before)
    }
    /// Ends the thread after the round it is in.
    pub(super) fn stop(&self) {
        self.0.lock().stopped = true;
        self.0.turned.notify_all();
    }
    fn ask(&self, state: &mut State, tx: &SyncSender<Work>) {
        state.asked += 1;
        if state.running {
            self.0.turned.notify_all();
            return;
        }
        let (shared, tx) = (self.0.clone(), tx.clone());
        let thread = std::thread::Builder::new()
            .name("kanade-project-load".into())
            .spawn(move || shared.run(&tx));
        match thread {
            Ok(_) => state.running = true,
            // The next request tries again.
            Err(_) => {
                state.ended = state.asked;
                state.outcome = Outcome::Unconfirmed;
            }
        }
    }
    /// The service that builds dictionaries and hands each one over here.
    pub(super) fn jobs(&self, analyzer: PathBuf, tx: &SyncSender<Work>) -> io::Result<Service> {
        let (projects, engine) = (self.clone(), tx.clone());
        Service::start_reporting(
            self.0.folder.clone(),
            analyzer,
            move || {
                let outcome = projects.reload(&engine, JOB_WAIT);
                outcome.is_some_and(Outcome::reloaded)
            },
            |failed| record_with(Event::ProjectIndexFailed, index_failure(failed)),
        )
        .map_err(|_| io::ErrorKind::Other.into())
    }
}
impl State {
    /// Puts a catalogue into the engine's queue. The lock decides the order.
    fn hand(&mut self, catalog: Arc<Catalog>, ack: SyncSender<()>, tx: &SyncSender<Work>) {
        let before = std::mem::replace(&mut self.catalog, catalog.clone());
        self.replaced.push(before);
        // If the engine is gone, `ack` goes with this, which ends any wait.
        let _ = tx.send(Work::Projects(catalog, ack));
    }
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// What the approvals allow of a catalogue at this moment, or `None` if
    /// that is all of it. Approvals that cannot be read allow nothing.
    fn narrowed(&self, catalog: &Catalog) -> Option<Catalog> {
        if catalog.is_empty() {
            return None;
        }
        match Registry::load(&self.folder) {
            Ok(registry) => catalog.narrowed(&registry),
            Err(_) => Some(Catalog::default()),
        }
    }
    /// Runs rounds until none is asked for and none is due later.
    fn run(&self, tx: &SyncSender<Work>) {
        let _unwinding = Unwinding(self);
        let mut state = self.lock();
        while !state.stopped {
            let look = if state.ended < state.asked {
                None
            } else if let Some(look) = state.look {
                let pause = look.at.saturating_duration_since(Instant::now());
                if !pause.is_zero() {
                    state = self
                        .turned
                        .wait_timeout(state, pause)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                    continue;
                }
                state.asked += 1;
                Some(look)
            } else {
                break;
            };
            let round = Round {
                number: state.asked,
                switched: state.switched,
                look,
            };
            let before = state.catalog.clone();
            drop(state);
            let wanted = || self.lock().switched == round.switched;
            let loaded = Catalog::refresh_while(&self.folder, &before, &wanted);
            drop(before);
            state = self.end(&round, loaded, tx);
        }
        // Still under the lock: a request either sees this thread, or sees
        // that it has to start one.
        state.running = false;
    }
    /// Hands over what a round read. A round that is not ended here is run
    /// again if somebody still waits for one.
    fn end(
        &self,
        round: &Round,
        loaded: anyhow::Result<(Catalog, bool)>,
        tx: &SyncSender<Work>,
    ) -> MutexGuard<'_, State> {
        let (catalog, mut outcome, pending, left) = match loaded {
            Ok((catalog, unreadable)) => {
                let outcome = if unreadable {
                    Outcome::DictionariesUnreadable
                } else {
                    Outcome::Loaded
                };
                let left = catalog.left_out().try_into().unwrap_or(u32::MAX);
                let pending = catalog.pending();
                (catalog, outcome, pending, Left::Dictionaries(left))
            }
            Err(ended) if ended.is::<LoadEnded>() => return self.lock(),
            // Nothing tells which terms are still approved, so none is kept.
            Err(_) => (
                Catalog::default(),
                Outcome::ApprovalsUnreadable,
                true,
                Left::Approvals,
            ),
        };
        let mut state = self.lock();
        // An approval can have been taken back after the round looked at them
        // for the last time. The engine has been told of that, and is not to
        // get the terms again.
        if state.switched != round.switched || self.narrowed(&catalog).is_some() {
            return state;
        }
        if left.is_news(state.told, round.look.is_some()) {
            left.record();
        }
        state.told = left;
        // Nobody waits for a look that found nothing new, and a displayed
        // conversion is not to notice it.
        if round.look.is_none() || !catalog.same_terms(&state.catalog) {
            let (ack, done) = mpsc::sync_channel(1);
            state.hand(Arc::new(catalog), ack, tx);
            let replaced = std::mem::take(&mut state.replaced);
            drop(state);
            if done.recv_timeout(ENGINE_WAIT).is_err() {
                outcome = Outcome::Unconfirmed;
            }
            // Released here and not on the thread that answers keys.
            drop(replaced);
            state = self.lock();
            if state.switched != round.switched {
                return state;
            }
        }
        state.ended = round.number;
        state.outcome = outcome;
        state.look = pending
            .then(|| self.pace.next(round.look, Instant::now()))
            .flatten();
        self.turned.notify_all();
        state
    }
}
/// A panic ends the thread. Nobody is left waiting for it then, and the next
/// request starts another.
struct Unwinding<'a>(&'a Shared);
impl Drop for Unwinding<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let mut state = self.0.lock();
            state.running = false;
            state.ended = state.asked;
            state.outcome = Outcome::Unconfirmed;
            state.look = None;
            self.0.turned.notify_all();
        }
    }
}

/// What the log keeps of a failed job: the reason its status shows.
fn index_failure(failed: Failed) -> Detail {
    let reason = match failed.kind {
        None if failed.saved => IndexFailure::IndexFailed,
        None => IndexFailure::ApprovalOrIndexFailed,
        Some(FailureKind::AnalysisLimitExceeded) => IndexFailure::AnalysisLimitExceeded,
        Some(FailureKind::UnreadableEntries) => IndexFailure::UnreadableEntries,
        Some(FailureKind::AnalysisIncomplete) => IndexFailure::AnalysisIncomplete,
        Some(FailureKind::OversizedSources) => IndexFailure::OversizedSources,
        Some(FailureKind::SyntaxErrors) => IndexFailure::SyntaxErrors,
        Some(FailureKind::TooManyIdentifiers) => IndexFailure::TooManyIdentifiers,
        Some(FailureKind::AnalyzerUnavailable) => IndexFailure::AnalyzerUnavailable,
        Some(FailureKind::AnalyzerFailed) => IndexFailure::AnalyzerFailed,
        Some(FailureKind::AnalysisTimedOut) => IndexFailure::AnalysisTimedOut,
        Some(FailureKind::AnalysisRejected) => IndexFailure::AnalysisRejected,
        Some(FailureKind::DirectoryUnavailable) => IndexFailure::DirectoryUnavailable,
        Some(FailureKind::DirectoryChanged) => IndexFailure::DirectoryChanged,
    };
    let files = failed.files.map(|n| n.try_into().unwrap_or(u32::MAX));
    Detail::Index { reason, files }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_indexer::{
        Generation, Project, Registry, Term, directory_binding, fault, write_json,
    };

    /// Longer than anything here takes, however busy the machine is.
    const LIMIT: Duration = Duration::from_secs(60);
    const APP: &str = "com.example.Editor";
    /// Looks that follow at once.
    const SOON: Pace = Pace {
        first: Duration::from_millis(10),
        longest: Duration::from_millis(50),
        span: LIMIT,
    };

    /// Approved projects, each with a dictionary that holds its own name, and
    /// the queue of an engine.
    struct Fixture {
        data: tempfile::TempDir,
        projects: Projects,
        tx: SyncSender<Work>,
        rx: mpsc::Receiver<Work>,
    }
    impl Fixture {
        fn new(ids: &[&str], pace: Pace) -> Self {
            let data = tempfile::tempdir().unwrap();
            let (tx, rx) = mpsc::sync_channel(8);
            let projects = Projects::at_pace(data.path(), true, pace);
            let fixture = Self {
                data,
                projects,
                tx,
                rx,
            };
            let mut registry = Registry::default();
            for (number, id) in (1..).zip(ids) {
                let root = fixture.root(id);
                std::fs::create_dir(&root).unwrap();
                let root = root.canonicalize().unwrap();
                registry.projects.push(Project {
                    id: (*id).into(),
                    approval: number,
                    directory_binding: Some(directory_binding(&root).unwrap()),
                    root,
                    monitoring: false,
                    apps: vec![APP.into()],
                    enabled: true,
                    readings: Default::default(),
                });
                fixture.publish(id, number);
            }
            registry.save(fixture.projects.folder()).unwrap();
            fixture
        }
        fn root(&self, id: &str) -> PathBuf {
            self.data.path().join(id)
        }
        fn generation(&self, id: &str) -> PathBuf {
            self.projects.folder().join(id).join("generation-1.json")
        }
        fn publish(&self, id: &str, approval: u64) {
            let term = Term {
                reading: "サンプル".into(),
                value: id.into(),
            };
            let generation = Generation {
                generation: 1,
                approval,
                files: [("source.rs".into(), vec![term])].into(),
            };
            write_json(&self.generation(id), &generation).unwrap();
            let pointer = self.projects.folder().join(id).join("current.json");
            write_json(&pointer, &1u64).unwrap();
        }
        fn request(&self) {
            self.projects.request(&self.tx);
        }
        /// Changes the approvals, as an edit or another program does.
        fn edit(&self, change: impl FnOnce(&mut Vec<Project>)) {
            let mut registry = Registry::load(self.projects.folder()).unwrap();
            change(&mut registry.projects);
            registry.save(self.projects.folder()).unwrap();
        }
        /// The next catalogue, which the engine takes at once.
        fn catalog(&self) -> Arc<Catalog> {
            let Ok(Work::Projects(catalog, ack)) = self.rx.recv_timeout(LIMIT) else {
                panic!("expected a catalogue");
            };
            let _ = ack.send(());
            catalog
        }
        /// The terms in it.
        fn handed(&self) -> Vec<String> {
            self.catalog().lookup(APP, "サンプル")
        }
        fn settled(&self) -> Option<Outcome> {
            self.projects.settled(LIMIT)
        }
        /// Switches the setting, and returns what the engine was handed with
        /// it.
        fn switch(&self, enabled: bool) -> Option<Arc<Catalog>> {
            let mut handed = None;
            let configure = |catalog| {
                handed = Some(catalog);
                Ok(())
            };
            self.projects.switch(enabled, &self.tx, configure).unwrap();
            handed.expect("the settings")
        }
        /// Waits until no load runs or is due.
        fn idle(&self) {
            let deadline = Instant::now() + LIMIT;
            while self.projects.0.lock().running {
                assert!(Instant::now() < deadline, "a load is still due");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(self.rx.try_recv().is_err());
        }
        /// Asks for a load that a held folder keeps from ending.
        fn begin(&self, held: &fault::Held) {
            self.request();
            held.reached();
            assert_eq!(self.projects.settled(Duration::ZERO), None);
            assert!(self.rx.try_recv().is_err());
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.projects.stop();
        }
    }

    #[test]
    fn requests_made_during_a_load_share_the_next_one() {
        let fixture = Fixture::new(&["far", "near"], Pace::NEVER);
        let held = fault::hold(&fixture.root("far"));
        fixture.begin(&held);
        for _ in 0..5 {
            fixture.request();
        }
        drop(held);
        // The load that was under way can have missed what these are about.
        assert_eq!(fixture.handed(), ["far", "near"]);
        assert_eq!(fixture.handed(), ["far", "near"]);
        assert_eq!(fixture.settled(), Some(Outcome::Loaded));
        fixture.idle();
    }

    #[test]
    fn switching_off_drops_a_load_and_touches_no_further_folder() {
        let fixture = Fixture::new(&["first", "second"], Pace::NEVER);
        let first = fault::hold(&fixture.root("first"));
        let second = fault::hold(&fixture.root("second"));
        fixture.begin(&first);
        let empty = fixture.switch(false).expect("an empty catalogue");
        assert!(empty.lookup(APP, "サンプル").is_empty());
        // Nobody waits for it any more, though a folder still does not answer.
        assert_eq!(fixture.projects.settled(Duration::ZERO), Some(Outcome::Off));
        drop(first);
        // It would not end if it looked at the second folder now.
        fixture.idle();
        fixture.request();
        fixture.idle();
        assert_eq!(fixture.settled(), Some(Outcome::Off));
        // The catalogue follows the settings that switch it on.
        assert!(fixture.switch(true).is_none());
        drop(second);
        assert_eq!(fixture.handed(), ["first", "second"]);
        assert_eq!(fixture.settled(), Some(Outcome::Loaded));
        fixture.idle();
    }

    #[test]
    fn a_load_from_before_a_switch_is_dropped_even_if_it_is_on_again() {
        let fixture = Fixture::new(&["sample"], Pace::NEVER);
        let held = fault::hold(&fixture.root("sample"));
        fixture.begin(&held);
        fixture.switch(false);
        fixture.switch(true);
        assert_eq!(fixture.projects.settled(Duration::ZERO), None);
        drop(held);
        // Only the load that switching on asked for.
        assert_eq!(fixture.handed(), ["sample"]);
        assert_eq!(fixture.settled(), Some(Outcome::Loaded));
        fixture.idle();
    }

    #[test]
    fn what_was_read_before_a_switch_never_reaches_the_engine() {
        let fixture = Fixture::new(&["sample"], Pace::NEVER);
        let shared = &fixture.projects.0;
        // Read to the end, while nobody had switched anything yet.
        let round = Round {
            number: 1,
            switched: shared.lock().switched,
            look: None,
        };
        let read = Catalog::refresh(fixture.projects.folder(), &Catalog::default());
        assert_eq!(read.as_ref().unwrap().0.lookup(APP, "サンプル").len(), 1);
        fixture.switch(false);
        let state = shared.end(&round, read, &fixture.tx);
        assert_eq!(state.outcome, Outcome::Off);
        assert!(state.catalog.lookup(APP, "サンプル").is_empty());
        drop(state);
        assert!(fixture.rx.try_recv().is_err());
    }

    #[test]
    fn a_switch_during_the_handover_leaves_nothing_to_look_for() {
        let fixture = Fixture::new(&["away", "sample"], SOON);
        std::fs::remove_dir(fixture.root("away")).unwrap();
        fixture.request();
        let Ok(Work::Projects(_, ack)) = fixture.rx.recv_timeout(LIMIT) else {
            panic!("expected a catalogue");
        };
        // The engine takes this after the catalogue, and the setting is off
        // from then on.
        fixture.switch(false);
        ack.send(()).unwrap();
        fixture.idle();
        assert_eq!(fixture.settled(), Some(Outcome::Off));
        assert!(fixture.projects.0.lock().look.is_none());
    }

    #[test]
    fn approvals_that_change_during_a_load_are_read_again() {
        let fixture = Fixture::new(&["kept", "revoked"], Pace::NEVER);
        let held = fault::hold(&fixture.root("revoked"));
        fixture.begin(&held);
        fixture.edit(|all| drop(all.pop()));
        drop(held);
        // Neither the terms of the revoked project nor an empty catalogue
        // comes in between.
        assert_eq!(fixture.handed(), ["kept"]);
        assert_eq!(fixture.settled(), Some(Outcome::Loaded));
        fixture.idle();
    }

    #[test]
    fn what_is_taken_back_does_not_wait_for_a_folder_that_does_not_answer() {
        let other = "com.example.Other";
        let fixture = Fixture::new(&["far", "disabled", "revoked", "scoped"], Pace::NEVER);
        fixture.request();
        assert_eq!(fixture.handed().len(), 4);
        assert_eq!(fixture.settled(), Some(Outcome::Loaded));
        let held = fault::hold(&fixture.root("far"));
        fixture.edit(|all| drop(all.remove(2)));
        fixture.request();
        assert_eq!(fixture.handed(), ["disabled", "far", "scoped"]);
        // The same while that load goes on.
        fixture.edit(|all| all[1].enabled = false);
        fixture.request();
        assert_eq!(fixture.handed(), ["far", "scoped"]);
        fixture.edit(|all| all[2].apps = vec![other.into()]);
        fixture.request();
        let catalog = fixture.catalog();
        assert_eq!(catalog.lookup(APP, "サンプル"), ["far"]);
        // What is approved instead waits for a look at its folder.
        assert!(catalog.lookup(other, "サンプル").is_empty());
        // So does what an edit only adds. Nothing is handed over for that.
        fixture.edit(|all| all[1].enabled = true);
        fixture.begin(&held);
        drop(held);
        // The load from before the edits brings nothing back.
        let catalog = fixture.catalog();
        assert_eq!(catalog.lookup(APP, "サンプル"), ["disabled", "far"]);
        assert_eq!(catalog.lookup(other, "サンプル"), ["scoped"]);
        assert_eq!(fixture.settled(), Some(Outcome::Loaded));
        fixture.idle();
    }

    #[test]
    fn a_load_that_ended_just_before_a_revocation_hands_over_nothing() {
        let fixture = Fixture::new(&["kept", "revoked"], Pace::NEVER);
        let shared = &fixture.projects.0;
        let registry = Registry::file(fixture.projects.folder());
        let saved = std::fs::read(&registry).unwrap();
        for change in [
            &(|| fixture.edit(|all| drop(all.pop()))) as &dyn Fn(),
            &|| fixture.edit(|all| all[1].apps = vec!["com.example.Other".into()]),
            // Approvals that cannot be read allow nothing.
            &|| std::fs::write(&registry, "{").unwrap(),
        ] {
            std::fs::write(&registry, &saved).unwrap();
            let round = Round {
                number: 1,
                switched: shared.lock().switched,
                look: None,
            };
            // It has looked at the approvals for the last time by now.
            let read = Catalog::refresh(fixture.projects.folder(), &Catalog::default());
            change();
            let state = shared.end(&round, read, &fixture.tx);
            // It is run again, and nothing of it is in use.
            assert!(state.ended == 0 && state.catalog.is_empty());
            drop(state);
            assert!(fixture.rx.try_recv().is_err());
        }
    }

    #[test]
    fn what_may_come_back_is_looked_for_until_it_does() {
        let fixture = Fixture::new(&["other", "sample"], SOON);
        let registry = Registry::file(fixture.projects.folder());
        let (root, away) = (fixture.root("sample"), fixture.root("away"));
        let damaged = |file: PathBuf| {
            let saved = std::fs::read(&file).unwrap();
            std::fs::write(&file, &saved[..saved.len() / 2]).unwrap();
            move || std::fs::write(&file, &saved).unwrap()
        };
        let without_folder = || -> Box<dyn FnOnce()> {
            std::fs::rename(&root, &away).unwrap();
            let (root, away) = (root.clone(), away.clone());
            Box::new(move || std::fs::rename(away, root).unwrap())
        };
        for (arrange, outcome, offered) in [
            // A folder that is away leaves the others' reloads confirmed.
            (
                &without_folder as &dyn Fn() -> Box<dyn FnOnce()>,
                Outcome::Loaded,
                &["other"][..],
            ),
            (
                &|| Box::new(damaged(fixture.generation("sample"))),
                Outcome::DictionariesUnreadable,
                // The terms in use before stay.
                &["other", "sample"],
            ),
            (
                &|| Box::new(damaged(registry.clone())),
                Outcome::ApprovalsUnreadable,
                &[],
            ),
        ] {
            let repair = arrange();
            fixture.request();
            // Approvals that cannot be read end every term before the load.
            if outcome == Outcome::ApprovalsUnreadable {
                assert_eq!(fixture.handed(), offered);
            }
            assert_eq!(fixture.handed(), offered, "{outcome:?}");
            assert_eq!(fixture.settled(), Some(outcome));
            // Looks go on, and none hands over what the engine has.
            let asked = || fixture.projects.0.lock().asked;
            let (before, deadline) = (asked(), Instant::now() + LIMIT);
            while asked() < before + 3 {
                assert!(Instant::now() < deadline, "nobody looks again");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(fixture.rx.try_recv().is_err());
            repair();
            if offered != ["other", "sample"] {
                assert_eq!(fixture.handed(), ["other", "sample"], "{outcome:?}");
            }
            fixture.idle();
            assert_eq!(fixture.settled(), Some(Outcome::Loaded));
        }
    }

    #[test]
    fn what_does_not_come_back_by_itself_is_not_looked_for() {
        let fixture = Fixture::new(&["new", "off", "replaced", "sample"], Pace::USUAL);
        let folder = fixture.projects.folder();
        // Never indexed, switched off, and another folder in the same place.
        std::fs::remove_dir_all(folder.join("new")).unwrap();
        let mut registry = Registry::load(folder).unwrap();
        registry.projects[1].enabled = false;
        registry.save(folder).unwrap();
        std::fs::remove_dir_all(fixture.root("off")).unwrap();
        std::fs::rename(fixture.root("replaced"), fixture.root("before")).unwrap();
        std::fs::create_dir(fixture.root("replaced")).unwrap();
        // A project without a dictionary has nothing to look at its folder for.
        let _held = fault::hold(&fixture.root("new"));
        fixture.request();
        assert_eq!(fixture.handed(), ["sample"]);
        assert_eq!(fixture.settled(), Some(Outcome::Loaded));
        fixture.idle();
        // Only the replaced one is told as left out.
        assert_eq!(fixture.projects.0.lock().told, Left::Dictionaries(1));
    }

    #[test]
    fn an_engine_that_does_not_answer_leaves_a_load_unconfirmed() {
        let fixture = Fixture::new(&["sample"], Pace::NEVER);
        fixture.request();
        // Its turn was interrupted, and the answer was dropped with it.
        drop(fixture.rx.recv_timeout(LIMIT).unwrap());
        assert_eq!(fixture.settled(), Some(Outcome::Unconfirmed));
        fixture.request();
        assert_eq!(fixture.handed(), ["sample"]);
        assert_eq!(fixture.settled(), Some(Outcome::Loaded));
    }

    #[test]
    fn looks_grow_apart_and_end_after_a_day() {
        let start = Instant::now();
        let mut pauses = vec![];
        let (mut look, mut now) = (Pace::USUAL.next(None, start), start);
        while let Some(next) = look {
            pauses.push(next.at.duration_since(now).as_secs());
            now = next.at;
            look = Pace::USUAL.next(Some(next), now);
        }
        assert_eq!(pauses[..8], [5, 10, 20, 40, 80, 160, 300, 300]);
        assert!(pauses[8..].iter().all(|&pause| pause == 300));
        let day = Duration::from_secs(24 * 60 * 60);
        let span = now.duration_since(start);
        assert!(span <= day && span + Duration::from_secs(300) > day);
        // A load that is asked for begins again with a short pause.
        let again = Pace::USUAL.next(None, now).unwrap();
        assert_eq!(again.at.duration_since(now), Duration::from_secs(5));
        assert!(Pace::NEVER.next(None, start).is_none());
    }

    #[test]
    fn looks_tell_the_log_only_what_has_changed() {
        let (none, one, two) = (Left::NOTHING, Left::Dictionaries(1), Left::Dictionaries(2));
        for (before, now, asked, look) in [
            // An ordinary start says nothing.
            (none, none, false, false),
            (none, one, true, true),
            (one, one, true, false),
            (one, two, true, true),
            (two, Left::Approvals, true, true),
            (Left::Approvals, Left::Approvals, true, false),
            (Left::Approvals, one, true, true),
            // That all of them are there again is told once.
            (one, none, true, true),
        ] {
            assert_eq!(now.is_news(before, false), asked, "{before:?} {now:?}");
            assert_eq!(now.is_news(before, true), look, "{before:?} {now:?}");
        }
    }

    #[test]
    fn a_failed_job_is_logged_under_the_reason_its_status_shows() {
        let logged = |kind, saved| {
            let failed = Failed {
                kind,
                files: Some(3),
                saved,
            };
            let Detail::Index { reason, files } = index_failure(failed) else {
                panic!("expected an index failure");
            };
            assert_eq!(files, Some(3));
            reason.code().replace('-', "_")
        };
        for kind in FailureKind::ALL {
            assert_eq!(logged(Some(kind), false), kind.code());
        }
        assert_eq!(logged(None, false), "approval_or_index_failed");
        assert_eq!(logged(None, true), "index_failed");
    }
}
