// SPDX-License-Identifier: MIT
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
    collections::HashMap,
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError},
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
    #[error("reading cannot be rebuilt as typed")]
    Unrestorable,
}
pub type Result<T> = std::result::Result<T, Error>;

/// A live worker that did not become ready. `stage` and `outcome` are the
/// predefined names the event log uses for the step that failed and for how;
/// `error` is what an ordinary call returns for the same failure.
#[derive(Debug, thiserror::Error)]
#[error("worker did not become ready ({}: {})", .stage.code(), .outcome.code())]
pub struct StartError {
    pub stage: Step,
    pub outcome: Outcome,
    #[source]
    pub error: Error,
}
impl StartError {
    /// A failure the start found itself, not one a call reported: of reading
    /// the artifact, of creating the process, of a spent budget, of a reply
    /// that names another release.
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
        }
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
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(u64);
impl SessionId {
    /// Identifier for a scripted backend in engine tests. Real identifiers
    /// always come from the worker.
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
    fn select(&mut self, session: SessionId, value: &str) -> Result<Snapshot>;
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
    /// Rebuilds an unconverted composition from a kana reading in an empty
    /// session. Nothing is committed or learned.
    /// False once the worker process itself failed and must be restarted. An
    /// error from a healthy worker concerns one session only.
    fn healthy(&self) -> bool {
        true
    }
    /// `Error::Unrestorable` means the session is empty and usable.
    fn restore(&mut self, _session: SessionId, _reading: &str) -> Result<Snapshot> {
        Err(Error::Unrestorable)
    }
}
/// The half of an exchange in which the pipe to the worker failed.
enum Broken {
    Write(io::Error),
    Read(io::Error),
}
struct Job {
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
    probe: bool,
    /// The process stopped answering, its pipe broke or its transport is
    /// gone; it must be replaced.
    failed: bool,
    jobs: Option<SyncSender<Job>>,
    thread: Option<JoinHandle<()>>,
    _lock: Option<ProfileLock>,
}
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
            // CREATE_NO_WINDOW. The engine has no console to share, and a
            // console window opened for the worker could be closed, which
            // would end the worker.
            command.creation_flags(0x0800_0000);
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
                        delay.hold(&job.input, result.is_ok());
                    }
                    let failed = result.is_err();
                    let _ = job.response.send(result);
                    if failed {
                        break;
                    }
                }
            })
            .map_err(failed)?;
        Ok(Self {
            child,
            probe,
            failed: false,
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
        let reply = self.exchange(step, input.encode_to_vec(), limit)?;
        pb::Output::decode(reply.as_slice())
            .ok()
            .filter(|output| {
                output.error_code.unwrap_or(0) == 0 && !(session.is_some() && output.id == Some(0))
            })
            .ok_or(Fault {
                step,
                outcome: Outcome::InvalidReply,
                error: Error::Protocol,
            })
    }
    /// Ends the process for good. Its transport thread ends once the pipe
    /// closes and is joined when the process is retired.
    fn stop(&mut self) {
        self.failed = true;
        self.child.stop();
        self.jobs = None;
    }
    /// Stops the process and waits for everything that served it. Afterwards
    /// no call is in flight, the child is reaped and the profile is unlocked.
    fn retire(&mut self) {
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
    /// reply. Every way of getting none has its own record. The record is
    /// made, with the time the caller waited, before the worker is stopped:
    /// stopping waits for the process to end, and a record made after it
    /// would come late, or not at all if the engine ends meanwhile.
    fn exchange(
        &mut self,
        step: Step,
        input: Vec<u8>,
        limit: Duration,
    ) -> std::result::Result<Vec<u8>, Fault> {
        let started = Instant::now();
        if limit.is_zero() {
            let expired = (REQUEST_EXPIRED, Outcome::Expired, Error::Timeout);
            let fault = self.fault(step, expired, Duration::ZERO, limit);
            // No call is in flight. Other input sessions can keep their state.
            if self.probe {
                // An interrupted probe can own a temporary session awaiting deletion.
                self.stop();
            }
            return Err(fault);
        }
        let broken = || Error::Io(io::ErrorKind::BrokenPipe.into());
        let (tx, rx) = mpsc::sync_channel(1);
        let job = Job {
            input,
            response: tx,
        };
        let refused = match self.jobs.as_ref().map(|jobs| jobs.try_send(job)) {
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
            Ok(Ok(reply)) => return Ok(reply),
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
        let fault = self.fault(step, failure, elapsed, limit);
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
    worker_identity(binary).map(drop)
}
fn worker_identity(binary: &Path) -> Result<WorkerIdentity> {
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
        || artifact_hash(binary)? != manifest.sha256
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
fn artifact_hash(path: &Path) -> io::Result<String> {
    use std::io::Read;
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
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
#[derive(Default)]
struct Session {
    last: Snapshot,
    candidates: Vec<pb::CandidateWord>,
    suggestion_sources: Option<SuggestionSettings>,
}
/// What a live worker holds: how it types and whether it learns. One
/// configuration writes both, so both are known or neither is.
#[derive(Default)]
struct Held(Option<(InputSettings, bool)>);
impl Held {
    /// Whether `wanted` has to be written. If so, what the worker holds is
    /// not known from here on: from the first call of a write to its last
    /// sync it may hold either state, and a write that stops halfway leaves
    /// it that way. The next request then writes again instead of taking the
    /// state for held: a private context must never meet a worker that
    /// learns.
    fn begin(&mut self, wanted: (InputSettings, bool)) -> bool {
        if self.0 == Some(wanted) {
            return false;
        }
        self.0 = None;
        true
    }
    /// The write that `begin` asked for reached its last sync.
    fn written(&mut self, wanted: (InputSettings, bool)) {
        self.0 = Some(wanted);
    }
    /// Whether the worker learns. A worker in an unknown state is taken not
    /// to: the next write then switches learning off, and a context that may
    /// learn switches it on before its key.
    fn learning(&self) -> bool {
        self.0.is_some_and(|(_, learning)| learning)
    }
}
/// A live worker is ready once its artifact matched the lock, it reported the
/// locked version and it holds the configuration of an unknown input context.
/// One start may take this long for all of it together, whether it is the
/// engine's first worker or a replacement. The limit of an ordinary call does
/// not apply inside a start: a cold process on a loaded machine can take
/// seconds to read its history back, and a start given up for that is
/// followed by a worker that is no warmer.
const START_BUDGET: Duration = Duration::from_secs(30);
pub struct Mozc {
    process: Process,
    sessions: HashMap<SessionId, Session>,
    held: Held,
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
    /// What a replacement of this worker may take to become ready.
    start_budget: Duration,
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
        let output = self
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
        Ok(dictionary::Reload { generation, state })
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
    /// The steps of a live start draw on one budget, counted from before the
    /// artifact is read. A call gets what is left of it, not a limit of its
    /// own, and no step begins once the budget is spent. The budget is not
    /// an exact end: reading a file or creating a process is not interrupted,
    /// and a reply that arrives is taken even if the clock has just passed
    /// it. A worker that answered is not thrown away for that.
    ///
    /// A probe has the time it always had: its artifact and its process are
    /// not timed, and its version has the whole budget from the moment the
    /// process exists. Nothing waits for a probe to start.
    fn launch(
        binary: &Path,
        profile: &Path,
        probe: bool,
        budget: Duration,
        input: InputSettings,
    ) -> std::result::Result<Self, StartError> {
        let left = |until: Instant| until.saturating_duration_since(Instant::now());
        let ready_by = Instant::now() + budget;
        // Reading a file and creating a process cannot be interrupted. Each
        // is checked once it returned: a live start whose budget is spent
        // goes no further.
        let within = |stage| {
            if !probe && left(ready_by).is_zero() {
                Err(StartError::of(stage, Error::Timeout))
            } else {
                Ok(())
            }
        };
        let identity =
            worker_identity(binary).map_err(|error| StartError::of(Step::VerifyArtifact, error))?;
        within(Step::VerifyArtifact)?;
        let mut process = Process::spawn(binary, profile, probe)?;
        within(Step::Spawn)?;
        let ready_by = if probe {
            Instant::now() + budget
        } else {
            ready_by
        };
        let output = process.call(
            Step::Version,
            pb::Input {
                r#type: Op::GetServerVersion as i32,
                ..Default::default()
            },
            left(ready_by),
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
        let mut worker = Self {
            process,
            sessions: HashMap::new(),
            held: Held::default(),
            input,
            binary: binary.to_owned(),
            profile: profile.to_owned(),
            deadline: None,
            identity,
            request_timeout: ipc::WORKER_TIMEOUT,
            suggestions: true,
            start_budget: budget,
        };
        if !probe {
            // The first connection, and every one that follows a replacement,
            // opens in an unknown context. Writing that setting belongs to
            // the start, so no connection pays for it with an ordinary call.
            // The input settings go with it in the same configuration.
            worker.configure(input, false, |_| left(ready_by))?;
        }
        Ok(worker)
    }
    /// The artifact verified when this worker was started.
    pub fn identity(&self) -> &WorkerIdentity {
        &self.identity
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
    /// uses them. Interactive input keeps the default.
    pub fn set_suggestions(&mut self, enabled: bool) {
        self.suggestions = enabled;
    }
    fn suggestion_sources(&self) -> Option<SuggestionSettings> {
        let mut sources = self.input.suggestions;
        sources.history &= self.held.learning();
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
        self.held = Held::default();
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
    /// Observes the worker without sending it a conversion command.
    pub fn running(&mut self) -> std::io::Result<bool> {
        Ok(!self.process.failed && self.process.child.0.try_wait()?.is_none())
    }
    pub fn terminate(&mut self) -> Result<()> {
        self.process.child.0.kill()?;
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
    /// Makes the worker type as `input` says and learn or not, unless it
    /// does already. What it holds is not known while that is written, nor
    /// after a write that stopped halfway.
    fn configure(
        &mut self,
        input: InputSettings,
        learning: bool,
        limit: impl Fn(&Self) -> Duration,
    ) -> std::result::Result<(), Fault> {
        if self.held.begin((input, learning)) {
            self.write_configuration(input, learning, limit)?;
            self.held.written((input, learning));
        }
        Ok(())
    }
    /// Writes how the worker types and whether it learns: four calls, in the
    /// order that keeps the history. `limit` is asked before each for the
    /// time it may take.
    fn write_configuration(
        &mut self,
        input: InputSettings,
        learning: bool,
        limit: impl Fn(&Self) -> Duration,
    ) -> std::result::Result<(), Fault> {
        let plain = |op: Op| pb::Input {
            r#type: op as i32,
            ..Default::default()
        };
        let read = plain(Op::GetConfig);
        let output = self.process.call(Step::GetConfig, read, limit(self))?;
        let mut config = output.config.ok_or(Fault {
            step: Step::GetConfig,
            outcome: Outcome::InvalidReply,
            error: Error::Protocol,
        })?;
        config.session_keymap = Some(mozc::config::config::SessionKeymap::Msime as i32);
        config.history_learning_level = Some(if learning { 0 } else { 1 });
        config.incognito_mode = Some(!learning);
        input.write(&mut config);
        input.suggestions.write(&mut config, learning);
        // Mozc reads its learning from disk again whenever the configuration
        // changes, but keeps the prediction history in memory until a sync
        // writes it. Without this sync the reload discards everything learned
        // since the last one.
        let sync = plain(Op::SyncData);
        self.process
            .call(Step::SyncBeforeConfig, sync, limit(self))?;
        let write = pb::Input {
            config: Some(config),
            ..plain(Op::SetConfig)
        };
        self.process.call(Step::SetConfig, write, limit(self))?;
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
        let output = self.call(
            step,
            pb::Input {
                r#type: Op::SendCommand as i32,
                id: Some(id.0),
                command: Some(pb::SessionCommand {
                    r#type: op as i32,
                    id: candidate,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )?;
        self.snapshot(id, output)
    }
    fn send_key(
        &mut self,
        step: Step,
        id: SessionId,
        key: &Key,
        preceding: &str,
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
            let sources = self.suggestion_sources();
            let session = self.sessions.get_mut(&id).ok_or(Error::Protocol)?;
            if session.last.suggesting && session.suggestion_sources != sources {
                session.last.suggesting = false;
                session.last.candidates.clear();
                session.candidates.clear();
                session.suggestion_sources = None;
            }
            return Ok(Snapshot {
                consumed: false,
                commit: None,
                undo_mozc_commit: false,
                ..session.last.clone()
            });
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
        if self.sessions.get(&id).is_some_and(|s| s.last.converting)
            && ipc::frontend::is_keypad(key)
            && let [digit @ b'1'..=b'9'] = key.text.as_bytes()
            && self.input.numpad != NumpadCharacterForm::PlatformDefault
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
                request_suggestion: self.suggestion_sources().is_none().then_some(false),
                ..Default::default()
            },
        )?;
        let snapshot = self.snapshot(id, out)?;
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
    fn snapshot(&mut self, id: SessionId, output: pb::Output) -> Result<Snapshot> {
        let sources = self.suggestion_sources();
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
        session.candidates = words.candidates;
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
        let suggesting = suggestion_list && !session.candidates.is_empty();
        let preedit = output
            .preedit
            .as_ref()
            .map(|p| {
                let text: String = p.segment.iter().map(|s| s.value.as_str()).collect();
                Preedit {
                    cursor_utf16: ipc::scalar_to_utf16(&text, p.cursor as usize),
                    segments: p
                        .segment
                        .iter()
                        .map(|s| Segment {
                            reading: s.key.clone().unwrap_or_else(|| s.value.clone()),
                            value: s.value.clone(),
                            focused: s.annotation == 2,
                            value_utf16: ipc::utf16_len(&s.value),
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
                .iter()
                .map(|t| Word {
                    reading: t.key.clone().unwrap_or_default(),
                    value: t.value.clone().unwrap_or_default(),
                })
                .collect(),
            synthetic: false,
            transient: false,
        });
        let candidates = session
            .candidates
            .iter()
            .map(|c| FocusCandidate {
                value: c.value.clone().unwrap_or_default(),
                reading: c.key.clone().unwrap_or_else(|| {
                    if suggesting {
                        return ipc::reading(&preedit);
                    }
                    preedit
                        .segments
                        .iter()
                        .find(|s| s.focused)
                        .map(|s| s.reading.clone())
                        .unwrap_or_default()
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
        let snapshot = Snapshot {
            synthetic_preview: false,
            undo_mozc_commit,
            consumed: output.consumed.unwrap_or(false),
            focused_segment: preedit.segments.iter().position(|s| s.focused).unwrap_or(0),
            converting: preedit.segments.iter().any(|s| s.focused),
            suggesting,
            preedit,
            commit,
            candidates,
            selected,
        };
        session.last = snapshot.clone();
        Ok(snapshot)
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
        if !self.held.learning() || !self.input.suggestions.history {
            return Ok(());
        }
        self.call(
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
        self.call(
            Step::DeleteSession,
            pb::Input {
                r#type: Op::DeleteSession as i32,
                id: Some(id.0),
                ..Default::default()
            },
        )?;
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
        let learning = self.held.learning();
        self.input = input;
        Ok(self.configure(input, learning, Self::limit)?)
    }
    fn input(&self) -> InputSettings {
        self.input
    }
    fn key(&mut self, id: SessionId, key: &Key, preceding: &str) -> Result<Snapshot> {
        self.send_key(Step::SendKey, id, key, preceding)
    }
    fn select(&mut self, id: SessionId, value: &str) -> Result<Snapshot> {
        let candidate = self
            .sessions
            .get(&id)
            .filter(|s| s.last.converting)
            .and_then(|s| {
                s.candidates
                    .iter()
                    .find(|c| c.value.as_deref() == Some(value))
            })
            .and_then(|c| c.id)
            .ok_or(Error::StaleCandidate)?;
        self.command(
            Step::SelectCandidate,
            id,
            SessionOp::SelectCandidate,
            Some(candidate),
        )
    }
    fn submit_suggestion(&mut self, id: SessionId, value: &str) -> Result<Snapshot> {
        let sources = self.suggestion_sources();
        let candidate = self
            .sessions
            .get(&id)
            .filter(|s| s.last.suggesting && s.suggestion_sources == sources)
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
            .filter(|s| s.last.converting)
            .and_then(|s| {
                s.candidates
                    .iter()
                    .find(|c| c.value.as_deref() == Some(value))
            })
            .and_then(|c| c.id)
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
        self.command(Step::Revert, id, SessionOp::Revert, None)?;
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        self.call(
            Step::Sync,
            pb::Input {
                r#type: Op::SyncData as i32,
                ..Default::default()
            },
        )?;
        Ok(())
    }
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }
    fn healthy(&self) -> bool {
        !self.process.failed
    }
    fn restore(&mut self, id: SessionId, reading: &str) -> Result<Snapshot> {
        if reading.is_empty()
            || self
                .sessions
                .get(&id)
                .is_none_or(|session| !session.last.preedit.segments.is_empty())
        {
            return Err(Error::Protocol);
        }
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
                        request_suggestion: self.suggestion_sources().is_none().then_some(false),
                        key: Some(pb::KeyEvent {
                            key_string: Some(kana.to_owned()),
                            activated: Some(true),
                            mode: Some(pb::CompositionMode::Hiragana as i32),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
                .and_then(|out| self.snapshot(id, out));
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
            );
        }
        match restored {
            Ok(snapshot)
                if snapshot.commit.is_none()
                    && !snapshot.converting
                    && ipc::reading(&snapshot.preedit) == reading =>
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

/// What a worker is known to hold decides which requests write a
/// configuration. No worker is involved.
#[cfg(test)]
mod held_tests {
    use super::*;

    /// Follows `Mozc::configure` with a write that succeeds or stops halfway,
    /// and keeps what was written.
    struct Worker {
        held: Held,
        writes: Vec<(InputSettings, bool)>,
    }
    impl Worker {
        fn configure(&mut self, wanted: (InputSettings, bool), completes: bool) {
            if self.held.begin(wanted) {
                self.writes.push(wanted);
                if completes {
                    self.held.written(wanted);
                }
            }
        }
    }
    const COMMA: InputSettings = InputSettings {
        space: SpaceCharacterForm::FullWidth,
        numpad: NumpadCharacterForm::PlatformDefault,
        punctuation: PunctuationMethod::CommaPeriod,
        symbols: SymbolMethod::CornerBracketMiddleDot,
        suggestions: SuggestionSettings {
            history: true,
            dictionary: true,
            size: 3,
        },
    };
    #[test]
    fn a_configuration_is_written_only_when_the_worker_does_not_hold_it() {
        let plain = InputSettings::default();
        let mut worker = Worker {
            held: Held::default(),
            writes: vec![],
        };
        // A start writes once, whatever the settings.
        worker.configure((COMMA, false), true);
        assert_eq!(worker.writes, [(COMMA, false)]);
        // The same settings again, and a move between an unknown and a
        // private context, which both keep learning off, write nothing.
        for _ in 0..3 {
            worker.configure((COMMA, false), true);
        }
        assert_eq!(worker.writes.len(), 1);
        // Learning and the input settings each change with one write that
        // carries the other unchanged.
        worker.configure((COMMA, true), true);
        assert!(worker.held.learning());
        worker.configure((plain, worker.held.learning()), true);
        assert_eq!(
            worker.writes,
            [(COMMA, false), (COMMA, true), (plain, true)]
        );
        worker.configure((plain, true), true);
        assert_eq!(worker.writes.len(), 3);
    }
    #[test]
    fn a_write_that_stopped_halfway_is_not_taken_for_done() {
        let plain = InputSettings::default();
        let mut worker = Worker {
            held: Held(Some((plain, true))),
            writes: vec![],
        };
        // The write stops before its last sync: the worker may type either
        // way, and may or may not learn.
        worker.configure((COMMA, true), false);
        assert!(worker.held.0.is_none());
        // It is taken not to learn, so a write made for the input settings
        // alone switches learning off rather than on.
        assert!(!worker.held.learning());
        // Asking for what it held before the failed write still writes.
        worker.configure((plain, true), true);
        assert_eq!(worker.writes, [(COMMA, true), (plain, true)]);
        assert!(worker.held.learning());
    }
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
                "sha256": artifact_hash(binary).unwrap(),
            })
            .to_string(),
        )
        .unwrap();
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
    /// four calls of a live worker's first configuration with them.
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
             ready() {{ answer C; answer D; answer D; answer D; }}\n\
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
    /// The four calls that write a learning setting, in their order.
    const CONFIGURATION: [Op; 4] = [Op::GetConfig, Op::SyncData, Op::SetConfig, Op::SyncData];
    /// The calls that make a live worker ready.
    const READY: [Op; 5] = [
        Op::GetServerVersion,
        Op::GetConfig,
        Op::SyncData,
        Op::SetConfig,
        Op::SyncData,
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
               late 0.03 C; late 0.03 D; late 0.03 D; late 0.03 D; answer 1\n\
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
    const SLOW_CONFIGURATION: &str = "answer C; answer D; answer D; late 1.2 D";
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
    fn a_privacy_change_writes_learning_before_mozc_reloads_it_and_waits_for_the_reload() {
        let temp = tempfile::tempdir().unwrap();
        // Every later configuration is answered like the first.
        let binary = worker(temp.path(), &[version()], "while :; do ready; done");
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_request_timeout(PATIENT);
        // Unknown and private contexts hold the same setting, learning off.
        // Moving between them sends nothing.
        mozc.set_privacy(Privacy::Private).unwrap();
        mozc.set_privacy(Privacy::Unknown).unwrap();
        assert_eq!(requests(temp.path()), kinds(&READY));
        // Learning is switched in four calls. Their order is what keeps the
        // history: a sync before the write, and one after it for the reload.
        mozc.set_privacy(Privacy::Normal).unwrap();
        let learning = [&READY[..], &CONFIGURATION].concat();
        assert_eq!(requests(temp.path()), kinds(&learning));
        mozc.set_privacy(Privacy::Normal).unwrap();
        assert_eq!(requests(temp.path()), kinds(&learning));
        mozc.set_privacy(Privacy::Private).unwrap();
        assert_eq!(
            requests(temp.path()),
            kinds(&[&learning[..], &CONFIGURATION].concat())
        );
    }
    #[test]
    fn a_privacy_change_that_failed_midway_is_not_taken_for_done() {
        let temp = tempfile::tempdir().unwrap();
        // The second configuration is taken by the worker, which then refuses
        // the sync that follows it.
        let binary = worker(
            temp.path(),
            &[version(), refused()],
            "answer C; answer D; answer D; answer 1\nready",
        );
        let mut mozc = Mozc::start(&binary, &temp.path().join("profile")).unwrap();
        mozc.set_request_timeout(PATIENT);
        mozc.set_privacy(Privacy::Unknown).unwrap();
        assert!(matches!(
            mozc.set_privacy(Privacy::Normal),
            Err(Error::Protocol)
        ));
        // The worker still answers, so it is not replaced; but which setting
        // it holds is no longer known. An unknown context must not take
        // learning for off: it writes the setting again.
        assert!(mozc.healthy());
        mozc.set_privacy(Privacy::Unknown).unwrap();
        let written = [&READY[..], &CONFIGURATION.repeat(2)].concat();
        assert_eq!(requests(temp.path()), kinds(&written));
    }
    #[test]
    fn an_input_change_is_one_configuration_and_a_repeat_sends_nothing() {
        let temp = tempfile::tempdir().unwrap();
        // Every later configuration is answered like the first.
        let binary = worker(temp.path(), &[version()], "while :; do ready; done");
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
        // The change is the same four calls as a change of learning.
        mozc.set_input(comma).unwrap();
        let changed = [&READY[..], &CONFIGURATION].concat();
        assert_eq!(requests(temp.path()), kinds(&changed));
        assert_eq!(mozc.input(), comma);
        // The same settings again, and contexts that keep learning off.
        mozc.set_input(comma).unwrap();
        mozc.set_privacy(Privacy::Private).unwrap();
        mozc.set_privacy(Privacy::Unknown).unwrap();
        assert_eq!(requests(temp.path()), kinds(&changed));
        // A change of learning carries the input settings, and a change of
        // them keeps learning: one configuration each.
        mozc.set_privacy(Privacy::Normal).unwrap();
        mozc.set_input(plain()).unwrap();
        mozc.set_privacy(Privacy::Normal).unwrap();
        assert_eq!(
            requests(temp.path()),
            kinds(&[&changed[..], &CONFIGURATION.repeat(2)].concat())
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
            "answer C; answer D; answer D; answer 1\nready",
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
    fn a_start_goes_no_further_once_its_budget_is_spent() {
        let temp = tempfile::tempdir().unwrap();
        let binary = worker(temp.path(), &[version()], "");
        let profile = temp.path().join("profile");
        let Err(failure) = Mozc::launch(&binary, &profile, false, Duration::ZERO, plain()) else {
            panic!("a worker started without any time to do so");
        };
        // Reading the artifact cannot be interrupted. Nothing follows it:
        // no profile was opened and no process created.
        assert_eq!(
            (failure.stage, failure.outcome),
            (Step::VerifyArtifact, Outcome::TimedOut)
        );
        assert!(!profile.exists());
        assert!(!temp.path().join("starts").exists());
    }
    #[test]
    fn a_probe_is_timed_only_once_its_process_exists() {
        let temp = tempfile::tempdir().unwrap();
        let binary = scripted(temp.path(), &[version()], "");
        let profile = temp.path().join("search");
        // Given no time at all, a live start stops once its artifact is read.
        // A probe's artifact and process are not timed: its process is
        // created on its profile, and what has run out is the time for its
        // version, which is counted from then.
        let Err(failure) = Mozc::launch(&binary, &profile, true, Duration::ZERO, plain()) else {
            panic!("a probe answered in no time");
        };
        assert_eq!(
            (failure.stage, failure.outcome),
            (Step::Version, Outcome::Expired)
        );
        assert!(profile.exists());
    }
    #[test]
    fn a_probe_is_asked_for_its_version_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let binary = scripted(temp.path(), &[version(), session(7)], "answer 1");
        let mut probe = Mozc::start_probe(&binary, &temp.path().join("search")).unwrap();
        assert_eq!(requests(temp.path()), kinds(&[Op::GetServerVersion]));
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
mod evaluation_settings_tests {
    use super::*;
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
