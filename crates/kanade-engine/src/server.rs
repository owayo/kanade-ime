use crate::{Engine, InputChange, Origin, config, progress::Progress, rust_backend::RustBackend};
mod admin;
mod dictionary;
mod projects;
mod reports;
#[cfg(unix)]
use kanade_ipc::unix::{Listener, Refusal, secure_directory, verify_peer};
#[cfg(windows)]
use kanade_ipc::windows::{Listener, Pipe as NativeStream, PipeDisconnect as Disconnect, Refusal};
use kanade_ipc::{
    self as ipc,
    diagnostics::{
        Detail, Event, Reason, RequestKind, StoredFile, Thread, Turn, record, record_with,
    },
    *,
};
pub use kanade_learn::block_reading_key;
use kanade_learn::{Store, service::LearningService};
use kanade_session::ConversionEngine;
use projects::Projects;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::{fs::FileTypeExt, net::UnixStream as NativeStream};
use std::{
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};

/// Another engine already serves this endpoint or uses this data directory.
/// The process exits with its own code, so a supervisor can tell this from a
/// failure.
#[derive(Debug)]
pub struct AlreadyRunning;
impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("another engine is already running")
    }
}
impl std::error::Error for AlreadyRunning {}

/// Deliberate failures for the tests of the process's own survival. Compiled
/// only with the `fault-injection` feature, which no shipped build enables.
#[cfg(feature = "fault-injection")]
pub mod fault {
    use kanade_ipc::{Request, request::Body};
    use std::time::Duration;

    /// A key with this text panics on the thread that handles every request.
    pub const PANIC_KEY: &str = "\u{1}panic";
    /// Stands for text a real panic could quote. It must never be recorded.
    pub const PANIC_MESSAGE: &str = "injected fault quoting ひみつのよみ";
    /// Makes the start of the engine take this many milliseconds longer.
    pub const SLOW_START: &str = "KANADE_FAULT_SLOW_START";
    /// The milliseconds from one look at the engine's thread to the next, and
    /// from one heartbeat to the next. The limits counted in looks become
    /// shorter with it. The supervisor keeps its own interval.
    pub const WATCH_INTERVAL: &str = "KANADE_FAULT_WATCH_INTERVAL";
    /// How many milliseconds `--await-engine` waits, in place of the time that
    /// an engine may take to start.
    pub const AWAIT_LIMIT: &str = "KANADE_FAULT_AWAIT_LIMIT";
    const SLOW_KEY: &str = "\u{1}slow:";

    /// The text of a key that is `text`, and keeps the thread that handles
    /// every request for `delay` before it is handled.
    pub fn slow_key(text: &str, delay: Duration) -> String {
        format!("{SLOW_KEY}{}:{text}", delay.as_millis())
    }
    pub(super) fn meet(mut request: Request) -> Request {
        if let Some(Body::Key(key)) = &mut request.body
            && let Some(key) = &mut key.key
        {
            if key.text == PANIC_KEY {
                panic!("{PANIC_MESSAGE}");
            }
            let slow = key.text.strip_prefix(SLOW_KEY);
            if let Some((delay, text)) = slow.and_then(|slow| slow.split_once(':')) {
                std::thread::sleep(milliseconds(delay).expect("a delay in milliseconds"));
                key.text = text.to_owned();
            }
        }
        request
    }
    pub(super) fn hold_start() {
        if let Some(delay) = planned(SLOW_START) {
            std::thread::sleep(delay);
        }
    }
    pub(crate) fn watch_interval() -> Option<Duration> {
        planned(WATCH_INTERVAL)
    }
    #[cfg(windows)]
    pub(crate) fn await_limit() -> Option<Duration> {
        planned(AWAIT_LIMIT)
    }
    fn planned(name: &str) -> Option<Duration> {
        milliseconds(&std::env::var(name).ok()?)
    }
    fn milliseconds(text: &str) -> Option<Duration> {
        text.parse().ok().map(Duration::from_millis)
    }
}

enum Work {
    Date(Option<crate::dates::Calendar>),
    /// Registered words that were edited, or that could not be read when the
    /// engine started.
    Words(Box<dictionary::Exchange>),
    Projects(Arc<kanade_indexer::Catalog>, SyncSender<()>),
    /// A learning store that could not be read when the engine started.
    Learning(LearningService),
    /// Saved settings, answered with how far the input settings among them
    /// have reached the worker.
    Configure(
        config::Config,
        // On a toggle the corresponding catalogue takes effect in the same turn.
        Option<Arc<kanade_indexer::Catalog>>,
        SyncSender<InputChange>,
    ),
    WorkerRunning(SyncSender<Option<bool>>),
    Open(
        Hello,
        Origin,
        Instant,
        SyncSender<Result<Welcome, failure::Code>>,
    ),
    Request(
        u64,
        Request,
        Instant,
        SyncSender<Result<Option<Response>, failure::Code>>,
    ),
    Close(u64),
    /// The listener gave up; nobody can connect to this process any more.
    ListenerLost,
}
/// The name by which a turn is recorded if it does not end.
fn turn_of(work: &Result<Work, mpsc::RecvTimeoutError>) -> Turn {
    use request::Body;
    match work {
        Ok(Work::Open(..)) => Turn::Open,
        Ok(Work::Close(_)) => Turn::Close,
        Ok(Work::Request(_, request, ..)) => match &request.body {
            Some(Body::Key(_)) => Turn::Key,
            Some(Body::Select(_)) => Turn::Select,
            Some(Body::Poll(_)) => Turn::Poll,
            Some(Body::Restore(_)) => Turn::Restore,
            Some(Body::Ack(_)) => Turn::Ack,
            _ => Turn::Other,
        },
        _ => Turn::Other,
    }
}
/// Records why the process is about to exit. The error itself may name a
/// path, so only the stage reaches the log.
fn fatal<T, E: Into<anyhow::Error>>(event: Event, result: Result<T, E>) -> anyhow::Result<T> {
    result.map_err(|error| {
        record(event);
        error.into()
    })
}
/// The same for a file or a folder that cannot be used. The record also has
/// the kind of the error.
fn unusable<T>(event: Event, result: io::Result<T>) -> anyhow::Result<T> {
    result.map_err(|error| {
        record_with(event, Detail::Reason(Reason::of(&error)));
        error.into()
    })
}
/// The settings file of a data directory, with the separators of the system
/// since the settings application shows it.
fn settings_file(data: &Path) -> PathBuf {
    data.join("kanade").join("settings.toml")
}
/// The learning store of a data directory.
fn learning_file(data: &Path) -> PathBuf {
    data.join("kanade").join("learning.json")
}
fn bundled_dictionary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    #[cfg(target_os = "macos")]
    let resources = exe.parent()?.parent()?.join("Resources");
    #[cfg(not(target_os = "macos"))]
    let resources = exe.parent()?;
    Some(resources.join("dict/ipadic.hsd"))
}
/// A file of the data directory that could not be read, and why. It is left
/// as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Unread {
    file: StoredFile,
    reason: Reason,
}
impl Unread {
    fn of(file: StoredFile, error: &io::Error) -> Self {
        Self {
            file,
            reason: Reason::of(error),
        }
    }
    /// The file could not be looked into, which can end by itself: another
    /// program lets it go, or the user is given access to it. Contents that
    /// were read and cannot be used stay so until somebody repairs them.
    fn may_pass(self) -> bool {
        self.reason != Reason::InvalidContents
    }
    fn record(self) {
        let event = match self.file {
            StoredFile::Settings => Event::SettingsUnreadable,
            StoredFile::Learning | StoredFile::LearningJournal => Event::LearningStoreUnreadable,
            StoredFile::UserDictionary => Event::UserDictionaryUnreadable,
        };
        let Self { file, reason } = self;
        record_with(event, Detail::Unread { file, reason });
    }
}
/// How long a start waits altogether for files that other programs hold open.
const BUSY_FILES: Duration = Duration::from_secs(3);
/// Reads a file again while another program has it open, until `until`. A
/// program that holds it for a moment, as a scan or a backup does, says
/// nothing about its contents. `read` is told why the attempt before it
/// failed: that file was there. If it is gone by now, somebody is replacing
/// it, and it is waited for as well. Any other failure is returned at once.
fn once_free<T>(
    until: Instant,
    mut read: impl FnMut(Option<Unread>) -> Result<T, Unread>,
) -> Result<T, Unread> {
    let mut pause = Duration::from_millis(50);
    let mut before = None;
    loop {
        let result = read(before);
        let passing = matches!(&result, Err(unread) if unread.reason == Reason::InUse
            || (before.is_some() && unread.reason == Reason::NotFound));
        let left = until.saturating_duration_since(Instant::now());
        if !passing || left.is_zero() {
            return result;
        }
        before = result.err();
        std::thread::sleep(pause.min(left));
        pause *= 2;
    }
}
/// The saved settings. A first start has none, and the defaults. That a file
/// which could not be opened `before` is gone does not make this a first
/// start: whoever replaces it may not have finished, and the defaults would
/// switch on what it may say is off. Whoever removes contents that cannot be
/// used asks for the defaults.
fn read_settings(file: &Path, before: Option<Unread>) -> Result<config::Config, Unread> {
    let unread = |error| Unread::of(StoredFile::Settings, &error);
    match config::Config::read(file).map_err(unread)? {
        None if before.is_some_and(Unread::may_pass) => Err(unread(io::ErrorKind::NotFound.into())),
        settings => Ok(settings.unwrap_or_default()),
    }
}
/// The learning store of that file, by the same rule: a new store would be
/// written over the one that is on its way back.
fn read_learning(file: &Path, before: Option<Unread>) -> Result<Store, Unread> {
    match before {
        None => Store::open(file).map(Option::unwrap_or_default),
        Some(unread) => Store::open_again(file, unread.file),
    }
    .map_err(|failure| Unread::of(failure.file, &failure.error))
}
/// An unreadable file is left untouched and keeps optional features off.
fn load_settings(data: &Path, until: Instant) -> Result<config::Config, Unread> {
    let file = settings_file(data);
    once_free(until, |before| read_settings(&file, before)).inspect_err(|unread| unread.record())
}
/// An unreadable store disables correction learning without stopping conversion.
fn open_learning(data: &Path, until: Instant) -> anyhow::Result<Result<LearningService, Unread>> {
    let file = learning_file(data);
    let store = once_free(until, |before| read_learning(&file, before));
    Ok(match store {
        // A store that was read is not reported as unreadable when only its
        // thread cannot start.
        Ok(store) => Ok(fatal(Event::FatalThread, start_learning(data, store))?),
        Err(unread) => {
            unread.record();
            Err(unread)
        }
    })
}
/// Learns into a store that was read from this data directory.
fn start_learning(data: &Path, store: Store) -> io::Result<LearningService> {
    LearningService::with_dictionary_fallback(
        store,
        learning_file(data),
        data.join("dict/ipadic.hsd"),
        bundled_dictionary(),
    )
}
/// Only failure to spawn should run the loader on this thread. A panic
/// in a loader that did start must propagate as it would on the caller.
fn finish_load<T>(
    task: io::Result<std::thread::ScopedJoinHandle<'_, T>>,
    load: impl FnOnce() -> T,
) -> T {
    match task {
        Ok(handle) => handle
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
        Err(_) => load(),
    }
}
/// Starts the backend while the learning store is read. The store takes part
/// from the first key, so the start waits for it.
fn start_with_data<B, L: Send>(
    learning: impl Fn() -> L + Sync,
    start: impl FnOnce() -> B,
) -> (B, L) {
    std::thread::scope(|scope| {
        let learner = std::thread::Builder::new().spawn_scoped(scope, &learning);
        let backend = start();
        (backend, finish_load(learner, &learning))
    })
}
/// Everything the engine needs before it accepts its first connection, and
/// the project dictionaries on their way to it. A look at an approved folder
/// can take as long as its volume does, which would keep every application
/// from connecting. So the dictionaries come through the queue: ahead of the
/// first connection if they were read while the backend started, as they
/// usually are, and behind it otherwise.
fn prepare<B>(
    data: &Path,
    settings: &config::Config,
    until: Instant,
    tx: &SyncSender<Work>,
    start: impl FnOnce() -> B,
) -> (B, anyhow::Result<Result<LearningService, Unread>>, Projects) {
    let projects = Projects::new(data, settings.project_dictionary);
    projects.request(tx);
    let (backend, learning) = start_with_data(|| open_learning(data, until), start);
    (backend, learning, projects)
}
/// Keep the usual interval even when there was no input to flush. Otherwise
/// the first composition after a long idle period would immediately reach
/// the five-minute limit and risk being lost to a slow sync.
fn sync_due(
    last_sync: &mut Instant,
    last_activity: Instant,
    composing: bool,
    now: Instant,
) -> bool {
    let elapsed = now.duration_since(*last_sync);
    if elapsed < Duration::from_secs(30) {
        return false;
    }
    if last_activity <= *last_sync {
        *last_sync = now;
        return false;
    }
    !composing || elapsed >= Duration::from_secs(300)
}
#[cfg(unix)]
type Disconnect = NativeStream;

/// Only connections with an editing session depend on the live worker.
/// Management and status requests never enter this table.
#[derive(Default)]
struct Connections {
    retired_through: u64,
    open: Vec<(u64, Disconnect)>,
}
impl Connections {
    const LIMIT: usize = Slot::LIMIT;
    fn admit(&mut self, id: u64, stream: &NativeStream) -> io::Result<()> {
        // The worker can be replaced between the engine handing over the
        // session and this thread registering it to send its welcome.
        if id <= self.retired_through {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if self.open.len() >= Self::LIMIT {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        #[cfg(unix)]
        let disconnect = stream.try_clone()?;
        #[cfg(windows)]
        let disconnect = stream.disconnect_handle()?;
        self.open.push((id, disconnect));
        Ok(())
    }
    fn closed(&mut self, id: u64) {
        self.open.retain(|entry| entry.0 != id);
    }
    fn retire(&mut self, through: u64) {
        self.retired_through = through;
        // Only the engine thread assigns epochs. It cannot open a session
        // on the replacement until recovery finishes.
        for (_, stream) in self.open.drain(..) {
            #[cfg(unix)]
            let _ = stream.shutdown(std::net::Shutdown::Both);
            #[cfg(windows)]
            let _ = stream.disconnect();
        }
    }
}
fn recover(
    engine: &mut Engine<RustBackend>,
    connections: &Mutex<Connections>,
    last_sync: &mut Instant,
) -> anyhow::Result<()> {
    connections
        .lock()
        .map_err(|_| io::Error::from(io::ErrorKind::Other))?
        .retire(engine.next_epoch);
    engine.recover_worker();
    *last_sync = Instant::now();
    Ok(())
}
/// One admitted connection. A panic while serving it also returns the slot.
struct Slot(Arc<AtomicUsize>);
impl Slot {
    const LIMIT: usize = 32;
    fn take(active: &Arc<AtomicUsize>) -> Option<Self> {
        active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |taken| {
                (taken < Self::LIMIT).then_some(taken + 1)
            })
            .ok()
            .map(|_| Self(active.clone()))
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
/// The engine session of one connection. It closes before its thread can
/// serve another frontend, including when the handler unwinds.
struct Leaving<'a>(&'a SyncSender<Work>, u64);
impl Drop for Leaving<'_> {
    fn drop(&mut self) {
        let _ = self.0.send(Work::Close(self.1));
    }
}
/// A connection's entry in the table, removed when the handler returns.
struct Admitted<'a>(&'a Mutex<Connections>, u64);
impl Drop for Admitted<'_> {
    fn drop(&mut self) {
        if let Ok(mut connections) = self.0.lock() {
            connections.closed(self.1);
        }
    }
}
type AdmittedPeer = (NativeStream, Slot);

/// Only idle threads queue here, never clients. An open connection can wait
/// indefinitely for input without holding up another peer's handshake.
struct ConnectionThreads {
    active: Arc<AtomicUsize>,
    ready: mpsc::Receiver<SyncSender<AdmittedPeer>>,
    returning: SyncSender<SyncSender<AdmittedPeer>>,
    serve: Arc<dyn Fn(NativeStream) + Send + Sync>,
    #[cfg(test)]
    spawned: usize,
}
impl ConnectionThreads {
    const IDLE: usize = 4;

    fn new(serve: impl Fn(NativeStream) + Send + Sync + 'static) -> Self {
        let (returning, ready) = mpsc::sync_channel(Self::IDLE);
        let mut pool = Self {
            active: Arc::default(),
            ready,
            returning,
            serve: Arc::new(serve),
            #[cfg(test)]
            spawned: 0,
        };
        for _ in 0..Self::IDLE {
            let (worker, next) = mpsc::sync_channel(1);
            if let Err(event) = pool.spawn(move || next.recv().ok()) {
                record(event);
                break;
            }
            let _ = pool.returning.try_send(worker);
        }
        pool
    }

    fn admit(&mut self, stream: NativeStream) -> Result<(), Event> {
        let slot = Slot::take(&self.active).ok_or(Event::ConnectionRefusedAtCapacity)?;
        let mut peer = (stream, slot);
        if let Ok(worker) = self.ready.try_recv() {
            // Each mailbox is offered once, empty. Only a failed handoff
            // returns ownership: never retry an accepted connection.
            match worker.send(peer) {
                Ok(()) => return Ok(()),
                Err(mpsc::SendError(undelivered)) => peer = undelivered,
            }
        }
        self.spawn(move || Some(peer))
    }

    fn spawn(
        &mut self,
        first: impl FnOnce() -> Option<AdmittedPeer> + Send + 'static,
    ) -> Result<(), Event> {
        let serve = self.serve.clone();
        let returning = self.returning.clone();
        std::thread::Builder::new()
            .name(Thread::CONNECTION.into())
            .spawn(move || {
                let mut peer = first();
                while let Some((stream, slot)) = peer {
                    serve(stream);
                    // All per-connection state was local to serve. Offer
                    // this thread before releasing the slot, or exit when
                    // enough are waiting or the listener has stopped.
                    let (worker, next) = mpsc::sync_channel(1);
                    if returning.try_send(worker).is_err() {
                        break;
                    }
                    drop(slot);
                    peer = next.recv().ok();
                }
            })
            .map_err(|_| Event::ConnectionThreadFailed)?;
        #[cfg(test)]
        {
            self.spawned += 1;
        }
        Ok(())
    }
}
/// Panics close together mean that the state of this process cannot be
/// trusted any more, and that a new process is the better recovery.
#[derive(Default)]
struct Storm(VecDeque<Instant>);
impl Storm {
    const WINDOW: Duration = Duration::from_secs(60);
    const TOLERATED: usize = 4;
    /// Notes one panic. True once more than the tolerated number fell into
    /// one window.
    fn note(&mut self, now: Instant) -> bool {
        self.0.push_back(now);
        while self
            .0
            .front()
            .is_some_and(|first| now.duration_since(*first) > Self::WINDOW)
        {
            self.0.pop_front();
        }
        self.0.len() > Self::TOLERATED
    }
}
enum Flow {
    Continue,
    Stop,
}
/// Runs one turn of the main loop. A panic inside it ends that turn, not the
/// engine: `None` tells the caller to discard what the turn may have left
/// half done. The panic hook has already recorded where it started. Its
/// message can quote the text that was being handled, so it is dropped unread.
fn contain(
    turn: impl FnOnce() -> anyhow::Result<Flow>,
    storm: &mut Storm,
) -> anyhow::Result<Option<Flow>> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(turn)) {
        Ok(flow) => flow.map(Some),
        Err(message) => {
            drop(message);
            if storm.note(Instant::now()) {
                record(Event::FatalRepeatedPanic);
                anyhow::bail!("panics kept recurring");
            }
            Ok(None)
        }
    }
}

/// Keeps a second engine from the learning store and the settings of this data
/// directory. `held`, the lock beside the socket, cannot: `TMPDIR` decides
/// where that one is. Only an engine that holds the lock keeps another from
/// starting. Where the directory takes no file, or its volume knows no locks,
/// the engine serves as it always did, and records that.
#[cfg(unix)]
fn lock_data(data: &Path, held: &fs::File) -> anyhow::Result<Option<fs::File>> {
    use std::os::unix::fs::MetadataExt;
    let unlocked = |error: io::Error| {
        record_with(
            Event::DataDirectoryUnlocked,
            Detail::Reason(Reason::of(&error)),
        );
        Ok(None)
    };
    let opened = fs::create_dir_all(data)
        .and_then(|()| ipc::lock_file::open(&data.join("engine.lock")))
        .and_then(|lock| Ok((lock.metadata()?, held.metadata()?, lock)));
    let lock = match opened {
        // The socket is in the data directory. One lock is enough.
        Ok((of, socket, _)) if (of.dev(), of.ino()) == (socket.dev(), socket.ino()) => {
            return Ok(None);
        }
        Ok((.., lock)) => lock,
        Err(error) => return unlocked(error),
    };
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => fatal(Event::FatalAlreadyRunning, Err(AlreadyRunning)),
        Err(fs::TryLockError::Error(error)) => unlocked(error),
    }
}

/// `progress` shows what this thread, which becomes the engine's, is on.
pub fn serve(path: &Path, data: &Path, progress: Arc<Progress>) -> anyhow::Result<()> {
    serve_backend(path, data, progress, || {
        #[cfg(feature = "fault-injection")]
        fault::hold_start();
        RustBackend::open_default()
    })
}

fn serve_backend(
    path: &Path,
    data: &Path,
    progress: Arc<Progress>,
    start: impl FnOnce() -> io::Result<RustBackend>,
) -> anyhow::Result<()> {
    #[cfg(unix)]
    let _lock = {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        unusable(Event::FatalSocketDirectory, secure_directory(parent))?;
        let lock = unusable(
            Event::FatalSocketDirectory,
            ipc::lock_file::open(&parent.join("engine.lock")),
        )?;
        fatal(
            Event::FatalAlreadyRunning,
            lock.try_lock().map_err(|_| AlreadyRunning),
        )?;
        // Before the socket goes: this engine may not be the one to serve it.
        let data = lock_data(data, &lock)?;
        unusable(
            Event::FatalSocketDirectory,
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_socket() => fs::remove_file(path),
                Ok(_) => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            },
        )?;
        (lock, data)
    };
    // Two engines must not share a learning store and a conversion profile.
    // The pipe name cannot tell: an isolated instance has its own.
    #[cfg(windows)]
    let _lock = {
        let lock = unusable(
            Event::FatalConfiguration,
            std::fs::create_dir_all(data)
                .and_then(|()| ipc::lock_file::open(&data.join("engine.lock"))),
        )?;
        fatal(
            Event::FatalAlreadyRunning,
            lock.try_lock().map_err(|_| AlreadyRunning),
        )?;
        lock
    };
    // Input starts with the settings and the learning store. Both together may
    // hold it up no longer than one of them, so they share the time for it.
    let until = Instant::now() + BUSY_FILES;
    let settings = load_settings(data, until);
    let in_force = settings
        .clone()
        .unwrap_or_else(|_| config::Config::unreadable());
    let project_changes = kanade_indexer::watch::catalog_changes(&data.join("kanade/projects"));
    let (tx, rx) = mpsc::sync_channel::<Work>(64);
    let (backend, learning, projects) = prepare(data, &in_force, until, &tx, start);
    // A slow disk can have taken most of the time that a start is given. What
    // is left of it has its own.
    progress.begin(Turn::Start);
    let learning = learning?;
    let mut backend = backend.inspect_err(|_| record(Event::RustDictionaryRejected))?;
    backend.set_input(in_force.input())?;
    // Keep existing profiles in place. Registered words that cannot be read
    // must neither disable input nor hold it up.
    let words = dictionary::read(data).map(|words| {
        let stored = words.is_some();
        backend.personal = words.unwrap_or_default();
        stored
    });
    record(Event::RustCoreStarted);
    // Model records are read and the worker is started on background threads.
    let llm = kanade_llm::Manager::open(
        data.join("kanade/llm"),
        kanade_llm::default_worker(),
        in_force.llm,
    );
    let mut administration = admin::Administration::new(
        data.to_owned(),
        settings.clone().ok(),
        learning.as_ref().ok().cloned(),
        projects.clone(),
        llm.clone(),
    );
    administration.note_unread(settings.err(), learning.as_ref().err().copied(), words);
    let administration = Arc::new(administration);
    let mut engine = Engine::new(backend, learning.ok());
    engine.progress = progress;
    #[cfg(windows)]
    {
        engine.space_event =
            ipc::windows::SpacePublisher::create(engine.input.fullwidth_idle_space()).ok();
    }
    engine.set_reranker(Some(Box::new(llm.service())));
    engine.set_calendar(crate::dates::Calendar::local());
    engine.configure(in_force.follow_links());
    #[cfg(unix)]
    let mut listener = fatal(Event::FatalListener, Listener::bind(path))?;
    // The pipe admits packaged applications, and a frontend connects only
    // after it has checked which program serves the pipe. Without this a
    // text service inside such an application could open the pipe and
    // still never convert. Failing here costs those hosts only.
    #[cfg(windows)]
    if kanade_ipc::windows::identify_to_packages().is_err() {
        record(Event::SandboxedHostsUnreachable);
    }
    #[cfg(windows)]
    let mut listener = match path
        .to_str()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
        .and_then(Listener::bind_to)
    {
        Ok(listener) => listener,
        // ERROR_ACCESS_DENIED: the name already has its first instance, which
        // belongs to an engine with another data directory.
        Err(error) if error.raw_os_error() == Some(5) => {
            return fatal(Event::FatalAlreadyRunning, Err(AlreadyRunning));
        }
        Err(error) => return fatal(Event::FatalListener, Err(error)),
    };
    {
        let administration = administration.clone();
        let tx = tx.clone();
        // Optional project startup performs no work on the input thread.
        let _ = std::thread::Builder::new()
            .name("kanade-project-start".into())
            .spawn(move || administration.start_projects(&tx));
    }
    {
        let tx = tx.clone();
        fatal(
            Event::FatalThread,
            std::thread::Builder::new()
                .name("kanade-calendar".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(Duration::from_secs(60));
                        if tx
                            .send(Work::Date(crate::dates::Calendar::local()))
                            .is_err()
                        {
                            break;
                        }
                    }
                }),
        )?;
    }
    match project_changes {
        Ok(changes) => {
            let tx = tx.clone();
            std::thread::Builder::new()
                .name("kanade-project-reload".into())
                .spawn(move || {
                    // What a load leaves out is looked for again by itself.
                    while let Ok(changed) = changes.wait(Duration::from_secs(3600)) {
                        if changed {
                            projects.request(&tx);
                        }
                    }
                })
                .inspect_err(|_| record(Event::FatalThread))?;
        }
        #[allow(clippy::print_stderr, reason = "fixed message without project data")]
        Err(_) => eprintln!("project notifications unavailable; explicit reload required"),
    }
    let (quiet, rest) = mpsc::sync_channel(1);
    if administration.may_read_again() {
        let administration = administration.clone();
        let tx = tx.clone();
        // Reading the files is not for the thread that takes the keys, nor
        // for a moment in which somebody types.
        let _ = std::thread::Builder::new()
            .name("kanade-read-again".into())
            .spawn(move || {
                administration.read_words_soon(&tx);
                while rest.recv().is_ok() && administration.read_again(&tx) {}
            });
    }
    let connections = Arc::new(Mutex::new(Connections::default()));
    let editing = connections.clone();
    // The start is over. However long it took, the first peer is no later than
    // any other, and it can be there as soon as the next thread runs.
    engine.progress.rest();
    let progress = engine.progress.clone();
    std::thread::Builder::new()
        .name(Thread::LISTENER.into())
        .spawn(move || {
            let engine = tx.clone();
            let mut pool = ConnectionThreads::new(move |stream| {
                let _ = serve_connection(stream, &engine, &administration, &connections, &progress);
            });
            let mut admit = |stream| {
                if let Err(event) = pool.admit(stream) {
                    record(event);
                }
            };
            // One peer that cannot be accepted says nothing about the next.
            // Only a listener that stays unable to take one, or whose socket
            // nobody can find any more, ends the engine, so that a new process
            // can take the endpoint: a process nobody can connect to is worse
            // than none. This is the listener's to notice. The thread that owns
            // the engine can be busy for long, and may never be idle.
            const ATTEMPTS: u32 = 10;
            let mut failures = 0;
            loop {
                match listener.accept() {
                    Ok(stream) => {
                        failures = 0;
                        admit(stream);
                    }
                    Err(Refusal::Peer(_)) => {
                        failures = 0;
                        record(Event::ConnectionRejected);
                    }
                    Err(Refusal::Listener(_)) => {
                        record(Event::ListenerFailed);
                        failures += 1;
                        if failures == ATTEMPTS {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100) * failures);
                    }
                    #[cfg(unix)]
                    Err(Refusal::Lost(reason)) => {
                        record_with(Event::SocketLost, Detail::Reason(reason));
                        break;
                    }
                }
            }
            let _ = tx.send(Work::ListenerLost);
        })
        .inspect_err(|_| record(Event::FatalThread))?;
    record(Event::EngineStarted);
    let mut last_sync = Instant::now();
    let mut storm = Storm::default();
    loop {
        // Only here does the thread rest. What ends this function, and what is
        // done after it, still belongs to the last turn: a process that does
        // not get to its end is as useless as one that is stuck before.
        engine.progress.rest();
        let work = rx.recv_timeout(Duration::from_secs(5));
        engine.progress.begin(turn_of(&work));
        if matches!(work, Err(mpsc::RecvTimeoutError::Timeout)) {
            let _ = quiet.try_send(());
        }
        match contain(
            || turn(&mut engine, work, &mut last_sync, &editing),
            &mut storm,
        )? {
            Some(Flow::Continue) => {}
            Some(Flow::Stop) => return Ok(()),
            None => {
                // Any session may hold state from the interrupted turn.
                // Dropping them all and replacing the worker is the recovery
                // every frontend already handles: it holds its composition
                // and restores it on a new connection.
                recover(&mut engine, &editing, &mut last_sync)?;
                record(Event::RecoveredFromPanic);
            }
        }
    }
}
/// One item of work on the thread that owns the engine.
fn turn(
    engine: &mut Engine<RustBackend>,
    work: Result<Work, mpsc::RecvTimeoutError>,
    last_sync: &mut Instant,
    connections: &Mutex<Connections>,
) -> anyhow::Result<Flow> {
    // An abandoned open, a close, or a request can have more work to do
    // before the next queued peer gets a turn. It has only the time left
    // from this turn, even when the first reply was already sent.
    let until = Instant::now() + ipc::WORKER_TIMEOUT;
    let input = engine.input;
    match work {
        Ok(Work::Date(date)) => engine.set_calendar(date),
        Ok(Work::Words(words)) => words.execute(engine),
        Ok(Work::Projects(projects, ack)) => {
            engine.set_projects(projects);
            let _ = ack.send(());
        }
        Ok(Work::Learning(learning)) => engine.set_learning(learning),
        Ok(Work::Configure(settings, projects, ack)) => {
            if let Some(projects) = projects {
                engine.set_projects(projects);
            }
            let change = engine.configure(settings);
            let _ = ack.send(change);
            if change == InputChange::Failed {
                recover(engine, connections, last_sync)?;
            }
        }
        Ok(Work::WorkerRunning(reply)) => {
            let _ = reply.send(Some(engine.worker_healthy()));
        }
        Ok(Work::Open(hello, origin, deadline, reply)) => {
            if Instant::now() > deadline {
                // The connection has given up or is about to: while a worker
                // is replaced this thread serves nobody. A session opened now
                // would cost worker calls and be closed again unused.
                record(Event::RequestExpiredInQueue);
                let _ = reply.send(Err(failure::Code::Unavailable));
                return Ok(Flow::Continue);
            }
            let result = engine.open_from(&hello, origin);
            engine.progress.answered();
            if let Err(mpsc::SendError(Ok(welcome))) = reply.send(result) {
                // The handshake timed out while waiting for the engine.
                // No connection took ownership of the session.
                record(Event::RequestAbandonedByConnection);
                engine.close_by(welcome.connection, until);
            }
            if !engine.worker_healthy() {
                recover(engine, connections, last_sync)?;
            }
        }
        Ok(Work::Request(id, request, deadline, reply)) => {
            // Only what somebody waits for can come too late. Nobody waits for
            // an acknowledgement, and it tells what the document already shows.
            // One for a session that is over finds none, as ever.
            if !acknowledges(&request) && Instant::now() > deadline {
                // Refused before any of it ran; the session is unchanged.
                record(Event::RequestExpiredInQueue);
                let _ = reply.send(Err(failure::Code::Unavailable));
                return Ok(Flow::Continue);
            }
            #[cfg(feature = "fault-injection")]
            let request = fault::meet(request);
            let result = engine.handle(id, request);
            engine.progress.answered();
            // Only a worker that stopped answering is replaced. Replacing
            // it ends every composition, so a failure confined to one
            // session must not do that to the others.
            let _ = reply.send(result);
            if !engine.worker_healthy() {
                recover(engine, connections, last_sync)?;
            }
        }
        Ok(Work::Close(id)) => {
            engine.close_by(id, until);
            if !engine.worker_healthy() {
                recover(engine, connections, last_sync)?;
            }
        }
        Ok(Work::ListenerLost) => {
            let _ = engine.sync();
            let _ = engine.flush_learning();
            return fatal(
                Event::FatalListenerLost,
                Err(io::Error::from(io::ErrorKind::BrokenPipe)),
            );
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if !engine.worker_healthy() {
                recover(engine, connections, last_sync)?;
            } else if sync_due(
                last_sync,
                engine.last_activity,
                engine.composing(),
                Instant::now(),
            ) {
                if engine.sync().is_err() {
                    record(Event::SyncFailed);
                }
                *last_sync = Instant::now();
            }
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = engine.sync();
            fatal(Event::FatalLearningFlush, engine.flush_learning())?;
            return Ok(Flow::Stop);
        }
    }
    // Applying input settings syncs the worker. A settings edit that leaves
    // the input unchanged does not.
    if engine.input != input {
        *last_sync = Instant::now();
    }
    Ok(Flow::Continue)
}
/// The only request whose peer expects no reply.
fn acknowledges(request: &Request) -> bool {
    matches!(request.body, Some(request::Body::Ack(_)))
}
/// Ends a connection whose handshake or request was refused, and says so
/// unless the peer expects no reply. A frontend from before the refusal of a
/// handshake takes every reply but a welcome for a failed one.
fn refuse(
    stream: &mut NativeStream,
    request: RequestKind,
    code: failure::Code,
    one_way: bool,
) -> io::Result<()> {
    record_with(Event::RequestRejected, Detail::Rejected { request, code });
    if !one_way {
        #[cfg(windows)]
        stream.begin(ipc::KEY_TIMEOUT);
        ipc::send(
            stream,
            &Response {
                body: Some(response::Body::Failure(Failure { code: code as i32 })),
            },
        )?;
    }
    Err(io::ErrorKind::InvalidData.into())
}
fn serve_connection(
    mut stream: NativeStream,
    tx: &SyncSender<Work>,
    admin: &Arc<admin::Administration>,
    connections: &Mutex<Connections>,
    progress: &Progress,
) -> io::Result<()> {
    #[cfg(unix)]
    verify_peer(&stream).inspect_err(|_| record(Event::ConnectionRejected))?;
    #[cfg(unix)]
    stream.set_read_timeout(Some(ipc::FRAME_TIMEOUT))?;
    #[cfg(unix)]
    stream.set_write_timeout(Some(ipc::KEY_TIMEOUT))?;
    #[cfg(windows)]
    stream.begin(ipc::FRAME_TIMEOUT);
    let first: Request = ipc::receive(&mut stream)?;
    let kind = first.diagnostic_kind();
    let hello = match first.body {
        Some(request::Body::RuntimeStatus(_)) => {
            return ipc::send(
                &mut stream,
                &Response {
                    body: Some(response::Body::RuntimeStatus(admin.runtime_status(tx))),
                },
            );
        }
        Some(request::Body::FrontendPanic(report)) => {
            // The input method of macOS records its own panics and sends none.
            #[cfg(unix)]
            let sandboxed = true;
            #[cfg(windows)]
            let sandboxed = stream.peer_is_sandboxed();
            admin.frontend_panics.record(&report, sandboxed);
            return ipc::send(
                &mut stream,
                &Response {
                    body: Some(response::Body::Ack(true)),
                },
            );
        }
        Some(request::Body::Hello(hello)) => hello,
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    if hello.management_only {
        let version = negotiate(&hello).ok_or(io::ErrorKind::InvalidData)?;
        ipc::send(
            &mut stream,
            &Response {
                body: Some(response::Body::Welcome(Welcome {
                    version,
                    ..Default::default()
                })),
            },
        )?;
        #[cfg(windows)]
        stream.begin(ipc::FRAME_TIMEOUT);
        let Some(request::Body::Manage(manage)) = ipc::receive::<Request, _>(&mut stream)?.body
        else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        return serve_management(&mut stream, &manage, tx, admin);
    }
    #[cfg(windows)]
    let origin = if stream.peer_is_sandboxed() {
        Origin::Sandbox
    } else {
        Origin::Desktop {
            program: stream.peer_program(),
        }
    };
    #[cfg(unix)]
    let origin = Origin::default();
    // A frontend holds up its host until the welcome comes, and tries again
    // with every key. While the engine's thread is on one long turn, only the
    // handshake that came early in it waits.
    if progress.overdue() {
        return refuse(&mut stream, kind, failure::Code::Unavailable, false);
    }
    // Transfer ownership directly to the waiting connection. A buffered
    // welcome could be dropped after recv_timeout without closing its session.
    let (reply, response) = mpsc::sync_channel(0);
    tx.try_send(Work::Open(
        hello,
        origin,
        Instant::now() + ipc::QUEUE_TIMEOUT,
        reply,
    ))
    .map_err(|_| io::ErrorKind::WouldBlock)?;
    match response
        .recv_timeout(ipc::REQUEST_TIMEOUT)
        .map_err(|_| io::ErrorKind::TimedOut)?
    {
        Ok(welcome) => serve_session(stream, welcome, tx, admin, connections, progress),
        Err(code) => refuse(&mut stream, kind, code, false),
    }
}

/// How long a connection waits for the engine to take up an acknowledgement
/// before it reads on. Its peer does not wait for the answer. What the peer
/// sends next would, for as long as the engine is on something else.
const ACKNOWLEDGED_WITHIN: Duration = Duration::from_millis(100);

fn serve_session(
    stream: NativeStream,
    welcome: Welcome,
    tx: &SyncSender<Work>,
    admin: &Arc<admin::Administration>,
    connections: &Mutex<Connections>,
    progress: &Progress,
) -> io::Result<()> {
    let id = welcome.connection;
    let _leaving = Leaving(tx, id);
    // Drop the stream before Leaving queues Close. During a long idle sync,
    // even that send can block on a full queue after the peer's wait ends.
    let mut stream = stream;
    connections
        .lock()
        .map_err(|_| io::ErrorKind::Other)?
        .admit(id, &stream)?;
    let _admitted = Admitted(connections, id);
    {
        #[cfg(windows)]
        stream.begin(ipc::KEY_TIMEOUT);
        ipc::send(
            &mut stream,
            &Response {
                body: Some(response::Body::Welcome(welcome)),
            },
        )?;
        // The answer to an acknowledgement that the engine is late to take up.
        let mut unanswered = None;
        loop {
            // No limit while the peer is quiet. Once a frame begins, all of it
            // must arrive in time, so a stalled sender cannot hold this
            // thread. Request deadlines are separate and start below.
            #[cfg(unix)]
            let frame = ipc::unix::read_idle_frame(&stream, ipc::FRAME_TIMEOUT)?;
            #[cfg(windows)]
            let frame = stream.read_idle_frame(ipc::FRAME_TIMEOUT)?;
            let Some(frame) = frame else {
                break;
            };
            #[cfg(windows)]
            stream.begin(ipc::KEY_TIMEOUT);
            let request: Request = ipc::decode(&frame)?;
            if matches!(request.body, Some(request::Body::Close(_))) {
                break;
            }
            if let Some(request::Body::Manage(manage)) = request.body.as_ref() {
                serve_management(&mut stream, manage, tx, admin)?;
                continue;
            }
            let one_way = acknowledges(&request);
            let kind = request.diagnostic_kind();
            // As for a handshake: it would wait to be refused. Nobody waits for
            // an acknowledgement, and the engine takes it up when it can.
            if !one_way && progress.overdue() {
                return refuse(&mut stream, kind, failure::Code::Unavailable, false);
            }
            // One follows a reply, and no reply comes before the engine has
            // taken up the last one. So each connection has one waiting at most.
            if one_way && unanswered.is_some() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let (reply, response) = mpsc::sync_channel(1);
            tx.try_send(Work::Request(
                id,
                request,
                Instant::now() + ipc::QUEUE_TIMEOUT,
                reply,
            ))
            .map_err(|_| io::ErrorKind::WouldBlock)?;
            let limit = if one_way {
                ACKNOWLEDGED_WITHIN
            } else {
                // Longer than the queue limit plus the request's worker budget,
                // so an answer or a refusal normally arrives first.
                ipc::REQUEST_TIMEOUT
            };
            let mut answer = match response.recv_timeout(limit) {
                Ok(answer) => answer,
                Err(mpsc::RecvTimeoutError::Timeout) if one_way => {
                    unanswered = Some(response);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    record(Event::RequestAbandonedByConnection);
                    return Err(io::ErrorKind::TimedOut.into());
                }
                // A reply that was dropped unsent means the turn handling it
                // was interrupted. That is recorded where it happened, and the
                // frontend learns of it at once from its closed connection.
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::ErrorKind::ConnectionAborted.into());
                }
            };
            // The engine takes the requests of a connection in turn. One that
            // came before this has its answer, and the session ends with it.
            if let Some(Ok(Err(code))) = unanswered.take().map(|late| late.try_recv()) {
                answer = Err(code);
            }
            #[cfg(windows)]
            stream.begin(ipc::KEY_TIMEOUT);
            match answer {
                Ok(Some(reply)) => ipc::send(&mut stream, &reply)?,
                Ok(None) if one_way => {}
                Ok(None) => return Err(io::ErrorKind::InvalidData.into()),
                // The session ends even if the peer expects no reply or
                // has already disconnected before the failure can be sent.
                Err(code) => return refuse(&mut stream, kind, code, one_way),
            }
        }
        Ok(())
    }
}

fn serve_management(
    stream: &mut NativeStream,
    manage: &Manage,
    tx: &SyncSender<Work>,
    admin: &Arc<admin::Administration>,
) -> io::Result<()> {
    #[cfg(windows)]
    stream
        .verify_management_peer("kanade-ui.exe")
        .inspect_err(|_| record(Event::ManagementRefused))?;
    let body = admin.response(manage, tx)?;
    #[cfg(windows)]
    stream.begin(Duration::from_secs(5));
    ipc::send(stream, &Response { body: Some(body) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How long a test waits for the learning thread when it is not about that
    /// wait. Beside many other writers a synced write can outlast the five
    /// seconds of a request.
    const PATIENT: std::time::Duration = std::time::Duration::from_secs(60);
    #[test]
    fn unreadable_settings_do_not_bypass_dictionary_verification() {
        let data = tempfile::tempdir().unwrap();
        let settings = settings_file(data.path());
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let broken = "learning = ";
        std::fs::write(&settings, broken).unwrap();
        let endpoint = data.path().join("run/engine.sock");
        let missing = data.path().join("missing.knd");
        let error = serve_backend(&endpoint, data.path(), Arc::default(), || {
            RustBackend::load(&missing)
        })
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!endpoint.exists());
        assert_eq!(std::fs::read_to_string(settings).unwrap(), broken);
    }
    #[test]
    fn an_abandoned_handshake_releases_its_session() {
        let worker = RustBackend::new(
            kanade_converter::Dictionary::parse("1\n0\n", &["あ\t0\t0\t1\t亜\n"]).unwrap(),
        );
        let mut engine = Engine::new(worker, None);
        let first_epoch = engine.next_epoch;
        let hello = Hello {
            min_version: CURRENT_VERSION,
            max_version: CURRENT_VERSION,
            ..Default::default()
        };
        let (tx, rx) = mpsc::sync_channel(0);
        drop(rx);
        let admitted = Instant::now() + ipc::QUEUE_TIMEOUT;
        let work = Work::Open(hello, Origin::default(), admitted, tx);
        turn(
            &mut engine,
            Ok(work),
            &mut Instant::now(),
            &Mutex::default(),
        )
        .unwrap();
        assert!(engine.sessions.is_empty());
        // A session was opened for it, and closed when nobody took it.
        assert_eq!(engine.next_epoch, first_epoch + 1);
    }
    #[test]
    fn expired_close_releases_the_local_session_immediately() {
        let worker = RustBackend::new(
            kanade_converter::Dictionary::parse("1\n0\n", &["あ\t0\t0\t1\t亜\n"]).unwrap(),
        );
        let mut engine = Engine::new(worker, None);
        let hello = Hello::for_input();
        let kept = engine.open(&hello).unwrap();
        let closed = engine.open(&hello).unwrap();
        // Local cleanup never waits for another turn, even with an expired deadline.
        engine.close_by(closed.connection, Instant::now());
        assert!(engine.unsent_deletes.is_empty());
        assert!(!engine.sessions.contains_key(&closed.connection));
        assert!(engine.worker_healthy());
        engine.open(&hello).unwrap();
        assert!(engine.unsent_deletes.is_empty());
        assert!(engine.sessions.contains_key(&kept.connection));
    }
    #[test]
    fn a_handshake_that_waited_too_long_opens_no_session() {
        let worker = RustBackend::new(
            kanade_converter::Dictionary::parse("1\n0\n", &["あ\t0\t0\t1\t亜\n"]).unwrap(),
        );
        let mut engine = Engine::new(worker, None);
        let first_epoch = engine.next_epoch;
        let hello = Hello {
            min_version: CURRENT_VERSION,
            max_version: CURRENT_VERSION,
            ..Default::default()
        };
        // It reached the engine's thread only after the limit for queued
        // work, as it does while that thread replaces a worker.
        let (tx, rx) = mpsc::sync_channel(1);
        let expired = Instant::now() - Duration::from_millis(1);
        let work = Work::Open(hello, Origin::default(), expired, tx);
        turn(
            &mut engine,
            Ok(work),
            &mut Instant::now(),
            &Mutex::default(),
        )
        .unwrap();
        assert_eq!(rx.try_recv(), Ok(Err(failure::Code::Unavailable)));
        // Nothing was opened for it: no connection number was used, so no
        // session was created in the worker either.
        assert!(engine.sessions.is_empty());
        assert_eq!(engine.next_epoch, first_epoch);
        // One that is taken up in time is opened as before.
        let (tx, rx) = mpsc::sync_channel(1);
        let deadline = Instant::now() + ipc::QUEUE_TIMEOUT;
        let work = Work::Open(hello, Origin::default(), deadline, tx);
        turn(
            &mut engine,
            Ok(work),
            &mut Instant::now(),
            &Mutex::default(),
        )
        .unwrap();
        let welcome = rx.try_recv().unwrap().unwrap();
        assert_eq!(welcome.connection, first_epoch + 1);
        assert!(engine.sessions.contains_key(&welcome.connection));
    }
    #[test]
    fn history_sync_waits_for_an_open_composition_but_not_for_ever() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut last = start;
        assert!(!sync_due(&mut last, at(1), false, at(29)));
        assert!(sync_due(&mut last, at(1), false, at(30)));
        assert!(!sync_due(&mut last, at(1), true, at(30)));
        assert!(!sync_due(&mut last, at(1), true, at(299)));
        assert!(sync_due(&mut last, at(1), true, at(300)));
    }
    #[test]
    fn idle_periods_need_no_sync_and_do_not_age_the_next_composition() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut last = start;
        assert!(!sync_due(&mut last, start, false, at(30)));
        assert!(!sync_due(&mut last, start, false, at(600)));
        assert!(!sync_due(&mut last, at(601), true, at(630)));
        assert!(sync_due(&mut last, at(601), false, at(635)));
    }
    #[test]
    fn startup_loads_the_learning_store_during_worker_start() {
        let (entered, wait) = mpsc::channel();
        let (backend, learning) = start_with_data(
            || {
                entered.send(()).unwrap();
                42
            },
            || {
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                Err::<(), _>(io::ErrorKind::InvalidData)
            },
        );
        assert_eq!(backend, Err(io::ErrorKind::InvalidData));
        assert_eq!(learning, 42);
        assert!(wait.try_recv().is_err());
    }
    #[test]
    fn startup_queues_project_terms_ahead_of_the_first_connection() {
        let managed = Managed::new(&[]);
        let folder = managed.approve_project();
        write_generation(&folder, 1, "First");
        kanade_indexer::write_json(&folder.join("current.json"), &1u64).unwrap();
        let settings = config::Config {
            project_dictionary: true,
            ..Default::default()
        };
        let (tx, rx) = mpsc::sync_channel(4);
        // Connections enter the same queue, and only once this has returned.
        let start = || {
            let work = rx.recv_timeout(Duration::from_secs(60));
            let Ok(Work::Projects(catalog, ack)) = work else {
                panic!("the dictionary was not read during the start");
            };
            ack.send(()).unwrap();
            catalog
        };
        let data = managed.data.path();
        let (catalog, _, projects) = prepare(data, &settings, Instant::now(), &tx, start);
        assert_eq!(catalog.lookup("com.example.Editor", "サンプル"), ["First"]);
        let settled = projects.settled(Duration::from_secs(60));
        assert_eq!(settled, Some(projects::Outcome::Loaded));
    }
    #[test]
    fn startup_goes_on_while_an_approved_folder_does_not_answer() {
        let managed = Managed::new(&[]);
        let data = managed.data.path();
        let folder = managed.approve_project();
        write_generation(&folder, 1, "First");
        kanade_indexer::write_json(&folder.join("current.json"), &1u64).unwrap();
        std::thread::scope(|scope| {
            let held = kanade_indexer::fault::hold(&data.join("source"));
            let started = |enabled| {
                let settings = config::Config {
                    project_dictionary: enabled,
                    ..Default::default()
                };
                let (tx, rx) = mpsc::sync_channel(4);
                let (done, prepared) = mpsc::channel();
                let until = Instant::now();
                scope.spawn(move || {
                    done.send(prepare(data, &settings, until, &tx, || 42))
                        .unwrap();
                });
                let (backend, learning, projects) = prepared
                    .recv_timeout(Duration::from_secs(30))
                    .expect("the start waits for a folder");
                assert_eq!(backend, 42);
                assert!(learning.unwrap().is_ok());
                assert!(rx.try_recv().is_err());
                (projects, rx)
            };
            // With the setting off there is nothing to wait for later either.
            let (projects, _rx) = started(false);
            assert_eq!(
                projects.settled(Duration::ZERO),
                Some(projects::Outcome::Off)
            );
            // With it on, connections can be accepted before the folder
            // answers. The dictionary follows once it does.
            let (projects, rx) = started(true);
            assert_eq!(projects.settled(Duration::ZERO), None);
            drop(held);
            let Ok(Work::Projects(catalog, ack)) = rx.recv_timeout(Duration::from_secs(60)) else {
                panic!("the dictionary did not follow");
            };
            assert_eq!(catalog.lookup("com.example.Editor", "サンプル"), ["First"]);
            ack.send(()).unwrap();
            let settled = projects.settled(Duration::from_secs(60));
            assert_eq!(settled, Some(projects::Outcome::Loaded));
        });
    }
    #[test]
    fn a_failed_loader_thread_reads_the_store_on_the_caller() {
        let caller = std::thread::current().id();
        let result = finish_load(Err(io::ErrorKind::WouldBlock.into()), || {
            std::thread::current().id()
        });
        assert_eq!(result, caller);
    }
    #[test]
    fn files_that_cannot_be_read_neither_stop_the_engine_nor_are_written() {
        let data = tempfile::tempdir().unwrap();
        let settings = load_settings(data.path(), Instant::now());
        let learning = open_learning(data.path(), Instant::now()).unwrap();
        assert!(settings.unwrap().learning, "a first start has the defaults");
        assert!(learning.is_ok());
        drop(learning);
        let settings_file = data.path().join("kanade/settings.toml");
        let learning_file = data.path().join("kanade/learning.json");
        std::fs::create_dir_all(settings_file.parent().unwrap()).unwrap();
        for (settings_text, learning_text) in [
            // A newer version wrote a setting this one does not know.
            (
                "learning = true\nfrom_a_newer_version = 1\n",
                "{\"records\":{",
            ),
            // Both files end in the middle of a value.
            ("learning = true\nfont_size = ", "{\"records\":[{\"id\":"),
        ] {
            std::fs::write(&settings_file, settings_text).unwrap();
            std::fs::write(&learning_file, learning_text).unwrap();
            // Nobody holds the files, so there is nothing to wait for.
            let started = Instant::now();
            let settings = load_settings(data.path(), started + BUSY_FILES);
            let learning = open_learning(data.path(), started + BUSY_FILES).unwrap();
            assert!(started.elapsed() < BUSY_FILES);
            let invalid = |file| Unread {
                file,
                reason: Reason::InvalidContents,
            };
            assert_eq!(settings.err(), Some(invalid(StoredFile::Settings)));
            assert_eq!(learning.err(), Some(invalid(StoredFile::Learning)));
            assert_eq!(
                std::fs::read_to_string(&settings_file).unwrap(),
                settings_text
            );
            assert_eq!(
                std::fs::read_to_string(&learning_file).unwrap(),
                learning_text
            );
        }
    }
    fn legacy_learning_store() -> serde_json::Value {
        serde_json::json!({
            "next_id": 1,
            "records": {"1": {
                "id": 1, "time": 42, "vocabulary": false,
                "correction": {"reading": "こうせい", "accepted": "校正", "evidence": "Weak"}
            }}
        })
    }
    #[test]
    fn unknown_learning_fields_disable_only_learning_and_preserve_the_file() {
        let data = tempfile::tempdir().unwrap();
        let path = learning_file(data.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for pointer in ["", "/records/1", "/records/1/correction"] {
            let mut store = legacy_learning_store();
            store.pointer_mut(pointer).unwrap()["future_counter"] = 7.into();
            let original = serde_json::to_vec_pretty(&store).unwrap();
            std::fs::write(&path, &original).unwrap();
            let settings = load_settings(data.path(), Instant::now());
            let learning = open_learning(data.path(), Instant::now()).unwrap();
            assert!(settings.unwrap().learning);
            let unreadable = learning.is_err();
            drop(learning);
            assert_eq!(std::fs::read(&path).unwrap(), original, "at {pointer:?}");
            assert!(unreadable, "at {pointer:?}");
        }
    }
    #[test]
    fn legacy_learning_records_can_still_be_read_and_saved() {
        let data = tempfile::tempdir().unwrap();
        let path = learning_file(data.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut expected = legacy_learning_store();
        std::fs::write(&path, expected.to_string()).unwrap();
        let learning = open_learning(data.path(), Instant::now()).unwrap();
        let learning = learning.unwrap();
        learning.flush_with_timeout(PATIENT).unwrap();
        drop(learning);

        expected["blocked"] = serde_json::json!([]);
        let record = &mut expected["records"]["1"];
        record["selection_count"] = 0.into();
        record["last_selected"] = 0.into();
        record["correction"]["rejected"] = serde_json::Value::Null;
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved, expected);
    }
    #[test]
    fn only_a_file_in_use_is_tried_again_and_for_no_longer_than_allowed() {
        let unread = |reason| Unread {
            file: StoredFile::Settings,
            reason,
        };
        let mut attempts = 0;
        // It is let go before the third attempt.
        let read = once_free(Instant::now() + BUSY_FILES, |_| {
            attempts += 1;
            if attempts < 3 {
                return Err(unread(Reason::InUse));
            }
            Ok(attempts)
        });
        assert_eq!(read, Ok(3));
        // Each attempt knows how the one before it ended. A file that was
        // there and is gone is waited for like one in use.
        let mut told = vec![];
        let read = once_free(Instant::now() + BUSY_FILES, |before| {
            told.push(before);
            match told.len() {
                1 => Err(unread(Reason::InUse)),
                2 => Err(unread(Reason::NotFound)),
                _ => Ok(()),
            }
        });
        assert_eq!(read, Ok(()));
        let ended = [Reason::InUse, Reason::NotFound].map(|reason| Some(unread(reason)));
        assert_eq!(told, [None, ended[0], ended[1]]);
        for reason in Reason::ALL {
            // The span is over, or waiting would not help.
            let left = if reason == Reason::InUse {
                Duration::ZERO
            } else {
                BUSY_FILES
            };
            let mut attempts = 0;
            let read = once_free(Instant::now() + left, |_| {
                attempts += 1;
                Err::<(), _>(unread(reason))
            });
            assert_eq!((read, attempts), (Err(unread(reason)), 1));
        }
        // Two files that stay in use share the span.
        let started = Instant::now();
        let span = Duration::from_millis(400);
        for _ in 0..2 {
            let read = once_free(started + span, |_| Err::<(), _>(unread(Reason::InUse)));
            assert_eq!(read, Err(unread(Reason::InUse)));
            assert!(started.elapsed() >= span);
        }
        assert!(started.elapsed() < BUSY_FILES);
    }
    #[test]
    fn only_a_file_that_was_never_there_makes_a_first_start() {
        use StoredFile::{Learning, LearningJournal, Settings};
        let data = tempfile::tempdir().unwrap();
        let settings = settings_file(data.path());
        let learning = learning_file(data.path());
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        assert!(read_settings(&settings, None).unwrap().learning);
        let records = |before| read_learning(&learning, before).map(|s| s.records().count());
        assert_eq!(records(None), Ok(0));
        let after = |file, reason| Some(Unread { file, reason });
        for reason in [Reason::InUse, Reason::PermissionDenied, Reason::NotFound] {
            let read = read_settings(&settings, after(Settings, reason));
            assert_eq!(read.err(), after(Settings, Reason::NotFound));
            let gone = after(Learning, Reason::NotFound);
            assert_eq!(records(after(Learning, reason)).err(), gone);
        }
        // Whoever removes contents that cannot be used asks for the defaults.
        let broken = after(Settings, Reason::InvalidContents);
        assert!(read_settings(&settings, broken).unwrap().learning);
        // The store is back, and the changes since it was last written are not.
        std::fs::write(&learning, legacy_learning_store().to_string()).unwrap();
        assert_eq!(records(after(Learning, Reason::InUse)), Ok(1));
        let busy = after(LearningJournal, Reason::InUse);
        assert_eq!(
            records(busy).err(),
            after(LearningJournal, Reason::NotFound)
        );
        std::fs::write(learning.with_added_extension("journal"), "").unwrap();
        assert_eq!(records(busy), Ok(1));
    }
    /// Another program reads these files without sharing them, as a scan or a
    /// backup does, and lets them go soon after the engine started.
    #[cfg(windows)]
    #[test]
    fn files_that_were_only_busy_at_start_are_read() {
        use std::{fs::File, os::windows::fs::OpenOptionsExt};
        let data = tempfile::tempdir().unwrap();
        let settings = settings_file(data.path());
        let learning = learning_file(data.path());
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, "font_size = 24.0\n").unwrap();
        std::fs::write(&learning, legacy_learning_store().to_string()).unwrap();
        let hold = |file: &Path| {
            let held = File::options().read(true).share_mode(0).open(file).unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                drop(held);
            })
        };
        let release = hold(&settings);
        let read = load_settings(data.path(), Instant::now() + BUSY_FILES);
        assert_eq!(read.unwrap().font_size, 24.0);
        release.join().unwrap();
        let release = hold(&learning);
        let read = open_learning(data.path(), Instant::now() + BUSY_FILES).unwrap();
        let records = read.unwrap().read(|store| store.records().count());
        assert_eq!(records, Some(1));
        release.join().unwrap();
    }
    /// Another program replaces these files while the engine starts: it has one
    /// open, takes it away and puts it back.
    #[cfg(windows)]
    #[test]
    fn files_that_are_replaced_during_the_start_are_waited_for() {
        use std::{fs::File, os::windows::fs::OpenOptionsExt};
        const FILE_SHARE_DELETE: u32 = 4;
        let data = tempfile::tempdir().unwrap();
        let settings = settings_file(data.path());
        let learning = learning_file(data.path());
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, "font_size = 24.0\nlearning = false\n").unwrap();
        std::fs::write(&learning, legacy_learning_store().to_string()).unwrap();
        let replace = |file: &Path| {
            let mut options = File::options();
            options.read(true).share_mode(FILE_SHARE_DELETE);
            let held = options.open(file).unwrap();
            let (file, aside) = (file.to_owned(), file.with_added_extension("aside"));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                std::fs::rename(&file, &aside).unwrap();
                drop(held);
                std::thread::sleep(Duration::from_millis(300));
                std::fs::rename(&aside, &file).unwrap();
            })
        };
        let replacing = replace(&settings);
        let read = load_settings(data.path(), Instant::now() + BUSY_FILES);
        replacing.join().unwrap();
        // The defaults learn.
        assert_eq!(read.map(|s| (s.font_size, s.learning)), Ok((24.0, false)));
        let replacing = replace(&learning);
        let read = open_learning(data.path(), Instant::now() + BUSY_FILES).unwrap();
        replacing.join().unwrap();
        let records = read.unwrap().read(|store| store.records().count());
        assert_eq!(records, Some(1));
    }
    /// An administration over a data directory of which the engine could not
    /// read everything, and what it hands to the engine.
    struct Rereading {
        data: tempfile::TempDir,
        admin: Arc<admin::Administration>,
        tx: SyncSender<Work>,
        engine: std::thread::JoinHandle<Handed>,
    }
    #[derive(Default)]
    struct Handed {
        settings: Vec<config::Config>,
        learning: Vec<LearningService>,
        /// What is registered for あい, as far as the engine knows.
        words: Vec<String>,
    }
    impl Rereading {
        /// `populate` leaves the files as the engine finds them.
        fn start(populate: impl FnOnce(&Path)) -> Self {
            let data = tempfile::tempdir().unwrap();
            let folder = data.path().join("kanade");
            std::fs::create_dir(&folder).unwrap();
            populate(&folder);
            let settings = load_settings(data.path(), Instant::now());
            let learning = open_learning(data.path(), Instant::now()).unwrap();
            let words = dictionary::read(data.path()).map(|words| words.is_some());
            let mut admin = admin::Administration::new(
                data.path().to_owned(),
                settings.clone().ok(),
                learning.clone().ok(),
                Projects::new(data.path(), false),
                kanade_llm::Manager::open(folder.join("llm"), data.path().join("no-worker"), false),
            );
            admin.note_unread(settings.err(), learning.err(), words);
            let (tx, rx) = mpsc::sync_channel::<Work>(4);
            let engine = std::thread::spawn(move || {
                let mut handed = Handed::default();
                let mut engine = small_engine();
                while let Ok(work) = rx.recv() {
                    match work {
                        Work::Configure(settings, _, ack) => {
                            handed.settings.push(settings);
                            let _ = ack.send(InputChange::Applied);
                        }
                        Work::Learning(learning) => handed.learning.push(learning),
                        Work::Words(words) => words.execute(&mut engine),
                        _ => panic!("nothing else was asked for"),
                    }
                }
                handed.words = registered(&engine);
                handed
            });
            Self {
                data,
                admin: Arc::new(admin),
                tx,
                engine,
            }
        }
        fn file(&self, name: &str) -> PathBuf {
            self.data.path().join("kanade").join(name)
        }
        fn ask(&self, action: manage::Action) -> Management {
            let request = Manage {
                action: action as i32,
                ..Default::default()
            };
            self.admin.handle(&request, &self.tx).unwrap()
        }
        /// What the engine was handed, once nothing more can come.
        fn handed(self) -> Handed {
            drop(self.tx);
            self.engine.join().unwrap()
        }
    }
    #[test]
    fn files_that_could_not_be_opened_are_read_later_without_being_asked_for() {
        use manage::Action::{GetSettings, ListLearning};
        const SETTINGS: &str = "font_size = 24.0\nlearning = false\n";
        // A folder cannot be read as a file, on any system, whoever asks.
        let names = ["settings.toml", "learning.json"];
        let rereading = Rereading::start(|folder| {
            for name in names {
                std::fs::create_dir(folder.join(name)).unwrap();
            }
        });
        let admin = rereading.admin.clone();
        assert!(admin.may_read_again());
        assert!(admin.read_again(&rereading.tx), "both are still there");
        let unavailable = |reply: &Management| {
            assert_eq!(reply.settings(), StoreState::Unreadable);
            assert_eq!(reply.learning(), StoreState::Unreadable);
            let unavailable = StoreProblem::Unavailable;
            assert_eq!(reply.settings_problem(), unavailable);
            assert_eq!(reply.learning_problem(), unavailable);
            let shown = [&reply.settings_file, &reply.learning_file];
            assert_eq!(shown.map(PathBuf::from), names.map(|n| rereading.file(n)));
        };
        unavailable(&rereading.ask(GetSettings));
        // Whoever replaces the files has taken the old ones away. Settings
        // that may say so must not be taken for the defaults, which learn, and
        // no new store may begin in place of the old one.
        for name in names {
            std::fs::remove_dir(rereading.file(name)).unwrap();
        }
        assert!(admin.read_again(&rereading.tx));
        unavailable(&rereading.ask(ListLearning));
        unavailable(&rereading.ask(GetSettings));
        assert!(!rereading.file("learning.json").exists());
        // They are back.
        std::fs::write(rereading.file("settings.toml"), SETTINGS).unwrap();
        let store = legacy_learning_store().to_string();
        std::fs::write(rereading.file("learning.json"), &store).unwrap();
        assert!(!admin.read_again(&rereading.tx), "nothing is left");
        assert!(!admin.may_read_again());
        let reply = rereading.ask(ListLearning);
        assert_eq!(reply.settings(), StoreState::Read);
        assert_eq!(reply.learning(), StoreState::Read);
        assert_eq!(reply.settings_problem(), StoreProblem::Unspecified);
        assert_eq!(reply.learning_problem(), StoreProblem::Unspecified);
        assert!(reply.settings_file.is_empty() && reply.learning_file.is_empty());
        let records: serde_json::Value = serde_json::from_str(&reply.json).unwrap();
        assert_eq!(records["total"], 1);
        // The engine was handed both, once, and reading wrote nothing.
        admin.read_again(&rereading.tx);
        for (name, text) in [
            ("settings.toml", SETTINGS),
            ("learning.json", store.as_str()),
        ] {
            let now = std::fs::read_to_string(rereading.file(name)).unwrap();
            assert_eq!(now, text);
        }
        drop(admin);
        let handed = rereading.handed();
        assert_eq!(handed.settings.len(), 1);
        assert!(handed.settings[0].font_size == 24.0 && !handed.settings[0].learning);
        assert_eq!(handed.learning.len(), 1);
        let records = handed.learning[0].read(|store| store.records().count());
        assert_eq!(records, Some(1));
    }
    #[test]
    fn a_learning_store_is_taken_up_once_by_whichever_request_finds_it_readable() {
        use manage::Action::ListLearning;
        // The changes since the store was last written cannot be read.
        let store = legacy_learning_store().to_string();
        let rereading = Rereading::start(|folder| {
            std::fs::write(folder.join("learning.json"), &store).unwrap();
            std::fs::create_dir(folder.join("learning.json.journal")).unwrap();
        });
        let reply = rereading.ask(ListLearning);
        assert_eq!(reply.settings(), StoreState::Read);
        assert_eq!(reply.learning_problem(), StoreProblem::Unavailable);
        // The file that is at fault is named, and not the one beside it.
        let journal = rereading.file("learning.json.journal");
        assert_eq!(PathBuf::from(reply.learning_file), journal);
        // Without them the next ones would take their place.
        std::fs::remove_dir(&journal).unwrap();
        let reply = rereading.ask(ListLearning);
        assert_eq!(reply.learning_problem(), StoreProblem::Unavailable);
        std::fs::write(&journal, "").unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let reply = rereading.ask(ListLearning);
                    assert_eq!(reply.learning(), StoreState::Read);
                });
            }
        });
        let handed = rereading.handed();
        assert!(handed.settings.is_empty());
        assert_eq!(handed.learning.len(), 1);
    }
    #[test]
    fn contents_that_cannot_be_used_wait_for_a_repair_and_for_somebody_to_ask() {
        use manage::Action::GetSettings;
        let broken = ["font_size = ", "{\"records\":{"];
        let rereading = Rereading::start(|folder| {
            std::fs::write(folder.join("settings.toml"), broken[0]).unwrap();
            std::fs::write(folder.join("learning.json"), broken[1]).unwrap();
        });
        let files = ["settings.toml", "learning.json"].map(|name| rereading.file(name));
        assert!(!rereading.admin.may_read_again());
        let reply = rereading.ask(GetSettings);
        assert_eq!(reply.settings_problem(), StoreProblem::Invalid);
        assert_eq!(reply.learning_problem(), StoreProblem::Invalid);
        for (file, text) in files.iter().zip(broken) {
            assert_eq!(std::fs::read_to_string(file).unwrap(), text);
        }
        // A repair that may not be finished is not taken up by itself.
        std::fs::write(&files[0], "font_size = 24.0\n").unwrap();
        std::fs::write(&files[1], legacy_learning_store().to_string()).unwrap();
        assert!(!rereading.admin.read_again(&rereading.tx));
        let reply = rereading.ask(GetSettings);
        assert_eq!(reply.settings(), StoreState::Read);
        // Learning waits for the next start, as before.
        assert_eq!(reply.learning(), StoreState::Unreadable);
        let handed = rereading.handed();
        assert_eq!(handed.settings.len(), 1);
        assert!(handed.learning.is_empty());
    }
    fn small_engine() -> Engine<RustBackend> {
        let words = "あい\t0\t0\t1\t愛\n";
        let dictionary = kanade_converter::Dictionary::parse("1\n0\n", &[words]).unwrap();
        Engine::new(RustBackend::new(dictionary), None)
    }
    /// What the engine offers as registered for あい.
    fn registered(engine: &Engine<RustBackend>) -> Vec<String> {
        let words = engine.backend.personal.values("あい", false);
        words.map(str::to_owned).collect()
    }
    /// An edit that leaves `value` as the only word for あい.
    fn word_edit(data: &Path, value: &str) -> kanade_session::dictionary::Edit {
        use kanade_session::dictionary::{Edit, NewEntry, read};
        let page = read(&data.join("mozc"), 0).unwrap();
        let known = page.entries.first();
        Edit::Upsert {
            revision: page.revision,
            dictionary_index: known.map(|word| word.dictionary_index),
            entry_index: known.map(|word| word.entry_index),
            entry: NewEntry {
                reading: "あい".into(),
                value: value.into(),
                pos: "noun".into(),
                comment: String::new(),
            },
        }
    }
    /// Saves a word as an earlier engine did.
    fn register(data: &Path, value: &str) {
        let edit = word_edit(data, value);
        let mut edit = kanade_session::dictionary::prepare(&data.join("mozc"), edit).unwrap();
        edit.publish().unwrap();
    }
    /// The words were read, and before the engine takes them somebody edits
    /// them. Whoever comes first, the edit stays.
    #[test]
    fn registered_words_that_were_read_before_an_edit_never_take_its_place() {
        for words_first in [false, true] {
            let data = tempfile::tempdir().unwrap();
            register(data.path(), "相");
            let read = dictionary::read_again(data.path()).unwrap();
            let words = dictionary::Words::new(false, true);
            let (tx, rx) = mpsc::sync_channel::<Work>(4);
            let mut engine = small_engine();
            let mut take = |work: Work| {
                turn(
                    &mut engine,
                    Ok(work),
                    &mut Instant::now(),
                    &Mutex::default(),
                )
                .unwrap();
                registered(&engine)
            };
            let service =
                dictionary::Service::start(data.path().join("mozc"), tx.clone(), words.clone())
                    .unwrap();
            let edit = |service: &dictionary::Service| {
                service.submit(word_edit(data.path(), "藍")).unwrap();
            };
            let hand_over = |read| {
                let (words, tx) = (words.clone(), tx.clone());
                std::thread::spawn(move || words.hand_over(read, &tx, Duration::from_secs(30)))
            };
            let next = || rx.recv_timeout(Duration::from_secs(30)).unwrap();
            let used = if words_first {
                let handing = hand_over(read);
                assert_eq!(take(next()), ["相"]);
                handing.join().unwrap();
                edit(&service);
                take(next())
            } else {
                edit(&service);
                assert_eq!(take(next()), ["藍"]);
                let handing = hand_over(read);
                let used = take(next());
                handing.join().unwrap();
                used
            };
            assert_eq!(used, ["藍"]);
            assert!(words.loaded());
        }
    }
    /// An application that stopped with a composition on display, or before it
    /// acknowledged an edit, does not keep the words from the others.
    #[test]
    fn registered_words_read_late_are_taken_beside_a_composition() {
        let data = tempfile::tempdir().unwrap();
        register(data.path(), "相");
        let known = dictionary::Words::new(false, true);
        let mut driven = Driven::start(small_engine());
        let waiting = driven.send(Key {
            text: "a".into(),
            ..Default::default()
        });
        assert!(driven.engine.composing());
        let (tx, rx) = mpsc::sync_channel::<Work>(1);
        let words = dictionary::read_again(data.path()).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| known.hand_over(words, &tx, Duration::from_secs(30)));
            driven.turn(rx.recv().unwrap());
        });
        assert!(known.loaded());
        assert_eq!(registered(&driven.engine), ["相"]);
        // That composition goes on where it was.
        driven.acknowledge(&waiting);
        assert_eq!(displayed(&driven.typed("i")), "あい");
    }
    #[test]
    fn registered_words_that_cannot_be_used_stay_as_they_are_until_somebody_looks() {
        use manage::Action::{GetSettings, ListMozcDictionary};
        let broken = [0xff];
        let rereading = Rereading::start(|folder| {
            let data = folder.parent().unwrap();
            register(data, "相");
            std::fs::write(dictionary::file(data), broken).unwrap();
        });
        let data = rereading.data.path().to_owned();
        let file = dictionary::file(&data);
        let unread = dictionary::read(&data).err().unwrap();
        assert_eq!(unread.reason, Reason::InvalidContents);
        assert_eq!(unread.file, StoredFile::UserDictionary);
        assert!(!rereading.admin.may_read_again());
        rereading.ask(GetSettings);
        assert_eq!(std::fs::read(&file).unwrap(), broken);
        // Without a file none are registered, which is no failure. But one
        // that was there may be about to come back.
        std::fs::remove_file(&file).unwrap();
        assert!(matches!(dictionary::read(&data), Ok(None)));
        let unread = dictionary::read_again(&data).err().unwrap();
        assert_eq!(unread.reason, Reason::NotFound);
        register(&data, "藍");
        rereading.ask(GetSettings);
        // The words that are shown are offered from here on.
        let shown = rereading.ask(ListMozcDictionary);
        assert!(shown.json.contains("藍"));
        assert_eq!(rereading.handed().words, ["藍"]);
    }
    #[test]
    fn registered_words_that_are_being_replaced_are_neither_listed_as_none_nor_edited() {
        use manage::Action::{DictionaryJobStatus, EditMozcDictionary, ListMozcDictionary};
        // The engine read the file when it started, found it in use, or could
        // not use its contents, which somebody has repaired since.
        for reason in [None, Some(Reason::InUse), Some(Reason::InvalidContents)] {
            let data = tempfile::tempdir().unwrap();
            register(data.path(), "相");
            let file = dictionary::file(data.path());
            let aside = data.path().join("aside");
            let mut admin = admin::Administration::new(
                data.path().to_owned(),
                Some(config::Config::default()),
                None,
                Projects::new(data.path(), false),
                kanade_llm::Manager::open(data.path().join("llm"), data.path().join("none"), false),
            );
            let unread = reason.map(|reason| Unread {
                file: StoredFile::UserDictionary,
                reason,
            });
            admin.note_unread(None, None, unread.map_or(Ok(true), Err));
            let admin = Arc::new(admin);
            let (tx, rx) = mpsc::sync_channel::<Work>(4);
            let engine = std::thread::spawn(move || {
                let mut engine = small_engine();
                while let Ok(Work::Words(words)) = rx.recv() {
                    words.execute(&mut engine);
                }
                registered(&engine)
            });
            let ask = |action: manage::Action, json: String| {
                let request = Manage {
                    action: action as i32,
                    json,
                    ..Default::default()
                };
                admin.handle(&request, &tx)
            };
            let listed = || Ok::<_, io::Error>(ask(ListMozcDictionary, String::new())?.json);
            let edited = |edit: kanade_session::dictionary::Edit| -> serde_json::Value {
                let edit = serde_json::to_string(&edit).unwrap();
                let job = ask(EditMozcDictionary, edit).unwrap().json;
                let job: serde_json::Value = serde_json::from_str(&job).unwrap();
                let deadline = Instant::now() + Duration::from_secs(20);
                loop {
                    let jobs = ask(DictionaryJobStatus, String::new()).unwrap().json;
                    let jobs: Vec<serde_json::Value> = serde_json::from_str(&jobs).unwrap();
                    let now = jobs
                        .into_iter()
                        .find(|known| known["id"] == job["id"])
                        .unwrap();
                    if ["ready", "failed"]
                        .iter()
                        .any(|state| now["state"] == *state)
                    {
                        return now;
                    }
                    assert!(Instant::now() < deadline, "{now}");
                    std::thread::sleep(Duration::from_millis(1));
                }
            };
            // Another program has taken the file away, or has begun to write a
            // new one. What is made from that is not to be written over it.
            std::fs::rename(&file, &aside).unwrap();
            for begun in [false, true] {
                if begun {
                    std::fs::write(&file, "").unwrap();
                }
                assert!(listed().is_err());
                let refused = edited(word_edit(data.path(), "藍"));
                assert_eq!(refused["state"], "failed");
                assert_eq!(refused["reason"], "storage_unavailable");
                assert_eq!(std::fs::read(&file).ok(), begun.then(Vec::new));
            }
            // It is back. Both go on with what it holds, but not from a list
            // that was empty.
            let stale = word_edit(data.path(), "藍");
            std::fs::rename(&aside, &file).unwrap();
            let refused = edited(stale);
            assert_eq!(refused["reason"], "revision_conflict");
            assert!(listed().unwrap().contains("相"));
            let saved = edited(word_edit(data.path(), "藍"));
            assert_eq!(saved["state"], "ready", "{saved}");
            assert!(listed().unwrap().contains("藍"));
            // Contents that cannot be used can be half of a new file. Whoever
            // writes it may begin once more.
            for contents in [&[0xff][..], &[]] {
                std::fs::write(&file, contents).unwrap();
                assert!(listed().is_err());
            }
            let refused = edited(word_edit(data.path(), "愛"));
            assert_eq!(refused["reason"], "storage_unavailable");
            register(data.path(), "愛");
            assert!(listed().unwrap().contains("愛"));
            // A dictionary that the user deletes to the last of it stays empty.
            let page = kanade_session::dictionary::read(&data.path().join("mozc"), 0).unwrap();
            let saved = edited(kanade_session::dictionary::Edit::DeleteDictionary {
                revision: page.revision,
                dictionary_index: 0,
            });
            assert_eq!(saved["state"], "ready", "{saved}");
            assert_eq!(std::fs::read(&file).unwrap(), b"");
            assert!(listed().unwrap().contains(r#""total":0"#));
            let saved = edited(word_edit(data.path(), "会い"));
            assert_eq!(saved["state"], "ready", "{saved}");
            drop((admin, tx));
            assert_eq!(engine.join().unwrap(), ["会い"]);
        }
    }
    #[test]
    fn settings_that_cannot_be_read_are_never_saved_and_read_again_on_request() {
        let data = tempfile::tempdir().unwrap();
        let file = data.path().join("kanade/settings.toml");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let broken = "learning = true\nfrom_a_newer_version = 1\n";
        std::fs::write(&file, broken).unwrap();
        let llm = kanade_llm::Manager::open(
            data.path().join("kanade/llm"),
            data.path().join("no-worker"),
            false,
        );
        let admin = Arc::new(admin::Administration::new(
            data.path().to_owned(),
            None,
            None,
            Projects::new(data.path(), false),
            llm,
        ));
        // Applies configuration as the engine thread does.
        let (tx, rx) = mpsc::sync_channel::<Work>(4);
        let engine = std::thread::spawn(move || {
            let mut configured = vec![];
            while let Ok(work) = rx.recv() {
                if let Work::Configure(settings, _, ack) = work {
                    configured.push(settings);
                    let _ = ack.send(InputChange::Applied);
                }
            }
            configured
        });
        let ask = |action: manage::Action, json: String| {
            admin.handle(
                &Manage {
                    action: action as i32,
                    json,
                    ..Default::default()
                },
                &tx,
            )
        };
        let shown = |reply: io::Result<Management>| {
            let reply = reply.unwrap();
            let settings = serde_json::from_str::<config::Config>(&reply.json).unwrap();
            (settings, reply.settings, reply.learning)
        };
        let unreadable = StoreState::Unreadable as i32;
        let reply = ask(manage::Action::GetSettings, String::new()).unwrap();
        // The reply names the files this engine opened, for a settings
        // application that may run with another data directory.
        let named = |name| {
            let file = data.path().join("kanade").join(name);
            file.to_string_lossy().into_owned()
        };
        assert_eq!(reply.settings_file, named("settings.toml"));
        assert_eq!(reply.learning_file, named("learning.json"));
        let (fallback, settings, learning) = shown(Ok(reply));
        assert_eq!((settings, learning), (unreadable, unreadable));
        assert!(!fallback.learning && !fallback.emoji_dictionary);
        let edited = serde_json::to_string(&config::Config {
            font_size: 20.0,
            ..fallback
        })
        .unwrap();
        assert!(ask(manage::Action::SetSettings, edited).is_err());
        let exclusions = serde_json::json!({"previous": [], "apps": ["com.example.Editor"]});
        assert!(
            ask(
                manage::Action::SetLearningExclusions,
                exclusions.to_string()
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), broken);
        // Once repaired, the next request takes the file up, and settings
        // changed from what it then shows can be saved.
        std::fs::write(&file, "font_size = 24.0\n").unwrap();
        let reply = ask(manage::Action::GetSettings, String::new()).unwrap();
        assert_eq!(reply.settings_file, "");
        assert_eq!(reply.learning_file, named("learning.json"));
        let (repaired, settings, _) = shown(Ok(reply));
        assert_eq!(settings, StoreState::Read as i32);
        assert_eq!(repaired.font_size, 24.0);
        assert!(repaired.learning && repaired.emoji_dictionary);
        let edited = serde_json::to_string(&config::Config {
            font_size: 20.0,
            ..repaired
        })
        .unwrap();
        ask(manage::Action::SetSettings, edited).unwrap();
        let saved = config::Config::load(&file).unwrap();
        assert_eq!(saved.font_size, 20.0);
        assert!(saved.learning && saved.emoji_dictionary);
        drop(tx);
        let configured = engine.join().unwrap();
        assert_eq!(
            configured.iter().map(|c| c.font_size).collect::<Vec<_>>(),
            [24.0, 20.0]
        );
    }
    /// An administration over an empty data directory. A thread stands for
    /// the engine: it acknowledges each project catalogue and answers each
    /// configuration with the next given answer until they have run out.
    struct Managed {
        data: tempfile::TempDir,
        admin: Arc<admin::Administration>,
        tx: SyncSender<Work>,
        projects: mpsc::Receiver<Arc<kanade_indexer::Catalog>>,
        engine: std::thread::JoinHandle<Vec<config::Config>>,
    }
    impl Managed {
        fn new(answers: &[InputChange]) -> Self {
            Self::waiting(answers, Duration::from_secs(60))
        }
        /// The same with a limit on the wait for project dictionaries.
        fn waiting(answers: &[InputChange], patience: Duration) -> Self {
            let data = tempfile::tempdir().unwrap();
            let llm = kanade_llm::Manager::open(
                data.path().join("kanade/llm"),
                data.path().join("no-worker"),
                false,
            );
            // A first start: no settings file, so the defaults were read.
            let settings = Some(config::Config::default());
            let admin = admin::Administration::new(
                data.path().to_owned(),
                settings,
                None,
                // No load comes between those that a test asks for.
                Projects::at_pace(data.path(), false, projects::Pace::NEVER),
                llm,
            )
            .with_patience(Duration::from_secs(60));
            let admin = Arc::new(admin.with_project_patience(patience));
            let (tx, rx) = mpsc::sync_channel::<Work>(4);
            let (published, projects) = mpsc::channel();
            let mut answers = VecDeque::from(answers.to_vec());
            let engine = std::thread::spawn(move || {
                let mut configured = vec![];
                let mut unanswered = vec![];
                while let Ok(work) = rx.recv() {
                    if let Work::Projects(catalog, ack) = work {
                        published.send(catalog).unwrap();
                        let _ = ack.send(());
                    } else if let Work::Configure(settings, catalog, ack) = work {
                        if let Some(catalog) = catalog {
                            published.send(catalog).unwrap();
                        }
                        configured.push(settings);
                        match answers.pop_front() {
                            Some(answer) => drop(ack.send(answer)),
                            // Kept, so that the wait for it runs out.
                            None => unanswered.push(ack),
                        }
                    }
                }
                configured
            });
            Self {
                data,
                admin,
                tx,
                projects,
                engine,
            }
        }
        /// From here on the engine gives no answer, and the wait for it is
        /// short. Any other answer is waited for, however slow the machine is.
        fn without_answers(self) -> Self {
            let Some(admin) = Arc::into_inner(self.admin) else {
                panic!("somebody else holds the administration");
            };
            Self {
                admin: Arc::new(admin.with_patience(Duration::from_millis(100))),
                ..self
            }
        }
        fn ask(
            &self,
            action: manage::Action,
            json: serde_json::Value,
        ) -> io::Result<serde_json::Value> {
            let request = Manage {
                action: action as i32,
                json: if json.is_null() {
                    String::new()
                } else {
                    json.to_string()
                },
                ..Default::default()
            };
            let reply = self.admin.handle(&request, &self.tx)?;
            Ok(serde_json::from_str(&reply.json).unwrap())
        }
        /// Saves a change of some settings, as the settings window does.
        fn change(&self, changes: serde_json::Value) -> io::Result<serde_json::Value> {
            let edit = serde_json::json!({ "changes": changes });
            self.ask(manage::Action::SetSettings, edit)
        }
        fn shown(&self) -> serde_json::Value {
            self.ask(
                manage::Action::GetSettings,
                serde_json::to_value(config::SettingsQuery::all().unwrap()).unwrap(),
            )
            .unwrap()
        }
        fn file(&self) -> PathBuf {
            self.data.path().join("kanade/settings.toml")
        }
        /// The keys of the saved file.
        fn saved_keys(&self) -> Vec<String> {
            let text = std::fs::read_to_string(self.file()).unwrap();
            let table: toml::Table = toml::from_str(&text).unwrap();
            table.into_iter().map(|(key, _)| key).collect()
        }
        /// Ends the engine thread and returns what it was handed.
        fn configured(self) -> Vec<config::Config> {
            // The thread that loads project dictionaries can hand work over.
            drop(self.admin);
            drop(self.tx);
            self.engine.join().unwrap()
        }
        /// The same as `ask`, for other threads than the test's own.
        fn asker(&self) -> impl Fn(manage::Action, serde_json::Value) -> serde_json::Value + Copy {
            let (admin, tx) = (&self.admin, &self.tx);
            move |action, json| {
                let request = Manage {
                    action: action as i32,
                    json: json.to_string(),
                    ..Default::default()
                };
                let reply = admin.handle(&request, tx).unwrap();
                serde_json::from_str(&reply.json).unwrap()
            }
        }
        fn with_projects() -> Self {
            let managed = Self::new(&[InputChange::Applied]);
            managed
                .change(serde_json::json!({"project_dictionary":true}))
                .unwrap();
            managed.projects.try_recv().unwrap();
            managed
        }
        fn approve_project(&self) -> PathBuf {
            let data = self.data.path().join("kanade/projects");
            let root = self.data.path().join("source");
            std::fs::create_dir(&root).unwrap();
            let mut registry = kanade_indexer::Registry::default();
            registry.projects.push(kanade_indexer::Project {
                id: "sample".into(),
                approval: 91,
                root: root.canonicalize().unwrap(),
                directory_binding: None,
                apps: vec!["com.example.Editor".into()],
                enabled: true,
                monitoring: false,
                readings: Default::default(),
            });
            registry.save(&data).unwrap();
            data.join("sample")
        }
    }
    fn write_generation(folder: &std::path::Path, generation: u64, value: &str) {
        use kanade_indexer::{Generation, Term, write_json};
        let term = Term {
            reading: "サンプル".into(),
            value: value.into(),
        };
        write_json(
            &folder.join(format!("generation-{generation}.json")),
            &Generation {
                generation,
                approval: 91,
                files: [("source.rs".into(), vec![term])].into(),
            },
        )
        .unwrap();
    }
    #[test]
    fn projects_load_on_enable_and_release_on_disable() {
        use kanade_indexer::write_json;
        use serde_json::{Value, json};
        let managed = Managed::new(&[InputChange::Applied; 3]);
        let folder = managed.approve_project();
        let current = folder.join("current.json");
        let reload = || {
            let reply = managed
                .ask(manage::Action::ReloadProjects, Value::Null)
                .unwrap();
            assert_eq!(reply["reloaded"], true);
            assert!(managed.projects.try_recv().is_err());
        };
        let set = |enabled| {
            let reply = managed
                .change(json!({"project_dictionary":enabled}))
                .unwrap();
            assert_eq!(reply["input"], "applied");
            managed
                .projects
                .try_recv()
                .unwrap()
                .lookup("com.example.Editor", "サンプル")
        };
        // No readable generation yet. Both a notification and an explicit
        // reload are complete without retry or publication while disabled.
        let catalog = managed.admin.project_catalog();
        catalog.request(&managed.tx);
        assert_eq!(
            catalog.settled(Duration::ZERO),
            Some(projects::Outcome::Off)
        );
        reload();
        write_generation(&folder, 1, "First");
        write_json(&current, &1u64).unwrap();
        assert_eq!(set(true), ["First"]);
        assert!(set(false).is_empty());
        write_generation(&folder, 2, "Second");
        write_json(&current, &2u64).unwrap();
        reload();
        assert_eq!(set(true), ["Second"]);
    }
    #[test]
    fn switching_projects_on_holds_no_settings_while_a_folder_does_not_answer() {
        use serde_json::json;
        let managed = Managed::new(&[InputChange::Applied]);
        let folder = managed.approve_project();
        write_generation(&folder, 1, "First");
        kanade_indexer::write_json(&folder.join("current.json"), &1u64).unwrap();
        let root = managed.data.path().join("source");
        let ask = managed.asker();
        std::thread::scope(|scope| {
            let held = kanade_indexer::fault::hold(&root);
            let on = json!({"changes": {"project_dictionary": true}});
            let switch = scope.spawn(move || ask(manage::Action::SetSettings, on));
            // That request waits for the folder. Others get their answers.
            let (read, answered) = mpsc::channel();
            scope.spawn(move || {
                let query = json!({"fields": []});
                while ask(manage::Action::GetSettings, query.clone())["project_dictionary"] != true
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                read.send(()).unwrap();
            });
            answered
                .recv_timeout(Duration::from_secs(30))
                .expect("the settings are held");
            assert!(!switch.is_finished());
            drop(held);
            // A load that ends in time is answered for as ever.
            let reply = switch.join().unwrap();
            assert!(reply["saved"] == true && reply.get("projects").is_none());
        });
        let catalog = managed.projects.try_recv().unwrap();
        assert_eq!(catalog.lookup("com.example.Editor", "サンプル"), ["First"]);
    }
    #[test]
    fn requests_tell_that_project_dictionaries_are_still_loading() {
        use manage::Action::{EditProject, ListProjects, ReloadProjects};
        use serde_json::{Value, json};
        let managed = Managed::waiting(&[InputChange::Applied; 2], Duration::from_millis(50));
        let folder = managed.approve_project();
        write_generation(&folder, 1, "First");
        kanade_indexer::write_json(&folder.join("current.json"), &1u64).unwrap();
        let held = kanade_indexer::fault::hold(&managed.data.path().join("source"));
        let reply = managed.change(json!({"project_dictionary": true})).unwrap();
        assert!(reply["saved"] == true && reply["projects"] == "loading");
        assert!(
            config::Config::load(&managed.file())
                .unwrap()
                .project_dictionary
        );
        // No other setting waits for it.
        let reply = managed.change(json!({"font_size": 20.0})).unwrap();
        assert!(reply.get("projects").is_none());
        let reply = managed.ask(ReloadProjects, Value::Null).unwrap();
        assert_eq!(reply, json!({"reloaded": false, "reason": "loading"}));
        let listing = managed.ask(ListProjects, Value::Null).unwrap();
        let edit = json!({
            "revision": listing["revision"], "id": "sample", "approval": 91,
            "operation": {"kind": "set_apps", "apps": ["com.example.Other"]}
        });
        let saved = managed.ask(EditProject, edit).unwrap();
        assert_eq!(saved["result"], "applied");
        assert_eq!(saved["reloaded"], false);
        assert!(managed.projects.try_recv().is_err());
        drop(held);
        let settled = managed
            .admin
            .project_catalog()
            .settled(Duration::from_secs(60));
        assert_eq!(settled, Some(projects::Outcome::Loaded));
        // No catalogue from before the edit came first.
        for catalog in managed.projects.try_iter() {
            assert!(catalog.lookup("com.example.Editor", "サンプル").is_empty());
            assert_eq!(catalog.lookup("com.example.Other", "サンプル"), ["First"]);
        }
    }
    #[test]
    fn approvals_that_cannot_be_read_are_named_to_whoever_asks() {
        use manage::Action::{ListProjects, ReloadProjects};
        use serde_json::{Value, json};
        let managed = Managed::with_projects();
        let folder = managed.approve_project();
        let file = folder.with_file_name("registry.json");
        let saved = std::fs::read(&file).unwrap();
        let damaged = &saved[..saved.len() / 2];
        std::fs::write(&file, damaged).unwrap();
        // As the system writes it, for whoever looks for the file.
        let data = managed.data.path();
        let name = data.join("kanade").join("projects").join("registry.json");
        let name = name.to_string_lossy();
        let listing = managed.ask(ListProjects, Value::Null).unwrap();
        assert_eq!(
            listing,
            json!({"reason": "approvals_unreadable", "file": name})
        );
        // An older program must not take this for an empty list.
        assert!(serde_json::from_value::<kanade_indexer::management::Listing>(listing).is_err());
        assert_eq!(
            managed.ask(ReloadProjects, Value::Null).unwrap(),
            json!({"reloaded": false, "reason": "approvals_unreadable", "file": name})
        );
        assert_eq!(std::fs::read(&file).unwrap(), damaged);
        std::fs::write(&file, saved).unwrap();
        kanade_indexer::write_json(&folder.join("current.json"), &1u64).unwrap();
        assert_eq!(
            managed.ask(ReloadProjects, Value::Null).unwrap(),
            json!({"reloaded": false, "reason": "dictionaries_unreadable"})
        );
    }
    #[test]
    fn project_reload_reports_when_the_engine_keeps_the_previous_generation() {
        use kanade_indexer::write_json;
        let managed = Managed::with_projects();
        let folder = managed.approve_project();
        let current = folder.join("current.json");
        let reload = |reloaded: bool, expected: &str| {
            let reply = managed
                .ask(manage::Action::ReloadProjects, serde_json::Value::Null)
                .unwrap();
            let catalog = managed.projects.try_recv().unwrap();
            assert_eq!(catalog.lookup("com.example.Editor", "サンプル"), [expected]);
            assert_eq!(reply["reloaded"], reloaded);
        };
        write_generation(&folder, 1, "First");
        write_json(&current, &1u64).unwrap();
        reload(true, "First");
        write_generation(&folder, 1, "Other");
        reload(true, "Other");
        std::fs::write(folder.join("generation-1.json"), "{").unwrap();
        reload(false, "Other");
        write_json(&current, &2u64).unwrap();
        reload(false, "Other");
        write_generation(&folder, 2, "Second");
        reload(true, "Second");
    }
    #[test]
    fn an_approval_without_a_generation_leaves_reloads_and_edits_confirmed() {
        use kanade_indexer::{Registry, write_json};
        use manage::Action::{EditProject, ListProjects, ReloadProjects};
        use serde_json::{Value, json};
        let managed = Managed::with_projects();
        let folder = managed.approve_project();
        let data = folder.parent().unwrap();
        // The first scan of this one failed: it is saved, and there is no
        // generation of it.
        let mut registry = Registry::load(data).unwrap();
        let mut pending = registry.projects[0].clone();
        pending.id = "pending".into();
        pending.approval = 92;
        registry.projects.push(pending);
        registry.save(data).unwrap();
        write_generation(&folder, 1, "First");
        write_json(&folder.join("current.json"), &1u64).unwrap();
        // An edit can first hand over what it leaves of the terms in use.
        let offered = |app: &str| {
            let catalog = managed.projects.try_iter().last().unwrap();
            catalog.lookup(app, "サンプル")
        };
        let reply = managed.ask(ReloadProjects, Value::Null).unwrap();
        assert_eq!(offered("com.example.Editor"), ["First"]);
        assert_eq!(reply["reloaded"], true);
        // So is an edit of the project that works.
        let listing = managed.ask(ListProjects, Value::Null).unwrap();
        let edit = json!({
            "revision": listing["revision"], "id": "sample", "approval": 91,
            "operation": {"kind": "set_apps", "apps": ["com.example.Other"]}
        });
        let saved = managed.ask(EditProject, edit).unwrap();
        assert_eq!(saved["result"], "applied");
        assert_eq!(offered("com.example.Other"), ["First"]);
        assert_eq!(saved["reloaded"], true);
        // The list tells which one has no dictionary yet.
        for listing in [&listing, &saved["listing"]] {
            let indexed = |index: usize| listing["projects"][index]["indexed"].clone();
            assert_eq!([indexed(0), indexed(1)], [true, false]);
        }
    }
    #[test]
    fn a_folder_that_is_away_leaves_the_other_projects_confirmed() {
        use kanade_indexer::{Registry, directory_binding, write_json};
        use manage::Action::{EditProject, ListProjects, ReloadProjects};
        use serde_json::{Value, json};
        let managed = Managed::with_projects();
        let folder = managed.approve_project();
        let data = folder.parent().unwrap();
        write_generation(&folder, 1, "First");
        write_json(&folder.join("current.json"), &1u64).unwrap();
        // This one has a dictionary as well, on a volume that is then gone.
        let root = managed.data.path().join("external");
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let mut registry = Registry::load(data).unwrap();
        let mut external = registry.projects[0].clone();
        external.id = "external".into();
        external.directory_binding = Some(directory_binding(&root).unwrap());
        external.root = root.clone();
        registry.projects.push(external);
        registry.save(data).unwrap();
        let other = folder.with_file_name("external");
        write_generation(&other, 1, "Second");
        write_json(&other.join("current.json"), &1u64).unwrap();
        // An edit can first hand over what it leaves of the terms in use.
        let offered = |app: &str| {
            let catalog = managed.projects.try_iter().last().unwrap();
            catalog.lookup(app, "サンプル")
        };
        let reply = managed.ask(ReloadProjects, Value::Null).unwrap();
        assert_eq!(reply, json!({"reloaded": true}));
        assert_eq!(offered("com.example.Editor"), ["First", "Second"]);
        std::fs::rename(&root, managed.data.path().join("away")).unwrap();
        let reply = managed.ask(ReloadProjects, Value::Null).unwrap();
        assert_eq!(reply, json!({"reloaded": true}));
        assert_eq!(offered("com.example.Editor"), ["First"]);
        let listing = managed.ask(ListProjects, Value::Null).unwrap();
        let edit = json!({
            "revision": listing["revision"], "id": "sample", "approval": 91,
            "operation": {"kind": "set_apps", "apps": ["com.example.Other"]}
        });
        let saved = managed.ask(EditProject, edit).unwrap();
        assert_eq!(saved["result"], "applied");
        assert_eq!(saved["reloaded"], true);
        assert_eq!(offered("com.example.Other"), ["First"]);
    }
    #[test]
    fn taking_an_approval_back_does_not_wait_for_another_folder() {
        use kanade_indexer::{Registry, fault, write_json};
        use manage::Action::EditProject;
        use serde_json::json;
        for operation in [
            json!({"kind": "set_enabled", "enabled": false}),
            json!({"kind": "set_apps", "apps": ["com.example.Other"]}),
            // Its cleanup looks at the folders of all other approvals.
            json!({"kind": "revoke"}),
        ] {
            let managed = Managed::with_projects();
            let folder = managed.approve_project();
            let data = folder.parent().unwrap();
            let root = managed.data.path().join("far");
            std::fs::create_dir(&root).unwrap();
            let mut registry = Registry::load(data).unwrap();
            let mut far = registry.projects[0].clone();
            far.id = "far".into();
            far.root = root.canonicalize().unwrap();
            registry.projects.push(far);
            registry.save(data).unwrap();
            for (id, value) in [("sample", "First"), ("far", "Second")] {
                write_generation(&data.join(id), 1, value);
                write_json(&data.join(id).join("current.json"), &1u64).unwrap();
            }
            let terms = |catalog: &kanade_indexer::Catalog| {
                ["com.example.Editor", "com.example.Other"]
                    .map(|app| catalog.lookup(app, "サンプル").join(" "))
            };
            let ask = managed.asker();
            ask(manage::Action::ReloadProjects, json!(null));
            let catalog = managed.projects.try_recv().unwrap();
            assert_eq!(terms(&catalog), ["First Second", ""]);

            let held = fault::hold(&registry.projects[1].root);
            let edit = json!({
                "revision": registry.revision, "id": "sample", "approval": 91,
                "operation": operation
            });
            std::thread::scope(|scope| {
                let edit = scope.spawn(move || ask(EditProject, edit));
                let catalog = managed.projects.recv_timeout(Duration::from_secs(30));
                let catalog = catalog.expect("the terms stay until the folder answers");
                assert_eq!(terms(&catalog), ["Second", ""], "{operation}");
                assert!(!edit.is_finished());
                drop(held);
                let reply = edit.join().unwrap();
                assert_eq!(reply["result"], "applied");
                assert_eq!(reply["reloaded"], true);
                let revoked = operation["kind"] == "revoke";
                assert_eq!(reply["cleanup_complete"], true);
                assert_eq!(folder.exists(), !revoked);
            });
            let catalog = managed.projects.try_iter().last().unwrap();
            let moved = operation["kind"] == "set_apps";
            assert_eq!(
                terms(&catalog),
                ["Second", if moved { "First" } else { "" }]
            );
        }
    }
    #[test]
    fn a_cleanup_that_waits_for_a_folder_keeps_no_other_approval_from_being_revoked() {
        use kanade_indexer::{Registry, fault};
        use manage::Action::EditProject;
        use serde_json::json;
        let managed = Managed::with_projects();
        let folder = managed.approve_project();
        let data = folder.parent().unwrap();
        let mut registry = Registry::load(data).unwrap();
        for id in ["far", "third"] {
            let root = managed.data.path().join(id);
            std::fs::create_dir(&root).unwrap();
            let mut project = registry.projects[0].clone();
            project.id = id.into();
            project.root = root.canonicalize().unwrap();
            registry.projects.push(project);
        }
        registry.save(data).unwrap();
        for id in ["sample", "third"] {
            write_generation(&data.join(id), 1, id);
        }
        let approved = || {
            let projects = Registry::load(data).unwrap().projects;
            projects.into_iter().map(|p| p.id).collect::<Vec<_>>()
        };
        let revoke = |id: &str| {
            let revision = Registry::load(data).unwrap().revision;
            json!({
                "revision": revision, "id": id, "approval": 91, "operation": {"kind": "revoke"}
            })
        };
        let ask = managed.asker();
        // Each cleanup looks at the folders of all other approvals.
        let held = fault::hold(&registry.projects[1].root);
        std::thread::scope(|scope| {
            // Let go of when this fails as well: the edits are waited for.
            let held = held;
            let mut waiting = vec![];
            for (id, left) in [("sample", 2), ("third", 1)] {
                let edit = revoke(id);
                waiting.push(scope.spawn(move || ask(EditProject, edit)));
                let deadline = Instant::now() + Duration::from_secs(20);
                while approved().len() != left {
                    let done = waiting.last().unwrap().is_finished();
                    assert!(!done, "{id}: {}", waiting.pop().unwrap().join().unwrap());
                    assert!(Instant::now() < deadline, "{id} is still approved");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            assert_eq!(approved(), ["far"]);
            assert!(waiting.iter().all(|edit| !edit.is_finished()));
            drop(held);
            for edit in waiting {
                let reply = edit.join().unwrap();
                assert_eq!(reply["result"], "applied");
                assert_eq!(reply["cleanup_complete"], true);
            }
        });
        for id in ["sample", "third"] {
            assert!(!data.join(id).exists());
        }
    }
    #[test]
    fn a_revocation_is_answered_although_a_folder_does_not_answer() {
        use kanade_indexer::{Registry, fault};
        use serde_json::json;
        let patience = Duration::from_millis(50);
        let managed = Managed::waiting(&[InputChange::Applied], patience);
        managed.change(json!({"project_dictionary": true})).unwrap();
        let folder = managed.approve_project();
        let data = folder.parent().unwrap();
        let root = managed.data.path().join("far");
        std::fs::create_dir(&root).unwrap();
        let mut registry = Registry::load(data).unwrap();
        let mut far = registry.projects[0].clone();
        far.id = "far".into();
        far.root = root.canonicalize().unwrap();
        registry.projects.push(far);
        registry.save(data).unwrap();
        write_generation(&folder, 1, "First");
        let held = fault::hold(&registry.projects[1].root);
        let edit = json!({
            "revision": registry.revision, "id": "sample", "approval": 91,
            "operation": {"kind": "revoke"}
        });
        let reply = managed.ask(manage::Action::EditProject, edit).unwrap();
        assert_eq!(reply["result"], "applied");
        assert_eq!(reply["listing"]["projects"].as_array().unwrap().len(), 1);
        assert_eq!(reply["cleanup_complete"], false);
        held.reached();
        assert!(folder.exists());
        // Nobody has to ask again once the folder answers.
        drop(held);
        let deadline = Instant::now() + Duration::from_secs(20);
        while folder.exists() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    #[test]
    fn project_monitoring_edit_keeps_candidates_until_a_successful_reload() {
        use kanade_indexer::{Registry, directory_binding, write_json};
        use manage::Action::{EditProject, ReloadProjects};
        use serde_json::{Value, json};
        let managed = Managed::with_projects();
        let folder = managed.approve_project();
        let data = folder.parent().unwrap();
        let mut registry = Registry::load(data).unwrap();
        let project = &mut registry.projects[0];
        project.directory_binding = Some(directory_binding(&project.root).unwrap());
        // Windows permits disabling monitoring but not enabling it.
        let enabled = !cfg!(windows);
        project.monitoring = !enabled;
        registry.save(data).unwrap();

        let current = folder.join("current.json");
        let reload = || managed.ask(ReloadProjects, Value::Null).unwrap();
        let check = |reply: Value, reloaded: bool, expected: &str| {
            assert_eq!(reply["reloaded"], reloaded);
            let catalog = managed.projects.try_recv().unwrap();
            assert_eq!(catalog.lookup("com.example.Editor", "サンプル"), [expected]);
            assert!(catalog.lookup("com.example.Other", "サンプル").is_empty());
        };
        write_generation(&folder, 1, "First");
        write_json(&current, &1u64).unwrap();
        check(reload(), true, "First");

        std::fs::remove_file(folder.join("generation-1.json")).unwrap();
        let edit = json!({
            "revision": registry.revision, "id": "sample", "approval": 91,
            "operation": {"kind": "set_monitoring", "enabled": enabled}
        });
        let saved = managed.ask(EditProject, edit).unwrap();
        assert_eq!(saved["result"], "applied");
        assert_eq!(saved["listing"]["projects"][0]["monitoring"], enabled);
        check(saved, false, "First");
        check(reload(), false, "First");

        write_generation(&folder, 2, "Second");
        write_json(&current, &2u64).unwrap();
        check(reload(), true, "Second");
    }
    #[test]
    fn project_edit_reports_a_saved_change_even_when_reload_needs_a_retry() {
        use kanade_indexer::write_json;
        use manage::Action::{EditProject, ListProjects, ReloadProjects};
        use serde_json::{Value, json};
        let managed = Managed::with_projects();
        let folder = managed.approve_project();
        let current = folder.join("current.json");
        write_generation(&folder, 1, "First");
        write_json(&current, &1u64).unwrap();
        managed.ask(ReloadProjects, Value::Null).unwrap();
        let catalog = managed.projects.try_recv().unwrap();
        assert_eq!(catalog.lookup("com.example.Editor", "サンプル"), ["First"]);

        // A changed scope must not retain the old catalogue for either app.
        let assert_empty = || {
            let catalog = managed.projects.try_recv().unwrap();
            for app in ["com.example.Editor", "com.example.Other"] {
                assert!(catalog.lookup(app, "サンプル").is_empty());
            }
        };
        write_json(&current, &2u64).unwrap();
        std::fs::write(folder.join("generation-2.json"), "{").unwrap();
        let listing = managed.ask(ListProjects, Value::Null).unwrap();
        let edit = json!({
            "revision": listing["revision"], "id": "sample", "approval": 91,
            "operation": {"kind": "set_apps", "apps": ["com.example.Other"]}
        });
        let saved = managed.ask(EditProject, edit.clone()).unwrap();
        assert_eq!(saved["result"], "applied");
        assert_eq!(saved["reloaded"], false);
        assert_eq!(
            saved["listing"],
            managed.ask(ListProjects, Value::Null).unwrap()
        );
        assert_eq!(managed.ask(EditProject, edit).unwrap()["result"], "stale");
        assert_empty();

        let revoke = json!({
            "revision": saved["listing"]["revision"], "id": "sample", "approval": 91,
            "operation": {"kind": "revoke"}
        });
        let revoked = managed.ask(EditProject, revoke).unwrap();
        assert_eq!(revoked["result"], "applied");
        assert_eq!(revoked["reloaded"], true);
        assert_empty();
        // Repairing the files after revocation cannot restore the approval.
        write_generation(&folder, 2, "Second");
        write_json(&current, &2u64).unwrap();
        assert_eq!(
            managed.ask(ReloadProjects, Value::Null).unwrap()["reloaded"],
            true
        );
        assert_empty();
    }
    #[test]
    fn mixed_settings_clients_round_trip_only_the_input_fields_they_know() {
        use manage::Action::{GetSettings, SetSettings};
        use serde_json::{Value, json};

        let managed = Managed::new(&[InputChange::Applied; 5]);
        let characters = [
            "space_character_form",
            "punctuation_method",
            "symbol_method",
        ];
        let keypad = "numpad_character_form";
        let suggestions = [
            "use_history_suggest",
            "use_dictionary_suggest",
            "suggestions_size",
        ];
        managed
            .change(json!({
                "space_character_form": "full_width", "punctuation_method": "comma_period",
                "symbol_method": "square_bracket_slash", "numpad_character_form": "direct_input",
                "use_history_suggest": false, "use_dictionary_suggest": true, "suggestions_size": 7
            }))
            .unwrap();
        // A legacy, a character-settings and a keypad-only client each save
        // their complete document. None may reset unseen suggestion settings.
        let mut legacy = managed.ask(GetSettings, Value::Null).unwrap();
        assert_eq!(legacy.as_object().unwrap().len(), 11);
        legacy["font_size"] = 20.0.into();
        managed.ask(SetSettings, legacy).unwrap();
        let mut character_only = managed
            .ask(GetSettings, json!({"fields": characters}))
            .unwrap();
        assert!(character_only.get(keypad).is_none());
        assert!(character_only.get(suggestions[0]).is_none());
        character_only["space_character_form"] = "half_width".into();
        managed.ask(SetSettings, character_only).unwrap();
        let mut keypad_client = managed
            .ask(GetSettings, json!({"fields": [keypad]}))
            .unwrap();
        assert_eq!(keypad_client[keypad], "direct_input");
        assert!(keypad_client.get(suggestions[2]).is_none());
        keypad_client[keypad] = "full_width".into();
        managed.ask(SetSettings, keypad_client).unwrap();
        let mut suggestion_client = managed
            .ask(GetSettings, json!({"fields": suggestions}))
            .unwrap();
        assert!(suggestion_client.get(keypad).is_none());
        assert_eq!(suggestion_client[suggestions[2]], 7);
        suggestion_client[suggestions[2]] = 3.into();
        managed.ask(SetSettings, suggestion_client).unwrap();
        let shown = managed.shown();
        assert_eq!(shown[keypad], "full_width");
        assert_eq!(shown["space_character_form"], "half_width");
        assert_eq!(shown["punctuation_method"], "comma_period");
        assert_eq!(shown["symbol_method"], "square_bracket_slash");
        assert_eq!(shown[suggestions[0]], false);
        assert_eq!(shown[suggestions[1]], true);
        assert_eq!(shown[suggestions[2]], 3);
        assert_eq!(shown["font_size"], 20.0);
        let disk = config::Config::load(&managed.file()).unwrap();
        assert_eq!(serde_json::to_value(disk).unwrap(), shown);
        assert_eq!(managed.configured().len(), 5);
    }

    #[test]
    fn old_and_new_settings_clients_share_a_file_without_losing_unrecognized_fields() {
        use manage::Action::{GetSettings, SetLearningExclusions, SetSettings};
        use serde_json::{Value, json};
        let managed = Managed::new(&[InputChange::Applied; 5]);
        let mut old = json!({
            "learning_excluded_apps": [], "learning": true, "live_conversion": false,
            "llm": false, "writing_assistance": false, "project_dictionary": false,
            "calculated_dates": true, "emoji_dictionary": true,
            "page_size": kanade_ipc::PAGE_SIZE, "font_size": 17.0, "punctuation_commit": false
        });
        // The legacy GET has an empty JSON field. Its strict decoder knows
        // exactly these eleven names, even after the newer settings change.
        assert_eq!(managed.ask(GetSettings, Value::Null).unwrap(), old);
        let chosen = json!({
            "space_character_form":"full_width", "punctuation_method":"comma_period",
            "symbol_method":"square_bracket_slash", "numpad_character_form":"direct_input"
        });
        managed.change(chosen.clone()).unwrap();
        assert_eq!(managed.ask(GetSettings, Value::Null).unwrap(), old);
        // A client can understand any subset, including fields a later engine
        // may implement. The existing baseline stays present.
        let mut subset = old.clone();
        subset["space_character_form"] = "full_width".into();
        assert_eq!(
            managed
                .ask(
                    GetSettings,
                    json!({"fields":["space_character_form","future_setting"]})
                )
                .unwrap(),
            subset
        );
        old["font_size"] = 22.0.into();
        managed.ask(SetSettings, old.clone()).unwrap();
        let current = managed.shown();
        for (name, value) in chosen.as_object().unwrap() {
            assert_eq!(&current[name], value);
        }
        assert_eq!(current["font_size"], 22.0);
        let excluded = managed
            .ask(
                SetLearningExclusions,
                json!({"previous":[],"apps":["com.example.Editor"]}),
            )
            .unwrap();
        old["learning_excluded_apps"] = json!(["com.example.Editor"]);
        assert_eq!(excluded, old);
        // A full export from a newer client includes the extension even at
        // its default. A partial edit can explicitly reset a second field.
        let mut replacement = old.clone();
        replacement["symbol_method"] = "corner_bracket_middle_dot".into();
        replacement["numpad_character_form"] = "platform_default".into();
        managed.ask(SetSettings, replacement).unwrap();
        managed
            .change(json!({"space_character_form":"half_width"}))
            .unwrap();
        let saved = config::Config::load(&managed.file())
            .unwrap()
            .fields()
            .unwrap();
        assert_eq!(saved["space_character_form"], "half_width");
        assert_eq!(saved["punctuation_method"], "comma_period");
        assert_eq!(saved["symbol_method"], "corner_bracket_middle_dot");
        assert_eq!(saved["numpad_character_form"], "platform_default");
        assert_eq!(
            saved["learning_excluded_apps"],
            old["learning_excluded_apps"]
        );
        assert_eq!(managed.configured().len(), 5);
    }
    #[test]
    fn saving_settings_names_how_far_the_input_settings_reached_the_worker() {
        let mut managed = Managed::new(&[InputChange::Applied, InputChange::Failed]);
        let mut spaces = vec![];
        for (space, reach) in [
            ("full_width", "applied"),
            ("half_width", "failed"),
            // The engine does not answer within the wait.
            ("full_width", "unconfirmed"),
        ] {
            if reach == "unconfirmed" {
                managed = managed.without_answers();
            }
            let reply = managed
                .change(serde_json::json!({ "space_character_form": space }))
                .unwrap();
            assert_eq!(reply["saved"], true, "{space}");
            assert_eq!(reply["input"], reach, "{space}");
            // The file is saved whatever became of the worker, and these are
            // the settings in force for whoever asks next.
            let saved = config::Config::load(&managed.file()).unwrap();
            let name = serde_json::to_value(saved.space_character_form).unwrap();
            assert_eq!(name, space);
            assert_eq!(managed.shown()["space_character_form"], space);
            spaces.push(saved.space_character_form);
        }
        // The engine was handed each of them, in order, including the one it
        // did not answer in time: that one takes force in its turn.
        let configured = managed.configured();
        let handed: Vec<_> = configured.iter().map(|c| c.space_character_form).collect();
        assert_eq!(handed, spaces);
    }
    #[test]
    fn settings_saved_after_the_engine_queue_closes_are_reported_as_unconfirmed() {
        let mut managed = Managed::new(&[]);
        let (tx, rx) = mpsc::sync_channel(1);
        drop(rx);
        managed.tx = tx;
        let reply = managed
            .change(serde_json::json!({"space_character_form":"full_width"}))
            .unwrap();
        assert_eq!(
            reply,
            serde_json::json!({"saved":true, "input":"unconfirmed"})
        );
        assert!(
            config::Config::load(&managed.file())
                .unwrap()
                .input()
                .fullwidth_idle_space()
        );
        assert_eq!(managed.shown()["space_character_form"], "full_width");
        assert!(managed.configured().is_empty());
    }
    #[test]
    fn a_value_this_version_does_not_know_is_refused_before_anything_is_saved() {
        let managed = Managed::new(&[]);
        for changes in [
            serde_json::json!({ "punctuation_method": "ideographic" }),
            serde_json::json!({ "space_character_form": 2 }),
            serde_json::json!({ "symbol_method": null }),
            serde_json::json!({ "numpad_character_form": "quarter_width" }),
            // One good value does not carry a bad one through.
            serde_json::json!({ "font_size": 20.0, "symbol_method": "SQUARE_BRACKET_SLASH" }),
        ] {
            assert!(managed.change(changes.clone()).is_err(), "{changes}");
        }
        // The whole settings at once are checked the same way.
        let mut whole = managed.shown();
        whole["punctuation_method"] = "ideographic".into();
        assert!(managed.ask(manage::Action::SetSettings, whole).is_err());
        assert!(!managed.file().exists());
        assert_eq!(managed.shown()["punctuation_method"], "touten_kuten");
        assert!(managed.configured().is_empty());
    }
    #[test]
    fn a_choice_changed_back_to_its_default_is_saved_as_the_default() {
        use kanade_session::PunctuationMethod::{CommaPeriod, ToutenKuten};
        let named = |keys: &[String], key: &str| keys.iter().any(|saved| saved == key);
        let managed = Managed::new(&[InputChange::Applied; 3]);
        let chosen = serde_json::json!({
            "space_character_form": "full_width",
            "punctuation_method": "comma_period",
            "font_size": 20.0,
        });
        managed.change(chosen).unwrap();
        let keys = managed.saved_keys();
        assert!(named(&keys, "space_character_form"), "{keys:?}");
        assert!(named(&keys, "punctuation_method"));
        // The symbols were never chosen, so the file does not name them.
        assert!(!named(&keys, "symbol_method"));
        // The settings window sends the keys whose value changed. Going back
        // to a default is such a change, and what is shown never omits one.
        let shown = managed.shown();
        assert_eq!(shown["space_character_form"], "full_width");
        assert_eq!(shown["symbol_method"], "corner_bracket_middle_dot");
        managed
            .change(serde_json::json!({ "space_character_form": "half_width" }))
            .unwrap();
        let saved = config::Config::load(&managed.file()).unwrap();
        assert!(!saved.input().fullwidth_idle_space());
        // The other choice and the unrelated setting are kept.
        assert_eq!(saved.punctuation_method, CommaPeriod);
        assert_eq!(saved.font_size, 20.0);
        let keys = managed.saved_keys();
        assert!(!named(&keys, "space_character_form"), "{keys:?}");
        assert!(named(&keys, "punctuation_method"));
        assert_eq!(managed.shown()["space_character_form"], "half_width");
        // The whole settings saved at once give the same file.
        let mut whole = managed.shown();
        whole["punctuation_method"] = "touten_kuten".into();
        managed.ask(manage::Action::SetSettings, whole).unwrap();
        assert!(!named(&managed.saved_keys(), "punctuation_method"));
        let handed: Vec<_> = managed
            .configured()
            .iter()
            .map(|settings| {
                let input = settings.input();
                (input.fullwidth_idle_space(), input.punctuation)
            })
            .collect();
        assert_eq!(
            handed,
            [
                (true, CommaPeriod),
                (false, CommaPeriod),
                (false, ToutenKuten)
            ]
        );
    }
    /// One frontend of an engine that is driven turn by turn.
    struct Driven {
        engine: Engine<RustBackend>,
        last_sync: Instant,
        connection: u64,
        revision: Revision,
        seq: u64,
        idle_space: bool,
    }
    impl Driven {
        fn start(engine: Engine<RustBackend>) -> Self {
            let mut driven = Self {
                engine,
                last_sync: Instant::now(),
                connection: 0,
                revision: Revision::default(),
                seq: 0,
                idle_space: false,
            };
            driven.connect();
            driven
        }
        fn turn(&mut self, work: Work) {
            turn(
                &mut self.engine,
                Ok(work),
                &mut self.last_sync,
                &Mutex::default(),
            )
            .unwrap();
        }
        fn connect(&mut self) {
            let hello = Hello {
                min_version: CURRENT_VERSION,
                max_version: CURRENT_VERSION,
                ..Default::default()
            };
            let (tx, rx) = mpsc::sync_channel(1);
            let deadline = Instant::now() + ipc::QUEUE_TIMEOUT;
            self.turn(Work::Open(hello, Origin::default(), deadline, tx));
            let welcome = rx.try_recv().unwrap().unwrap();
            self.connection = welcome.connection;
            self.revision = Revision {
                connection: welcome.connection,
                context: 1,
                composition: 0,
            };
            self.seq = 0;
            self.idle_space = welcome.key_policy.unwrap().idle_space;
        }
        fn request(&mut self, body: request::Body) -> Result<Option<Response>, failure::Code> {
            let (tx, rx) = mpsc::sync_channel(1);
            let request = Request { body: Some(body) };
            let deadline = Instant::now() + ipc::QUEUE_TIMEOUT;
            self.turn(Work::Request(self.connection, request, deadline, tx));
            rx.try_recv().unwrap()
        }
        fn next_key(&mut self, key: Key) -> request::Body {
            self.seq += 1;
            request::Body::Key(KeyRequest {
                revision: Some(self.revision),
                event_seq: self.seq,
                key: Some(key),
                context: Some(Context {
                    privacy: Privacy::Private as i32,
                    ..Default::default()
                }),
                passed_through: false,
            })
        }
        /// Sends a key and returns its reply without acknowledging it.
        fn send(&mut self, key: Key) -> KeyReply {
            let body = self.next_key(key);
            let reply = self.request(body);
            let Some(response::Body::Key(reply)) = reply.unwrap().unwrap().body else {
                panic!("expected a key reply");
            };
            self.revision = reply.revision.unwrap();
            self.idle_space = reply.key_policy.unwrap().idle_space;
            reply
        }
        fn acknowledge(&mut self, reply: &KeyReply) {
            let ack = Ack {
                revision: reply.revision,
                event_seq: reply.event_seq,
                applied: true,
            };
            assert_eq!(self.request(request::Body::Ack(ack)), Ok(None));
        }
        fn press(&mut self, key: Key) -> KeyReply {
            let reply = self.send(key);
            self.acknowledge(&reply);
            reply
        }
        fn typed(&mut self, text: &str) -> KeyReply {
            self.press(Key {
                text: text.into(),
                ..Default::default()
            })
        }
        fn special(&mut self, key: SpecialKey) -> KeyReply {
            self.press(Key {
                special: key as i32,
                ..Default::default()
            })
        }
        fn configure(&mut self, settings: config::Config) -> InputChange {
            let (tx, rx) = mpsc::sync_channel(1);
            self.turn(Work::Configure(settings, None, tx));
            rx.try_recv().unwrap()
        }
    }
    fn displayed(reply: &KeyReply) -> String {
        reply.preedit.as_ref().map(surface).unwrap_or_default()
    }
    fn inserted(reply: &KeyReply) -> Option<&str> {
        reply.commit.as_ref().map(|commit| commit.value.as_str())
    }
    #[test]
    fn saved_input_settings_hold_from_the_next_key_and_survive_a_replacement() {
        use kanade_session::{PunctuationMethod, SpaceCharacterForm, SymbolMethod};
        let worker = RustBackend::new(
            kanade_converter::Dictionary::parse("1\n0\n", &["あ\t0\t0\t1\t亜\n"]).unwrap(),
        );
        let mut driven = Driven::start(Engine::new(worker, None));
        // By default an idle Space is the application's: the worker declines
        // it even from a frontend that sends it as its own.
        assert!(!driven.idle_space);
        let space = driven.special(SpecialKey::Space);
        assert!(!space.consumed && space.commit.is_none());
        let chosen = config::Config {
            space_character_form: SpaceCharacterForm::FullWidth,
            punctuation_method: PunctuationMethod::CommaPeriod,
            symbol_method: SymbolMethod::SquareBracketSlash,
            ..Default::default()
        };
        // Saved during a composition whose last edit was not acknowledged.
        // What was typed stays, a letter still gets its vowel, and the marks
        // that follow are those of the new settings.
        assert_eq!(displayed(&driven.typed(",")), "、");
        assert_eq!(displayed(&driven.typed("[")), "、「");
        let waiting = driven.send(Key {
            text: "k".into(),
            ..Default::default()
        });
        assert_eq!(displayed(&waiting), "、「k");
        assert_eq!(driven.configure(chosen.clone()), InputChange::Applied);
        assert_eq!(driven.engine.input, chosen.input());
        driven.acknowledge(&waiting);
        assert_eq!(displayed(&driven.typed("a")), "、「か");
        assert!(driven.idle_space);
        assert_eq!(displayed(&driven.typed(",")), "、「か，");
        assert_eq!(displayed(&driven.typed("]")), "、「か，］");
        assert_eq!(displayed(&driven.typed("/")), "、「か，］／");
        assert_eq!(
            inserted(&driven.special(SpecialKey::Enter)),
            Some("、「か，］／")
        );
        let space = driven.special(SpecialKey::Space);
        assert!(space.consumed);
        assert_eq!(inserted(&space), Some("\u{3000}"));
        assert!(displayed(&space).is_empty());
        // With a reading the same key converts. A conversion on display is
        // kept as well, and the mark typed after it is a new one.
        driven.typed("a");
        let converted = driven.special(SpecialKey::Space);
        assert!(converted.consumed && converted.commit.is_none());
        assert!(converted.candidates.is_some());
        assert_eq!(displayed(&converted), "亜");
        let japanese = config::Config {
            punctuation_method: PunctuationMethod::ToutenKuten,
            ..chosen.clone()
        };
        assert_eq!(driven.configure(japanese.clone()), InputChange::Applied);
        let mark = driven.typed(",");
        assert_eq!(inserted(&mark), Some("亜"));
        assert_eq!(displayed(&mark), "、");
        driven.special(SpecialKey::Enter);
        // Saved with nothing composed, and saved again.
        assert_eq!(driven.configure(chosen.clone()), InputChange::Applied);
        assert_eq!(driven.configure(chosen.clone()), InputChange::Applied);
        assert_eq!(displayed(&driven.typed(",")), "，");
        // A replacement of the worker starts with what is in force.
        driven.engine.recover_worker();
        assert_eq!(driven.engine.input, chosen.input());
        driven.connect();
        assert!(driven.idle_space);
        assert_eq!(
            inserted(&driven.special(SpecialKey::Space)),
            Some("\u{3000}")
        );
        assert_eq!(displayed(&driven.typed(",")), "，");
        assert_eq!(displayed(&driven.typed("]")), "，］");
    }
    #[cfg(unix)]
    #[test]
    fn a_full_table_preserves_existing_connections_and_refuses_new_admission() {
        use std::io::Read;
        let mut connections = Connections::default();
        let mut peers = Vec::new();
        for id in 1..=Connections::LIMIT as u64 {
            let (server, client) = NativeStream::pair().unwrap();
            connections.admit(id, &server).unwrap();
            peers.push((id, server, client));
        }
        // Nothing is closed for being idle while there is room.
        for (_, _, client) in &peers {
            client.set_nonblocking(true).unwrap();
            let mut byte = [0];
            let idle = (&*client).read(&mut byte).unwrap_err();
            assert_eq!(idle.kind(), io::ErrorKind::WouldBlock);
        }
        // Capacity pressure cannot evict a paused or active composition.
        let next = Connections::LIMIT as u64 + 1;
        let (server, _client) = NativeStream::pair().unwrap();
        assert_eq!(
            connections.admit(next, &server).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(connections.open.len(), Connections::LIMIT);
        let mut byte = [0];
        for (_, _, client) in &peers {
            let quiet = (&*client).read(&mut byte).unwrap_err();
            assert_eq!(quiet.kind(), io::ErrorKind::WouldBlock);
        }
        connections.closed(peers[0].0);
        assert_eq!(connections.open.len(), Connections::LIMIT - 1);
        connections.admit(next, &server).unwrap();
        assert_eq!(connections.open.len(), Connections::LIMIT);
    }
    #[test]
    fn a_welcome_delayed_past_recovery_cannot_register_a_lost_session() {
        #[cfg(unix)]
        let (server, client) = NativeStream::pair().unwrap();
        #[cfg(windows)]
        let (server, client) = {
            use ipc::windows::{Listener, Program, instance_endpoint};
            let name = instance_endpoint(&format!("late-welcome-{}", std::process::id())).unwrap();
            let mut listener = Listener::bind_to(&name).unwrap();
            let program = Program::Win32(std::env::current_exe().unwrap());
            let client = NativeStream::connect_to(&name, &program).unwrap();
            (listener.accept().unwrap(), client)
        };
        let mut connections = Connections::default();
        // The engine has handed off welcome 7, but its connection thread
        // has yet to run when the worker is replaced.
        connections.retire(7);
        assert_eq!(
            connections.admit(7, &server).unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert!(connections.open.is_empty());
        // Only an open processed on the next worker can now be admitted.
        connections.admit(8, &server).unwrap();
        connections.closed(7);
        assert_eq!(connections.open.len(), 1);
        connections.retire(8);
        assert!(connections.open.is_empty());
        #[cfg(unix)]
        assert!(
            !ipc::unix::DeadlineStream::new(client, KEY_TIMEOUT)
                .unwrap()
                .peer_open()
        );
        #[cfg(windows)]
        assert!(!client.peer_open());
    }
    #[test]
    fn a_panic_ends_its_turn_and_the_waiting_connection_learns_at_once() {
        let mut storm = Storm::default();
        let (reply, response) = mpsc::sync_channel::<Result<Welcome, failure::Code>>(1);
        let interrupted = contain(
            move || {
                // The reply belongs to the turn and is dropped with it.
                let _reply = reply;
                panic!("a defect met while handling a request");
            },
            &mut storm,
        );
        assert!(matches!(interrupted, Ok(None)));
        let started = Instant::now();
        assert_eq!(
            response.recv_timeout(ipc::REQUEST_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(started.elapsed() < ipc::REQUEST_TIMEOUT / 2);
        // Turns without a panic pass through, including one that ends the
        // engine for a recorded reason.
        assert!(matches!(
            contain(|| Ok(Flow::Continue), &mut storm),
            Ok(Some(Flow::Continue))
        ));
        assert!(matches!(
            contain(|| Ok(Flow::Stop), &mut storm),
            Ok(Some(Flow::Stop))
        ));
        assert!(contain(|| anyhow::bail!("the worker cannot start"), &mut storm).is_err());
    }
    #[test]
    fn panics_that_keep_recurring_end_the_engine() {
        let start = Instant::now();
        let seconds = Duration::from_secs;
        // A defect met now and then is survived every time.
        let mut storm = Storm::default();
        for occurrence in 0..20 {
            assert!(!storm.note(start + seconds(61) * occurrence));
        }
        // More than the tolerated number inside one window is not.
        let mut storm = Storm::default();
        for occurrence in 0..Storm::TOLERATED as u32 {
            assert!(!storm.note(start + seconds(10) * occurrence));
        }
        assert!(storm.note(start + seconds(45)));
        let mut storm = Storm::default();
        let mut tolerated = 0;
        while matches!(contain(|| panic!("again"), &mut storm), Ok(None)) {
            tolerated += 1;
        }
        assert_eq!(tolerated, Storm::TOLERATED);
    }
    #[test]
    fn a_connection_that_panics_returns_its_slot_and_closes_its_session() {
        let active = Arc::new(AtomicUsize::new(0));
        let mut slots: Vec<_> = (0..Slot::LIMIT)
            .map(|_| Slot::take(&active).unwrap())
            .collect();
        assert!(Slot::take(&active).is_none());
        let (tx, rx) = mpsc::sync_channel::<Work>(4);
        let slot = slots.pop().unwrap();
        let thread = std::thread::spawn(move || {
            let _slot = slot;
            let _leaving = Leaving(&tx, 7);
            panic!("a defect met on a connection thread");
        });
        assert!(thread.join().is_err());
        assert!(matches!(rx.try_recv(), Ok(Work::Close(7))));
        assert!(Slot::take(&active).is_some());
        drop(slots);
        assert_eq!(active.load(Ordering::Acquire), 0);
    }

    fn stream_pair() -> (NativeStream, NativeStream) {
        #[cfg(unix)]
        {
            let (server, client) = NativeStream::pair().unwrap();
            client.set_read_timeout(Some(KEY_TIMEOUT)).unwrap();
            (server, client)
        }
        #[cfg(windows)]
        {
            use ipc::windows::{Listener, Program, instance_endpoint};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let label = format!(
                "reuse-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let name = instance_endpoint(&label).unwrap();
            let mut listener = Listener::bind_to(&name).unwrap();
            let program = Program::Win32(std::env::current_exe().unwrap());
            let client = NativeStream::connect_to(&name, &program).unwrap();
            (listener.accept().unwrap(), client)
        }
    }

    fn wait_for_slots(pool: &ConnectionThreads, count: usize) {
        let until = Instant::now() + KEY_TIMEOUT;
        while pool.active.load(Ordering::Acquire) != count {
            assert!(Instant::now() < until, "connection slot not returned");
            std::thread::yield_now();
        }
    }

    /// The code with which the engine refused this peer, or nothing if it
    /// ended the connection without a word.
    fn refusal(client: &mut NativeStream) -> Option<failure::Code> {
        match ipc::receive::<Response, _>(client).ok()?.body {
            Some(response::Body::Failure(failure)) => Some(failure.code()),
            other => panic!("expected a refusal: {other:?}"),
        }
    }
    /// Longer than queued work may wait.
    const LONG: Duration = Duration::from_secs(2);

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_handshake_is_refused_in_words_and_during_a_long_turn_at_once() {
        let managed = Managed::new(&[]);
        for long in [true, false] {
            let progress = Progress::busy_for(Turn::Key, LONG);
            if !long {
                progress.rest();
            }
            let (tx, rx) = mpsc::sync_channel(4);
            let (server, mut client) = stream_pair();
            let admin = managed.admin.clone();
            let connection = std::thread::spawn(move || {
                serve_connection(server, &tx, &admin, &Mutex::default(), &progress)
            });
            let hello = Request {
                body: Some(request::Body::Hello(Hello::for_input())),
            };
            ipc::send(&mut client, &hello).unwrap();
            if !long {
                // Taken up too late, or there is no room for one more.
                let Ok(Work::Open(_, _, _, reply)) = rx.recv_timeout(KEY_TIMEOUT) else {
                    panic!("expected the handshake");
                };
                reply.send(Err(failure::Code::Unavailable)).unwrap();
            }
            assert_eq!(refusal(&mut client), Some(failure::Code::Unavailable));
            assert!(connection.join().unwrap().is_err());
            // During the long turn nothing was queued behind it.
            assert!(rx.try_recv().is_err());
        }
    }

    /// A connection with session 7, while the test stands for the engine.
    struct Opened {
        client: NativeStream,
        rx: mpsc::Receiver<Work>,
        progress: Arc<Progress>,
        thread: std::thread::JoinHandle<io::Result<()>>,
    }
    impl Opened {
        /// During a turn that is already long.
        fn start() -> Self {
            let progress = Arc::new(Progress::busy_for(Turn::Other, LONG));
            let (tx, rx) = mpsc::sync_channel(4);
            let (server, mut client) = stream_pair();
            let admin = Managed::new(&[]).admin.clone();
            let seen = progress.clone();
            let thread = std::thread::spawn(move || {
                let welcome = Welcome {
                    connection: 7,
                    ..Default::default()
                };
                serve_session(server, welcome, &tx, &admin, &Mutex::default(), &seen)
            });
            let welcome: Response = ipc::receive(&mut client).unwrap();
            assert!(matches!(welcome.body, Some(response::Body::Welcome(_))));
            Self {
                client,
                rx,
                progress,
                thread,
            }
        }
        fn send(&mut self, body: request::Body) {
            ipc::send(&mut self.client, &Request { body: Some(body) }).unwrap();
        }
        fn acknowledge(&mut self) {
            self.send(request::Body::Ack(Ack::default()));
        }
        fn key(&mut self) {
            self.send(request::Body::Key(KeyRequest::default()));
        }
        /// The next request that the engine is handed, and where its answer
        /// goes.
        fn handed(&self) -> (Request, SyncSender<Answer>) {
            match self.rx.recv_timeout(KEY_TIMEOUT) {
                Ok(Work::Request(7, request, _, reply)) => (request, reply),
                _ => panic!("expected a request"),
            }
        }
        /// The connection is over, and the engine hears nothing else.
        fn over(self) -> io::Result<()> {
            let result = self.thread.join().unwrap();
            assert!(matches!(self.rx.try_recv(), Ok(Work::Close(7))));
            assert!(self.rx.try_recv().is_err());
            result
        }
    }
    type Answer = Result<Option<Response>, failure::Code>;
    fn key_answer() -> Answer {
        Ok(Some(Response {
            body: Some(response::Body::Key(KeyReply::default())),
        }))
    }

    #[test]
    fn a_request_on_an_open_connection_is_refused_at_once_during_a_long_turn() {
        let mut opened = Opened::start();
        opened.key();
        assert_eq!(
            refusal(&mut opened.client),
            Some(failure::Code::Unavailable)
        );
        assert!(opened.over().is_err());
    }

    /// Nobody waits for an acknowledgement. It is not refused for a long turn,
    /// and what its peer sends next does not wait for its answer.
    #[test]
    fn an_acknowledgement_is_handed_over_during_a_long_turn_and_its_connection_goes_on() {
        let mut opened = Opened::start();
        opened.acknowledge();
        let (request, acknowledged) = opened.handed();
        assert!(acknowledges(&request));
        // The turn has ended, and the engine is on its way.
        opened.progress.rest();
        opened.key();
        let (request, reply) = opened.handed();
        assert!(!acknowledges(&request));
        acknowledged.send(Ok(None)).unwrap();
        reply.send(key_answer()).unwrap();
        let answer: Response = ipc::receive(&mut opened.client).unwrap();
        assert!(matches!(answer.body, Some(response::Body::Key(_))));
        // The next one is answered in time, as usual.
        opened.acknowledge();
        opened.handed().1.send(Ok(None)).unwrap();
        opened.send(request::Body::Close(true));
        assert!(opened.over().is_ok());
    }

    /// A key that is refused ends its connection, but not what came before it:
    /// the engine finds the acknowledgement first and the end after it.
    #[test]
    fn an_acknowledgement_stays_queued_when_the_next_key_is_refused() {
        let mut opened = Opened::start();
        opened.acknowledge();
        let (_, acknowledged) = opened.handed();
        opened.key();
        let refused = Some(failure::Code::Unavailable);
        assert_eq!(refusal(&mut opened.client), refused);
        assert!(opened.over().is_err());
        // Nobody is left to hear of it.
        assert!(acknowledged.send(Ok(None)).is_err());
    }

    #[test]
    fn a_late_acknowledgement_that_fails_ends_the_session_with_the_next_request() {
        let mut opened = Opened::start();
        opened.acknowledge();
        let (_, acknowledged) = opened.handed();
        opened.progress.rest();
        opened.key();
        let (_, reply) = opened.handed();
        acknowledged.send(Err(failure::Code::Stale)).unwrap();
        reply.send(key_answer()).unwrap();
        assert_eq!(refusal(&mut opened.client), Some(failure::Code::Stale));
        assert!(opened.over().is_err());
    }

    #[test]
    fn a_connection_has_one_acknowledgement_waiting_at_most() {
        let mut opened = Opened::start();
        opened.acknowledge();
        let (_, _acknowledged) = opened.handed();
        opened.acknowledge();
        assert_eq!(refusal(&mut opened.client), None);
        assert!(opened.over().is_err());
    }

    /// The first choice for a reading is another word, so this one is learned.
    const CHOSEN: &str = "阿";

    /// The engine takes up an acknowledgement however late. The choice that
    /// the document shows is learned and the session goes on. One for a
    /// session that is over is dropped, and no later session takes it. What
    /// the user has cleared meanwhile does not come back with it.
    #[test]
    fn a_late_acknowledgement_is_learned_from_unless_its_session_is_over() {
        for (over, cleared) in [(false, false), (true, false), (false, true)] {
            let data = tempfile::tempdir().unwrap();
            let learning = kanade_learn::service::LearningService::start(
                data.path().join("learning.json"),
                data.path().join("none.hsd"),
            )
            .unwrap();
            let words = ["あ\t0\t0\t1\t亜\n", "あ\t0\t0\t2\t阿\n"];
            let dictionary = kanade_converter::Dictionary::parse("1\n0\n", &words).unwrap();
            let engine = Engine::new(RustBackend::new(dictionary), Some(learning.clone()));
            let mut driven = Driven::start(engine);
            let late = |driven: &mut Driven, body: request::Body| {
                let (reply, answer) = mpsc::sync_channel(1);
                let request = Request { body: Some(body) };
                let passed = Instant::now() - Duration::from_millis(1);
                driven.turn(Work::Request(driven.connection, request, passed, reply));
                answer.try_recv().unwrap()
            };
            let in_an_ordinary_field = |driven: &mut Driven, key: Key| {
                let mut body = driven.next_key(key);
                let request::Body::Key(key) = &mut body else {
                    unreachable!();
                };
                key.context = Some(Context {
                    privacy: Privacy::Normal as i32,
                    app: "com.example.Editor".into(),
                    ..Default::default()
                });
                body
            };
            let special = |special: SpecialKey| Key {
                special: special as i32,
                ..Default::default()
            };
            let letter = Key {
                text: "a".into(),
                ..Default::default()
            };
            let [space, enter] = [SpecialKey::Space, SpecialKey::Enter].map(special);
            let mut last = KeyReply::default();
            for key in [letter.clone(), space.clone(), space, enter] {
                if last.event_seq != 0 {
                    driven.acknowledge(&last);
                }
                let body = in_an_ordinary_field(&mut driven, key);
                let Ok(Some(Response {
                    body: Some(response::Body::Key(reply)),
                })) = driven.request(body)
                else {
                    panic!("expected a key reply");
                };
                driven.revision = reply.revision.unwrap();
                last = reply;
            }
            assert_eq!(last.commit.as_ref().unwrap().value, CHOSEN);
            if cleared {
                use kanade_learn::service::{AdminAction, Managed};
                let cleared = learning.manage_with_timeout(AdminAction::Clear, PATIENT);
                assert_eq!(cleared.unwrap(), Managed::Saved);
            }
            let acknowledged = request::Body::Ack(Ack {
                revision: last.revision,
                event_seq: last.event_seq,
                applied: true,
            });
            if over {
                driven.turn(Work::Close(driven.connection));
                let stale = Err(failure::Code::Stale);
                assert_eq!(late(&mut driven, acknowledged.clone()), stale);
                // The frontend has a new session by now.
                driven.connect();
                assert!(late(&mut driven, acknowledged).is_err());
            } else {
                assert_eq!(late(&mut driven, acknowledged), Ok(None));
                // A key that comes as late is not taken up, and changes
                // nothing. Its peer has given up on it.
                let key = in_an_ordinary_field(&mut driven, letter);
                let refused = Err(failure::Code::Unavailable);
                assert_eq!(late(&mut driven, key.clone()), refused);
                assert!(matches!(driven.request(key), Ok(Some(_))));
            }
            learning.flush_with_timeout(PATIENT).unwrap();
            let learned: Vec<_> = learning
                .read(|store| {
                    let records = store.records();
                    records
                        .map(|record| record.correction.accepted.clone())
                        .collect()
                })
                .unwrap();
            let expected: &[&str] = if over || cleared { &[] } else { &[CHOSEN] };
            assert_eq!(learned, expected);
        }
    }

    /// Takes up `work` in a turn that has already been long, and returns what
    /// its peer was answered. At that moment the turn is not over yet.
    fn answered_late<T: Send + 'static>(
        engine: &mut Engine<RustBackend>,
        work: impl FnOnce(Instant, SyncSender<T>) -> Work,
    ) -> T {
        let progress = Arc::new(Progress::busy_for(Turn::Key, LONG));
        engine.progress = progress.clone();
        let (reply, answer) = mpsc::sync_channel(0);
        let peer = std::thread::spawn(move || {
            let answer = answer.recv().unwrap();
            // What the peer sends next is not refused for its own turn.
            assert!(!progress.overdue());
            answer
        });
        let work = work(Instant::now() + QUEUE_TIMEOUT, reply);
        turn(engine, Ok(work), &mut Instant::now(), &Mutex::default()).unwrap();
        peer.join().unwrap()
    }
    #[test]
    fn a_peer_that_was_answered_late_can_go_on_at_once() {
        let dictionary = kanade_converter::Dictionary::parse("1\n0\n", &["あ\t0\t0\t1\t亜\n"]);
        let mut engine = Engine::new(RustBackend::new(dictionary.unwrap()), None);
        let welcome = answered_late(&mut engine, |deadline, reply| {
            Work::Open(Hello::for_input(), Origin::default(), deadline, reply)
        });
        let connection = welcome.unwrap().connection;
        let key = Request {
            body: Some(request::Body::Key(KeyRequest {
                revision: Some(Revision {
                    connection,
                    context: 1,
                    composition: 0,
                }),
                event_seq: 1,
                key: Some(Key {
                    text: "a".into(),
                    ..Default::default()
                }),
                context: Some(Context::default()),
                passed_through: false,
            })),
        };
        let reply = answered_late(&mut engine, |deadline, reply| {
            Work::Request(connection, key, deadline, reply)
        });
        assert!(matches!(reply, Ok(Some(_))));
    }

    // The macOS engine only accepts peers from the signed bundle. An
    // unsigned UnixStream::pair in this test binary cannot identify one.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn connection_threads_reuse_only_the_threads_across_a_hundred_sessions() {
        let managed = Managed::new(&[]);
        let admin = managed.admin.clone();
        let (tx, rx) = mpsc::sync_channel(4);
        let editing = Arc::new(Mutex::new(Connections::default()));
        let connections = editing.clone();
        // The thread that stands for the engine's is never on a long turn.
        let progress = Progress::default();
        progress.rest();
        let mut pool = ConnectionThreads::new(move |stream| {
            serve_connection(stream, &tx, &admin, &connections, &progress).unwrap();
        });
        assert_eq!(pool.spawned, ConnectionThreads::IDLE);
        for id in 1..=100 {
            let (server, mut client) = stream_pair();
            pool.admit(server).unwrap();
            let hello = Hello::for_input();
            ipc::send(
                &mut client,
                &Request {
                    body: Some(request::Body::Hello(hello)),
                },
            )
            .unwrap();
            let Work::Open(_, _, _, opened) = rx.recv_timeout(KEY_TIMEOUT).unwrap() else {
                panic!("each client must open a fresh session");
            };
            let welcome = Welcome {
                version: CURRENT_VERSION,
                connection: id,
                ..Default::default()
            };
            opened.send(Ok(welcome.clone())).unwrap();
            let reply: Response = ipc::receive(&mut client).unwrap();
            assert_eq!(reply.body, Some(response::Body::Welcome(welcome)));

            // Alternate groups of ordinary and protected fields so each
            // waiting thread sees both, with and without preceding text.
            let context = if ((id - 1) / ConnectionThreads::IDLE as u64).is_multiple_of(2) {
                Context {
                    privacy: Privacy::Normal as i32,
                    preceding_text: "example".into(),
                    ..Default::default()
                }
            } else {
                Context {
                    privacy: Privacy::Private as i32,
                    ..Default::default()
                }
            };
            let request = Request {
                body: Some(request::Body::Key(KeyRequest {
                    revision: Some(Revision {
                        connection: id,
                        context: 1,
                        composition: 0,
                    }),
                    event_seq: 1,
                    key: Some(Key::default()),
                    context: Some(context),
                    ..Default::default()
                })),
            };
            ipc::send(&mut client, &request).unwrap();
            let Work::Request(session, received, _, reply) = rx.recv_timeout(KEY_TIMEOUT).unwrap()
            else {
                panic!("expected this session's request");
            };
            assert_eq!(session, id);
            assert!(received == request);
            reply
                .send(Ok(Some(Response {
                    body: Some(response::Body::Key(KeyReply::default())),
                })))
                .unwrap();
            ipc::receive::<Response, _>(&mut client).unwrap();
            ipc::send(
                &mut client,
                &Request {
                    body: Some(request::Body::Close(true)),
                },
            )
            .unwrap();
            assert!(
                matches!(rx.recv_timeout(KEY_TIMEOUT), Ok(Work::Close(session)) if session == id)
            );
            wait_for_slots(&pool, 0);
            assert!(editing.lock().unwrap().open.is_empty());
        }
        assert_eq!(pool.spawned, ConnectionThreads::IDLE);
    }

    #[test]
    fn connection_threads_recover_the_peer_when_an_idle_thread_is_gone() {
        let (tx, rx) = mpsc::channel();
        let mut pool = ConnectionThreads::new(move |mut stream| {
            let hello: Request = ipc::receive(&mut stream).unwrap();
            tx.send(hello).unwrap();
        });
        // Substitute a receiver that exited immediately before handoff.
        assert_eq!(pool.ready.try_iter().count(), ConnectionThreads::IDLE);
        let (gone, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        pool.returning.try_send(gone).unwrap();
        let (server, mut client) = stream_pair();
        pool.admit(server).unwrap();
        let request = Request {
            body: Some(request::Body::Hello(Hello::for_input())),
        };
        ipc::send(&mut client, &request).unwrap();
        assert_eq!(rx.recv_timeout(KEY_TIMEOUT).unwrap(), request);
        wait_for_slots(&pool, 0);
        assert_eq!(pool.spawned, ConnectionThreads::IDLE + 1);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn connection_threads_refuse_the_33rd_peer_and_replace_a_panicked_thread() {
        let (tx, rx) = mpsc::channel();
        let mut pool = ConnectionThreads::new(move |_| {
            let (release, gate) = mpsc::channel();
            tx.send(release).unwrap();
            assert!(!gate.recv().unwrap_or(false), "injected connection failure");
        });
        let mut peers = Vec::new();
        for _ in 0..32 {
            pool.admit(stream_pair().0).unwrap();
            peers.push(rx.recv_timeout(KEY_TIMEOUT).unwrap());
        }
        assert!(matches!(
            pool.admit(stream_pair().0),
            Err(Event::ConnectionRefusedAtCapacity)
        ));
        peers.pop().unwrap().send(true).unwrap();
        wait_for_slots(&pool, 31);
        pool.admit(stream_pair().0).unwrap();
        peers.push(rx.recv_timeout(KEY_TIMEOUT).unwrap());
        for peer in peers {
            peer.send(false).unwrap();
        }
        wait_for_slots(&pool, 0);
        assert_eq!(pool.ready.try_iter().count(), ConnectionThreads::IDLE);
    }
}
