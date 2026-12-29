use crate::{Engine, InputChange, config};
mod admin;
mod dictionary;
#[cfg(unix)]
use kanade_ipc::unix::{secure_directory, verify_peer};
#[cfg(windows)]
use kanade_ipc::windows::{Pipe as NativeStream, PipeDisconnect as Disconnect};
use kanade_ipc::{
    self as ipc,
    diagnostics::{Detail, Event, Thread, record, record_with},
    *,
};
pub use kanade_learn::block_reading_key;
use kanade_mozc::{Mozc, OwnWork, StartError};
#[cfg(unix)]
use std::fs;
use std::fs::File;
#[cfg(unix)]
use std::os::unix::{
    fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
    net::{UnixListener, UnixStream as NativeStream},
};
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
    /// A key with this text panics on the thread that handles every request.
    pub const PANIC_KEY: &str = "\u{1}panic";
    /// Stands for text a real panic could quote. It must never be recorded.
    pub const PANIC_MESSAGE: &str = "injected fault quoting ひみつのよみ";
    pub(super) fn check(request: &kanade_ipc::Request) {
        if let Some(kanade_ipc::request::Body::Key(key)) = &request.body
            && key.key.as_ref().is_some_and(|key| key.text == PANIC_KEY)
        {
            panic!("{PANIC_MESSAGE}");
        }
    }
}

enum Work {
    Date(Option<crate::dates::Calendar>),
    Dictionary(Box<dictionary::Command>),
    ClearMozcLearning(
        kanade_mozc::LearningKind,
        Instant,
        SyncSender<Result<(), failure::Code>>,
    ),
    Projects(Arc<kanade_indexer::Catalog>, SyncSender<()>),
    /// Saved settings, answered with how far the input settings among them
    /// have reached the worker.
    Configure(config::Config, SyncSender<InputChange>),
    WorkerRunning(SyncSender<Option<bool>>),
    Open(Hello, Instant, SyncSender<Result<Welcome, failure::Code>>),
    Request(
        u64,
        Request,
        Instant,
        SyncSender<Result<Option<Response>, failure::Code>>,
    ),
    Close(u64),
    /// The listener gave up; nobody can connect to this process any more.
    #[cfg_attr(not(windows), allow(dead_code))]
    ListenerLost,
}
/// Records why the process is about to exit. The error itself may name a
/// path, so only the stage reaches the log.
fn fatal<T, E: Into<anyhow::Error>>(event: Event, result: Result<T, E>) -> anyhow::Result<T> {
    result.map_err(|error| {
        record(event);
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
/// Where the sentence search keeps its disposable profile: a directory of
/// the data directory, which one engine uses at a time. An engine is ended
/// from outside, at sign-out or by an update, and then removes nothing, so
/// what an earlier engine left there is removed when the next one starts.
/// In the system's directory for temporary files every such engine left a
/// profile for good.
fn search_profiles(data: &Path) -> PathBuf {
    let directory = data.join("mozc-search");
    // Left where it is if it cannot be removed: a profile in it is only
    // ever used by the worker that created it.
    let _ = std::fs::remove_dir_all(&directory);
    directory
}
/// Reads the settings file and starts the learning store. Neither one that
/// exists but cannot be read stops the engine, or is written while it runs:
/// it may come from a newer version or be under repair. Settings that cannot
/// be read are `None`, and the engine keeps every optional feature off; a
/// store that cannot be read leaves Kanade's correction learning off.
fn open_stores(
    data: &Path,
) -> anyhow::Result<(
    Option<config::Config>,
    Option<kanade_learn::service::LearningService>,
)> {
    let settings = config::Config::load(&settings_file(data))
        .inspect_err(|_| record(Event::SettingsUnreadable))
        .ok();
    let path = learning_file(data);
    let learning = match kanade_learn::Store::load(&path) {
        // A store that was read is not reported as unreadable when only its
        // thread cannot start.
        Ok(store) => Some(fatal(
            Event::FatalThread,
            kanade_learn::service::LearningService::with_dictionary_fallback(
                store,
                path,
                data.join("dict/ipadic.hsd"),
                bundled_dictionary(),
            ),
        )?),
        Err(_) => {
            record(Event::LearningStoreUnreadable);
            None
        }
    };
    Ok((settings, learning))
}
/// Replaces a failed worker. One failed attempt does not end the engine: a
/// fresh process can answer its first calls slowly, and exiting leaves every
/// frontend without conversion until the service manager starts it again.
/// Every attempt is reported with its number, how long it took and how much
/// of that the engine took itself; a failed one also with the step at which
/// the new worker did not become ready.
fn restart(
    mut attempt: impl FnMut() -> Result<OwnWork, StartError>,
    pause: Duration,
    mut report: impl FnMut(Event, Detail),
) -> Result<(), StartError> {
    const ATTEMPTS: u32 = 3;
    let mut round = 1;
    loop {
        let started = Instant::now();
        let failure = match attempt() {
            Ok(own) => {
                let detail = Detail::start(None, started.elapsed(), Some(round));
                let detail = detail.with_own_work(own.verify, own.spawn);
                report(Event::WorkerRestarted, detail);
                return Ok(());
            }
            Err(failure) => failure,
        };
        let stopped_at = Some((failure.stage, failure.outcome));
        let detail = Detail::start(stopped_at, started.elapsed(), Some(round))
            .with_own_work(failure.own.verify, failure.own.spawn);
        if round == ATTEMPTS {
            report(Event::FatalWorkerRestart, detail);
            return Err(failure);
        }
        report(Event::WorkerRestartFailed, detail);
        std::thread::sleep(pause * round);
        round += 1;
    }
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
    engine: &mut Engine<Mozc>,
    connections: &Mutex<Connections>,
    last_sync: &mut Instant,
) -> anyhow::Result<()> {
    connections
        .lock()
        .map_err(|_| io::Error::from(io::ErrorKind::Other))?
        .retire(engine.next_epoch);
    let pause = Duration::from_millis(200);
    restart(|| engine.recover_worker(), pause, record_with)?;
    // The new worker synced its own history during startup.
    *last_sync = Instant::now();
    Ok(())
}
/// Hands the worker input settings that were saved while a composition was
/// displayed or a document edit awaited its acknowledgement, once neither is
/// left. This runs after the reply to the request that ended them was sent,
/// never within a key. A worker that did not take them may type either way,
/// so it is replaced before it is given input.
fn settle(
    engine: &mut Engine<Mozc>,
    connections: &Mutex<Connections>,
    until: Instant,
    last_sync: &mut Instant,
) -> anyhow::Result<()> {
    if !engine.worker_healthy() || engine.settle_input_by(until) == InputChange::Failed {
        recover(engine, connections, last_sync)?;
    }
    Ok(())
}
/// One admitted connection. The slot is returned when its thread ends,
/// however it ends: a panic there must not use up the limit for good.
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
/// The engine session of one connection. It is closed when the connection's
/// thread ends, however it ends, so the session cannot outlive its frontend.
struct Leaving<'a>(&'a SyncSender<Work>, u64);
impl Drop for Leaving<'_> {
    fn drop(&mut self) {
        let _ = self.0.send(Work::Close(self.1));
    }
}
/// A connection's entry in the table, removed when its thread ends.
struct Admitted<'a>(&'a Mutex<Connections>, u64);
impl Drop for Admitted<'_> {
    fn drop(&mut self) {
        if let Ok(mut connections) = self.0.lock() {
            connections.closed(self.1);
        }
    }
}
/// Hands one accepted peer to its own thread, or turns it away.
fn admit(
    stream: NativeStream,
    active: &Arc<AtomicUsize>,
    tx: &SyncSender<Work>,
    administration: &Arc<admin::Administration>,
    connections: &Arc<Mutex<Connections>>,
) {
    let Some(slot) = Slot::take(active) else {
        // Dropping the stream closes it; the frontend tries again later.
        record(Event::ConnectionRefusedAtCapacity);
        return;
    };
    let tx = tx.clone();
    let administration = administration.clone();
    let connections = connections.clone();
    let spawned = std::thread::Builder::new()
        .name(Thread::CONNECTION.into())
        .spawn(move || {
            let _slot = slot;
            let _ = serve_connection(stream, &tx, &administration, &connections);
        });
    if spawned.is_err() {
        // This peer is lost, with its slot returned. Later ones may fare better.
        record(Event::ConnectionThreadFailed);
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
/// Only the two immutable OnceLocks are independent of the worker's settings
/// and profile. The scope joins the loader even on a failed start. If no
/// thread is available, Engine::new still loads both before we bind.
fn start_with_preload<T>(load: impl FnOnce() + Send, start: impl FnOnce() -> T) -> T {
    std::thread::scope(|scope| {
        let _ = std::thread::Builder::new().spawn_scoped(scope, load);
        start()
    })
}

fn start_worker(
    worker: &Path,
    profile: &Path,
    input: kanade_mozc::InputSettings,
) -> Result<Mozc, StartError> {
    let started = Instant::now();
    // The saved input settings are part of the configuration that makes the
    // worker ready, within the budget of its start. It never serves with the
    // defaults first, and nothing is written a second time for them.
    let backend = Mozc::start_with(worker, profile, input).inspect_err(|failure| {
        let stopped_at = Some((failure.stage, failure.outcome));
        let detail = Detail::start(stopped_at, started.elapsed(), None)
            .with_own_work(failure.own.verify, failure.own.spawn);
        record_with(Event::FatalWorkerStart, detail);
    })?;
    // How long the first worker took is recorded as for a replacement. At
    // sign-in it is most of the time before the engine serves anybody.
    let own = backend.own_work();
    let detail = Detail::start(None, started.elapsed(), None);
    record_with(
        Event::WorkerStarted,
        detail.with_own_work(own.verify, own.spawn),
    );
    Ok(backend)
}

pub fn serve(path: &Path, worker: &Path, data: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    let _lock = {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        fatal(Event::FatalSocketDirectory, secure_directory(parent))?;
        let lock = fatal(
            Event::FatalSocketDirectory,
            File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .mode(0o600)
                .open(parent.join("engine.lock")),
        )?;
        fatal(
            Event::FatalAlreadyRunning,
            lock.try_lock().map_err(|_| AlreadyRunning),
        )?;
        fatal(
            Event::FatalSocketDirectory,
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_socket() => fs::remove_file(path),
                Ok(_) => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            },
        )?;
        lock
    };
    // Two engines must not share a learning store and a conversion profile.
    // The pipe name cannot tell: an isolated instance has its own.
    #[cfg(windows)]
    let _lock = {
        let lock = fatal(
            Event::FatalConfiguration,
            std::fs::create_dir_all(data).and_then(|()| {
                File::options()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(data.join("engine.lock"))
            }),
        )?;
        fatal(
            Event::FatalAlreadyRunning,
            lock.try_lock().map_err(|_| AlreadyRunning),
        )?;
        lock
    };
    let (settings, learning) = open_stores(data)?;
    let in_force = settings.clone().unwrap_or_else(config::Config::unreadable);
    let project_changes = kanade_indexer::watch::catalog_changes(&data.join("kanade/projects"));
    let profile = data.join("mozc");
    let backend = start_with_preload(
        || {
            crate::english::Spellings::bundled();
            kanade_emoji::Catalog::bundled();
        },
        || start_worker(worker, &profile, in_force.input()),
    )?;
    let projects =
        Arc::new(kanade_indexer::Catalog::load(&data.join("kanade/projects")).unwrap_or_default());
    // Model records are read and the worker is started on background threads.
    let llm = kanade_llm::Manager::open(
        data.join("kanade/llm"),
        kanade_llm::default_worker(),
        in_force.llm,
    );
    let administration = Arc::new(admin::Administration::new(
        data.to_owned(),
        settings,
        learning.clone(),
        projects.clone(),
        llm.clone(),
    ));
    let mut engine = Engine::new(backend, learning);
    engine.keep_search_profiles_in(search_profiles(data));
    #[cfg(windows)]
    {
        engine.space_event =
            ipc::windows::SpacePublisher::create(engine.input.fullwidth_idle_space()).ok();
    }
    engine.set_reranker(Some(Box::new(llm.service())));
    engine.set_calendar(crate::dates::Calendar::local());
    engine.configure(in_force);
    engine.set_projects(projects);
    #[cfg(unix)]
    let listener = fatal(Event::FatalListener, UnixListener::bind(path))?;
    #[cfg(unix)]
    fatal(
        Event::FatalListener,
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)),
    )?;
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
        .and_then(kanade_ipc::windows::Listener::bind_to)
    {
        Ok(listener) => listener,
        // ERROR_ACCESS_DENIED: the name already has its first instance, which
        // belongs to an engine with another data directory.
        Err(error) if error.raw_os_error() == Some(5) => {
            return fatal(Event::FatalAlreadyRunning, Err(AlreadyRunning));
        }
        Err(error) => return fatal(Event::FatalListener, Err(error)),
    };
    let (tx, rx) = mpsc::sync_channel::<Work>(64);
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
            let administration = administration.clone();
            let tx = tx.clone();
            std::thread::Builder::new()
                .name("kanade-project-reload".into())
                .spawn(move || {
                    let mut retry: Option<Duration> = None;
                    while let Ok(changed) = changes.wait(retry.unwrap_or(Duration::from_secs(3600)))
                    {
                        if !changed && retry.is_none() {
                            continue;
                        }
                        match administration.reload_projects(&tx) {
                            Ok(false) => retry = None,
                            outcome => {
                                #[allow(
                                    clippy::print_stderr,
                                    reason = "fixed message without project data"
                                )]
                                if outcome.is_err() {
                                    eprintln!("project reload failed; vocabulary disabled");
                                }
                                retry = Some(
                                    (retry.unwrap_or(Duration::from_millis(2500)) * 2)
                                        .min(Duration::from_secs(300)),
                                );
                            }
                        }
                    }
                })
                .inspect_err(|_| record(Event::FatalThread))?;
        }
        #[allow(clippy::print_stderr, reason = "fixed message without project data")]
        Err(_) => eprintln!("project notifications unavailable; explicit reload required"),
    }
    let active = Arc::new(AtomicUsize::new(0));
    let connections = Arc::new(Mutex::new(Connections::default()));
    let editing = connections.clone();
    std::thread::Builder::new()
        .name(Thread::LISTENER.into())
        .spawn(move || {
            #[cfg(unix)]
            for stream in listener.incoming().flatten() {
                admit(stream, &active, &tx, &administration, &connections);
            }
            // One peer that cannot be accepted says nothing about the next.
            // Only a listener that stays unable to offer a pipe instance ends
            // the engine, so that a new process can take the endpoint: a
            // process nobody can connect to is worse than none.
            #[cfg(windows)]
            {
                use kanade_ipc::windows::Refusal;
                const ATTEMPTS: u32 = 10;
                let mut failures = 0;
                loop {
                    match listener.accept() {
                        Ok(stream) => {
                            failures = 0;
                            admit(stream, &active, &tx, &administration, &connections);
                        }
                        Err(Refusal::Peer(_)) => {
                            failures = 0;
                            record(Event::ConnectionRejected);
                        }
                        Err(Refusal::Listener(_)) => {
                            record(Event::ListenerFailed);
                            failures += 1;
                            if failures == ATTEMPTS {
                                let _ = tx.send(Work::ListenerLost);
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(100) * failures);
                        }
                    }
                }
            }
        })
        .inspect_err(|_| record(Event::FatalThread))?;
    record(Event::EngineStarted);
    let mut last_sync = Instant::now();
    let mut storm = Storm::default();
    loop {
        let work = rx.recv_timeout(Duration::from_secs(5));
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
    engine: &mut Engine<Mozc>,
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
        Ok(Work::Dictionary(command)) => {
            if engine.with_worker_deadline(until, |engine| command.execute(engine)) {
                recover(engine, connections, last_sync)?;
            }
        }
        Ok(Work::ClearMozcLearning(kind, deadline, reply)) => {
            if Instant::now() > deadline {
                let _ = reply.send(Err(failure::Code::Unavailable));
                return Ok(Flow::Continue);
            }
            let result = engine.clear_mozc_learning(kind);
            if result.is_ok() {
                *last_sync = Instant::now();
            }
            let failed = result == Err(failure::Code::Unavailable) && !engine.worker_healthy();
            let _ = reply.send(result);
            if failed {
                recover(engine, connections, last_sync)?;
            }
        }
        Ok(Work::Projects(projects, ack)) => {
            engine.set_projects(projects);
            let _ = ack.send(());
        }
        Ok(Work::Configure(settings, ack)) => {
            let change = engine.configure(settings);
            let _ = ack.send(change);
            if change == InputChange::Failed {
                recover(engine, connections, last_sync)?;
            }
        }
        Ok(Work::WorkerRunning(reply)) => {
            let running = engine.backend.running().ok();
            let _ = reply.send(running);
            if running == Some(false) {
                recover(engine, connections, last_sync)?;
            }
        }
        Ok(Work::Open(hello, deadline, reply)) => {
            if Instant::now() > deadline {
                // The connection has given up or is about to: while a worker
                // is replaced this thread serves nobody. A session opened now
                // would cost worker calls and be closed again unused.
                record(Event::RequestExpiredInQueue);
                let _ = reply.send(Err(failure::Code::Unavailable));
                return Ok(Flow::Continue);
            }
            let result = engine.open(&hello);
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
            if Instant::now() > deadline {
                // Refused before any of it ran; the session is unchanged.
                record(Event::RequestExpiredInQueue);
                let _ = reply.send(Err(failure::Code::Unavailable));
                return Ok(Flow::Continue);
            }
            #[cfg(feature = "fault-injection")]
            fault::check(&request);
            let result = engine.handle(id, request);
            // Only a worker that stopped answering is replaced. Replacing
            // it ends every composition, so a failure confined to one
            // session must not do that to the others.
            let _ = reply.send(result);
            // The request may have ended the last composition or
            // acknowledged the last edit that saved settings waited for.
            settle(engine, connections, until, last_sync)?;
        }
        Ok(Work::Close(id)) => {
            engine.close_by(id, until);
            settle(engine, connections, until, last_sync)?;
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
            if matches!(engine.backend.running(), Ok(false)) {
                recover(engine, connections, last_sync)?;
            } else if sync_due(
                last_sync,
                engine.last_activity,
                engine.composing(),
                Instant::now(),
            ) {
                if engine.sync().is_err() {
                    record(Event::SyncFailed);
                    recover(engine, connections, last_sync)?;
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
    // Applying input settings, immediately or after a composition, syncs
    // the worker. A settings edit that leaves the input unchanged does not.
    if engine.input != input {
        *last_sync = Instant::now();
    }
    Ok(Flow::Continue)
}
fn serve_connection(
    mut stream: NativeStream,
    tx: &SyncSender<Work>,
    admin: &Arc<admin::Administration>,
    connections: &Mutex<Connections>,
) -> io::Result<()> {
    #[cfg(unix)]
    verify_peer(&stream)?;
    #[cfg(unix)]
    stream.set_read_timeout(Some(ipc::FRAME_TIMEOUT))?;
    #[cfg(unix)]
    stream.set_write_timeout(Some(ipc::KEY_TIMEOUT))?;
    #[cfg(windows)]
    stream.begin(ipc::FRAME_TIMEOUT);
    let first: Request = ipc::receive(&mut stream)?;
    let hello = match first.body {
        Some(request::Body::RuntimeStatus(_)) => {
            return ipc::send(
                &mut stream,
                &Response {
                    body: Some(response::Body::RuntimeStatus(admin.runtime_status(tx))),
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
    // Transfer ownership directly to the waiting connection. A buffered
    // welcome could be dropped after recv_timeout without closing its session.
    let (reply, response) = mpsc::sync_channel(0);
    tx.try_send(Work::Open(
        hello,
        Instant::now() + ipc::QUEUE_TIMEOUT,
        reply,
    ))
    .map_err(|_| io::ErrorKind::WouldBlock)?;
    let welcome = response
        .recv_timeout(ipc::REQUEST_TIMEOUT)
        .map_err(|_| io::ErrorKind::TimedOut)?
        .map_err(|_| io::ErrorKind::InvalidData)?;
    let id = welcome.connection;
    let _leaving = Leaving(tx, id);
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
            let one_way = matches!(request.body, Some(request::Body::Ack(_)));
            let kind = request.diagnostic_kind();
            let (reply, response) = mpsc::sync_channel(1);
            tx.try_send(Work::Request(
                id,
                request,
                Instant::now() + ipc::QUEUE_TIMEOUT,
                reply,
            ))
            .map_err(|_| io::ErrorKind::WouldBlock)?;
            // Longer than the queue limit plus the request's worker budget, so
            // an answer or a refusal normally arrives first. A reply that was
            // dropped unsent means the turn handling it was interrupted;
            // that is recorded where it happened, and the frontend learns of
            // it at once from its closed connection.
            let answer = response
                .recv_timeout(ipc::REQUEST_TIMEOUT)
                .map_err(|error| {
                    if error == mpsc::RecvTimeoutError::Timeout {
                        record(Event::RequestAbandonedByConnection);
                        io::ErrorKind::TimedOut
                    } else {
                        io::ErrorKind::ConnectionAborted
                    }
                })?;
            #[cfg(windows)]
            stream.begin(ipc::KEY_TIMEOUT);
            match answer {
                Ok(Some(reply)) => ipc::send(&mut stream, &reply)?,
                Ok(None) if one_way => {}
                Ok(None) => return Err(io::ErrorKind::InvalidData.into()),
                Err(code) => {
                    // The session ends even if the peer expects no reply or
                    // has already disconnected before the failure can be sent.
                    record_with(
                        Event::RequestRejected,
                        Detail::Rejected {
                            request: kind,
                            code,
                        },
                    );
                    if !one_way {
                        ipc::send(
                            &mut stream,
                            &Response {
                                body: Some(response::Body::Failure(Failure { code: code as i32 })),
                            },
                        )?;
                    }
                    return Err(io::ErrorKind::InvalidData.into());
                }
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
    stream.verify_management_peer(&std::env::current_exe()?.with_file_name("kanade-ui.exe"))?;
    let body = admin.response(manage, tx)?;
    #[cfg(windows)]
    stream.begin(Duration::from_secs(5));
    ipc::send(stream, &Response { body: Some(body) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_ipc::diagnostics::{Outcome, Step};
    #[test]
    fn dictionary_loading_overlaps_worker_start_and_finishes_even_if_it_fails() {
        for outcome in [Ok(()), Err(Step::VerifyArtifact)] {
            let (loading, entered) = mpsc::channel();
            let (release, wait) = mpsc::channel();
            let (finished, completion) = mpsc::channel();
            let limit = Duration::from_secs(5);
            let result = start_with_preload(
                move || {
                    loading.send(()).unwrap();
                    wait.recv_timeout(limit).unwrap();
                    finished.send(()).unwrap();
                },
                || {
                    entered.recv_timeout(limit).unwrap();
                    release.send(()).unwrap();
                    outcome
                },
            );
            completion.try_recv().unwrap();
            assert_eq!(result, outcome);
        }
    }
    #[test]
    fn unreadable_settings_do_not_bypass_worker_verification() {
        let data = tempfile::tempdir().unwrap();
        let settings = settings_file(data.path());
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let broken = "learning = ";
        std::fs::write(&settings, broken).unwrap();
        let endpoint = data.path().join("run/engine.sock");
        let missing = data.path().join("missing-worker");
        let error = serve(&endpoint, &missing, data.path()).unwrap_err();
        let failure = error.downcast_ref::<StartError>().unwrap();
        assert_eq!(failure.stage, Step::VerifyArtifact);
        assert!(!endpoint.exists());
        assert_eq!(std::fs::read_to_string(settings).unwrap(), broken);
    }
    #[test]
    #[ignore = "requires the locked Mozc worker"]
    fn an_abandoned_handshake_releases_its_session() {
        let profile = tempfile::tempdir().unwrap();
        let worker = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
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
        let work = Work::Open(hello, admitted, tx);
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
    #[ignore = "requires the locked Mozc worker"]
    fn an_unsent_delete_releases_its_slot_on_the_next_open() {
        let profile = tempfile::tempdir().unwrap();
        let worker = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
        let mut engine = Engine::new(worker, None);
        let hello = Hello::for_input();
        let kept = engine.open(&hello).unwrap();
        let closed = engine.open(&hello).unwrap();
        let (tx, rx) = mpsc::channel();
        kanade_mozc::fault::on_reply(&mut engine.backend, move |step, _| tx.send(step).unwrap());
        // The turn ran out of time before the delete could be sent.
        engine.close_by(closed.connection, Instant::now());
        assert!(rx.try_recv().is_err());
        assert!(engine.worker_healthy());
        engine.open(&hello).unwrap();
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [Step::DeleteSession, Step::CreateSession]
        );
        assert!(engine.sessions.contains_key(&kept.connection));
    }
    #[test]
    #[ignore = "requires the locked Mozc worker"]
    fn a_handshake_that_waited_too_long_opens_no_session() {
        let profile = tempfile::tempdir().unwrap();
        let worker = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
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
        let work = Work::Open(hello, expired, tx);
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
        let work = Work::Open(hello, Instant::now() + ipc::QUEUE_TIMEOUT, tx);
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
    #[ignore = "requires the locked Mozc worker"]
    fn a_stopped_worker_recovers_before_the_next_input() {
        let profile = tempfile::tempdir().unwrap();
        let worker = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
        let mut engine = Engine::new(worker, None);
        let mut last_sync = Instant::now();
        for menu_open in [true, false] {
            engine.backend.terminate().unwrap();
            let (tx, rx) = mpsc::sync_channel(1);
            let work = if menu_open {
                Ok(Work::WorkerRunning(tx))
            } else {
                Err(mpsc::RecvTimeoutError::Timeout)
            };
            turn(&mut engine, work, &mut last_sync, &Mutex::default()).unwrap();
            if menu_open {
                assert_eq!(rx.recv().unwrap(), Some(false));
            }
            assert!(engine.backend.running().unwrap());
            let welcome = engine
                .open(&Hello {
                    min_version: CURRENT_VERSION,
                    max_version: CURRENT_VERSION,
                    ..Default::default()
                })
                .unwrap();
            engine.close(welcome.connection);
        }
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
    fn what_an_ended_engine_left_of_its_sentence_search_is_removed_at_the_next_start() {
        let data = tempfile::tempdir().unwrap();
        // The profile of an engine that was ended from outside.
        let left = data.path().join("mozc-search/.tmpAbCdEf");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join("segment.db"), [0; 64]).unwrap();
        // Something else in the data directory.
        std::fs::write(data.path().join("engine.lock"), "").unwrap();
        let directory = search_profiles(data.path());
        assert_eq!(directory, data.path().join("mozc-search"));
        assert!(!directory.exists());
        assert!(data.path().join("engine.lock").exists());
        // Nothing to remove is not an error.
        assert_eq!(search_profiles(data.path()), directory);
    }
    #[test]
    fn files_that_cannot_be_read_neither_stop_the_engine_nor_are_written() {
        let data = tempfile::tempdir().unwrap();
        let (settings, learning) = open_stores(data.path()).unwrap();
        assert!(settings.unwrap().learning, "a first start has the defaults");
        assert!(learning.is_some());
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
            let (settings, learning) = open_stores(data.path()).unwrap();
            assert!(settings.is_none());
            assert!(learning.is_none());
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
            let (settings, learning) = open_stores(data.path()).unwrap();
            assert!(settings.unwrap().learning);
            let unreadable = learning.is_none();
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
        let (_, learning) = open_stores(data.path()).unwrap();
        let learning = learning.unwrap();
        learning.flush().unwrap();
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
            Arc::default(),
            llm,
        ));
        // Applies configuration as the engine thread does.
        let (tx, rx) = mpsc::sync_channel::<Work>(4);
        let engine = std::thread::spawn(move || {
            let mut configured = vec![];
            while let Ok(work) = rx.recv() {
                if let Work::Configure(settings, ack) = work {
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
                Arc::default(),
                llm,
            );
            let admin = Arc::new(admin.with_patience(Duration::from_millis(100)));
            let (tx, rx) = mpsc::sync_channel::<Work>(4);
            let (published, projects) = mpsc::channel();
            let mut answers = VecDeque::from(answers.to_vec());
            let engine = std::thread::spawn(move || {
                let mut configured = vec![];
                let mut unanswered = vec![];
                while let Ok(work) = rx.recv() {
                    if let Work::Projects(catalog, ack) = work {
                        published.send(catalog).unwrap();
                        ack.send(()).unwrap();
                    } else if let Work::Configure(settings, ack) = work {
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
            drop(self.tx);
            self.engine.join().unwrap()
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
    fn project_reload_reports_when_the_engine_keeps_the_previous_generation() {
        use kanade_indexer::write_json;
        let managed = Managed::new(&[]);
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
    fn project_monitoring_edit_keeps_candidates_until_a_successful_reload() {
        use kanade_indexer::{Registry, directory_binding, write_json};
        use manage::Action::{EditProject, ReloadProjects};
        use serde_json::{Value, json};
        let managed = Managed::new(&[]);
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
        let managed = Managed::new(&[]);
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
        use InputChange::{Applied, Deferred, Failed};
        let managed = Managed::new(&[Applied, Deferred, Failed]);
        let mut spaces = vec![];
        for (space, reach) in [
            ("full_width", "applied"),
            ("input_mode", "deferred"),
            ("half_width", "failed"),
            // The engine does not answer within the wait.
            ("full_width", "unconfirmed"),
        ] {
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
        use kanade_mozc::PunctuationMethod::{CommaPeriod, ToutenKuten};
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
        engine: Engine<Mozc>,
        last_sync: Instant,
        connection: u64,
        revision: Revision,
        seq: u64,
        idle_space: bool,
    }
    impl Driven {
        fn start(engine: Engine<Mozc>) -> Self {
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
            self.turn(Work::Open(hello, Instant::now() + ipc::QUEUE_TIMEOUT, tx));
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
        /// Sends a key and returns its reply without acknowledging it.
        fn send(&mut self, key: Key) -> KeyReply {
            self.seq += 1;
            let reply = self.request(request::Body::Key(KeyRequest {
                revision: Some(self.revision),
                event_seq: self.seq,
                key: Some(key),
                context: Some(Context {
                    privacy: Privacy::Private as i32,
                    ..Default::default()
                }),
                passed_through: false,
            }));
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
            self.turn(Work::Configure(settings, tx));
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
    #[ignore = "requires the locked Mozc worker"]
    fn idle_history_sync_runs_once_after_input() {
        let profile = tempfile::tempdir().unwrap();
        let worker = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
        let mut driven = Driven::start(Engine::new(worker, None));
        let (tx, rx) = mpsc::channel();
        kanade_mozc::fault::on_reply(&mut driven.engine.backend, move |step, _| {
            if step == Step::Sync {
                tx.send(()).unwrap();
            }
        });
        let idle = |driven: &mut Driven, seconds| {
            // Age both timestamps, preserving the order of the input and sync.
            let interval = Duration::from_secs(seconds);
            driven.engine.last_activity -= interval;
            driven.last_sync -= interval;
            turn(
                &mut driven.engine,
                Err(mpsc::RecvTimeoutError::Timeout),
                &mut driven.last_sync,
                &Mutex::default(),
            )
            .unwrap();
        };
        idle(&mut driven, 30);
        assert_eq!(rx.try_iter().count(), 0);

        driven.typed("a");
        idle(&mut driven, 30);
        assert_eq!(rx.try_iter().count(), 0);
        driven.special(SpecialKey::Enter);
        idle(&mut driven, 5);
        assert_eq!(rx.try_iter().count(), 1);

        idle(&mut driven, 30);
        assert_eq!(rx.try_iter().count(), 0);
        driven.typed("b");
        driven.special(SpecialKey::Enter);
        // Saving unchanged settings did not sync this input.
        assert_eq!(
            driven.configure(config::Config::default()),
            InputChange::Applied
        );
        idle(&mut driven, 30);
        assert_eq!(rx.try_iter().count(), 1);

        // Applying deferred input settings already synchronized the history.
        driven.typed("a");
        let settings = config::Config {
            punctuation_method: kanade_mozc::PunctuationMethod::CommaPeriod,
            ..Default::default()
        };
        assert_eq!(driven.configure(settings), InputChange::Deferred);
        driven.special(SpecialKey::Enter);
        idle(&mut driven, 30);
        assert_eq!(rx.try_iter().count(), 0);

        // An explicit clear flushes immediately and needs no idle repeat.
        driven.typed("a");
        driven.special(SpecialKey::Enter);
        let (reply, cleared) = mpsc::sync_channel(1);
        driven.turn(Work::ClearMozcLearning(
            kanade_mozc::LearningKind::Conversion,
            Instant::now() + QUEUE_TIMEOUT,
            reply,
        ));
        assert_eq!(cleared.try_recv().unwrap(), Ok(()));
        assert_eq!(rx.try_iter().count(), 1);
        idle(&mut driven, 30);
        assert_eq!(rx.try_iter().count(), 0);

        turn(
            &mut driven.engine,
            Err(mpsc::RecvTimeoutError::Disconnected),
            &mut driven.last_sync,
            &Mutex::default(),
        )
        .unwrap();
        assert_eq!(rx.try_iter().count(), 1);
    }
    #[test]
    #[ignore = "requires the locked Mozc worker"]
    fn a_connection_queued_during_a_slow_close_gets_its_own_worker_budget() {
        use kanade_mozc::{ConversionEngine, LearningKind, PunctuationMethod};
        let profile = tempfile::tempdir().unwrap();
        let worker = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
        let mut driven = Driven::start(Engine::new(worker, None));
        driven.typed("a");
        let commit = driven.send(Key {
            special: SpecialKey::Enter as i32,
            ..Default::default()
        });
        assert!(commit.commit.is_some());
        let settings = config::Config {
            punctuation_method: PunctuationMethod::CommaPeriod,
            ..Default::default()
        };
        assert_eq!(driven.configure(settings), InputChange::Deferred);

        // Leave the worker in a mode the next open must change. While the
        // unacknowledged commit is being reverted, another peer queues.
        driven.engine.backend.set_privacy(Privacy::Normal).unwrap();
        let (queue, waiting) = mpsc::sync_channel(1);
        let (reply, welcome) = mpsc::sync_channel(1);
        let (calls, observed) = mpsc::channel();
        let delay = Duration::from_millis(200);
        kanade_mozc::fault::on_reply(&mut driven.engine.backend, move |step, limit| {
            calls.send((step, limit)).unwrap();
            if step == Step::Revert {
                queue
                    .try_send(Work::Open(
                        Hello::for_input(),
                        Instant::now() + QUEUE_TIMEOUT,
                        reply.clone(),
                    ))
                    .unwrap();
            }
            if matches!(step, Step::Revert | Step::SetRequest | Step::ClearHistory) {
                std::thread::sleep(delay);
            }
        });
        driven.turn(Work::Close(driven.connection));
        // Deleting the session and applying the deferred settings must
        // both charge the time the caller spent waiting for the revert.
        let check = |steps: &[Step]| {
            let calls = observed.try_iter().collect::<Vec<_>>();
            assert_eq!(calls.iter().map(|c| c.0).collect::<Vec<_>>(), steps);
            let first = calls[0].1;
            assert!(first > WORKER_TIMEOUT - delay && first <= WORKER_TIMEOUT);
            assert!(calls[1..].iter().all(|c| c.1 <= first - delay));
        };
        check(&[
            Step::Revert,
            Step::DeleteSession,
            Step::GetConfig,
            Step::SyncBeforeConfig,
            Step::SetConfig,
            Step::SyncAfterConfig,
        ]);
        driven.turn(waiting.try_recv().unwrap());
        let next = welcome.try_recv().unwrap().unwrap();
        assert_ne!(next.connection, driven.connection);
        check(&[Step::SetRequest, Step::CreateSession]);

        let (reply, cleared) = mpsc::sync_channel(1);
        driven.turn(Work::ClearMozcLearning(
            LearningKind::Conversion,
            Instant::now() + QUEUE_TIMEOUT,
            reply,
        ));
        assert_eq!(cleared.try_recv().unwrap(), Ok(()));
        check(&[Step::ClearHistory, Step::Sync]);
    }

    #[test]
    #[ignore = "requires the locked Mozc worker"]
    fn saved_input_settings_reach_the_worker_between_compositions_and_survive_its_replacement() {
        use kanade_mozc::{PunctuationMethod, SpaceCharacterForm, SymbolMethod};
        let profile = tempfile::tempdir().unwrap();
        let worker = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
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
        // Saved during a composition: nothing is typed differently until it
        // has ended and its last edit was acknowledged.
        assert_eq!(displayed(&driven.typed("a")), "あ");
        assert_eq!(driven.configure(chosen.clone()), InputChange::Deferred);
        assert_eq!(displayed(&driven.typed(",")), "あ、");
        assert_eq!(displayed(&driven.typed("[")), "あ、「");
        assert!(!driven.idle_space);
        let enter = driven.send(Key {
            special: SpecialKey::Enter as i32,
            ..Default::default()
        });
        assert_eq!(inserted(&enter), Some("あ、「"));
        assert_eq!(driven.engine.settle_input(), InputChange::Deferred);
        // The turn that takes the acknowledgement also hands the settings
        // over. The connection stays open and hears of them with its next
        // reply.
        driven.acknowledge(&enter);
        assert_eq!(driven.engine.input, chosen.input());
        assert_eq!(displayed(&driven.typed(",")), "，");
        assert!(driven.idle_space);
        assert_eq!(displayed(&driven.typed("[")), "，［");
        assert_eq!(displayed(&driven.typed("/")), "，［／");
        assert_eq!(inserted(&driven.special(SpecialKey::Enter)), Some("，［／"));
        let space = driven.special(SpecialKey::Space);
        assert!(space.consumed);
        assert_eq!(inserted(&space), Some("\u{3000}"));
        assert!(displayed(&space).is_empty());
        // With a reading the same key converts.
        driven.typed("a");
        let converted = driven.special(SpecialKey::Space);
        assert!(converted.consumed && converted.commit.is_none());
        assert!(converted.candidates.is_some());
        driven.special(SpecialKey::Enter);
        // Saved with nothing composed: in force at once.
        let japanese = config::Config {
            punctuation_method: PunctuationMethod::ToutenKuten,
            ..chosen.clone()
        };
        assert_eq!(driven.configure(japanese.clone()), InputChange::Applied);
        assert_eq!(driven.configure(japanese), InputChange::Applied);
        assert_eq!(displayed(&driven.typed(",")), "、");
        driven.special(SpecialKey::Enter);
        // A replacement of the worker starts with what is saved by then,
        // including a change that was still waiting.
        driven.typed("a");
        assert_eq!(driven.configure(chosen.clone()), InputChange::Deferred);
        driven.engine.backend.terminate().unwrap();
        turn(
            &mut driven.engine,
            Err(mpsc::RecvTimeoutError::Timeout),
            &mut driven.last_sync,
            &Mutex::default(),
        )
        .unwrap();
        assert!(driven.engine.backend.running().unwrap());
        assert_eq!(driven.engine.input, chosen.input());
        assert_eq!(driven.engine.settle_input(), InputChange::Applied);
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
    /// What the attempts in these tests took of the engine's own time.
    const OWN: OwnWork = OwnWork {
        verify: Duration::from_millis(37_347),
        spawn: Duration::from_millis(12),
    };
    /// A new worker that did not become ready, stopped at `stage`.
    fn stopped_at(stage: Step, outcome: Outcome) -> StartError {
        StartError {
            stage,
            outcome,
            error: kanade_mozc::Error::Timeout,
            own: OWN,
        }
    }
    #[test]
    fn one_failed_worker_replacement_does_not_end_the_engine() {
        let mut calls = 0;
        let mut reports = vec![];
        restart(
            || {
                calls += 1;
                match calls {
                    1 => Err(stopped_at(Step::SyncAfterConfig, Outcome::TimedOut)),
                    2 => Err(stopped_at(Step::Spawn, Outcome::Io)),
                    _ => Ok(OWN),
                }
            },
            Duration::ZERO,
            |event, detail| reports.push((event, detail)),
        )
        .unwrap();
        assert_eq!(calls, 3);
        // Each attempt is reported with its number, and a failed one with the
        // step at which the new worker stopped.
        let [(first, slow), (second, unstartable), (third, replaced)] = reports[..] else {
            panic!("{reports:?}");
        };
        assert_eq!(
            [first, second, third],
            [
                Event::WorkerRestartFailed,
                Event::WorkerRestartFailed,
                Event::WorkerRestarted
            ]
        );
        let sync = Some((Step::SyncAfterConfig, Outcome::TimedOut));
        assert!(matches!(slow, Detail::Start { failure, attempt: Some(1), .. } if failure == sync));
        let spawn = Some((Step::Spawn, Outcome::Io));
        assert!(
            matches!(unstartable, Detail::Start { failure, attempt: Some(2), .. } if failure == spawn)
        );
        assert!(matches!(
            replaced,
            Detail::Start {
                failure: None,
                attempt: Some(3),
                ..
            }
        ));
        // Every one of them says what the engine itself took of the time.
        for detail in [slow, unstartable, replaced] {
            assert!(
                matches!(detail, Detail::Start { own_ms, .. } if own_ms == Some((37_347, 12))),
                "{detail:?}"
            );
        }
    }
    #[test]
    fn a_worker_that_never_returns_still_ends_the_engine() {
        let mut calls = 0;
        let mut reports = vec![];
        let result = restart(
            || {
                calls += 1;
                Err(stopped_at(Step::Version, Outcome::TimedOut))
            },
            Duration::ZERO,
            |event, detail| reports.push((event, detail)),
        );
        // The engine exits with the failure of the last attempt, and the
        // record of its exit says where that attempt stopped.
        let failure = result.unwrap_err();
        assert_eq!(
            (failure.stage, failure.outcome),
            (Step::Version, Outcome::TimedOut)
        );
        assert_eq!(calls, 3);
        let version = Some((Step::Version, Outcome::TimedOut));
        for (round, (event, detail)) in (1..).zip(&reports) {
            let expected = if round == 3 {
                Event::FatalWorkerRestart
            } else {
                Event::WorkerRestartFailed
            };
            assert_eq!(*event, expected);
            assert!(
                matches!(detail, Detail::Start { failure, attempt: Some(attempt), .. }
                    if *failure == version && *attempt == round),
                "{detail:?}"
            );
        }
        assert_eq!(reports.len(), 3);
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
}
