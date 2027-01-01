// SPDX-License-Identifier: MIT
//! Bounded background service between the engine's key loop and the worker.
//!
//! The key loop only copies a small job into a short queue and later looks a
//! result up. Every wait, spawn, timeout and restart happens on this thread.
use crate::{
    Job, Lattice, Path as Found,
    frame::Fault,
    limits,
    process::{Failure, Worker},
    profile::Model,
    store::{self, Reason, Store},
};
use kanade_ipc::diagnostics::{self, Detail, Event};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, mpsc::Receiver},
    time::{Duration, Instant},
};

/// What the key loop sees when it asks for a job's result.
#[derive(Clone, Debug, PartialEq)]
pub enum Poll {
    Pending,
    /// One score per submitted candidate; `None` means "leave it where it is".
    Ready(Vec<Option<f32>>),
    /// The texts of a search, the displayed one first.
    Found(Vec<Found>),
    /// Dropped, cancelled, failed or expired. It will never arrive.
    Gone,
}

/// Only the background search may wait for scores. The input thread only
/// takes a lock held for a few memory operations.
pub trait Rerank: Send {
    /// A normal input context is active. No text, ticket or scoring deadline.
    /// Return true only when a qualified service also permits preparing the probe.
    fn note_input(&self) -> bool {
        false
    }
    /// Queues a job. `None` when the service is inactive or the job is refused.
    fn submit(&self, job: Job) -> Option<u64>;
    /// A segment order used only if the frontend asks for the list.
    /// A service may defer the work until start_reserved or the first take.
    fn reserve(&self, job: Job) -> Option<u64> {
        self.submit(job)
    }
    /// Start a fallback if there is space. Never consume a completed answer.
    fn start_reserved(&self, _id: u64) {}
    fn submit_sentence(&self, job: Job) -> Option<u64> {
        self.submit(job)
    }
    /// Queues a search over the spellings of a window. `None` also when the
    /// served weights are registered without one; the caller then lists the
    /// texts to score itself.
    fn submit_search(&self, _lattice: Lattice) -> Option<u64> {
        None
    }
    fn take(&self, id: u64) -> Poll;
    /// Called only after take returned Pending. Implementations without
    /// completion signals retry after a short, cancellable pause.
    fn wait_for_score(&self, _id: u64, deadline: Instant, cancelled: &Receiver<()>) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let _ = cancelled.recv_timeout(remaining.min(Duration::from_millis(2)));
    }
    /// The ticket was dropped. Wake a service waiting on its own condition
    /// variable so it can observe the disconnected cancellation channel.
    fn wake_waiters(&self) {}
    /// Drops a queued job or discards the result of a running one.
    fn cancel(&self, id: u64);
    /// The model the settings switched on is not served until the user acts
    /// in the settings: imports it again, accepts its terms, measures it or
    /// starts a service that has stopped. While the engine can still bring
    /// the model into service by itself, nothing is asked of the user.
    fn setup_required(&self) -> bool {
        false
    }
    /// No job is accepted for now, and nothing the user does changes that:
    /// the worker failed and the service waits before it starts another, or
    /// no worker can run on this machine. A caller spares itself the work of
    /// preparing a job.
    fn paused(&self) -> bool {
        false
    }
    /// No worker can run on this machine, although the settings switched the
    /// model on. Conversions are shown as with the model off: a word about
    /// the model in each of them would never be of use.
    fn unsupported(&self) -> bool {
        false
    }
}

pub trait Backend: Send {
    fn score(&mut self, job: &Job, sentence: bool) -> Result<Vec<Option<f32>>, Failure>;
    /// The texts of a search, the displayed one first.
    fn search(&mut self, _lattice: &Lattice) -> Result<Vec<Found>, Failure> {
        Err(Failure::Refused(Fault::Decode))
    }
}
pub enum StartError {
    /// The process could not be started or loaded; worth another attempt.
    Failed,
    /// The model or runtime is not the qualified one. Never retried.
    Rejected(Reason),
}
pub trait Spawner: Send + 'static {
    /// Only the qualified worker may serve the registered model and profile.
    fn start(
        &self,
        path: &Path,
        model: &'static Model,
        worker_sha256: &str,
    ) -> Result<Box<dyn Backend>, StartError>;

    /// Can an answer from the last successful start still be used after
    /// releasing the backend? By default only a new start can verify that.
    fn validate_idle(
        &self,
        _path: &Path,
        _model: &'static Model,
        _worker_sha256: &str,
    ) -> Result<bool, Reason> {
        Ok(false)
    }
}

impl Backend for Worker {
    fn score(&mut self, job: &Job, sentence: bool) -> Result<Vec<Option<f32>>, Failure> {
        Worker::score_conversion(
            self,
            job,
            limits::BUDGET_MS,
            Duration::from_millis(limits::HARD_TIMEOUT_MS),
            sentence,
        )
    }
    fn search(&mut self, lattice: &Lattice) -> Result<Vec<Found>, Failure> {
        Worker::search(
            self,
            lattice,
            limits::BUDGET_MS,
            Duration::from_millis(limits::HARD_TIMEOUT_MS),
        )
    }
}
/// Starts the real worker and refuses it unless it loaded the selected model
/// with that model's profile.
pub struct ProcessSpawner {
    pub worker: PathBuf,
}
fn check_worker(worker: &Path, qualified: &str) -> Result<(), StartError> {
    // A transient read failure, like a failed spawn, can be retried.
    let current = store::sha256_file(worker).map_err(|_| StartError::Failed)?;
    if current != qualified {
        return Err(StartError::Rejected(Reason::RuntimeChanged));
    }
    Ok(())
}
fn load_error(path: &Path, failure: Failure) -> StartError {
    match failure {
        // The worker also reports a sharing violation as unreadable. Only
        // confirmed absence needs the user's intervention.
        Failure::Refused(Fault::ModelUnreadable) if matches!(path.try_exists(), Ok(false)) => {
            StartError::Rejected(Reason::ModelMissing)
        }
        // Another file, vocabulary or profile than the registered one.
        Failure::Identity
        | Failure::Refused(Fault::ProfileMismatch | Fault::UnknownModel | Fault::ModelChanged) => {
            StartError::Rejected(Reason::ModelChanged)
        }
        _ => StartError::Failed,
    }
}
impl Spawner for ProcessSpawner {
    fn start(
        &self,
        path: &Path,
        model: &'static Model,
        worker_sha256: &str,
    ) -> Result<Box<dyn Backend>, StartError> {
        check_worker(&self.worker, worker_sha256)?;
        let mut worker = Worker::spawn(&self.worker).map_err(|failure| match failure {
            Failure::Runtime => StartError::Rejected(Reason::RuntimeChanged),
            _ => StartError::Failed,
        })?;
        worker
            .load(path, model, limits::THREADS)
            .map_err(|failure| load_error(path, failure))?;
        Ok(Box::new(worker))
    }

    fn validate_idle(
        &self,
        path: &Path,
        model: &'static Model,
        worker_sha256: &str,
    ) -> Result<bool, Reason> {
        // The manager withdraws an activation when its verdict changes. The
        // files can also change while the worker is gone, before a refresh.
        let store = Store::new(path.parent().ok_or(Reason::ModelMissing)?.to_owned());
        let install = store.install().ok_or(Reason::ReportMissing)?;
        if path != store.model_path() || !install.names(model) {
            return Err(Reason::ModelChanged);
        }
        if !install.consents(model) {
            return Err(Reason::ConsentChanged);
        }
        match store.model_reason(&install) {
            Reason::None => {}
            // An uncertain read disables the cache. A fresh load can
            // still succeed or retry after a transient error.
            Reason::ModelMissing if !matches!(path.try_exists(), Ok(false)) => return Ok(false),
            reason => return Err(reason),
        }
        let report = match store.qualification() {
            store::Recorded::Bound(report) => report,
            store::Recorded::Unbound => return Err(Reason::ProfileChanged),
            store::Recorded::Missing => return Err(Reason::ReportMissing),
        };
        let worker = store::sha256_file(&self.worker).map_err(|_| Reason::WorkerMissing)?;
        // A new report and binary together cannot qualify the old scores.
        if worker != worker_sha256 {
            return Err(Reason::RuntimeChanged);
        }
        let reason = report.verdict(&install, &worker);
        if reason != Reason::None {
            return Err(reason);
        }
        // As on a worker load, size and modification time alone are not
        // proof that the file still holds the registered weights.
        match store::sha256_file(path) {
            Ok(hash) if hash == model.sha256 => Ok(true),
            Ok(_) => Err(Reason::ModelChanged),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Reason::ModelMissing),
            Err(_) => Ok(false),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    Inactive,
    Starting,
    Running,
    /// The idle worker was released and can restart on demand.
    Idle,
    /// The worker failed. No other is started before a wait is over, and
    /// then only for a job.
    Backoff,
    /// Stopped because the worker is not the registered runtime or did not
    /// load the registered model, or because the thread that would start
    /// one could not be created. A fresh activation is required.
    Faulted(Reason),
}

#[derive(Clone, Copy)]
pub struct Tuning {
    /// How long no worker is started after the first, second, third and
    /// every further failure in a row. A row ends with a request that a
    /// worker answered.
    pub backoff: [Duration; 4],
    /// An unused worker is stopped after this long.
    pub idle: Duration,
    pub result_ttl: Duration,
}
impl Default for Tuning {
    fn default() -> Self {
        Self {
            backoff: [1, 10, 60, 600].map(Duration::from_secs),
            idle: Duration::from_secs(600),
            result_ttl: Duration::from_millis(limits::RESULT_TTL_MS),
        }
    }
}
impl Tuning {
    /// The wait after `failures` failures in a row.
    fn wait(&self, failures: u32) -> Duration {
        let last = self.backoff.len() - 1;
        self.backoff[(failures.saturating_sub(1) as usize).min(last)]
    }
}
const MAX_RESULTS: usize = 8;

/// What the worker is asked for.
enum Work {
    Score { job: Job, sentence: bool },
    Search(Lattice),
}
enum Outcome {
    Scores(Vec<Option<f32>>),
    Paths(Vec<Found>),
}
/// Reusable entries hold only numbers. Each hit uses the current request's text.
enum Cached {
    Scores(Vec<Option<f32>>),
    Paths(Vec<CachedPath>),
}
struct CachedPath {
    score: f32,
    steps: Vec<u16>,
    /// Byte positions in the final text, including dots in the spellings.
    dots: Vec<usize>,
}
impl From<&Outcome> for Cached {
    fn from(answer: &Outcome) -> Self {
        match answer {
            Outcome::Scores(scores) => Self::Scores(scores.clone()),
            Outcome::Paths(paths) => Self::Paths(
                paths
                    .iter()
                    .map(|path| CachedPath {
                        score: path.score,
                        steps: path.steps.clone(),
                        dots: path.text.match_indices('・').map(|(at, _)| at).collect(),
                    })
                    .collect(),
            ),
        }
    }
}
impl CachedPath {
    fn restore(&self, lattice: &Lattice) -> Option<Found> {
        let mut path = Found {
            score: self.score,
            steps: self.steps.clone(),
            text: String::new(),
        };
        path.text = lattice.spellings(&path)?.concat();
        // The worker may add a dot only before katakana. A dot already at
        // this position therefore belongs to the spelling itself.
        for &at in &self.dots {
            if !path.text.get(at..)?.starts_with('・') {
                path.text.insert(at, '・');
            }
        }
        Some(path)
    }
}
impl Cached {
    fn restore(&self, work: &Work) -> Option<Outcome> {
        match (self, work) {
            (Self::Scores(scores), Work::Score { .. }) => Some(Outcome::Scores(scores.clone())),
            (Self::Paths(paths), Work::Search(lattice)) => {
                let restored = paths
                    .iter()
                    .map(|path| path.restore(lattice))
                    .collect::<Option<Vec<_>>>()?;
                lattice
                    .answered_by(&restored)
                    .then_some(Outcome::Paths(restored))
            }
            _ => None,
        }
    }
}
struct Queued {
    id: u64,
    work: Work,
    submitted: Instant,
}
/// What is being served: a file and the registered model it was imported as.
#[derive(Clone)]
struct Target {
    path: PathBuf,
    model: &'static Model,
    worker_sha256: Arc<str>,
}
struct State {
    target: Option<Target>,
    runtime_changed: Option<Box<dyn FnOnce(u64) + Send>>,
    generation: u64,
    queue: VecDeque<Queued>,
    reserved: VecDeque<Queued>,
    active: Option<u64>,
    discard_active: bool,
    results: VecDeque<(u64, Outcome)>,
    next: u64,
    health: Health,
    last_use: Instant,
    spawner: Option<Box<dyn Spawner>>,
    running: bool,
    stop: bool,
    /// Scoring requests actually sent to a backend; for tests and status.
    scored: u64,
    /// The manager's part of `Rerank::setup_required`: nothing is served, and
    /// only the user can change that.
    setup_required: bool,
    /// The manager's word for `Rerank::unsupported`: nothing is served, and
    /// not even the user can change that.
    unsupported: bool,
    /// After a failure: until when no worker is started and no job is
    /// accepted. The first job after it starts a worker.
    retry_at: Option<Instant>,
}
impl State {
    fn pending(&self, id: u64) -> bool {
        self.queue.iter().any(|queued| queued.id == id)
            || (self.active == Some(id) && !self.discard_active)
    }

    fn publish(&mut self, id: u64, found: Outcome) {
        self.results.push_back((id, found));
        while self.results.len() > MAX_RESULTS {
            self.results.pop_front();
        }
    }
    /// A worker failed and the wait that follows is not over.
    fn waiting(&self) -> bool {
        self.retry_at.is_some_and(|at| Instant::now() < at)
    }
}
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    tuning: Tuning,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock leaves plain data; keep serving.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// Only clients own this handle. The scoring thread keeps Shared alive while
// it runs, but must never count as a client waiting for its own shutdown.
struct Clients {
    shared: Arc<Shared>,
}
impl Drop for Clients {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.wake.notify_all();
    }
}

#[derive(Clone)]
pub struct Service(Arc<Clients>);
impl Service {
    pub fn new(spawner: impl Spawner) -> Self {
        Self::with(spawner, Tuning::default())
    }
    pub fn with(spawner: impl Spawner, tuning: Tuning) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                target: None,
                runtime_changed: None,
                generation: 0,
                queue: VecDeque::new(),
                reserved: VecDeque::new(),
                active: None,
                discard_active: false,
                results: VecDeque::new(),
                next: 0,
                health: Health::Inactive,
                last_use: Instant::now(),
                spawner: Some(Box::new(spawner)),
                running: false,
                stop: false,
                scored: 0,
                setup_required: false,
                unsupported: false,
                retry_at: None,
            }),
            wake: Condvar::new(),
            tuning,
        });
        Self(Arc::new(Clients { shared }))
    }
    /// Binds every start to the worker that qualified this model. The
    /// callback identifies the activation that found a changed runtime.
    /// Jobs, results and cached answers of earlier activations are dropped.
    pub fn activate_qualified(
        &self,
        path: PathBuf,
        model: &'static Model,
        worker_sha256: &str,
        runtime_changed: impl FnOnce(u64) + Send + 'static,
    ) {
        let mut state = self.0.shared.lock();
        reset(&mut state);
        state.target = Some(Target {
            path,
            model,
            worker_sha256: worker_sha256.into(),
        });
        state.runtime_changed = Some(Box::new(runtime_changed));
        state.health = Health::Starting;
        // A model that is served does not wait for the user.
        state.setup_required = false;
        state.unsupported = false;
        if !state.running && state.spawner.is_some() {
            let shared = self.0.shared.clone();
            state.running = std::thread::Builder::new()
                .name("kanade-llm".into())
                .spawn(move || {
                    // Taken here and not before the thread exists: a thread
                    // that could not be created leaves the spawner where
                    // the next activation finds it.
                    let spawner = shared.lock().spawner.take();
                    if let Some(spawner) = spawner {
                        run(shared, spawner);
                    }
                })
                .is_ok();
            if !state.running {
                // Nothing serves, and nothing here can try again by itself.
                // Activating again does.
                state.health = Health::Faulted(Reason::WorkerFailed);
            }
        }
        drop(state);
        self.0.shared.wake.notify_all();
    }
    /// Stops the worker and forgets every job, result and cached answer.
    pub fn deactivate(&self) {
        let mut state = self.0.shared.lock();
        reset(&mut state);
        state.target = None;
        state.health = Health::Inactive;
        drop(state);
        self.0.shared.wake.notify_all();
    }
    pub fn health(&self) -> Health {
        self.0.shared.lock().health
    }
    pub fn active(&self) -> bool {
        self.0.shared.lock().target.is_some()
    }
    /// ID of the registered model being served, if any.
    pub fn serving(&self) -> Option<&'static str> {
        self.0
            .shared
            .lock()
            .target
            .as_ref()
            .map(|target| target.model.id)
    }
    /// Number of scoring requests that reached a backend.
    pub fn scored(&self) -> u64 {
        self.0.shared.lock().scored
    }
    /// Set by the manager, which knows why nothing is served. A service that
    /// stopped by itself needs no such word: see `Rerank::setup_required`.
    pub fn set_setup_required(&self, required: bool) {
        self.0.shared.lock().setup_required = required;
    }
    /// Set by the manager, which learns whether this machine can run the
    /// worker.
    pub fn set_unsupported(&self, unsupported: bool) {
        self.0.shared.lock().unsupported = unsupported;
    }
    /// Changes whenever serving starts or stops.
    pub(crate) fn generation(&self) -> u64 {
        self.0.shared.lock().generation
    }
}
fn reset(state: &mut State) {
    state.generation += 1;
    state.runtime_changed = None;
    state.queue.clear();
    state.reserved.clear();
    state.results.clear();
    state.discard_active = true;
    state.retry_at = None;
}
impl Service {
    fn queue_reserved(&self, state: &mut State, id: u64) -> Option<Poll> {
        let index = state.reserved.iter().position(|item| item.id == id)?;
        let item = state.reserved.remove(index)?;
        if item.submitted.elapsed() >= self.0.shared.tuning.result_ttl
            || state.queue.len() >= limits::QUEUE
        {
            return Some(Poll::Gone);
        }
        state.queue.push_back(item);
        self.0.shared.wake.notify_all();
        Some(Poll::Pending)
    }

    fn enqueue(&self, work: Work, reserve: bool) -> Option<u64> {
        let valid = match &work {
            Work::Score { job, sentence } => job.valid_for(*sentence),
            Work::Search(lattice) => lattice.valid(),
        };
        if !valid {
            return None;
        }
        // The profile check runs outside the lock; the generation tells
        // whether the model changed meanwhile.
        let (model, generation) = {
            let state = self.0.shared.lock();
            match (&state.target, state.health) {
                (Some(_), Health::Faulted(_)) | (None, _) => return None,
                // No job is kept for a worker that will not be started
                // within the time a result is of use.
                (Some(_), _) if state.waiting() => return None,
                (Some(target), _) => (target.model, state.generation),
            }
        };
        // Text with a marker of the active profile is never queued or scored.
        let admitted = match &work {
            Work::Score { job, .. } => model.profile.prompt.admits(job),
            // Weights registered without a beam are not searched.
            Work::Search(lattice) => {
                model.preview.beam > 0 && model.profile.prompt.admits_lattice(lattice)
            }
        };
        if !admitted {
            return None;
        }
        let mut state = self.0.shared.lock();
        if state.generation != generation
            || state.target.is_none()
            || matches!(state.health, Health::Faulted(_))
            || state.waiting()
        {
            return None;
        }
        state.next += 1;
        let id = state.next;
        // The newest request is the one still on screen; drop the oldest.
        let queue = if reserve {
            &mut state.reserved
        } else {
            &mut state.queue
        };
        if queue.len() >= limits::QUEUE {
            queue.pop_front();
        }
        queue.push_back(Queued {
            id,
            work,
            submitted: Instant::now(),
        });
        drop(state);
        self.0.shared.wake.notify_all();
        Some(id)
    }
}
impl Rerank for Service {
    fn note_input(&self) -> bool {
        // Preparation is optional. A busy service can pick up a later key or job.
        let Ok(mut state) = self.0.shared.state.try_lock() else {
            return false;
        };
        if state.target.is_none()
            || state.setup_required
            || state.waiting()
            || !matches!(
                state.health,
                Health::Idle | Health::Starting | Health::Running
            )
        {
            return false;
        }
        state.last_use = Instant::now();
        if state.health == Health::Idle {
            state.health = Health::Starting;
            drop(state);
            self.0.shared.wake.notify_one();
        }
        true
    }
    fn reserve(&self, job: Job) -> Option<u64> {
        self.enqueue(
            Work::Score {
                job,
                sentence: false,
            },
            true,
        )
    }
    fn submit(&self, job: Job) -> Option<u64> {
        self.enqueue(
            Work::Score {
                job,
                sentence: false,
            },
            false,
        )
    }
    fn submit_sentence(&self, job: Job) -> Option<u64> {
        self.enqueue(
            Work::Score {
                job,
                sentence: true,
            },
            false,
        )
    }
    fn submit_search(&self, lattice: Lattice) -> Option<u64> {
        self.enqueue(Work::Search(lattice), false)
    }
    fn start_reserved(&self, id: u64) {
        let mut state = self.0.shared.lock();
        // Leave a full queue and its reservation alone until the first poll.
        if state.queue.len() < limits::QUEUE {
            let _ = self.queue_reserved(&mut state, id);
        }
    }
    fn wait_for_score(&self, id: u64, deadline: Instant, cancelled: &Receiver<()>) {
        let shared = &self.0.shared;
        let state = shared.lock();
        let remaining = deadline.saturating_duration_since(Instant::now());
        // Check the predicate under the same lock used to publish, discard
        // and signal cancellation. An answer between take and wait is ready.
        drop(
            shared
                .wake
                .wait_timeout_while(state, remaining, |state| {
                    state.pending(id)
                        && matches!(
                            cancelled.try_recv(),
                            Err(std::sync::mpsc::TryRecvError::Empty)
                        )
                })
                .unwrap_or_else(|e| e.into_inner()),
        );
    }
    fn wake_waiters(&self) {
        // Disconnect happens outside the service. Synchronize with the
        // predicate above so a disconnect cannot fall between check and wait.
        let _state = self.0.shared.lock();
        self.0.shared.wake.notify_all();
    }
    fn take(&self, id: u64) -> Poll {
        let mut state = self.0.shared.lock();
        if let Some(status) = self.queue_reserved(&mut state, id) {
            return status;
        }
        if let Some(index) = state.results.iter().position(|(done, _)| *done == id) {
            return match state.results.remove(index) {
                Some((_, Outcome::Scores(scores))) => Poll::Ready(scores),
                Some((_, Outcome::Paths(paths))) => Poll::Found(paths),
                None => Poll::Gone,
            };
        }
        if state.pending(id) {
            Poll::Pending
        } else {
            Poll::Gone
        }
    }
    fn cancel(&self, id: u64) {
        let mut state = self.0.shared.lock();
        state.queue.retain(|queued| queued.id != id);
        state.reserved.retain(|queued| queued.id != id);
        state.results.retain(|(done, _)| *done != id);
        if state.active == Some(id) {
            state.discard_active = true;
        }
        drop(state);
        self.0.shared.wake.notify_all();
    }
    fn setup_required(&self) -> bool {
        let state = self.0.shared.lock();
        // A service that stopped because its worker is not the registered
        // one refuses every job and is not started again from here. One that
        // waits after a failure starts a worker by itself: nothing is asked
        // of the user for that.
        state.setup_required || matches!(state.health, Health::Faulted(_))
    }
    fn paused(&self) -> bool {
        let state = self.0.shared.lock();
        state.waiting() || state.unsupported
    }
    fn unsupported(&self) -> bool {
        self.0.shared.lock().unsupported
    }
}

enum Action {
    Reset,
    Start(Target, Option<Queued>),
    Score(Queued),
    Sleep,
    Stop,
}

fn run(shared: Arc<Shared>, spawner: Box<dyn Spawner>) {
    let tuning = shared.tuning;
    let mut backend: Option<Box<dyn Backend>> = None;
    let mut generation = 0;
    // Failures in a row, with no request between them that a worker answered.
    let mut failures = 0u32;
    let mut cache: VecDeque<([u8; 32], Cached)> = VecDeque::new();
    // Identity of the model and profile the running backend was started for.
    let mut identity = [0u8; 32];
    loop {
        let action = {
            let mut state = shared.lock();
            loop {
                if state.stop {
                    break Action::Stop;
                }
                if state.generation != generation {
                    generation = state.generation;
                    break Action::Reset;
                }
                let now = Instant::now();
                if let Some(item) = state.queue.front()
                    && now.saturating_duration_since(item.submitted) >= tuning.result_ttl
                {
                    state.queue.pop_front();
                    shared.wake.notify_all();
                    continue;
                }
                let target = state.target.clone();
                let wait = match (target, backend.is_some()) {
                    (None, _) => None,
                    (Some(_), false) if matches!(state.health, Health::Faulted(_)) => None,
                    // Only activation and input after idle can request a start
                    // without a job. Backoff always requires a fresh job.
                    (Some(_), false)
                        if state.health != Health::Starting && state.queue.is_empty() =>
                    {
                        None
                    }
                    (Some(target), false) => match state.retry_at {
                        Some(at) if now < at => Some(at - now),
                        _ => {
                            if state.health == Health::Idle
                                && !cache.is_empty()
                                && let Some(queued) = state.queue.pop_front()
                            {
                                state.active = Some(queued.id);
                                state.discard_active = false;
                                break Action::Start(target, Some(queued));
                            }
                            state.health = Health::Starting;
                            break Action::Start(target, None);
                        }
                    },
                    (Some(_), true) => {
                        if let Some(queued) = state.queue.pop_front() {
                            state.active = Some(queued.id);
                            state.discard_active = false;
                            break Action::Score(queued);
                        }
                        let idle = now.saturating_duration_since(state.last_use);
                        if idle >= tuning.idle {
                            state.health = Health::Idle;
                            break Action::Sleep;
                        }
                        Some(tuning.idle - idle)
                    }
                };
                // An unused fallback expires even if the worker stays idle.
                state.reserved.retain(|item| {
                    now.saturating_duration_since(item.submitted) < tuning.result_ttl
                });
                let wait = if let Some(item) = state.reserved.front() {
                    let until = tuning
                        .result_ttl
                        .saturating_sub(now.saturating_duration_since(item.submitted));
                    Some(wait.map_or(until, |other| other.min(until)))
                } else {
                    wait
                };
                state = match wait {
                    Some(wait) => {
                        shared
                            .wake
                            .wait_timeout(state, wait)
                            .unwrap_or_else(|e| e.into_inner())
                            .0
                    }
                    None => shared.wake.wait(state).unwrap_or_else(|e| e.into_inner()),
                };
            }
        };
        match action {
            Action::Stop => return,
            Action::Reset => {
                backend = None;
                cache.clear();
                failures = 0;
            }
            Action::Sleep => {
                backend = None;
            }
            Action::Start(target, probe) => {
                if let Some(queued) = probe {
                    // Only an orderly idle stop keeps a cache. Check it and
                    // the qualification outside the lock used by the key loop.
                    let key = digest(&identity, &queued.work);
                    let cached = cache.iter().find(|(cached, _)| *cached == key);
                    let checked = match cached {
                        Some((_, found)) => spawner
                            .validate_idle(&target.path, target.model, &target.worker_sha256)
                            .map(|valid| {
                                if valid {
                                    found.restore(&queued.work)
                                } else {
                                    None
                                }
                            }),
                        None => Ok(None),
                    };
                    let mut state = shared.lock();
                    state.active = None;
                    // A cache hit, expiry or rejection can finish this job.
                    // Waiters recheck the state once this lock is released.
                    shared.wake.notify_all();
                    if state.stop || state.generation != generation {
                        continue;
                    }
                    let found = match checked {
                        Ok(found) => found,
                        Err(reason) => {
                            cache.clear();
                            fault(state, reason);
                            continue;
                        }
                    };
                    if state.discard_active || queued.submitted.elapsed() >= tuning.result_ttl {
                        continue;
                    }
                    if let Some(found) = found {
                        state.publish(queued.id, found);
                        continue;
                    }
                    // Keep a miss cancellable during startup. Newer jobs
                    // may already have displaced it while we made its key.
                    if state.queue.len() >= limits::QUEUE {
                        continue;
                    }
                    state.queue.push_front(queued);
                    state.health = Health::Starting;
                }
                identity = served(target.model);
                let began = Instant::now();
                let started = spawner.start(&target.path, target.model, &target.worker_sha256);
                let took = began.elapsed();
                if started.is_err() {
                    cache.clear();
                }
                let mut state = shared.lock();
                let current = state.generation == generation;
                if current && started.is_err() {
                    // Both a rejected model and a failed start drop the queue.
                    shared.wake.notify_all();
                }
                let outdated = match started {
                    Ok(started) if current => {
                        // Which attempt in a row this was, after failures.
                        let attempt = (failures > 0).then_some(failures + 1);
                        let detail = Detail::start(None, took, attempt);
                        diagnostics::record_with(Event::InferenceWorkerStarted, detail);
                        // A worker that loaded the model has not shown that
                        // it scores. Only an answer ends a row of failures:
                        // one that loads and then fails its first request
                        // would otherwise be started again for every job.
                        state.last_use = Instant::now();
                        backend = Some(started);
                        state.health = Health::Running;
                        state.retry_at = None;
                        None
                    }
                    // Started for a model that is no longer the one to serve.
                    Ok(started) => Some(started),
                    Err(StartError::Rejected(reason)) => {
                        if current {
                            fault(state, reason);
                        }
                        continue;
                    }
                    Err(StartError::Failed) => {
                        failures += 1;
                        if current {
                            postpone(&mut state, tuning.wait(failures));
                        }
                        None
                    }
                };
                // Letting a worker go waits for its process to end. The key
                // loop takes this lock, so that is done once it is released.
                drop(state);
                drop(outdated);
            }
            Action::Score(queued) => {
                let mut outcome = None;
                // A request older than the display deadline is not worth scoring.
                let fresh = queued.submitted.elapsed() <= tuning.result_ttl;
                if fresh {
                    let key = digest(&identity, &queued.work);
                    if let Some((_, known)) = cache.iter().find(|(cached, _)| *cached == key)
                        && let Some(restored) = known.restore(&queued.work)
                    {
                        outcome = Some(restored);
                    } else if let Some(worker) = backend.as_mut() {
                        shared.lock().scored += 1;
                        let answer = match &queued.work {
                            Work::Score { job, sentence } => {
                                worker.score(job, *sentence).map(|scores| {
                                    (scores.len() == job.candidates.len())
                                        .then_some(Outcome::Scores(scores))
                                })
                            }
                            Work::Search(lattice) => worker.search(lattice).map(|paths| {
                                lattice.answered_by(&paths).then_some(Outcome::Paths(paths))
                            }),
                        };
                        match answer {
                            Ok(Some(found)) => {
                                failures = 0;
                                cache.push_back((key, Cached::from(&found)));
                                while cache.len() > limits::CACHE {
                                    cache.pop_front();
                                }
                                outcome = Some(found);
                            }
                            // The worker read the request and refused it: it
                            // is there and answers.
                            Err(failure) if failure.answered() => failures = 0,
                            // Refused here, before anything was written. The
                            // worker is as it was.
                            Err(failure) if failure.recoverable() => {}
                            _ => {
                                // Timeout, crash or malformed output: the
                                // process is already stopped.
                                backend = None;
                                cache.clear();
                                failures += 1;
                            }
                        }
                    }
                }
                let mut state = shared.lock();
                if state.generation == generation && fresh {
                    state.last_use = Instant::now();
                    if let Some(found) = outcome
                        && state.active == Some(queued.id)
                        && !state.discard_active
                    {
                        state.publish(queued.id, found);
                    }
                    if backend.is_none() {
                        postpone(&mut state, tuning.wait(failures));
                    }
                }
                state.active = None;
                drop(state);
                shared.wake.notify_all();
            }
        }
    }
}
/// After a failure: no worker is started and no job is accepted for `wait`.
/// The jobs that waited are dropped; none of them would be scored in time.
fn postpone(state: &mut State, wait: Duration) {
    state.health = Health::Backoff;
    state.retry_at = Some(Instant::now() + wait);
    state.queue.clear();
    state.reserved.clear();
}
fn fault(mut state: MutexGuard<'_, State>, reason: Reason) {
    diagnostics::record(Event::InferenceStopped);
    state.health = Health::Faulted(reason);
    state.queue.clear();
    state.reserved.clear();
    state.results.clear();
    // The manager takes its own lock before it calls the service. Never
    // notify it while holding the lock used by the key loop.
    if reason == Reason::RuntimeChanged
        && let Some(notify) = state.runtime_changed.take()
    {
        let generation = state.generation;
        drop(state);
        notify(generation);
    }
}
/// Identity of everything that determines a score besides the job: the file
/// and the whole profile.
fn served(model: &Model) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(model.id.as_bytes());
    digest.update([0]);
    digest.update(model.sha256.as_bytes());
    digest.update(model.profile.digest());
    digest.finalize().into()
}
/// The key binds a cached answer to the exact request, model and profile
/// without retaining the text of the request.
fn digest(identity: &[u8; 32], work: &Work) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(identity);
    let mut field = |text: &str| {
        digest.update((text.len() as u32).to_le_bytes());
        digest.update(text.as_bytes());
    };
    match work {
        Work::Score { job, sentence } => {
            field(if *sentence { "sentence" } else { "segment" });
            for text in [&job.context, &job.reading, &job.prefix, &job.suffix]
                .into_iter()
                .chain(&job.candidates)
            {
                field(text);
            }
        }
        Work::Search(lattice) => {
            field("search");
            field(&lattice.context);
            field(&lattice.reading);
            for choices in &lattice.segments {
                // The count keeps the spellings of two segments apart.
                field(&choices.len().to_string());
                for choice in choices {
                    field(choice);
                }
            }
            for span in &lattice.spans {
                field(&format!("{} {}", span.first, span.end));
                field(&span.text);
            }
        }
    }
    digest.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{CATALOG, fixture};
    use std::sync::atomic::{AtomicU32, Ordering};

    fn tsumugi() -> &'static Model {
        &CATALOG[0]
    }

    impl Service {
        fn activate(&self, path: PathBuf, model: &'static Model) {
            self.activate_qualified(path, model, "test-worker", |_| {});
        }
    }

    fn job(tag: &str) -> Job {
        Job {
            context: format!("文脈{tag}"),
            reading: "コウエン".into(),
            prefix: String::new(),
            suffix: String::new(),
            candidates: vec!["公園".into(), "講演".into()],
        }
    }
    #[derive(Default)]
    struct ScoreGate {
        // Number of calls entered, then permits available to finish them.
        state: Mutex<(usize, usize)>,
        changed: Condvar,
    }
    impl ScoreGate {
        fn enter(&self) -> Result<(), Failure> {
            let mut state = self.state.lock().unwrap();
            state.0 += 1;
            self.changed.notify_all();
            let (mut state, _) = self
                .changed
                .wait_timeout_while(state, Duration::from_secs(10), |state| state.1 == 0)
                .unwrap();
            if state.1 == 0 {
                return Err(Failure::Timeout);
            }
            state.1 -= 1;
            Ok(())
        }
        fn wait_entered(&self, count: usize) {
            let (state, _) = self
                .changed
                .wait_timeout_while(
                    self.state.lock().unwrap(),
                    Duration::from_secs(5),
                    |state| state.0 < count,
                )
                .unwrap();
            assert!(state.0 >= count, "backend did not enter scoring");
        }
        fn release(&self, count: usize) {
            self.state.lock().unwrap().1 += count;
            self.changed.notify_all();
        }
    }
    #[derive(Clone, Default)]
    struct Script {
        worker: Option<PathBuf>,
        starts: Arc<AtomicU32>,
        stops: Arc<AtomicU32>,
        /// Start attempts that fail before one succeeds.
        failing_starts: u32,
        start_gate: Option<Arc<ScoreGate>>,
        reject: bool,
        delay: Duration,
        gate: Option<Arc<ScoreGate>>,
        idle_gate: Option<Arc<ScoreGate>>,
        revoked: Arc<Mutex<Option<Reason>>>,
        /// Scoring calls answered with a fatal failure.
        crashes: Arc<AtomicU32>,
        /// Scoring calls that the worker refuses and survives, and with what.
        refusals: Arc<Mutex<Vec<Failure>>>,
        /// Model IDs the service asked a backend for, in order.
        models: Arc<Mutex<Vec<&'static str>>>,
        /// A search answers with a text that the lattice does not hold.
        foreign: bool,
    }
    fn lattice(tag: &str) -> Lattice {
        Lattice {
            context: format!("文脈{tag}"),
            reading: "コウエンニイク".into(),
            segments: vec![
                vec!["公園に".into(), "講演に".into()],
                vec!["行く".into(), "逝く".into()],
            ],
            spans: Vec::new(),
        }
    }
    struct Fake(Script, &'static Model);
    impl Drop for Fake {
        fn drop(&mut self) {
            self.0.stops.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl Backend for Fake {
        fn score(&mut self, job: &Job, _sentence: bool) -> Result<Vec<Option<f32>>, Failure> {
            if let Some(gate) = &self.0.gate {
                gate.enter()?;
            }
            std::thread::sleep(self.0.delay);
            if self
                .0
                .crashes
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(Failure::Timeout);
            }
            if let Some(refusal) = self.0.refusals.lock().unwrap().pop() {
                return Err(refusal);
            }
            // Scores depend on the profile, as real ones do.
            let base = self.1.profile.end as f32;
            Ok((0..job.candidates.len())
                .map(|i| Some(-(i as f32) - base + 2.0))
                .collect())
        }
        fn search(&mut self, lattice: &Lattice) -> Result<Vec<Found>, Failure> {
            let second = if self.0.foreign {
                "公演に行く".to_owned()
            } else {
                format!("{}{}", lattice.segments[0][1], lattice.segments[1][0])
            };
            Ok(vec![
                Found {
                    score: -3.0,
                    text: lattice.shown(),
                    steps: vec![0, 0],
                },
                Found {
                    score: -1.0,
                    text: second,
                    steps: vec![1, 0],
                },
            ])
        }
    }
    impl Spawner for Script {
        fn start(
            &self,
            _: &Path,
            model: &'static Model,
            worker_sha256: &str,
        ) -> Result<Box<dyn Backend>, StartError> {
            if let Some(worker) = &self.worker {
                check_worker(worker, worker_sha256)?;
            }
            if let Some(gate) = &self.start_gate {
                gate.enter().map_err(|_| StartError::Failed)?;
            }
            let attempt = self.starts.fetch_add(1, Ordering::SeqCst);
            self.models.lock().unwrap().push(model.id);
            if self.reject {
                return Err(StartError::Rejected(Reason::ModelChanged));
            }
            if attempt < self.failing_starts {
                return Err(StartError::Failed);
            }
            Ok(Box::new(Fake(self.clone(), model)))
        }
        fn validate_idle(&self, _: &Path, _: &'static Model, _: &str) -> Result<bool, Reason> {
            if let Some(gate) = &self.idle_gate {
                gate.enter().map_err(|_| Reason::WorkerFailed)?;
            }
            match *self.revoked.lock().unwrap() {
                Some(reason) => Err(reason),
                None => Ok(true),
            }
        }
    }
    fn tuning() -> Tuning {
        Tuning {
            // Longer than any test: a wait ends when a test says so, and a
            // job is not dropped as too old because a loaded machine was
            // slow to get to it.
            backoff: [600, 1200, 1800, 2400].map(Duration::from_secs),
            idle: Duration::from_secs(60),
            result_ttl: Duration::from_secs(30),
        }
    }
    /// Lets the wait after a failure be over, as if its time had passed.
    fn end_wait(service: &Service) {
        service.0.shared.lock().retry_at = Some(Instant::now());
        service.0.shared.wake.notify_all();
    }
    /// How long the service waits from now before it starts a worker again.
    fn waits(service: &Service) -> Duration {
        let at = service
            .0
            .shared
            .lock()
            .retry_at
            .expect("the service does not wait");
        at.saturating_duration_since(Instant::now())
    }
    /// Whether the wait in force is the one after `failures` in a row.
    fn waits_as_after(service: &Service, failures: u32) -> bool {
        let wait = tuning().wait(failures);
        let left = waits(service);
        left <= wait && left + Duration::from_secs(300) > wait
    }
    fn wait(service: &Service, id: u64) -> Poll {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match service.take(id) {
                Poll::Pending if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                other => return other,
            }
        }
    }
    fn until(service: &Service, health: impl Fn(Health) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !health(service.health()) {
            assert!(Instant::now() < deadline, "health {:?}", service.health());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn signal(service: &Service) {
        let until = Instant::now() + Duration::from_secs(5);
        while !service.note_input() {
            assert!(Instant::now() < until);
            std::thread::yield_now();
        }
    }

    fn idle_now(service: &Service) {
        service.0.shared.lock().last_use -= service.0.shared.tuning.idle;
        service.0.shared.wake.notify_one();
        until(service, |health| health == Health::Idle);
    }

    #[test]
    fn typing_wakes_an_idle_worker_without_submitting_a_job_or_starting_its_deadline() {
        let gate = Arc::new(ScoreGate::default());
        let script = Script {
            start_gate: Some(gate.clone()),
            ..Default::default()
        };
        let service = Service::with(
            script.clone(),
            Tuning {
                idle: Duration::from_secs(5),
                ..Tuning::default()
            },
        );
        gate.release(1);
        service.activate("model".into(), tsumugi());
        until(&service, |health| health == Health::Running);
        idle_now(&service);

        signal(&service);
        gate.wait_entered(2);
        // The restart outlasts an entire scoring budget, before the conversion.
        for _ in 0..9 {
            std::thread::sleep(Duration::from_millis(100));
            signal(&service);
        }
        assert_eq!(service.scored(), 0);
        assert_eq!(service.health(), Health::Starting);
        gate.release(1);
        let id = service.submit(job("a")).unwrap();
        assert!(matches!(wait(&service, id), Poll::Ready(_)));
        assert_eq!(script.starts.load(Ordering::SeqCst), 2);
        assert_eq!(service.scored(), 1);

        // Even typing without a conversion postpones the next idle stop.
        service.0.shared.lock().last_use -= Duration::from_secs(1);
        let before = Instant::now();
        signal(&service);
        assert!(service.0.shared.lock().last_use >= before);
        idle_now(&service);
        service.deactivate();
        assert!(!service.note_input());
    }

    #[test]
    fn input_alone_cannot_bypass_qualification_or_retry_a_failed_worker() {
        let script = Script {
            failing_starts: 1,
            ..Default::default()
        };
        let service = Service::with(script.clone(), tuning());
        assert!(!service.note_input());
        service.set_setup_required(true);
        assert!(!service.note_input());
        assert_eq!(script.starts.load(Ordering::SeqCst), 0);
        service.activate("model".into(), tsumugi());
        until(&service, |health| health == Health::Backoff);
        assert!(!service.note_input());
        end_wait(&service);
        assert!(!service.note_input());
        assert_eq!(script.starts.load(Ordering::SeqCst), 1);
        let id = service.submit(job("a")).unwrap();
        assert!(matches!(wait(&service, id), Poll::Ready(_)));
    }

    #[test]
    fn only_the_last_client_releases_the_scoring_thread() {
        for deactivate in [false, true] {
            let script = Script::default();
            let starts = Arc::downgrade(&script.starts);
            let service = Service::with(script, tuning());
            let client = service.clone();
            service.activate("model".into(), tsumugi());
            until(&service, |h| h == Health::Running);
            drop(service);
            let id = client.submit(job("a")).unwrap();
            assert!(matches!(wait(&client, id), Poll::Ready(_)));
            if deactivate {
                client.deactivate();
            }
            drop(client);
            let deadline = Instant::now() + Duration::from_secs(5);
            while starts.upgrade().is_some() {
                assert!(Instant::now() < deadline, "spawner was not released");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    #[test]
    fn inactive_service_accepts_nothing_and_starts_no_worker() {
        let script = Script::default();
        let service = Service::with(script.clone(), tuning());
        assert_eq!(service.submit(job("a")), None);
        assert_eq!(service.take(1), Poll::Gone);
        assert_eq!(script.starts.load(Ordering::SeqCst), 0);
        assert_eq!(service.health(), Health::Inactive);
    }
    #[test]
    fn scores_arrive_and_identical_requests_are_not_recomputed() {
        let script = Script::default();
        let service = Service::with(script.clone(), tuning());
        service.activate("model".into(), tsumugi());
        let first = service.submit(job("a")).unwrap();
        assert_eq!(
            wait(&service, first),
            Poll::Ready(vec![Some(-257.0), Some(-258.0)])
        );
        // Taken once; a second read cannot observe it again.
        assert_eq!(service.take(first), Poll::Gone);
        let again = service.submit(job("a")).unwrap();
        assert_eq!(
            wait(&service, again),
            Poll::Ready(vec![Some(-257.0), Some(-258.0)])
        );
        assert_eq!(service.scored(), 1);
        let other = service.submit(job("b")).unwrap();
        assert!(matches!(wait(&service, other), Poll::Ready(_)));
        assert_eq!(service.scored(), 2);
        assert_eq!(script.starts.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn sentence_search_runs_before_an_unrequested_segment() {
        let service = Service::with(Script::default(), tuning());
        service.activate("model".into(), tsumugi());
        let deferred = service.reserve(job("a")).unwrap();
        let search = service.submit_search(lattice("a")).unwrap();
        assert!(matches!(wait(&service, search), Poll::Found(_)));
        assert_eq!(service.scored(), 1);
        assert_eq!(service.take(deferred), Poll::Pending);
        assert!(matches!(wait(&service, deferred), Poll::Ready(_)));
        assert_eq!(service.take(deferred), Poll::Gone);
        assert_eq!(service.scored(), 2);
    }

    #[test]
    fn waiting_for_a_score_ends_on_completion_cancellation_or_loss_of_the_worker() {
        use std::sync::mpsc;
        for action in [
            "complete",
            "cancel",
            "disconnect",
            "switch",
            "disable",
            "crash",
            "failed start",
            "rejected start",
        ] {
            let gate = Arc::new(ScoreGate::default());
            let starting = matches!(action, "failed start" | "rejected start");
            let script = Script {
                start_gate: starting.then(|| gate.clone()),
                gate: (!starting).then(|| gate.clone()),
                failing_starts: u32::from(action == "failed start"),
                reject: action == "rejected start",
                crashes: Arc::new(AtomicU32::new(u32::from(action == "crash"))),
                ..Default::default()
            };
            let service = Service::with(script, tuning());
            service.activate("model".into(), tsumugi());
            let id = service.submit_sentence(job("waiting")).unwrap();
            gate.wait_entered(1);
            let (ticket, cancelled) = mpsc::sync_channel(0);
            let (entered, starting) = mpsc::sync_channel(0);
            let (done, finished) = mpsc::sync_channel(1);
            let waiter = service.clone();
            let thread = std::thread::spawn(move || {
                entered.send(()).unwrap();
                waiter.wait_for_score(id, Instant::now() + tuning().result_ttl, &cancelled);
                done.send(waiter.take(id)).unwrap();
            });
            let limit = Duration::from_secs(5);
            starting.recv_timeout(limit).unwrap();
            match action {
                "complete" | "crash" | "failed start" | "rejected start" => gate.release(1),
                "cancel" => service.cancel(id),
                "disconnect" => {
                    drop(ticket);
                    service.wake_waiters();
                }
                "switch" => service.activate("other".into(), tsumugi()),
                "disable" => service.deactivate(),
                _ => unreachable!(),
            }
            let result = finished.recv_timeout(limit).expect(action);
            match action {
                "complete" => assert!(matches!(result, Poll::Ready(_))),
                "disconnect" => assert_eq!(result, Poll::Pending),
                _ => assert_eq!(result, Poll::Gone),
            }
            gate.release(1);
            thread.join().unwrap();
        }
    }

    #[test]
    fn early_segment_scoring_never_displaces_jobs_or_consumes_a_result() {
        let gate = Arc::new(ScoreGate::default());
        let service = Service::with(
            Script {
                gate: Some(gate.clone()),
                ..Default::default()
            },
            tuning(),
        );
        service.activate("model".into(), tsumugi());
        let active = service.submit(job("active")).unwrap();
        gate.wait_entered(1);
        let reserved = service.reserve(job("reserved")).unwrap();
        let queued: Vec<_> = (0..limits::QUEUE)
            .map(|n| service.submit(job(&n.to_string())).unwrap())
            .collect();
        service.start_reserved(reserved);
        assert!(queued.iter().all(|&id| service.take(id) == Poll::Pending));
        assert_eq!(service.0.shared.lock().reserved[0].id, reserved);
        gate.release(1 + limits::QUEUE);
        assert!(matches!(wait(&service, active), Poll::Ready(_)));
        for id in queued {
            assert!(matches!(wait(&service, id), Poll::Ready(_)));
        }
        assert_eq!(service.take(reserved), Poll::Pending);
        gate.release(1);
        assert!(matches!(wait(&service, reserved), Poll::Ready(_)));

        let early = service.reserve(job("early")).unwrap();
        service.start_reserved(early);
        gate.wait_entered(3 + limits::QUEUE);
        gate.release(1);
        let (_ticket, cancelled) = std::sync::mpsc::sync_channel(0);
        service.wait_for_score(early, Instant::now() + Duration::from_secs(5), &cancelled);
        service.start_reserved(early);
        assert!(matches!(service.take(early), Poll::Ready(_)));
        assert_eq!(service.take(early), Poll::Gone);
    }

    #[test]
    fn cancelled_expired_and_superseded_reservations_do_no_work() {
        let service = Service::with(Script::default(), tuning());
        service.activate("model".into(), tsumugi());
        let cancelled = service.reserve(job("a")).unwrap();
        service.cancel(cancelled);
        assert_eq!(service.take(cancelled), Poll::Gone);

        let expired = service.reserve(job("b")).unwrap();
        service
            .0
            .shared
            .lock()
            .reserved
            .front_mut()
            .unwrap()
            .submitted -= tuning().result_ttl;
        assert_eq!(service.take(expired), Poll::Gone);

        let oldest = service.reserve(job("c")).unwrap();
        for _ in 0..limits::QUEUE {
            service.reserve(job("d")).unwrap();
        }
        assert_eq!(service.take(oldest), Poll::Gone);
        let last = service.reserve(job("e")).unwrap();
        service.deactivate();
        assert_eq!(service.take(last), Poll::Gone);
        assert_eq!(service.scored(), 0);
    }

    #[test]
    fn malformed_jobs_are_refused_before_queueing() {
        let service = Service::with(Script::default(), tuning());
        service.activate("model".into(), tsumugi());
        let mut bad = job("a");
        bad.candidates.truncate(1);
        assert_eq!(service.submit(bad), None);
        let mut bad = job("a");
        bad.context.clear();
        assert_eq!(service.submit(bad), None);
        assert_eq!(service.scored(), 0);
    }
    #[test]
    fn queue_overflow_drops_the_oldest_request() {
        let gate = Arc::new(ScoreGate::default());
        let script = Script {
            gate: Some(gate.clone()),
            ..Default::default()
        };
        let service = Service::with(
            script,
            Tuning {
                result_ttl: Duration::from_secs(30),
                ..tuning()
            },
        );
        service.activate("model".into(), tsumugi());
        until(&service, |h| h == Health::Running);
        let running = service.submit(job("0")).unwrap();
        gate.wait_entered(1);
        let ids: Vec<u64> = (1..=limits::QUEUE + 2)
            .map(|i| service.submit(job(&i.to_string())).unwrap())
            .collect();
        // Only the newest `QUEUE` requests are still waiting.
        let (dropped, kept) = ids.split_at(ids.len() - limits::QUEUE);
        assert!(dropped.iter().all(|id| service.take(*id) == Poll::Gone));
        assert!(kept.iter().all(|id| service.take(*id) == Poll::Pending));
        gate.release(1 + limits::QUEUE);
        assert!(matches!(wait(&service, running), Poll::Ready(_)));
        assert!(
            kept.iter()
                .all(|id| matches!(wait(&service, *id), Poll::Ready(_)))
        );
        assert_eq!(service.scored(), 1 + limits::QUEUE as u64);
    }
    #[test]
    fn cancelled_and_expired_requests_never_produce_a_result() {
        let gate = Arc::new(ScoreGate::default());
        let script = Script {
            gate: Some(gate.clone()),
            ..Default::default()
        };
        let service = Service::with(
            script,
            Tuning {
                result_ttl: Duration::from_secs(30),
                ..tuning()
            },
        );
        service.activate("model".into(), tsumugi());
        until(&service, |h| h == Health::Running);
        let running = service.submit(job("a")).unwrap();
        gate.wait_entered(1);
        // Keep the first score blocked while making the queued request stale.
        let expired = service.submit(job("b")).unwrap();
        service.0.shared.lock().queue.front_mut().unwrap().submitted =
            Instant::now() - Duration::from_secs(60);
        service.cancel(running);
        assert_eq!(service.take(running), Poll::Gone);
        gate.release(1);
        assert_eq!(wait(&service, expired), Poll::Gone);
        assert_eq!(service.take(running), Poll::Gone);
        assert_eq!(service.scored(), 1);
    }
    #[test]
    fn deactivation_and_model_change_drop_everything() {
        let gate = Arc::new(ScoreGate::default());
        let script = Script {
            gate: Some(gate.clone()),
            ..Default::default()
        };
        let service = Service::with(
            script.clone(),
            Tuning {
                result_ttl: Duration::from_secs(30),
                ..tuning()
            },
        );
        service.activate("model".into(), tsumugi());
        until(&service, |h| h == Health::Running);
        let running = service.submit(job("a")).unwrap();
        gate.wait_entered(1);
        let queued = service.submit(job("b")).unwrap();
        service.deactivate();
        assert_eq!(service.take(running), Poll::Gone);
        assert_eq!(service.take(queued), Poll::Gone);
        assert_eq!(service.submit(job("c")), None);
        gate.release(1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while script.stops.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "old backend was not stopped");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(service.take(running), Poll::Gone);
        // A new model starts a new worker and an empty cache.
        service.activate("other".into(), tsumugi());
        gate.release(1);
        let fresh = service.submit(job("a")).unwrap();
        assert!(matches!(wait(&service, fresh), Poll::Ready(_)));
        assert_eq!(script.starts.load(Ordering::SeqCst), 2);
        assert_eq!(service.scored(), 2);
    }
    #[test]
    fn a_failed_worker_is_started_again_by_a_job_once_a_wait_is_over() {
        let script = Script {
            crashes: Arc::new(AtomicU32::new(1)),
            ..Default::default()
        };
        let service = Service::with(script.clone(), tuning());
        service.activate("model".into(), tsumugi());
        let lost = service.submit(job("a")).unwrap();
        assert_eq!(wait(&service, lost), Poll::Gone);
        until(&service, |h| h == Health::Backoff);
        assert!(waits_as_after(&service, 1));
        // While the wait lasts no job is taken: none could be scored in
        // time, and none starts a worker.
        assert_eq!(service.submit(job("b")), None);
        assert_eq!(service.submit_search(lattice("b")), None);
        // The engine is told so, and nothing is asked of the user.
        assert!(service.paused());
        assert!(!service.setup_required());
        // The wait is over. That alone starts nothing.
        end_wait(&service);
        assert!(!service.paused());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(script.starts.load(Ordering::SeqCst), 1);
        assert_eq!(service.health(), Health::Backoff);
        // The next job starts a worker, once, and is scored by it.
        let next = service.submit(job("b")).unwrap();
        assert!(matches!(wait(&service, next), Poll::Ready(_)));
        assert_eq!(script.starts.load(Ordering::SeqCst), 2);
        assert_eq!(service.health(), Health::Running);
    }
    #[test]
    fn a_worker_that_loads_and_fails_its_first_request_is_started_ever_more_rarely() {
        // Every worker loads the model and fails the first job it is given,
        // as one does that gets the memory to load and none to score.
        let script = Script {
            crashes: Arc::new(AtomicU32::new(u32::MAX)),
            ..Default::default()
        };
        let service = Service::with(script.clone(), tuning());
        service.activate("model".into(), tsumugi());
        for failures in 1..=6 {
            let lost = service.submit(job(&failures.to_string())).unwrap();
            assert_eq!(wait(&service, lost), Poll::Gone);
            until(&service, |h| h == Health::Backoff);
            // A worker that started has not ended the row: the wait grows
            // with every failure, up to the longest.
            assert!(waits_as_after(&service, failures), "{failures}");
            assert_eq!(script.starts.load(Ordering::SeqCst), failures);
            // One job is one start at most, however many are offered.
            for _ in 0..8 {
                assert_eq!(service.submit(job("more")), None);
            }
            end_wait(&service);
        }
        assert_eq!(tuning().wait(4), tuning().wait(6));
        assert_eq!(service.scored(), 6);
    }
    #[test]
    fn an_answer_of_the_worker_ends_a_row_of_failures() {
        let script = Script {
            crashes: Arc::new(AtomicU32::new(1)),
            ..Default::default()
        };
        let service = Service::with(script.clone(), tuning());
        service.activate("model".into(), tsumugi());
        let fail = |tag: &str, failures: u32| {
            script.crashes.store(1, Ordering::SeqCst);
            let lost = service.submit(job(tag)).unwrap();
            assert_eq!(wait(&service, lost), Poll::Gone);
            until(&service, |h| h == Health::Backoff);
            assert!(waits_as_after(&service, failures), "{tag}");
            end_wait(&service);
        };
        fail("a", 1);
        // Scores end the row: the next failure is a first one again.
        let scored = service.submit(job("b")).unwrap();
        assert!(matches!(wait(&service, scored), Poll::Ready(_)));
        fail("c", 1);
        // So does a refusal of the worker: it read the request and replied.
        // Which refusal it was makes no difference.
        for (tag, next, fault) in [("d", "e", Fault::Deadline), ("f", "g", Fault::TooLong)] {
            let refusal = Failure::Refused(fault);
            script.refusals.lock().unwrap().push(refusal);
            let refused = service.submit(job(tag)).unwrap();
            assert_eq!(wait(&service, refused), Poll::Gone);
            assert_eq!(service.health(), Health::Running);
            fail(next, 1);
        }
        // A request that was refused before anything of it was sent shows
        // nothing about the worker, and the row goes on.
        let unsent = Failure::Unsent(Fault::TooLong);
        script.refusals.lock().unwrap().push(unsent);
        let refused = service.submit(job("h")).unwrap();
        assert_eq!(wait(&service, refused), Poll::Gone);
        assert_eq!(service.health(), Health::Running);
        fail("i", 2);
        // Neither does a worker that only started.
        fail("j", 3);
    }
    #[test]
    fn a_worker_that_cannot_start_is_tried_again_only_for_a_job() {
        let script = Script {
            failing_starts: 100,
            ..Default::default()
        };
        let service = Service::with(script.clone(), tuning());
        // Activating starts a worker without waiting for a job.
        service.activate("model".into(), tsumugi());
        until(&service, |h| h == Health::Backoff);
        assert_eq!(script.starts.load(Ordering::SeqCst), 1);
        for failures in 1..=5 {
            assert!(waits_as_after(&service, failures), "{failures}");
            assert_eq!(service.submit(job("a")), None);
            // Once the wait is over, nothing is started until a job comes.
            end_wait(&service);
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(script.starts.load(Ordering::SeqCst), failures);
            // The job that starts a worker which fails is dropped.
            let id = service.submit(job("a")).unwrap();
            assert_eq!(wait(&service, id), Poll::Gone);
            until(&service, |h| {
                h == Health::Backoff && script.starts.load(Ordering::SeqCst) == failures + 1
            });
        }
        // The service never stops for good and never asks for the settings:
        // the cause may be one that passes, such as memory.
        assert!(!service.setup_required());
        assert_eq!(service.scored(), 0);
        // Activating again starts at once, and the row begins anew.
        service.activate("model".into(), tsumugi());
        until(&service, |h| {
            h == Health::Backoff && script.starts.load(Ordering::SeqCst) == 7
        });
        assert!(waits_as_after(&service, 1));
    }
    #[test]
    fn an_unqualified_model_is_never_retried() {
        let script = Script {
            reject: true,
            ..Default::default()
        };
        let service = Service::with(script.clone(), tuning());
        service.activate("model".into(), tsumugi());
        until(&service, |h| h == Health::Faulted(Reason::ModelChanged));
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(script.starts.load(Ordering::SeqCst), 1);
        assert_eq!(service.submit(job("a")), None);
    }
    #[test]
    fn a_stopped_service_and_the_managers_word_ask_for_the_settings() {
        // A refused model stops the service, and only the user can change
        // that. The manager still believes the model is served.
        let refusing = Script {
            reject: true,
            ..Default::default()
        };
        let service = Service::with(refusing, tuning());
        assert!(!service.setup_required());
        service.activate("model".into(), tsumugi());
        until(&service, |h| h == Health::Faulted(Reason::ModelChanged));
        assert!(service.setup_required());
        // A wait before another attempt is not the user's to end, however
        // many attempts failed before it.
        let failing = Script {
            failing_starts: 100,
            ..Default::default()
        };
        let waiting = Service::with(failing.clone(), tuning());
        waiting.activate("model".into(), tsumugi());
        for starts in 1..=4 {
            until(&waiting, |h| {
                h == Health::Backoff && failing.starts.load(Ordering::SeqCst) == starts
            });
            assert!(!waiting.setup_required());
            end_wait(&waiting);
            assert!(!waiting.setup_required());
            let _ = waiting.submit(job("a"));
        }
        // Once it is switched off, the word is the manager's alone.
        service.deactivate();
        assert!(!service.setup_required());
        service.set_setup_required(true);
        assert!(service.setup_required());
        // A model that is served does not wait for the user.
        let serving = Service::with(Script::default(), tuning());
        serving.set_setup_required(true);
        assert!(serving.setup_required());
        serving.activate("model".into(), tsumugi());
        assert!(!serving.setup_required());
    }
    #[test]
    fn a_machine_that_cannot_run_the_worker_takes_no_job_and_asks_for_nothing() {
        let service = Service::with(Script::default(), tuning());
        assert!(!service.unsupported() && !service.paused());
        service.set_unsupported(true);
        assert!(service.unsupported() && service.paused());
        assert!(!service.setup_required() && !service.note_input());
        assert_eq!(service.submit(job("a")), None);
        // A model that is served shows that the word no longer holds.
        service.activate("model".into(), tsumugi());
        assert!(!service.unsupported() && !service.paused());
    }
    fn idle_with_cached_score(script: &Script) -> Service {
        let service = Service::with(
            script.clone(),
            Tuning {
                idle: Duration::from_millis(30),
                ..tuning()
            },
        );
        service.activate("model".into(), tsumugi());
        let first = service.submit(job("a")).unwrap();
        assert!(matches!(wait(&service, first), Poll::Ready(_)));
        // Elapsed time alone does not prove the service thread ran its idle
        // cleanup. Wait for the backend to be dropped before submitting work.
        let deadline = Instant::now() + Duration::from_secs(5);
        while script.stops.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "idle worker was not stopped");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(script.stops.load(Ordering::SeqCst), 1);
        assert_eq!(script.starts.load(Ordering::SeqCst), 1);
        assert_eq!(service.health(), Health::Idle);
        assert_eq!(service.scored(), 1);
        service
    }
    #[test]
    fn an_idle_worker_is_stopped_and_started_again_on_demand() {
        let script = Script::default();
        let service = idle_with_cached_score(&script);
        let again = service.submit(job("a")).unwrap();
        assert_eq!(
            wait(&service, again),
            Poll::Ready(vec![Some(-257.0), Some(-258.0)])
        );
        assert_eq!(service.take(again), Poll::Gone);
        assert_eq!(script.starts.load(Ordering::SeqCst), 1);
        assert_eq!(service.scored(), 1);
        assert_eq!(service.health(), Health::Idle);
        let second = service.submit(job("b")).unwrap();
        assert!(matches!(wait(&service, second), Poll::Ready(_)));
        assert_eq!(script.starts.load(Ordering::SeqCst), 2);
        assert_eq!(service.scored(), 2);
    }
    #[test]
    fn cancelled_and_expired_jobs_do_not_wake_an_idle_worker() {
        let gate = Arc::new(ScoreGate::default());
        let script = Script {
            idle_gate: Some(gate.clone()),
            ..Default::default()
        };
        let service = idle_with_cached_score(&script);
        // Hold a cache hit outside the state lock to control the queue.
        let checking = service.submit(job("a")).unwrap();
        gate.wait_entered(1);
        service.cancel(checking);
        let cancelled = service.submit(job("b")).unwrap();
        service.cancel(cancelled);
        let expired = service.submit(job("c")).unwrap();
        service.0.shared.lock().queue.front_mut().unwrap().submitted -= tuning().result_ttl;
        let last = service.submit(job("a")).unwrap();
        gate.release(2);
        assert!(matches!(wait(&service, last), Poll::Ready(_)));
        for id in [checking, cancelled, expired] {
            assert_eq!(service.take(id), Poll::Gone);
        }
        assert_eq!(script.starts.load(Ordering::SeqCst), 1);
        assert_eq!(service.scored(), 1);
        assert_eq!(service.health(), Health::Idle);
    }
    #[test]
    fn switching_off_during_an_idle_check_discards_the_previous_generation() {
        let gate = Arc::new(ScoreGate::default());
        let script = Script {
            idle_gate: Some(gate.clone()),
            ..Default::default()
        };
        let service = idle_with_cached_score(&script);
        let checking = service.submit(job("a")).unwrap();
        gate.wait_entered(1);
        service.deactivate();
        service.activate("model".into(), tsumugi());
        let fresh = service.submit(job("a")).unwrap();
        gate.release(1);
        assert!(matches!(wait(&service, fresh), Poll::Ready(_)));
        assert_eq!(service.take(checking), Poll::Gone);
        assert_eq!(script.starts.load(Ordering::SeqCst), 2);
        assert_eq!(service.scored(), 2);
    }
    #[test]
    fn an_idle_hit_requires_a_still_qualified_model_and_runtime() {
        for reason in [
            Reason::ReportMissing,
            Reason::ConsentChanged,
            Reason::ModelMissing,
            Reason::ModelChanged,
            Reason::RuntimeChanged,
            Reason::ProfileChanged,
        ] {
            let script = Script::default();
            let service = idle_with_cached_score(&script);
            *script.revoked.lock().unwrap() = Some(reason);
            let again = service.submit(job("a")).unwrap();
            assert_eq!(wait(&service, again), Poll::Gone);
            assert_eq!(service.health(), Health::Faulted(reason));
            assert!(service.setup_required());
            assert_eq!(service.submit(job("a")), None);
            assert_eq!(script.starts.load(Ordering::SeqCst), 1);
            assert_eq!(service.scored(), 1);
        }
    }
    #[test]
    fn restarting_with_an_unreadable_model_stops_only_if_it_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.gguf");
        let unreadable = Failure::Refused(Fault::ModelUnreadable);
        std::fs::write(&path, b"stand-in").unwrap();
        assert!(matches!(load_error(&path, unreadable), StartError::Failed));
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            load_error(&path, unreadable),
            StartError::Rejected(Reason::ModelMissing)
        ));
        assert!(matches!(
            load_error(&path, Failure::OutOfMemory),
            StartError::Failed
        ));
    }
    #[test]
    fn a_start_checks_the_worker_that_qualified_before_launching_it() {
        let dir = tempfile::tempdir().unwrap();
        let spawner = ProcessSpawner {
            worker: dir.path().join("worker"),
        };
        let path = dir.path().join("model.gguf");
        std::fs::write(&spawner.worker, b"worker-a").unwrap();
        let qualified = store::sha256_file(&spawner.worker).unwrap();
        let start = || spawner.start(&path, tsumugi(), &qualified);
        // The matching stand-in reaches spawn, where it fails as a program.
        assert!(matches!(start(), Err(StartError::Failed)));
        std::fs::write(&spawner.worker, b"worker-b").unwrap();
        assert!(matches!(
            start(),
            Err(StartError::Rejected(Reason::RuntimeChanged))
        ));
    }
    #[test]
    fn every_restart_uses_the_digest_of_the_activation() {
        for crash in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let worker = dir.path().join("worker");
            std::fs::write(&worker, b"worker-a").unwrap();
            let qualified = store::sha256_file(&worker).unwrap();
            let script = Script {
                worker: Some(worker.clone()),
                ..Default::default()
            };
            let mut limits = tuning();
            if !crash {
                limits.idle = Duration::from_millis(30);
            }
            let service = Service::with(script.clone(), limits);
            let (notify, changed) = std::sync::mpsc::sync_channel(1);
            service.activate_qualified("model".into(), tsumugi(), &qualified, move |generation| {
                notify.send(generation).unwrap();
            });
            let first = service.submit(job("first")).unwrap();
            assert!(matches!(wait(&service, first), Poll::Ready(_)));
            if crash {
                script.crashes.store(1, Ordering::SeqCst);
                let lost = service.submit(job("crash")).unwrap();
                assert_eq!(wait(&service, lost), Poll::Gone);
                until(&service, |h| h == Health::Backoff);
                end_wait(&service);
            } else {
                until(&service, |h| h == Health::Idle);
            }
            std::fs::write(&worker, b"worker-b").unwrap();
            let next = service.submit(job("next")).unwrap();
            assert_eq!(wait(&service, next), Poll::Gone);
            assert_eq!(
                changed.recv_timeout(Duration::from_secs(5)).unwrap(),
                service.generation()
            );
            assert_eq!(service.health(), Health::Faulted(Reason::RuntimeChanged));
            assert_eq!(script.starts.load(Ordering::SeqCst), 1);
            assert_eq!(service.scored(), if crash { 2 } else { 1 });
        }
    }
    #[test]
    fn an_idle_process_checks_the_records_and_both_files_before_reuse() {
        use crate::{qualify, store::tests::legacy_install};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_owned());
        let path = store.model_path();
        let model = tsumugi();
        let spawner = ProcessSpawner {
            worker: dir.path().join("worker"),
        };
        std::fs::write(&path, b"stand-in").unwrap();
        std::fs::write(&spawner.worker, b"worker").unwrap();
        let qualified = store::sha256_file(&spawner.worker).unwrap();
        let check = || spawner.validate_idle(&path, model, &qualified);
        let record = legacy_install(model, store::Stamp::of(&path).unwrap());
        std::fs::write(dir.path().join("install.json"), record).unwrap();
        assert_eq!(check(), Err(Reason::ReportMissing));

        let count = qualify::ranking_count(model.profile);
        let report = store::Evidence::new(
            model,
            qualified.clone(),
            qualify::Measurement {
                tokenizer_cases: qualify::parity_count(model.profile),
                tokenizer_mismatches: 0,
                ranking_cases: count,
                ranking_top1: count,
                ranking_unscored: 0,
                unstable: 0,
                bound_failures: 0,
                p50_ms: 20,
                p95_ms: 40,
                max_ms: 60,
            },
        );
        store.save_qualification(&report.seal()).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _handle = std::fs::File::options()
                .read(true)
                .share_mode(0)
                .open(&path)
                .unwrap();
            // Sharing violations prevent reuse but permit a fresh start.
            assert_eq!(check(), Ok(false));
        }
        // The recorded stamp matches the stand-in, but its digest does not.
        assert_eq!(check(), Err(Reason::ModelChanged));
        std::fs::write(&spawner.worker, b"new worker").unwrap();
        assert_eq!(check(), Err(Reason::RuntimeChanged));
        // Even if a new qualification already matches the new binary,
        // the scores retained by this activation belong to the old one.
        let mut renewed = store.qualification().bound().unwrap().evidence.clone();
        renewed.worker_sha256 = store::sha256_file(&spawner.worker).unwrap();
        store.save_qualification(&renewed.seal()).unwrap();
        assert_eq!(check(), Err(Reason::RuntimeChanged));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(check(), Err(Reason::ModelMissing));
        let mut install = store.install().unwrap();
        install.terms_sha256 = "0".repeat(64);
        store.save_install(&install).unwrap();
        assert_eq!(check(), Err(Reason::ConsentChanged));
    }
    #[test]
    fn recovering_from_a_crash_drops_even_previously_cached_scores() {
        let script = Script::default();
        let service = Service::with(script.clone(), tuning());
        service.activate("model".into(), tsumugi());
        let first = service.submit(job("a")).unwrap();
        assert!(matches!(wait(&service, first), Poll::Ready(_)));
        script.crashes.store(1, Ordering::SeqCst);
        let lost = service.submit(job("b")).unwrap();
        assert_eq!(wait(&service, lost), Poll::Gone);
        assert_eq!(service.health(), Health::Backoff);
        end_wait(&service);
        let again = service.submit(job("a")).unwrap();
        assert!(matches!(wait(&service, again), Poll::Ready(_)));
        assert_eq!(script.starts.load(Ordering::SeqCst), 2);
        assert_eq!(service.scored(), 3);
    }
    #[test]
    fn the_selected_model_reaches_the_backend_and_scores_are_not_shared() {
        let script = Script::default();
        let service = Service::with(script.clone(), tuning());
        assert_eq!(service.serving(), None);
        service.activate("model".into(), tsumugi());
        assert_eq!(service.serving(), Some(tsumugi().id));
        let first = service.submit(job("a")).unwrap();
        assert_eq!(
            wait(&service, first),
            Poll::Ready(vec![Some(-257.0), Some(-258.0)])
        );
        assert_eq!(service.scored(), 1);
        // The same file under another profile: the same job is scored again
        // by a new backend, with that profile's result.
        let alt = fixture::alt();
        service.activate("model".into(), alt);
        assert_eq!(service.serving(), Some(alt.id));
        let second = service.submit(job("a")).unwrap();
        assert_eq!(
            wait(&service, second),
            Poll::Ready(vec![Some(0.0), Some(-1.0)])
        );
        assert_eq!(service.scored(), 2);
        assert_eq!(*script.models.lock().unwrap(), [tsumugi().id, alt.id]);
        service.deactivate();
        assert_eq!(service.serving(), None);
        // Keys of one request differ between models and between profiles.
        let work = |sentence| Work::Score {
            job: job("a"),
            sentence,
        };
        let keys =
            [tsumugi(), alt, fixture::other()].map(|model| digest(&served(model), &work(false)));
        assert_ne!(
            digest(&served(tsumugi()), &work(false)),
            digest(&served(tsumugi()), &work(true))
        );
        assert!(keys[0] != keys[1] && keys[1] != keys[2] && keys[0] != keys[2]);
        // Moving a spelling to the next segment is another search.
        let mut moved = lattice("a");
        let spelling = moved.segments[0].pop().unwrap();
        moved.segments[1].insert(0, spelling);
        assert_ne!(
            digest(&served(tsumugi()), &Work::Search(lattice("a"))),
            digest(&served(tsumugi()), &Work::Search(moved))
        );
    }
    #[test]
    fn cached_paths_rebuild_spans_and_middle_dots_from_the_current_request() {
        use crate::{SPAN_STEP, Span};

        let mut request = Lattice {
            context: "トム".into(),
            reading: "ジョンスミスガヒャクニンデタ".into(),
            segments: vec![
                vec!["ジョンスミスが".into(), "ジョン・スミスが".into()],
                vec!["百".into()],
                vec!["人".into()],
                vec!["出た".into(), "でた".into()],
            ],
            spans: vec![Span {
                first: 1,
                end: 3,
                text: "100人".into(),
            }],
        };
        let paths = vec![
            Found {
                score: -5.0,
                text: request.shown(),
                steps: vec![0, 0, 0, 0],
            },
            Found {
                score: -1.25,
                text: "・ジョン・スミスが100人でた".into(),
                steps: vec![0, SPAN_STEP, 1],
            },
            Found {
                score: -2.5,
                text: "ジョン・スミスが百人出た".into(),
                steps: vec![1, 0, 0, 0],
            },
        ];
        assert!(request.valid() && request.answered_by(&paths));
        let cached = Cached::from(&Outcome::Paths(paths.clone()));
        // Account for every field retained after the answer is taken.
        let Cached::Paths(saved) = &cached else {
            panic!("no cached paths");
        };
        let CachedPath { score, steps, dots } = &saved[1];
        assert_eq!(*score, -1.25);
        assert_eq!(steps, &[0, SPAN_STEP, 1]);
        assert_eq!(dots, &[0, "・ジョン".len()]);
        let restore = |request| {
            let Outcome::Paths(restored) = cached.restore(&Work::Search(request)).unwrap() else {
                panic!("no paths");
            };
            restored
        };
        assert_eq!(restore(request.clone()), paths);
        // Bypass the digest check to verify where the text comes from.
        request.segments[0][0] = "アダムスミスが".into();
        request.spans[0].text = "百名".into();
        let restored = restore(request);
        assert_eq!(restored[0].text, "アダムスミスが百人出た");
        assert_eq!(restored[1].text, "・アダム・スミスが百名でた");
    }
    #[test]
    fn an_idle_search_hit_restores_paths_without_starting_a_worker() {
        let script = Script::default();
        let service = Service::with(
            script.clone(),
            Tuning {
                idle: Duration::from_millis(30),
                ..tuning()
            },
        );
        service.activate("model".into(), tsumugi());
        let first = service.submit_search(lattice("a")).unwrap();
        let answer = wait(&service, first);
        assert!(matches!(answer, Poll::Found(_)));
        until(&service, |health| health == Health::Idle);
        let again = service.submit_search(lattice("a")).unwrap();
        assert_eq!(wait(&service, again), answer);
        assert_eq!(service.scored(), 1);
        assert_eq!(script.starts.load(Ordering::SeqCst), 1);
        assert_eq!(service.health(), Health::Idle);
    }
    #[test]
    fn a_search_is_answered_once_and_only_with_spellings_of_its_lattice() {
        let script = Script::default();
        let service = Service::with(script.clone(), tuning());
        assert_eq!(service.submit_search(lattice("a")), None);
        service.activate("model".into(), tsumugi());
        let first = service.submit_search(lattice("a")).unwrap();
        let Poll::Found(paths) = wait(&service, first) else {
            panic!("no paths");
        };
        assert_eq!(paths[0].text, "公園に行く");
        assert_eq!(paths[1].text, "講演に行く");
        assert_eq!(service.take(first), Poll::Gone);
        // The same window again is not searched again.
        let again = service.submit_search(lattice("a")).unwrap();
        assert_eq!(wait(&service, again), Poll::Found(paths));
        assert_eq!(service.scored(), 1);
        // A malformed lattice and one with a marker are never queued.
        let mut empty = lattice("b");
        empty.segments[1].clear();
        assert_eq!(service.submit_search(empty), None);
        let mut marked = lattice("b");
        marked.segments[1][1].push('\u{E082}');
        assert_eq!(service.submit_search(marked), None);
        assert_eq!(service.scored(), 1);
        // A text that the lattice does not hold is never handed out, and the
        // backend that returned it is replaced.
        let script = Script {
            foreign: true,
            ..Default::default()
        };
        let service = Service::with(script.clone(), tuning());
        service.activate("model".into(), tsumugi());
        let id = service.submit_search(lattice("a")).unwrap();
        assert_eq!(wait(&service, id), Poll::Gone);
        until(&service, |h| h == Health::Backoff);
        end_wait(&service);
        let id = service.submit_search(lattice("b")).unwrap();
        assert_eq!(wait(&service, id), Poll::Gone);
        until(&service, |h| {
            h == Health::Backoff && script.starts.load(Ordering::SeqCst) == 2
        });
    }
    #[test]
    fn a_reserved_marker_of_the_active_profile_is_refused_before_queueing() {
        let script = Script::default();
        let service = Service::with(script.clone(), tuning());
        let marked = |marker: &str| {
            let mut job = job("a");
            job.candidates[1].push_str(marker);
            job
        };
        service.activate("model".into(), tsumugi());
        until(&service, |h| h == Health::Running);
        for field in 0..5 {
            let mut bad = job("a");
            let text = match field {
                0 => &mut bad.context,
                1 => &mut bad.reading,
                2 => &mut bad.prefix,
                3 => &mut bad.suffix,
                _ => &mut bad.candidates[0],
            };
            text.push('\u{E082}');
            assert_eq!(service.submit(bad), None);
        }
        assert_eq!(service.submit(marked("\u{E08F}")), None);
        assert_eq!(service.scored(), 0);
        // Another profile's marker is ordinary text for this one.
        let id = service.submit(marked("「")).unwrap();
        assert!(matches!(wait(&service, id), Poll::Ready(_)));
        assert_eq!(service.scored(), 1);
        // And the other way round once that profile is the active one.
        service.activate("model".into(), fixture::alt());
        until(&service, |h| h == Health::Running);
        assert_eq!(service.submit(marked("「")), None);
        let id = service.submit(marked("\u{E082}")).unwrap();
        assert!(matches!(wait(&service, id), Poll::Ready(_)));
        assert_eq!(service.scored(), 2);
    }
}
