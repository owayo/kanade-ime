// SPDX-License-Identifier: MIT
#![cfg_attr(
    not(test),
    deny(
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_types
    )
)]
//! Only this crate knows the upstream protocol or candidate IDs.
pub mod dictionary;
#[cfg(feature = "fault-injection")]
pub mod fault;
mod input;
pub use input::{
    InputSettings, NumpadCharacterForm, PunctuationMethod, SpaceCharacterForm, SuggestionSettings,
    SymbolMethod,
};
use kanade_ipc::{
    self as ipc, Commit, Key, Preedit, Privacy, Segment, SpecialKey, Word,
    diagnostics::{Detail, Event, Outcome, Step},
};
use prost::Message;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex,
        mpsc::{self, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[allow(dead_code, clippy::all)]
mod mozc {
    include!("generated/mozc.rs");
    pub mod config {
        include!("generated/mozc.config.rs");
    }
    pub mod commands {
        include!("generated/mozc.commands.rs");
    }
    pub mod user_dictionary {
        include!("generated/mozc.user_dictionary.rs");
    }
}
use mozc::commands as pb;
use pb::{input::CommandType as Op, session_command::CommandType as SessionOp};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("worker transport failed")]
    Io(#[from] io::Error),
    #[error("worker deadline exceeded")]
    Timeout,
    #[error("worker returned an invalid response")]
    Protocol,
    #[error("worker version or artifact does not match its lock")]
    Version,
    #[error("candidate is no longer valid")]
    StaleCandidate,
    #[error("worker declined the prediction history entry")]
    HistoryRejected,
    #[error("reading cannot be rebuilt as typed")]
    Unrestorable,
}
pub type Result<T> = std::result::Result<T, Error>;

/// What a start took of the engine's own time: to read and verify the
/// artifact, and to create the process. Nobody is waited for in either, so
/// the budget of a start does not count them. They are kept for the record
/// of the start, which then shows whether a worker or the disk was slow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwnWork {
    pub verify: Duration,
    /// Time inside `verify` spent opening the executable, even on error.
    /// Zero if the manifest was rejected before attempting to open it.
    pub verify_open: Duration,
    pub spawn: Duration,
}
/// A live worker that did not become ready. `stage` and `outcome` are the
/// predefined names the event log uses for the step that failed and for how;
/// `error` is what an ordinary call returns for the same failure. `own` is
/// what the attempt had taken of the engine's own time by then.
#[derive(Debug, thiserror::Error)]
#[error("worker did not become ready ({}: {})", .stage.code(), .outcome.code())]
pub struct StartError {
    pub stage: Step,
    pub outcome: Outcome,
    #[source]
    pub error: Error,
    pub own: OwnWork,
}
impl StartError {
    /// A failure the start found itself, not one a call reported: of reading
    /// the artifact, of creating the process, of a reply that names another
    /// release.
    fn of(stage: Step, error: Error) -> Self {
        let outcome = match &error {
            Error::Io(_) => Outcome::Io,
            Error::Timeout => Outcome::TimedOut,
            Error::Version => Outcome::Mismatch,
            _ => Outcome::InvalidReply,
        };
        Self {
            stage,
            outcome,
            error,
            own: OwnWork::default(),
        }
    }
    fn after(mut self, own: OwnWork) -> Self {
        self.own = own;
        self
    }
}
impl From<StartError> for Error {
    fn from(failure: StartError) -> Self {
        failure.error
    }
}
/// A call to the worker that returned no usable reply.
struct Fault {
    step: Step,
    outcome: Outcome,
    error: Error,
}
impl From<Fault> for Error {
    fn from(fault: Fault) -> Self {
        fault.error
    }
}
impl From<Fault> for StartError {
    fn from(fault: Fault) -> Self {
        Self {
            stage: fault.step,
            outcome: fault.outcome,
            error: fault.error,
            own: OwnWork::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(u64);
impl SessionId {
    /// Local session IDs are scoped to the backend that created them.
    /// A Mozc session must still use the ID returned by its worker.
    pub const fn in_process(raw: u64) -> Self {
        Self(raw)
    }

    /// Identifier for a scripted backend in engine tests.
    pub const fn scripted(raw: u64) -> Self {
        Self(raw)
    }
}
#[derive(Clone, Copy, Debug)]
pub enum LearningKind {
    Conversion,
    Prediction,
}
#[derive(Clone, Debug, PartialEq)]
pub struct FocusCandidate {
    pub value: String,
    pub reading: String,
    pub annotation: String,
    pub transliteration: bool,
    /// Pinned Mozc's segment-history eraser only supports candidate index zero.
    pub history_deletable: bool,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub synthetic_preview: bool,
    pub undo_mozc_commit: bool,
    pub consumed: bool,
    pub preedit: Preedit,
    pub commit: Option<Commit>,
    pub candidates: Vec<FocusCandidate>,
    pub selected: usize,
    pub focused_segment: usize,
    pub converting: bool,
    /// The current worker reply offers candidates for an unconverted composition.
    pub suggesting: bool,
}
pub trait ConversionEngine {
    /// Process-backed engines expose their verified executable so optional searches
    /// can run in a separate worker and profile. In-process backends need no executable.
    fn probe_binary(&self) -> Option<&Path> {
        None
    }
    /// A rejected word leaves the session usable. Other errors can indicate
    /// that the worker did not answer or returned an invalid reply.
    fn add_history(&mut self, reading: &str, value: &str) -> Result<()>;
    fn create_session(&mut self) -> Result<SessionId>;
    fn delete_session(&mut self, session: SessionId) -> Result<()>;
    fn set_privacy(&mut self, privacy: Privacy) -> Result<()>;
    /// Makes the worker type a space, punctuation and symbols as `input`
    /// says, and keeps whether it learns. Sends nothing while the worker
    /// already types that way. Every session loses what it could undo, so
    /// this is for a moment without a composition or an unacknowledged edit.
    /// After an error the worker may type either way: replace it before it
    /// is given input.
    fn set_input(&mut self, input: InputSettings) -> Result<()> {
        if self.input() == input {
            Ok(())
        } else {
            Err(io::Error::from(io::ErrorKind::Unsupported).into())
        }
    }
    /// How the worker types: as it was started, or as it was last told.
    fn input(&self) -> InputSettings {
        InputSettings::default()
    }
    fn key(&mut self, session: SessionId, key: &Key, preceding: &str) -> Result<Snapshot>;
    /// A frontend that cannot show suggestions can skip them for this key.
    /// Backends without suggestions can use their ordinary key handling.
    fn key_with_suggestions(
        &mut self,
        session: SessionId,
        key: &Key,
        preceding: &str,
        _request_suggestion: bool,
    ) -> Result<Snapshot> {
        self.key(session, key, preceding)
    }
    fn select(&mut self, session: SessionId, value: &str) -> Result<Snapshot>;
    /// Accept an ordinary conversion with Enter. Only a backend that can
    /// verify the focused segment and candidate ID may omit the selection.
    fn submit_selected(
        &mut self,
        session: SessionId,
        _displayed: &Snapshot,
        value: &str,
    ) -> Result<Snapshot> {
        self.select(session, value)?;
        self.submit(session)
    }
    /// Commit the displayed suggestion using its ID from this composition.
    fn submit_suggestion(&mut self, _session: SessionId, _value: &str) -> Result<Snapshot> {
        Err(Error::StaleCandidate)
    }
    /// Explicitly erase only a currently displayed candidate at upstream index zero.
    /// The returned snapshot reports Mozc's result; consumption is not proof of erasure.
    fn delete_candidate_history(&mut self, session: SessionId, value: &str) -> Result<Snapshot>;
    fn submit(&mut self, session: SessionId) -> Result<Snapshot>;
    fn reset(&mut self, session: SessionId) -> Result<()>;
    fn undo_learning(&mut self, session: SessionId) -> Result<()>;
    fn sync(&mut self) -> Result<()>;
    /// Bounds all calls made until the next change. `None` restores the
    /// per-call limit. An engine sets this once per request.
    fn set_deadline(&mut self, _deadline: Option<Instant>) {}
    /// False once the worker process itself failed and must be restarted. An
    /// error from a healthy worker concerns one session only.
    fn healthy(&self) -> bool {
        true
    }
    /// Rebuilds an unconverted reading at its end. Nothing is committed or learned.
    /// `Error::Unrestorable` means the session is empty and usable.
    fn restore(&mut self, _session: SessionId, _reading: &str) -> Result<Snapshot> {
        Err(Error::Unrestorable)
    }
    /// Restore at an acknowledged UTF-16 boundary in the reading.
    fn restore_at(
        &mut self,
        session: SessionId,
        reading: &str,
        cursor_utf16: u32,
    ) -> Result<Snapshot> {
        if cursor_utf16 != ipc::utf16_len(reading) {
            return Err(Error::Unrestorable);
        }
        self.restore(session, reading)
    }
}
/// The half of an exchange in which the pipe to the worker failed.
enum Broken {
    Write(io::Error),
    Read(io::Error),
}
struct Job {
    #[cfg(feature = "fault-injection")]
    before_sync_reply: Option<fault::SyncHook>,
    #[cfg(feature = "fault-injection")]
    step: Step,
    input: Vec<u8>,
    response: SyncSender<std::result::Result<Vec<u8>, Broken>>,
}
/// A child process that is killed and reaped when this is dropped. It holds
/// the child from the moment it exists, so that no failure after that leaves
/// a worker running or unreaped.
struct Reaped(Child);
impl Reaped {
    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Drop for Reaped {
    fn drop(&mut self) {
        self.stop();
    }
}
/// The lock that gives one worker its profile. It is unlocked, not only
/// closed: on Unix a process that another thread is creating holds a copy of
/// the open file until it runs its own program, and a lock that was only
/// closed would stay taken that long, against the worker that replaces this
/// one.
struct ProfileLock(File);
impl Drop for ProfileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
struct Process {
    child: Reaped,
    #[cfg(feature = "fault-injection")]
    on_reply: Option<fault::ReplyHook>,
    #[cfg(feature = "fault-injection")]
    before_sync_reply: Option<fault::SyncHook>,
    probe: bool,
    /// The process stopped answering, its pipe broke or its transport is
    /// gone; it must be replaced.
    failed: bool,
    /// The end of the process is accounted for: it ended by itself and that
    /// is recorded, or it is being stopped here.
    ended: bool,
    /// The exit code of a process that was found to have ended by itself.
    exit: Option<u32>,
    /// Its pipe closed or could not be written while the process was still
    /// there: it is ending. Nothing is done to it until it is retired,
    /// which gives it the time to end and looks how it did.
    leaving: bool,
    jobs: Option<SyncSender<Job>>,
    thread: Option<JoinHandle<()>>,
    _lock: Option<ProfileLock>,
}
/// Whether an answer that came in time was slow: it took half or more of
/// what the call was allowed, or of what an ordinary call is allowed where
/// a start allowed it more. A call that is answered takes well under a
/// millisecond, so such an answer is recorded although the call succeeded.
/// These records show how near the calls of a loaded machine come to their
/// limits, which a record of the calls that passed them cannot.
fn slow(waited: Duration, limit: Duration) -> bool {
    waited * 2 >= limit.min(ipc::WORKER_TIMEOUT)
}
/// Bounds the records of slow answers. The event log is emptied when it is
/// full, so a machine on which every answer is slow would otherwise push
/// out what was recorded before, within the hour.
struct SlowAnswers {
    /// When the latest records were made, the oldest first.
    recorded: VecDeque<Instant>,
}
impl SlowAnswers {
    /// So many records are made within any span of `WINDOW`. Equal ones in
    /// a row are written as one line with a count.
    const RECORDS: usize = 16;
    const WINDOW: Duration = Duration::from_secs(600);
    const fn new() -> Self {
        Self {
            recorded: VecDeque::new(),
        }
    }
    /// Whether a slow answer at `now` is recorded.
    fn admit(&mut self, now: Instant) -> bool {
        let past = |at: &Instant| now.saturating_duration_since(*at) >= Self::WINDOW;
        while self.recorded.front().is_some_and(past) {
            self.recorded.pop_front();
        }
        let admitted = self.recorded.len() < Self::RECORDS;
        if admitted {
            self.recorded.push_back(now);
        }
        admitted
    }
}
/// The records of slow answers that this process made of late. They are
/// counted for the engine and not for one worker: a worker that is replaced
/// does not bring a new allowance.
static SLOW_ANSWERS: Mutex<SlowAnswers> = Mutex::new(SlowAnswers::new());
/// A worker whose pipe closed is ending. When it is retired it is given
/// this long to do so, so that its exit code can be recorded, before it is
/// stopped.
const LEAVING: Duration = Duration::from_millis(250);
/// The event for each way a call fails: of the live worker, and of a probe.
type Events = (Event, Event);
const REQUEST_EXPIRED: Events = (Event::WorkerRequestExpired, Event::ProbeRequestExpired);
const CALL_TIMED_OUT: Events = (Event::WorkerCallTimedOut, Event::ProbeCallTimedOut);
const CALL_FAILED: Events = (Event::WorkerCallFailed, Event::ProbeCallFailed);
const TRANSPORT_LOST: Events = (Event::WorkerTransportLost, Event::ProbeTransportLost);
impl Process {
    /// Creates the worker's process on its profile. A failure is of the
    /// step `spawn`, and keeps the error the system gave.
    fn spawn(binary: &Path, profile: &Path, probe: bool) -> std::result::Result<Self, StartError> {
        let failed = |error: io::Error| StartError::of(Step::Spawn, Error::Io(error));
        fs::create_dir_all(profile).map_err(failed)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(profile, fs::Permissions::from_mode(0o700)).map_err(failed)?;
        }
        let lock = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(profile.join("kanade-worker.lock"))
            .map_err(failed)?;
        let lock = ProfileLock(lock);
        lock.0.try_lock().map_err(|error| match error {
            // Only this means that another worker has the profile. Creating
            // a thread can fail with the same kind of error, and is not it.
            TryLockError::WouldBlock => StartError {
                stage: Step::Spawn,
                outcome: Outcome::ProfileLocked,
                error: Error::Io(io::ErrorKind::WouldBlock.into()),
                own: OwnWork::default(),
            },
            TryLockError::Error(error) => failed(error),
        })?;
        let mut command = Command::new(binary);
        command
            .arg(profile)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // This worker uses pipes and starts no console helpers. Avoid
            // allocating even a hidden console and its host process.
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            command.creation_flags(DETACHED_PROCESS);
        }
        let mut child = Reaped(command.spawn().map_err(failed)?);
        let unpiped = || StartError::of(Step::Spawn, Error::Protocol);
        let mut input = child.0.stdin.take().ok_or_else(unpiped)?;
        let mut output = child.0.stdout.take().ok_or_else(unpiped)?;
        let (tx, rx) = mpsc::sync_channel::<Job>(1);
        #[cfg(feature = "fault-injection")]
        let mut delay = (!probe).then(fault::Delay::for_next_live_worker).flatten();
        let thread = std::thread::Builder::new()
            .name(ipc::diagnostics::Thread::WORKER_TRANSPORT.into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let result = ipc::write_frame(&mut input, &job.input)
                        .map_err(Broken::Write)
                        .and_then(|()| ipc::read_frame(&mut output).map_err(Broken::Read));
                    #[cfg(feature = "fault-injection")]
                    if let Some(delay) = &mut delay {
                        delay.hold(job.step, result.is_ok());
                    }
                    #[cfg(feature = "fault-injection")]
                    if result.is_ok()
                        && let Some(hook) = job.before_sync_reply
                    {
                        hook();
                    }
                    let failed = result.is_err();
                    let _ = job.response.send(result);
                    if failed {
                        // Nothing more is carried. The pipes stay open until
                        // the owner lets the queue go: closing the worker's
                        // input makes a worker that still runs leave by
                        // itself, and the owner first looks whether the
                        // process had ended without that.
                        while rx.recv().is_ok() {}
                        break;
                    }
                }
            })
            .map_err(failed)?;
        Ok(Self {
            child,
            #[cfg(feature = "fault-injection")]
            on_reply: None,
            #[cfg(feature = "fault-injection")]
            before_sync_reply: None,
            probe,
            failed: false,
            ended: false,
            exit: None,
            leaving: false,
            jobs: Some(tx),
            thread: Some(thread),
            _lock: Some(lock),
        })
    }
    /// One call, and the checks every reply must pass.
    fn call(
        &mut self,
        step: Step,
        input: pb::Input,
        limit: Duration,
    ) -> std::result::Result<pb::Output, Fault> {
        let session = input.id;
        let (reply, waited) = self.exchange(step, input.encode_to_vec(), limit)?;
        let output = pb::Output::decode(reply.as_slice())
            .ok()
            .filter(|output| {
                // ADD_USER_HISTORY has no session. Mozc answers SESSION_FAILURE
                // for words the predictor declines, such as identifiers starting with '_'.
                let declined = step == Step::AddHistory
                    && output.error_code() == pb::output::ErrorCode::SessionFailure;
                (output.error_code.unwrap_or(0) == 0 || declined)
                    && !(session.is_some() && output.id == Some(0))
            })
            .ok_or(Fault {
                step,
                outcome: Outcome::InvalidReply,
                error: Error::Protocol,
            })?;
        self.answered(step, waited, limit);
        #[cfg(feature = "fault-injection")]
        {
            fault::count_call();
            if let Some(hook) = &mut self.on_reply {
                hook(step, limit);
            }
        }
        Ok(output)
    }
    /// Notes an answer that passed the checks of a reply. One that took
    /// long is recorded although it came in time; see `slow`.
    fn answered(&self, step: Step, waited: Duration, limit: Duration) {
        if self.probe || !slow(waited, limit) {
            return;
        }
        // Held for a few memory operations, and only after a slow answer.
        let admitted = SLOW_ANSWERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .admit(Instant::now());
        if admitted {
            let detail = Detail::call(step, Outcome::Answered, waited, limit);
            ipc::diagnostics::record_with(Event::WorkerCallSlow, detail);
        }
    }
    /// Ends the process for good. Its transport thread ends once the pipe
    /// closes and is joined when the process is retired.
    fn stop(&mut self) {
        self.failed = true;
        // A process that had already ended did so by itself; from here on
        // its end is this side's doing.
        self.note_exit(Duration::ZERO);
        self.ended = true;
        self.child.stop();
        self.jobs = None;
    }
    /// Records the exit code of a live worker that has ended by itself, the
    /// first time it is found so: a pipe that closed says that a worker is
    /// gone, and only this says how. A process that is still ending is
    /// given `patience` to finish.
    fn note_exit(&mut self, patience: Duration) {
        let until = Instant::now() + patience;
        while !self.ended {
            match self.child.0.try_wait() {
                Ok(Some(status)) => {
                    self.ended = true;
                    let code = ipc::diagnostics::exit_code(status);
                    self.exit = Some(code);
                    if !self.probe {
                        ipc::diagnostics::record_with(Event::WorkerExited, Detail::ExitCode(code));
                    }
                }
                Ok(None) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                _ => break,
            }
        }
    }
    /// Stops the process and waits for everything that served it. Afterwards
    /// no call is in flight, the child is reaped and the profile is unlocked.
    fn retire(&mut self) {
        if self.leaving {
            // Not while a key waited for its reply: here, where the worker
            // is replaced, it is given the time to finish ending.
            self.note_exit(LEAVING);
        }
        self.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self._lock.take();
    }
    /// Records a call that returned no reply, and names it for its caller.
    fn fault(
        &self,
        step: Step,
        ((live, probe), outcome, error): (Events, Outcome, Error),
        elapsed: Duration,
        limit: Duration,
    ) -> Fault {
        ipc::diagnostics::record_with(
            if self.probe { probe } else { live },
            Detail::call(step, outcome, elapsed, limit),
        );
        Fault {
            step,
            outcome,
            error,
        }
    }
    /// Hands one request to the transport thread and waits `limit` for its
    /// reply, which is returned with the time the caller waited for it.
    /// Every way of getting none has its own record. The record is made,
    /// with the time the caller waited, before the worker is stopped:
    /// stopping waits for the process to end, and a record made after it
    /// would come late, or not at all if the engine ends meanwhile.
    fn exchange(
        &mut self,
        step: Step,
        input: Vec<u8>,
        limit: Duration,
    ) -> std::result::Result<(Vec<u8>, Duration), Fault> {
        let started = Instant::now();
        if limit.is_zero() {
            // Nothing was sent. A search can still delete its temporary
            // session on a separate deadline before reusing this process.
            let expired = (REQUEST_EXPIRED, Outcome::Expired, Error::Timeout);
            return Err(self.fault(step, expired, Duration::ZERO, limit));
        }
        let broken = || Error::Io(io::ErrorKind::BrokenPipe.into());
        let (tx, rx) = mpsc::sync_channel(1);
        let job = Job {
            #[cfg(feature = "fault-injection")]
            before_sync_reply: if step == Step::Sync {
                self.before_sync_reply.take()
            } else {
                None
            },
            #[cfg(feature = "fault-injection")]
            step,
            input,
            response: tx,
        };
        // A worker that failed is asked nothing more, also while its pipes
        // are still held open for it to end.
        let jobs = self.jobs.as_ref().filter(|_| !self.failed);
        let refused = match jobs.map(|jobs| jobs.try_send(job)) {
            Some(Ok(())) => None,
            // Calls are made one at a time, so nothing can be waiting here.
            Some(Err(TrySendError::Full(_))) => Some(Outcome::SubmitFull),
            Some(Err(TrySendError::Disconnected(_))) | None => Some(Outcome::SubmitDisconnected),
        };
        if let Some(outcome) = refused {
            // Nothing was handed over, and the next call would fare no better.
            let lost = (TRANSPORT_LOST, outcome, broken());
            let fault = self.fault(step, lost, started.elapsed(), limit);
            self.stop();
            return Err(fault);
        }
        let received = rx.recv_timeout(limit);
        let elapsed = started.elapsed();
        let failure = match received {
            Ok(Ok(reply)) => return Ok((reply, elapsed)),
            Ok(Err(Broken::Write(error))) => (CALL_FAILED, Outcome::WriteIo, Error::Io(error)),
            Ok(Err(Broken::Read(error))) => {
                let outcome = match error.kind() {
                    io::ErrorKind::UnexpectedEof => Outcome::ReadEof,
                    _ => Outcome::ReadIo,
                };
                (CALL_FAILED, outcome, Error::Io(error))
            }
            // The request was handed over; whether the worker received it is
            // not known. A late reply could not be told from the reply to the
            // next request, so this worker answers nothing more.
            Err(RecvTimeoutError::Timeout) => (CALL_TIMED_OUT, Outcome::TimedOut, Error::Timeout),
            Err(RecvTimeoutError::Disconnected) => {
                (TRANSPORT_LOST, Outcome::ReplyDisconnected, broken())
            }
        };
        // A pipe that closed, or that could not be written, belongs to a
        // worker that is gone or going.
        let leaving = matches!(failure.1, Outcome::ReadEof | Outcome::WriteIo);
        let fault = self.fault(step, failure, elapsed, limit);
        if leaving {
            // Looked at once: the caller, which can be a key, is not held
            // until the worker has finished ending.
            self.note_exit(Duration::ZERO);
            if !self.ended {
                self.failed = true;
                self.leaving = true;
                return Err(fault);
            }
        }
        self.stop();
        Err(fault)
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.retire();
    }
}

#[derive(serde::Deserialize)]
struct Manifest {
    worker_protocol: u32,
    mozc_commit: String,
    tag: String,
    sha256: String,
}
/// The pinned upstream release and the verified worker executable. The
/// executable embeds its dictionary, so the digest also identifies the data.
/// The release fields come from the lock the manifest was checked against;
/// the worker is not asked for them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerIdentity {
    pub tag: String,
    pub commit: String,
    pub data_version: u32,
    pub engine_version: u32,
    pub sha256: String,
    pub protocol: u32,
}
pub fn verify_artifact(binary: &Path) -> Result<()> {
    worker_identity(binary, || File::open(binary)).map(drop)
}
fn worker_identity<R: io::Read>(
    binary: &Path,
    open: impl FnOnce() -> io::Result<R>,
) -> Result<WorkerIdentity> {
    let adjacent = binary.with_file_name("manifest.json");
    let manifest_path = if adjacent.is_file() {
        adjacent
    } else {
        binary
            .parent()
            .and_then(Path::parent)
            .ok_or(Error::Version)?
            .join("Resources/manifest.json")
    };
    let manifest: Manifest =
        serde_json::from_slice(&fs::read(manifest_path)?).map_err(|_| Error::Version)?;
    let lock: toml::Value = toml::from_str(include_str!("../../../locks/mozc.lock.toml"))
        .map_err(|_| Error::Version)?;
    if lock["mozc"]["commit"].as_str() != Some(manifest.mozc_commit.as_str())
        || manifest.worker_protocol != 2
        || lock["mozc"]["tag"].as_str() != Some(manifest.tag.as_str())
        || artifact_hash(open()?)? != manifest.sha256
    {
        return Err(Error::Version);
    }
    let pinned = |name: &str| {
        lock["mozc"]
            .get(name)
            .and_then(toml::Value::as_integer)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or(Error::Version)
    };
    Ok(WorkerIdentity {
        data_version: pinned("data_version")?,
        engine_version: pinned("engine_version")?,
        tag: manifest.tag,
        commit: manifest.mozc_commit,
        sha256: manifest.sha256,
        protocol: manifest.worker_protocol,
    })
}
fn artifact_hash(mut file: impl io::Read) -> io::Result<String> {
    let mut digest = Sha256::new();
    // Fewer reads of a cold executable on a busy disk. Keep the MiB off the stack.
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let len = file.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        digest.update(&buffer[..len]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}
pub fn default_worker() -> PathBuf {
    if let Some(path) = std::env::var_os("KANADE_MOZC_WORKER") {
        return path.into();
    }
    let name = if cfg!(windows) {
        "kanade-mozc-worker.exe"
    } else {
        "kanade-mozc-worker"
    };
    let packaged = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.join(name)));
    if let Some(path) = packaged.filter(|p| p.is_file()) {
        return path;
    }
    // Cargo supplies the checkout root for runs and tests, including builds
    // whose target directory is outside the checkout.
    if let Some(root) = std::env::var_os("KANADE_WORKSPACE_ROOT") {
        let candidate = PathBuf::from(root).join("artifacts/mozc").join(name);
        if candidate.is_absolute() && candidate.is_file() {
            return candidate;
        }
    }
    if let Ok(executable) = std::env::current_exe() {
        for parent in executable.ancestors().skip(1).take(5) {
            let candidate = parent.join("artifacts/mozc").join(name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("artifacts/mozc").join(name)
}

// CommandRewriter's command flag is not exposed in CandidateWord. The
// locked-worker contract checks this description against an unfiltered reply.
const SETTINGS_COMMAND_DESCRIPTION: &str = "設定を変更します";

#[derive(Default)]
struct Session {
    // 表示候補は ID 照合用の候補から作る。確定はその応答だけに載せる。
    preedit: Preedit,
    selected: usize,
    candidates: Vec<pb::CandidateWord>,
    focused_id: Option<i32>,
    suggestion_sources: Option<SuggestionSettings>,
}
impl Session {
    fn set_candidates(&mut self, words: pb::CandidateList, mut selected: usize) -> usize {
        // Resolve the worker's ID before removing any rows. Only the display
        // index changes; subsequent commands still need the original IDs.
        self.focused_id = Self::focused_conversion_id(&words);
        self.candidates = words.candidates;
        let mut visible = 0;
        self.candidates.retain(|candidate| {
            let command = candidate
                .annotation
                .as_ref()
                .is_some_and(|a| a.description() == SETTINGS_COMMAND_DESCRIPTION);
            if !command {
                visible += 1;
                return true;
            }
            if visible < selected {
                selected -= 1;
            }
            if candidate.id == self.focused_id {
                self.focused_id = None;
            }
            false
        });
        selected.min(visible.saturating_sub(1))
    }

    fn focused_conversion_id(words: &pb::CandidateList) -> Option<i32> {
        // Only this index addresses the flattened list. The candidate
        // window may group rows, and the display default of zero does
        // not establish which ID the worker actually focused.
        if words.category() != pb::Category::Conversion {
            return None;
        }
        words
            .candidates
            .get(words.focused_index? as usize)?
            .id
            .filter(|&id| id >= 0)
    }

    fn focused_segment(&self) -> Option<usize> {
        self.preedit.segments.iter().position(|s| s.focused)
    }

    fn suggesting(&self) -> bool {
        self.suggestion_sources.is_some() && !self.candidates.is_empty()
    }

    fn displayed_snapshot(&self) -> Snapshot {
        let focus = self.focused_segment();
        let suggesting = self.suggesting();
        let candidates = self
            .candidates
            .iter()
            .map(|c| FocusCandidate {
                value: c.value.clone().unwrap_or_default(),
                reading: c.key.clone().unwrap_or_else(|| {
                    if suggesting {
                        ipc::reading(&self.preedit)
                    } else {
                        focus
                            .map(|i| self.preedit.segments[i].reading.clone())
                            .unwrap_or_default()
                    }
                }),
                annotation: c
                    .annotation
                    .as_ref()
                    .and_then(|a| a.description.clone())
                    .unwrap_or_default(),
                transliteration: c.id.is_some_and(|id| id < 0),
                history_deletable: !suggesting && c.id == Some(0),
            })
            .collect();
        Snapshot {
            focused_segment: focus.unwrap_or(0),
            converting: focus.is_some(),
            suggesting,
            preedit: self.preedit.clone(),
            candidates,
            selected: self.selected,
            ..Default::default()
        }
    }

    fn conversion_id(&self, value: &str) -> Option<i32> {
        self.focused_segment()?;
        // The engine keeps the first occurrence of each spelling, even
        // when preferences or the model change the displayed row order.
        self.candidates
            .iter()
            .find(|c| c.value.as_deref() == Some(value))?
            .id
    }

    fn is_selected(&self, displayed: &Snapshot, value: &str) -> bool {
        let Some(id) = self.focused_id else {
            return false;
        };
        displayed.converting
            && !displayed.synthetic_preview
            && displayed.preedit == self.preedit
            && self
                .preedit
                .segments
                .get(displayed.focused_segment)
                .is_some_and(|segment| segment.focused && segment.value == value)
            && self.preedit.segments.iter().filter(|s| s.focused).count() == 1
            && self.conversion_id(value) == Some(id)
    }
}
/// A live worker is ready once its artifact matched the lock, it reported the
/// locked version and it holds the configuration of an unknown input context.
/// The process may take this long to answer all the calls of a start
/// together, whether it is the engine's first worker or a replacement. The
/// limit of an ordinary call does not apply inside a start: a cold process on
/// a loaded machine can take seconds to read its history back, and a start
/// given up for that is followed by a worker that is no warmer.
///
/// Like every time limit here, this one detects a peer that stopped
/// answering. It does not bound what the engine does itself before there is
/// a peer; see `Mozc::launch`.
const START_BUDGET: Duration = Duration::from_secs(30);
pub struct Mozc {
    process: Process,
    sessions: HashMap<SessionId, Session>,
    /// What the worker has acknowledged. A failed write invalidates only
    /// the setting it was changing.
    configured_input: Option<InputSettings>,
    learning: Option<bool>,
    /// How the worker is to type. Every configuration carries it, and a
    /// replacement starts with it. Only `set_input` and `restart_with`
    /// change it, so a change of privacy never brings in other settings.
    input: InputSettings,
    binary: PathBuf,
    profile: PathBuf,
    deadline: Option<Instant>,
    identity: WorkerIdentity,
    request_timeout: Duration,
    suggestions: bool,
    /// What a replacement of this worker may take to answer the calls that
    /// make it ready.
    start_budget: Duration,
    /// What starting this worker took of the engine's own time.
    own: OwnWork,
}
impl Mozc {
    pub fn reload_dictionary(&mut self, generation: u64) -> Result<dictionary::Reload> {
        if generation == 0 {
            return Err(Error::Protocol);
        }
        self.dictionary_control(1, generation)
    }
    pub fn dictionary_reload_status(&mut self) -> Result<dictionary::Reload> {
        self.dictionary_control(2, 0)
    }
    fn dictionary_control(&mut self, operation: u8, generation: u64) -> Result<dictionary::Reload> {
        const PREFIX: &[u8] = b"\0KANADE\x01";
        let mut input = PREFIX.to_vec();
        input.push(operation);
        input.extend_from_slice(&generation.to_le_bytes());
        let limit = self.limit().min(ipc::WORKER_TIMEOUT);
        let (output, waited) = self
            .process
            .exchange(Step::DictionaryControl, input, limit)?;
        if output.len() != PREFIX.len() + 9 || !output.starts_with(PREFIX) {
            return Err(Error::Protocol);
        }
        let state = match output[PREFIX.len()] {
            0 => dictionary::ReloadState::Idle,
            1 => dictionary::ReloadState::Loading,
            2 => dictionary::ReloadState::Ready,
            3 => dictionary::ReloadState::Failed,
            4 => dictionary::ReloadState::Busy,
            _ => return Err(Error::Protocol),
        };
        let generation = u64::from_le_bytes(
            output[PREFIX.len() + 1..]
                .try_into()
                .map_err(|_| Error::Protocol)?,
        );
        self.process
            .answered(Step::DictionaryControl, waited, limit);
        Ok(dictionary::Reload { generation, state })
    }
    /// The engine is idle, with no request waiting for this disk write. Keep
    /// waiting for the one outstanding reply even if new input queues behind it.
    pub fn sync_idle_history(&mut self) -> Result<()> {
        self.sync_with_limit(Duration::from_secs(10))
    }

    fn sync_with_limit(&mut self, limit: Duration) -> Result<()> {
        self.process.call(
            Step::Sync,
            pb::Input {
                r#type: Op::SyncData as i32,
                ..Default::default()
            },
            limit,
        )?;
        Ok(())
    }

    /// Explicit administration; never called while a document edit is pending.
    pub fn clear_learning(&mut self, kind: LearningKind) -> Result<()> {
        let (step, op) = match kind {
            LearningKind::Conversion => (Step::ClearHistory, Op::ClearUserHistory),
            LearningKind::Prediction => (Step::ClearPrediction, Op::ClearUserPrediction),
        };
        self.call(
            step,
            pb::Input {
                r#type: op as i32,
                ..Default::default()
            },
        )?;
        self.sync()
    }
    /// Starts the worker of live input and returns it once it is ready: it
    /// reported the locked version and learns nothing, as an unknown input
    /// context requires. A failure names the step that did not finish. The
    /// worker types as Kanade does by default.
    pub fn start(binary: &Path, profile: &Path) -> std::result::Result<Self, StartError> {
        Self::start_with(binary, profile, InputSettings::default())
    }
    /// Like `start`, with the saved input settings. They are part of the one
    /// configuration that makes the worker ready, so a worker never serves
    /// with the defaults first.
    pub fn start_with(
        binary: &Path,
        profile: &Path,
        input: InputSettings,
    ) -> std::result::Result<Self, StartError> {
        Self::launch(binary, profile, false, START_BUDGET, input)
    }
    /// Start optional sentence exploration in its own disposable profile. A
    /// probe is asked for its version only and sets its own privacy.
    pub fn start_probe(binary: &Path, profile: &Path) -> Result<Self> {
        let input = InputSettings::default();
        Ok(Self::launch(binary, profile, true, START_BUDGET, input)?)
    }
    /// Starts a worker and returns it once it is ready.
    ///
    /// The budget is the time the worker may take to answer, for all the
    /// calls of a start together. It limits how long somebody else is waited
    /// for, so it is counted from the moment the process exists. A call gets
    /// what is left of it, not a limit of its own, and a reply that arrives
    /// is taken even if the clock has just passed the budget: a worker that
    /// answered is not thrown away for that.
    ///
    /// What the engine does itself before that is not counted: reading the
    /// artifact to verify it, and creating the process. Neither can be
    /// interrupted, and neither waits for a peer that may have stopped. To
    /// give a start up after one of them makes nothing shorter. It throws
    /// away work that is done, and the next attempt reads the same file from
    /// the same disk. A start that counted them ended an engine at sign-in,
    /// when reading the artifact took 37 seconds. How long both took is kept
    /// for the record of the start instead.
    ///
    /// The same holds for a live worker and for a probe. A probe is asked
    /// for its version only and sets its own privacy.
    fn launch(
        binary: &Path,
        profile: &Path,
        probe: bool,
        budget: Duration,
        input: InputSettings,
    ) -> std::result::Result<Self, StartError> {
        let open = || {
            #[cfg(feature = "fault-injection")]
            if !probe {
                fault::hold_verification();
            }
            File::open(binary)
        };
        Self::launch_with_open(open, binary, profile, probe, budget, input)
    }
    /// Tests can delay the open or supply a reader that fails partway through.
    fn launch_with_open<R: io::Read>(
        open: impl FnOnce() -> io::Result<R>,
        binary: &Path,
        profile: &Path,
        probe: bool,
        budget: Duration,
        input: InputSettings,
    ) -> std::result::Result<Self, StartError> {
        let mut own = OwnWork::default();
        let began = Instant::now();
        let identity = worker_identity(binary, || {
            let opening = Instant::now();
            let file = open();
            own.verify_open = opening.elapsed();
            file
        });
        own.verify = began.elapsed();
        let identity =
            identity.map_err(|error| StartError::of(Step::VerifyArtifact, error).after(own))?;
        let began = Instant::now();
        let process = Process::spawn(binary, profile, probe);
        own.spawn = began.elapsed();
        let process = process.map_err(|failure| failure.after(own))?;
        // From here on the worker has to answer.
        let ready_by = Instant::now() + budget;
        let mut worker =
            Self::make_ready(process, identity, binary, profile, ready_by, budget, input)
                .map_err(|failure| failure.after(own))?;
        worker.own = own;
        Ok(worker)
    }
    /// The calls that make a process a ready worker. All of them are to be
    /// answered by `ready_by`.
    fn make_ready(
        mut process: Process,
        identity: WorkerIdentity,
        binary: &Path,
        profile: &Path,
        ready_by: Instant,
        budget: Duration,
        input: InputSettings,
    ) -> std::result::Result<Self, StartError> {
        let left = || ready_by.saturating_duration_since(Instant::now());
        let output = process.call(
            Step::Version,
            pb::Input {
                r#type: Op::GetServerVersion as i32,
                ..Default::default()
            },
            left(),
        )?;
        let expected: toml::Value = toml::from_str(include_str!("../../../locks/mozc.lock.toml"))
            .map_err(|_| StartError::of(Step::Version, Error::Version))?;
        if !output
            .server_version
            .and_then(|version| version.mozc_version)
            .zip(expected["mozc"]["tag"].as_str())
            .is_some_and(|(version, tag)| version.starts_with(tag))
        {
            return Err(StartError::of(Step::Version, Error::Version));
        }
        let probe = process.probe;
        let mut worker = Self {
            process,
            sessions: HashMap::new(),
            configured_input: None,
            learning: None,
            input,
            binary: binary.to_owned(),
            profile: profile.to_owned(),
            deadline: None,
            identity,
            request_timeout: ipc::WORKER_TIMEOUT,
            // Sentence searches immediately convert the restored reading.
            suggestions: !probe,
            start_budget: budget,
            own: OwnWork::default(),
        };
        if !probe {
            // The first connection, and every one that follows a replacement,
            // opens in an unknown context. Writing that setting belongs to
            // the start, so no connection pays for it with an ordinary call.
            // Both steps share the startup budget.
            worker.configure(input, false, |_| left())?;
        }
        Ok(worker)
    }
    /// The artifact verified when this worker was started.
    pub fn identity(&self) -> &WorkerIdentity {
        &self.identity
    }
    /// What starting this worker took of the engine's own time, which the
    /// budget of a start does not count.
    pub fn own_work(&self) -> OwnWork {
        self.own
    }
    /// Configure ordinary offline request waits. An active input-event deadline
    /// still takes precedence, so the synchronous key budget is never extended.
    /// Startup and dictionary control retain their separate limits.
    pub fn set_request_timeout(&mut self, timeout: Duration) {
        self.request_timeout = timeout;
    }
    /// Whether later keys ask the worker for suggestions while composing.
    /// Each suggestion reads the whole composition, so typing a long reading
    /// costs far more than its length. Offline evaluation, which only
    /// converts, turns them off: neither the composition nor its conversion
    /// uses them. Interactive input uses `key_with_suggestions` per request.
    pub fn set_suggestions(&mut self, enabled: bool) {
        self.suggestions = enabled;
    }
    fn suggestion_sources(&self) -> Option<SuggestionSettings> {
        let mut sources = self.input.suggestions;
        sources.history &= self.learning == Some(true);
        (self.suggestions && (sources.history || sources.dictionary)).then_some(sources)
    }
    /// Replaces the worker by a new one on the same profile. The previous
    /// process is stopped and reaped first, because a profile admits one
    /// worker. The new one takes its place only once it is ready, as after
    /// `start`. Until then, and after a failure, this worker stays stopped.
    /// The replacement types as this worker was last told to.
    pub fn restart(&mut self) -> std::result::Result<(), StartError> {
        self.restart_with(self.input)
    }
    /// Like `restart`, with the input settings saved by now. A replacement
    /// ends every session, so nothing waits for them any longer.
    pub fn restart_with(&mut self, input: InputSettings) -> std::result::Result<(), StartError> {
        self.process.retire();
        // Its sessions ended with the process. If the replacement fails,
        // none of them may answer from what it last showed: a key that is
        // never sent to the worker would otherwise still get a reply.
        self.sessions.clear();
        self.configured_input = None;
        self.learning = None;
        // A later attempt starts with these as well.
        self.input = input;
        let mut fresh = Self::launch(
            &self.binary,
            &self.profile,
            self.process.probe,
            self.start_budget,
            input,
        )?;
        fresh.request_timeout = self.request_timeout;
        fresh.suggestions = self.suggestions;
        *self = fresh;
        Ok(())
    }
    /// Observes the worker without sending it a conversion command. A
    /// worker found to have ended by itself is recorded with its exit code.
    pub fn running(&mut self) -> std::io::Result<bool> {
        let ended = self.process.child.0.try_wait()?.is_some();
        if ended {
            self.process.note_exit(Duration::ZERO);
        }
        Ok(!self.process.failed && !ended)
    }
    /// Ends the worker's process from here, as a test does to see what
    /// follows. The worker is not told and nothing else is stopped.
    pub fn terminate(&mut self) -> Result<()> {
        // One that has ended already did so by itself.
        self.process.note_exit(Duration::ZERO);
        self.process.child.0.kill()?;
        // Ended from here: not an end of its own, and no exit is recorded
        // for it. Only now, for a process that could not be ended lives on.
        self.process.ended = true;
        self.process.child.0.wait()?;
        Ok(())
    }
    /// Time left for a call. The limit detects a worker that stopped
    /// answering; a slow answer inside it is still an answer. Exceeding it
    /// kills the worker, which ends every session, so it is not a latency goal.
    fn limit(&self) -> Duration {
        self.deadline.map_or(self.request_timeout, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(self.request_timeout)
        })
    }
    fn call(&mut self, step: Step, input: pb::Input) -> Result<pb::Output> {
        let limit = self.limit();
        Ok(self.process.call(step, input, limit)?)
    }
    fn configure(
        &mut self,
        input: InputSettings,
        learning: bool,
        limit: impl Fn(&Self) -> Duration,
    ) -> std::result::Result<(), Fault> {
        if self.configured_input != Some(input) {
            self.configured_input = None;
            self.write_configuration(input, &limit)?;
            self.configured_input = Some(input);
        }
        if self.learning != Some(learning) {
            self.learning = None;
            let request = pb::Input {
                r#type: Op::SetRequest as i32,
                request: Some(pb::Request {
                    is_incognito_mode: Some(!learning),
                    ..Default::default()
                }),
                ..Default::default()
            };
            self.process.call(Step::SetRequest, request, limit(self))?;
            self.learning = Some(learning);
        }
        Ok(())
    }
    /// Only startup and a change of input settings need a disk-backed
    /// configuration. Preserve unsynced history across the upstream reload.
    fn write_configuration(
        &mut self,
        input: InputSettings,
        limit: impl Fn(&Self) -> Duration,
    ) -> std::result::Result<(), Fault> {
        let plain = |op: Op| pb::Input {
            r#type: op as i32,
            ..Default::default()
        };
        let read = plain(Op::GetConfig);
        let output = self.process.call(Step::GetConfig, read, limit(self))?;
        let saved = output.config.ok_or(Fault {
            step: Step::GetConfig,
            outcome: Outcome::InvalidReply,
            error: Error::Protocol,
        })?;
        let mut config = saved.clone();
        config.session_keymap = Some(mozc::config::config::SessionKeymap::Msime as i32);
        // Older workers persisted the last context's privacy here. Restore
        // the normal baseline; SET_REQUEST protects each private context.
        config.history_learning_level =
            Some(mozc::config::config::HistoryLearningLevel::DefaultHistory as i32);
        config.incognito_mode = Some(false);
        // An older client could pause all suggestions by selecting a Mozc
        // command. An absent field already means false and needs no reload.
        if config.presentation_mode() {
            config.presentation_mode = Some(false);
        }
        input.write(&mut config);
        input.suggestions.write(&mut config);
        // SET_CONFIG reloads history even for an identical config. Before a
        // real change, flush any learning that the reload would overwrite.
        if config != saved {
            self.process
                .call(Step::SyncBeforeConfig, plain(Op::SyncData), limit(self))?;
            self.process.call(
                Step::SetConfig,
                pb::Input {
                    config: Some(config),
                    ..plain(Op::SetConfig)
                },
                limit(self),
            )?;
        }
        // The prediction history is read back on a background thread. Until
        // that finishes, predictions leave it out and the file being read
        // replaces anything learned meanwhile. A sync waits for the read.
        let sync = plain(Op::SyncData);
        self.process
            .call(Step::SyncAfterConfig, sync, limit(self))?;
        Ok(())
    }
    fn command(
        &mut self,
        step: Step,
        id: SessionId,
        op: SessionOp,
        candidate: Option<i32>,
    ) -> Result<Snapshot> {
        self.send_command(
            step,
            id,
            pb::SessionCommand {
                r#type: op as i32,
                id: candidate,
                ..Default::default()
            },
            self.suggestion_sources(),
        )
    }
    fn send_command(
        &mut self,
        step: Step,
        id: SessionId,
        command: pb::SessionCommand,
        sources: Option<SuggestionSettings>,
    ) -> Result<Snapshot> {
        let output = self.call(
            step,
            pb::Input {
                r#type: Op::SendCommand as i32,
                id: Some(id.0),
                command: Some(command),
                // Mozc checks request_suggestion only for keys. MOVE_CURSOR
                // must not leave an unseen suggestion active after restore.
                context: sources.is_none().then(|| pb::Context {
                    suppress_suggestion: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )?;
        self.snapshot(id, output, sources)
    }
    fn send_key(
        &mut self,
        step: Step,
        id: SessionId,
        key: &Key,
        preceding: &str,
        sources: Option<SuggestionSettings>,
    ) -> Result<Snapshot> {
        let platform_text = self.input.numpad == NumpadCharacterForm::PlatformDefault
            && key.keypad() == ipc::KeypadFallback::AsText;
        let pass_keypad = ipc::frontend::is_keypad(key)
            && (!ipc::frontend::is_keypad_character(key)
                || if platform_text {
                    key.modifiers & !ipc::MOD_SHIFT != 0
                } else {
                    key.modifiers != 0 || self.input.numpad == NumpadCharacterForm::PlatformDefault
                });
        if left_to_the_system(key) || pass_keypad {
            // System chords and keypad events owned by the application
            // cannot edit or disturb the worker's current composition.
            let session = self.sessions.get_mut(&id).ok_or(Error::Protocol)?;
            if session.suggesting() && session.suggestion_sources != sources {
                session.candidates.clear();
                session.suggestion_sources = None;
            }
            return Ok(session.displayed_snapshot());
        }
        let special = match SpecialKey::try_from(key.special).map_err(|_| Error::Protocol)? {
            SpecialKey::None
                if ipc::frontend::is_keypad(key)
                    && self.input.numpad != NumpadCharacterForm::PlatformDefault =>
            {
                keypad_special(&key.text)
            }
            SpecialKey::None => None,
            SpecialKey::Space => Some(pb::key_event::SpecialKey::Space),
            SpecialKey::Enter => Some(pb::key_event::SpecialKey::Enter),
            SpecialKey::Backspace => Some(pb::key_event::SpecialKey::Backspace),
            SpecialKey::Escape => Some(pb::key_event::SpecialKey::Escape),
            SpecialKey::Left => Some(pb::key_event::SpecialKey::Left),
            SpecialKey::Right => Some(pb::key_event::SpecialKey::Right),
            SpecialKey::Up => Some(pb::key_event::SpecialKey::Up),
            SpecialKey::Down => Some(pb::key_event::SpecialKey::Down),
            SpecialKey::Tab => Some(pb::key_event::SpecialKey::Tab),
            SpecialKey::Delete => Some(pb::key_event::SpecialKey::Del),
            SpecialKey::Home => Some(pb::key_event::SpecialKey::Home),
            SpecialKey::End => Some(pb::key_event::SpecialKey::End),
            SpecialKey::PageUp => Some(pb::key_event::SpecialKey::PageUp),
            SpecialKey::PageDown => Some(pb::key_event::SpecialKey::PageDown),
            SpecialKey::Henkan => Some(pb::key_event::SpecialKey::Henkan),
            SpecialKey::Muhenkan => Some(pb::key_event::SpecialKey::Muhenkan),
        };
        let mut event = pb::KeyEvent {
            special_key: special.map(|s| s as i32),
            activated: Some(true),
            mode: Some(pb::CompositionMode::Hiragana as i32),
            ..Default::default()
        };
        if special.is_none() {
            if key.text.chars().count() == 1 && key.text.is_ascii() {
                event.key_code = key.text.chars().next().map(|c| c as u32);
            } else {
                event.key_string = Some(key.text.clone());
            }
        }
        // Mozc normalizes a keypad digit to an ASCII shortcut before
        // inserting it during conversion. Send just its normalized text and
        // input style in that state, so a keypad digit types while number-row
        // shortcuts and the worker's selection configuration keep working.
        if ipc::frontend::is_keypad(key)
            && let [digit @ b'1'..=b'9'] = key.text.as_bytes()
            && self.input.numpad != NumpadCharacterForm::PlatformDefault
            && self
                .sessions
                .get(&id)
                .and_then(Session::focused_segment)
                .is_some()
        {
            use pb::key_event::InputStyle;
            let (text, style) = match self.input.numpad {
                NumpadCharacterForm::HalfWidth => (char::from(*digit), InputStyle::AsIs),
                NumpadCharacterForm::DirectInput => (char::from(*digit), InputStyle::DirectInput),
                NumpadCharacterForm::InputMode | NumpadCharacterForm::FullWidth => (
                    char::from_u32(u32::from('０') + u32::from(*digit - b'0')).unwrap(),
                    if self.input.numpad == NumpadCharacterForm::InputMode {
                        InputStyle::FollowMode
                    } else {
                        InputStyle::AsIs
                    },
                ),
                NumpadCharacterForm::PlatformDefault => unreachable!(),
            };
            event.special_key = None;
            event.key_string = Some(text.into());
            event.input_style = Some(style as i32);
        }
        let modifiers = worker_modifiers(key);
        for (mask, modifier) in [
            (ipc::MOD_SHIFT, pb::key_event::ModifierKey::Shift),
            (ipc::MOD_CONTROL, pb::key_event::ModifierKey::Ctrl),
            (ipc::MOD_ALT, pb::key_event::ModifierKey::Alt),
        ] {
            if modifiers & mask != 0 {
                event.modifier_keys.push(modifier as i32);
            }
        }
        let out = self.call(
            step,
            pb::Input {
                r#type: Op::SendKey as i32,
                id: Some(id.0),
                key: Some(event),
                context: Some(pb::Context {
                    preceding_text: Some(preceding.to_owned()),
                    ..Default::default()
                }),
                request_suggestion: sources.is_none().then_some(false),
                ..Default::default()
            },
        )?;
        let snapshot = self.snapshot(id, out, sources)?;
        if self.input.numpad == NumpadCharacterForm::DirectInput
            && ipc::frontend::is_keypad(key)
            && snapshot.consumed
            && snapshot.commit.is_none()
            && !snapshot.preedit.segments.is_empty()
        {
            // During ordinary composition Mozc leaves the reading and the
            // direct numeral in preedit. Commit both in the same frontend
            // event, with a single document acknowledgement and undo.
            return self.submit(id);
        }
        Ok(snapshot)
    }
    fn snapshot(
        &mut self,
        id: SessionId,
        output: pb::Output,
        sources: Option<SuggestionSettings>,
    ) -> Result<Snapshot> {
        let session = self.sessions.get_mut(&id).ok_or(Error::Protocol)?;
        let words = output.all_candidate_words.unwrap_or_default();
        let selected = output
            .candidate_window
            .as_ref()
            .and_then(|window| window.focused_index)
            .or(words.focused_index)
            .unwrap_or(0) as usize;
        let suggestion_list = words.category() == pb::Category::Suggestion;
        // The worker emits all_candidate_words for every active conversion or
        // suggestion. IDs from an older reply cannot identify a current row.
        session.selected = session.set_candidates(words, selected);
        session.suggestion_sources =
            sources.filter(|_| suggestion_list && output.preedit.is_some());
        if suggestion_list {
            if let Some(settings) = session.suggestion_sources {
                session
                    .candidates
                    .retain(|c| c.id.is_some() && !c.value().is_empty());
                session.candidates.truncate(settings.size() as usize);
            } else {
                session.candidates.clear();
            }
        }
        session.preedit = output
            .preedit
            .map(|p| {
                let text: String = p.segment.iter().map(|s| s.value.as_str()).collect();
                Preedit {
                    cursor_utf16: ipc::scalar_to_utf16(&text, p.cursor as usize),
                    segments: p
                        .segment
                        .into_iter()
                        .map(|s| Segment {
                            reading: s.key.unwrap_or_else(|| s.value.clone()),
                            focused: s.annotation == 2,
                            value_utf16: ipc::utf16_len(&s.value),
                            value: s.value,
                        })
                        .collect(),
                }
            })
            .unwrap_or_default();
        let undo_mozc_commit = output.result.is_some();
        let commit = output.result.map(|r| Commit {
            reading: r.key.unwrap_or_default(),
            value: r.value,
            words: r
                .tokens
                .into_iter()
                .map(|t| Word {
                    reading: t.key.unwrap_or_default(),
                    value: t.value.unwrap_or_default(),
                })
                .collect(),
            synthetic: false,
            transient: false,
        });
        Ok(Snapshot {
            undo_mozc_commit,
            consumed: output.consumed.unwrap_or(false),
            commit,
            ..session.displayed_snapshot()
        })
    }
    /// Flush before reload: reloading first can discard unsaved Mozc learning.
    pub fn reload(&mut self) -> Result<()> {
        self.sync()?;
        self.call(
            Step::Reload,
            pb::Input {
                r#type: Op::Reload as i32,
                ..Default::default()
            },
        )?;
        Ok(())
    }
    pub fn add_history(&mut self, reading: &str, value: &str) -> Result<()> {
        // Unlike a normal commit, ADD_USER_HISTORY bypasses Mozc's predictor
        // configuration. Apply the same privacy and registration settings here.
        if self.learning != Some(true) || !self.input.suggestions.history {
            return Ok(());
        }
        let output = self.call(
            Step::AddHistory,
            pb::Input {
                r#type: Op::AddUserHistory as i32,
                user_history_data: Some(pb::UserHistoryData {
                    key: Some(reading.to_owned()),
                    value: Some(value.to_owned()),
                }),
                ..Default::default()
            },
        )?;
        if output.error_code() == pb::output::ErrorCode::SessionFailure {
            return Err(Error::HistoryRejected);
        }
        Ok(())
    }
    pub fn shutdown(&mut self) -> Result<()> {
        self.sync()?;
        self.call(
            Step::Shutdown,
            pb::Input {
                r#type: Op::Shutdown as i32,
                ..Default::default()
            },
        )?;
        // The worker leaves because it was asked to. That is not an end of
        // its own to record.
        self.process.ended = true;
        Ok(())
    }
}
impl ConversionEngine for Mozc {
    fn probe_binary(&self) -> Option<&Path> {
        Some(&self.binary)
    }
    fn add_history(&mut self, reading: &str, value: &str) -> Result<()> {
        Mozc::add_history(self, reading, value)
    }
    fn create_session(&mut self) -> Result<SessionId> {
        if self.sessions.len() >= 32 {
            return Err(Error::Protocol);
        }
        let out = self.call(
            Step::CreateSession,
            pb::Input {
                r#type: Op::CreateSession as i32,
                ..Default::default()
            },
        )?;
        let id = SessionId(out.id.filter(|id| *id != 0).ok_or(Error::Protocol)?);
        self.sessions.insert(id, Session::default());
        Ok(id)
    }
    fn delete_session(&mut self, id: SessionId) -> Result<()> {
        if let Err(error) = self.call(
            Step::DeleteSession,
            pb::Input {
                r#type: Op::DeleteSession as i32,
                id: Some(id.0),
                ..Default::default()
            },
        ) {
            // Even a refusal or expiry before send leaves the temporary
            // session behind. Never reuse a probe in that state.
            if self.process.probe && self.healthy() {
                self.process.stop();
            }
            return Err(error);
        }
        self.sessions.remove(&id);
        Ok(())
    }
    fn set_privacy(&mut self, privacy: Privacy) -> Result<()> {
        // The worker has one setting for this: it learns, or it keeps
        // nothing. Unknown and private contexts share the second, so moving
        // between them sends nothing. The input settings stay the ones the
        // worker was last told: a key never brings in a change of them.
        let learning = privacy == Privacy::Normal;
        Ok(self.configure(self.input, learning, Self::limit)?)
    }
    fn set_input(&mut self, input: InputSettings) -> Result<()> {
        // Whether the worker learns is not this caller's to decide. A context
        // that needs it otherwise says so before its key.
        let learning = self.learning == Some(true);
        self.input = input;
        Ok(self.configure(input, learning, Self::limit)?)
    }
    fn input(&self) -> InputSettings {
        self.input
    }
    fn key(&mut self, id: SessionId, key: &Key, preceding: &str) -> Result<Snapshot> {
        self.key_with_suggestions(id, key, preceding, true)
    }
    fn key_with_suggestions(
        &mut self,
        id: SessionId,
        key: &Key,
        preceding: &str,
        request_suggestion: bool,
    ) -> Result<Snapshot> {
        let sources = self.suggestion_sources().filter(|_| request_suggestion);
        self.send_key(Step::SendKey, id, key, preceding, sources)
    }
    fn select(&mut self, id: SessionId, value: &str) -> Result<Snapshot> {
        let candidate = self
            .sessions
            .get(&id)
            .and_then(|s| s.conversion_id(value))
            .ok_or(Error::StaleCandidate)?;
        self.command(
            Step::SelectCandidate,
            id,
            SessionOp::SelectCandidate,
            Some(candidate),
        )
    }
    fn submit_selected(
        &mut self,
        id: SessionId,
        displayed: &Snapshot,
        value: &str,
    ) -> Result<Snapshot> {
        if !self
            .sessions
            .get(&id)
            .is_some_and(|s| s.is_selected(displayed, value))
        {
            self.select(id, value)?;
        }
        self.submit(id)
    }
    fn submit_suggestion(&mut self, id: SessionId, value: &str) -> Result<Snapshot> {
        let sources = self.suggestion_sources();
        let candidate = self
            .sessions
            .get(&id)
            .filter(|s| s.suggesting() && s.suggestion_sources == sources)
            .and_then(|s| {
                s.candidates
                    .iter()
                    .find(|c| c.value.as_deref() == Some(value))
            })
            .and_then(|c| c.id)
            .ok_or(Error::StaleCandidate)?;
        self.command(
            Step::Submit,
            id,
            SessionOp::SubmitCandidate,
            Some(candidate),
        )
    }
    fn submit(&mut self, id: SessionId) -> Result<Snapshot> {
        self.command(Step::Submit, id, SessionOp::Submit, None)
    }
    fn delete_candidate_history(&mut self, id: SessionId, value: &str) -> Result<Snapshot> {
        let candidate = self
            .sessions
            .get(&id)
            .and_then(|s| s.conversion_id(value))
            // The upstream segment-history rewriter ignores candidate_index and
            // reads segment.candidate(0). Reject other IDs rather than erasing a
            // different word's history while processing the requested candidate.
            .filter(|id| *id == 0)
            .ok_or(Error::StaleCandidate)?;
        self.command(
            Step::DeleteCandidateFromHistory,
            id,
            SessionOp::DeleteCandidateFromHistory,
            Some(candidate),
        )
    }
    fn reset(&mut self, id: SessionId) -> Result<()> {
        self.command(Step::ResetContext, id, SessionOp::ResetContext, None)?;
        Ok(())
    }
    fn undo_learning(&mut self, id: SessionId) -> Result<()> {
        // 未確定文字があるときの REVERT はその読みを消すだけ。
        // 入力待ちに戻してから、反映されなかった確定の学習を戻す。
        let session = self.sessions.get(&id).ok_or(Error::Protocol)?;
        if !session.preedit.segments.is_empty() {
            self.command(Step::Revert, id, SessionOp::Revert, None)?;
        }
        self.command(Step::Revert, id, SessionOp::Revert, None)?;
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        self.sync_with_limit(self.limit())
    }
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }
    fn healthy(&self) -> bool {
        !self.process.failed
    }
    fn restore(&mut self, id: SessionId, reading: &str) -> Result<Snapshot> {
        self.restore_at(id, reading, ipc::utf16_len(reading))
    }
    fn restore_at(&mut self, id: SessionId, reading: &str, cursor_utf16: u32) -> Result<Snapshot> {
        // The frontend only acknowledges the restored reading. Suppress prediction
        // for every step without changing the policy for the next key or other sessions.
        self.restore_reading(id, reading, cursor_utf16, None)
    }
}

impl Mozc {
    fn restore_reading(
        &mut self,
        id: SessionId,
        reading: &str,
        cursor_utf16: u32,
        sources: Option<SuggestionSettings>,
    ) -> Result<Snapshot> {
        if reading.is_empty()
            || self
                .sessions
                .get(&id)
                .is_none_or(|session| !session.preedit.segments.is_empty())
        {
            return Err(Error::Protocol);
        }
        let cursor = ipc::utf16_to_scalar(reading, cursor_utf16).ok_or(Error::Unrestorable)?;
        // The worker reports romaji that is still waiting for its vowel as
        // fullwidth Latin at the end of the reading. Kana before it is inserted
        // as already composed text; the waiting letters are typed again, so
        // they keep combining with the next key. Text inserted as a string
        // would stay a literal.
        let pending = reading
            .chars()
            .rev()
            .take_while(|c| ('ａ'..='ｚ').contains(c))
            .count();
        if pending > 8 {
            return Err(Error::Protocol);
        }
        let split = reading
            .char_indices()
            .rev()
            .nth(pending.wrapping_sub(1))
            .map_or(reading.len(), |(index, _)| index);
        let (kana, letters) = if pending == 0 {
            (reading, "")
        } else {
            reading.split_at(split)
        };
        let mut restored = Ok(Snapshot::default());
        if !kana.is_empty() {
            restored = self
                .call(
                    Step::Restore,
                    pb::Input {
                        r#type: Op::SendKey as i32,
                        id: Some(id.0),
                        request_suggestion: sources.is_none().then_some(false),
                        key: Some(pb::KeyEvent {
                            key_string: Some(kana.to_owned()),
                            activated: Some(true),
                            mode: Some(pb::CompositionMode::Hiragana as i32),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
                .and_then(|out| self.snapshot(id, out, sources));
        }
        for letter in letters.chars() {
            if restored.is_err() {
                break;
            }
            let ascii =
                char::from_u32(letter as u32 - 'ａ' as u32 + 'a' as u32).ok_or(Error::Protocol)?;
            restored = self.send_key(
                Step::Restore,
                id,
                &Key {
                    text: ascii.into(),
                    ..Default::default()
                },
                "",
                sources,
            );
        }
        // One absolute move keeps restoration bounded even for a long reading.
        // Leave a waiting romaji suffix untouched when already at the target.
        if let Ok(snapshot) = &restored
            && snapshot.commit.is_none()
            && !snapshot.converting
            && snapshot.preedit.cursor_utf16 != cursor_utf16
            && ipc::reading(&snapshot.preedit) == reading
        {
            restored = self.send_command(
                Step::Restore,
                id,
                pb::SessionCommand {
                    r#type: SessionOp::MoveCursor as i32,
                    cursor_position: Some(cursor),
                    ..Default::default()
                },
                sources,
            );
        }
        match restored {
            Ok(snapshot)
                if snapshot.commit.is_none()
                    && !snapshot.converting
                    && snapshot.preedit.matches_reading(reading, cursor_utf16) =>
            {
                Ok(snapshot)
            }
            // A dead worker is the caller's failure to handle.
            Err(error @ (Error::Timeout | Error::Io(_))) => Err(error),
            // The worker changed the text. Leave the session empty instead of
            // continuing from a composition the user did not type.
            _ => {
                self.reset(id)?;
                Err(Error::Unrestorable)
            }
        }
    }
}

/// A Command chord on a character or on Space. The worker cannot be told of
/// the modifier, and the system or the application owns the chord.
fn left_to_the_system(key: &Key) -> bool {
    key.modifiers & ipc::MOD_META != 0
        && (key.special == SpecialKey::None as i32 || key.special == SpecialKey::Space as i32)
}

fn keypad_special(text: &str) -> Option<pb::key_event::SpecialKey> {
    use pb::key_event::SpecialKey as Pad;
    Some(match text {
        "0" => Pad::Numpad0,
        "1" => Pad::Numpad1,
        "2" => Pad::Numpad2,
        "3" => Pad::Numpad3,
        "4" => Pad::Numpad4,
        "5" => Pad::Numpad5,
        "6" => Pad::Numpad6,
        "7" => Pad::Numpad7,
        "8" => Pad::Numpad8,
        "9" => Pad::Numpad9,
        "*" => Pad::Multiply,
        "+" => Pad::Add,
        "-" => Pad::Subtract,
        "." => Pad::Decimal,
        "/" => Pad::Divide,
        "=" => Pad::Equals,
        "," => Pad::Comma,
        _ => return None,
    })
}

fn worker_modifiers(key: &Key) -> u32 {
    // Symbol text already includes the keyboard layout and Shift result.
    // Preserve the existing shifted alphanumeric and shortcut behavior.
    if key.special == SpecialKey::None as i32
        && key.modifiers == ipc::MOD_SHIFT
        && key.text.len() == 1
        && key.text.as_bytes()[0].is_ascii_punctuation()
    {
        0
    } else {
        key.modifiers
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    fn word(id: i32, value: &str) -> pb::CandidateWord {
        pb::CandidateWord {
            id: Some(id),
            value: Some(value.into()),
            ..Default::default()
        }
    }

    #[test]
    fn settings_commands_leave_ordinary_ids_and_display_order_intact() {
        let mut command = word(1, "設定");
        command.annotation = Some(pb::Annotation {
            description: Some("設定を変更します".into()),
            ..Default::default()
        });
        let mut words = pb::CandidateList {
            focused_index: Some(3),
            candidates: vec![
                word(0, "甲"),
                command.clone(),
                pb::CandidateWord {
                    id: Some(2),
                    ..command
                },
                word(7, "設定"),
                word(-1, "セッテイ"),
            ],
            ..Default::default()
        };
        let mut session = Session::default();
        session.preedit.segments.push(Segment {
            focused: true,
            ..Default::default()
        });
        assert_eq!(session.set_candidates(words.clone(), 3), 1);
        assert_eq!(
            session.candidates,
            [word(0, "甲"), word(7, "設定"), word(-1, "セッテイ")]
        );
        assert_eq!(session.conversion_id("設定"), Some(7));
        assert_eq!(session.focused_id, Some(7));
        // The window can group rows. Only the flattened focus proves an ID.
        assert_eq!(session.set_candidates(words.clone(), 0), 0);
        assert_eq!(session.focused_id, Some(7));
        words.candidates.truncate(3);
        words.focused_index = Some(2);
        assert_eq!(session.set_candidates(words, 2), 0);
        assert_eq!(session.focused_id, None);
        assert_eq!(session.conversion_id("設定"), None);
    }

    #[test]
    fn focus_requires_an_explicit_index_and_an_ordinary_id() {
        let mut words = pb::CandidateList {
            candidates: vec![word(0, "甲"), word(7, "乙"), word(-1, "キノエ")],
            ..Default::default()
        };
        for (index, expected) in [
            (None, None),
            (Some(0), Some(0)),
            (Some(1), Some(7)),
            (Some(2), None),
            (Some(3), None),
        ] {
            words.focused_index = index;
            assert_eq!(Session::focused_conversion_id(&words), expected);
        }
        words.focused_index = Some(0);
        words.candidates[0].id = None;
        assert_eq!(Session::focused_conversion_id(&words), None);
        words.focused_index = Some(1);
        words.category = Some(pb::Category::Suggestion as i32);
        assert_eq!(Session::focused_conversion_id(&words), None);
    }

    #[test]
    fn enter_requires_the_same_segment_and_the_first_id_for_the_spelling() {
        let mut current = Session {
            candidates: vec![word(4, "構成"), word(7, "校正"), word(9, "校正")],
            focused_id: Some(7),
            preedit: Preedit {
                segments: [false, true]
                    .map(|focused| Segment {
                        focused,
                        value: "校正".into(),
                        reading: "こうせい".into(),
                        value_utf16: 2,
                    })
                    .into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let displayed = current.displayed_snapshot();
        assert!(current.is_selected(&displayed, "校正"));
        assert!(!current.is_selected(&displayed, "構成"));
        current.focused_id = Some(9);
        assert!(!current.is_selected(&displayed, "校正"));
        current.focused_id = None;
        assert!(!current.is_selected(&displayed, "校正"));
        current.focused_id = Some(7);
        let mut changed = displayed.clone();
        changed.focused_segment = 0;
        assert!(!current.is_selected(&changed, "校正"));
        changed = displayed.clone();
        changed.synthetic_preview = true;
        assert!(!current.is_selected(&changed, "校正"));
        current.preedit.segments[1].reading = "こうしょう".into();
        assert!(!current.is_selected(&displayed, "校正"));
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;
    #[test]
    fn printable_shift_preserves_shortcuts_and_special_keys() {
        for text in ["~", "!", "?", "^", "@", "_", "|"] {
            let key = Key {
                text: text.into(),
                modifiers: ipc::MOD_SHIFT,
                ..Default::default()
            };
            assert_eq!(worker_modifiers(&key), 0);
            for other in [ipc::MOD_CONTROL, ipc::MOD_ALT, ipc::MOD_META] {
                let key = Key {
                    modifiers: ipc::MOD_SHIFT | other,
                    ..key.clone()
                };
                assert_eq!(worker_modifiers(&key), key.modifiers);
            }
        }
        for text in ["", " ", "〜", "ab", "A", "a", "0"] {
            let key = Key {
                text: text.into(),
                modifiers: ipc::MOD_SHIFT,
                ..Default::default()
            };
            assert_eq!(worker_modifiers(&key), ipc::MOD_SHIFT);
        }
        for special in [
            SpecialKey::Space,
            SpecialKey::Left,
            SpecialKey::Enter,
            SpecialKey::Tab,
        ] {
            let key = Key {
                special: special as i32,
                modifiers: ipc::MOD_SHIFT,
                ..Default::default()
            };
            assert_eq!(worker_modifiers(&key), ipc::MOD_SHIFT);
        }
    }
    #[test]
    fn command_chords_on_characters_and_space_never_reach_the_worker() {
        let chord = |text: &str, special: SpecialKey, modifiers| Key {
            text: text.into(),
            special: special as i32,
            modifiers,
            ..Default::default()
        };
        for modifiers in [ipc::MOD_META, ipc::MOD_META | ipc::MOD_SHIFT] {
            assert!(left_to_the_system(&chord("s", SpecialKey::None, modifiers)));
            assert!(left_to_the_system(&chord("", SpecialKey::Space, modifiers)));
            // Editing keys keep reaching the worker, as before.
            for special in [SpecialKey::Enter, SpecialKey::Backspace, SpecialKey::Left] {
                assert!(!left_to_the_system(&chord("", special, modifiers)));
            }
        }
        for modifiers in [0, ipc::MOD_SHIFT, ipc::MOD_CONTROL, ipc::MOD_ALT] {
            assert!(!left_to_the_system(&chord(
                "s",
                SpecialKey::None,
                modifiers
            )));
            assert!(!left_to_the_system(&chord(
                "",
                SpecialKey::Space,
                modifiers
            )));
        }
    }
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn worker_exit_distinguishes_frame_boundaries_truncation_and_invalid_lengths() {
    use std::io::Write;
    let binary = default_worker();
    verify_artifact(&binary).unwrap();
    let exit = |bytes: &[u8]| {
        let profile = tempfile::tempdir().unwrap();
        let mut worker = Command::new(&binary)
            .arg(profile.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        worker.stdin.take().unwrap().write_all(bytes).unwrap();
        worker.wait().unwrap().code().unwrap()
    };
    let mut request = Vec::new();
    ipc::send(
        &mut request,
        &pb::Input {
            r#type: Op::GetServerVersion as i32,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(exit(&[]), 0);
    assert_eq!(exit(&request), 0);
    assert_eq!(exit(&request[..3]), 7);
    assert_eq!(exit(&request[..request.len() - 1]), 7);
    assert_eq!(exit(&0u32.to_le_bytes()), 8);
    assert_eq!(exit(&(ipc::MAX_FRAME as u32 + 1).to_le_bytes()), 8);
}

/// Starts that end before any worker answers, on every platform: nothing
/// here needs a program that can run.
#[cfg(test)]
mod start_tests {
    use super::*;

    /// Writes, beside a file standing for the worker, the manifest of the
    /// locked release with that file's digest.
    pub(super) fn describe(binary: &Path) {
        let lock: toml::Value =
            toml::from_str(include_str!("../../../locks/mozc.lock.toml")).unwrap();
        fs::write(
            binary.with_file_name("manifest.json"),
            serde_json::json!({
                "worker_protocol": 2,
                "mozc_commit": lock["mozc"]["commit"].as_str().unwrap(),
                "tag": lock["mozc"]["tag"].as_str().unwrap(),
                "sha256": artifact_hash(File::open(binary).unwrap()).unwrap(),
            })
            .to_string(),
        )
        .unwrap();
    }
    #[test]
    fn an_answer_is_slow_once_it_took_half_of_the_time_it_had() {
        let millis = Duration::from_millis;
        // A key has 400 ms for its calls.
        assert!(!slow(millis(1), millis(400)));
        assert!(!slow(millis(199), millis(400)));
        assert!(slow(millis(200), millis(400)));
        assert!(slow(millis(399), millis(400)));
        // What a key has left for its second call.
        assert!(slow(millis(60), millis(120)));
        assert!(!slow(millis(59), millis(120)));
        // Any other call has a second.
        assert!(!slow(millis(499), ipc::WORKER_TIMEOUT));
        assert!(slow(millis(500), ipc::WORKER_TIMEOUT));
        // A call of a start has what is left of the start's budget. It is
        // measured as an ordinary call is: seconds of waiting are slow
        // although the budget allows them.
        assert!(!slow(millis(499), START_BUDGET));
        assert!(slow(millis(500), START_BUDGET));
        assert!(slow(Duration::from_secs(4), START_BUDGET));
    }
    #[test]
    fn slow_answers_are_recorded_so_often_and_no_more() {
        let start = Instant::now();
        let mut answers = SlowAnswers::new();
        let second = Duration::from_secs(1);
        let records = SlowAnswers::RECORDS as u32;
        // Each of the first ones is recorded, however fast they follow.
        for nth in 0..records {
            assert!(answers.admit(start + second * nth), "{nth}");
        }
        // No other is, for as long as all of them are within the span.
        assert!(!answers.admit(start + second * 30));
        assert!(!answers.admit(start + SlowAnswers::WINDOW - second));
        // One more is recorded for each of them that the span has left
        // behind: never more than the bound within any span.
        let later = start + SlowAnswers::WINDOW;
        assert!(answers.admit(later));
        assert!(!answers.admit(later));
        assert!(answers.admit(later + second));
        assert!(!answers.admit(later + second));
        // After a quiet time the whole allowance is there again.
        let quiet = later + SlowAnswers::WINDOW * 5;
        for nth in 0..records {
            assert!(answers.admit(quiet + second * nth), "{nth}");
        }
        assert!(!answers.admit(quiet + second * 20));
    }
    #[test]
    fn artifact_hash_covers_the_partial_chunk_after_a_full_mib() {
        let bytes = vec![0x5a; (1 << 20) + 7];
        assert_eq!(
            artifact_hash(&bytes[..]).unwrap(),
            "5add959c11c85f8873ee0e5f04eec5c99b1d60d78ac26bbee99fc66edc5bc7ea"
        );
    }
    #[test]
    fn verification_reads_in_mib_chunks_and_stops_on_a_read_error() {
        const READ_DELAY: Duration = Duration::from_millis(10);
        struct BrokenWorker(bool);
        impl io::Read for BrokenWorker {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                assert_eq!(buffer.len(), 1 << 20);
                if self.0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                self.0 = true;
                std::thread::sleep(READ_DELAY);
                buffer[..3].copy_from_slice(b"abc");
                Ok(3)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        let binary = temp.path().join("worker");
        // Even a prefix matching the manifest must not be accepted on error.
        fs::write(&binary, b"abc").unwrap();
        describe(&binary);
        let failure = Mozc::launch_with_open(
            || Ok(BrokenWorker(false)),
            &binary,
            &profile,
            false,
            Duration::ZERO,
            InputSettings::default(),
        )
        .err()
        .expect("a worker started");
        assert_eq!(
            (failure.stage, failure.outcome),
            (Step::VerifyArtifact, Outcome::Io)
        );
        assert!(matches!(failure.error, Error::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof));
        assert!(failure.own.verify >= failure.own.verify_open + READ_DELAY);
        assert_eq!(failure.own.spawn, Duration::ZERO);
        assert!(!profile.exists());
    }
    #[test]
    fn a_worker_that_cannot_be_verified_or_created_is_named_by_that_step() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        // The step and how it ended, for the event log, and the error that
        // a caller of an ordinary call gets.
        let stopped_at = |binary: &Path| {
            let Err(failure) = Mozc::start(binary, &profile) else {
                panic!("a worker started");
            };
            // What is printed names the step, and nothing of this machine.
            assert_eq!(
                failure.to_string(),
                format!(
                    "worker did not become ready ({}: {})",
                    failure.stage.code(),
                    failure.outcome.code()
                )
            );
            (failure.stage, failure.outcome, Error::from(failure))
        };
        // No manifest beside the file, nor where a bundle keeps it.
        let missing = temp.path().join("bundle/bin/kanade-mozc-worker");
        assert!(matches!(
            stopped_at(&missing),
            (Step::VerifyArtifact, Outcome::Io, Error::Io(_))
        ));
        // The file is not the one its manifest describes.
        let binary = temp.path().join("kanade-mozc-worker");
        fs::write(&binary, "not a program").unwrap();
        describe(&binary);
        fs::write(&binary, "changed since").unwrap();
        assert!(matches!(
            stopped_at(&binary),
            (Step::VerifyArtifact, Outcome::Mismatch, Error::Version)
        ));
        assert!(!profile.exists());
        // It is that file, and the system cannot run it.
        describe(&binary);
        assert!(matches!(
            stopped_at(&binary),
            (Step::Spawn, Outcome::Io, Error::Io(_))
        ));
        // Another process has the profile.
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(profile.join("kanade-worker.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        assert!(matches!(
            stopped_at(&binary),
            (Step::Spawn, Outcome::ProfileLocked, Error::Io(_))
        ));
        // Only the lock itself says so. Creating a thread can fail with the
        // same kind of error when the system is out of them, and that is a
        // failure of the system, with its own error kept.
        let exhausted = io::Error::from(io::ErrorKind::WouldBlock);
        let failure = StartError::of(Step::Spawn, Error::Io(exhausted));
        assert_eq!(failure.outcome, Outcome::Io);
        assert!(
            matches!(failure.error, Error::Io(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }
    #[test]
    fn a_start_goes_on_after_an_artifact_that_took_long_to_read() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        // The file its manifest describes, which the system cannot run.
        let binary = temp.path().join("kanade-mozc-worker");
        fs::write(&binary, "not a program").unwrap();
        describe(&binary);
        let reading = Duration::from_millis(60);
        let slowly = |binary: &Path| {
            let binary = binary.to_owned();
            move || {
                std::thread::sleep(reading);
                File::open(&binary)
            }
        };
        let start = |binary: &Path| {
            // No time at all for a worker to answer: reading the artifact
            // alone takes longer.
            let plain = InputSettings::default();
            let budget = Duration::ZERO;
            Mozc::launch_with_open(slowly(binary), binary, &profile, false, budget, plain)
                .err()
                .expect("a worker started")
        };
        // The time its own reading took did not end the start. It went on to
        // create the process, and that is what failed.
        let failure = start(&binary);
        assert_eq!(
            (failure.stage, failure.outcome),
            (Step::Spawn, Outcome::Io),
            "{failure}"
        );
        assert!(failure.own.verify >= failure.own.verify_open);
        assert!(failure.own.verify_open >= reading);
        // A reading that fails says how long it was tried, and nothing was
        // created after it.
        // The manifest exists, so opening the missing executable is attempted.
        let missing = binary.with_file_name("missing-worker");
        let failure = start(&missing);
        assert_eq!(
            (failure.stage, failure.outcome),
            (Step::VerifyArtifact, Outcome::Io),
            "{failure}"
        );
        assert!(failure.own.verify >= failure.own.verify_open);
        assert!(failure.own.verify_open >= reading);
        assert!(matches!(failure.error, Error::Io(e) if e.kind() == io::ErrorKind::NotFound));
        assert_eq!(failure.own.spawn, Duration::ZERO);
    }
}

/// A stand-in worker replays prepared replies with scripted pauses, so a slow
/// reply and a silent worker are reproduced without the real conversion engine.
#[cfg(all(test, unix))]
mod deadline_tests {
    use super::*;
    use std::{io::Write, os::unix::fs::PermissionsExt, time::Instant};

    fn frame(output: &pb::Output) -> Vec<u8> {
        let mut bytes = Vec::new();
        ipc::write_frame(&mut bytes, &output.encode_to_vec()).unwrap();
        bytes
    }
    /// A shell script in the place of the worker. It answers only what it was
    /// asked: every reply follows a request it has read, so a pause before a
    /// reply is time that the caller of that request waits. It notes each of
    /// its starts in the file `starts` and the type of each request in the
    /// file `requests`, answers the version request with reply 0 and then
    /// runs `steps`.
    ///
    /// In `steps`, `request` waits for one request and `reply N` emits the
    /// Nth prepared reply. `answer N` is both, and `late S N` waits `S`
    /// seconds between the two. Replies `C` and `D` are always there: a
    /// configuration, and a success that carries nothing. `ready` answers the
    /// configuration and privacy calls of a live worker's startup.
    ///
    /// `$here` is the directory of the script. A test changes what the next
    /// start does by a file it puts there; the script does not count its
    /// starts for that, because a start that was stopped early may not have
    /// counted itself.
    fn scripted(directory: &Path, replies: &[pb::Output], steps: &str) -> PathBuf {
        for (index, reply) in replies.iter().enumerate() {
            fs::write(directory.join(format!("reply{index}")), frame(reply)).unwrap();
        }
        fs::write(directory.join("replyC"), frame(&configured())).unwrap();
        fs::write(directory.join("replyD"), frame(&done())).unwrap();
        let binary = directory.join("kanade-mozc-worker");
        let script = format!(
            "#!/bin/sh\n\
             here=\"$(dirname \"$0\")\"\n\
             echo started >> \"$here/starts\"\n\
             request() {{\n\
               n=$(dd bs=1 count=4 2>/dev/null | od -An -tu1 | awk 'NF == 4 {{ print $1 + 256 * ($2 + 256 * ($3 + 256 * $4)) }}')\n\
               [ -n \"$n\" ] || exit 0\n\
               dd bs=1 count=\"$n\" 2>/dev/null | od -An -tu1 | awk 'NR == 1 {{ print $2 }}' >> \"$here/requests\"\n\
             }}\n\
             reply() {{ cat \"$here/reply$1\"; }}\n\
             answer() {{ request; reply \"$1\"; }}\n\
             late() {{ request; sleep \"$1\" > /dev/null; reply \"$2\"; }}\n\
             configure() {{ answer C; answer D; answer D; answer D; }}\n\
             ready() {{ configure; answer D; }}\n\
             answer 0\n\
             {steps}\n\
             exec sleep 30\n"
        );
        // A child writes the script. Had this process opened it for writing,
        // a process that the thread of another test is creating could hold a
        // copy of that open file when the script is started, and the system
        // does not run a file that anything has open for writing.
        let mut writer = Command::new("sh")
            .args(["-c", "cat > \"$0\""])
            .arg(&binary)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = writer.stdin.take().unwrap();
        input.write_all(script.as_bytes()).unwrap();
        drop(input);
        assert!(writer.wait().unwrap().success());
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        start_tests::describe(&binary);
        binary
    }
    /// A live worker that is ready before `steps` run.
    fn worker(directory: &Path, replies: &[pb::Output], steps: &str) -> PathBuf {
        scripted(directory, replies, &format!("ready\n{steps}"))
    }
    /// The types of the requests that a scripted worker has read so far.
    fn requests(directory: &Path) -> Vec<i32> {
        fs::read_to_string(directory.join("requests"))
            .unwrap_or_default()
            .split_whitespace()
            .map(|kind| kind.parse().unwrap())
            .collect()
    }
    /// The four calls that write the input settings, in their order.
    const CONFIGURATION: [Op; 4] = [Op::GetConfig, Op::SyncData, Op::SetConfig, Op::SyncData];
    /// The calls that make a live worker ready.
    const READY: [Op; 6] = [
        Op::GetServerVersion,
        Op::GetConfig,
        Op::SyncData,
        Op::SetConfig,
        Op::SyncData,
        Op::SetRequest,
    ];
    fn kinds(calls: &[Op]) -> Vec<i32> {
        calls.iter().map(|&op| op as i32).collect()
    }
    /// The limit for calls whose time a test is not about. On a loaded
    /// machine the program that replies can take seconds to start.
    const PATIENT: Duration = Duration::from_secs(30);
    /// The input settings of a worker started without any.
    fn plain() -> InputSettings {
        InputSettings::default()
    }
    fn version() -> pb::Output {
        let lock: toml::Value =
            toml::from_str(include_str!("../../../locks/mozc.lock.toml")).unwrap();
        pb::Output {
            server_version: Some(pb::output::VersionInfo {
                mozc_version: Some(format!("{}.0", lock["mozc"]["tag"].as_str().unwrap())),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    fn session(id: u64) -> pb::Output {
        pb::Output {
            id: Some(id),
            ..Default::default()
        }
    }
    fn configured() -> pb::Output {
        pb::Output {
            config: Some(Default::default()),
            ..Default::default()
        }
    }
    /// A successful reply that carries nothing else. It still names its error
    /// code: an empty frame is no reply at all.
    fn done() -> pb::Output {
        pb::Output {
            error_code: Some(0),
            ..Default::default()
        }
    }
    /// The worker answered, and refused what it was asked.
    fn refused() -> pb::Output {
        pb::Output {
            error_code: Some(1),
            ..Default::default()
        }
    }

    #[test]
    fn a_system_chord_keeps_the_page_without_repeating_a_commit() {
        let temp = tempfile::tempdir().unwrap();
        let binary = worker(temp.path(), &[version(), session(1)], "answer 1");
        let mut mozc = Mozc::launch(
            &binary,
            &temp.path().join("profile"),
            false,
            PATIENT,
            plain(),
        )
        .unwrap();
        let id = mozc.create_session().unwrap();
        let chord = Key {
            text: "s".into(),
            modifiers: ipc::MOD_META,
            ..Default::default()
        };
        let mut output = done();
        output.consumed = Some(true);
        output.result = Some(pb::Result {
            value: "前".into(),
            ..Default::default()
        });
        output.preedit = Some(pb::Preedit {
            cursor: 2,
            segment: vec![pb::preedit::Segment {
                annotation: 2,
                key: Some("こうせい".into()),
                value: "校正".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut words = pb::CandidateList {
            focused_index: Some(1),
            category: Some(pb::Category::Conversion as i32),
            ..Default::default()
        };
        for (id, value) in [(0, "構成"), (7, "校正"), (-1, "コウセイ")] {
            words.candidates.push(pb::CandidateWord {
                id: Some(id),
                value: Some(value.into()),
                ..Default::default()
            });
        }
        words.candidates[1].annotation = Some(pb::Annotation {
            description: Some("注釈".into()),
            ..Default::default()
        });
        output.all_candidate_words = Some(words);
        let mut page = mozc.snapshot(id, output.clone(), None).unwrap();
        assert!(page.consumed && page.undo_mozc_commit && page.commit.take().is_some());
        assert_eq!(page.selected, 1);
        assert_eq!(page.candidates[1].reading, "こうせい");
        assert_eq!(page.candidates[1].annotation, "注釈");
        assert!(page.candidates[0].history_deletable && page.candidates[2].transliteration);
        page.consumed = false;
        page.undo_mozc_commit = false;
        assert_eq!(mozc.key(id, &chord, "").unwrap(), page);

        output.all_candidate_words.as_mut().unwrap().category =
            Some(pb::Category::Suggestion as i32);
        output.preedit.as_mut().unwrap().segment[0].annotation = 0;
        let suggestions = mozc
            .snapshot(id, output, Some(plain().suggestions))
            .unwrap();
        assert!(suggestions.suggesting && !suggestions.candidates[0].history_deletable);
        let hidden = mozc.key_with_suggestions(id, &chord, "", false).unwrap();
        assert!(!hidden.suggesting && hidden.candidates.is_empty() && hidden.commit.is_none());
        assert_eq!(mozc.key(id, &chord, "").unwrap(), hidden);
    }

    #[test]
    fn a_caller_is_not_held_until_a_worker_whose_pipe_closed_has_ended() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        // It reads the next request, closes its pipe and takes its time over
        // ending, longer than a worker is given for that.
        let binary = worker(
            temp.path(),
            &[version()],
            "request\nexec 1>&-\nsleep 5\nexit 7",
        );
        let mut mozc = Mozc::launch(&binary, &profile, false, PATIENT, plain()).unwrap();
        assert!(mozc.create_session().is_err());
        // The call ended with the pipe. It did not wait for the process,
        // which still runs, and did nothing to it.
        let process = &mut mozc.process;
        assert!(process.failed && process.leaving && !process.ended);
        assert_eq!(process.child.0.try_wait().unwrap(), None);
        // Where the worker is replaced it is given its time, and stopped
        // when that is over. It has no exit code of its own then.
        let began = Instant::now();
        mozc.process.retire();
        assert!(began.elapsed() >= LEAVING);
        assert!(began.elapsed() < Duration::from_secs(4));
        assert!(mozc.process.ended);
        assert_eq!(mozc.process.exit, None);
        // It is asked nothing more.
        assert!(mozc.create_session().is_err());

        // One that ends at once is found to have ended by itself, with its
        // code, at the call or when it is retired.
        let binary = worker(temp.path(), &[version()], "request\nexit 7");
        let mut mozc = Mozc::launch(&binary, &profile, false, PATIENT, plain()).unwrap();
        assert!(mozc.create_session().is_err());
        mozc.process.retire();
        assert!(mozc.process.ended);
        assert_eq!(mozc.process.exit, Some(7));
    }
    #[test]
    fn a_slow_reply_is_delivered_and_the_worker_survives() {
        let temp = tempfile::tempdir().unwrap();
        let binary = worker(
            temp.path(),
            &[version(), session(7), session(8)],
            "late 0.12 1\nanswer 2",
        );
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        // 120 ms is slow, not dead: page-ins, disk syncs and CPU contention
        // reach it. Treating it as a failure ends every open composition.
        assert_eq!(mozc.create_session().unwrap(), SessionId(7));
        assert_eq!(mozc.create_session().unwrap(), SessionId(8));
    }
    #[test]
    fn an_unresponsive_probe_does_not_end_the_live_session() {
        let temp = tempfile::tempdir().unwrap();
        // A probe is asked for its version only; it sets its own privacy.
        let binary = scripted(
            temp.path(),
            &[version(), session(7), session(8)],
            "case \"$1\" in */live) ready; answer 1; answer 2;; esac",
        );
        let mut live = Mozc::start(&binary, &temp.path().join("live")).unwrap();
        let first = live.create_session().unwrap();
        let mut probe = Mozc::start_probe(&binary, &temp.path().join("search")).unwrap();
        probe.set_deadline(Some(Instant::now() + Duration::from_millis(60)));
        assert!(matches!(probe.create_session(), Err(Error::Timeout)));
        assert!(!probe.healthy());
        assert!(live.healthy());
        assert!(live.sessions.contains_key(&first));
        assert_ne!(live.create_session().unwrap(), first);
    }

    #[test]
    fn a_probe_that_fails_to_delete_its_session_cannot_be_reused() {
        for (steps, silent) in [("answer 1; request", true), ("answer 1; answer 2", false)] {
            let temp = tempfile::tempdir().unwrap();
            let binary = scripted(temp.path(), &[version(), session(7), refused()], steps);
            let mut probe = Mozc::start_probe(&binary, &temp.path().join("search")).unwrap();
            let id = probe.create_session().unwrap();
            if silent {
                probe.set_deadline(Some(Instant::now() + Duration::from_millis(100)));
                assert!(matches!(probe.delete_session(id), Err(Error::Timeout)));
            } else {
                assert!(matches!(probe.delete_session(id), Err(Error::Protocol)));
            }
            assert!(!probe.healthy());
            assert!(!probe.running().unwrap());
        }
    }

    #[test]
    fn a_silent_worker_is_stopped_at_the_request_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let binary = worker(temp.path(), &[version()], "");
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        let started = Instant::now();
        mozc.set_deadline(Some(started + Duration::from_millis(60)));
        assert!(matches!(mozc.create_session(), Err(Error::Timeout)));
        assert!(started.elapsed() < ipc::WORKER_TIMEOUT / 2);
        assert!(!mozc.healthy());
        // The stopped worker is not asked again; the caller must restart it.
        mozc.set_deadline(None);
        let retried = Instant::now();
        assert!(mozc.create_session().is_err());
        assert!(retried.elapsed() < Duration::from_millis(100));
        assert!(!mozc.healthy());
    }
    #[test]
    fn an_expired_deadline_never_reaches_the_worker() {
        let temp = tempfile::tempdir().unwrap();
        let binary = worker(temp.path(), &[version(), session(7)], "answer 1");
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_deadline(Some(Instant::now()));
        assert!(matches!(mozc.create_session(), Err(Error::Timeout)));
        mozc.set_deadline(None);
        assert!(mozc.healthy());
        mozc.set_request_timeout(PATIENT);
        assert_eq!(mozc.create_session().unwrap(), SessionId(7));
        // The worker read one request for a session, not two.
        let asked = [&READY[..], &[Op::CreateSession]].concat();
        assert_eq!(requests(temp.path()), kinds(&asked));
    }
    #[test]
    fn restart_succeeds_when_the_fresh_worker_answers_slowly() {
        let temp = tempfile::tempdir().unwrap();
        // The first process goes silent once it is ready. Its replacement is
        // slow to answer each call that makes it ready, as a cold process is.
        let binary = scripted(
            temp.path(),
            &[version(), session(9)],
            "if [ -e \"$here/replaced\" ]; then\n\
               late 0.03 C; late 0.03 D; late 0.03 D; late 0.03 D; answer D; answer 1\n\
             else\n\
               ready\n\
             fi",
        );
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_deadline(Some(Instant::now() + Duration::from_millis(60)));
        assert!(matches!(mozc.create_session(), Err(Error::Timeout)));
        mozc.set_deadline(None);
        fs::write(temp.path().join("replaced"), "").unwrap();
        mozc.restart().unwrap();
        mozc.set_request_timeout(PATIENT);
        assert_eq!(mozc.create_session().unwrap(), SessionId(9));
    }
    /// The sync that ends a configuration waits for Mozc to read its history
    /// back. Here the worker reads that request and answers it 1.2 seconds
    /// later, as a cold process on a loaded machine can. The caller is
    /// waiting by then, and one second is all an ordinary call may take.
    const SLOW_CONFIGURATION: &str = "answer C; answer D; answer D; late 1.2 D; answer D";
    #[test]
    fn a_worker_may_take_longer_than_one_call_to_become_ready() {
        let temp = tempfile::tempdir().unwrap();
        let binary = scripted(
            temp.path(),
            &[version(), session(7)],
            &format!("{SLOW_CONFIGURATION}; answer 1"),
        );
        let started = Instant::now();
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        // The first connection asks for an unknown context and finds it set.
        mozc.set_privacy(Privacy::Unknown).unwrap();
        assert!(started.elapsed() > ipc::WORKER_TIMEOUT);
        assert_eq!(requests(temp.path()), kinds(&READY));
        // A call after that has the ordinary limit again.
        assert_eq!(mozc.limit(), ipc::WORKER_TIMEOUT);
        mozc.set_request_timeout(PATIENT);
        assert_eq!(mozc.create_session().unwrap(), SessionId(7));
    }
    #[test]
    fn a_replacement_may_take_longer_than_one_call_to_become_ready() {
        let temp = tempfile::tempdir().unwrap();
        let binary = scripted(
            temp.path(),
            &[version(), session(9)],
            &format!(
                "if [ -e \"$here/replaced\" ]; then {SLOW_CONFIGURATION}; answer 1; else ready; fi"
            ),
        );
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        fs::write(temp.path().join("replaced"), "").unwrap();
        let started = Instant::now();
        mozc.restart().unwrap();
        assert!(started.elapsed() > ipc::WORKER_TIMEOUT);
        assert_eq!(mozc.limit(), ipc::WORKER_TIMEOUT);
        mozc.set_privacy(Privacy::Unknown).unwrap();
        mozc.set_request_timeout(PATIENT);
        assert_eq!(mozc.create_session().unwrap(), SessionId(9));
    }
    #[test]
    fn a_worker_is_ready_once_it_holds_the_configuration_of_an_unknown_context() {
        let temp = tempfile::tempdir().unwrap();
        let binary = worker(temp.path(), &[version(), session(7)], "answer 1");
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_request_timeout(PATIENT);
        assert_eq!(requests(temp.path()), kinds(&READY));
        // What the first connection asks for is already there: nothing is sent.
        mozc.set_privacy(Privacy::Unknown).unwrap();
        assert_eq!(mozc.create_session().unwrap(), SessionId(7));
        let asked = [&READY[..], &[Op::CreateSession]].concat();
        assert_eq!(requests(temp.path()), kinds(&asked));
    }
    #[test]
    fn startup_with_matching_settings_syncs_without_reloading_history() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = mozc::config::Config {
            session_keymap: Some(mozc::config::config::SessionKeymap::Msime as i32),
            history_learning_level: Some(
                mozc::config::config::HistoryLearningLevel::DefaultHistory as i32,
            ),
            incognito_mode: Some(false),
            ..Default::default()
        };
        plain().write(&mut config);
        plain().suggestions.write(&mut config);
        let saved = pb::Output {
            config: Some(config),
            ..Default::default()
        };
        let binary = scripted(
            temp.path(),
            &[version(), saved],
            "answer 1; while :; do answer D; done",
        );
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_privacy(Privacy::Private).unwrap();
        assert_eq!(
            requests(temp.path()),
            kinds(&[
                Op::GetServerVersion,
                Op::GetConfig,
                Op::SyncData,
                Op::SetRequest,
            ])
        );
    }

    #[test]
    fn a_slow_history_reload_does_not_block_a_privacy_change() {
        let temp = tempfile::tempdir().unwrap();
        // The same worker answers an in-memory request immediately. If input
        // rewrites the configuration, its final sync exceeds the key budget.
        let steps = format!(
            r#"request
               case "$(tail -1 "$here/requests")" in
                 {}) reply C; answer D; answer D; late 1.2 D ;;
                 {}) reply D ;;
                 *) exit 1 ;;
               esac
               answer 1"#,
            Op::GetConfig as i32,
            Op::SetRequest as i32,
        );
        let binary = worker(temp.path(), &[version(), session(7)], &steps);
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_deadline(Some(Instant::now() + ipc::WORKER_KEY_TIMEOUT));
        mozc.set_privacy(Privacy::Normal).unwrap();
        mozc.set_deadline(None);
        assert_eq!(mozc.create_session().unwrap(), SessionId(7));
        assert_eq!(
            requests(temp.path()),
            kinds(&[&READY[..], &[Op::SetRequest, Op::CreateSession]].concat())
        );
    }
    #[test]
    fn private_and_unknown_share_one_acknowledged_request() {
        let temp = tempfile::tempdir().unwrap();
        let binary = worker(temp.path(), &[version()], "answer D; answer D");
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_request_timeout(PATIENT);
        for privacy in [
            Privacy::Private,
            Privacy::Normal,
            Privacy::Normal,
            Privacy::Unknown,
            Privacy::Private,
        ] {
            mozc.set_privacy(privacy).unwrap();
        }
        assert_eq!(
            requests(temp.path()),
            kinds(&[&READY[..], &[Op::SetRequest; 2]].concat())
        );
    }
    #[test]
    fn a_rejected_privacy_change_must_be_acknowledged_before_input() {
        let temp = tempfile::tempdir().unwrap();
        let binary = worker(
            temp.path(),
            &[version(), refused()],
            "answer D; answer 1; answer D",
        );
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_request_timeout(PATIENT);
        mozc.set_privacy(Privacy::Normal).unwrap();
        assert!(matches!(
            mozc.set_privacy(Privacy::Private),
            Err(Error::Protocol)
        ));
        assert_eq!(mozc.learning, None);
        mozc.add_history("かな", "仮名").unwrap();
        mozc.set_privacy(Privacy::Unknown).unwrap();
        assert_eq!(mozc.learning, Some(false));
        assert_eq!(
            requests(temp.path()),
            kinds(&[&READY[..], &[Op::SetRequest; 3]].concat())
        );
    }
    #[test]
    fn an_input_change_is_one_configuration_and_a_repeat_sends_nothing() {
        let temp = tempfile::tempdir().unwrap();
        // Every later configuration is answered like the first.
        let binary = worker(temp.path(), &[version()], "configure; answer D; configure");
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_request_timeout(PATIENT);
        assert_eq!(mozc.input(), plain());
        // A worker started without settings holds the defaults: asking for
        // them sends nothing.
        mozc.set_input(plain()).unwrap();
        assert_eq!(requests(temp.path()), kinds(&READY));
        let comma = InputSettings {
            punctuation: PunctuationMethod::CommaPeriod,
            ..plain()
        };
        // Only an input setting change reloads history.
        mozc.set_input(comma).unwrap();
        let changed = [&READY[..], &CONFIGURATION].concat();
        assert_eq!(requests(temp.path()), kinds(&changed));
        assert_eq!(mozc.input(), comma);
        // The same settings again, and contexts that keep learning off.
        mozc.set_input(comma).unwrap();
        mozc.set_privacy(Privacy::Private).unwrap();
        mozc.set_privacy(Privacy::Unknown).unwrap();
        assert_eq!(requests(temp.path()), kinds(&changed));
        // The privacy request and the following settings write are independent.
        mozc.set_privacy(Privacy::Normal).unwrap();
        mozc.set_input(plain()).unwrap();
        mozc.set_privacy(Privacy::Normal).unwrap();
        assert_eq!(
            requests(temp.path()),
            kinds(&[&changed[..], &[Op::SetRequest], &CONFIGURATION].concat())
        );
    }
    #[test]
    fn an_input_change_that_failed_midway_is_not_taken_for_done() {
        let temp = tempfile::tempdir().unwrap();
        // The second configuration is taken by the worker, which then refuses
        // the sync that follows it.
        let binary = worker(
            temp.path(),
            &[version(), refused()],
            "answer C; answer D; answer D; answer 1\nconfigure",
        );
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_request_timeout(PATIENT);
        let comma = InputSettings {
            punctuation: PunctuationMethod::CommaPeriod,
            ..plain()
        };
        assert!(matches!(mozc.set_input(comma), Err(Error::Protocol)));
        // The worker still answers, but how it types is no longer known. The
        // context that comes next finds nothing held and writes it all again.
        assert!(mozc.healthy());
        mozc.set_privacy(Privacy::Unknown).unwrap();
        let written = [&READY[..], &CONFIGURATION.repeat(2)].concat();
        assert_eq!(requests(temp.path()), kinds(&written));
        assert_eq!(mozc.input(), comma);
    }
    #[test]
    fn the_steps_of_a_start_share_one_budget() {
        let temp = tempfile::tempdir().unwrap();
        // Three of the calls are each answered 0.2 seconds after the worker
        // read them: well inside the limit of a call, and inside the budget
        // if that were counted anew for every call. Together they take
        // longer than the budget.
        let binary = scripted(
            temp.path(),
            &[version()],
            "answer C; late 0.2 D; late 0.2 D; late 0.2 D",
        );
        let budget = Duration::from_millis(500);
        let started = Instant::now();
        let profile = temp.path().join("profile");
        let Err(failure) = Mozc::launch(&binary, &profile, false, budget, plain()) else {
            panic!("the start outlasted its budget");
        };
        assert!(started.elapsed() >= budget);
        assert!(matches!(failure.error, Error::Timeout), "{failure}");
    }
    #[test]
    fn a_start_is_timed_only_once_its_process_exists() {
        // Given no time at all, a start still reads its artifact and creates
        // its process on its profile: neither waits for anybody. What has
        // run out is the time for the first answer, which is counted from
        // then. A live worker and a probe are timed alike.
        for probe in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let binary = scripted(temp.path(), &[version()], "");
            let profile = temp.path().join("profile");
            let started = Mozc::launch(&binary, &profile, probe, Duration::ZERO, plain());
            let Err(failure) = started else {
                panic!("a worker answered in no time");
            };
            assert_eq!(
                (failure.stage, failure.outcome),
                (Step::Version, Outcome::Expired),
                "probe: {probe}"
            );
            assert!(profile.exists());
        }
    }
    #[test]
    fn reading_the_artifact_slowly_does_not_use_up_the_time_to_answer() {
        let temp = tempfile::tempdir().unwrap();
        // The worker answers its version and nothing after it.
        let binary = scripted(temp.path(), &[version()], "");
        let profile = temp.path().join("profile");
        // The artifact takes longer to read than the whole budget, as it
        // did at a sign-in where the disk was busy.
        let budget = Duration::from_millis(300);
        let reading = budget + Duration::from_millis(100);
        let slow = || {
            std::thread::sleep(reading);
            File::open(&binary)
        };
        let began = Instant::now();
        let started = Mozc::launch_with_open(slow, &binary, &profile, false, budget, plain());
        let Err(failure) = started else {
            panic!("a worker that stopped answering became ready");
        };
        // The start went on to create the process and waited the whole
        // budget for it. It stopped at a call that was not answered, and
        // not because of what the engine itself had taken until then.
        assert!(profile.exists());
        assert_eq!(failure.outcome, Outcome::TimedOut, "{failure}");
        assert!(
            !matches!(failure.stage, Step::VerifyArtifact | Step::Spawn),
            "{failure}"
        );
        assert!(began.elapsed() >= reading + budget);
        // The record of the start says where the time went.
        assert!(failure.own.verify >= reading);
        assert!(failure.own.verify + failure.own.spawn < began.elapsed());
    }
    #[test]
    fn a_worker_that_was_read_slowly_becomes_ready_and_says_how_long_that_took() {
        let temp = tempfile::tempdir().unwrap();
        let binary = worker(temp.path(), &[version(), session(7)], "answer 1");
        let profile = temp.path().join("profile");
        let reading = Duration::from_millis(250);
        let slow = || {
            std::thread::sleep(reading);
            File::open(&binary)
        };
        let mut mozc =
            Mozc::launch_with_open(slow, &binary, &profile, false, PATIENT, plain()).unwrap();
        assert!(mozc.own_work().verify >= reading);
        mozc.set_request_timeout(PATIENT);
        assert_eq!(mozc.create_session().unwrap(), SessionId(7));
        // A replacement reads the artifact again and reports its own times.
        let first = mozc.own_work();
        mozc.restart().unwrap();
        assert_ne!(mozc.own_work(), first);
        assert_ne!(mozc.own_work(), OwnWork::default());
    }
    #[test]
    fn a_probe_is_asked_for_its_version_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let binary = scripted(temp.path(), &[version(), session(7)], "answer 1");
        let mut probe = Mozc::start_probe(&binary, &temp.path().join("search")).unwrap();
        assert_eq!(requests(temp.path()), kinds(&[Op::GetServerVersion]));
        assert!(probe.suggestion_sources().is_none());
        // It sets its own privacy when it is first used.
        probe.set_request_timeout(PATIENT);
        assert_eq!(probe.create_session().unwrap(), SessionId(7));
    }
    #[test]
    fn a_failed_start_names_the_step_that_did_not_finish() {
        let stopped_at = |replies: &[pb::Output], steps: &str| {
            let temp = tempfile::tempdir().unwrap();
            let binary = scripted(temp.path(), replies, steps);
            let Err(failure) = Mozc::start(&binary, &temp.path().join("profile")) else {
                panic!("a worker started");
            };
            (failure.stage, failure.outcome, failure.error)
        };
        // The worker reads the first call of its configuration and ends.
        assert!(matches!(
            stopped_at(&[version()], "request; exit 0"),
            (Step::GetConfig, Outcome::ReadEof, Error::Io(_))
        ));
        // It answers, and refuses the configuration.
        assert!(matches!(
            stopped_at(&[version(), refused()], "answer C; answer D; answer 1"),
            (Step::SetConfig, Outcome::InvalidReply, Error::Protocol)
        ));
        // A configured worker is still unavailable if it rejects incognito mode.
        assert!(matches!(
            stopped_at(&[version(), refused()], "configure; answer 1"),
            (Step::SetRequest, Outcome::InvalidReply, Error::Protocol)
        ));
        // It is another release than the locked one.
        let other = pb::Output {
            server_version: Some(pb::output::VersionInfo {
                mozc_version: Some("0.0.0.0".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(matches!(
            stopped_at(&[other], ""),
            (Step::Version, Outcome::Mismatch, Error::Version)
        ));
    }
    #[test]
    fn a_replacement_that_does_not_become_ready_leaves_the_worker_stopped() {
        let temp = tempfile::tempdir().unwrap();
        // While the file `unready` is there, a process that starts answers
        // its version and nothing after it.
        let binary = scripted(
            temp.path(),
            &[version(), session(9)],
            "[ -e \"$here/unready\" ] && exec sleep 30\nready\nanswer 1",
        );
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_request_timeout(Duration::from_secs(20));
        let session = mozc.create_session().unwrap();
        fs::write(temp.path().join("unready"), "").unwrap();
        mozc.start_budget = Duration::from_millis(500);
        let started = Instant::now();
        let Err(failure) = mozc.restart() else {
            panic!("a worker that never configured itself took over");
        };
        assert!(started.elapsed() >= mozc.start_budget);
        assert!(matches!(failure.error, Error::Timeout), "{failure}");
        // Neither process serves: the first was stopped to free the profile,
        // and the second never took its place.
        assert!(!mozc.healthy());
        assert!(!mozc.running().unwrap());
        assert!(matches!(mozc.create_session(), Err(Error::Io(_))));
        // The sessions of the first ended with it. A Command chord is never
        // sent to the worker and is answered from what its session last
        // showed; a session that is gone must not answer it.
        let chord = Key {
            text: "s".into(),
            modifiers: ipc::MOD_META,
            ..Default::default()
        };
        assert!(matches!(
            mozc.key(session, &chord, ""),
            Err(Error::Protocol)
        ));
        // The next attempt starts another process, with the settings an
        // offline caller had made.
        fs::remove_file(temp.path().join("unready")).unwrap();
        mozc.start_budget = START_BUDGET;
        mozc.restart().unwrap();
        assert!(mozc.healthy() && mozc.running().unwrap());
        assert_eq!(mozc.limit(), Duration::from_secs(20));
        assert_eq!(mozc.create_session().unwrap(), SessionId(9));
    }
    #[test]
    fn a_replacement_gets_the_profile_while_a_process_being_created_holds_a_copy_of_its_lock() {
        let temp = tempfile::tempdir().unwrap();
        let binary = worker(temp.path(), &[version(), session(9)], "answer 1");
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_request_timeout(PATIENT);
        // A process that another thread creates holds a copy of every open
        // file until it runs its program. dup models that copy of the lock.
        let lock = mozc.process._lock.as_ref().unwrap();
        let inherited = lock.0.try_clone().unwrap();
        mozc.restart().unwrap();
        assert_eq!(mozc.create_session().unwrap(), SessionId(9));
        drop(inherited);
    }
    #[test]
    fn a_child_is_stopped_and_reaped_wherever_it_is_let_go() {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let process = child.id() as libc::pid_t;
        drop(Reaped(child));
        // Reaped, not left as a zombie: the process ID names nothing now.
        assert_eq!(unsafe { libc::kill(process, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }
}

#[cfg(test)]
mod restore_tests;

#[cfg(test)]
mod evaluation_settings_tests {
    use super::*;

    #[test]
    #[ignore = "requires the locked worker; make contract"]
    fn restart_recovers_suggestions_paused_by_a_legacy_command() {
        let profile = tempfile::tempdir().unwrap();
        let mut mozc = Mozc::start(&default_worker(), profile.path()).unwrap();
        mozc.set_privacy(Privacy::Normal).unwrap();
        let id = mozc.create_session().unwrap();
        mozc.restore(id, "よそく").unwrap();
        // Inspect the unfiltered reply so a change to CommandRewriter's
        // description fails the contract when the pinned worker is updated.
        let raw = mozc
            .call(
                Step::SendKey,
                pb::Input {
                    r#type: Op::SendKey as i32,
                    id: Some(id.0),
                    key: Some(pb::KeyEvent {
                        special_key: Some(pb::key_event::SpecialKey::Space as i32),
                        activated: Some(true),
                        mode: Some(pb::CompositionMode::Hiragana as i32),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        mozc.snapshot(id, raw.clone(), None).unwrap();
        let words = raw.all_candidate_words.unwrap();
        let command = words
            .candidates
            .iter()
            .find(|c| c.value() == "サジェスト機能の一時停止")
            .unwrap();
        assert_eq!(
            command.annotation.as_ref().unwrap().description(),
            SETTINGS_COMMAND_DESCRIPTION
        );
        let ordinary = words.candidates.iter().filter(|c| c.id != command.id);
        assert!(mozc.sessions[&id].candidates.iter().eq(ordinary));
        // Bypass the adapter's selection lookup just as an older release did.
        mozc.command(
            Step::SelectCandidate,
            id,
            SessionOp::SelectCandidate,
            command.id,
        )
        .unwrap();
        assert!(mozc.submit(id).unwrap().commit.is_none());
        let suggestions = |mozc: &mut Mozc, id| {
            mozc.restore_reading(id, "にほんご", 4, mozc.suggestion_sources())
                .unwrap()
                .suggesting
        };
        assert!(!suggestions(&mut mozc, id));
        mozc.restart().unwrap();
        mozc.set_privacy(Privacy::Normal).unwrap();
        let id = mozc.create_session().unwrap();
        assert!(suggestions(&mut mozc, id));
    }

    #[test]
    #[ignore = "requires the locked worker; make contract"]
    fn partial_suggestion_returns_its_commit_and_remaining_composition_together() {
        let profile = tempfile::tempdir().unwrap();
        let mut mozc = Mozc::start(&default_worker(), profile.path()).unwrap();
        mozc.set_privacy(Privacy::Normal).unwrap();
        // Desktop defaults request whole-reading suggestions. Ask the same
        // worker for a suggestion up to the cursor to exercise a partial reply.
        mozc.call(
            Step::SetConfig,
            pb::Input {
                r#type: Op::SetRequest as i32,
                request: Some(pb::Request {
                    mixed_conversion: Some(true),
                    zero_query_suggestion: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let id = mozc.create_session().unwrap();
        let legacy = mozc.create_session().unwrap();
        for ch in "nihongo".chars() {
            mozc.key(
                id,
                &Key {
                    text: ch.into(),
                    ..Default::default()
                },
                "",
            )
            .unwrap();
        }
        let prefix = mozc
            .key(
                id,
                &Key {
                    special: SpecialKey::Left as i32,
                    ..Default::default()
                },
                "",
            )
            .unwrap();
        assert_eq!(ipc::reading(&prefix.preedit), "にほんご");
        assert_eq!(prefix.preedit.cursor_utf16, 3);
        assert!(prefix.suggesting && !prefix.converting);
        let value = &prefix.candidates[0].value;
        // An older peer cannot display suggestions. Its key must leave this
        // session's selected prefix available for submission.
        let hidden = mozc
            .key_with_suggestions(
                legacy,
                &Key {
                    text: "a".into(),
                    ..Default::default()
                },
                "",
                false,
            )
            .unwrap();
        assert!(hidden.consumed && !hidden.suggesting && hidden.candidates.is_empty());
        let partial = mozc.submit_suggestion(id, value).unwrap();
        assert!(partial.consumed && partial.undo_mozc_commit);
        assert_eq!(&partial.commit.unwrap().value, value);
        assert_eq!(ipc::reading(&partial.preedit), "ご");
        assert!(matches!(
            mozc.submit_suggestion(id, value),
            Err(Error::StaleCandidate)
        ));
        assert_eq!(mozc.submit(id).unwrap().commit.unwrap().value, "ご");
    }

    #[test]
    #[ignore = "requires the locked worker; make contract"]
    fn the_worker_becomes_ready_after_an_artifact_that_took_longer_to_read_than_its_budget() {
        let profile = tempfile::tempdir().unwrap();
        let binary = default_worker();
        // The worker has ten seconds to answer. Reading the artifact takes
        // longer than that, as it took 37 seconds of a budget of 30 at a
        // sign-in. A start that counted the reading would stop here.
        let budget = Duration::from_secs(10);
        let reading = budget + Duration::from_millis(300);
        let slow = || {
            std::thread::sleep(reading);
            File::open(&binary)
        };
        let plain = InputSettings::default();
        let began = Instant::now();
        let mut mozc =
            Mozc::launch_with_open(slow, &binary, profile.path(), false, budget, plain).unwrap();
        assert!(began.elapsed() >= reading);
        let own = mozc.own_work();
        assert!(
            own.verify >= reading && own.spawn > Duration::ZERO,
            "{own:?}"
        );
        // It is ready: the next call is an ordinary one.
        let session = mozc.create_session().unwrap();
        mozc.delete_session(session).unwrap();
        mozc.shutdown().unwrap();
    }
    #[test]
    #[ignore = "requires the locked worker; make contract"]
    fn a_probe_can_release_its_session_after_expiry_before_send() {
        let profile = tempfile::tempdir().unwrap();
        let mut probe = Mozc::start_probe(&default_worker(), profile.path()).unwrap();
        let session = probe.create_session().unwrap();
        probe.restore(session, "あした").unwrap();
        probe.set_deadline(Some(Instant::now()));
        assert!(matches!(probe.reset(session), Err(Error::Timeout)));
        assert!(probe.healthy() && probe.running().unwrap());
        probe.set_deadline(Some(Instant::now() + Duration::from_millis(100)));
        probe.delete_session(session).unwrap();
        assert!(probe.sessions.is_empty());
        probe.set_deadline(None);
        let next = probe.create_session().unwrap();
        // An expired deletion, on the other hand, cannot leave a reusable
        // process with the temporary session still open.
        probe.set_deadline(Some(Instant::now()));
        assert!(matches!(probe.delete_session(next), Err(Error::Timeout)));
        assert!(!probe.healthy() && !probe.running().unwrap());
    }
    #[test]
    #[ignore = "requires the locked worker; make contract"]
    fn an_expired_request_keeps_another_session_composing() {
        let profile = tempfile::tempdir().unwrap();
        let mut mozc = Mozc::start(&default_worker(), profile.path()).unwrap();
        let live = mozc.create_session().unwrap();
        mozc.restore(live, "あした").unwrap();
        mozc.set_deadline(Some(Instant::now()));
        assert!(matches!(mozc.create_session(), Err(Error::Timeout)));
        mozc.set_deadline(None);
        let space = Key {
            special: ipc::SpecialKey::Space as i32,
            ..Default::default()
        };
        let preview = mozc.key(live, &space, "").unwrap();
        assert!(preview.converting);
        assert_eq!(ipc::reading(&preview.preedit), "あした");
        mozc.delete_session(live).unwrap();
    }
    #[test]
    #[ignore = "requires the locked worker; make contract"]
    fn offline_limits_preserve_the_input_deadline_and_survive_restart() {
        let profile = tempfile::tempdir().unwrap();
        let mut mozc = Mozc::start(&default_worker(), profile.path()).unwrap();
        let identity = mozc.identity().clone();
        assert_eq!(mozc.limit(), ipc::WORKER_TIMEOUT);
        mozc.set_request_timeout(Duration::from_secs(10));
        assert_eq!(mozc.limit(), Duration::from_secs(10));
        mozc.set_deadline(Some(Instant::now() + Duration::from_millis(400)));
        assert!(mozc.limit() <= Duration::from_millis(400));
        mozc.set_deadline(Some(Instant::now()));
        mozc.set_request_timeout(Duration::from_secs(20));
        assert_eq!(mozc.limit(), Duration::ZERO);
        mozc.set_deadline(None);
        mozc.set_suggestions(false);
        mozc.restart().unwrap();
        assert_eq!(mozc.identity(), &identity);
        assert_eq!(mozc.limit(), Duration::from_secs(20));
        assert!(!mozc.suggestions);
        mozc.shutdown().unwrap();
    }
}
