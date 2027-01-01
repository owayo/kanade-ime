//! Explicit management work; no vocabulary is kept in job diagnostics.
use super::*;
use kanade_session::dictionary::{self as storage, Edit, PersonalDictionary, Prepared};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU8},
    },
};

/// The file that holds the registered words of a data directory.
pub(super) fn file(data: &Path) -> PathBuf {
    data.join("mozc").join("user_dictionary.db")
}
/// Reads the registered words and builds their index. Where there is no file,
/// none are registered.
pub(super) fn read(data: &Path) -> Result<PersonalDictionary, Unread> {
    PersonalDictionary::open(&data.join("mozc")).map_err(|error| Unread {
        file: StoredFile::UserDictionary,
        reason: match error {
            storage::Error::Io(error) => Reason::of(&error),
            _ => Reason::InvalidContents,
        },
    })
}

/// The same for a file that was there when the engine started. That none is
/// there now does not mean that no words are registered any more: whoever
/// replaces the file may not have finished.
pub(super) fn read_again(data: &Path) -> Result<PersonalDictionary, Unread> {
    file(data)
        .symlink_metadata()
        .map_err(|error| Unread::of(StoredFile::UserDictionary, &error))?;
    read(data)
}

/// Whether the registered words in use are those of the file. They are not
/// after a start at which it could not be read, until it was read after all or
/// an edit, which reads it as well, was published. Only the engine's thread
/// turns this on, in the same turn as it changes the words. What was read
/// before an edit can therefore never take the place of that edit.
#[derive(Clone)]
pub(super) struct Loaded(Arc<AtomicBool>);
impl Loaded {
    pub(super) fn new(loaded: bool) -> Self {
        Self(Arc::new(AtomicBool::new(loaded)))
    }
    pub(super) fn get(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    fn set(&self) {
        if !self.0.swap(true, Ordering::AcqRel) {
            record(Event::UserDictionaryRecovered);
        }
    }
    /// Hands the engine words that were read after its start. It takes them
    /// unless a composition is open or words of the file are in use by now.
    pub(super) fn hand_over(
        &self,
        words: PersonalDictionary,
        engine: &SyncSender<Work>,
        patience: Duration,
    ) {
        let (reply, done) = mpsc::sync_channel(1);
        let late = Late {
            words,
            loaded: self.clone(),
            reply,
        };
        if engine.send(Work::Words(Box::new(late))).is_ok() {
            // The index that is not needed is dropped here, off the key path.
            let _ = done.recv_timeout(patience);
        }
    }
}
/// Registered words that were read after the start.
pub(super) struct Late {
    words: PersonalDictionary,
    loaded: Loaded,
    reply: SyncSender<PersonalDictionary>,
}
impl Late {
    /// Like an edit these wait for the end of a composition. They need no
    /// further pause in the input: no file is renamed on this thread.
    pub(super) fn execute(self, engine: &mut Engine<RustBackend>) {
        let Self {
            mut words,
            loaded,
            reply,
        } = self;
        if !loaded.get() && !engine.composing() {
            std::mem::swap(&mut words, &mut engine.backend.personal);
            loaded.set();
        }
        let _ = reply.send(words);
    }
}

const CANCELLABLE: u8 = 0;
const PUBLISHING: u8 = 1;
const CANCELLED: u8 = 2;
const POLL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Queued,
    Preparing,
    WaitingForIdle,
    Loading,
    Ready,
    Failed,
    Cancelled,
}
impl Stage {
    fn finished(self) -> bool {
        matches!(self, Self::Ready | Self::Failed | Self::Cancelled)
    }
}
#[derive(Clone, Serialize)]
pub(super) struct Status {
    id: String,
    state: Stage,
    saved_revision: Option<String>,
    reason: Option<&'static str>,
}
struct Slot {
    status: Status,
    permit: Arc<AtomicU8>,
}
struct State {
    next: u64,
    jobs: BTreeMap<u64, Slot>,
}
pub(super) struct Service {
    state: Arc<Mutex<State>>,
    tx: SyncSender<Job>,
}
struct Job {
    id: u64,
    edit: Edit,
    permit: Arc<AtomicU8>,
}
impl Service {
    pub(super) fn start(
        profile: PathBuf,
        engine: SyncSender<Work>,
        loaded: Loaded,
    ) -> io::Result<Self> {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let state = Arc::new(Mutex::new(State {
            next: seed.max(1),
            jobs: BTreeMap::new(),
        }));
        let (tx, rx) = mpsc::sync_channel::<Job>(1);
        let shared = state.clone();
        std::thread::Builder::new()
            .name("kanade-dictionary".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    run(job, &profile, &engine, &shared, &loaded);
                }
            })?;
        Ok(Self { state, tx })
    }
    pub(super) fn submit(&self, edit: Edit) -> io::Result<Status> {
        let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        // One unfinished request bounds memory and serializes the disk revision.
        if state
            .jobs
            .values()
            .any(|slot| !slot.status.state.finished())
        {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let id = state.next.checked_add(1).ok_or(io::ErrorKind::Other)?;
        state.next = id;
        let status = Status {
            id: id.to_string(),
            state: Stage::Queued,
            saved_revision: None,
            reason: None,
        };
        let permit = Arc::new(AtomicU8::new(CANCELLABLE));
        self.tx
            .try_send(Job {
                id,
                edit,
                permit: permit.clone(),
            })
            .map_err(|_| io::ErrorKind::WouldBlock)?;
        state.jobs.insert(
            id,
            Slot {
                status: status.clone(),
                permit,
            },
        );
        while state.jobs.len() > 16 {
            state.jobs.pop_first();
        }
        Ok(status)
    }
    pub(super) fn status(&self, id: u64) -> io::Result<Vec<Status>> {
        let state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        if id == 0 {
            Ok(state.jobs.values().map(|s| s.status.clone()).collect())
        } else {
            Ok(vec![
                state
                    .jobs
                    .get(&id)
                    .ok_or(io::ErrorKind::NotFound)?
                    .status
                    .clone(),
            ])
        }
    }
    pub(super) fn cancel(&self, id: u64) -> io::Result<Status> {
        let mut state = self.state.lock().map_err(|_| io::ErrorKind::Other)?;
        let slot = state.jobs.get_mut(&id).ok_or(io::ErrorKind::NotFound)?;
        if !slot.status.state.finished() {
            if let Err(previous) = slot.permit.compare_exchange(
                CANCELLABLE,
                CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) && previous != CANCELLED
            {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            // Keep it unfinished until its staged file and lock have been released.
            slot.status.reason = Some("cancellation_requested");
        }
        Ok(slot.status.clone())
    }
}

pub(super) enum Admission {
    Busy,
    Cancelled,
    Published,
    SaveFailed,
}
type Publication = (Prepared, Admission);
pub(super) struct Command {
    prepared: Prepared,
    permit: Arc<AtomicU8>,
    loaded: Loaded,
    reply: SyncSender<Publication>,
}

impl Command {
    pub(super) fn execute(self, engine: &mut Engine<RustBackend>) {
        let Self {
            mut prepared,
            permit,
            loaded,
            reply,
        } = self;
        let admission = if permit.load(Ordering::Acquire) == CANCELLED {
            Admission::Cancelled
        } else if engine.last_activity.elapsed() < Duration::from_secs(2) || engine.composing() {
            Admission::Busy
        } else if permit
            .compare_exchange(CANCELLABLE, PUBLISHING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            Admission::Cancelled
        } else if prepared.publish().is_err() {
            Admission::SaveFailed
        } else {
            prepared.exchange(&mut engine.backend.personal);
            loaded.set();
            Admission::Published
        };
        let _ = reply.send((prepared, admission));
    }
}

fn update(
    state: &Mutex<State>,
    id: u64,
    stage: Stage,
    revision: Option<String>,
    reason: Option<&'static str>,
) {
    if let Ok(mut state) = state.lock()
        && let Some(slot) = state.jobs.get_mut(&id)
    {
        slot.status.state = stage;
        if revision.is_some() {
            slot.status.saved_revision = revision;
        }
        slot.status.reason = reason;
    }
}
fn run(job: Job, profile: &Path, engine: &SyncSender<Work>, state: &Mutex<State>, loaded: &Loaded) {
    let Job { id, edit, permit } = job;
    update(state, id, Stage::Preparing, None, None);
    let mut prepared = match storage::prepare(profile, edit) {
        Ok(prepared) => prepared,
        Err(error) => {
            let reason = match error {
                storage::Error::Conflict => "revision_conflict",
                storage::Error::Unsupported => "unsupported_storage",
                storage::Error::Invalid => "invalid_edit",
                storage::Error::Busy => "writer_busy",
                storage::Error::Io(_) => "storage_unavailable",
            };
            update(state, id, Stage::Failed, None, Some(reason));
            return;
        }
    };
    update(state, id, Stage::WaitingForIdle, None, None);
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        if permit.load(Ordering::Acquire) == CANCELLED || Instant::now() > deadline {
            // Prevent a queued publication from winning cancellation after timeout.
            permit.store(CANCELLED, Ordering::Release);
            drop(prepared);
            update(state, id, Stage::Cancelled, None, None);
            return;
        }
        let (reply, done) = mpsc::sync_channel(1);
        let work = Work::Dictionary(Box::new(Command {
            prepared,
            permit: permit.clone(),
            loaded: loaded.clone(),
            reply,
        }));
        match engine.try_send(work) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(Work::Dictionary(command))) => {
                let Command {
                    prepared: returned, ..
                } = *command;
                prepared = returned;
                std::thread::sleep(POLL);
                continue;
            }
            Err(_) => {
                update(state, id, Stage::Failed, None, Some("engine_unavailable"));
                return;
            }
        }
        let Ok((returned, admission)) = done.recv() else {
            update(state, id, Stage::Failed, None, Some("engine_unavailable"));
            return;
        };
        prepared = returned;
        match admission {
            Admission::Busy => std::thread::sleep(POLL),
            Admission::Cancelled => {
                drop(prepared);
                update(state, id, Stage::Cancelled, None, None);
                return;
            }
            Admission::SaveFailed => {
                drop(prepared);
                update(state, id, Stage::Failed, None, Some("save_failed"));
                return;
            }
            Admission::Published => break,
        }
    }
    let durable = prepared.sync_directory().is_ok();
    update(
        state,
        id,
        Stage::Loading,
        Some(prepared.revision().to_owned()),
        None,
    );
    // Keep the writer lock until the load completes. Cleanup happens on this thread.
    drop(prepared);
    let reason = if !durable {
        Some("directory_sync_failed")
    } else {
        None
    };
    update(
        state,
        id,
        if reason.is_none() {
            Stage::Ready
        } else {
            Stage::Failed
        },
        None,
        reason,
    );
}
