//! Explicit management work; no vocabulary is kept in job diagnostics.
//!
//! The file is read, compared and replaced on threads that answer no key. The
//! engine's thread only takes the finished index in exchange for the old one.
use super::*;
use kanade_session::dictionary::{self as storage, EMPTY_REVISION, Edit, PersonalDictionary};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU8},
    },
};

/// The file that holds the registered words of a data directory.
pub(super) fn file(data: &Path) -> PathBuf {
    data.join("mozc").join("user_dictionary.db")
}
/// Reads the registered words and builds their index. `None` where nothing is
/// stored: there is no file, or an empty one.
pub(super) fn read(data: &Path) -> Result<Option<PersonalDictionary>, Unread> {
    PersonalDictionary::open(&data.join("mozc")).map_err(|error| Unread {
        file: StoredFile::UserDictionary,
        reason: match error {
            storage::Error::Io(error) => Reason::of(&error),
            _ => Reason::InvalidContents,
        },
    })
}

/// The same for a file that was there when the engine started. That nothing is
/// stored now does not mean that no words are registered any more: whoever
/// replaces the file may not have finished.
pub(super) fn read_again(data: &Path) -> Result<PersonalDictionary, Unread> {
    read(data)?
        .ok_or_else(|| Unread::of(StoredFile::UserDictionary, &io::ErrorKind::NotFound.into()))
}

/// What the engine knows of the file of the registered words.
#[derive(Clone)]
pub(super) struct Words(Arc<Known>);
struct Known {
    /// The words in use are those of the file. They are not after a start at
    /// which it could not be read, until it was read after all or an edit,
    /// which reads it as well, was published. Only the engine's thread turns
    /// this on, in the same turn as it changes the words. What was read before
    /// an edit can therefore never take the place of that edit.
    loaded: AtomicBool,
    file: Mutex<Noted>,
}
struct Noted {
    /// Something was in the file, whether or not it could be used. It is being
    /// replaced then if nothing is stored at some moment.
    held: bool,
    /// How many edits were saved.
    edits: u64,
}
impl Words {
    pub(super) fn new(loaded: bool, held: bool) -> Self {
        Self(Arc::new(Known {
            loaded: loaded.into(),
            file: Mutex::new(Noted { held, edits: 0 }),
        }))
    }
    fn file(&self) -> MutexGuard<'_, Noted> {
        self.0.file.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub(super) fn loaded(&self) -> bool {
        self.0.loaded.load(Ordering::Acquire)
    }
    fn set_loaded(&self) {
        if !self.0.loaded.swap(true, Ordering::AcqRel) {
            record(Event::UserDictionaryRecovered);
        }
    }
    /// Reads the file, and notes if `held` finds that something was there. It
    /// stays so until an edit leaves nothing, or the engine starts again. That
    /// nothing is found later says only that the file is being replaced, also
    /// after contents that cannot be used: those can be half of a new one.
    pub(super) fn noting<T>(&self, read: impl FnOnce() -> T, held: impl FnOnce(&T) -> bool) -> T {
        let edits = self.file().edits;
        let result = read();
        if held(&result) {
            let mut file = self.file();
            // This may have been read before an edit that was saved meanwhile.
            // Nothing would be listed any more if that removed the last word.
            if file.edits == edits {
                file.held = true;
            }
        }
        result
    }
    /// Notes what an edit finds in the file, by its revision, and returns
    /// whether the edit can be made from that.
    fn usable(&self, revision: &str) -> bool {
        if revision != EMPTY_REVISION {
            self.file().held = true;
        }
        !self.to_come(revision)
    }
    /// Looks at the file after an edit that was not saved. It may have found
    /// something there only after it was made, or more than can be read.
    fn look(&self, profile: &Path) {
        let _ = self.noting(
            || storage::stored_revision(profile),
            |now| now.as_ref().map_or(true, |now| now != EMPTY_REVISION),
        );
    }
    /// Notes what the file holds after an edit: nothing at all once its last
    /// dictionary was deleted.
    fn saved(&self, held: bool) {
        let mut file = self.file();
        file.held = held;
        file.edits += 1;
    }
    /// Whether `revision` is that of no words at all only because the file is
    /// being replaced at this moment. Another program takes the old one away
    /// before the new one is there, or is complete. Nothing that is made from
    /// this revision is to be saved: it would be written over the words that
    /// are on their way.
    pub(super) fn to_come(&self, revision: &str) -> bool {
        revision == EMPTY_REVISION && self.file().held
    }
    /// Hands the engine words that were read after its start. It takes them
    /// unless words of the file are in use by now.
    pub(super) fn hand_over(
        &self,
        words: PersonalDictionary,
        engine: &SyncSender<Work>,
        patience: Duration,
    ) {
        if let Some(done) = self.exchange(words, false, engine) {
            // The index that is not needed is dropped here, off the key path.
            let _ = done.recv_timeout(patience);
        }
    }
    /// Puts an index into the engine's queue. The one that it does not use any
    /// more comes back. `None` if there is no engine.
    fn exchange(
        &self,
        words: PersonalDictionary,
        edited: bool,
        engine: &SyncSender<Work>,
    ) -> Option<mpsc::Receiver<PersonalDictionary>> {
        let (reply, done) = mpsc::sync_channel(1);
        let exchange = Exchange {
            words,
            edited,
            known: self.clone(),
            reply,
        };
        let sent = engine.send(Work::Words(Box::new(exchange)));
        sent.is_ok().then_some(done)
    }
}
/// The index of an edit, or of words that were read after the start.
pub(super) struct Exchange {
    words: PersonalDictionary,
    edited: bool,
    known: Words,
    reply: SyncSender<PersonalDictionary>,
}
impl Exchange {
    /// Takes them beside a composition on display and an edit that awaits its
    /// acknowledgement, whose application may have stopped. Every displayed
    /// list holds its own copies of the words it offers, and nothing here
    /// keeps a key waiting.
    pub(super) fn execute(self, engine: &mut Engine<RustBackend>) {
        let Self {
            mut words,
            edited,
            known,
            reply,
        } = self;
        if edited || !known.loaded() {
            std::mem::swap(&mut words, &mut engine.backend.personal);
            known.set_loaded();
        }
        let _ = reply.send(words);
    }
}

const CANCELLABLE: u8 = 0;
const PUBLISHING: u8 = 1;
const CANCELLED: u8 = 2;

#[derive(Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Queued,
    Preparing,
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
        words: Words,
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
                    run(job, &profile, &engine, &shared, &words);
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
fn run(job: Job, profile: &Path, engine: &SyncSender<Work>, state: &Mutex<State>, words: &Words) {
    let Job { id, edit, permit } = job;
    update(state, id, Stage::Preparing, None, None);
    let prepared = storage::prepare_if(profile, edit, |now| words.usable(now));
    let failed = |error| match error {
        storage::Error::Conflict => "revision_conflict",
        storage::Error::Unsupported => "unsupported_storage",
        storage::Error::Invalid => "invalid_edit",
        storage::Error::Busy => "writer_busy",
        storage::Error::Io(_) => "storage_unavailable",
    };
    let mut prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            words.look(profile);
            update(state, id, Stage::Failed, None, Some(failed(error)));
            return;
        }
    };
    // From here on it cannot be called off.
    let allowed =
        permit.compare_exchange(CANCELLABLE, PUBLISHING, Ordering::AcqRel, Ordering::Acquire);
    if allowed.is_err() {
        // The staged file and the lock are gone before the job has ended.
        drop(prepared);
        update(state, id, Stage::Cancelled, None, None);
        return;
    }
    if let Err(error) = prepared.publish() {
        drop(prepared);
        words.look(profile);
        let reason = match error {
            storage::Error::Conflict => failed(error),
            _ => "save_failed",
        };
        update(state, id, Stage::Failed, None, Some(reason));
        return;
    }
    words.saved(prepared.revision() != EMPTY_REVISION);
    let durable = prepared.sync_directory().is_ok();
    let revision = Some(prepared.revision().to_owned());
    update(state, id, Stage::Loading, revision, None);
    // The next conversion offers the saved words. The writer lock is kept until
    // then, and the old index is dropped here.
    let index = prepared.take_index();
    let exchanged = words
        .exchange(index, true, engine)
        .is_some_and(|done| done.recv().is_ok());
    drop(prepared);
    let (stage, reason) = if !exchanged {
        (Stage::Failed, Some("engine_unavailable"))
    } else if !durable {
        (Stage::Failed, Some("directory_sync_failed"))
    } else {
        (Stage::Ready, None)
    };
    update(state, id, stage, None, reason);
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
        fn new() -> Self {
            let words = "かなで\t0\t0\t1\t奏\nかなで\t0\t0\t2\t奏で\n";
            let dictionary = kanade_converter::Dictionary::parse("1\n0\n", &[words]).unwrap();
            let profile = tempfile::tempdir().unwrap();
            let (tx, work) = mpsc::sync_channel(1);
            let words = Words::new(true, false);
            let service = Service::start(profile.path().to_owned(), tx, words).unwrap();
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
        /// The index that the engine is handed next. Its file is saved.
        fn handed(&mut self) -> Exchange {
            let limit = Duration::from_secs(20);
            let Ok(Work::Words(exchange)) = self.work.recv_timeout(limit) else {
                panic!("the service saved nothing");
            };
            *exchange
        }
        /// Waits for an edit of which the engine has taken the index.
        fn ended(&self, id: u64) -> Status {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let status = self.service.status(id).unwrap().remove(0);
                if status.state.finished() {
                    return status;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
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
    fn what_was_read_before_an_edit_says_nothing_of_the_file_after_it() {
        let words = Words::new(true, true);
        // The last dictionary is deleted while somebody reads the list.
        words.noting(|| words.saved(false), |()| true);
        assert!(!words.to_come(EMPTY_REVISION));
        words.noting(|| (), |()| false);
        assert!(!words.to_come(EMPTY_REVISION));
        words.noting(|| (), |()| true);
        assert!(words.to_come(EMPTY_REVISION));
        assert!(!words.to_come("something"));
    }

    #[test]
    fn what_an_edit_finds_in_the_file_is_noted_whatever_becomes_of_the_edit() {
        // A whole dictionary, and half of one.
        for contents in [&[0x12, 0][..], &[0xff]] {
            let profile = tempfile::tempdir().unwrap();
            let edit = || Edit::CreateDictionary {
                revision: EMPTY_REVISION.into(),
                name: "Words".into(),
            };
            let words = Words::new(true, false);
            let prepare = || storage::prepare_if(profile.path(), edit(), |now| words.usable(now));
            drop(prepare().unwrap());
            let file = profile.path().join("user_dictionary.db");
            std::fs::write(&file, contents).unwrap();
            assert!(prepare().is_err());
            // Whoever writes the file begins once more.
            std::fs::write(&file, "").unwrap();
            assert!(words.to_come(EMPTY_REVISION));
            assert!(matches!(prepare(), Err(storage::Error::Io(_))));
            let left = std::fs::read_dir(profile.path()).unwrap();
            let names = left.map(|file| file.unwrap().file_name().into_string().unwrap());
            assert!(!names.into_iter().any(|name| name.ends_with(".next")));
        }
        // It came after the edit was made, or is more than an edit reads.
        for length in [1, 9 * 1024 * 1024] {
            let profile = tempfile::tempdir().unwrap();
            let words = Words::new(true, false);
            words.look(profile.path());
            assert!(!words.to_come(EMPTY_REVISION));
            let file = std::fs::File::create(profile.path().join("user_dictionary.db")).unwrap();
            file.set_len(length).unwrap();
            words.look(profile.path());
            assert!(words.to_come(EMPTY_REVISION));
        }
    }

    #[test]
    fn an_edit_is_saved_beside_a_displayed_list_and_an_unanswered_edit() {
        let mut fixture = Fixture::new();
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
        let handed = fixture.handed();
        // Saved already, whatever the engine is on and however lately somebody
        // typed. It can be taken back by another edit only.
        assert_eq!(fixture.saved().total, 1);
        let status = fixture.service.status(id).unwrap().remove(0);
        assert!(status.state == Stage::Loading);
        assert_eq!(status.saved_revision, Some(fixture.saved().revision));
        assert!(fixture.service.cancel(id).is_err());
        handed.execute(&mut fixture.engine);
        let status = fixture.ended(id);
        assert!(status.state == Stage::Ready && status.reason.is_none());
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
        let mut fixture = Fixture::new();
        let id = fixture.register("Registered");
        fixture.handed().execute(&mut fixture.engine);
        assert!(fixture.ended(id).state == Stage::Ready);
        let mut displayed = Peer::open(&mut fixture.engine);
        assert_eq!(displayed.convert(&mut fixture.engine)[0], "Registered");

        let removal = Edit::Delete {
            revision: fixture.saved().revision,
            dictionary_index: 0,
            entry_index: 0,
        };
        let id = fixture.service.submit(removal).unwrap().id.parse().unwrap();
        fixture.handed().execute(&mut fixture.engine);
        assert!(fixture.ended(id).state == Stage::Ready);
        let chosen = displayed.special(&mut fixture.engine, SpecialKey::Enter);
        assert_eq!(chosen.commit.unwrap().value, "Registered");
        assert_eq!(displayed.convert(&mut fixture.engine)[0], "奏");
    }

    #[test]
    fn an_edit_that_is_called_off_or_finds_no_engine_says_what_was_saved() {
        let fixture = Fixture::new();
        let edit = |revision| Edit::CreateDictionary {
            revision,
            name: "Words".into(),
        };
        let run = |permit, engine: &SyncSender<Work>| {
            let status = Status {
                id: "1".into(),
                state: Stage::Queued,
                saved_revision: None,
                reason: None,
            };
            let permit = Arc::new(AtomicU8::new(permit));
            let state = Mutex::new(State {
                next: 1,
                jobs: [(
                    1,
                    Slot {
                        status,
                        permit: permit.clone(),
                    },
                )]
                .into(),
            });
            let edit = edit(fixture.saved().revision);
            let job = Job {
                id: 1,
                edit,
                permit,
            };
            let words = Words::new(true, false);
            super::run(job, fixture.profile.path(), engine, &state, &words);
            state.into_inner().unwrap().jobs.remove(&1).unwrap().status
        };
        let (engine, work) = mpsc::sync_channel(1);
        let cancelled = run(CANCELLED, &engine);
        assert!(cancelled.state == Stage::Cancelled && cancelled.reason.is_none());
        assert!(cancelled.saved_revision.is_none());
        let left = |suffix: &str| {
            let files = std::fs::read_dir(fixture.profile.path()).unwrap();
            let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
            names.filter(|name| name.ends_with(suffix)).count()
        };
        assert_eq!((left(".db"), left(".next")), (0, 0));
        assert!(work.try_recv().is_err());
        // The engine is gone. The words are in the file for the next one.
        drop(work);
        let saved = run(CANCELLABLE, &engine);
        assert!(saved.state == Stage::Failed);
        assert_eq!(saved.reason, Some("engine_unavailable"));
        assert_eq!(saved.saved_revision, Some(fixture.saved().revision));
        assert_eq!((left(".db"), left(".next")), (1, 0));
    }
}
