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
    /// unless words of the file are in use by now.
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
    /// Like an edit these are taken beside a composition on display. They need
    /// no pause in the input either: no file is renamed on this thread.
    pub(super) fn execute(self, engine: &mut Engine<RustBackend>) {
        let Self {
            mut words,
            loaded,
            reply,
        } = self;
        if !loaded.get() {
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
/// The rename waits for this long without a key, so that it delays none.
const PAUSE: Duration = Duration::from_secs(2);
/// An edit that finds no such pause within this time is not saved.
const PATIENCE: Duration = Duration::from_secs(600);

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
        Self::start_with(profile, engine, loaded, PATIENCE)
    }
    fn start_with(
        profile: PathBuf,
        engine: SyncSender<Work>,
        loaded: Loaded,
        patience: Duration,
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
                    run(job, &profile, &engine, &shared, &loaded, patience);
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
    /// A composition on display and an edit that awaits its acknowledgement
    /// are not waited for, since their application may have stopped. Every
    /// displayed list holds its own copies of the words it offers.
    pub(super) fn execute(self, engine: &mut Engine<RustBackend>) {
        let Self {
            mut prepared,
            permit,
            loaded,
            reply,
        } = self;
        let admission = if permit.load(Ordering::Acquire) == CANCELLED {
            Admission::Cancelled
        } else if engine.last_activity.elapsed() < PAUSE {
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
fn run(
    job: Job,
    profile: &Path,
    engine: &SyncSender<Work>,
    state: &Mutex<State>,
    loaded: &Loaded,
    patience: Duration,
) {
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
    let deadline = Instant::now() + patience;
    loop {
        if permit.load(Ordering::Acquire) == CANCELLED || Instant::now() > deadline {
            // Prevent a queued publication from winning cancellation after timeout.
            let requested = permit.swap(CANCELLED, Ordering::AcqRel) == CANCELLED;
            drop(prepared);
            let reason = (!requested).then_some("wait_expired");
            update(state, id, Stage::Cancelled, None, reason);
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

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_session::dictionary::NewEntry;

    /// A dictionary service and the engine it hands its work to. The test
    /// takes the turns of the engine's thread.
    struct Fixture {
        engine: Engine<RustBackend>,
        work: mpsc::Receiver<Work>,
        service: Service,
        profile: tempfile::TempDir,
    }
    impl Fixture {
        fn new(patience: Duration) -> Self {
            let words = "かなで\t0\t0\t1\t奏\nかなで\t0\t0\t2\t奏で\n";
            let dictionary = kanade_converter::Dictionary::parse("1\n0\n", &[words]).unwrap();
            let profile = tempfile::tempdir().unwrap();
            let (tx, work) = mpsc::sync_channel(1);
            let loaded = Loaded::new(true);
            let profile_folder = profile.path().to_owned();
            let service = Service::start_with(profile_folder, tx, loaded, patience).unwrap();
            Self {
                engine: Engine::new(RustBackend::new(dictionary), None),
                work,
                service,
                profile,
            }
        }
        fn register(&self, value: &str) -> u64 {
            let edit = Edit::Upsert {
                revision: self.saved().revision,
                dictionary_index: None,
                entry_index: None,
                entry: NewEntry {
                    reading: "かなで".into(),
                    value: value.into(),
                    pos: "noun".into(),
                    comment: String::new(),
                },
            };
            self.service.submit(edit).unwrap().id.parse().unwrap()
        }
        fn saved(&self) -> storage::Page {
            storage::read(self.profile.path(), 0).unwrap()
        }
        /// The next attempt to publish, which the test then carries out.
        fn attempt(&mut self) -> Command {
            let limit = Duration::from_secs(20);
            let Ok(Work::Dictionary(command)) = self.work.recv_timeout(limit) else {
                panic!("the service made no attempt");
            };
            *command
        }
        /// Waits for the edit to end. An attempt made meanwhile finds that a
        /// key has just been pressed.
        fn ended(&mut self, id: u64) -> Status {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let status = self.service.status(id).unwrap().remove(0);
                if status.state.finished() {
                    return status;
                }
                assert!(Instant::now() < deadline);
                if let Ok(Work::Dictionary(command)) = self.work.recv_timeout(POLL / 10) {
                    self.engine.last_activity = Instant::now();
                    command.execute(&mut self.engine);
                }
            }
        }
    }
    struct Peer {
        revision: Revision,
        seq: u64,
    }
    impl Peer {
        fn open(engine: &mut Engine<RustBackend>) -> Self {
            let connection = engine.open(&Hello::for_input()).unwrap().connection;
            Self {
                revision: Revision {
                    connection,
                    context: 1,
                    composition: 0,
                },
                seq: 0,
            }
        }
        /// Sends a key and leaves its reply without an acknowledgement.
        fn send(&mut self, engine: &mut Engine<RustBackend>, key: Key) -> KeyReply {
            self.seq += 1;
            let body = request::Body::Key(KeyRequest {
                revision: Some(self.revision),
                event_seq: self.seq,
                key: Some(key),
                context: Some(Context {
                    privacy: Privacy::Normal as i32,
                    app: "com.example.Editor".into(),
                    ..Default::default()
                }),
                passed_through: false,
            });
            let request = Request { body: Some(body) };
            let reply = engine.handle(self.revision.connection, request);
            let Some(response::Body::Key(reply)) = reply.unwrap().unwrap().body else {
                panic!("expected a key reply");
            };
            self.revision = reply.revision.unwrap();
            reply
        }
        fn acknowledge(&self, engine: &mut Engine<RustBackend>) {
            let body = request::Body::Ack(Ack {
                revision: Some(self.revision),
                event_seq: self.seq,
                applied: true,
            });
            let request = Request { body: Some(body) };
            let connection = self.revision.connection;
            assert_eq!(engine.handle(connection, request), Ok(None));
        }
        fn press(&mut self, engine: &mut Engine<RustBackend>, key: Key) -> KeyReply {
            let reply = self.send(engine, key);
            self.acknowledge(engine);
            reply
        }
        fn special(&mut self, engine: &mut Engine<RustBackend>, key: SpecialKey) -> KeyReply {
            let key = Key {
                special: key as i32,
                ..Default::default()
            };
            self.press(engine, key)
        }
        /// Types the registered reading and converts it.
        fn convert(&mut self, engine: &mut Engine<RustBackend>) -> Vec<String> {
            for letter in "kanade".chars() {
                let key = Key {
                    text: letter.into(),
                    ..Default::default()
                };
                self.press(engine, key);
            }
            let page = self.special(engine, SpecialKey::Space).candidates.unwrap();
            page.items.into_iter().map(|item| item.value).collect()
        }
    }

    #[test]
    fn an_edit_is_saved_beside_a_displayed_list_and_an_unanswered_edit() {
        let mut fixture = Fixture::new(PATIENCE);
        // One application stopped with a candidate list on display, another
        // before it said whether its document took the text.
        let mut displayed = Peer::open(&mut fixture.engine);
        let listed = displayed.convert(&mut fixture.engine);
        assert_eq!(listed[..2], ["奏", "奏で"]);
        let mut unanswered = Peer::open(&mut fixture.engine);
        unanswered.convert(&mut fixture.engine);
        let enter = Key {
            special: SpecialKey::Enter as i32,
            ..Default::default()
        };
        let committed = unanswered.send(&mut fixture.engine, enter);
        assert_eq!(committed.commit.unwrap().value, "奏");
        assert!(fixture.engine.composing());

        let id = fixture.register("Registered");
        let attempt = fixture.attempt();
        fixture.engine.last_activity = Instant::now() - PAUSE;
        attempt.execute(&mut fixture.engine);
        let status = fixture.ended(id);
        assert!(status.state == Stage::Ready && status.reason.is_none());
        assert_eq!(fixture.saved().total, 1);
        // The next conversion offers the word, the displayed list keeps its
        // rows, and both applications go on where they were.
        let fresh = Peer::open(&mut fixture.engine).convert(&mut fixture.engine);
        assert_eq!(fresh[..3], ["Registered", "奏", "奏で"]);
        let next = displayed.special(&mut fixture.engine, SpecialKey::Space);
        assert_eq!(next.candidates.unwrap().items.len(), listed.len());
        let chosen = displayed.special(&mut fixture.engine, SpecialKey::Enter);
        assert_eq!(chosen.commit.unwrap().value, "奏で");
        unanswered.acknowledge(&mut fixture.engine);
        assert_eq!(unanswered.convert(&mut fixture.engine)[0], "Registered");
    }

    #[test]
    fn a_word_that_was_removed_can_still_be_chosen_from_the_list_that_shows_it() {
        let mut fixture = Fixture::new(PATIENCE);
        let id = fixture.register("Registered");
        let attempt = fixture.attempt();
        fixture.engine.last_activity = Instant::now() - PAUSE;
        attempt.execute(&mut fixture.engine);
        assert!(fixture.ended(id).state == Stage::Ready);
        let mut displayed = Peer::open(&mut fixture.engine);
        assert_eq!(displayed.convert(&mut fixture.engine)[0], "Registered");

        let removal = Edit::Delete {
            revision: fixture.saved().revision,
            dictionary_index: 0,
            entry_index: 0,
        };
        let id = fixture.service.submit(removal).unwrap().id.parse().unwrap();
        let attempt = fixture.attempt();
        fixture.engine.last_activity = Instant::now() - PAUSE;
        attempt.execute(&mut fixture.engine);
        assert!(fixture.ended(id).state == Stage::Ready);
        let chosen = displayed.special(&mut fixture.engine, SpecialKey::Enter);
        assert_eq!(chosen.commit.unwrap().value, "Registered");
        assert_eq!(displayed.convert(&mut fixture.engine)[0], "奏");
    }

    #[test]
    fn an_edit_that_finds_no_pause_in_typing_is_told_from_a_cancelled_one() {
        // Keys follow each other more closely than the pause all the time.
        let mut fixture = Fixture::new(Duration::from_millis(300));
        let id = fixture.register("Registered");
        let expired = fixture.ended(id);
        assert!(expired.state == Stage::Cancelled && expired.saved_revision.is_none());
        assert_eq!(expired.reason, Some("wait_expired"));

        let mut fixture = Fixture::new(PATIENCE);
        let id = fixture.register("Registered");
        let attempt = fixture.attempt();
        let requested = fixture.service.cancel(id).unwrap();
        assert_eq!(requested.reason, Some("cancellation_requested"));
        // Cancelled before the engine looked at it, pause or not.
        fixture.engine.last_activity = Instant::now() - PAUSE;
        attempt.execute(&mut fixture.engine);
        let cancelled = fixture.ended(id);
        assert!(cancelled.state == Stage::Cancelled && cancelled.reason.is_none());
        assert_eq!(fixture.saved().total, 0);
    }
}
