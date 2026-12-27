use super::*;
use std::sync::{
    Arc, RwLock,
    mpsc::{self, SyncSender},
};
enum Job {
    Manage(AdminAction, SyncSender<io::Result<()>>),
    Learned(u64, Vec<Correction>, Vec<Word>, u64),
    Undo(u64),
    Flush(SyncSender<io::Result<()>>),
}
fn publish(shared: &RwLock<Store>, store: &Store) {
    let next = store.clone();
    if let Ok(mut current) = shared.write() {
        let previous = std::mem::replace(&mut *current, next);
        drop(current);
        drop(previous);
    }
}
#[derive(Clone)]
pub struct LearningService {
    worker: Arc<Worker>,
}
struct Worker {
    tx: Option<SyncSender<Job>>,
    snapshot: Arc<RwLock<Store>>,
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
        let snapshot = Arc::new(RwLock::new(store.clone()));
        let shared = snapshot.clone();
        let (tx, rx) = mpsc::sync_channel::<Job>(64);
        let thread = std::thread::Builder::new()
            .name("kanade-learning".into())
            .spawn(move || {
                let mut store = store;
                let mut analyzer = None;
                let mut saved_len = None;
                let mut source_ids = BTreeMap::<u64, Vec<Change>>::new();
                while let Ok(job) = rx.recv() {
                    let previous = store.clone();
                    let previous_sources = source_ids.clone();
                    match job {
                        Job::Manage(action, reply) => {
                            let mut removed = std::collections::BTreeSet::new();
                            match action {
                                AdminAction::Delete(id) => {
                                    removed.insert(id);
                                    store.undo(id);
                                }
                                AdminAction::Clear => {
                                    store.clear();
                                    source_ids.clear();
                                }
                                AdminAction::Block(reading) => {
                                    let key = reading_key(&reading);
                                    removed.extend(
                                        store
                                            .records()
                                            .filter(|r| r.correction.reading == key)
                                            .map(|r| r.id),
                                    );
                                    if let Err(error) = store.block_reading(&reading) {
                                        let _ = reply.send(Err(error));
                                        continue;
                                    }
                                }
                            }
                            source_ids.retain(|_, changes| {
                                changes.retain(|change| {
                                    !removed.contains(&match change {
                                        Change::Correction(id) => *id,
                                        Change::Selection(undo) => undo.id,
                                    })
                                });
                                !changes.is_empty()
                            });
                            let result =
                                store.save_with_len(&path).map(|len| saved_len = Some(len));
                            if result.is_ok() {
                                publish(&shared, &store);
                            } else {
                                store = previous;
                                source_ids = previous_sources;
                            }
                            let _ = reply.send(result);
                            continue;
                        }
                        Job::Learned(source, corrections, selections, time) => {
                            if !corrections.is_empty() && analyzer.is_none() {
                                analyzer = Analyzer::load(&dict).ok();
                            }
                            let corrections = corrections.into_iter().filter_map(|correction| {
                                let vocabulary = classify(analyzer.as_mut()?, &correction)?;
                                Some((correction, vocabulary))
                            });
                            let ids = store.learn(selections, corrections, time, saved_len);
                            if !ids.is_empty() {
                                source_ids.insert(source, ids);
                                while source_ids.len() > 1024 {
                                    source_ids.pop_first();
                                }
                            }
                        }
                        Job::Undo(source) => {
                            if let Some(ids) = source_ids.remove(&source) {
                                for change in ids.into_iter().rev() {
                                    match change {
                                        Change::Correction(id) => {
                                            store.records.remove(&id);
                                        }
                                        Change::Selection(undo) => {
                                            for changes in source_ids.values_mut() {
                                                for change in changes {
                                                    if let Change::Selection(later) = change {
                                                        later.forget(&undo);
                                                    }
                                                }
                                            }
                                            store.undo_selection(undo);
                                        }
                                    }
                                }
                                store.rebuild_index();
                            }
                        }
                        Job::Flush(reply) => {
                            let _ = reply.send(store.save(&path));
                            continue;
                        }
                    }
                    // ディスク操作と形態素解析はキー処理のスレッドから切り離す。
                    if let Ok(len) = store.save_with_len(&path) {
                        saved_len = Some(len);
                        publish(&shared, &store);
                    } else {
                        store = previous;
                        source_ids = previous_sources;
                    }
                }
                let _ = store.save(&path);
            })?;
        Ok(Self {
            worker: Arc::new(Worker {
                tx: Some(tx),
                snapshot,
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
}

#[cfg(test)]
mod tests {
    use super::*;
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
