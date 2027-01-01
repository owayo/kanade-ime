//! The input-source handoff of a macOS update, without the operating system.
//!
//! Replacing or removing Kanade while it is the selected input source ends a
//! process that may be composing text. The installer therefore selects an
//! ASCII layout first, once, and lets fresh processes confirm it. This module
//! decides what their readings mean, when the update may start, and whether a
//! failed attempt may select Kanade again. It calls no system API: the macOS
//! helpers implement [`Backend`], and the tests script one on any host.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fmt, time::Duration};

/// Exit status of an installer that left the installed Kanade running and in
/// place because it could not confirm the selected input source. It is the one
/// failure the user can act on by choosing another input source and running
/// the installer again, so the DMG launcher explains this status alone: keep
/// `inputSourceUnconfirmedStatus` in `InstallerMain.swift` equal to it. The
/// launcher receives other statuses as the same kind of number: 1 for any
/// other failure, 101 for a panic, 1 to 3 from `codesign`, its own 125, and
/// the number of a signal that ended the helper. 75 is none of them; sysexits
/// names it `EX_TEMPFAIL`, a failure that another attempt can get past.
pub(super) const INPUT_SOURCE_UNCONFIRMED: u8 = 75;

/// The pause between two fresh readings. A reading takes a little over 0.1 s
/// itself, so the selection is sampled about five times a second.
const INTERVAL: Duration = Duration::from_millis(50);
/// Consecutive readings of the temporary layout that confirm it.
const CONFIRMATIONS: usize = 2;
/// How long the original source may still be read after the selecting helper
/// has finished.
const CONFIRMATION_LIMIT: Duration = Duration::from_secs(5);

/// An input source as Text Input Sources describes it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Source {
    pub(super) id: String,
    pub(super) bundle: Option<String>,
    pub(super) mode: Option<String>,
    pub(super) selectable: bool,
    pub(super) enabled: bool,
    pub(super) ascii: bool,
}
impl Source {
    pub(super) fn kanade(&self) -> bool {
        self.bundle.as_deref().is_some_and(super::kanade_bundle_id)
    }
    /// A selection is a source and its input mode. The other properties can
    /// differ between two readings of one selection.
    pub(super) fn same_selection(&self, other: &Self) -> bool {
        self.id == other.id && self.mode == other.mode
    }
    /// Kanade itself instead of one of its modes: what a reading shows when
    /// the input method of `mode` is selected and no mode is reported.
    fn parent_of(&self, mode: &Self) -> bool {
        self.kanade()
            && self.bundle == mode.bundle
            && mode.bundle.as_deref() == Some(self.id.as_str())
            && self.mode.is_none()
    }
}
/// The identifier and the input mode: everything a report says about a
/// source. Neither is typed text.
impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.mode {
            Some(mode) => write!(f, "{} (input mode {mode})", self.id),
            None => write!(f, "{} (no input mode)", self.id),
        }
    }
}

/// The selection to leave and the layout to select instead.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Lease {
    pub(super) original: Source,
    pub(super) temporary: Source,
}
impl Lease {
    /// From Kanade to an ASCII source that is not Kanade.
    pub(super) fn valid(&self) -> bool {
        self.original.kanade() && !self.temporary.kanade() && self.temporary.ascii
    }
    /// Whether the selecting helper may still call macOS. `selected` and
    /// `offered` are its own readings of the selection and of the ASCII
    /// layout macOS offers. A difference from the lease means the selection
    /// is no longer the one this attempt prepared for.
    pub(super) fn permits_selection(
        &self,
        selected: &Source,
        offered: &Source,
    ) -> Result<(), Skip> {
        if !selected.same_selection(&self.original) {
            Err(Skip::SelectionChanged(selected.clone()))
        } else if !offered.same_selection(&self.temporary) {
            Err(Skip::LayoutChanged(offered.clone()))
        } else if !(offered.enabled && offered.selectable) {
            Err(Skip::LayoutUnavailable(offered.clone()))
        } else {
            Ok(())
        }
    }
}

/// What a helper process is asked to do. Each request runs in a process of
/// its own, started as `install-macos --input-source-helper <JSON>`.
#[derive(Deserialize, Serialize)]
pub(super) enum Request {
    Prepare,
    SelectTemporary(Lease),
    Current,
    Restore(Lease),
}

/// What the helper that selects the temporary layout did.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) enum Selection {
    /// macOS returned no error from the selection call.
    Accepted,
    /// macOS returned this error from the selection call.
    Refused(i32),
    /// The call was never made.
    Skipped(Skip),
}
/// Why the selection call was never made.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) enum Skip {
    /// Another source was already selected.
    SelectionChanged(Source),
    /// macOS offered another ASCII layout than the prepared one.
    LayoutChanged(Source),
    /// The prepared layout was no longer enabled and selectable.
    LayoutUnavailable(Source),
    /// The helper could not read the input sources.
    Unreadable(String),
}
impl fmt::Display for Skip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SelectionChanged(source) => {
                write!(f, "{source} was already selected")
            }
            Self::LayoutChanged(source) => {
                write!(f, "macOS offered another ASCII layout, {source}")
            }
            Self::LayoutUnavailable(source) => {
                write!(f, "{source} was no longer enabled and selectable")
            }
            Self::Unreadable(message) => {
                write!(f, "the helper could not read the input sources ({message})")
            }
        }
    }
}

/// What the helper that selects the original mode again did.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) enum Restoration {
    /// It asked macOS for this source.
    Restored(Source),
    /// This source was selected instead of the temporary layout, so the
    /// helper selected nothing.
    Kept(Source),
}

/// The enabled, selectable Kanade source that brings `original` back. A
/// parent source cannot be selected itself, so it resolves to its only mode.
pub(super) fn restore_index(sources: &[Source], original: &Source) -> Result<usize> {
    let candidates: Vec<_> = sources
        .iter()
        .enumerate()
        .filter(|(_, source)| {
            source.kanade()
                && source.bundle == original.bundle
                && source.enabled
                && source.selectable
        })
        .collect();
    if let Some((index, _)) = candidates
        .iter()
        .find(|(_, source)| source.same_selection(original))
    {
        return Ok(*index);
    }
    let modes: Vec<_> = candidates
        .iter()
        .filter(|(_, source)| original.mode.is_none() || source.mode == original.mode)
        .collect();
    ensure!(
        modes.len() == 1,
        "the original Kanade input mode cannot be uniquely restored"
    );
    Ok(modes[0].0)
}

/// What the installer does once Kanade is no longer selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Operation {
    /// Replaces Kanade. The user selects it again afterwards.
    Update,
    /// Removes Kanade.
    Removal,
}

/// The system as the handoff sees it. Every reading comes from a process
/// started for it, so no process-local cache can answer.
pub(super) trait Backend {
    /// The lease when Kanade is selected. `None` leaves the selection alone.
    fn prepare(&mut self) -> Result<Option<Lease>>;
    /// A fresh reading of the selected source.
    fn current(&mut self) -> Result<Source>;
    /// Starts the one selection of the temporary layout and returns while it
    /// runs, so that readings continue beside it.
    fn begin_selection(&mut self, lease: &Lease) -> Result<()>;
    /// What the started selection did, once it has finished. It finishes
    /// within a bounded time. An error means it never reported, so whether
    /// it selected anything is unknown.
    fn selection(&mut self) -> Option<Result<Selection>>;
    /// Selects the original mode again if the temporary layout is still
    /// selected.
    fn restore(&mut self, lease: &Lease) -> Result<Restoration>;
    /// The time since the handoff began.
    fn elapsed(&mut self) -> Duration;
    fn pause(&mut self, duration: Duration);
    /// One line for the person running the installer.
    fn notify(&mut self, line: &str);
}

/// Runs `update` once a fresh process has read a source other than Kanade as
/// selected. `update` has to begin by stopping the previous input method:
/// the last reading is taken immediately before it is called.
pub(super) fn transaction<B: Backend, T>(
    backend: &mut B,
    operation: Operation,
    update: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let mut attempt = Attempt {
        backend,
        operation,
        lease: None,
        timeline: Timeline::default(),
        stage: Stage::Preparing,
        owned: false,
        pending: true,
    };
    if let Err(reason) = attempt.hand_off() {
        return Err(attempt.stop(reason).into());
    }
    match update() {
        Ok(value) => {
            attempt.finish();
            Ok(value)
        }
        Err(error) => Err(attempt.fail(error)),
    }
}

struct Attempt<'a, B: Backend> {
    backend: &'a mut B,
    operation: Operation,
    lease: Option<Lease>,
    timeline: Timeline,
    stage: Stage,
    /// This attempt's selection was confirmed and no reading since showed
    /// anything else. Only then may a failed update select Kanade again.
    owned: bool,
    /// The selection is not accounted for yet. Dropping the attempt in this
    /// state means the update is unwinding.
    pending: bool,
}
impl<B: Backend> Attempt<'_, B> {
    /// Leaves Kanade if it is selected, then takes the last reading before
    /// the previous input method is asked to quit.
    fn hand_off(&mut self) -> Result<(), Reason> {
        self.lease = self
            .backend
            .prepare()
            .map_err(|error| Reason::PreparationFailed(format!("{error:#}")))?;
        self.stage = Stage::BeforeSelecting;
        if let Some(lease) = self.lease.clone() {
            self.select(&lease)?;
            self.backend.notify(&format!(
                "selected {} in place of Kanade; fresh processes confirmed it",
                lease.temporary
            ));
        }
        self.stage = Stage::LastReading;
        match (self.timeline.read(self.backend), &self.lease) {
            (Err(_), _) => Err(Reason::Unreadable),
            (Ok(source), Some(lease)) if source.same_selection(&lease.temporary) => {
                self.owned = true;
                Ok(())
            }
            (Ok(source), Some(lease)) if source.same_selection(&lease.original) => {
                Err(Reason::Reverted)
            }
            (Ok(source), Some(_)) => Err(Reason::Other(source)),
            (Ok(source), None) if source.kanade() => Err(Reason::KanadeSelected(source)),
            (Ok(_), None) => Ok(()),
        }
    }

    /// The one automatic selection, read from before it starts. It is never
    /// repeated: a selection that came back to the original cannot be told
    /// from the user choosing it again, and a second call could override them.
    fn select(&mut self, lease: &Lease) -> Result<(), Reason> {
        match self.timeline.read(self.backend) {
            Err(_) => return Err(Reason::Unreadable),
            Ok(source) if !source.same_selection(&lease.original) => {
                return Err(Reason::Skipped(Skip::SelectionChanged(source)));
            }
            Ok(_) => {}
        }
        self.stage = Stage::Selecting;
        if let Err(error) = self.backend.begin_selection(lease) {
            return Err(Reason::HelperNotStarted(format!("{error:#}")));
        }
        let at = self.backend.elapsed();
        self.timeline.0.push(Event::Started { at });
        loop {
            if self.timeline.finished().is_none()
                && let Some(outcome) = self.backend.selection()
            {
                if matches!(outcome, Ok(Selection::Accepted)) {
                    self.stage = Stage::Confirming;
                }
                let at = self.backend.elapsed();
                self.timeline.0.push(Event::Finished {
                    at,
                    outcome: outcome.map_err(|error| format!("{error:#}")),
                });
            }
            let now = self.backend.elapsed();
            if let Some(verdict) = self.timeline.verdict(lease, now) {
                return verdict;
            }
            self.backend.pause(INTERVAL);
            let _ = self.timeline.read(self.backend);
        }
    }

    /// Ends an attempt that did not start the update. Its selection was
    /// never confirmed as its own, so nothing is selected here.
    fn stop(&mut self, reason: Reason) -> Stopped {
        self.pending = false;
        Stopped {
            stage: self.stage,
            reason,
            expected: self.lease.as_ref().map(|lease| lease.temporary.clone()),
            state: self.state(),
            timeline: std::mem::take(&mut self.timeline),
        }
    }

    /// After a successful update the selection stays as it is: the new input
    /// method is selected by the user, not by the installer.
    fn finish(&mut self) {
        self.pending = false;
        let Some(lease) = &self.lease else { return };
        if self.operation == Operation::Removal {
            // The installed helper is removed with the application, so no
            // process can be started for another reading.
            self.backend.notify(&format!(
                "{} was selected when Kanade was removed and was left as it is",
                lease.temporary
            ));
            return;
        }
        let line = match self.backend.current() {
            Ok(current) if current.same_selection(&lease.temporary) => {
                "ASCII input remains selected; press Kana or select Kanade from the input menu to resume"
                    .to_owned()
            }
            Ok(current) => {
                format!("{current} is selected after the installation and was left as it is")
            }
            Err(error) => format!(
                "the input source selected after the installation could not be read ({error:#}); select Kanade from the input menu to resume"
            ),
        };
        self.backend.notify(&line);
    }

    /// Accounts for the selection after a failed update and returns the
    /// update's error.
    fn fail(&mut self, error: anyhow::Error) -> anyhow::Error {
        if self.lease.is_none() {
            self.pending = false;
            return error;
        }
        let recovery = self.recover();
        if recovery.incomplete() {
            return error.context(format!(
                "the input source was not restored ({recovery}); select Kanade from the input menu"
            ));
        }
        self.backend.notify(&recovery.to_string());
        error
    }

    /// Selects the original mode again only when this attempt confirmed its
    /// own selection and read nothing else since. Otherwise the selection is
    /// not this attempt's to change, and it is only read.
    fn recover(&mut self) -> Recovery {
        self.pending = false;
        let Some(lease) = self.lease.clone().filter(|_| self.owned) else {
            return Recovery::Untouched(self.state());
        };
        match self.backend.restore(&lease) {
            Err(error) => Recovery::Failed(format!("{error:#}")),
            // The helper reads the selection itself just before it would
            // select, and found something other than the temporary layout.
            Ok(Restoration::Kept(observed)) => {
                Recovery::Untouched(State::of(Some(&lease), Ok(observed)))
            }
            Ok(Restoration::Restored(requested)) => match self.backend.current() {
                Ok(current) if current.same_selection(&requested) => Recovery::Restored(current),
                Ok(current) if current.parent_of(&requested) => Recovery::RestoredParent(current),
                observed => Recovery::Unconfirmed {
                    requested,
                    observed: observed.map_err(|error| format!("{error:#}")),
                },
            },
        }
    }

    /// A fresh reading of what is selected now.
    fn state(&mut self) -> State {
        let reading = self.backend.current().map_err(|error| format!("{error:#}"));
        State::of(self.lease.as_ref(), reading)
    }
}
impl<B: Backend> Drop for Attempt<'_, B> {
    fn drop(&mut self) {
        // Only an update that unwinds leaves the selection unaccounted for.
        if self.pending && self.lease.is_some() {
            let recovery = self.recover();
            let advice = if recovery.incomplete() {
                "; select Kanade from the input menu"
            } else {
                ""
            };
            self.backend.notify(&format!("{recovery}{advice}"));
        }
    }
}

/// What happened during one attempt, in order. Times are since the handoff
/// began.
#[derive(Debug, Default)]
struct Timeline(Vec<Event>);
#[derive(Debug)]
enum Event {
    /// A fresh process read the selection between `started` and `at`.
    Read {
        started: Duration,
        at: Duration,
        seen: Result<Source, String>,
    },
    /// The helper that selects the temporary layout was started.
    Started { at: Duration },
    /// That helper finished.
    Finished {
        at: Duration,
        outcome: Result<Selection, String>,
    },
}
impl Timeline {
    fn read<B: Backend>(&mut self, backend: &mut B) -> Result<Source, String> {
        let started = backend.elapsed();
        let seen = backend.current().map_err(|error| format!("{error:#}"));
        self.0.push(Event::Read {
            started,
            at: backend.elapsed(),
            seen: seen.clone(),
        });
        seen
    }

    fn finished(&self) -> Option<(Duration, &Result<Selection, String>)> {
        self.0.iter().find_map(|event| match event {
            Event::Finished { at, outcome } => Some((*at, outcome)),
            _ => None,
        })
    }

    /// What the readings establish at `now`, or `None` to keep reading.
    fn verdict(&self, lease: &Lease, now: Duration) -> Option<Result<(), Reason>> {
        // A reading taken while the selecting helper runs can come before
        // its call, and the helper may still be about to make it. Nothing is
        // concluded until the helper has reported.
        let (finished, outcome) = self.finished()?;
        match outcome {
            Err(message) => return Some(Err(Reason::HelperFailed(message.clone()))),
            Ok(Selection::Skipped(skip)) => return Some(Err(Reason::Skipped(skip.clone()))),
            Ok(Selection::Refused(status)) => return Some(Err(Reason::Refused(*status))),
            Ok(Selection::Accepted) => {}
        }
        // Readings of the temporary layout. They are consecutive and last:
        // any other reading after one of them ends the attempt.
        let mut confirmations = 0;
        let mut latest = Duration::ZERO;
        for event in &self.0 {
            let Event::Read { started, seen, .. } = event else {
                continue;
            };
            latest = *started;
            match seen {
                Err(_) => return Some(Err(Reason::Unreadable)),
                Ok(source) if source.same_selection(&lease.temporary) => confirmations += 1,
                Ok(source) if source.same_selection(&lease.original) => {
                    if confirmations > 0 {
                        return Some(Err(Reason::Reverted));
                    }
                }
                Ok(source) => return Some(Err(Reason::Other(source.clone()))),
            }
        }
        // The selection has to outlive the process that made it, so one of
        // the confirming readings must have started after the helper ended.
        if confirmations >= CONFIRMATIONS && latest >= finished {
            return Some(Ok(()));
        }
        // The limit only ends a wait for the original source to change. A
        // first reading of the temporary layout is settled by the next one.
        (confirmations == 0 && now >= finished + CONFIRMATION_LIMIT)
            .then_some(Err(Reason::NotApplied))
    }

    /// One line per event, with equal consecutive readings as a single line.
    fn lines(&self) -> Vec<String> {
        struct Line {
            first: Duration,
            last: Duration,
            readings: usize,
            text: String,
        }
        let mut lines: Vec<Line> = Vec::new();
        for event in &self.0 {
            let (at, text, reading) = match event {
                Event::Read { at, seen, .. } => {
                    let text = match seen {
                        Ok(source) => source.to_string(),
                        Err(message) => format!("unreadable ({message})"),
                    };
                    (*at, text, true)
                }
                Event::Started { at } => (
                    *at,
                    "started the helper that selects the expected source".to_owned(),
                    false,
                ),
                Event::Finished { at, outcome } => {
                    let text = match outcome {
                        Ok(Selection::Accepted) => "macOS accepted the request".to_owned(),
                        Ok(Selection::Refused(status)) => {
                            format!("macOS refused the request (status {status})")
                        }
                        Ok(Selection::Skipped(_)) => "it selected nothing".to_owned(),
                        Err(message) => format!("it gave no report ({message})"),
                    };
                    (*at, format!("the helper finished: {text}"), false)
                }
            };
            match lines.last_mut() {
                Some(line) if reading && line.readings > 0 && line.text == text => {
                    line.last = at;
                    line.readings += 1;
                }
                _ => lines.push(Line {
                    first: at,
                    last: at,
                    readings: usize::from(reading),
                    text,
                }),
            }
        }
        lines
            .into_iter()
            .map(|line| {
                if line.readings > 1 {
                    format!(
                        "+{} ms to +{} ms: {}, {} readings",
                        line.first.as_millis(),
                        line.last.as_millis(),
                        line.text,
                        line.readings
                    )
                } else {
                    format!("+{} ms: {}", line.first.as_millis(), line.text)
                }
            })
            .collect()
    }
}

/// What an attempt was doing when it ended before the update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Preparing,
    /// Nothing was requested yet.
    BeforeSelecting,
    /// The helper that selects the temporary layout ran.
    Selecting,
    /// macOS had accepted the request, and fresh processes read the result.
    Confirming,
    /// The reading that precedes the request to quit.
    LastReading,
}
impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Preparing => "while looking up the selected source and an enabled ASCII layout",
            Self::BeforeSelecting => "before a selection was requested",
            Self::Selecting => "while the expected source was being selected",
            Self::Confirming => "while the selection was being confirmed",
            Self::LastReading => "at the last reading before Kanade is stopped",
        })
    }
}

/// Why an attempt ended before the update.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Reason {
    PreparationFailed(String),
    /// macOS was never asked to select the layout.
    Skipped(Skip),
    /// macOS returned this error from the selection call.
    Refused(i32),
    /// The selecting helper could not be started.
    HelperNotStarted(String),
    /// The selecting helper ended without a report.
    HelperFailed(String),
    /// The call was accepted, and the original source was the only reading
    /// until the limit.
    NotApplied,
    /// The temporary layout was read, and then the original source again.
    Reverted,
    /// A source that is neither of the two was read.
    Other(Source),
    /// A fresh process could not read the selection.
    Unreadable,
    /// No handoff was needed, and Kanade was selected at the last reading.
    KanadeSelected(Source),
}
impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PreparationFailed(message) => {
                write!(f, "the input-source helper could not prepare the switch ({message})")
            }
            Self::Skipped(skip) => write!(f, "the installer selected nothing: {skip}"),
            Self::Refused(status) => {
                write!(f, "macOS refused the selection request (status {status})")
            }
            Self::HelperNotStarted(message) => write!(
                f,
                "the installer selected nothing: the selecting helper could not be started ({message})"
            ),
            Self::HelperFailed(message) => write!(
                f,
                "the selecting helper ended without a report ({message}); whether it selected anything is unknown"
            ),
            Self::NotApplied => f.write_str(
                "macOS accepted the selection request, but fresh processes only ever read the original input source",
            ),
            Self::Reverted => f.write_str(
                "the expected source was read as selected, and then the original input source again",
            ),
            Self::Other(source) => write!(f, "another input source was read as selected: {source}"),
            Self::Unreadable => f.write_str("a fresh process could not read the selected input source"),
            Self::KanadeSelected(source) => write!(
                f,
                "Kanade was read as selected immediately before it would have been stopped: {source}"
            ),
        }
    }
}

/// What a fresh process read as selected when an attempt ended.
#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    /// The source the attempt started from.
    Original(Source),
    /// Any other source, the temporary layout included: without a confirmed
    /// selection of its own the attempt cannot tell who selected it.
    Other(Source),
    Unreadable(String),
}
impl State {
    fn of(lease: Option<&Lease>, reading: Result<Source, String>) -> Self {
        match reading {
            Err(message) => Self::Unreadable(message),
            Ok(source) if lease.is_some_and(|lease| source.same_selection(&lease.original)) => {
                Self::Original(source)
            }
            Ok(source) => Self::Other(source),
        }
    }
}
impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Original(source) => {
                write!(f, "the original input source is selected: {source}")
            }
            Self::Other(source) => write!(f, "{source} is selected and was left as it is"),
            Self::Unreadable(message) => {
                write!(f, "the selected input source could not be read ({message})")
            }
        }
    }
}

/// What became of the selection after an update that failed or unwound.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Recovery {
    /// Nothing was selected.
    Untouched(State),
    /// The original mode was requested, and a fresh process read it.
    Restored(Source),
    /// The original mode was requested, and a fresh process read Kanade
    /// without a mode.
    RestoredParent(Source),
    /// The original mode was requested, and a fresh process read something
    /// else or nothing.
    Unconfirmed {
        requested: Source,
        observed: Result<Source, String>,
    },
    /// The restoring helper failed.
    Failed(String),
}
impl Recovery {
    /// The user has to select Kanade themselves.
    fn incomplete(&self) -> bool {
        matches!(self, Self::Unconfirmed { .. } | Self::Failed(_))
    }
}
impl fmt::Display for Recovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Untouched(state) => write!(f, "no restore operation was performed; {state}"),
            Self::Restored(source) => write!(f, "restored the Kanade input source: {source}"),
            Self::RestoredParent(source) => write!(
                f,
                "selected Kanade again, but its input mode could not be confirmed: {source}"
            ),
            Self::Unconfirmed {
                requested,
                observed: Ok(observed),
            } => write!(
                f,
                "{requested} was requested, but a fresh process read {observed}"
            ),
            Self::Unconfirmed {
                requested,
                observed: Err(message),
            } => write!(
                f,
                "{requested} was requested, but the selection could not be read afterwards ({message})"
            ),
            Self::Failed(message) => write!(f, "the restoring helper failed: {message}"),
        }
    }
}

/// An attempt that ended before the update. Its text is the whole report
/// for the person at the terminal or reading the installer log.
#[derive(Debug)]
pub(super) struct Stopped {
    stage: Stage,
    reason: Reason,
    /// The temporary layout, or `None` when no handoff was needed.
    expected: Option<Source>,
    timeline: Timeline,
    state: State,
}
impl Stopped {
    fn next_step(&self) -> String {
        match &self.state {
            State::Other(source) if !source.kanade() => format!(
                "run the installer again while {source} stays selected; it then has nothing to switch"
            ),
            _ => "finish any text being composed, choose ABC (or another input source that is not Kanade) from the input menu while the window that runs the installer is in front, then run the installer again"
                .to_owned(),
        }
    }
}
impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "the selected input source could not be confirmed, so the installed Kanade was not stopped, replaced or removed"
        )?;
        writeln!(f, "  stopped: {}", self.stage)?;
        writeln!(f, "  reason: {}", self.reason)?;
        match &self.expected {
            Some(expected) => writeln!(f, "  expected: {expected}")?,
            None => writeln!(f, "  expected: any input source other than Kanade")?,
        }
        if !self.timeline.0.is_empty() {
            writeln!(
                f,
                "  fresh processes read, in milliseconds since the handoff began:"
            )?;
            for line in self.timeline.lines() {
                writeln!(f, "    {line}")?;
            }
        }
        writeln!(
            f,
            "  restore: no restore operation was performed; {}",
            self.state
        )?;
        write!(f, "  next step: {}", self.next_step())
    }
}
impl std::error::Error for Stopped {}

/// The exit status for an installation that ended with `error`. Context added
/// on the way out does not hide an attempt that ended before the update.
pub(super) fn exit_code(error: &anyhow::Error) -> u8 {
    if error.downcast_ref::<Stopped>().is_some() {
        INPUT_SOURCE_UNCONFIRMED
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{anyhow, bail};
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeMap,
        rc::Rc,
    };

    fn kanade() -> Source {
        Source {
            id: "dev.kanade.inputmethod.Kanade.Hiragana".into(),
            bundle: Some("dev.kanade.inputmethod.Kanade".into()),
            mode: Some("com.apple.inputmethod.Japanese".into()),
            selectable: true,
            enabled: true,
            ascii: false,
        }
    }
    fn layout(id: &str) -> Source {
        Source {
            id: id.into(),
            bundle: None,
            mode: None,
            selectable: true,
            enabled: true,
            ascii: true,
        }
    }
    fn abc() -> Source {
        layout("com.apple.keylayout.ABC")
    }
    fn dvorak() -> Source {
        layout("com.apple.keylayout.Dvorak")
    }
    fn lease() -> Lease {
        Lease {
            original: kanade(),
            temporary: abc(),
        }
    }
    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }
    fn unreadable() -> Result<Source, &'static str> {
        Err("input source unavailable")
    }

    /// The selection as fresh processes read it, on a clock the test moves.
    /// An update shares it to change the selection while it runs.
    struct World {
        now: Cell<Duration>,
        /// What is selected from each moment on.
        selected: RefCell<Vec<(Duration, Result<Source, String>)>>,
    }
    impl World {
        fn select(&self, reading: Result<Source, &str>) {
            self.selected
                .borrow_mut()
                .push((self.now.get(), reading.map_err(str::to_owned)));
        }
        fn read(&self) -> Result<Source> {
            let now = self.now.get();
            let selected = self.selected.borrow();
            let (_, reading) = selected
                .iter()
                .rev()
                .find(|(from, _)| *from <= now)
                .expect("the script starts at zero");
            reading.clone().map_err(|message| anyhow!(message))
        }
    }

    /// How long a fresh reading takes on the scripted clock.
    const READING: Duration = Duration::from_millis(130);

    struct Fake {
        world: Rc<World>,
        lease: Option<Lease>,
        fail_prepare: bool,
        /// The selecting helper cannot be started.
        fail_begin: bool,
        /// How long the selecting helper runs, and what it reports.
        selection: (Duration, Result<Selection, String>),
        /// When the running helper finishes.
        selecting: Option<Duration>,
        /// What a restore leaves selected. An error fails the helper.
        restore: Result<Source, String>,
        /// Selected when the first notice is printed: after the selection is
        /// confirmed and before the last reading.
        after_notice: Option<Result<Source, String>>,
        selections: usize,
        restore_requests: usize,
        restored: usize,
        notices: Vec<String>,
    }
    impl Fake {
        /// `script` gives the selection from each millisecond on.
        fn new(script: &[(u64, Result<Source, &str>)]) -> Self {
            let selected = script
                .iter()
                .map(|(from, reading)| (ms(*from), reading.clone().map_err(str::to_owned)))
                .collect();
            Self {
                world: Rc::new(World {
                    now: Cell::new(Duration::ZERO),
                    selected: RefCell::new(selected),
                }),
                lease: Some(lease()),
                fail_prepare: false,
                fail_begin: false,
                selection: (ms(2300), Ok(Selection::Accepted)),
                selecting: None,
                restore: Ok(kanade()),
                after_notice: None,
                selections: 0,
                restore_requests: 0,
                restored: 0,
                notices: Vec::new(),
            }
        }
        fn now(&self) -> Duration {
            self.world.now.get()
        }
    }
    impl Backend for Fake {
        fn prepare(&mut self) -> Result<Option<Lease>> {
            ensure!(!self.fail_prepare, "switch failed");
            Ok(self.lease.clone())
        }
        fn current(&mut self) -> Result<Source> {
            self.pause(READING);
            self.world.read()
        }
        fn begin_selection(&mut self, _: &Lease) -> Result<()> {
            ensure!(!self.fail_begin, "No such file or directory");
            self.selections += 1;
            self.selecting = Some(self.now() + self.selection.0);
            Ok(())
        }
        fn selection(&mut self) -> Option<Result<Selection>> {
            let finishes = self.selecting.expect("the selection was started");
            (self.now() >= finishes).then(|| {
                self.selecting = None;
                self.selection.1.clone().map_err(|message| anyhow!(message))
            })
        }
        fn restore(&mut self, lease: &Lease) -> Result<Restoration> {
            self.restore_requests += 1;
            let current = self.current()?;
            if !current.same_selection(&lease.temporary) {
                return Ok(Restoration::Kept(current));
            }
            match self.restore.clone() {
                Ok(source) => {
                    self.restored += 1;
                    self.world.select(Ok(source));
                    Ok(Restoration::Restored(lease.original.clone()))
                }
                Err(message) => bail!(message),
            }
        }
        fn elapsed(&mut self) -> Duration {
            self.now()
        }
        fn pause(&mut self, duration: Duration) {
            self.world.now.set(self.now() + duration);
        }
        fn notify(&mut self, line: &str) {
            self.notices.push(line.to_owned());
            if let Some(reading) = self.after_notice.take() {
                self.world.selected.borrow_mut().push((self.now(), reading));
            }
        }
    }

    /// Whether `error` reports an attempt that ended before the update.
    fn stopped(error: &anyhow::Error) -> bool {
        error.downcast_ref::<Stopped>().is_some()
    }

    /// Runs an attempt whose update must not start, and returns its report.
    /// `stage` is what the attempt was doing when it ended.
    fn stopped_report(backend: &mut Fake, stage: &str) -> String {
        let error = transaction(backend, Operation::Update, || -> Result<()> {
            panic!("must not update")
        })
        .expect_err("the update must not start");
        assert!(stopped(&error), "{error:#}");
        assert_eq!(exit_code(&error), INPUT_SOURCE_UNCONFIRMED);
        assert_eq!(backend.restore_requests, 0, "nothing may be selected again");
        assert!(backend.selections <= 1, "the selection is never repeated");
        let report = error.to_string();
        assert!(
            report.contains("was not stopped, replaced or removed"),
            "{report}"
        );
        assert!(
            report.contains("restore: no restore operation was performed"),
            "{report}"
        );
        assert!(
            report.contains(&format!("\n  stopped: {stage}\n")),
            "{report}"
        );
        report
    }

    #[test]
    fn a_selection_that_never_shows_stops_before_the_update() {
        // Issue 84: the call is accepted and every fresh process still reads
        // the hiragana mode.
        let mut backend = Fake::new(&[(0, Ok(kanade()))]);
        let report = stopped_report(&mut backend, "while the selection was being confirmed");
        assert_eq!(backend.selections, 1);
        // The helper ran for 2.3 s, and the original source was read for the
        // whole limit after it.
        assert!(backend.now() >= ms(2300) + CONFIRMATION_LIMIT);
        assert!(backend.now() < ms(2300) + CONFIRMATION_LIMIT + ms(1000));
        assert!(
            report.contains("only ever read the original input source"),
            "{report}"
        );
        assert!(
            report.contains("expected: com.apple.keylayout.ABC (no input mode)"),
            "{report}"
        );
        assert!(
            report.contains(
                "the original input source is selected: dev.kanade.inputmethod.Kanade.Hiragana (input mode com.apple.inputmethod.Japanese)"
            ),
            "{report}"
        );
        assert!(report.contains("choose ABC"), "{report}");
        assert!(!report.contains("stays selected"), "{report}");
        assert!(backend.notices.is_empty(), "{:?}", backend.notices);
    }

    #[test]
    fn a_selection_that_shows_late_is_confirmed_after_the_helper_ends() {
        let mut backend = Fake::new(&[(0, Ok(kanade())), (4000, Ok(abc()))]);
        let mut updates = 0;
        transaction(&mut backend, Operation::Update, || {
            updates += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(updates, 1);
        assert_eq!(backend.selections, 1);
        assert_eq!(backend.restore_requests, 0);
        assert_eq!(
            backend.notices,
            [
                "selected com.apple.keylayout.ABC (no input mode) in place of Kanade; fresh processes confirmed it",
                "ASCII input remains selected; press Kana or select Kanade from the input menu to resume",
            ]
        );

        // A selection that shows at once still waits for the helper to end:
        // it has to outlive the process that made it.
        let mut backend = Fake::new(&[(0, Ok(kanade())), (200, Ok(abc()))]);
        transaction(&mut backend, Operation::Update, || Ok(())).unwrap();
        assert!(backend.now() >= ms(2300));
        assert!(backend.now() < ms(3500));
    }

    #[test]
    fn a_selection_that_comes_back_to_the_original_stops() {
        // While the helper still runs, and when the helper has ended.
        for back in [1200, 2600] {
            let mut backend =
                Fake::new(&[(0, Ok(kanade())), (300, Ok(abc())), (back, Ok(kanade()))]);
            let report = stopped_report(&mut backend, "while the selection was being confirmed");
            assert_eq!(backend.selections, 1);
            assert!(backend.now() >= ms(2300), "the helper is waited for");
            assert!(
                report.contains("and then the original input source again"),
                "{report}"
            );
            assert!(
                report.contains("the original input source is selected"),
                "{report}"
            );
            assert!(report.contains("choose ABC"), "{report}");
        }
    }

    #[test]
    fn another_source_is_left_selected() {
        let mut backend = Fake::new(&[(0, Ok(kanade())), (900, Ok(dvorak()))]);
        let report = stopped_report(&mut backend, "while the selection was being confirmed");
        assert!(
            report.contains(
                "another input source was read as selected: com.apple.keylayout.Dvorak (no input mode)"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "com.apple.keylayout.Dvorak (no input mode) is selected and was left as it is"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "run the installer again while com.apple.keylayout.Dvorak (no input mode) stays selected"
            ),
            "{report}"
        );
        assert!(!report.contains("choose ABC"), "{report}");

        // Seen once and gone again: the attempt still ends, and the layout
        // this attempt selected is not taken for its own.
        let mut backend = Fake::new(&[(0, Ok(kanade())), (300, Ok(dvorak())), (700, Ok(abc()))]);
        let report = stopped_report(&mut backend, "while the selection was being confirmed");
        assert!(
            report.contains("another input source was read as selected"),
            "{report}"
        );
        assert!(
            report.contains(
                "com.apple.keylayout.ABC (no input mode) is selected and was left as it is"
            ),
            "{report}"
        );
    }

    #[test]
    fn a_selection_made_before_the_installer_acts_is_not_undone() {
        // The user chose the layout themselves before the first reading: the
        // installer starts no helper and selects nothing.
        let mut backend = Fake::new(&[(0, Ok(abc()))]);
        let report = stopped_report(&mut backend, "before a selection was requested");
        assert_eq!(backend.selections, 0);
        assert!(
            report.contains(
                "the installer selected nothing: com.apple.keylayout.ABC (no input mode) was already selected"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "com.apple.keylayout.ABC (no input mode) is selected and was left as it is"
            ),
            "{report}"
        );
        assert!(!report.contains("started the helper"), "{report}");

        // They chose it after the first reading: the helper reads the
        // selection itself and reports that it called nothing. The layout
        // that is now selected is theirs, so Kanade is not selected again.
        let mut backend = Fake::new(&[(0, Ok(kanade())), (200, Ok(abc()))]);
        backend.selection = (
            ms(150),
            Ok(Selection::Skipped(Skip::SelectionChanged(abc()))),
        );
        let report = stopped_report(&mut backend, "while the expected source was being selected");
        assert_eq!(backend.selections, 1);
        assert!(
            report.contains("the helper finished: it selected nothing"),
            "{report}"
        );
        assert!(
            report.contains("run the installer again while com.apple.keylayout.ABC"),
            "{report}"
        );
    }

    #[test]
    fn an_unreadable_selection_stops() {
        // Before anything is selected.
        let mut backend = Fake::new(&[(0, Err("input source unavailable"))]);
        let report = stopped_report(&mut backend, "before a selection was requested");
        assert_eq!(backend.selections, 0);
        assert!(
            report.contains("a fresh process could not read the selected input source"),
            "{report}"
        );
        assert!(
            report.contains("unreadable (input source unavailable)"),
            "{report}"
        );
        assert!(
            report
                .contains("the selected input source could not be read (input source unavailable)"),
            "{report}"
        );
        assert!(report.contains("choose ABC"), "{report}");

        // After the layout was read as selected: its selection is not taken
        // for this attempt's own, so it is left.
        let mut backend = Fake::new(&[
            (0, Ok(kanade())),
            (300, Ok(abc())),
            (900, Err("input source unavailable")),
            (1100, Ok(abc())),
        ]);
        let report = stopped_report(&mut backend, "while the selection was being confirmed");
        assert_eq!(backend.selections, 1);
        assert!(
            report.contains("a fresh process could not read the selected input source"),
            "{report}"
        );
        assert!(
            report.contains(
                "com.apple.keylayout.ABC (no input mode) is selected and was left as it is"
            ),
            "{report}"
        );
    }

    #[test]
    fn a_refused_or_unreported_selection_stops() {
        let mut backend = Fake::new(&[(0, Ok(kanade()))]);
        backend.selection = (ms(150), Ok(Selection::Refused(-50)));
        let report = stopped_report(&mut backend, "while the expected source was being selected");
        assert!(
            report.contains("macOS refused the selection request (status -50)"),
            "{report}"
        );
        assert!(backend.now() < ms(1000), "a refusal is not waited out");

        // The helper may have selected the layout before it failed. Without
        // its report the selection is not known to be this attempt's.
        let mut backend = Fake::new(&[(0, Ok(kanade())), (300, Ok(abc()))]);
        backend.selection = (ms(400), Err("the selecting helper did not finish".into()));
        let report = stopped_report(&mut backend, "while the expected source was being selected");
        assert!(
            report.contains(
                "the selecting helper ended without a report (the selecting helper did not finish); whether it selected anything is unknown"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "com.apple.keylayout.ABC (no input mode) is selected and was left as it is"
            ),
            "{report}"
        );

        for skip in [
            Skip::LayoutChanged(dvorak()),
            Skip::LayoutUnavailable(abc()),
            Skip::Unreadable("input source unavailable".into()),
        ] {
            let mut backend = Fake::new(&[(0, Ok(kanade()))]);
            backend.selection = (ms(150), Ok(Selection::Skipped(skip.clone())));
            let report =
                stopped_report(&mut backend, "while the expected source was being selected");
            assert!(
                report.contains(&format!("the installer selected nothing: {skip}")),
                "{report}"
            );
        }

        // A helper that never ran is known to have selected nothing.
        let mut backend = Fake::new(&[(0, Ok(kanade()))]);
        backend.fail_begin = true;
        let report = stopped_report(&mut backend, "while the expected source was being selected");
        assert_eq!(backend.selections, 0);
        assert!(
            report.contains(
                "the installer selected nothing: the selecting helper could not be started (No such file or directory)"
            ),
            "{report}"
        );
        assert!(!report.contains("started the helper"), "{report}");
        assert!(!report.contains("the helper finished"), "{report}");
        assert!(!report.contains("unknown"), "{report}");
        assert!(
            report.contains("the original input source is selected"),
            "{report}"
        );
    }

    #[test]
    fn the_last_reading_before_the_update_must_still_match() {
        // Confirmed, and then something else at the reading that precedes
        // the request to quit.
        for (after, expected) in [
            (Ok(kanade()), "and then the original input source again"),
            (Ok(dvorak()), "another input source was read as selected"),
            (
                Err("input source unavailable".to_owned()),
                "a fresh process could not read the selected input source",
            ),
        ] {
            let mut backend = Fake::new(&[(0, Ok(kanade())), (300, Ok(abc()))]);
            backend.after_notice = Some(after);
            let report =
                stopped_report(&mut backend, "at the last reading before Kanade is stopped");
            assert_eq!(backend.notices.len(), 1, "the selection was confirmed");
            assert!(report.contains(expected), "{report}");
        }
    }

    #[test]
    fn another_selected_source_needs_no_handoff() {
        let mut backend = Fake::new(&[(0, Ok(dvorak()))]);
        backend.lease = None;
        let mut updates = 0;
        transaction(&mut backend, Operation::Update, || {
            updates += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(updates, 1);
        assert_eq!(backend.selections, 0);
        assert_eq!(backend.restore_requests, 0);
        assert!(backend.notices.is_empty());

        // A failed update has nothing to select again either.
        let error =
            transaction::<_, ()>(&mut backend, Operation::Update, || bail!("update failed"))
                .unwrap_err();
        assert_eq!(format!("{error:#}"), "update failed");
        assert_eq!(exit_code(&error), 1);
        assert_eq!(backend.restore_requests, 0);
        assert!(backend.notices.is_empty());

        // Kanade became selected after the preparation read another source:
        // its process must not be asked to quit.
        let mut backend = Fake::new(&[(0, Ok(kanade()))]);
        backend.lease = None;
        let report = stopped_report(&mut backend, "at the last reading before Kanade is stopped");
        assert_eq!(backend.selections, 0);
        assert!(
            report.contains(
                "Kanade was read as selected immediately before it would have been stopped"
            ),
            "{report}"
        );
        assert!(
            report.contains("expected: any input source other than Kanade"),
            "{report}"
        );
        assert!(report.contains("choose ABC"), "{report}");
    }

    #[test]
    fn a_failed_update_restores_only_its_confirmed_selection() {
        let script = [(0, Ok(kanade())), (300, Ok(abc()))];
        let mut backend = Fake::new(&script);
        let error =
            transaction::<_, ()>(&mut backend, Operation::Update, || bail!("update failed"))
                .unwrap_err();
        assert_eq!(format!("{error:#}"), "update failed");
        assert!(!stopped(&error));
        assert_eq!(exit_code(&error), 1);
        assert_eq!((backend.restore_requests, backend.restored), (1, 1));
        assert_eq!(
            backend.notices[1],
            "restored the Kanade input source: dev.kanade.inputmethod.Kanade.Hiragana (input mode com.apple.inputmethod.Japanese)"
        );

        // macOS selected the input method and reported no mode.
        let mut parent = kanade();
        parent.id = "dev.kanade.inputmethod.Kanade".into();
        parent.mode = None;
        let mut backend = Fake::new(&script);
        backend.restore = Ok(parent);
        let error =
            transaction::<_, ()>(&mut backend, Operation::Update, || bail!("update failed"))
                .unwrap_err();
        assert_eq!(format!("{error:#}"), "update failed");
        assert_eq!(
            backend.notices[1],
            "selected Kanade again, but its input mode could not be confirmed: dev.kanade.inputmethod.Kanade (no input mode)"
        );

        // The request was made and a fresh process reads the layout still.
        let mut backend = Fake::new(&script);
        backend.restore = Ok(abc());
        let error =
            transaction::<_, ()>(&mut backend, Operation::Update, || bail!("update failed"))
                .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "the input source was not restored (dev.kanade.inputmethod.Kanade.Hiragana (input mode com.apple.inputmethod.Japanese) was requested, but a fresh process read com.apple.keylayout.ABC (no input mode)); select Kanade from the input menu: update failed"
        );
        assert_eq!(backend.notices.len(), 1);

        let mut backend = Fake::new(&script);
        backend.restore = Err("the original Kanade input mode cannot be uniquely restored".into());
        let error =
            transaction::<_, ()>(&mut backend, Operation::Update, || bail!("update failed"))
                .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "the input source was not restored (the restoring helper failed: the original Kanade input mode cannot be uniquely restored); select Kanade from the input menu: update failed"
        );
        assert_eq!((backend.restore_requests, backend.restored), (1, 0));
    }

    #[test]
    fn a_selection_changed_during_the_update_is_kept() {
        for (during, expected) in [
            (
                Ok(dvorak()),
                "no restore operation was performed; com.apple.keylayout.Dvorak (no input mode) is selected and was left as it is",
            ),
            (
                Ok(kanade()),
                "no restore operation was performed; the original input source is selected: dev.kanade.inputmethod.Kanade.Hiragana (input mode com.apple.inputmethod.Japanese)",
            ),
        ] {
            let mut backend = Fake::new(&[(0, Ok(kanade())), (300, Ok(abc()))]);
            let world = backend.world.clone();
            let error = transaction::<_, ()>(&mut backend, Operation::Update, || {
                world.select(during.clone());
                bail!("update failed")
            })
            .unwrap_err();
            assert_eq!(format!("{error:#}"), "update failed");
            // The restoring helper read the selection and selected nothing.
            assert_eq!((backend.restore_requests, backend.restored), (1, 0));
            assert_eq!(backend.notices[1], expected);
        }
    }

    #[test]
    fn a_successful_update_says_what_is_selected() {
        for (during, expected) in [
            (
                Ok(dvorak()),
                "com.apple.keylayout.Dvorak (no input mode) is selected after the installation and was left as it is",
            ),
            (
                Err("input source unavailable"),
                "the input source selected after the installation could not be read (input source unavailable); select Kanade from the input menu to resume",
            ),
        ] {
            let mut backend = Fake::new(&[(0, Ok(kanade())), (300, Ok(abc()))]);
            let world = backend.world.clone();
            let value = transaction(&mut backend, Operation::Update, || {
                world.select(during.clone());
                Ok(42)
            })
            .unwrap();
            assert_eq!(value, 42);
            assert_eq!(backend.restore_requests, 0);
            assert_eq!(backend.notices[1], expected);
        }
    }

    #[test]
    fn a_removal_reads_nothing_afterwards() {
        // The installed helper removes its own executable with Kanade, so no
        // process can be started for a reading once the removal has run.
        let mut backend = Fake::new(&[(0, Ok(kanade())), (300, Ok(abc()))]);
        let world = backend.world.clone();
        let mut removed = None;
        transaction(&mut backend, Operation::Removal, || {
            world.select(Err("No such file or directory"));
            removed = Some(world.now.get());
            Ok(())
        })
        .unwrap();
        assert_eq!(Some(backend.now()), removed, "nothing was read afterwards");
        assert_eq!(
            backend.notices,
            [
                "selected com.apple.keylayout.ABC (no input mode) in place of Kanade; fresh processes confirmed it",
                "com.apple.keylayout.ABC (no input mode) was selected when Kanade was removed and was left as it is",
            ]
        );

        // A removal that fails leaves Kanade installed, and it is selected
        // again like after a failed update.
        let mut backend = Fake::new(&[(0, Ok(kanade())), (300, Ok(abc()))]);
        let error =
            transaction::<_, ()>(&mut backend, Operation::Removal, || bail!("removal failed"))
                .unwrap_err();
        assert_eq!(format!("{error:#}"), "removal failed");
        assert_eq!((backend.restore_requests, backend.restored), (1, 1));

        // One that cannot start is stopped like an update.
        let mut backend = Fake::new(&[(0, Ok(kanade()))]);
        let error = transaction(&mut backend, Operation::Removal, || -> Result<()> {
            panic!("must not remove")
        })
        .unwrap_err();
        assert_eq!(exit_code(&error), INPUT_SOURCE_UNCONFIRMED);
        assert_eq!(backend.restore_requests, 0);
    }

    #[test]
    fn an_unwinding_update_still_restores() {
        let mut backend = Fake::new(&[(0, Ok(kanade())), (300, Ok(abc()))]);
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<()> = transaction(&mut backend, Operation::Update, || {
                panic!("interrupted update")
            });
        }));
        assert!(panic.is_err());
        assert_eq!((backend.restore_requests, backend.restored), (1, 1));
        assert!(backend.notices[1].starts_with("restored the Kanade input source"));

        let mut backend = Fake::new(&[(0, Ok(kanade())), (300, Ok(abc()))]);
        backend.restore = Err("restore failed".into());
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<()> = transaction(&mut backend, Operation::Update, || {
                panic!("interrupted update")
            });
        }));
        assert!(panic.is_err());
        assert_eq!(
            backend.notices[1],
            "the restoring helper failed: restore failed; select Kanade from the input menu"
        );
    }

    #[test]
    fn a_failed_preparation_changes_nothing() {
        let mut backend = Fake::new(&[(0, Ok(kanade()))]);
        backend.fail_prepare = true;
        let report = stopped_report(
            &mut backend,
            "while looking up the selected source and an enabled ASCII layout",
        );
        assert!(report.contains("could not prepare the switch (switch failed)"));
        assert!(report.contains("choose ABC"));
        assert_eq!(backend.selections, 0);
        assert_eq!(backend.restore_requests, 0);
        assert_eq!(
            backend.now(),
            READING,
            "read once to report the final state"
        );
    }

    #[test]
    fn scripted_attempts_never_update_or_reselect_out_of_turn() {
        // A fixed xorshift sequence: the same scripts on every run.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        // How the attempts ended, to see that the scripts reach every end.
        let mut ends: BTreeMap<&str, usize> = BTreeMap::new();
        for case in 0..6000 {
            // Mostly the ordinary course: Kanade first, the layout after it.
            let first = match next(10) {
                0 => Ok(abc()),
                1 => Ok(dvorak()),
                2 => unreadable(),
                _ => Ok(kanade()),
            };
            let mut script = vec![(0, first)];
            let mut at = 0;
            for _ in 0..next(4) {
                at += 1 + next(3500);
                let reading = match next(10) {
                    0 | 1 => Ok(kanade()),
                    2 => Ok(dvorak()),
                    3 => unreadable(),
                    _ => Ok(abc()),
                };
                script.push((at, reading));
            }
            let mut backend = Fake::new(&script);
            if next(6) == 0 {
                backend.lease = None;
            }
            backend.fail_begin = next(25) == 0;
            let outcome = match next(12) {
                0 => Ok(Selection::Refused(-50)),
                1 => Ok(Selection::Skipped(Skip::SelectionChanged(dvorak()))),
                2 => Err("no report".to_owned()),
                _ => Ok(Selection::Accepted),
            };
            backend.selection = (ms(next(3000)), outcome.clone());
            backend.restore = match next(6) {
                0 => Err("restore failed".to_owned()),
                1 => Ok(abc()),
                _ => Ok(kanade()),
            };
            // What becomes selected while the update runs, if anything.
            let during = match next(8) {
                0 => Some(Ok(dvorak())),
                1 => Some(Ok(kanade())),
                2 => Some(unreadable()),
                _ => None,
            };
            let handed_off = backend.lease.is_some();
            let fails = next(2) == 0;
            let world = backend.world.clone();
            let mut updates = 0;
            let result = transaction(&mut backend, Operation::Update, || {
                updates += 1;
                // What the last reading saw is still selected here.
                let selected = world.read().expect("the last reading succeeded");
                if handed_off {
                    assert!(selected.same_selection(&abc()), "case {case}");
                } else {
                    assert!(!selected.kanade(), "case {case}");
                }
                if let Some(reading) = during.clone() {
                    world.select(reading);
                }
                if fails {
                    bail!("update failed");
                }
                Ok(())
            });
            assert!(backend.now() < ms(20_000), "case {case}");
            // One selection, and only when the first reading is the original.
            let first = script
                .iter()
                .rev()
                .find(|(from, _)| ms(*from) <= READING)
                .map(|(_, reading)| reading.clone());
            let selects = handed_off && !backend.fail_begin && first == Some(Ok(kanade()));
            assert_eq!(backend.selections, usize::from(selects), "case {case}");
            let end = match (updates, &result) {
                (0, Err(error)) => {
                    let report = error
                        .downcast_ref::<Stopped>()
                        .unwrap_or_else(|| panic!("case {case}: {error:#}"));
                    assert_eq!(backend.restore_requests, 0, "case {case}");
                    match &report.reason {
                        Reason::PreparationFailed(_) => {
                            panic!("preparation succeeds in this script")
                        }
                        Reason::Skipped(_) => "stopped: nothing selected",
                        Reason::Refused(_) => "stopped: refused",
                        Reason::HelperNotStarted(_) => "stopped: helper not started",
                        Reason::HelperFailed(_) => "stopped: helper without a report",
                        Reason::NotApplied => "stopped: never shown",
                        Reason::Reverted => "stopped: came back",
                        Reason::Other(_) => "stopped: another source",
                        Reason::Unreadable => "stopped: unreadable",
                        Reason::KanadeSelected(_) => "stopped: Kanade selected",
                    }
                }
                (1, Ok(())) => {
                    assert!(!fails, "case {case}");
                    assert_eq!(backend.restore_requests, 0, "case {case}");
                    if handed_off {
                        "updated after a handoff"
                    } else {
                        "updated without a handoff"
                    }
                }
                (1, Err(error)) => {
                    assert!(fails && !stopped(error), "case {case}: {error:#}");
                    assert_eq!(
                        backend.restore_requests,
                        usize::from(handed_off),
                        "case {case}"
                    );
                    // Kanade is not selected over a selection made while the
                    // update ran.
                    if during.is_some() {
                        assert_eq!(backend.restored, 0, "case {case}");
                    }
                    let notice = backend.notices.last().map_or("", String::as_str);
                    if !handed_off {
                        "failed without a handoff"
                    } else if format!("{error:#}").starts_with("the input source was not restored")
                    {
                        "failed and not restored"
                    } else if notice.starts_with("no restore operation was performed") {
                        assert_eq!(backend.restored, 0, "case {case}");
                        "failed and kept"
                    } else {
                        assert!(
                            notice.starts_with("restored the Kanade input source"),
                            "case {case}: {notice}"
                        );
                        assert_eq!(backend.restored, 1, "case {case}");
                        "failed and restored"
                    }
                }
                _ => panic!("case {case}: {updates} updates, {result:?}"),
            };
            if updates == 1 && handed_off {
                assert_eq!(outcome, Ok(Selection::Accepted), "case {case}");
            }
            *ends.entry(end).or_default() += 1;
        }
        // Every end is reached, and often enough to mean something.
        assert_eq!(ends.len(), 15, "{ends:?}");
        assert!(ends.values().all(|cases| *cases >= 20), "{ends:?}");
    }
    fn timeline(reads: &[(u64, Result<Source, &str>)], finished: Option<u64>) -> Timeline {
        let mut events: Vec<_> = reads
            .iter()
            .map(|(started, seen)| Event::Read {
                started: ms(*started),
                at: ms(*started + 130),
                seen: seen.clone().map_err(str::to_owned),
            })
            .collect();
        if let Some(at) = finished {
            let index = events
                .iter()
                .position(
                    |event| matches!(event, Event::Read { started, .. } if *started >= ms(at)),
                )
                .unwrap_or(events.len());
            events.insert(
                index,
                Event::Finished {
                    at: ms(at),
                    outcome: Ok(Selection::Accepted),
                },
            );
        }
        Timeline(events)
    }

    #[test]
    fn readings_are_judged_in_order_once_the_helper_has_reported() {
        let lease = lease();
        let reads = [(0, Ok(kanade())), (200, Ok(abc())), (400, Ok(abc()))];
        // Two readings of the layout do not confirm it while the helper runs.
        assert_eq!(timeline(&reads, None).verdict(&lease, ms(9000)), None);
        // Nor when both started before it ended.
        assert_eq!(timeline(&reads, Some(450)).verdict(&lease, ms(9000)), None);
        assert_eq!(
            timeline(&reads, Some(350)).verdict(&lease, ms(600)),
            Some(Ok(()))
        );
        // One reading after the helper is not enough.
        assert_eq!(
            timeline(&reads[..2], Some(100)).verdict(&lease, ms(9000)),
            None
        );

        // The original source is waited out for the limit, and no longer.
        let original = [(0, Ok(kanade())), (200, Ok(kanade()))];
        let limit = ms(100) + CONFIRMATION_LIMIT;
        assert_eq!(
            timeline(&original, Some(100)).verdict(&lease, limit - ms(1)),
            None
        );
        assert_eq!(
            timeline(&original, Some(100)).verdict(&lease, limit),
            Some(Err(Reason::NotApplied))
        );
        // A first reading of the layout at the limit gets its second reading.
        assert_eq!(
            timeline(&reads[..2], Some(100)).verdict(&lease, limit),
            None
        );

        // The first reading that fits neither source decides, even when the
        // layout is read again after it.
        let back = [
            (0, Ok(kanade())),
            (200, Ok(abc())),
            (400, Ok(kanade())),
            (600, Ok(abc())),
            (800, Ok(abc())),
        ];
        assert_eq!(
            timeline(&back, Some(100)).verdict(&lease, ms(1000)),
            Some(Err(Reason::Reverted))
        );
        let other = [
            (0, Ok(kanade())),
            (200, Ok(dvorak())),
            (400, Ok(abc())),
            (600, Ok(abc())),
        ];
        assert_eq!(
            timeline(&other, Some(100)).verdict(&lease, ms(1000)),
            Some(Err(Reason::Other(dvorak())))
        );
        let unreadable = [
            (0, Ok(kanade())),
            (200, Err("gone")),
            (400, Ok(abc())),
            (600, Ok(abc())),
        ];
        assert_eq!(
            timeline(&unreadable, Some(100)).verdict(&lease, ms(1000)),
            Some(Err(Reason::Unreadable))
        );
    }

    #[test]
    fn a_report_lists_readings_in_order_with_their_times() {
        let mut backend = Fake::new(&[(0, Ok(kanade())), (300, Ok(abc())), (2600, Ok(kanade()))]);
        let report = stopped_report(&mut backend, "while the selection was being confirmed");
        let lines: Vec<_> = report.lines().collect();
        assert_eq!(
            lines[..5],
            [
                "the selected input source could not be confirmed, so the installed Kanade was not stopped, replaced or removed",
                "  stopped: while the selection was being confirmed",
                "  reason: the expected source was read as selected, and then the original input source again",
                "  expected: com.apple.keylayout.ABC (no input mode)",
                "  fresh processes read, in milliseconds since the handoff began:",
            ]
        );
        assert_eq!(
            lines[5..10],
            [
                "    +130 ms: dev.kanade.inputmethod.Kanade.Hiragana (input mode com.apple.inputmethod.Japanese)",
                "    +130 ms: started the helper that selects the expected source",
                "    +310 ms to +2470 ms: com.apple.keylayout.ABC (no input mode), 13 readings",
                "    +2470 ms: the helper finished: macOS accepted the request",
                "    +2650 ms: dev.kanade.inputmethod.Kanade.Hiragana (input mode com.apple.inputmethod.Japanese)",
            ]
        );
        assert_eq!(
            lines[10..],
            [
                "  restore: no restore operation was performed; the original input source is selected: dev.kanade.inputmethod.Kanade.Hiragana (input mode com.apple.inputmethod.Japanese)",
                "  next step: finish any text being composed, choose ABC (or another input source that is not Kanade) from the input menu while the window that runs the installer is in front, then run the installer again",
            ]
        );
    }

    #[test]
    fn the_helper_reads_the_selection_again_before_it_selects() {
        let lease = lease();
        assert!(lease.valid());
        assert_eq!(lease.permits_selection(&kanade(), &abc()), Ok(()));
        assert_eq!(
            lease.permits_selection(&abc(), &abc()),
            Err(Skip::SelectionChanged(abc()))
        );
        assert_eq!(
            lease.permits_selection(&kanade(), &dvorak()),
            Err(Skip::LayoutChanged(dvorak()))
        );
        let mut disabled = abc();
        disabled.enabled = false;
        assert_eq!(
            lease.permits_selection(&kanade(), &disabled),
            Err(Skip::LayoutUnavailable(disabled))
        );
        // The other mode of the same input method is another selection.
        let mut katakana = kanade();
        katakana.mode = Some("com.apple.inputmethod.Japanese.Katakana".into());
        assert_eq!(
            lease.permits_selection(&katakana, &abc()),
            Err(Skip::SelectionChanged(katakana))
        );

        for invalid in [
            Lease {
                original: abc(),
                temporary: abc(),
            },
            Lease {
                original: kanade(),
                temporary: kanade(),
            },
        ] {
            assert!(!invalid.valid());
        }
    }

    #[test]
    fn helper_requests_keep_their_wire_form() {
        // The installed helper is also started by hand to diagnose a Mac.
        for (request, expected) in [
            (Request::Prepare, r#""Prepare""#.to_owned()),
            (Request::Current, r#""Current""#.to_owned()),
            (
                Request::SelectTemporary(lease()),
                format!(
                    r#"{{"SelectTemporary":{}}}"#,
                    serde_json::to_string(&lease()).unwrap()
                ),
            ),
            (
                Request::Restore(lease()),
                format!(
                    r#"{{"Restore":{}}}"#,
                    serde_json::to_string(&lease()).unwrap()
                ),
            ),
        ] {
            assert_eq!(serde_json::to_string(&request).unwrap(), expected);
        }
        assert_eq!(
            serde_json::to_string(&abc()).unwrap(),
            r#"{"id":"com.apple.keylayout.ABC","bundle":null,"mode":null,"selectable":true,"enabled":true,"ascii":true}"#
        );
        for selection in [
            Selection::Accepted,
            Selection::Refused(-50),
            Selection::Skipped(Skip::SelectionChanged(abc())),
            Selection::Skipped(Skip::Unreadable("input source unavailable".into())),
        ] {
            let wire = serde_json::to_string(&selection).unwrap();
            assert_eq!(serde_json::from_str::<Selection>(&wire).unwrap(), selection);
        }
        for restoration in [Restoration::Restored(kanade()), Restoration::Kept(abc())] {
            let wire = serde_json::to_string(&restoration).unwrap();
            assert_eq!(
                serde_json::from_str::<Restoration>(&wire).unwrap(),
                restoration
            );
        }
    }

    #[test]
    fn parent_resolves_only_to_an_enabled_selectable_child() {
        let source = |id: &str| Source {
            id: id.into(),
            bundle: Some("dev.kanade.inputmethod.Kanade".into()),
            mode: None,
            selectable: true,
            enabled: true,
            ascii: false,
        };
        let mut parent = source("parent");
        parent.selectable = false;
        let mut child = source("child");
        child.mode = Some("com.apple.inputmethod.Japanese".into());
        assert_eq!(
            restore_index(&[parent.clone(), child.clone()], &parent).unwrap(),
            1
        );
        let mut disabled = child.clone();
        disabled.enabled = false;
        assert!(restore_index(&[parent.clone(), disabled], &parent).is_err());
        let mut another = child.clone();
        another.id = "another".into();
        assert!(restore_index(&[child, another], &parent).is_err());
    }

    #[test]
    fn only_a_stopped_attempt_gets_the_dedicated_exit_status() {
        let mut backend = Fake::new(&[(0, Ok(abc()))]);
        let error = transaction(&mut backend, Operation::Update, || Ok(())).unwrap_err();
        assert_eq!(exit_code(&error), 75);
        // Context added on the way out does not hide it.
        let wrapped = error.context("installation failed");
        assert!(stopped(&wrapped));
        assert_eq!(exit_code(&wrapped), 75);
        assert_eq!(exit_code(&anyhow!("command failed")), 1);
    }

    #[test]
    fn the_dmg_launcher_explains_the_same_exit_status() {
        let launcher = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/macos/installer/Sources/KanadeInstaller/InstallerMain.swift");
        let source = std::fs::read_to_string(launcher).unwrap();
        let declared: Vec<_> = source
            .lines()
            .filter_map(|line| {
                line.trim()
                    .strip_prefix("static let inputSourceUnconfirmedStatus: Int32 = ")
            })
            .collect();
        assert_eq!(declared, [INPUT_SOURCE_UNCONFIRMED.to_string()]);
    }
}
