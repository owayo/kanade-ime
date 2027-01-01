//! Explicit management work; no vocabulary is kept in job diagnostics.
use super::*;
use kanade_session::dictionary::{self as storage, Edit, Prepared};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Mutex, atomic::AtomicU8},
};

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
    pub(super) fn start(profile: PathBuf, engine: SyncSender<Work>) -> io::Result<Self> {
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
                    run(job, &profile, &engine, &shared);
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
    reply: SyncSender<Publication>,
}

impl Command {
    pub(super) fn execute(self, engine: &mut Engine<RustBackend>) {
        let Self {
            mut prepared,
            permit,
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
fn run(job: Job, profile: &Path, engine: &SyncSender<Work>, state: &Mutex<State>) {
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
