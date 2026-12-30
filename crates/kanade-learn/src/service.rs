use super::*;
use kanade_ipc::diagnostics::{Event, record};
use std::sync::{
    Arc, OnceLock, RwLock,
    mpsc::{self, SyncSender},
};
enum Job {
    Manage(AdminAction, SyncSender<io::Result<()>>),
    Learned(u64, Vec<Correction>, Vec<Word>, u64),
    Undo(u64),
    Flush(SyncSender<io::Result<()>>),
}
enum Save<'a> {
    Checkpoint,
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
#[derive(Clone)]
pub struct LearningService {
    worker: Arc<Worker>,
}
struct Worker {
    tx: Option<SyncSender<Job>>,
    snapshot: Arc<RwLock<Store>>,
    dictionary_available: Arc<OnceLock<bool>>,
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
        mut store: Store,
        path: PathBuf,
        dict: PathBuf,
        bundled: Option<PathBuf>,
    ) -> io::Result<Self> {
        let mut journal = store.journal.take().filter(|j| j.path == path);
        let saved_len = journal.as_ref().map(|j| j.len);
        Self::start_worker(store, dict, bundled, saved_len, move |store, mode| {
            match mode {
                Save::Checkpoint => {
                    let next = Journal::checkpoint(store, &path)?;
                    Ok(journal.insert(next).len)
                }
                Save::Append(delta, len) => {
                    let writer = journal.as_mut().ok_or(io::ErrorKind::InvalidData)?;
                    writer.append(store, delta, len)?;
                    Ok(writer.len)
                }
                // Each preceding append or replacement has already been synced.
                Save::Flush(len) => Ok(len),
            }
        })
    }
    /// 学習スレッドが辞書を開いている間は `None`。
    pub fn dictionary_available(&self) -> Option<bool> {
        self.worker.dictionary_available.get().copied()
    }
    fn start_worker(
        store: Store,
        dict: PathBuf,
        bundled: Option<PathBuf>,
        mut saved_len: Option<usize>,
        mut save: impl FnMut(&Store, Save<'_>) -> io::Result<usize> + Send + 'static,
    ) -> io::Result<Self> {
        let snapshot = Arc::new(RwLock::new(store.clone()));
        let shared = snapshot.clone();
        let dictionary_available = Arc::new(OnceLock::new());
        let available = dictionary_available.clone();
        let (tx, rx) = mpsc::sync_channel::<Job>(64);
        let thread = std::thread::Builder::new()
            .name("kanade-learning".into())
            .spawn(move || {
                let mut store = store;
                // 入力や設定の要求を待たせず、起動ごとに一度だけ調べる。
                let mut analyzer = Analyzer::load(dict)
                    .ok()
                    .or_else(|| Analyzer::load(bundled?).ok());
                if analyzer.is_none() {
                    record(Event::CorrectionDictionaryUnreadable);
                }
                let _ = available.set(analyzer.is_some());
                let mut source_ids = BTreeMap::<u64, Vec<Change>>::new();
                while let Ok(job) = rx.recv() {
                    let mut persist = |store: &mut Store,
                                       changes: Option<&[Change]>,
                                       saved_len: &mut Option<usize>|
                     -> io::Result<()> {
                        let delta = changes.map(|ids| Delta::new(store, ids));
                        let result = match (&delta, *saved_len) {
                            (Some(delta), Some(len)) => {
                                let len = {
                                    let previous = shared.read().unwrap_or_else(|e| e.into_inner());
                                    delta.encoded_len(&previous, len)
                                };
                                len.and_then(|n| save(store, Save::Append(delta, n)))
                            }
                            _ => save(store, Save::Checkpoint),
                        };
                        // Only a failed save needs a full copy for rollback.
                        // Force a snapshot on retry, including flush or shutdown.
                        *saved_len = result.as_ref().ok().copied();
                        result.inspect_err(|_| {
                            *store = shared.read().unwrap_or_else(|e| e.into_inner()).clone();
                        })?;
                        if let Some(delta) = delta {
                            publish_delta(&shared, store, delta);
                        } else {
                            publish(&shared, store);
                        }
                        Ok(())
                    };
                    match job {
                        Job::Manage(action, reply) => {
                            if let Err(error) = action
                                .apply(&mut store)
                                .and_then(|()| persist(&mut store, None, &mut saved_len))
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
                            let _ = reply.send(Ok(()));
                        }
                        Job::Learned(source, corrections, selections, time) => {
                            let corrections = corrections.into_iter().filter_map(|correction| {
                                let vocabulary = classify(analyzer.as_mut()?, &correction)?;
                                Some((correction, vocabulary))
                            });
                            let previous_id = store.next_id;
                            let ids = store.learn(selections, corrections, time, saved_len);
                            // A size rejection may still advance the sequence.
                            if ids.is_empty() && store.next_id == previous_id {
                                continue;
                            }
                            if persist(&mut store, Some(&ids), &mut saved_len).is_ok()
                                && !ids.is_empty()
                            {
                                source_ids.insert(source, ids);
                                while source_ids.len() > 1024 {
                                    source_ids.pop_first();
                                }
                            }
                        }
                        Job::Undo(source) => {
                            let Some(ids) = source_ids.remove(&source) else {
                                continue;
                            };
                            let mut touched = std::collections::BTreeSet::new();
                            for change in ids.iter().rev() {
                                let id = change.id();
                                if let Some(record) = store.records.get(&id) {
                                    touched.insert(reading_key(&record.correction.reading));
                                }
                                match change {
                                    Change::Correction(id) => {
                                        store.records.remove(id);
                                    }
                                    Change::Selection(undo) => store.undo_selection(undo),
                                }
                            }
                            for key in touched {
                                store.refresh_after_removal(&key);
                            }
                            if persist(&mut store, Some(&ids), &mut saved_len).is_err() {
                                source_ids.insert(source, ids);
                                continue;
                            }
                            // Rebase later receipts only once the undo is durable.
                            for change in ids.into_iter().rev() {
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
                            let result =
                                save(&store, saved_len.map_or(Save::Checkpoint, Save::Flush));
                            saved_len = result.as_ref().ok().copied();
                            let _ = reply.send(result.map(|_| ()));
                        }
                    }
                }
                if saved_len.is_none() {
                    let _ = save(&store, Save::Checkpoint);
                }
            })?;
        Ok(Self {
            worker: Arc::new(Worker {
                tx: Some(tx),
                snapshot,
                dictionary_available,
                thread: Some(thread),
            }),
        })
    }
    pub fn read<T>(&self, f: impl FnOnce(&Store) -> T) -> Option<T> {
        self.worker.snapshot.try_read().ok().map(|s| f(&s))
    }
    pub fn manage(&self, action: AdminAction) -> io::Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.worker
            .tx
            .as_ref()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .try_send(Job::Manage(action, tx))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .map_err(|_| io::ErrorKind::TimedOut)?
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
        self.worker.tx.as_ref().is_some_and(|tx| {
            tx.try_send(Job::Learned(source, corrections, selections, time))
                .is_ok()
        })
    }
    pub fn undo(&self, source: u64) -> bool {
        self.worker
            .tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(Job::Undo(source)).is_ok())
    }
    pub fn flush(&self) -> io::Result<()> {
        self.flush_with_timeout(std::time::Duration::from_secs(5))
    }
    fn flush_with_timeout(&self, timeout: std::time::Duration) -> io::Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.worker
            .tx
            .as_ref()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .try_send(Job::Flush(tx))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        rx.recv_timeout(timeout)
            .map_err(|_| io::ErrorKind::TimedOut)?
    }
}
pub enum AdminAction {
    Delete(u64),
    Clear,
    Block(String),
    Unblock(String),
}
impl AdminAction {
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
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn correction() -> Correction {
        Correction {
            reading: reading_key(&term().reading),
            accepted: term().value,
            rejected: Some("構成".into()),
            evidence: Evidence::Strong,
        }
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
        learning.flush().unwrap();
        assert_eq!(learning.dictionary_available(), Some(false));
        for id in 1..=2 {
            assert!(learning.learned(id, vec![correction()], vec![term()], id));
        }
        learning.flush().unwrap();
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
        learning.flush().unwrap();
        assert_eq!(learning.dictionary_available(), Some(true));
        assert!(!user.exists());
        let saved = Store::load(&path).unwrap();
        assert_eq!(saved.records.len(), 2);
        let expected = correction();
        assert!(saved.records().all(|record| record.correction == expected));
    }

    fn counting_worker(
        store: Store,
        fail_on: Option<usize>,
    ) -> (LearningService, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let service =
            LearningService::start_worker(store, PathBuf::new(), None, None, move |store, _| {
                let call = count.fetch_add(1, Ordering::Relaxed) + 1;
                if Some(call) == fail_on {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                store.encode().map(|bytes| bytes.len())
            })
            .unwrap();
        (service, calls)
    }

    #[test]
    fn shutdown_skips_a_saved_store_but_retries_after_a_failed_write() {
        let (learning, calls) = counting_worker(Store::default(), None);
        learning.flush().unwrap();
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
        learning.flush().unwrap();
        assert!(learning.flush().is_err());
        drop(learning);
        assert_eq!(calls.load(Ordering::Relaxed), 3);

        let (learning, calls) = counting_worker(Store::default(), Some(2));
        learning.flush().unwrap();
        assert!(learning.manage(AdminAction::Block(term().reading)).is_err());
        assert_eq!(learning.read(|s| s.blocked.is_empty()), Some(true));
        drop(learning);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn missing_records_and_invalid_readings_never_save_or_retire_receipts() {
        let (learning, calls) = counting_worker(Store::default(), None);
        assert!(learning.learned(1, vec![], vec![term()], 0));
        let error = learning.manage(AdminAction::Delete(2)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        for reading in ["", " ", "kousei", "こうsei", "構成", &"あ".repeat(86)] {
            for action in [AdminAction::Block, AdminAction::Unblock] {
                let error = learning.manage(action(reading.into())).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            }
        }
        let error = learning
            .manage(AdminAction::Unblock(term().reading))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(learning.read(|s| s.blocked.is_empty()), Some(true));
        assert_eq!(
            learning.read(|s| s.preferences("こうせい")),
            Some(vec!["校正".into()])
        );
        assert!(learning.undo(1));
        learning.flush().unwrap();
        assert_eq!(learning.read(|s| s.records.len()), Some(0));
    }

    #[test]
    fn unblocking_resumes_learning_without_restoring_old_choices() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let learning =
            LearningService::start(path.clone(), temp.path().join("absent.hsd")).unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 0));
        learning.manage(AdminAction::Block("ｺｳｾｲ".into())).unwrap();
        learning.manage(AdminAction::Block("べつ".into())).unwrap();
        learning.manage(AdminAction::Clear).unwrap();
        assert!(learning.learned(2, vec![], vec![term()], 0));
        learning.flush().unwrap();
        let blocked = Store::load(&path).unwrap();
        assert_eq!(
            blocked.blocked_readings(),
            &[reading_key("こうせい"), reading_key("べつ")]
        );
        assert_eq!(blocked.records().count(), 0);
        learning
            .manage(AdminAction::Unblock("こうせい".into()))
            .unwrap();
        let unblocked = Store::load(&path).unwrap();
        assert_eq!(unblocked.blocked_readings(), &[reading_key("べつ")]);
        assert_eq!(unblocked.records().count(), 0);
        assert!(learning.learned(3, vec![], vec![term()], 0));
        assert!(learning.undo(1));
        learning.flush().unwrap();
        let saved = Store::load(&path).unwrap();
        let id = saved.records().next().unwrap().id;
        assert_eq!(saved.preferences("コウセイ"), ["校正"]);
        assert_eq!(saved.records[&id].selection_count, 1);
        learning.manage(AdminAction::Delete(id)).unwrap();
        assert_eq!(Store::load(&path).unwrap().records().count(), 0);
        assert_eq!(
            learning.manage(AdminAction::Delete(id)).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn failed_unblock_keeps_the_exclusion_until_a_successful_retry() {
        let (learning, calls) = counting_worker(Store::default(), Some(2));
        learning.manage(AdminAction::Block(term().reading)).unwrap();
        let unblock = || learning.manage(AdminAction::Unblock("コウセイ".into()));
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
        learning.flush().unwrap();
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
        store.learn(vec![term(), alternate, other.clone()], [], 0, None);
        let untouched = store.index[&reading_key(&other.reading)].clone();
        let before = store.preferences(&term().reading);
        let (learning, _) = counting_worker(store, None);
        assert!(learning.learned(1, vec![], vec![term(), term()], 1));
        learning.flush().unwrap();
        assert_eq!(
            learning.read(|s| s.preferences(&term().reading)[0].clone()),
            Some(term().value)
        );
        assert!(learning.undo(1));
        learning.flush().unwrap();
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
            learning.flush().unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 4);
            assert_eq!(learning.read(|s| s.records[&1].selection_count), Some(2));

            assert!(learning.undo(order[0]));
            assert!(learning.undo(order[0]));
            learning.flush().unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 6);
            assert_eq!(learning.read(|s| s.records[&1].selection_count), Some(1));
            assert_eq!(
                learning.read(|s| s.records[&1].last_selected),
                Some(order[1])
            );

            assert!(learning.undo(order[1]));
            assert!(learning.undo(order[1]));
            learning.flush().unwrap();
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
        learning.flush().unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(learning.read(|s| s.next_id), Some(10));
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
            learning.flush().unwrap();
            let stale = fs::read(&log).unwrap();
            learning.manage(action).unwrap();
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

    #[test]
    fn a_failed_journal_undo_retains_the_receipt_until_retry() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let log = path.with_added_extension("journal");
        Store::default().save(&path).unwrap();
        let learning =
            LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 1));
        learning.flush().unwrap();
        fs::remove_file(&log).unwrap();
        fs::create_dir(&log).unwrap();
        assert!(learning.undo(1));
        learning.flush().unwrap();
        assert_eq!(learning.read(|s| s.records.len()), Some(1));
        fs::remove_dir(&log).unwrap();
        assert!(learning.undo(1));
        learning.flush().unwrap();
        assert_eq!(learning.read(|s| s.records.len()), Some(0));
        assert!(Store::load(&path).unwrap().records.is_empty());
    }

    #[test]
    fn losing_the_snapshot_cannot_publish_an_orphaned_append() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        Store::default().save(&path).unwrap();
        let learning =
            LearningService::start(path.clone(), temp.path().join("missing.hsd")).unwrap();
        assert!(learning.learned(1, vec![], vec![term()], 1));
        learning.flush().unwrap();
        fs::remove_file(&path).unwrap();
        assert!(learning.learned(2, vec![], vec![term()], 2));
        // Flush repairs the snapshot from the last published state.
        learning.flush().unwrap();
        assert_eq!(learning.read(|s| s.records[&1].selection_count), Some(1));
        assert_eq!(Store::load(&path).unwrap().records[&1].selection_count, 1);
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
        // Large debug fixtures can exceed the client deadline on loaded CI hosts.
        let wait = std::time::Duration::from_secs(60);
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
        learning.flush_with_timeout(wait).unwrap();
        let saved = Store::load(&path).unwrap();
        assert_eq!(saved.records.len(), MAX_RECORDS);
        assert_eq!(saved.next_id, MAX_RECORDS as u64 + 5);
        assert_eq!(saved.records[&1].selection_count, 3);
        assert_eq!(saved.records[&(MAX_RECORDS as u64)].selection_count, 4);
        assert_eq!(saved.preferences("こうせい"), ["校正"]);
        assert!(learning.undo(1));
        learning.flush_with_timeout(wait).unwrap();
        assert_eq!(
            learning.read(|s| s.records[&(MAX_RECORDS as u64)].selection_count),
            Some(2)
        );
        assert!(learning.undo(2));
        learning.flush_with_timeout(wait).unwrap();
        let restored = Store::load(&path).unwrap();
        assert_eq!(restored.records.len(), MAX_RECORDS - 1);
        assert_eq!(restored.records[&1].selection_count, 1);
        assert_eq!(restored.records[&1].last_selected, 1);
        assert!(restored.preferences("こうせい").is_empty());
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
                    learning.flush().unwrap();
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
                learning.flush().unwrap();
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
        learning.flush().unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, b"blocked directory").unwrap();
        let other = Word {
            reading: term().reading,
            value: "構成".into(),
        };
        assert!(learning.learned(2, vec![], vec![term(), other, term()], 0));
        assert!(learning.flush().is_err());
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
        learning.flush().unwrap();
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
        let block = |reading: &str| learning.manage(AdminAction::Block(reading.into()));
        block("さいご").unwrap();
        // 正規化後に同じ読みなら、上限に達していても再登録できる。
        block("サイゴ").unwrap();
        assert!(block("こうせい").is_err());
        assert_eq!(learning.read(|s| s.records().count()), Some(1));
        let disk = Store::load(&path).unwrap();
        assert_eq!(disk.blocked.len(), 4096);
        assert_eq!(disk.records().count(), 1);
        assert!(learning.undo(1));
        learning.flush().unwrap();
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
        assert!(learning.manage(AdminAction::Block("べつ".into())).is_err());
        assert_eq!(learning.read(|s| s.blocked.len()), Some(0));
        learning.flush().unwrap();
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
            learning.flush().unwrap();
            assert_eq!(
                learning.read(|s| s.records().next().unwrap().selection_count),
                Some(8)
            );
            for source in order {
                assert!(learning.undo(source));
            }
            learning.flush().unwrap();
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
            .manage(AdminAction::Block("こうせい".into()))
            .unwrap();
        learning.manage(AdminAction::Block("ｺｳｾｲ".into())).unwrap();
        let error = learning
            .manage(AdminAction::Block("せんたく".into()))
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
        learning.flush().unwrap();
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
        learning.manage(AdminAction::Clear).unwrap();
        learning.undo(2);
        learning.undo(1);
        learning.flush().unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(0));
        learning.learned(3, vec![], vec![term()], 0);
        learning
            .manage(AdminAction::Block("こうせい".into()))
            .unwrap();
        learning.undo(3);
        learning.learned(4, vec![], vec![term()], 0);
        learning.flush().unwrap();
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
        assert!(learning.manage(AdminAction::Clear).is_err());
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
            .manage(AdminAction::Block("ああ".into()))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(fs::read(&path).unwrap() == original);
        assert_eq!(Store::load(&path).unwrap().blocked.len(), 1);
        assert_eq!(learning.read(|s| s.blocked == store.blocked), Some(true));

        learning.manage(AdminAction::Block("あ".into())).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_STORE_BYTES as u64);
        let loaded = Store::load(&path).unwrap();
        assert_eq!(loaded.blocked[1], reading_key("あ"));
        assert_eq!(loaded.preferences("こうせい"), ["校正"]);
    }
}
