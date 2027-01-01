//! Bounded transport, recovery and process-exit diagnostics.
//!
//! A record is a timestamp, a process ID, a predefined event name, a repeat
//! count and, for some events, numbers, predefined names or a source
//! position. No API here accepts text, so input, keys, application or
//! document identifiers, paths and error messages cannot reach the file. A
//! panic is recorded by the position the compiler assigned to it; its message
//! is never read, because a message can quote the text that was being
//! processed.
//!
//! `record` only queues: the calling thread performs no file I/O, and a full
//! queue drops the event. A background thread writes, and collapses a run of
//! the same event so that a failure repeated on every key cannot produce one
//! line per key. A record that its file does not take goes to another folder
//! of the same user: why a process could not use its data directory is not to
//! be lost with that directory.
use std::{
    cell::Cell,
    io,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Component {
    Engine,
    InputMethod,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    // Frontend transport and recovery.
    ConnectFailed,
    Reconnected,
    ConnectionClosedWhileIdle,
    ExchangeTimedOut,
    ExchangeFailed,
    EngineReportedStale,
    EngineReportedUnavailable,
    EngineRejectedRequest,
    UnexpectedReply,
    CompositionHeld,
    CompositionRestored,
    RestoreFailed,
    HeldReadingFinished,
    ReadingFinishedByRequest,
    DocumentRejectedEdit,
    // Native lifecycle, recorded only while a composition is displayed.
    ActivatedWhileComposing,
    DeactivatedWhileComposing,
    CommitRequestedWhileComposing,
    SecureInputWhileComposing,
    // Engine process.
    EngineStarted,
    EngineStopped,
    /// A request was handed over and no reply arrived in the time allowed.
    /// Whether the worker received it is not known. The worker is stopped.
    WorkerCallTimedOut,
    /// The time allowed was used up before a request could be handed over.
    /// The worker is untouched.
    WorkerRequestExpired,
    /// The pipe to the worker failed while a request was written or its
    /// reply read.
    WorkerCallFailed,
    /// The thread or the queue that carries requests to the worker is gone,
    /// or holds a request nobody waits for. The worker is stopped.
    WorkerTransportLost,
    ProbeCallTimedOut,
    ProbeRequestExpired,
    ProbeCallFailed,
    ProbeTransportLost,
    /// The engine's first worker became ready. Carries how long that took
    /// and how much of it the engine took itself.
    WorkerStarted,
    RustCoreStarted,
    RustDictionaryRejected,
    WorkerRestarted,
    WorkerRestartFailed,
    /// The conversion worker was found to have ended by itself. Carries its
    /// exit code. A worker that the engine stopped has no such record.
    WorkerExited,
    /// The worker answered a call in time, and took half or more of the
    /// time the call had, where a call takes less than a millisecond.
    /// Carries the call, the wait and the limit that the wait had. These
    /// show how near the calls of a loaded machine come to their limits.
    /// Only so many are recorded in a span of time; see the adapter.
    WorkerCallSlow,
    RequestExpiredInQueue,
    RequestAbandonedByConnection,
    /// An engine refusal ended an editing session, including a one-way ACK.
    RequestRejected,
    SyncFailed,
    // The inference worker of the optional local model. It is off the key
    // path, so none of these says anything about conversion.
    /// The worker loaded the model and can score. Carries how long that
    /// took and, after failures, which attempt in a row this was.
    InferenceWorkerStarted,
    /// A call got no usable answer and the worker was stopped. Carries the
    /// call, how it ended, the wait and the limit of that wait.
    InferenceCallFailed,
    /// The worker's process was found to have ended by itself. Carries its
    /// exit code. A process that could not get memory leaves with the code
    /// kept for that; a large value is a status the system imposed.
    InferenceWorkerExited,
    /// The service stopped starting workers until the model is activated
    /// again: the worker is not the registered runtime, or did not load the
    /// registered model.
    InferenceStopped,
    /// One peer could not be accepted, or is not a program this engine
    /// serves; the listener continues.
    ConnectionRejected,
    /// A peer asked to manage settings or stored learning and is not the
    /// installed settings program, or runs it inside a sandbox.
    ManagementRefused,
    /// Every connection slot is taken; the new peer was turned away.
    ConnectionRefusedAtCapacity,
    ConnectionThreadFailed,
    /// No pipe instance could be offered, or no peer could be taken from the
    /// socket; the listener retries.
    ListenerFailed,
    /// The path of the socket no longer leads to this engine, so nobody can
    /// connect to it. Carries what was found there.
    SocketLost,
    /// Nothing keeps a second engine from using the same data directory: no
    /// file could be made there to lock, or its volume has no locks. Carries
    /// why. The engine serves without that protection.
    DataDirectoryUnlocked,
    /// The engine could not let sandboxed hosts identify it. They will not
    /// connect; every other host is unaffected.
    SandboxedHostsUnreachable,
    /// The settings program could not open its window.
    WindowFailed,
    /// A thread panicked. Carries the thread and the source position.
    Panicked,
    /// The engine dropped every session after a panic and kept running.
    RecoveredFromPanic,
    /// The settings file could not be read. The engine converts with every
    /// optional feature off and leaves the file as it is. Carries the file
    /// and why.
    SettingsUnreadable,
    /// The settings file could be read after all, and the settings are in
    /// force.
    SettingsRecovered,
    /// The learning store could not be read. The engine converts without
    /// Kanade's correction learning and leaves the file as it is. Carries
    /// which of its files it was and why.
    LearningStoreUnreadable,
    /// The learning store could be read after all, and is used from here on.
    LearningStoreRecovered,
    /// The words that the user registered could not be read. The engine
    /// converts without them and leaves the file as it is. Carries the file
    /// and why.
    UserDictionaryUnreadable,
    /// The registered words are in use after a start that did without them.
    UserDictionaryRecovered,
    /// The learning thread could not classify corrections. Choices still work.
    CorrectionDictionaryUnreadable,
    /// The approvals of project dictionaries could not be read. The engine
    /// converts without project terms and leaves the file as it is.
    ProjectApprovalsUnreadable,
    /// Dictionaries of enabled approvals were left out: a folder was not
    /// found as it was approved, or a dictionary could not be read. Carries
    /// how many. Zero follows an earlier record, once all of them loaded.
    ProjectDictionariesLeftOut,
    /// A job that builds a project dictionary failed, and the earlier one
    /// stays in use. Carries the cause and how many files are at fault.
    ProjectIndexFailed,
    /// The file these records belong in does not take them. This one and
    /// those after it are in another folder. Carries why.
    LogUnwritable,
    /// A step of saving the learning store failed. Carries the step. A
    /// change that could not be appended is written with a whole snapshot
    /// instead; one that no step could write is dropped, and the store that
    /// conversion reads stays as it was.
    LearningSaveFailed,
    /// The journal beside the learning store was written for the very bytes
    /// of that store, which have another time now than the journal names.
    /// Its jobs were not applied, and the file is kept under another name.
    LearningJournalSkipped,
    /// The learning store was full and gave up old records for new ones.
    /// Recorded when that begins, not for every record.
    LearningStoreTrimmed,
    /// A choice or a correction was not recorded: the learning store was
    /// full, and no record in it could give way.
    LearningStoreFull,
    FatalAlreadyRunning,
    /// Carries why the folder of the socket, or its lock, cannot be used.
    FatalSocketDirectory,
    /// Carries why the data directory, or its lock, cannot be used.
    FatalConfiguration,
    FatalWorkerStart,
    FatalListener,
    FatalThread,
    FatalWorkerRestart,
    FatalLearningFlush,
    /// Nobody can connect any more: the listener could not be restored, or the
    /// path of its socket is gone. The supervisor or the service manager
    /// starts a new engine.
    FatalListenerLost,
    /// Panics kept recurring; the supervisor starts a new engine.
    FatalRepeatedPanic,
    /// The thread that owns the engine was on one turn for far longer than any
    /// turn takes. Carries the turn and how long it was seen to go on. The
    /// engine exits, so that a new one is started.
    FatalEngineStalled,
    // Engine supervisor.
    WatchStarted,
    /// The image is gone, so there is nothing left to start.
    WatchStopped,
    /// The engine process ended. Carries its exit code.
    EngineExited,
    /// The supervisor started the engine again. Carries how many times so far.
    EngineRestarted,
    EngineLaunchFailed,
    /// An input method reported that it caught a panic and gave up in one
    /// application. This is what it says of itself: every application may
    /// connect. Carries the place where a report names one that can be.
    FrontendPanicked,
    /// The engine had shown that it runs, and then did not for several
    /// intervals in a row. The supervisor ends it and starts another.
    EngineUnresponsive,
}
impl Event {
    pub fn code(self) -> &'static str {
        match self {
            Self::ConnectFailed => "connect-failed",
            Self::Reconnected => "reconnected",
            Self::ConnectionClosedWhileIdle => "connection-closed-while-idle",
            Self::ExchangeTimedOut => "exchange-timed-out",
            Self::ExchangeFailed => "exchange-failed",
            Self::EngineReportedStale => "engine-reported-stale",
            Self::EngineReportedUnavailable => "engine-reported-unavailable",
            Self::EngineRejectedRequest => "engine-rejected-request",
            Self::UnexpectedReply => "unexpected-reply",
            Self::CompositionHeld => "composition-held",
            Self::CompositionRestored => "composition-restored",
            Self::RestoreFailed => "restore-failed",
            Self::HeldReadingFinished => "held-reading-finished",
            Self::ReadingFinishedByRequest => "reading-finished-by-request",
            Self::DocumentRejectedEdit => "document-rejected-edit",
            Self::ActivatedWhileComposing => "activated-while-composing",
            Self::DeactivatedWhileComposing => "deactivated-while-composing",
            Self::CommitRequestedWhileComposing => "commit-requested-while-composing",
            Self::SecureInputWhileComposing => "secure-input-while-composing",
            Self::EngineStarted => "engine-started",
            Self::EngineStopped => "engine-stopped",
            Self::WorkerCallTimedOut => "worker-call-timed-out",
            Self::WorkerRequestExpired => "worker-request-expired-before-send",
            Self::WorkerCallFailed => "worker-call-failed",
            Self::WorkerTransportLost => "worker-transport-lost",
            Self::ProbeCallTimedOut => "probe-call-timed-out",
            Self::ProbeRequestExpired => "probe-request-expired-before-send",
            Self::ProbeCallFailed => "probe-call-failed",
            Self::ProbeTransportLost => "probe-transport-lost",
            Self::WorkerStarted => "worker-started",
            Self::RustCoreStarted => "rust-core-started",
            Self::RustDictionaryRejected => "rust-dictionary-rejected",
            Self::WorkerRestarted => "worker-restarted",
            Self::WorkerRestartFailed => "worker-restart-failed",
            Self::WorkerExited => "worker-exited",
            Self::WorkerCallSlow => "worker-call-slow",
            Self::RequestExpiredInQueue => "request-expired-in-queue",
            Self::RequestAbandonedByConnection => "request-abandoned-by-connection",
            Self::RequestRejected => "request-rejected",
            Self::SyncFailed => "sync-failed",
            Self::InferenceWorkerStarted => "inference-worker-started",
            Self::InferenceCallFailed => "inference-call-failed",
            Self::InferenceWorkerExited => "inference-worker-exited",
            Self::InferenceStopped => "inference-stopped",
            Self::ConnectionRejected => "connection-rejected",
            Self::ManagementRefused => "management-refused",
            Self::ConnectionRefusedAtCapacity => "connection-refused-at-capacity",
            Self::ConnectionThreadFailed => "connection-thread-failed",
            Self::ListenerFailed => "listener-failed",
            Self::SocketLost => "socket-lost",
            Self::DataDirectoryUnlocked => "data-directory-unlocked",
            Self::SandboxedHostsUnreachable => "sandboxed-hosts-unreachable",
            Self::WindowFailed => "window-failed",
            Self::Panicked => "panicked",
            Self::RecoveredFromPanic => "recovered-from-panic",
            Self::SettingsUnreadable => "settings-unreadable",
            Self::SettingsRecovered => "settings-recovered",
            Self::LearningStoreUnreadable => "learning-store-unreadable",
            Self::LearningStoreRecovered => "learning-store-recovered",
            Self::UserDictionaryUnreadable => "user-dictionary-unreadable",
            Self::UserDictionaryRecovered => "user-dictionary-recovered",
            Self::CorrectionDictionaryUnreadable => "correction-dictionary-unreadable",
            Self::ProjectApprovalsUnreadable => "project-approvals-unreadable",
            Self::ProjectDictionariesLeftOut => "project-dictionaries-left-out",
            Self::ProjectIndexFailed => "project-index-failed",
            Self::LogUnwritable => "log-unwritable",
            Self::LearningSaveFailed => "learning-save-failed",
            Self::LearningJournalSkipped => "learning-journal-skipped",
            Self::LearningStoreTrimmed => "learning-store-trimmed",
            Self::LearningStoreFull => "learning-store-full",
            Self::FatalAlreadyRunning => "fatal-already-running",
            Self::FatalSocketDirectory => "fatal-socket-directory",
            Self::FatalConfiguration => "fatal-configuration",
            Self::FatalWorkerStart => "fatal-worker-start",
            Self::FatalListener => "fatal-listener",
            Self::FatalThread => "fatal-thread",
            Self::FatalWorkerRestart => "fatal-worker-restart",
            Self::FatalLearningFlush => "fatal-learning-flush",
            Self::FatalListenerLost => "fatal-listener-lost",
            Self::FatalRepeatedPanic => "fatal-repeated-panic",
            Self::FatalEngineStalled => "fatal-engine-stalled",
            Self::WatchStarted => "watch-started",
            Self::WatchStopped => "watch-stopped",
            Self::EngineExited => "engine-exited",
            Self::EngineRestarted => "engine-restarted",
            Self::EngineLaunchFailed => "engine-launch-failed",
            Self::FrontendPanicked => "frontend-panicked",
            Self::EngineUnresponsive => "engine-unresponsive",
        }
    }
}

/// The threads this project names. Any other thread is `Other`: a name set
/// elsewhere is not written to the log.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Thread {
    Main,
    Connection,
    Listener,
    WorkerTransport,
    SentenceSearch,
    Diagnostics,
    Other,
}
impl Thread {
    pub const CONNECTION: &'static str = "kanade-connection";
    pub const LISTENER: &'static str = "kanade-listener";
    pub const WORKER_TRANSPORT: &'static str = "mozc-transport";
    pub const SENTENCE_SEARCH: &'static str = "kanade-sentence-search";
    const DIAGNOSTICS: &'static str = "kanade-diagnostics";

    fn current() -> Self {
        match std::thread::current().name() {
            Some("main") => Self::Main,
            Some(Self::CONNECTION) => Self::Connection,
            Some(Self::LISTENER) => Self::Listener,
            Some(Self::WORKER_TRANSPORT) => Self::WorkerTransport,
            Some(Self::SENTENCE_SEARCH) => Self::SentenceSearch,
            Some(Self::DIAGNOSTICS) => Self::Diagnostics,
            _ => Self::Other,
        }
    }
    fn code(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Connection => "connection",
            Self::Listener => "listener",
            Self::WorkerTransport => "worker-transport",
            Self::SentenceSearch => "sentence-search",
            Self::Diagnostics => "diagnostics",
            Self::Other => "other",
        }
    }
}

const SITE_BYTES: usize = 56;
/// Where a panic started: the thread, and the source file and line that the
/// compiler recorded. Built only from `std::panic::Location`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Site {
    thread: Thread,
    file: [u8; SITE_BYTES],
    length: u8,
    line: u32,
}
impl Site {
    fn new(thread: Thread, location: &std::panic::Location<'_>) -> Self {
        let (file, length) = source_name(location.file());
        Self {
            thread,
            file,
            length,
            line: location.line(),
        }
    }
    fn file(&self) -> &str {
        // Only ASCII is stored.
        std::str::from_utf8(&self.file[..usize::from(self.length)]).unwrap_or("")
    }
}
/// Reduces a source path to its crate directory and the path inside that
/// crate. A dependency is compiled from an absolute path on the build
/// machine; nothing before its crate directory is kept. No allocation: this
/// runs inside the panic hook.
fn source_name(path: &str) -> ([u8; SITE_BYTES], u8) {
    let bytes = path.as_bytes();
    let separator = |byte: u8| byte == b'/' || byte == b'\\';
    // Component boundaries, counted from the end.
    let mut starts = [0usize; 8];
    let mut found = 0;
    let mut end = bytes.len();
    while found < starts.len() {
        let start = bytes[..end]
            .iter()
            .rposition(|&byte| separator(byte))
            .map_or(0, |index| index + 1);
        starts[found] = start;
        found += 1;
        if start == 0 {
            break;
        }
        end = start - 1;
    }
    // The crate directory is the component before the last `src`.
    let mut keep = 1;
    for index in 1..found {
        let component = &bytes[starts[index]..starts[index - 1] - 1];
        if component == b"src" && index + 1 < found {
            keep = index + 2;
            break;
        }
    }
    let mut begin = starts[keep.min(found) - 1];
    // A long path loses its leading components first.
    let mut kept = keep.min(found);
    while bytes.len() - begin > SITE_BYTES && kept > 1 {
        kept -= 1;
        begin = starts[kept - 1];
    }
    let mut name = [0u8; SITE_BYTES];
    let mut length = 0;
    for &byte in bytes[begin..].iter().take(SITE_BYTES) {
        name[length] = match byte {
            b'\\' => b'/',
            byte if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'-' | b'_') => {
                byte
            }
            _ => b'_',
        };
        length += 1;
    }
    (name, length as u8)
}

/// A step of saving the learning store.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SaveStep {
    /// Adding the change to the journal.
    Append,
    /// Replacing the whole snapshot.
    Snapshot,
    /// Keeping a journal that was not applied under another name, or
    /// removing that copy, before the store is written.
    SetAside,
    /// Waiting for the saves before it, which did not end. So many changes
    /// waited already that this one was dropped. Recorded when that begins,
    /// not for every change.
    Queue,
}
impl SaveStep {
    pub fn code(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Snapshot => "snapshot",
            Self::SetAside => "set-aside",
            Self::Queue => "queue",
        }
    }
}

/// A call to the conversion worker, or a step of starting it. Each has a
/// predefined name; nothing of what was asked or answered is kept.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    // Starting a worker and applying its input settings and privacy.
    VerifyArtifact,
    Spawn,
    Version,
    GetConfig,
    SyncBeforeConfig,
    SetConfig,
    SyncAfterConfig,
    SetRequest,
    // Calls to a running worker.
    CreateSession,
    DeleteSession,
    SendKey,
    /// Every key sent to rebuild a held reading.
    Restore,
    SelectCandidate,
    Submit,
    DeleteCandidateFromHistory,
    ResetContext,
    Revert,
    AddHistory,
    Sync,
    Reload,
    ClearHistory,
    ClearPrediction,
    DictionaryControl,
    Shutdown,
    // The inference worker: the greeting that names its protocol and
    // runtime, loading the model, and what a loaded worker is asked for.
    Greeting,
    Load,
    Score,
    Search,
    Tokenize,
}
impl Step {
    pub fn code(self) -> &'static str {
        match self {
            Self::VerifyArtifact => "verify-artifact",
            Self::Spawn => "spawn",
            Self::Version => "version",
            Self::GetConfig => "get-config",
            Self::SyncBeforeConfig => "sync-before-config",
            Self::SetConfig => "set-config",
            Self::SyncAfterConfig => "sync-after-config",
            Self::SetRequest => "set-request",
            Self::CreateSession => "create-session",
            Self::DeleteSession => "delete-session",
            Self::SendKey => "send-key",
            Self::Restore => "restore",
            Self::SelectCandidate => "select-candidate",
            Self::Submit => "submit",
            Self::DeleteCandidateFromHistory => "delete-candidate-from-history",
            Self::ResetContext => "reset-context",
            Self::Revert => "revert",
            Self::AddHistory => "add-history",
            Self::Sync => "sync",
            Self::Reload => "reload",
            Self::ClearHistory => "clear-history",
            Self::ClearPrediction => "clear-prediction",
            Self::DictionaryControl => "dictionary-control",
            Self::Shutdown => "shutdown",
            Self::Greeting => "greeting",
            Self::Load => "load",
            Self::Score => "score",
            Self::Search => "search",
            Self::Tokenize => "tokenize",
        }
    }
}

/// How a step with the worker ended when it did not succeed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// The time allowed was used up before the request could be handed over.
    Expired,
    /// The time allowed ended with the step unfinished. For a call, the
    /// request had been handed over and no reply arrived.
    TimedOut,
    /// Writing the request to the worker's pipe failed.
    WriteIo,
    /// Reading the reply from the worker's pipe failed.
    ReadIo,
    /// The worker closed its pipe instead of replying: it has ended.
    ReadEof,
    /// The thread that carries requests ended without a result for this one.
    ReplyDisconnected,
    /// That thread was gone before the request could be handed over.
    SubmitDisconnected,
    /// An earlier request was still waiting to be taken. Calls are made one
    /// at a time, so this is a defect and not a load condition.
    SubmitFull,
    /// The reply could not be read as one, or reported a failure.
    InvalidReply,
    /// The artifact, or the version the worker reported, is not the locked one.
    Mismatch,
    /// A file or a process could not be read, created or started.
    Io,
    /// Another process holds the lock of the worker's profile.
    ProfileLocked,
    /// The reply arrived within the time allowed. Recorded only for a call
    /// that took long; see `Event::WorkerCallSlow`.
    Answered,
    /// The inference worker answered, and refused what it was asked.
    Refused(Refusal),
}
/// The fixed reason an inference worker gave for refusing a request. Each is
/// one value of its protocol; none carries anything of the request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    Malformed,
    NotLoaded,
    ModelUnreadable,
    /// The runtime did not load the file. For the registered file, whose
    /// digest was checked just before, this is how a runtime answers that
    /// could not get memory, where such a request does not end the worker.
    ModelRejected,
    TooLong,
    Deadline,
    Decode,
    Tokenizer,
    Internal,
    AlreadyLoaded,
    ModelChanged,
    UnknownModel,
    ProfileMismatch,
    Reserved,
}
impl Refusal {
    pub const ALL: [Self; 14] = [
        Self::Malformed,
        Self::NotLoaded,
        Self::ModelUnreadable,
        Self::ModelRejected,
        Self::TooLong,
        Self::Deadline,
        Self::Decode,
        Self::Tokenizer,
        Self::Internal,
        Self::AlreadyLoaded,
        Self::ModelChanged,
        Self::UnknownModel,
        Self::ProfileMismatch,
        Self::Reserved,
    ];
    fn code(self) -> &'static str {
        match self {
            Self::Malformed => "refused-malformed",
            Self::NotLoaded => "refused-not-loaded",
            Self::ModelUnreadable => "refused-model-unreadable",
            Self::ModelRejected => "refused-model-rejected",
            Self::TooLong => "refused-too-long",
            Self::Deadline => "refused-deadline",
            Self::Decode => "refused-decode",
            Self::Tokenizer => "refused-tokenizer",
            Self::Internal => "refused-internal",
            Self::AlreadyLoaded => "refused-already-loaded",
            Self::ModelChanged => "refused-model-changed",
            Self::UnknownModel => "refused-unknown-model",
            Self::ProfileMismatch => "refused-profile-mismatch",
            Self::Reserved => "refused-reserved",
        }
    }
}
impl Outcome {
    pub fn code(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::TimedOut => "timed-out",
            Self::WriteIo => "write-io",
            Self::ReadIo => "read-io",
            Self::ReadEof => "read-eof",
            Self::ReplyDisconnected => "reply-disconnected",
            Self::SubmitDisconnected => "submit-disconnected",
            Self::SubmitFull => "submit-full",
            Self::InvalidReply => "invalid-reply",
            Self::Mismatch => "mismatch",
            Self::Io => "io",
            Self::ProfileLocked => "profile-locked",
            Self::Answered => "answered",
            Self::Refused(refusal) => refusal.code(),
        }
    }
}

/// Why a file or a folder could not be used. Only the kind of an error is
/// kept: the error itself can name a path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reason {
    /// Another program has it open and does not share it. That is soon over
    /// and says nothing about what the file holds.
    InUse,
    PermissionDenied,
    StorageFull,
    NotFound,
    /// It was read, and what it holds is not what this version reads.
    InvalidContents,
    /// Something else is there in its place.
    Replaced,
    Other,
}
impl Reason {
    pub const ALL: [Self; 7] = [
        Self::InUse,
        Self::PermissionDenied,
        Self::StorageFull,
        Self::NotFound,
        Self::InvalidContents,
        Self::Replaced,
        Self::Other,
    ];
    pub fn of(error: &io::Error) -> Self {
        // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION have no kind.
        if cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)) {
            return Self::InUse;
        }
        match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::ResourceBusy => Self::InUse,
            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
                Self::PermissionDenied
            }
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::StorageFull,
            io::ErrorKind::NotFound => Self::NotFound,
            // What was read is judged by this project and not by the system.
            io::ErrorKind::InvalidData if error.raw_os_error().is_none() => Self::InvalidContents,
            _ => Self::Other,
        }
    }
    pub fn code(self) -> &'static str {
        match self {
            Self::InUse => "in-use",
            Self::PermissionDenied => "permission-denied",
            Self::StorageFull => "storage-full",
            Self::NotFound => "not-found",
            Self::InvalidContents => "invalid-contents",
            Self::Replaced => "replaced",
            Self::Other => "other",
        }
    }
}
/// A file of the data directory that the engine reads when it starts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StoredFile {
    Settings,
    /// The learning records as they were last written as a whole.
    Learning,
    /// The changes to the learning records since then.
    LearningJournal,
    /// The words that the user registered.
    UserDictionary,
}
impl StoredFile {
    pub const ALL: [Self; 4] = [
        Self::Settings,
        Self::Learning,
        Self::LearningJournal,
        Self::UserDictionary,
    ];
    pub fn code(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Learning => "learning",
            Self::LearningJournal => "learning-journal",
            Self::UserDictionary => "user-dictionary",
        }
    }
}

/// Why a job that builds a project dictionary failed: what the status of the
/// job tells as its reason. None names a project, a folder or a file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IndexFailure {
    /// The cause has no name of its own.
    ApprovalOrIndexFailed,
    /// The same after an approval or a reading had been saved.
    IndexFailed,
    AnalysisLimitExceeded,
    UnreadableEntries,
    AnalysisIncomplete,
    OversizedSources,
    SyntaxErrors,
    TooManyIdentifiers,
    AnalyzerUnavailable,
    AnalyzerFailed,
    AnalysisTimedOut,
    AnalysisRejected,
    DirectoryUnavailable,
    DirectoryChanged,
}
impl IndexFailure {
    pub fn code(self) -> &'static str {
        match self {
            Self::ApprovalOrIndexFailed => "approval-or-index-failed",
            Self::IndexFailed => "index-failed",
            Self::AnalysisLimitExceeded => "analysis-limit-exceeded",
            Self::UnreadableEntries => "unreadable-entries",
            Self::AnalysisIncomplete => "analysis-incomplete",
            Self::OversizedSources => "oversized-sources",
            Self::SyntaxErrors => "syntax-errors",
            Self::TooManyIdentifiers => "too-many-identifiers",
            Self::AnalyzerUnavailable => "analyzer-unavailable",
            Self::AnalyzerFailed => "analyzer-failed",
            Self::AnalysisTimedOut => "analysis-timed-out",
            Self::AnalysisRejected => "analysis-rejected",
            Self::DirectoryUnavailable => "directory-unavailable",
            Self::DirectoryChanged => "directory-changed",
        }
    }
}

/// Only the protocol variant can supply this name. The payload never enters
/// the diagnostics queue.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RequestKind(&'static str);

impl crate::Request {
    pub fn diagnostic_kind(&self) -> RequestKind {
        use crate::request::Body;
        RequestKind(match &self.body {
            Some(Body::Hello(_)) => "hello",
            Some(Body::Key(_)) => "key",
            Some(Body::Select(_)) => "select",
            Some(Body::Ack(_)) => "ack",
            Some(Body::Reset(_)) => "reset",
            Some(Body::Close(_)) => "close",
            Some(Body::Manage(_)) => "manage",
            Some(Body::Poll(_)) => "poll",
            Some(Body::Restore(_)) => "restore",
            Some(Body::RuntimeStatus(_)) => "runtime-status",
            Some(Body::FrontendPanic(_)) => "frontend-panic",
            None => "missing",
        })
    }
}

/// What the thread that owns the engine does in one turn. A turn that does not
/// end is recorded by this name. Nothing of the request is kept.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Turn {
    /// From the start of the process until it accepts connections.
    Start,
    Open,
    Key,
    Select,
    Poll,
    Restore,
    Ack,
    Close,
    /// A change of settings or dictionaries, the calendar, and what is done
    /// while there is no request.
    Other,
}
impl Turn {
    /// In the order of their numbers.
    pub const ALL: [Self; 9] = [
        Self::Start,
        Self::Open,
        Self::Key,
        Self::Select,
        Self::Poll,
        Self::Restore,
        Self::Ack,
        Self::Close,
        Self::Other,
    ];
    fn code(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Open => "open",
            Self::Key => "key",
            Self::Select => "select",
            Self::Poll => "poll",
            Self::Restore => "restore",
            Self::Ack => "ack",
            Self::Close => "close",
            Self::Other => "other",
        }
    }
}

/// What an event may carry besides its name: numbers and predefined names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Detail {
    None,
    /// A process exit code.
    ExitCode(u32),
    Count(u32),
    Site(Site),
    Reason(Reason),
    /// Which stored file could not be read, and why.
    Unread {
        file: StoredFile,
        reason: Reason,
    },
    Rejected {
        request: RequestKind,
        code: crate::failure::Code,
    },
    /// A failed job that builds a project dictionary.
    Index {
        reason: IndexFailure,
        files: Option<u32>,
    },
    /// A call to the worker that returned no reply: which call, how it
    /// ended, how long the caller waited and how long it was allowed to wait.
    Call {
        step: Step,
        outcome: Outcome,
        elapsed_ms: u32,
        budget_ms: u32,
    },
    /// One attempt to make a worker ready, and how long all of it took.
    /// `failure` is the step it stopped at and why. `attempt` counts the
    /// replacements tried for one failed worker; the engine's first worker
    /// has none. `own_ms` holds the total verification time, the time within
    /// it spent opening the executable, and the time to create the process.
    /// None of these count against the worker's startup budget.
    Start {
        failure: Option<(Step, Outcome)>,
        elapsed_ms: u32,
        own_ms: Option<(u32, u32, u32)>,
        attempt: Option<u32>,
    },
    /// The step of saving the learning store that failed.
    Save(SaveStep),
    /// A line of the input DLL, from the fixed list of its files.
    Place(crate::frontend_panic::Place),
    /// A turn that did not end, and how long it was seen to go on.
    Stalled {
        turn: Turn,
        elapsed_ms: u32,
    },
}
impl Detail {
    pub fn stalled(turn: Turn, elapsed: Duration) -> Self {
        Self::Stalled {
            turn,
            elapsed_ms: milliseconds(elapsed),
        }
    }
    pub fn call(step: Step, outcome: Outcome, elapsed: Duration, budget: Duration) -> Self {
        Self::Call {
            step,
            outcome,
            elapsed_ms: milliseconds(elapsed),
            budget_ms: milliseconds(budget),
        }
    }
    pub fn start(
        failure: Option<(Step, Outcome)>,
        elapsed: Duration,
        attempt: Option<u32>,
    ) -> Self {
        Self::Start {
            failure,
            elapsed_ms: milliseconds(elapsed),
            own_ms: None,
            attempt,
        }
    }
    /// Adds to the record of a start what the engine itself took to read the
    /// artifact and to create the process. Any other record is left as it is.
    pub fn with_own_work(self, verify: Duration, verify_open: Duration, spawn: Duration) -> Self {
        match self {
            Self::Start {
                failure,
                elapsed_ms,
                attempt,
                ..
            } => Self::Start {
                failure,
                elapsed_ms,
                own_ms: Some((
                    milliseconds(verify),
                    milliseconds(verify_open),
                    milliseconds(spawn),
                )),
                attempt,
            },
            other => other,
        }
    }
    /// What two occurrences must share to be one run. A duration differs on
    /// every occurrence; compared, it would defeat the collapsing.
    fn run_key(self) -> Self {
        match self {
            Self::Call { step, outcome, .. } => Self::Call {
                step,
                outcome,
                elapsed_ms: 0,
                budget_ms: 0,
            },
            Self::Start {
                failure, attempt, ..
            } => Self::Start {
                failure,
                elapsed_ms: 0,
                own_ms: None,
                attempt,
            },
            other => other,
        }
    }
    fn elapsed_ms(self) -> u32 {
        match self {
            Self::Call { elapsed_ms, .. } | Self::Start { elapsed_ms, .. } => elapsed_ms,
            _ => 0,
        }
    }
}
fn milliseconds(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}
/// How a process ended, as the one number a record carries: its exit code,
/// or on Unix the number a shell gives for the signal that ended it.
pub fn exit_code(status: std::process::ExitStatus) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal as u32;
        }
    }
    // A Windows exit code is unsigned; a status value fills 32 bits.
    status.code().unwrap_or(-1) as u32
}

enum Message {
    Event(Event, Detail, u64),
    Flush(SyncSender<()>),
}
static QUEUE: OnceLock<SyncSender<Message>> = OnceLock::new();

const MAX_BYTES: u64 = 64 * 1024;
/// A repeated event is written again only after this many seconds.
const REPEAT_SECONDS: u64 = 60;

/// Starts the writer for this process. `directory` replaces the per-user log
/// location, which exists only on macOS; an isolated test or development
/// instance passes its own so it cannot write into the user's log. Later calls
/// change nothing.
pub fn start(component: Component, directory: Option<&Path>) {
    let Some(path) = location(component, directory) else {
        return;
    };
    QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Message>(64);
        let log = Log::new(component, path);
        let _ = std::thread::Builder::new()
            .name(Thread::DIAGNOSTICS.into())
            .spawn(move || write_events(log, rx));
        tx
    });
}
fn write_events(mut log: Log, queue: mpsc::Receiver<Message>) {
    let mut run = Run::default();
    let pid = std::process::id();
    for message in queue {
        let (lines, done) = match message {
            Message::Event(event, detail, at) => (run.accept(event, detail, at), None),
            Message::Flush(done) => (run.finish(), Some(done)),
        };
        for line in lines {
            log.write(&line, pid);
        }
        if let Some(done) = done {
            let _ = done.send(());
        }
    }
}
/// Queues an event without blocking. Safe on a key-handling thread.
pub fn record(event: Event) {
    record_with(event, Detail::None);
}
/// Queues an event with its number. Safe on a key-handling thread.
pub fn record_with(event: Event, detail: Detail) {
    if let Some(queue) = QUEUE.get() {
        let _ = queue.try_send(Message::Event(event, detail, now()));
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
/// Writes one event into `directory` before it returns. Nothing has to have
/// been started: the folder and the file are created for this record. Never
/// call this while handling a key.
pub fn record_now(component: Component, directory: &Path, event: Event) {
    write_now(component, directory, event, Detail::None);
}
/// Writes the thread and the source position of a panic in the same way, for
/// the panic hook of a program that ends with it. The message is not read.
///
/// Where a panic reaches a function that cannot unwind, such as a window
/// procedure, the runtime reports a second one from its own source. So only
/// the first of a thread is written: the one that began it.
pub fn record_panic_now(
    component: Component,
    directory: &Path,
    info: &std::panic::PanicHookInfo<'_>,
) {
    thread_local! {
        static RECORDED: Cell<bool> = const { Cell::new(false) };
    }
    if let Some(location) = info.location()
        && !RECORDED.replace(true)
    {
        let site = Site::new(Thread::current(), location);
        write_now(component, directory, Event::Panicked, Detail::Site(site));
    }
}
fn write_now(component: Component, directory: &Path, event: Event, detail: Detail) {
    let line = Line {
        at: now(),
        event,
        detail,
        repeated: 0,
    };
    if let Some(path) = location(component, Some(directory)) {
        Log::new(component, path).write(&line, std::process::id());
    }
}
/// Waits, up to `limit`, for queued events to reach the file. For process exit
/// only; never call this while handling a key.
pub fn flush(limit: Duration) {
    if let Some(queue) = QUEUE.get() {
        flush_queue(queue, limit);
    }
}
fn flush_queue(queue: &SyncSender<Message>, limit: Duration) {
    // Waiting for a slot and for the writer's reply share the exit budget.
    let started = Instant::now();
    let remaining = || limit.saturating_sub(started.elapsed());
    let (done, wait) = mpsc::sync_channel(1);
    let mut message = Message::Flush(done);
    while !remaining().is_zero() {
        match queue.try_send(message) {
            Ok(()) => {
                let _ = wait.recv_timeout(remaining());
                return;
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return,
            Err(mpsc::TrySendError::Full(retry)) => {
                message = retry;
                std::thread::sleep(remaining().min(Duration::from_millis(1)));
            }
        }
    }
}
/// Records every panic of this process by thread and source position, and
/// waits for the record to reach the file: a panic on the main thread ends
/// the process as soon as this returns. The message is not recorded and, in
/// a release build, not printed either.
pub fn record_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(location) = info.location() {
            record_with(
                Event::Panicked,
                Detail::Site(Site::new(Thread::current(), location)),
            );
            flush(Duration::from_millis(500));
        }
        // A development build keeps the usual report on standard error.
        if cfg!(debug_assertions) {
            previous(info);
        }
    }));
}

impl Component {
    fn file(self) -> &'static str {
        match self {
            Self::Engine => "engine-events.log",
            Self::InputMethod => "input-events.log",
            Self::Settings => "settings-events.log",
        }
    }
}
/// The folder of the macOS input method's own log.
#[cfg(target_os = "macos")]
fn user_logs() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join("Library/Logs/Kanade"))
}
#[cfg(not(target_os = "macos"))]
fn user_logs() -> Option<PathBuf> {
    None
}
fn location(component: Component, directory: Option<&Path>) -> Option<PathBuf> {
    let directory = directory.map(Path::to_owned).or_else(user_logs)?;
    // Where this fails now, it is tried again with every record.
    let _ = create_directory(&directory);
    Some(directory.join(component.file()))
}
/// Creates the folder of a log, for this user only.
fn create_directory(directory: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)
}
/// Creates a folder that only this user can use, or checks that the one there
/// is such a folder. Another user may have made one of this name, or a link.
fn private_directory(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        create_directory(directory.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        crate::unix::secure_directory(directory)
    }
    #[cfg(windows)]
    crate::windows::private_directory(directory)
}

/// A file that takes records.
struct Place {
    file: PathBuf,
    /// The folders it is in that are made for it, the outer one first. Empty
    /// for the folder that the process was given: that one is the user's.
    private: Vec<PathBuf>,
}
impl Place {
    fn append(&self, line: &str) -> io::Result<()> {
        if self.private.is_empty() {
            return append(&self.file, line);
        }
        for folder in &self.private {
            private_directory(folder)?;
        }
        write_line(&self.file, line)
    }
}
/// Where the records of `directory` go while its own file takes none, in the
/// order they are tried: a folder of this user that nothing empties, then one
/// among the temporary files. Each directory has its own in both, so that an
/// engine with its own data directory never writes among the records of the
/// installed one. The name holds a hash and does not tell the path.
fn alternatives(component: Component, directory: &Path) -> Vec<Place> {
    let directory = std::path::absolute(directory).unwrap_or_else(|_| directory.to_owned());
    let own = crate::fingerprint(directory.as_os_str().as_encoded_bytes());
    let own = format!("{own:016x}");
    let mut folders = vec![];
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let all = PathBuf::from(local).join("kanade-ime-logs");
        folders.push(vec![all.clone(), all.join(&own)]);
    }
    if let Some(logs) = user_logs() {
        folders.push(vec![logs.join(&own)]);
    }
    folders.push(vec![
        std::env::temp_dir().join(format!("kanade-ime-logs-{own}")),
    ]);
    folders
        .into_iter()
        .filter_map(|private| {
            let file = private.last()?.join(component.file());
            Some(Place { file, private })
        })
        .collect()
}
/// The file that holds records because the one in `directory` did not take
/// them, if there is one. For the settings application, which can then say
/// where to look.
pub fn alternative_log(component: Component, directory: &Path) -> Option<PathBuf> {
    alternatives(component, directory)
        .into_iter()
        .map(|place| place.file)
        .find(|file| file.is_file())
}
/// The records of this process.
struct Log {
    places: Vec<Place>,
    /// The place that took the last record.
    at: usize,
}
impl Log {
    fn new(component: Component, file: PathBuf) -> Self {
        let others = file.parent().map(|folder| alternatives(component, folder));
        let own = Place {
            file,
            private: vec![],
        };
        Self {
            places: std::iter::once(own)
                .chain(others.into_iter().flatten())
                .collect(),
            at: 0,
        }
    }
    /// Writes a record to the first place that takes it. Whether one does is
    /// known only once its file was opened and written. Every record is first
    /// offered to the process's own file: those of an engine and of its
    /// supervisor, which outlives it, stay together that way and return there
    /// as soon as they can.
    fn write(&mut self, line: &Line, pid: u32) {
        let mut refused = None;
        for (index, place) in self.places.iter().enumerate() {
            // The first record of a place says why it is not where it belongs.
            let moved = refused.filter(|_| index != self.at).map(|reason| Line {
                at: line.at,
                event: Event::LogUnwritable,
                detail: Detail::Reason(reason),
                repeated: 0,
            });
            let text: String = moved
                .iter()
                .chain([line])
                .map(|line| line.format(pid))
                .collect();
            match place.append(&text) {
                Ok(()) => {
                    self.at = index;
                    return;
                }
                Err(error) => {
                    refused.get_or_insert(Reason::of(&error));
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Line {
    at: u64,
    event: Event,
    detail: Detail,
    repeated: u32,
}
impl Line {
    fn format(&self, pid: u32) -> String {
        use std::fmt::Write;
        let mut line = format!("{} pid={pid} {}", self.at, self.event.code());
        let _ = match self.detail {
            Detail::None => Ok(()),
            // Small codes are a program's own; large ones are system status
            // values, which are documented in hexadecimal.
            Detail::ExitCode(code) if code < 0x1_0000 => write!(line, " code={code}"),
            Detail::ExitCode(code) => write!(line, " code={code:#010x}"),
            Detail::Count(count) => write!(line, " count={count}"),
            Detail::Reason(reason) => write!(line, " reason={}", reason.code()),
            Detail::Unread { file, reason } => {
                write!(line, " file={} reason={}", file.code(), reason.code())
            }
            Detail::Rejected { request, code } => write!(
                line,
                " request={} code={}",
                request.0,
                code.as_str_name().to_ascii_lowercase()
            ),
            Detail::Index { reason, files } => {
                let _ = write!(line, " reason={}", reason.code());
                files.map_or(Ok(()), |files| write!(line, " files={files}"))
            }
            Detail::Site(site) => write!(
                line,
                " thread={} at={}:{}",
                site.thread.code(),
                site.file(),
                site.line
            ),
            Detail::Call {
                step,
                outcome,
                elapsed_ms,
                budget_ms,
            } => write!(
                line,
                " call={} result={} elapsed_ms={elapsed_ms} budget_ms={budget_ms}",
                step.code(),
                outcome.code()
            ),
            Detail::Start {
                failure,
                elapsed_ms,
                own_ms,
                attempt,
            } => {
                if let Some((step, outcome)) = failure {
                    let _ = write!(line, " stage={} result={}", step.code(), outcome.code());
                }
                let _ = write!(line, " elapsed_ms={elapsed_ms}");
                if let Some((verify, verify_open, spawn)) = own_ms {
                    let _ = write!(
                        line,
                        " verify_ms={verify} verify_open_ms={verify_open} spawn_ms={spawn}"
                    );
                }
                attempt.map_or(Ok(()), |attempt| write!(line, " attempt={attempt}"))
            }
            Detail::Save(step) => write!(line, " stage={}", step.code()),
            Detail::Place(place) => write!(line, " at={}:{}", place.file(), place.line()),
            Detail::Stalled { turn, elapsed_ms } => {
                write!(line, " turn={} elapsed_ms={elapsed_ms}", turn.code())
            }
        };
        if self.repeated != 0 {
            let _ = write!(line, " repeated={}", self.repeated);
        }
        line.push('\n');
        line
    }
}
/// Collapses consecutive occurrences of one event with one detail. Durations
/// are not compared. The line that stands for the collapsed occurrences
/// carries the longest of theirs.
#[derive(Default)]
struct Run {
    last: Option<(Event, Detail, u64)>,
    suppressed: u32,
    latest: u64,
    /// The suppressed occurrence that took longest.
    longest: Option<Detail>,
}
impl Run {
    fn accept(&mut self, event: Event, detail: Detail, at: u64) -> Vec<Line> {
        if let Some((last, last_detail, written)) = self.last
            && last == event
            && last_detail.run_key() == detail.run_key()
            && at.saturating_sub(written) < REPEAT_SECONDS
        {
            self.suppressed = self.suppressed.saturating_add(1);
            self.latest = at;
            if self
                .longest
                .is_none_or(|longest| longest.elapsed_ms() < detail.elapsed_ms())
            {
                self.longest = Some(detail);
            }
            return vec![];
        }
        let mut lines = self.finish();
        lines.push(Line {
            at,
            event,
            detail,
            repeated: 0,
        });
        self.last = Some((event, detail, at));
        lines
    }
    fn finish(&mut self) -> Vec<Line> {
        let repeated = std::mem::take(&mut self.suppressed);
        match (self.last, self.longest.take()) {
            (Some((event, _, _)), Some(detail)) if repeated > 0 => vec![Line {
                at: self.latest,
                event,
                detail,
                repeated,
            }],
            _ => vec![],
        }
    }
}

fn append(path: &Path, line: &str) -> io::Result<()> {
    match write_line(path, line) {
        // The folder was removed while this process ran, by a clean-up or by
        // hand. A supervisor lives until its user signs out; without this
        // nothing it records afterwards would be kept.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            create_directory(path.parent().ok_or(error)?)?;
            write_line(path, line)
        }
        written => written,
    }
}
fn write_line(path: &Path, line: &str) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut options = std::fs::OpenOptions::new();
    // Windows append-only handles cannot truncate a full log. The exclusive
    // lock protects both rollover and the seek/write pair from other writers.
    options.create(true).truncate(false).write(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // The engine and its supervisor share this file. Another writer holds the
    // lock for one line, and another program may have the file open for a
    // moment; this runs on the writer thread, never on a key.
    let mut attempts = 0;
    let mut file = loop {
        let busy = match options.open(path) {
            Ok(file) if file.try_lock().is_ok() => break file,
            Ok(_) => io::ErrorKind::WouldBlock.into(),
            Err(error) if Reason::of(&error) == Reason::InUse => error,
            Err(error) => return Err(error),
        };
        attempts += 1;
        if attempts == 50 {
            return Err(busy);
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let room = MAX_BYTES
        .checked_sub(line.len() as u64)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut end = file.seek(SeekFrom::End(0))?;
    if end > room {
        // Keep up to half the log. Read one extra byte so a line starting
        // exactly at the cutoff survives. Discard any unfinished last line.
        let size = room.min(MAX_BYTES / 2) as usize + 1;
        let mut tail = vec![0; size];
        file.seek(SeekFrom::End(-(size as i64)))?;
        file.read_exact(&mut tail)?;
        let first = tail.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
        let last = tail.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        file.rewind()?;
        file.write_all(&tail[first..last])?;
        end = (last - first) as u64;
        file.set_len(end)?;
    }
    file.write_all(line.as_bytes()).inspect_err(|_| {
        // A record that did not fit on the disk is not left there in part:
        // the next one would continue its line.
        let _ = file.set_len(end);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn line(at: u64, event: Event, repeated: u32) -> Line {
        Line {
            at,
            event,
            detail: Detail::None,
            repeated,
        }
    }
    #[test]
    fn a_run_of_one_event_is_one_line_and_one_count() {
        let mut run = Run::default();
        assert_eq!(
            run.accept(Event::ConnectFailed, Detail::None, 100),
            [line(100, Event::ConnectFailed, 0)]
        );
        for at in 100..130 {
            assert!(
                run.accept(Event::ConnectFailed, Detail::None, at)
                    .is_empty()
            );
        }
        assert_eq!(
            run.accept(Event::Reconnected, Detail::None, 131),
            [
                line(129, Event::ConnectFailed, 30),
                line(131, Event::Reconnected, 0)
            ]
        );
        assert!(run.finish().is_empty());
    }
    #[test]
    fn a_long_run_is_written_again_after_the_repeat_interval() {
        let mut run = Run::default();
        run.accept(Event::ExchangeTimedOut, Detail::None, 0);
        assert!(
            run.accept(Event::ExchangeTimedOut, Detail::None, 59)
                .is_empty()
        );
        assert_eq!(
            run.accept(Event::ExchangeTimedOut, Detail::None, 60),
            [
                line(59, Event::ExchangeTimedOut, 1),
                line(60, Event::ExchangeTimedOut, 0)
            ]
        );
    }
    #[test]
    fn one_event_with_different_numbers_is_not_one_run() {
        let mut run = Run::default();
        // Each exit and each restart keeps its own code and count.
        for (at, code) in [(10, 101), (11, 101), (12, 1)] {
            let lines = run.accept(Event::EngineExited, Detail::ExitCode(code), at);
            assert_eq!(lines.is_empty(), at == 11);
        }
        assert_eq!(
            run.accept(Event::EngineRestarted, Detail::Count(1), 13)
                .len(),
            1
        );
        assert_eq!(
            run.accept(Event::EngineRestarted, Detail::Count(2), 13)
                .len(),
            1
        );
    }
    #[test]
    fn a_rejected_request_keeps_only_its_kind_and_failure_code() {
        use crate::{Context, Key, KeyRequest, Request, SpecialKey, failure::Code, request::Body};

        let request = Request {
            body: Some(Body::Key(KeyRequest {
                key: Some(Key {
                    text: "ひみつ".into(),
                    special: SpecialKey::Enter as i32,
                    modifiers: crate::MOD_CONTROL,
                    ..Default::default()
                }),
                context: Some(Context {
                    app: "example-editor".into(),
                    preceding_text: "文書の内容".into(),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        };
        let event = Event::RequestRejected;
        let rejected = |request, code| Detail::Rejected { request, code };
        let key = rejected(request.diagnostic_kind(), Code::Unavailable);
        let mut run = Run::default();
        let lines = run.accept(event, key, 10);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0].format(42),
            "10 pid=42 request-rejected request=key code=unavailable\n"
        );
        for at in [11, 12] {
            assert!(run.accept(event, key, at).is_empty());
        }
        let ack = Request {
            body: Some(Body::Ack(crate::Ack::default())),
        };
        let lines = run.accept(
            event,
            rejected(ack.diagnostic_kind(), Code::Unavailable),
            13,
        );
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0].format(42),
            "12 pid=42 request-rejected request=key code=unavailable repeated=2\n"
        );
        assert_eq!(
            lines[1].format(42),
            "13 pid=42 request-rejected request=ack code=unavailable\n"
        );
        let lines = run.accept(event, rejected(ack.diagnostic_kind(), Code::Stale), 14);
        assert_eq!(
            lines[0].format(42),
            "14 pid=42 request-rejected request=ack code=stale\n"
        );
    }
    #[test]
    fn lines_hold_only_time_process_and_a_predefined_name() {
        let line = line(7, Event::FatalWorkerRestart, 2);
        assert_eq!(
            line.format(42),
            "7 pid=42 fatal-worker-restart repeated=2\n"
        );
        let path = std::env::temp_dir().join(format!("kanade-events-{}", std::process::id()));
        std::fs::write(&path, vec![b'x'; MAX_BYTES as usize]).unwrap();
        append(&path, &line.format(42)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "7 pid=42 fatal-worker-restart repeated=2\n"
        );
        append(&path, &line.format(42)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "7 pid=42 fatal-worker-restart repeated=2\n".repeat(2)
        );
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn rollover_keeps_whole_lines_and_the_reason_for_the_next_exit_code() {
        let path = std::env::temp_dir().join(format!("kanade-rollover-{}", std::process::id()));
        let old = line(1, Event::EngineStarted, 0).format(42);
        let size = MAX_BYTES as usize - 1;
        let mut initial = old.repeat(size / old.len());
        initial.insert_str(0, &"0".repeat(size % old.len()));
        std::fs::write(&path, initial).unwrap();

        let reason = line(2, Event::FatalWorkerRestart, 0).format(42);
        let mut exit = line(3, Event::EngineExited, 0);
        exit.detail = Detail::ExitCode(1);
        append(&path, &reason).unwrap();
        let after_reason = std::fs::metadata(&path).unwrap().len();
        append(&path, &exit.format(43)).unwrap();
        let log = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let retained = log
            .strip_suffix(&format!("{reason}{}", exit.format(43)))
            .unwrap();
        assert_eq!(retained, old.repeat(MAX_BYTES as usize / 2 / old.len()));
        assert!(after_reason <= MAX_BYTES && log.len() as u64 <= MAX_BYTES);
    }
    #[test]
    fn rollover_keeps_a_line_at_the_cutoff_and_discards_an_unfinished_tail() {
        let path = std::env::temp_dir().join(format!("kanade-tail-{}", std::process::id()));
        let kept = line(1, Event::FatalWorkerRestart, 0).format(42);
        let mut old = vec![b'x'; MAX_BYTES as usize / 2 - 1];
        old.push(b'\n');
        old.extend_from_slice(kept.as_bytes());
        old.resize(MAX_BYTES as usize, b'x');
        std::fs::write(&path, old).unwrap();
        let next = line(2, Event::EngineStarted, 0).format(43);
        append(&path, &next).unwrap();
        let log = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(log, kept + &next);
    }
    #[test]
    fn a_record_after_the_folder_was_removed_is_kept() {
        let folder = std::env::temp_dir().join(format!("kanade-log-folder-{}", std::process::id()));
        let path = location(Component::Engine, Some(&folder)).unwrap();
        let started = line(1, Event::EngineStarted, 0).format(42);
        append(&path, &started).unwrap();
        // Only the file: it is created again, as before.
        std::fs::remove_file(&path).unwrap();
        append(&path, &started).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), started);
        // The whole folder, while the process that writes lives on. The
        // record that follows is the one somebody will look for.
        std::fs::remove_dir_all(&folder).unwrap();
        let mut exited = line(2, Event::EngineExited, 0);
        exited.detail = Detail::ExitCode(1);
        append(&path, &exited.format(43)).unwrap();
        let log = std::fs::read_to_string(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "only this user may use the folder");
        }
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(log, "2 pid=43 engine-exited code=1\n");
    }
    /// Places in folders under `root`. Only the first is not made for the log.
    fn places(root: &Path, folders: &[&str]) -> Log {
        let places = folders.iter().enumerate().map(|(index, folder)| {
            let folder = root.join(folder);
            Place {
                file: folder.join("engine-events.log"),
                private: if index == 0 { vec![] } else { vec![folder] },
            }
        });
        Log {
            places: places.collect(),
            at: 0,
        }
    }
    #[test]
    fn a_record_its_own_file_does_not_take_goes_elsewhere_and_says_why() {
        let root = std::env::temp_dir().join(format!("kanade-places-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        // Files where folders are needed: nothing can be made in the first
        // place, and the second is not what this process would have made.
        for taken in ["data", "second"] {
            std::fs::write(root.join(taken), "").unwrap();
        }
        let mut log = places(&root, &["data/logs", "second", "third"]);
        let mut fatal = line(1, Event::FatalConfiguration, 0);
        fatal.detail = Detail::Reason(Reason::PermissionDenied);
        log.write(&fatal, 42);
        log.write(&line(2, Event::EngineStopped, 0), 42);
        let read = |folder: &str| std::fs::read_to_string(root.join(folder)).unwrap();
        let elsewhere = "1 pid=42 log-unwritable reason=other\n\
                         1 pid=42 fatal-configuration reason=permission-denied\n\
                         2 pid=42 engine-stopped\n";
        assert_eq!(read("third/engine-events.log"), elsewhere);
        assert_eq!(read("second"), "");
        // The process's own folder can be made now, and has the records again.
        std::fs::remove_file(root.join("data")).unwrap();
        log.write(&line(3, Event::EngineStarted, 0), 42);
        assert_eq!(
            read("data/logs/engine-events.log"),
            "3 pid=42 engine-started\n"
        );
        assert_eq!(read("third/engine-events.log"), elsewhere);
        std::fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn a_log_that_became_read_only_is_left_as_it_is_and_continued_elsewhere() {
        // Nothing is denied to this user.
        #[cfg(unix)]
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let root = std::env::temp_dir().join(format!("kanade-read-only-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let mut log = places(&root, &["logs", "second"]);
        log.write(&line(1, Event::EngineStarted, 0), 42);
        let own = root.join("logs/engine-events.log");
        let set_read_only = |value| {
            let mut permissions = std::fs::metadata(&own).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(value);
            std::fs::set_permissions(&own, permissions).unwrap();
        };
        set_read_only(true);
        for at in [2, 3] {
            log.write(&line(at, Event::SyncFailed, 0), 42);
        }
        set_read_only(false);
        log.write(&line(4, Event::EngineStopped, 0), 42);
        assert_eq!(
            std::fs::read_to_string(&own).unwrap(),
            "1 pid=42 engine-started\n4 pid=42 engine-stopped\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("second/engine-events.log")).unwrap(),
            "2 pid=42 log-unwritable reason=permission-denied\n\
             2 pid=42 sync-failed\n\
             3 pid=42 sync-failed\n"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn each_directory_has_alternatives_of_its_own_that_do_not_tell_its_path() {
        let files = |directory: &str| {
            let places = alternatives(Component::Engine, Path::new(directory));
            let files = places.into_iter().map(|place| place.file);
            files.collect::<Vec<_>>()
        };
        let installed = files("installed-data/logs");
        // The folder for temporary files is the last resort.
        let temporary = installed.last().unwrap();
        assert!(temporary.starts_with(std::env::temp_dir()), "{temporary:?}");
        #[cfg(any(windows, target_os = "macos"))]
        assert_eq!(installed.len(), 2);
        #[cfg(windows)]
        {
            let local = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
            let kept = installed[0].strip_prefix(local.join("kanade-ime-logs"));
            assert_eq!(kept.unwrap().components().count(), 2);
        }
        #[cfg(target_os = "macos")]
        assert!(installed[0].starts_with(user_logs().unwrap()));
        // The supervisor and its engine find the same ones.
        assert_eq!(files("installed-data/logs"), installed);
        for (own, other) in installed.iter().zip(files("isolated-data/logs")) {
            assert_ne!(*own, other);
            assert!(!own.to_string_lossy().contains("installed-data"));
            assert!(own.ends_with("engine-events.log"));
        }
    }
    #[test]
    fn a_reason_is_the_kind_of_an_error_and_nothing_else_of_it() {
        for (kind, reason) in [
            (io::ErrorKind::PermissionDenied, "permission-denied"),
            (io::ErrorKind::ReadOnlyFilesystem, "permission-denied"),
            (io::ErrorKind::StorageFull, "storage-full"),
            (io::ErrorKind::NotFound, "not-found"),
            (io::ErrorKind::WouldBlock, "in-use"),
            (io::ErrorKind::InvalidData, "invalid-contents"),
            (io::ErrorKind::InvalidInput, "other"),
        ] {
            let error = io::Error::new(kind, "C:\\example\\ひみつ.json");
            assert_eq!(Reason::of(&error).code(), reason);
        }
        #[cfg(windows)]
        for (code, reason) in [
            (2, "not-found"),
            (3, "not-found"),
            (5, "permission-denied"),
            (19, "permission-denied"),
            (32, "in-use"),
            (33, "in-use"),
            (112, "storage-full"),
            (1450, "other"),
        ] {
            let error = io::Error::from_raw_os_error(code);
            assert_eq!(Reason::of(&error).code(), reason, "{code}");
        }
    }
    #[cfg(unix)]
    #[test]
    fn a_folder_that_others_may_use_and_a_link_take_no_records() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = std::env::temp_dir().join(format!("kanade-private-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let mode = |folder: &Path| {
            let metadata = std::fs::symlink_metadata(folder).unwrap();
            metadata.permissions().mode() & 0o777
        };
        let own = root.join("own");
        private_directory(&own).unwrap();
        assert_eq!(mode(&own), 0o700);
        private_directory(&own).unwrap();
        let link = root.join("link");
        symlink(&own, &link).unwrap();
        let open = root.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        for refused in [&link, &open] {
            let error = private_directory(refused).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{refused:?}");
        }
        assert_eq!(mode(&open), 0o755);
        std::fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn exit_waits_for_room_in_a_full_queue_and_for_the_writer() {
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("kanade-flush-{pid}"));
        let (queue, writer) = mpsc::sync_channel(2);
        // Only a flush writes the count of the repeated event.
        for at in 1..=2 {
            queue
                .try_send(Message::Event(Event::FatalWorkerRestart, Detail::None, at))
                .unwrap();
        }
        let (finished, wait) = mpsc::channel();
        let log = path.clone();
        let exiting = std::thread::spawn(move || {
            flush_queue(&queue, Duration::from_secs(5));
            finished.send(std::fs::read_to_string(log)).unwrap();
        });
        assert!(matches!(
            wait.recv_timeout(Duration::from_millis(30)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        let own = Place {
            file: path.clone(),
            private: vec![],
        };
        let log = Log {
            places: vec![own],
            at: 0,
        };
        write_events(log, writer);
        exiting.join().unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            wait.recv().unwrap().unwrap(),
            format!(
                "1 pid={pid} fatal-worker-restart\n2 pid={pid} fatal-worker-restart repeated=1\n"
            )
        );
    }
    #[test]
    fn a_learning_store_that_was_not_saved_is_written_with_the_step() {
        for (step, name) in [
            (SaveStep::Append, "append"),
            (SaveStep::Snapshot, "snapshot"),
            (SaveStep::SetAside, "set-aside"),
            (SaveStep::Queue, "queue"),
        ] {
            let line = Line {
                at: 7,
                event: Event::LearningSaveFailed,
                detail: Detail::Save(step),
                repeated: 0,
            };
            assert_eq!(
                line.format(42),
                format!("7 pid=42 learning-save-failed stage={name}\n")
            );
        }
    }
    #[test]
    fn exit_gives_up_when_a_full_queue_stays_full() {
        let (queue, _writer) = mpsc::sync_channel(1);
        queue
            .try_send(Message::Event(Event::EngineStopped, Detail::None, 1))
            .unwrap();
        let limit = Duration::from_millis(10);
        let started = Instant::now();
        flush_queue(&queue, limit);
        assert!(started.elapsed() >= limit);
    }
    #[test]
    fn numbers_follow_the_event_name() {
        let format = |event, detail| {
            Line {
                at: 7,
                event,
                detail,
                repeated: 0,
            }
            .format(42)
        };
        assert_eq!(
            format(Event::EngineExited, Detail::ExitCode(101)),
            "7 pid=42 engine-exited code=101\n"
        );
        // Closing a console window ends its processes with this status.
        assert_eq!(
            format(Event::EngineExited, Detail::ExitCode(0xc000_013a)),
            "7 pid=42 engine-exited code=0xc000013a\n"
        );
        assert_eq!(
            format(Event::EngineRestarted, Detail::Count(3)),
            "7 pid=42 engine-restarted count=3\n"
        );
        assert_eq!(
            format(
                Event::FatalConfiguration,
                Detail::Reason(Reason::StorageFull)
            ),
            "7 pid=42 fatal-configuration reason=storage-full\n"
        );
        assert_eq!(
            format(
                Event::LearningStoreUnreadable,
                Detail::Unread {
                    file: StoredFile::LearningJournal,
                    reason: Reason::InUse
                }
            ),
            "7 pid=42 learning-store-unreadable file=learning-journal reason=in-use\n"
        );
        let here = std::panic::Location::caller();
        assert_eq!(
            format(
                Event::Panicked,
                Detail::Site(Site::new(Thread::Connection, here))
            ),
            format!(
                "7 pid=42 panicked thread=connection at=kanade-ipc/src/diagnostics.rs:{}\n",
                here.line()
            )
        );
    }
    #[test]
    fn project_dictionaries_are_recorded_by_counts_and_fixed_reasons() {
        let format = |event, detail| {
            Line {
                at: 7,
                event,
                detail,
                repeated: 0,
            }
            .format(42)
        };
        assert_eq!(
            format(Event::ProjectApprovalsUnreadable, Detail::None),
            "7 pid=42 project-approvals-unreadable\n"
        );
        assert_eq!(
            format(Event::ProjectDictionariesLeftOut, Detail::Count(2)),
            "7 pid=42 project-dictionaries-left-out count=2\n"
        );
        let failed = |reason, files| Detail::Index { reason, files };
        let syntax = failed(IndexFailure::SyntaxErrors, Some(3));
        assert_eq!(
            format(Event::ProjectIndexFailed, syntax),
            "7 pid=42 project-index-failed reason=syntax-errors files=3\n"
        );
        let limit = failed(IndexFailure::AnalysisTimedOut, None);
        assert_eq!(
            format(Event::ProjectIndexFailed, limit),
            "7 pid=42 project-index-failed reason=analysis-timed-out\n"
        );
        // A different cause, or another number of files, is news.
        let mut run = Run::default();
        for (detail, lines) in [
            (syntax, 1),
            (syntax, 0),
            (failed(IndexFailure::SyntaxErrors, Some(2)), 2),
            (limit, 1),
        ] {
            let written = run.accept(Event::ProjectIndexFailed, detail, 5);
            assert_eq!(written.len(), lines, "{detail:?}");
        }
    }
    #[test]
    fn a_worker_call_and_a_start_are_written_as_names_and_milliseconds() {
        let format = |event, detail, repeated| {
            Line {
                at: 7,
                event,
                detail,
                repeated,
            }
            .format(42)
        };
        let millis = Duration::from_millis;
        assert_eq!(
            format(
                Event::WorkerCallTimedOut,
                Detail::call(
                    Step::SyncAfterConfig,
                    Outcome::TimedOut,
                    millis(1000),
                    millis(1000)
                ),
                0
            ),
            "7 pid=42 worker-call-timed-out call=sync-after-config result=timed-out elapsed_ms=1000 budget_ms=1000\n"
        );
        assert_eq!(
            format(
                Event::WorkerTransportLost,
                Detail::call(
                    Step::SendKey,
                    Outcome::SubmitDisconnected,
                    Duration::ZERO,
                    millis(400)
                ),
                3
            ),
            "7 pid=42 worker-transport-lost call=send-key result=submit-disconnected elapsed_ms=0 budget_ms=400 repeated=3\n"
        );
        // A failed attempt names the step it stopped at; a replacement also
        // says which attempt it was.
        assert_eq!(
            format(
                Event::WorkerRestartFailed,
                Detail::start(
                    Some((Step::SetConfig, Outcome::ReadEof)),
                    millis(30_012),
                    Some(2)
                ),
                0
            ),
            "7 pid=42 worker-restart-failed stage=set-config result=read-eof elapsed_ms=30012 attempt=2\n"
        );
        assert_eq!(
            format(
                Event::FatalWorkerStart,
                Detail::start(
                    Some((Step::VerifyArtifact, Outcome::Mismatch)),
                    millis(3),
                    None
                ),
                0
            ),
            "7 pid=42 fatal-worker-start stage=verify-artifact result=mismatch elapsed_ms=3\n"
        );
        assert_eq!(
            format(
                Event::WorkerRestarted,
                Detail::start(None, millis(1820), Some(1)),
                0
            ),
            "7 pid=42 worker-restarted elapsed_ms=1820 attempt=1\n"
        );
        // A start of the conversion worker also says how much of its time
        // the engine took itself, reading the artifact and creating the
        // process: the part that no time limit bounds.
        let at_sign_in = Detail::start(None, millis(18_012), None);
        assert_eq!(
            format(
                Event::WorkerStarted,
                at_sign_in.with_own_work(millis(17_500), millis(13_000), millis(210)),
                0
            ),
            "7 pid=42 worker-started elapsed_ms=18012 verify_ms=17500 verify_open_ms=13000 spawn_ms=210\n"
        );
        assert_eq!(
            format(
                Event::WorkerRestarted,
                Detail::start(None, millis(1830), Some(1)).with_own_work(
                    millis(640),
                    millis(350),
                    millis(20)
                ),
                0
            ),
            "7 pid=42 worker-restarted elapsed_ms=1830 verify_ms=640 verify_open_ms=350 spawn_ms=20 attempt=1\n"
        );
        let unanswered = Detail::start(
            Some((Step::Version, Outcome::TimedOut)),
            millis(67_400),
            Some(2),
        );
        assert_eq!(
            format(
                Event::WorkerRestartFailed,
                unanswered.with_own_work(millis(37_347), millis(1_200), millis(12)),
                0
            ),
            "7 pid=42 worker-restart-failed stage=version result=timed-out elapsed_ms=67400 verify_ms=37347 verify_open_ms=1200 spawn_ms=12 attempt=2\n"
        );
        // Only the record of a start has such a part.
        let exit = Detail::ExitCode(1);
        assert_eq!(exit.with_own_work(millis(1), millis(1), millis(1)), exit);
        // A duration too long for the field is written as its largest value.
        assert_eq!(
            Detail::start(None, Duration::from_secs(u64::MAX), None),
            Detail::Start {
                failure: None,
                elapsed_ms: u32::MAX,
                own_ms: None,
                attempt: None
            }
        );
    }
    #[test]
    fn the_inference_worker_is_recorded_by_call_outcome_and_exit_code() {
        let format = |event, detail| {
            Line {
                at: 7,
                event,
                detail,
                repeated: 0,
            }
            .format(42)
        };
        let millis = Duration::from_millis;
        assert_eq!(
            format(
                Event::InferenceWorkerStarted,
                Detail::start(None, millis(420), None)
            ),
            "7 pid=42 inference-worker-started elapsed_ms=420\n"
        );
        // After two failures in a row, the start that worked was the third.
        assert_eq!(
            format(
                Event::InferenceWorkerStarted,
                Detail::start(None, millis(455), Some(3))
            ),
            "7 pid=42 inference-worker-started elapsed_ms=455 attempt=3\n"
        );
        // A call says what it saw: here a pipe that closed. Why the process
        // ended is in the record of its exit.
        let load = |outcome| Detail::call(Step::Load, outcome, millis(5512), millis(20_000));
        assert_eq!(
            format(Event::InferenceCallFailed, load(Outcome::ReadEof)),
            "7 pid=42 inference-call-failed call=load result=read-eof elapsed_ms=5512 budget_ms=20000\n"
        );
        assert_eq!(
            format(
                Event::InferenceCallFailed,
                load(Outcome::Refused(Refusal::ModelRejected))
            ),
            "7 pid=42 inference-call-failed call=load result=refused-model-rejected elapsed_ms=5512 budget_ms=20000\n"
        );
        assert_eq!(
            format(
                Event::InferenceCallFailed,
                Detail::call(Step::Score, Outcome::TimedOut, millis(900), millis(900))
            ),
            "7 pid=42 inference-call-failed call=score result=timed-out elapsed_ms=900 budget_ms=900\n"
        );
        // The code a worker keeps for memory it could not get is its own
        // and small; a status the system imposed is written as documented.
        assert_eq!(
            format(Event::InferenceWorkerExited, Detail::ExitCode(12)),
            "7 pid=42 inference-worker-exited code=12\n"
        );
        assert_eq!(
            format(Event::InferenceWorkerExited, Detail::ExitCode(0xc000_0409)),
            "7 pid=42 inference-worker-exited code=0xc0000409\n"
        );
        assert_eq!(
            format(Event::InferenceStopped, Detail::None),
            "7 pid=42 inference-stopped\n"
        );
        // The conversion worker has the same two kinds of record, and one
        // for an answer that came in time and took long.
        assert_eq!(
            format(Event::WorkerExited, Detail::ExitCode(0xc000_0005)),
            "7 pid=42 worker-exited code=0xc0000005\n"
        );
        assert_eq!(
            format(
                Event::WorkerCallSlow,
                Detail::call(Step::SendKey, Outcome::Answered, millis(312), millis(400))
            ),
            "7 pid=42 worker-call-slow call=send-key result=answered elapsed_ms=312 budget_ms=400\n"
        );
    }
    #[cfg(unix)]
    #[test]
    fn a_process_ended_by_a_signal_is_recorded_as_a_shell_would_report_it() {
        let ended = |script: &str| {
            let status = std::process::Command::new("sh")
                .args(["-c", script])
                .status()
                .unwrap();
            exit_code(status)
        };
        assert_eq!(ended("exit 12"), 12);
        assert_eq!(ended("kill -9 $$"), 137);
        assert_eq!(ended("kill -ABRT $$"), 134);
    }
    #[cfg(windows)]
    #[test]
    fn an_exit_code_is_recorded_as_the_system_reports_it() {
        let ended = |code: &str| {
            let status = std::process::Command::new("cmd")
                .args(["/d", "/c", "exit", code])
                .status()
                .unwrap();
            exit_code(status)
        };
        assert_eq!(ended("12"), 12);
        // A status value fills 32 bits and is not a negative number.
        assert_eq!(ended("-1073740791"), 0xc000_0409);
    }
    #[test]
    fn an_engine_that_is_given_up_is_recorded_by_its_turn_and_the_time_it_took() {
        let format = |event, detail| {
            Line {
                at: 7,
                event,
                detail,
                repeated: 0,
            }
            .format(42)
        };
        let minute = Duration::from_secs(60);
        assert_eq!(
            format(
                Event::FatalEngineStalled,
                Detail::stalled(Turn::Key, minute)
            ),
            "7 pid=42 fatal-engine-stalled turn=key elapsed_ms=60000\n"
        );
        assert_eq!(
            format(Event::EngineUnresponsive, Detail::None),
            "7 pid=42 engine-unresponsive\n"
        );
        // The number of a turn finds it again, and no two share a name.
        let mut names = Vec::new();
        for (number, turn) in Turn::ALL.into_iter().enumerate() {
            assert_eq!(turn as usize, number);
            assert!(turn.code().bytes().all(|byte| byte.is_ascii_lowercase()));
            names.push(turn.code());
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Turn::ALL.len());
    }
    #[test]
    fn every_step_and_outcome_has_its_own_name_of_plain_letters() {
        let steps = [
            Step::VerifyArtifact,
            Step::Spawn,
            Step::Version,
            Step::GetConfig,
            Step::SyncBeforeConfig,
            Step::SetConfig,
            Step::SyncAfterConfig,
            Step::SetRequest,
            Step::CreateSession,
            Step::DeleteSession,
            Step::SendKey,
            Step::Restore,
            Step::SelectCandidate,
            Step::Submit,
            Step::DeleteCandidateFromHistory,
            Step::ResetContext,
            Step::Revert,
            Step::AddHistory,
            Step::Sync,
            Step::Reload,
            Step::ClearHistory,
            Step::ClearPrediction,
            Step::DictionaryControl,
            Step::Shutdown,
            Step::Greeting,
            Step::Load,
            Step::Score,
            Step::Search,
            Step::Tokenize,
        ]
        .map(Step::code);
        let mut outcomes = [
            Outcome::Expired,
            Outcome::TimedOut,
            Outcome::WriteIo,
            Outcome::ReadIo,
            Outcome::ReadEof,
            Outcome::ReplyDisconnected,
            Outcome::SubmitDisconnected,
            Outcome::SubmitFull,
            Outcome::InvalidReply,
            Outcome::Mismatch,
            Outcome::Io,
            Outcome::ProfileLocked,
            Outcome::Answered,
        ]
        .map(Outcome::code)
        .to_vec();
        outcomes.extend(Refusal::ALL.map(|refusal| Outcome::Refused(refusal).code()));
        let reasons = Reason::ALL.map(Reason::code);
        let files = StoredFile::ALL.map(StoredFile::code);
        for names in [&steps[..], &outcomes[..], &reasons[..], &files[..]] {
            for (index, name) in names.iter().enumerate() {
                assert!(!names[..index].contains(name), "{name}");
                // A name is one word of a line whose fields a space separates.
                assert!(
                    name.bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'-'),
                    "{name}"
                );
            }
        }
    }
    #[test]
    fn occurrences_that_differ_only_in_their_durations_are_one_run() {
        let timed_out = |elapsed, budget| {
            Detail::call(
                Step::SendKey,
                Outcome::TimedOut,
                Duration::from_millis(elapsed),
                Duration::from_millis(budget),
            )
        };
        let mut run = Run::default();
        // The first occurrence is written with what it measured.
        assert_eq!(
            run.accept(Event::WorkerCallTimedOut, timed_out(400, 400), 10),
            [Line {
                at: 10,
                event: Event::WorkerCallTimedOut,
                detail: timed_out(400, 400),
                repeated: 0
            }]
        );
        for (at, elapsed, budget) in [(11, 371, 370), (12, 399, 398), (13, 12, 11)] {
            let lines = run.accept(Event::WorkerCallTimedOut, timed_out(elapsed, budget), at);
            assert!(lines.is_empty());
        }
        // The line for the rest counts them and carries the longest wait
        // among them, with the limit that wait had.
        assert_eq!(
            run.accept(Event::WorkerRestarted, Detail::None, 14),
            [
                Line {
                    at: 13,
                    event: Event::WorkerCallTimedOut,
                    detail: timed_out(399, 398),
                    repeated: 3
                },
                line(14, Event::WorkerRestarted, 0)
            ]
        );
        // The same holds for attempts to start a worker, and for the part of
        // their time that the engine took itself.
        let failed = |elapsed| {
            Detail::start(
                Some((Step::Version, Outcome::TimedOut)),
                Duration::from_millis(elapsed),
                Some(1),
            )
            .with_own_work(
                Duration::from_millis(elapsed - 30_000),
                Duration::from_millis((elapsed - 30_000) / 2),
                Duration::from_millis(7),
            )
        };
        let mut run = Run::default();
        assert_eq!(
            run.accept(Event::WorkerRestartFailed, failed(30_001), 0)
                .len(),
            1
        );
        assert!(
            run.accept(Event::WorkerRestartFailed, failed(30_090), 31)
                .is_empty()
        );
        assert!(
            run.accept(Event::WorkerRestartFailed, failed(30_002), 59)
                .is_empty()
        );
        assert_eq!(
            run.finish(),
            [Line {
                at: 59,
                event: Event::WorkerRestartFailed,
                detail: failed(30_090),
                repeated: 2
            }]
        );
        // Written once, the count starts again.
        assert!(run.finish().is_empty());
    }
    #[test]
    fn a_different_step_outcome_or_attempt_is_not_the_same_run() {
        let call = |step, outcome| Detail::call(step, outcome, Duration::ZERO, Duration::ZERO);
        let start = |failure, attempt| Detail::start(failure, Duration::ZERO, attempt);
        let version = Some((Step::Version, Outcome::TimedOut));
        for (event, details) in [
            (
                Event::WorkerCallFailed,
                [
                    call(Step::SendKey, Outcome::ReadIo),
                    call(Step::SendKey, Outcome::ReadEof),
                    call(Step::Submit, Outcome::ReadEof),
                ],
            ),
            (
                Event::WorkerRestartFailed,
                [
                    start(version, Some(1)),
                    start(version, Some(2)),
                    start(Some((Step::Version, Outcome::Mismatch)), Some(2)),
                ],
            ),
            (
                Event::FatalWorkerStart,
                [
                    start(version, None),
                    start(Some((Step::Spawn, Outcome::TimedOut)), None),
                    start(None, None),
                ],
            ),
        ] {
            let mut run = Run::default();
            for detail in details {
                assert_eq!(run.accept(event, detail, 5).len(), 1, "{detail:?}");
            }
            assert!(run.finish().is_empty());
        }
    }
    #[test]
    fn panics_are_one_run_only_from_the_same_thread_and_position() {
        let here = std::panic::Location::caller();
        let site = |thread| Detail::Site(Site::new(thread, here));
        let mut run = Run::default();
        assert_eq!(run.accept(Event::Panicked, site(Thread::Main), 1).len(), 1);
        assert!(
            run.accept(Event::Panicked, site(Thread::Main), 2)
                .is_empty()
        );
        assert_eq!(
            run.accept(Event::Panicked, site(Thread::Connection), 3),
            [
                Line {
                    at: 2,
                    event: Event::Panicked,
                    detail: site(Thread::Main),
                    repeated: 1
                },
                Line {
                    at: 3,
                    event: Event::Panicked,
                    detail: site(Thread::Connection),
                    repeated: 0
                }
            ]
        );
    }
    #[test]
    fn a_source_position_keeps_its_crate_and_nothing_before_it() {
        let name = |path: &str| {
            let (bytes, length) = source_name(path);
            String::from_utf8(bytes[..usize::from(length)].to_vec()).unwrap()
        };
        assert_eq!(
            name(r"crates\kanade-engine\src\sentence\search.rs"),
            "kanade-engine/src/sentence/search.rs"
        );
        assert_eq!(
            name("crates/kanade-engine/src/lib.rs"),
            "kanade-engine/src/lib.rs"
        );
        // A dependency is compiled from the build machine's registry.
        assert_eq!(
            name(
                r"C:\Users\builder\.cargo\registry\src\index-1949cf8c\prost-0.14.4\src\encoding.rs"
            ),
            "prost-0.14.4/src/encoding.rs"
        );
        assert_eq!(
            name("/rustc/58cf8f9c3/library/core/src/str/mod.rs"),
            "core/src/str/mod.rs"
        );
        // Without a source directory only the file name is kept.
        assert_eq!(name(r"C:\Users\builder\build.rs"), "build.rs");
        assert_eq!(name("main.rs"), "main.rs");
        assert_eq!(name(""), "");
        // Anything outside the plain path alphabet is replaced.
        assert_eq!(name("crate name/src/読み.rs"), "crate_name/src/______.rs");
        // A long path loses its crate before its file.
        let long = format!("a-crate/src/{}/deep.rs", "module".repeat(8));
        assert!(name(&long).len() <= SITE_BYTES);
        assert!(name(&long).ends_with("deep.rs"));
        let endless = "x".repeat(200);
        assert_eq!(name(&endless).len(), SITE_BYTES);
    }
    #[test]
    fn recording_without_a_writer_is_a_no_op() {
        record(Event::CompositionHeld);
        record_with(Event::EngineExited, Detail::ExitCode(1));
        flush(Duration::from_millis(1));
    }
}
