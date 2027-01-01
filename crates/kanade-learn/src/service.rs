use super::*;
use kanade_ipc::diagnostics::{Detail, Event, SaveStep, record, record_with};
use std::sync::{
    Arc, OnceLock, RwLock,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
    mpsc::{self, SyncSender},
};
/// How many choices wait while a save does not end. Keys do not wait for it,
/// so whatever is chosen after these is lost.
const CHOICES: usize = 64;
/// Room beside them for what the user takes back or has removed meanwhile.
/// Losing that would keep what is not to be kept.
const OTHERS: usize = 64;
enum Job {
    /// With the moment that the request began.
    Manage(AdminAction, Moment, SyncSender<io::Result<()>>),
    Learned(Choice),
    Undo(u64),
    Flush(SyncSender<io::Result<()>>),
}
/// What the user chose or corrected, once the document has it.
struct Choice {
    made: Moment,
    source: u64,
    corrections: Vec<Correction>,
    selections: Vec<Word>,
    time: u64,
}
/// A job on its way to the learning thread, with how many changes were lost
/// before it.
struct Sent(Job, u64);
enum Save<'a> {
    /// The whole store. `forget`: the user had something removed, and no
    /// journal that was skipped may go on holding it.
    Checkpoint {
        forget: bool,
    },
    Append(&'a Delta, usize),
    Flush(usize),
}

// Management may change the block list or clear the entire store.
fn publish(shared: &RwLock<Store>, store: &Store) {
    let next = store.clone();
    let mut current = shared.write().unwrap_or_else(|e| e.into_inner());
    let previous = std::mem::replace(&mut *current, next);
    drop(current);
    drop(previous);
}

fn publish_delta(shared: &RwLock<Store>, store: &Store, delta: Delta) {
    let mut current = shared.write().unwrap_or_else(|e| e.into_inner());
    current.next_id = delta.next_id;
    for (id, record) in delta.records {
        let key = match record {
            Some(record) => {
                let key = reading_key(&record.correction.reading);
                current.records.insert(id, record);
                key
            }
            None => {
                let Some(old) = current.records.remove(&id) else {
                    continue;
                };
                reading_key(&old.correction.reading)
            }
        };
        if let Some(index) = store.index.get(&key) {
            current.index.insert(key, index.clone());
        } else {
            current.index.remove(&key);
        }
    }
}
/// A copy of what was last saved and published, to go on from after a change
/// that could not be.
fn published(shared: &RwLock<Store>) -> Store {
    shared.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Where a choice stands among the requests to remove something from the store.
/// The choice is learned once the document is known to have it, which can take
/// longer than such a request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Moment(u64);

/// How the files of a store that could be read fare since.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Health {
    /// The latest change was dropped: it could not be saved, or too many were
    /// waiting for a save that did not end. This ends with the next one that
    /// is saved.
    pub save_failed: bool,
    /// A journal written for the very bytes of the snapshot was skipped,
    /// because the snapshot has another time than the journal names. It lies
    /// beside the store until the user removes something from the store or
    /// copies both files again, this time with their times.
    pub journal_skipped: bool,
    /// The store is full by its records or its size: old ones give way to
    /// new ones, or none can and the new ones are left out. This ends when
    /// the user removes some. It is not known before a new one found no room.
    pub full: bool,
}
#[derive(Default)]
struct State {
    /// How many requests to remove something there have been.
    removals: AtomicU64,
    /// How many choices wait for the learning thread.
    waiting: AtomicUsize,
    /// How many changes found no room to wait in.
    losses: AtomicU64,
    /// How many of these came before a change that is saved by now.
    settled: AtomicU64,
    save_failed: AtomicBool,
    full: AtomicBool,
    /// The skipped journal still has the name of the one in use.
    skipped: AtomicBool,
    /// Where the first save moves it.
    kept: PathBuf,
}
impl State {
    /// Notes that a change found no room to wait in. The thread that answers
    /// keys comes here, so this is recorded when it begins and not each time.
    fn lose(&self) {
        if self.losses.fetch_add(1, Relaxed) == self.settled.load(Relaxed) {
            record_with(Event::LearningSaveFailed, Detail::Save(SaveStep::Queue));
        }
    }
    fn lost(&self) -> bool {
        self.losses.load(Relaxed) > self.settled.load(Relaxed)
    }
}
/// The files of a store, which only the learning thread writes.
struct Files {
    path: PathBuf,
    journal: Option<Journal>,
    state: Arc<State>,
}
impl Files {
    /// Returns the size of the store as it is saved then.
    fn save(&mut self, store: &Store, mode: Save<'_>) -> io::Result<usize> {
        let len = match mode {
            // Each preceding append or replacement has already been synced.
            Save::Flush(len) => return Ok(len),
            Save::Checkpoint { forget } => {
                // A store that does not fit is refused before any file
                // changes. Nothing failed to be saved then.
                let bytes = store.encode()?;
                let skipped = self.clear_skipped(forget);
                self.lost_with(SaveStep::SetAside, skipped)?;
                self.replace(&bytes)?
            }
            Save::Append(delta, len) => {
                let skipped = self.clear_skipped(false);
                self.lost_with(SaveStep::SetAside, skipped)?;
                let appended = match &mut self.journal {
                    Some(journal) => journal.append(delta, len),
                    None => Ok(false),
                };
                // A change is not dropped for what keeps it out of the
                // journal. The snapshot takes it up, together with the jobs
                // before it.
                if appended.is_err() {
                    record_with(Event::LearningSaveFailed, Detail::Save(SaveStep::Append));
                }
                match appended {
                    Ok(true) => len,
                    _ => self.replace(&store.encode()?)?,
                }
            }
        };
        self.state.save_failed.store(false, Relaxed);
        Ok(len)
    }
    fn replace(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let replaced = Journal::replace(&self.path, bytes);
        let journal = self.lost_with(SaveStep::Snapshot, replaced)?;
        Ok(self.journal.insert(journal).len)
    }
    /// Gives the name of the journal free before a write takes it. What the
    /// user removes from the store may be in a skipped journal as well. All
    /// of that goes first, so that nothing is reported as removed while it is
    /// still there.
    fn clear_skipped(&self, forget: bool) -> io::Result<()> {
        let beside = self.state.skipped.load(Relaxed);
        if forget {
            Journal::remove_skipped(&self.path, beside)?;
        } else if beside {
            Journal::keep_skipped(&self.path)?;
        }
        self.state.skipped.store(false, Relaxed);
        Ok(())
    }
    /// Records the step that failed when the change is lost with it.
    fn lost_with<T>(&self, step: SaveStep, result: io::Result<T>) -> io::Result<T> {
        result.inspect_err(|_| {
            record_with(Event::LearningSaveFailed, Detail::Save(step));
            self.state.save_failed.store(true, Relaxed);
        })
    }
}

#[derive(Clone)]
pub struct LearningService {
    worker: Arc<Worker>,
}
struct Worker {
    tx: Option<SyncSender<Sent>>,
    snapshot: Arc<RwLock<Store>>,
    dictionary_available: Arc<OnceLock<bool>>,
    state: Arc<State>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
impl LearningService {
    pub fn start(path: PathBuf, dict: PathBuf) -> io::Result<Self> {
        Self::with_store(Store::load(&path)?, path, dict)
    }
    /// 読み込み済みのストアを受け取り、以降の変更を同じパスに保存する。
    pub fn with_store(store: Store, path: PathBuf, dict: PathBuf) -> io::Result<Self> {
        Self::with_dictionary_fallback(store, path, dict, None)
    }
    /// ユーザーの辞書を先に開き、使えないときだけ同梱版を試す。
    pub fn with_dictionary_fallback(
        store: Store,
        path: PathBuf,
        dict: PathBuf,
        bundled: Option<PathBuf>,
    ) -> io::Result<Self> {
        Self::with_classifier(store, path, move || {
            let mut analyzer = Analyzer::load(dict)
                .ok()
                .or_else(|| Analyzer::load(bundled?).ok())?;
            Some(move |correction: &Correction| classify(&mut analyzer, correction))
        })
    }
    /// `open` runs on the learning thread. What it returns tells for a
    /// correction whether it adds vocabulary, and `None` for one that is not
    /// learned.
    fn with_classifier<C: FnMut(&Correction) -> Option<bool>>(
        mut store: Store,
        path: PathBuf,
        open: impl FnOnce() -> Option<C> + Send + 'static,
    ) -> io::Result<Self> {
        let journal = store.journal.take().filter(|j| j.path == path);
        let saved_len = journal.as_ref().and_then(Journal::saved_len);
        let skipped = store.skipped_journal.take().is_some_and(|of| of == path);
        if skipped {
            record(Event::LearningJournalSkipped);
        } else if let Some(journal) = &journal {
            journal.remove_skipped_if_read();
        }
        let state = Arc::new(State {
            skipped: skipped.into(),
            kept: Journal::skipped_path(&path),
            ..Default::default()
        });
        let mut files = Files {
            path,
            journal,
            state: state.clone(),
        };
        Self::start_worker(store, open, saved_len, state, move |store, mode| {
            files.save(store, mode)
        })
    }
    /// 学習スレッドが辞書を開いている間は `None`。
    pub fn dictionary_available(&self) -> Option<bool> {
        self.worker.dictionary_available.get().copied()
    }
    pub fn health(&self) -> Health {
        let state = &self.worker.state;
        Health {
            save_failed: state.save_failed.load(Relaxed) || state.lost(),
            // Somebody may have removed the file meanwhile.
            journal_skipped: state.skipped.load(Relaxed) || state.kept.exists(),
            full: state.full.load(Relaxed),
        }
    }
    fn start_worker<C: FnMut(&Correction) -> Option<bool>>(
        store: Store,
        open: impl FnOnce() -> Option<C> + Send + 'static,
        mut saved_len: Option<usize>,
        state: Arc<State>,
        mut save: impl FnMut(&Store, Save<'_>) -> io::Result<usize> + Send + 'static,
    ) -> io::Result<Self> {
        let snapshot = Arc::new(RwLock::new(store.clone()));
        let shared = snapshot.clone();
        let dictionary_available = Arc::new(OnceLock::new());
        let available = dictionary_available.clone();
        let told = state.clone();
        let (tx, rx) = mpsc::sync_channel::<Sent>(CHOICES + OTHERS);
        let thread = std::thread::Builder::new()
            .name("kanade-learning".into())
            .spawn(move || {
                let mut store = store;
                // 入力や設定の要求を待たせず、起動ごとに一度だけ調べる。
                let mut classifier = open();
                if classifier.is_none() {
                    record(Event::CorrectionDictionaryUnreadable);
                }
                let _ = available.set(classifier.is_some());
                let mut source_ids = Receipts::new();
                // Dropped whenever the records change without a `Room`.
                let mut ranks = None;
                // Every new record takes the place of another from the first
                // time on. That is recorded when it begins, and again once
                // the user has removed some and the store has filled up anew.
                let mut trimming = false;
                // The latest request that removed something.
                let mut removed = Moment::default();
                while let Ok(Sent(job, losses)) = rx.recv() {
                    let mut persist = |store: &mut Store,
                                       delta: Option<Delta>,
                                       forget: bool,
                                       saved_len: &mut Option<usize>|
                     -> io::Result<()> {
                        let result = match (&delta, *saved_len) {
                            (Some(delta), Some(len)) => {
                                let len = {
                                    let previous = shared.read().unwrap_or_else(|e| e.into_inner());
                                    delta.encoded_len(&previous, len)
                                };
                                len.and_then(|n| save(store, Save::Append(delta, n)))
                            }
                            _ => save(store, Save::Checkpoint { forget }),
                        };
                        // Only a failed save needs a full copy for rollback.
                        // Force a snapshot on retry, including flush or shutdown.
                        *saved_len = result.as_ref().ok().copied();
                        result.inspect_err(|_| *store = published(&shared))?;
                        if let Some(delta) = delta {
                            publish_delta(&shared, store, delta);
                        } else {
                            publish(&shared, store);
                        }
                        told.settled.fetch_max(losses, Relaxed);
                        Ok(())
                    };
                    match job {
                        Job::Manage(action, moment, reply) => {
                            ranks = None;
                            let forget = action.removes();
                            if let Err(error) = action
                                .apply(&mut store)
                                .and_then(|()| persist(&mut store, None, forget, &mut saved_len))
                            {
                                let _ = reply.send(Err(error));
                                continue;
                            }
                            // 保存できた記録だけを取り消しの対象に残す。削除した
                            // ID は再利用しないので、除外を外しても元の語は戻らない。
                            source_ids.retain(|_, changes| {
                                changes.retain(|change| store.records.contains_key(&change.id()));
                                !changes.is_empty()
                            });
                            if forget {
                                removed = removed.max(moment);
                                trimming = false;
                                told.full.store(false, Relaxed);
                            }
                            let _ = reply.send(Ok(()));
                        }
                        Job::Learned(choice) => {
                            told.waiting.fetch_sub(1, Relaxed);
                            // What the user has had removed since does not
                            // come back with a choice that was made before.
                            if choice.made < removed {
                                continue;
                            }
                            let Choice {
                                source,
                                corrections,
                                selections,
                                time,
                                ..
                            } = choice;
                            let corrections = corrections.into_iter().filter_map(|correction| {
                                let vocabulary = classifier.as_mut()?(&correction)?;
                                Some((correction, vocabulary))
                            });
                            let previous_id = store.next_id;
                            let mut room = Room::new(saved_len, &mut ranks, &source_ids);
                            let learned = store.learn(selections, corrections, time, &mut room);
                            if learned.dropped {
                                told.full.store(true, Relaxed);
                                record(Event::LearningStoreFull);
                            }
                            // What gave way is saved with what took its place.
                            // If that fails, neither has happened.
                            let changed = learned.changes.iter().map(Change::id);
                            let evicted = learned.evicted.iter().copied();
                            let delta = Delta::new(&store, changed.chain(evicted));
                            // A size rejection may still advance the sequence.
                            if delta.records.is_empty() && store.next_id == previous_id {
                                continue;
                            }
                            if persist(&mut store, Some(delta), false, &mut saved_len).is_err() {
                                ranks = None;
                                continue;
                            }
                            if !learned.evicted.is_empty() {
                                told.full.store(true, Relaxed);
                                if !trimming {
                                    trimming = true;
                                    record(Event::LearningStoreTrimmed);
                                }
                            }
                            if !learned.changes.is_empty() {
                                source_ids.insert(source, learned.changes);
                                while source_ids.len() > store.limits.receipts {
                                    source_ids.pop_first();
                                }
                            }
                        }
                        Job::Undo(source) => {
                            let Some(changes) = source_ids.remove(&source) else {
                                continue;
                            };
                            let mut room = Room::new(saved_len, &mut ranks, &source_ids);
                            let undone = match store.undo_batch(&changes, &mut room) {
                                Ok(ids) => {
                                    let delta = Delta::new(&store, ids);
                                    persist(&mut store, Some(delta), false, &mut saved_len)
                                }
                                Err(error) => {
                                    store = published(&shared);
                                    Err(error)
                                }
                            };
                            if undone.is_err() {
                                ranks = None;
                                source_ids.insert(source, changes);
                                continue;
                            }
                            // Rebase later receipts only once the undo is durable.
                            for change in changes.into_iter().rev() {
                                if let Change::Selection(undo) = change {
                                    for later in source_ids.values_mut().flatten() {
                                        if let Change::Selection(later) = later {
                                            later.forget(&undo);
                                        }
                                    }
                                }
                            }
                        }
                        Job::Flush(reply) => {
                            let whole = Save::Checkpoint { forget: false };
                            let result = save(&store, saved_len.map_or(whole, Save::Flush));
                            saved_len = result.as_ref().ok().copied();
                            let _ = reply.send(result.map(|_| ()));
                        }
                    }
                }
                if saved_len.is_none() {
                    let _ = save(&store, Save::Checkpoint { forget: false });
                }
            })?;
        Ok(Self {
            worker: Arc::new(Worker {
                tx: Some(tx),
                snapshot,
                dictionary_available,
                state,
                thread: Some(thread),
            }),
        })
    }
    pub fn read<T>(&self, f: impl FnOnce(&Store) -> T) -> Option<T> {
        self.worker.snapshot.try_read().ok().map(|s| f(&s))
    }
    /// Applies and saves one management request. An error means that nothing
    /// has changed.
    pub fn manage_with_timeout(
        &self,
        action: AdminAction,
        timeout: std::time::Duration,
    ) -> io::Result<Managed> {
        if action.removes() {
            self.worker.state.removals.fetch_add(1, Relaxed);
        }
        let moment = self.moment();
        let (tx, rx) = mpsc::sync_channel(1);
        if !self.send(Job::Manage(action, moment, tx)) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        match rx.recv_timeout(timeout) {
            Ok(result) => result.map(|()| Managed::Saved),
            // A thread that ended without an answer may have saved before.
            Err(_) => Ok(Managed::Unconfirmed),
        }
    }
    pub fn corrections(&self, source: u64, corrections: Vec<Correction>, time: u64) -> bool {
        self.learned(source, corrections, vec![], time)
    }
    /// 文書への反映に成功した確定だけをキューに入れる。
    /// 入力スレッドは形態素解析や保存の完了を待たない。
    pub fn learned(
        &self,
        source: u64,
        corrections: Vec<Correction>,
        selections: Vec<Word>,
        time: u64,
    ) -> bool {
        self.learned_since(self.moment(), source, corrections, selections, time)
    }
    /// The moment of a choice that is made now.
    pub fn moment(&self) -> Moment {
        Moment(self.worker.state.removals.load(Relaxed))
    }
    /// The same as `learned` for a choice that was `made` earlier. It is not
    /// learned if the user has had something removed from the store since.
    /// Returns whether the learning thread will get to it. One for which there
    /// is no room is dropped, and `health` tells so.
    pub fn learned_since(
        &self,
        made: Moment,
        source: u64,
        corrections: Vec<Correction>,
        selections: Vec<Word>,
        time: u64,
    ) -> bool {
        let state = &self.worker.state;
        let room = |waiting| (waiting < CHOICES).then_some(waiting + 1);
        if state.waiting.try_update(Relaxed, Relaxed, room).is_err() {
            state.lose();
            return false;
        }
        let taken = self.hand_over(Job::Learned(Choice {
            made,
            source,
            corrections,
            selections,
            time,
        }));
        if !taken {
            state.waiting.fetch_sub(1, Relaxed);
        }
        taken
    }
    /// Takes back what was learned with that source, or is still to be.
    pub fn undo(&self, source: u64) -> bool {
        self.hand_over(Job::Undo(source))
    }
    /// For a change whose loss nobody is told of by an answer.
    fn hand_over(&self, job: Job) -> bool {
        let taken = self.send(job);
        if !taken {
            self.worker.state.lose();
        }
        taken
    }
    /// Never waits. Returns whether there was room.
    fn send(&self, job: Job) -> bool {
        let sent = Sent(job, self.worker.state.losses.load(Relaxed));
        let tx = self.worker.tx.as_ref();
        tx.is_some_and(|tx| tx.try_send(sent).is_ok())
    }
    pub fn flush(&self) -> io::Result<()> {
        self.flush_with_timeout(REPLY_WAIT)
    }
    pub fn flush_with_timeout(&self, timeout: std::time::Duration) -> io::Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        if !self.send(Job::Flush(tx)) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        rx.recv_timeout(timeout)
            .map_err(|_| io::ErrorKind::TimedOut)?
    }
}
/// How long a request waits for the learning thread to answer it.
const REPLY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// What became of a management request that was not refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "the change may still be waiting for its turn"]
pub enum Managed {
    /// The change is saved and in force.
    Saved,
    /// The learning thread had not answered when the wait ended. The request
    /// stays in its queue and is carried out in its turn, so that the change
    /// may still follow.
    Unconfirmed,
}
pub enum AdminAction {
    Delete(u64),
    Clear,
    Block(String),
    Unblock(String),
}
impl AdminAction {
    /// Whether the user has records removed by this.
    fn removes(&self) -> bool {
        !matches!(self, Self::Unblock(_))
    }
    fn apply(self, store: &mut Store) -> io::Result<()> {
        match self {
            Self::Delete(id) => {
                if !store.undo(id) {
                    return Err(io::ErrorKind::NotFound.into());
                }
            }
            Self::Clear => store.clear(),
            Self::Block(reading) => store.block_reading(&reading)?,
            Self::Unblock(reading) => store.unblock_reading(&reading)?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod sequences;
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// How long a test waits for the learning thread when it is not about
    /// that wait. Beside many other writers a synced write, or a large
    /// fixture of a development build, outlasts the five seconds of a request.
    const PATIENT: std::time::Duration = std::time::Duration::from_secs(60);
    impl LearningService {
        pub(super) fn flush_patiently(&self) -> io::Result<()> {
            self.flush_with_timeout(PATIENT)
        }
        /// An answer that did not arrive even in this time fails the test.
        pub(super) fn manage_patiently(&self, action: AdminAction) -> io::Result<()> {
            match self.manage_with_timeout(action, PATIENT)? {
                Managed::Saved => Ok(()),
                Managed::Unconfirmed => Err(io::ErrorKind::TimedOut.into()),
            }
        }
    }

    fn correction() -> Correction {
        Correction {
            reading: reading_key(&term().reading),
            accepted: term().value,
            rejected: Some("構成".into()),
            evidence: Evidence::Strong,
        }
    }

    #[test]
    fn a_choice_made_before_a_removal_is_not_learned_after_it() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let missing = temp.path().join("missing.hsd");
        let learning = LearningService::start(path, missing).unwrap();
        let values = || {
            learning.flush_patiently().unwrap();
            let read = |store: &Store| {
                let records = store.records();
                records
                    .map(|record| record.correction.accepted.clone())
                    .collect::<Vec<_>>()
            };
            learning.read(read).unwrap()
        };
        let choose = |made, source, value: &str| {
            let word = Word {
                value: value.into(),
                ..term()
            };
            assert!(learning.learned_since(made, source, vec![], vec![word], source));
        };
        let first = learning.moment();
        choose(first, 1, "消す語");
        choose(first, 2, "残す語");
        assert_eq!(values(), ["消す語", "残す語"]);
        let id = |value: &str| {
            let read = |store: &Store| {
                let mut records = store.records();
                records.find(|r| r.correction.accepted == value).unwrap().id
            };
            learning.read(read).unwrap()
        };
        let delete = |id| learning.manage_patiently(AdminAction::Delete(id));
        // What does not remove anything leaves every choice as it is.
        assert!(delete(u64::MAX).is_err());
        learning
            .manage_patiently(AdminAction::Block("べつ".into()))
            .unwrap();
        let second = learning.moment();
        learning
            .manage_patiently(AdminAction::Unblock("べつ".into()))
            .unwrap();
        choose(second, 3, "あとの語");
        assert_eq!(values(), ["消す語", "残す語", "あとの語"]);

        // One of them is removed while the document is not yet known to have
        // it once more. The next choice of it is another matter.
        delete(id("消す語")).unwrap();
        choose(second, 4, "消す語");
        assert_eq!(values(), ["残す語", "あとの語"]);
        choose(learning.moment(), 5, "消す語");
        assert_eq!(values(), ["残す語", "あとの語", "消す語"]);

        let third = learning.moment();
        learning.manage_patiently(AdminAction::Clear).unwrap();
        for made in [first, second, third] {
            choose(made, 6, "消す語");
        }
        assert!(values().is_empty());
        choose(learning.moment(), 7, "次の語");
        assert_eq!(values(), ["次の語"]);
    }

    #[test]
    fn an_unreadable_dictionary_stops_only_corrections() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let broken = temp.path().join("broken.hsd");
        fs::write(&broken, b"invalid").unwrap();
        let learning = LearningService::with_dictionary_fallback(
            Store::default(),
            path.clone(),
            temp.path().join("missing.hsd"),
            Some(broken),
        )
        .unwrap();
        learning.flush_patiently().unwrap();
        assert_eq!(learning.dictionary_available(), Some(false));
        for id in 1..=2 {
            assert!(learning.learned(id, vec![correction()], vec![term()], id));
        }
        learning.flush_patiently().unwrap();
        let saved = Store::load(&path).unwrap();
        assert_eq!(saved.records.len(), 1);
        assert_eq!(saved.records[&1].selection_count, 2);
        assert_eq!(learning.dictionary_available(), Some(false));
    }

    #[test]
    #[ignore = "requires the pinned IPAdic dictionary in KANADE_TEST_DICT"]
    fn a_bundled_dictionary_records_corrections_without_a_user_copy() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let user = temp.path().join("absent.hsd");
        let learning = LearningService::with_dictionary_fallback(
            Store::default(),
            path.clone(),
            user.clone(),
            Some(std::env::var_os("KANADE_TEST_DICT").unwrap().into()),
        )
        .unwrap();
        for id in 1..=2 {
            assert!(learning.corrections(id, vec![correction()], id));
        }
        learning.flush_patiently().unwrap();
        assert_eq!(learning.dictionary_available(), Some(true));
        assert!(!user.exists());
        let saved = Store::load(&path).unwrap();
        assert_eq!(saved.records.len(), 2);
        let expected = correction();
        assert!(saved.records().all(|record| record.correction == expected));
    }

    /// A service without a dictionary that saves by `save` in place of the
    /// files.
    fn worker(
        store: Store,
        save: impl FnMut(&Store, Save<'_>) -> io::Result<usize> + Send + 'static,
    ) -> LearningService {
        let open = || None::<fn(&Correction) -> Option<bool>>;
        LearningService::start_worker(store, open, None, Arc::default(), save).unwrap()
    }

    fn counting_worker(
        store: Store,
        fail_on: Option<usize>,
    ) -> (LearningService, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let service = worker(store, move |store, _| {
            let call = count.fetch_add(1, Ordering::Relaxed) + 1;
            if Some(call) == fail_on {
                return Err(io::ErrorKind::StorageFull.into());
            }
            store.encode().map(|bytes| bytes.len())
        });
        (service, calls)
    }

    #[test]
    fn a_choice_that_finds_no_room_behind_a_stalled_save_is_reported_as_lost() {
        let (release, held) = mpsc::channel::<()>();
        let learning = worker(Store::default(), move |store, _| {
            // Ends once `release` is dropped.
            let _ = held.recv();
            store.encode().map(|bytes| bytes.len())
        });
        // Dropped before the service, which waits for its thread.
        let release = release;
        let choose = |source: u64| {
            let word = Word {
                value: format!("語{source}"),
                ..term()
            };
            learning.learned(source, vec![], vec![word], source)
        };
        // One may be with the thread already.
        let taken = (1..1000).take_while(|&source| choose(source)).count();
        assert!((CHOICES..=CHOICES + 1).contains(&taken), "{taken}");
        assert!(learning.health().save_failed);
        // What the user takes back or has removed meanwhile is not lost.
        assert!(learning.undo(1));
        let delete = AdminAction::Delete(2);
        let deleted = learning.manage_with_timeout(delete, std::time::Duration::ZERO);
        assert_eq!(deleted.unwrap(), Managed::Unconfirmed);
        drop(release);
        learning.flush_patiently().unwrap();
        let values = || {
            let read = |store: &Store| {
                let values = store.records().map(|r| r.correction.accepted.clone());
                values.collect::<Vec<_>>()
            };
            learning.read(read).unwrap()
        };
        let kept: Vec<_> = (3..=taken).map(|source| format!("語{source}")).collect();
        assert_eq!(values(), kept);
        // What was handed over before the loss does not end it, and neither
        // does a change after it that leaves nothing to save. The next one
        // that is saved does.
        let lost = || learning.health().save_failed;
        // The removal came after the loss.
        assert!(!lost());
        learning.worker.state.lose();
        assert!(lost());
        assert!(learning.undo(u64::MAX));
        learning.flush_patiently().unwrap();
        assert!(lost());
        assert!(choose(1000));
        learning.flush_patiently().unwrap();
        assert_eq!(values().len(), kept.len() + 1);
        assert!(!lost());
    }

    #[test]
    fn a_loss_is_settled_only_by_a_change_that_came_after_it() {
        let (release, held) = mpsc::channel::<()>();
        let learning = worker(Store::default(), move |store, _| {
            let _ = held.recv();
            store.encode().map(|bytes| bytes.len())
        });
        // Dropped before the service, which waits for its thread.
        let release = release;
        let choose = |source| learning.learned(source, vec![], vec![term()], source);
        let saved = |count: u32| {
            let deadline = std::time::Instant::now() + PATIENT;
            let chosen = |store: &Store| store.records().map(|r| r.selection_count).sum::<u32>();
            while learning.read(chosen) != Some(count) {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        assert!(choose(1));
        learning.worker.state.lose();
        assert!(choose(2));
        learning.worker.state.lose();
        assert!(choose(3));
        for (count, lost) in [(1, true), (2, true), (3, false)] {
            release.send(()).unwrap();
            saved(count);
            // The thread notes this right after it has published the change.
            let deadline = std::time::Instant::now() + PATIENT;
            while !lost && learning.health().save_failed {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(learning.health().save_failed, lost, "{count}");
        }
    }

    #[test]
    fn shutdown_skips_a_saved_store_but_retries_after_a_failed_write() {
        let (learning, calls) = counting_worker(Store::default(), None);
        learning.flush_patiently().unwrap();
        drop(learning);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let (learning, calls) = counting_worker(Store::default(), None);
        assert!(learning.learned(1, vec![], vec![term()], 0));
        drop(learning);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let (learning, calls) = counting_worker(Store::default(), None);
        drop(learning);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let (learning, calls) = counting_worker(Store::default(), Some(2));
        learning.flush_patiently().unwrap();
        assert!(learning.flush_patiently().is_err());
        drop(learning);
        assert_eq!(calls.load(Ordering::Relaxed), 3);

        let (learning, calls) = counting_worker(Store::default(), Some(2));
        learning.flush_patiently().unwrap();
        assert!(
            learning
                .manage_patiently(AdminAction::Block(term().reading))
                .is_err()
        );
        assert_eq!(learning.read(|s| s.blocked.is_empty()), Some(true));
        drop(learning);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn missing_records_and_invalid_readings_never_save_or_retire_receipts() {
        let (learning, calls) = counting_worker(Store::default(), None);
        assert!(learning.learned(1, vec![], vec![term()], 0));
        let error = learning
            .manage_patiently(AdminAction::Delete(2))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        for reading in ["", " ", "kousei", "こうsei", "構成", &"あ".repeat(86)] {
            for action in [AdminAction::Block, AdminAction::Unblock] {
                let error = learning
                    .manage_patiently(action(reading.into()))
                    .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            }
        }
        let error = learning
            .manage_patiently(AdminAction::Unblock(term().reading))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(learning.read(|s| s.blocked.is_empty()), Some(true));
        assert_eq!(
            learning.read(|s| s.preferences("こうせい")),
            Some(vec!["校正".into()])
        );
        assert!(learning.undo(1));
        learning.flush_patiently().unwrap();
        assert_eq!(learning.read(|s| s.records.len()), Some(0));
    }

    #[test]
    fn unblocking_resumes_learning_without_restoring_old_choices() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let learning =
            LearningService::start(path.clone(), temp.path().join("absent.hsd")).unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 0));
        learning
            .manage_patiently(AdminAction::Block("ｺｳｾｲ".into()))
            .unwrap();
        learning
            .manage_patiently(AdminAction::Block("べつ".into()))
            .unwrap();
        learning.manage_patiently(AdminAction::Clear).unwrap();
        assert!(learning.learned(2, vec![], vec![term()], 0));
        learning.flush_patiently().unwrap();
        let blocked = Store::load(&path).unwrap();
        assert_eq!(
            blocked.blocked_readings(),
            &[reading_key("こうせい"), reading_key("べつ")]
        );
        assert_eq!(blocked.records().count(), 0);
        learning
            .manage_patiently(AdminAction::Unblock("こうせい".into()))
            .unwrap();
        let unblocked = Store::load(&path).unwrap();
        assert_eq!(unblocked.blocked_readings(), &[reading_key("べつ")]);
        assert_eq!(unblocked.records().count(), 0);
        assert!(learning.learned(3, vec![], vec![term()], 0));
        assert!(learning.undo(1));
        learning.flush_patiently().unwrap();
        let saved = Store::load(&path).unwrap();
        let id = saved.records().next().unwrap().id;
        assert_eq!(saved.preferences("コウセイ"), ["校正"]);
        assert_eq!(saved.records[&id].selection_count, 1);
        learning.manage_patiently(AdminAction::Delete(id)).unwrap();
        assert_eq!(Store::load(&path).unwrap().records().count(), 0);
        assert_eq!(
            learning
                .manage_patiently(AdminAction::Delete(id))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn failed_unblock_keeps_the_exclusion_until_a_successful_retry() {
        let (learning, calls) = counting_worker(Store::default(), Some(2));
        learning
            .manage_patiently(AdminAction::Block(term().reading))
            .unwrap();
        let unblock = || learning.manage_patiently(AdminAction::Unblock("コウセイ".into()));
        assert_eq!(unblock().unwrap_err().kind(), io::ErrorKind::StorageFull);
        assert_eq!(learning.read(|s| s.blocked_readings().len()), Some(1));
        assert!(learning.learned(1, vec![], vec![term()], 0));
        unblock().unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert_eq!(
            learning.read(|s| s.blocked_readings().is_empty() && s.records.is_empty()),
            Some(true)
        );
    }

    #[test]
    fn an_edit_that_is_saved_after_the_wait_is_unconfirmed_and_still_applied() {
        type Edit = (fn() -> AdminAction, fn(&Store) -> bool);
        let edits: [Edit; 4] = [
            (|| AdminAction::Delete(1), |s| s.records.is_empty()),
            (|| AdminAction::Clear, |s| s.records.is_empty()),
            (
                || AdminAction::Block(term().reading),
                |s| s.blocked.len() == 2,
            ),
            (
                || AdminAction::Unblock("べつ".into()),
                |s| s.blocked.is_empty(),
            ),
        ];
        for (edit, applied) in edits {
            let mut store = Store::default();
            store.record_selection(term(), 0).unwrap();
            store.block_reading("べつ").unwrap();
            // The disk confirms a write only when it is told to.
            let (confirm, confirmed) = mpsc::channel();
            let learning = worker(store, move |store, mode| match mode {
                Save::Flush(len) => Ok(len),
                _ => {
                    confirmed.recv().map_err(|_| io::ErrorKind::BrokenPipe)?;
                    store.encode().map(|bytes| bytes.len())
                }
            });
            // Goes before the service, whose thread would wait for it for
            // ever after a check that fails.
            let confirm = confirm;
            let wait = std::time::Duration::from_millis(20);
            let told = learning.manage_with_timeout(edit(), wait);
            assert_eq!(told.unwrap(), Managed::Unconfirmed);
            assert_eq!(learning.read(applied), Some(false));
            confirm.send(()).unwrap();
            learning.flush_patiently().unwrap();
            assert_eq!(learning.read(applied), Some(true));
            // One that is confirmed in time is in force when it is answered.
            confirm.send(()).unwrap();
            learning
                .manage_patiently(AdminAction::Block("ほか".into()))
                .unwrap();
            assert_eq!(
                learning.read(|s| s.blocked.contains(&reading_key("ほか"))),
                Some(true)
            );
        }
    }

    #[test]
    fn unknown_receipts_and_rejected_batches_do_not_write() {
        let mut store = Store::default();
        store.block_reading(&term().reading).unwrap();
        let (learning, calls) = counting_worker(store, None);
        assert!(learning.undo(1));
        assert!(learning.learned(2, vec![], vec![], 0));
        let invalid = Word {
            reading: String::new(),
            value: "語".into(),
        };
        assert!(learning.learned(3, vec![], vec![term(), invalid], 0));
        assert!(learning.undo(3));
        assert!(learning.undo(3));
        learning.flush_patiently().unwrap();
        // Only the explicit flush writes.
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(learning.read(|s| s.next_id), Some(0));
    }

    #[test]
    fn undo_refreshes_only_changed_readings_after_repeated_selections() {
        let mut store = Store::default();
        let other = Word {
            reading: "ことば".into(),
            value: "言葉".into(),
        };
        let alternate = Word {
            value: "別候補".into(),
            ..term()
        };
        store.batch(vec![term(), alternate, other.clone()], [], 0, None);
        let untouched = store.index[&reading_key(&other.reading)].clone();
        let before = store.preferences(&term().reading);
        let (learning, _) = counting_worker(store, None);
        assert!(learning.learned(1, vec![], vec![term(), term()], 1));
        learning.flush_patiently().unwrap();
        assert_eq!(
            learning.read(|s| s.preferences(&term().reading)[0].clone()),
            Some(term().value)
        );
        assert!(learning.undo(1));
        learning.flush_patiently().unwrap();
        learning
            .read(|s| {
                assert_eq!(s.preferences(&term().reading), before);
                assert!(Arc::ptr_eq(
                    &untouched,
                    &s.index[&reading_key(&other.reading)]
                ));
                assert_eq!(s.rebuilds, 0);
            })
            .unwrap();
    }

    #[test]
    fn a_failed_undo_can_be_retried_without_rebasing_other_receipts_early() {
        for order in [[1, 2], [2, 1]] {
            let (learning, calls) = counting_worker(Store::default(), Some(3));
            for source in 1..=2 {
                assert!(learning.learned(source, vec![], vec![term()], 0));
            }
            assert!(learning.undo(1)); // third save fails
            learning.flush_patiently().unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 4);
            assert_eq!(learning.read(|s| s.records[&1].selection_count), Some(2));

            assert!(learning.undo(order[0]));
            assert!(learning.undo(order[0]));
            learning.flush_patiently().unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 6);
            assert_eq!(learning.read(|s| s.records[&1].selection_count), Some(1));
            assert_eq!(
                learning.read(|s| s.records[&1].last_selected),
                Some(order[1])
            );

            assert!(learning.undo(order[1]));
            assert!(learning.undo(order[1]));
            learning.flush_patiently().unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 8);
            assert_eq!(learning.read(|s| s.records.len()), Some(0));
            assert_eq!(learning.read(|s| s.rebuilds), Some(0));
        }
    }

    #[test]
    fn a_size_rejection_saves_the_advanced_sequence_without_an_undo_receipt() {
        let mut store = Store {
            next_id: 9,
            blocked: vec![String::new()],
            ..Store::default()
        };
        let padding = MAX_STORE_BYTES - store.encode().unwrap().len() - 1;
        store.blocked[0] = "x".repeat(padding);
        let (learning, calls) = counting_worker(store, None);
        assert!(learning.learned(1, vec![], vec![term()], 0));
        assert!(learning.undo(1));
        learning.flush_patiently().unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(learning.read(|s| s.next_id), Some(10));
        assert_eq!(learning.read(|s| s.records.len()), Some(0));
    }

    #[test]
    fn a_choice_that_fits_is_kept_although_the_number_of_the_next_one_does_not() {
        let mut store = Store {
            next_id: 8,
            blocked: vec![String::new()],
            ..Store::default()
        };
        let mut target = store.clone();
        target.record_selection(term(), 0).unwrap();
        let padding = MAX_STORE_BYTES - target.encode().unwrap().len();
        store.blocked[0] = "x".repeat(padding);
        let (learning, _) = counting_worker(store, None);
        // The first takes the number 9 and all the room that is left. There
        // is none for the second, and its number has one more digit.
        let other = Word {
            value: "構成".into(),
            ..term()
        };
        assert!(learning.learned(1, vec![], vec![term(), other], 0));
        learning.flush_patiently().unwrap();
        let (count, next_id) = learning.read(|s| (s.records.len(), s.next_id)).unwrap();
        assert_eq!((count, next_id), (1, 9));
        assert!(learning.undo(1));
        learning.flush_patiently().unwrap();
        assert_eq!(learning.read(|s| s.records.len()), Some(0));
    }

    #[test]
    fn synced_batches_survive_a_torn_tail_and_can_be_extended() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let log = path.with_added_extension("journal");
        Store::default().save(&path).unwrap();
        let start =
            || LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
        let learning = start();
        for id in 1..=3 {
            assert!(learning.learned(id, vec![], vec![term(), term()], id));
        }
        drop(learning);
        let data = fs::read(&log).unwrap();
        let mut file = File::options().append(true).open(&log).unwrap();
        file.write_all(br#"{"next_id":8,"records":{"1":"#).unwrap();
        drop(file);
        let learning = start();
        assert_eq!(learning.read(|s| s.records[&1].selection_count), Some(6));
        assert!(learning.learned(4, vec![], vec![term()], 4));
        drop(learning);
        let saved = Store::load(&path).unwrap();
        assert_eq!(saved.records[&1].selection_count, 7);
        assert!(fs::read(&log).unwrap().starts_with(&data));
        // A complete invalid line is not an interrupted write.
        let mut file = File::options().append(true).open(&log).unwrap();
        file.write_all(b"{}\n").unwrap();
        assert!(Store::load(&path).is_err());
    }

    #[test]
    fn stale_journals_cannot_restore_administratively_removed_words() {
        for action in [
            AdminAction::Delete(1),
            AdminAction::Clear,
            AdminAction::Block(term().reading),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("learning.json");
            let log = path.with_added_extension("journal");
            Store::default().save(&path).unwrap();
            let learning =
                LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
            assert!(learning.learned(1, vec![], vec![term()], 1));
            learning.flush_patiently().unwrap();
            let stale = fs::read(&log).unwrap();
            learning.manage_patiently(action).unwrap();
            drop(learning);
            assert!(!log.exists());
            // Simulate termination between replacing the snapshot and unlinking the old journal.
            fs::write(&log, stale).unwrap();
            let saved = Store::load(&path).unwrap();
            assert!(saved.records.is_empty());
            assert_eq!(saved.next_id, 1);
        }
    }

    #[test]
    fn an_older_writer_can_use_the_same_sequence_without_replaying_stale_choices() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let log = path.with_added_extension("journal");
        let mut old = Store::default();
        old.record_selection(term(), 1).unwrap();
        old.save(&path).unwrap();
        let learning =
            LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 2));
        drop(learning);
        assert!(log.exists());
        // An older binary ignores the journal and does not change next_id on deletion.
        let mut old: Store = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(old.undo(1));
        fs::write(&path, old.encode().unwrap()).unwrap();
        assert!(Store::load(&path).unwrap().records.is_empty());
        let learning =
            LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 3));
        drop(learning);
        let saved = Store::load(&path).unwrap();
        assert_eq!(saved.records.len(), 1);
        assert_eq!(saved.records[&2].selection_count, 1);
    }

    #[test]
    fn a_compacted_snapshot_is_not_overwritten_by_the_previous_journal() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let log = path.with_added_extension("journal");
        let start =
            || LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
        Store::default().save(&path).unwrap();
        let learning = start();
        assert!(learning.learned(1, vec![], vec![term()], 1));
        drop(learning);

        // A full valid log without forcing thousands of individual syncs.
        let mut full = fs::read(&log).unwrap();
        assert_eq!(full.pop(), Some(b'\n'));
        full.resize(256 * 1024 - 1, b' ');
        full.push(b'\n');
        fs::write(&log, &full).unwrap();
        let learning = start();
        assert!(learning.learned(2, vec![], vec![term()], 2));
        drop(learning);
        assert!(!log.exists());
        fs::write(&log, full).unwrap();
        assert_eq!(Store::load(&path).unwrap().records[&1].selection_count, 2);
    }

    /// Puts directories where the journal and the temporary file of a
    /// snapshot are written, so that neither can be, and takes them away
    /// again when it is dropped.
    struct Unwritable([PathBuf; 2]);
    impl Unwritable {
        fn new(path: &Path) -> Self {
            let places = [
                path.with_added_extension("journal"),
                path.with_extension("next"),
            ];
            for place in &places {
                let _ = fs::remove_file(place);
                fs::create_dir(place).unwrap();
            }
            Self(places)
        }
    }
    impl Drop for Unwritable {
        fn drop(&mut self) {
            for place in &self.0 {
                let _ = fs::remove_dir(place);
            }
        }
    }

    #[test]
    fn an_undo_that_cannot_be_saved_retains_the_receipt_until_retry() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        Store::default().save(&path).unwrap();
        let learning =
            LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 1));
        learning.flush_patiently().unwrap();
        let unwritable = Unwritable::new(&path);
        assert!(learning.undo(1));
        assert!(learning.flush_patiently().is_err());
        assert_eq!(learning.read(|s| s.records.len()), Some(1));
        assert!(learning.health().save_failed);
        drop(unwritable);
        assert!(learning.undo(1));
        learning.flush_patiently().unwrap();
        assert_eq!(learning.read(|s| s.records.len()), Some(0));
        assert!(Store::load(&path).unwrap().records.is_empty());
        assert!(!learning.health().save_failed);
    }

    #[test]
    fn a_change_that_cannot_be_appended_is_saved_with_a_snapshot_in_the_same_job() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let log = path.with_added_extension("journal");
        Store::default().save(&path).unwrap();
        let learning =
            LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 1));
        learning.flush_patiently().unwrap();
        // Nothing can be appended while a directory has the journal's name.
        fs::remove_file(&log).unwrap();
        fs::create_dir(&log).unwrap();
        for source in 2..=5 {
            assert!(learning.learned(source, vec![], vec![term()], source));
        }
        assert!(learning.undo(5));
        learning.flush_patiently().unwrap();
        // Every change is published, and each was on disk before that.
        assert_eq!(learning.read(|s| s.records[&1].selection_count), Some(4));
        assert!(!learning.health().save_failed);
        assert!(!path.with_extension("next").exists());
        // Once it can be written, the journal is used again.
        fs::remove_dir(&log).unwrap();
        assert_eq!(Store::load(&path).unwrap().records[&1].selection_count, 4);
        let snapshot = fs::read(&path).unwrap();
        assert!(learning.learned(6, vec![], vec![term()], 6));
        learning.flush_patiently().unwrap();
        assert_eq!(fs::read(&path).unwrap(), snapshot);
        assert_eq!(Store::load(&path).unwrap().records[&1].selection_count, 5);
    }

    #[test]
    fn a_snapshot_that_cannot_be_written_leaves_no_temporary_file_and_is_told() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let next = path.with_extension("next");
        let learning =
            LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 1));
        learning.flush_patiently().unwrap();
        assert_eq!(learning.health(), Health::default());
        let saved = fs::read(&path).unwrap();
        // The snapshot cannot be replaced while a directory has its name:
        // the temporary file is written, and then not renamed. Some versions
        // of Windows replace an empty directory all the same.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("kept"), "").unwrap();
        for source in 2..=3 {
            assert!(learning.learned(source, vec![], vec![term()], source));
        }
        assert!(learning.flush_patiently().is_err());
        assert!(learning.manage_patiently(AdminAction::Clear).is_err());
        assert!(!next.exists());
        assert!(learning.health().save_failed);
        // What could not be saved is not published.
        assert_eq!(learning.read(|s| s.records[&1].selection_count), Some(1));
        fs::remove_dir_all(&path).unwrap();
        fs::write(&path, saved).unwrap();
        // The next change that is saved ends the report.
        assert!(learning.learned(4, vec![], vec![term()], 4));
        learning.flush_patiently().unwrap();
        assert!(!learning.health().save_failed);
        assert!(!next.exists());
        assert_eq!(Store::load(&path).unwrap().records[&1].selection_count, 2);
    }

    #[test]
    fn losing_the_snapshot_cannot_publish_an_orphaned_append() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let log = path.with_added_extension("journal");
        Store::default().save(&path).unwrap();
        let learning =
            LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 1));
        learning.flush_patiently().unwrap();
        fs::remove_file(&path).unwrap();
        assert!(learning.learned(2, vec![], vec![term()], 2));
        learning.flush_patiently().unwrap();
        // The second choice was not appended: a journal cannot be recovered
        // without the snapshot it belongs to. The same job saved it with a
        // new snapshot, and the journal went with the old one.
        assert_eq!(learning.read(|s| s.records[&1].selection_count), Some(2));
        assert!(!log.exists());
        assert_eq!(Store::load(&path).unwrap().records[&1].selection_count, 2);
    }

    fn fixture(count: usize) -> (Store, Vec<Word>) {
        let mut store = Store::default();
        let mut words = Vec::new();
        let kana = ['あ', 'い', 'う', 'え', 'お', 'か', 'き', 'く', 'け', 'こ'];
        for i in 0..count {
            let id = i as u64 + 1;
            let word = Word {
                reading: [1000, 100, 10, 1]
                    .map(|d| kana[i / d % 10])
                    .into_iter()
                    .collect(),
                value: format!("語{i}"),
            };
            store.records.insert(
                id,
                Record {
                    id,
                    correction: Correction {
                        reading: reading_key(&word.reading),
                        accepted: word.value.clone(),
                        rejected: None,
                        evidence: Evidence::Weak,
                    },
                    time: 0,
                    vocabulary: false,
                    selection_count: 1,
                    last_selected: id,
                },
            );
            words.push(word);
        }
        store.next_id = count as u64;
        store.rebuild_index();
        (store, words)
    }

    #[test]
    fn a_full_batch_still_accepts_repeats_and_undo_restores_the_previous_counts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let (base, words) = fixture(MAX_RECORDS - 1);
        let learning =
            LearningService::with_store(base, path.clone(), temp.path().join("absent.hsd"))
                .unwrap();
        let other = Word {
            reading: term().reading,
            value: "構成".into(),
        };
        for source in 1..=2 {
            assert!(learning.learned(
                source,
                vec![],
                vec![term(), other.clone(), words[0].clone(), term()],
                1
            ));
        }
        learning.flush_patiently().unwrap();
        let saved = Store::load(&path).unwrap();
        // The first new word filled the store. For the second, the oldest of
        // the choices made once gave way: not the first record, which the
        // same batch selects again, but the one after it.
        assert_eq!(saved.records.len(), MAX_RECORDS);
        assert_eq!(saved.next_id, MAX_RECORDS as u64 + 7);
        assert!(!saved.records.contains_key(&2));
        assert_eq!(saved.records[&1].selection_count, 3);
        assert_eq!(saved.records[&(MAX_RECORDS as u64)].selection_count, 4);
        assert_eq!(saved.records[&(MAX_RECORDS as u64 + 1)].selection_count, 2);
        assert_eq!(saved.preferences("こうせい"), ["校正", "構成"]);
        assert!(learning.undo(1));
        learning.flush_patiently().unwrap();
        assert_eq!(
            learning.read(|s| s.records[&(MAX_RECORDS as u64)].selection_count),
            Some(2)
        );
        assert!(learning.undo(2));
        learning.flush_patiently().unwrap();
        // Undoing takes back what the batches selected. The record that gave
        // way for want of room stays away.
        let restored = Store::load(&path).unwrap();
        assert_eq!(restored.records.len(), MAX_RECORDS - 2);
        assert!(!restored.records.contains_key(&2));
        assert_eq!(restored.records[&1].selection_count, 1);
        assert_eq!(restored.records[&1].last_selected, 1);
        assert!(restored.preferences("こうせい").is_empty());
        assert_eq!(learning.read(|s| s.records.len()), Some(MAX_RECORDS - 2));
    }

    #[test]
    #[ignore = "release measurement of synthetic learning jobs, including flush"]
    fn measure_selection_batches() {
        use std::time::Instant;
        for count in [1000, 10_000] {
            for width in [1, 8, 32] {
                let temp = tempfile::tempdir().unwrap();
                let path = temp.path().join("learning.json");
                let (base, words) = fixture(count);
                base.save(&path).unwrap();
                let learning =
                    LearningService::start(path.clone(), temp.path().join("absent.hsd")).unwrap();
                let mut samples = vec![];
                let initial = learning.read(|s| s.rebuilds).unwrap();
                for source in 1..=6 {
                    let batch = words[..width].to_vec();
                    let start = Instant::now();
                    assert!(learning.learned(source, vec![], batch, 1));
                    learning.flush_patiently().unwrap();
                    if source > 1 {
                        samples.push(start.elapsed());
                    }
                    assert_eq!(
                        learning.read(|s| s
                            .records()
                            .take(width)
                            .all(|r| u64::from(r.selection_count) == source + 1)),
                        Some(true)
                    );
                }
                samples.sort_unstable();
                let start = Instant::now();
                for source in 7..=10 {
                    assert!(learning.learned(source, vec![], words[..width].to_vec(), 1));
                }
                learning.flush_patiently().unwrap();
                let elapsed = start.elapsed();
                let rebuilds = learning.read(|s| s.rebuilds).unwrap() - initial;
                assert!(
                    Store::load(&path)
                        .unwrap()
                        .records()
                        .take(width)
                        .all(|r| r.selection_count == 11)
                );
                eprintln!(
                    "records={count} width={width} median={:?} burst4={elapsed:?} rebuilds_for_10_jobs={rebuilds}",
                    samples[2]
                );
            }
        }
    }

    #[test]
    fn a_failed_choice_save_does_not_publish_or_keep_the_increment() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("data");
        let path = folder.join("learning.json");
        let learning =
            LearningService::start(path.clone(), temp.path().join("absent.hsd")).unwrap();
        learning.learned(1, vec![], vec![term()], 0);
        learning.flush_patiently().unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, b"blocked directory").unwrap();
        let other = Word {
            reading: term().reading,
            value: "構成".into(),
        };
        assert!(learning.learned(2, vec![], vec![term(), other, term()], 0));
        assert!(learning.flush_patiently().is_err());
        assert_eq!(
            learning.read(|s| s.preferences("こうせい")),
            Some(vec!["校正".into()])
        );
        assert_eq!(
            learning.read(|s| s.records().next().unwrap().selection_count),
            Some(1)
        );
        std::fs::remove_file(&folder).unwrap();
        assert!(learning.undo(2));
        learning.flush_patiently().unwrap();
        assert_eq!(learning.read(|s| s.next_id), Some(1));
        assert_eq!(
            Store::load(&path)
                .unwrap()
                .records()
                .next()
                .unwrap()
                .selection_count,
            1
        );
    }
    fn term() -> Word {
        Word {
            reading: "こうせい".into(),
            value: "校正".into(),
        }
    }
    #[test]
    fn a_full_block_list_preserves_the_record_and_its_undo_history() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let store = Store {
            blocked: (1..4096).map(|n| format!("よみ{n}")).collect(),
            ..Store::default()
        };
        let learning =
            LearningService::with_store(store, path.clone(), temp.path().join("absent.hsd"))
                .unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 0));
        let block = |reading: &str| learning.manage_patiently(AdminAction::Block(reading.into()));
        block("さいご").unwrap();
        // 正規化後に同じ読みなら、上限に達していても再登録できる。
        block("サイゴ").unwrap();
        assert!(block("こうせい").is_err());
        assert_eq!(learning.read(|s| s.records().count()), Some(1));
        let disk = Store::load(&path).unwrap();
        assert_eq!(disk.blocked.len(), 4096);
        assert_eq!(disk.records().count(), 1);
        assert!(learning.undo(1));
        learning.flush_patiently().unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(0));
    }

    #[test]
    fn blocking_cannot_replace_a_readable_store_with_an_oversized_one() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let mut store = Store::default();
        // 同じ訂正を繰り返した記録をまとめて作り、保存上限ちょうどに調整する。
        let correction = Correction {
            reading: "こうせい".into(),
            accepted: "校正".into(),
            rejected: Some("構成".into()),
            evidence: Evidence::Strong,
        };
        let id = store.apply(correction, 0, true).unwrap();
        let record = store.records[&id].clone();
        for id in 2..=4096 {
            store.records.insert(
                id,
                Record {
                    id,
                    ..record.clone()
                },
            );
        }
        store.next_id = 4096;
        let padding = 4 * 1024 * 1024 - serde_json::to_vec(&store).unwrap().len();
        for (i, record) in store.records.values_mut().enumerate() {
            let count = padding / 4096 + usize::from(i < padding % 4096);
            record
                .correction
                .rejected
                .as_mut()
                .unwrap()
                .push_str(&"a".repeat(count));
        }
        store.save(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 4 * 1024 * 1024);
        let learning =
            LearningService::start(path.clone(), temp.path().join("absent.hsd")).unwrap();
        assert!(
            learning
                .manage_patiently(AdminAction::Block("べつ".into()))
                .is_err()
        );
        assert_eq!(learning.read(|s| s.blocked.len()), Some(0));
        learning.flush_patiently().unwrap();
        assert!(Store::load(&path).unwrap().blocked.is_empty());
    }
    #[test]
    fn choices_need_no_dictionary_and_out_of_order_undo_does_not_resurrect_them() {
        for order in [[1, 2, 3], [3, 1, 2], [2, 3, 1]] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("learning.json");
            let mut base = Store::default();
            for _ in 0..5 {
                base.record_selection(term(), 0).unwrap();
            }
            base.save(&path).unwrap();
            let learning =
                LearningService::start(path.clone(), temp.path().join("absent.hsd")).unwrap();
            for source in 1..=3 {
                assert!(learning.learned(source, vec![], vec![term()], 0));
            }
            learning.flush_patiently().unwrap();
            assert_eq!(
                learning.read(|s| s.records().next().unwrap().selection_count),
                Some(8)
            );
            for source in order {
                assert!(learning.undo(source));
            }
            learning.flush_patiently().unwrap();
            assert_eq!(
                learning.read(|s| s.records().next().unwrap().selection_count),
                Some(5)
            );
            assert_eq!(
                learning.read(|s| s.records().next().unwrap().last_selected),
                Some(5)
            );
            assert_eq!(
                Store::load(&path)
                    .unwrap()
                    .records()
                    .next()
                    .unwrap()
                    .selection_count,
                5
            );
        }
    }
    #[test]
    fn blocking_the_last_reading_preserves_other_choices_and_their_undo() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let base = Store {
            blocked: (0..MAX_BLOCKED_READINGS - 1)
                .map(|i| format!("よみ{i}"))
                .collect(),
            ..Store::default()
        };
        base.save(&path).unwrap();
        let learning =
            LearningService::start(path.clone(), temp.path().join("absent.hsd")).unwrap();
        let other = Word {
            reading: "せんたく".into(),
            value: "選択".into(),
        };
        assert!(learning.learned(1, vec![], vec![term(), other], 0));
        learning
            .manage_patiently(AdminAction::Block("こうせい".into()))
            .unwrap();
        learning
            .manage_patiently(AdminAction::Block("ｺｳｾｲ".into()))
            .unwrap();
        let error = learning
            .manage_patiently(AdminAction::Block("せんたく".into()))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(
            learning.read(|s| s.preferences("せんたく")),
            Some(vec!["選択".into()])
        );

        let mut saved = Store::load(&path).unwrap();
        assert_eq!(saved.records().count(), 1);
        assert_eq!(saved.preferences("せんたく"), ["選択"]);
        assert!(saved.record_selection(term(), 0).is_none());

        assert!(learning.undo(1));
        learning.flush_patiently().unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(0));
    }
    #[test]
    fn administration_does_not_allow_an_old_receipt_to_restore_erased_learning() {
        let temp = tempfile::tempdir().unwrap();
        let learning = LearningService::start(
            temp.path().join("learning.json"),
            temp.path().join("absent.hsd"),
        )
        .unwrap();
        for source in 1..=2 {
            assert!(learning.learned(source, vec![], vec![term()], 0));
        }
        learning.manage_patiently(AdminAction::Clear).unwrap();
        learning.undo(2);
        learning.undo(1);
        learning.flush_patiently().unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(0));
        learning.learned(3, vec![], vec![term()], 0);
        learning
            .manage_patiently(AdminAction::Block("こうせい".into()))
            .unwrap();
        learning.undo(3);
        learning.learned(4, vec![], vec![term()], 0);
        learning.flush_patiently().unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(0));
    }
    #[test]
    fn failed_save_retains_the_published_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("data");
        let path = folder.join("learning.json");
        let mut store = Store::default();
        store
            .apply(
                Correction {
                    reading: "こうせい".into(),
                    accepted: "校正".into(),
                    rejected: Some("構成".into()),
                    evidence: Evidence::Strong,
                },
                0,
                true,
            )
            .unwrap();
        store.save(&path).unwrap();
        let learning = LearningService::start(path, temp.path().join("absent.hsd")).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, b"blocked directory").unwrap();
        assert!(learning.manage_patiently(AdminAction::Clear).is_err());
        assert_eq!(learning.read(|s| s.records().count()), Some(1));
        assert_eq!(
            learning.read(|s| s.preferred("こうせい", &["校正".into()])),
            Some(Some("校正".into()))
        );
        drop(learning);
    }
    #[test]
    fn blocking_a_reading_must_leave_a_reloadable_store() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let mut store = Store::default();
        store.record_selection(term(), 0).unwrap();
        // Reserve exactly enough space for one more normalized reading.
        store.blocked = vec![String::new(), reading_key("あ")];
        let padding = MAX_STORE_BYTES - serde_json::to_vec(&store).unwrap().len();
        store.blocked = vec!["x".repeat(padding)];
        store.save(&path).unwrap();
        let original = fs::read(&path).unwrap();
        let learning =
            LearningService::start(path.clone(), temp.path().join("absent.hsd")).unwrap();

        let error = learning
            .manage_patiently(AdminAction::Block("ああ".into()))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(fs::read(&path).unwrap() == original);
        assert_eq!(Store::load(&path).unwrap().blocked.len(), 1);
        assert_eq!(learning.read(|s| s.blocked == store.blocked), Some(true));

        learning
            .manage_patiently(AdminAction::Block("あ".into()))
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_STORE_BYTES as u64);
        let loaded = Store::load(&path).unwrap();
        assert_eq!(loaded.blocked[1], reading_key("あ"));
        assert_eq!(loaded.preferences("こうせい"), ["校正"]);
    }

    #[test]
    fn a_journal_with_a_field_of_a_newer_version_stops_learning_and_is_left_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let log = path.with_added_extension("journal");
        let start = || LearningService::start(path.clone(), temp.path().join("missing.hsd"));
        Store::default().save(&path).unwrap();
        let learning = start().unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 1));
        drop(learning);
        let snapshot = fs::read(&path).unwrap();
        let journal = fs::read_to_string(&log).unwrap();
        let (header, jobs) = journal.split_once('\n').unwrap();
        assert_eq!(Store::load(&path).unwrap().records.len(), 1);
        // The line as a version that knows one more field writes it.
        let newer = |line: &str| line.replacen('{', "{\"future_counter\":7,", 1);
        for written in [
            format!("{}\n{jobs}", newer(header)),
            format!("{header}\n{}", newer(jobs)),
        ] {
            fs::write(&log, &written).unwrap();
            assert!(matches!(start(), Err(e) if e.kind() == io::ErrorKind::InvalidData));
            assert_eq!(fs::read(&path).unwrap(), snapshot);
            assert_eq!(fs::read_to_string(&log).unwrap(), written);
        }
    }
}
