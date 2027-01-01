// SPDX-License-Identifier: MIT
//! Random sequences of what a user does, in stores so small that they are
//! full most of the time. A model decides everything the plain way: it looks
//! at all records for every step, and it keeps every time a choice was made,
//! so that an undo only has to leave out what was taken back.
use super::*;
use std::{collections::BTreeSet, sync::Mutex};

/// SplitMix64. A sequence that fails is named by its seed.
struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }
    fn of<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len() as u64) as usize]
    }
    /// The clock of a session starts over, so that a later time can have far
    /// fewer digits than an earlier one.
    fn time(&mut self) -> u64 {
        let digits = self.of(&[1, 1, 6, 14]);
        self.below(10u64.pow(digits))
    }
}

/// One time a choice was made, and by which batch.
#[derive(Clone)]
struct Made {
    source: u64,
    version: u64,
    time: u64,
}
#[derive(Clone)]
struct Entry {
    /// What the record was when the engine started.
    before: Option<Record>,
    correction: Correction,
    vocabulary: bool,
    choice: bool,
    /// Every time since then. A correction is made once.
    made: Vec<Made>,
}
impl Entry {
    fn record(&self, id: u64) -> Record {
        let before = self.before.as_ref();
        let last = self.made.last();
        let count = before.map_or(0, |r| r.selection_count) + self.made.len() as u32;
        Record {
            id,
            correction: self.correction.clone(),
            time: last.map_or_else(|| before.unwrap().time, |made| made.time),
            vocabulary: self.vocabulary,
            selection_count: if self.choice { count } else { 0 },
            last_selected: match last {
                _ if !self.choice => 0,
                Some(made) => made.version,
                None => before.unwrap().last_selected,
            },
        }
    }
}

#[derive(Clone)]
struct Model {
    entries: BTreeMap<u64, Entry>,
    next_id: u64,
    blocked: Vec<String>,
    /// The batches that can still be undone.
    undoable: BTreeSet<u64>,
    limits: Limits,
}
impl Model {
    fn new(limits: Limits) -> Self {
        Self {
            entries: BTreeMap::new(),
            next_id: 0,
            blocked: vec![],
            undoable: BTreeSet::new(),
            limits,
        }
    }
    /// The store with this content, still without its index.
    fn store(&self) -> Store {
        let records = self.entries.iter().map(|(&id, e)| (id, e.record(id)));
        Store {
            records: records.collect(),
            next_id: self.next_id,
            blocked: self.blocked.clone(),
            limits: self.limits,
            ..Store::default()
        }
    }
    fn full(&self) -> bool {
        self.entries.len() > self.limits.records || self.store().encode().is_err()
    }
    /// The record that matters least among those that neither the batch nor
    /// an undo needs.
    fn least(&self, own: &BTreeSet<u64>) -> Option<u64> {
        let records = self.store().records;
        let free = self.entries.iter().filter(|(id, entry)| {
            !own.contains(id) && !entry.made.iter().any(|m| self.undoable.contains(&m.source))
        });
        free.map(|(&id, _)| {
            let record = &records[&id];
            let made_again = records.values().any(|other| {
                other.id > id
                    && other.selection_count == 0
                    && other.vocabulary == record.vocabulary
                    && other.correction == record.correction
            });
            if record.selection_count > 0 {
                (1, record.selection_count, record.last_selected, id)
            } else if made_again {
                (0, 0, 0, id)
            } else if record.vocabulary || record.correction.evidence == Evidence::Strong {
                (3, 0, 0, id)
            } else {
                (2, 0, 0, id)
            }
        })
        .min()
        .map(|(.., id)| id)
    }
    /// Does what `step` does unless the store cannot take it then, even
    /// without every record that may go.
    fn attempt(&mut self, own: &BTreeSet<u64>, step: impl FnOnce(&mut Self)) -> bool {
        let before = self.clone();
        step(self);
        while self.full() {
            let Some(id) = self.least(own) else {
                *self = before;
                return false;
            };
            self.entries.remove(&id);
        }
        true
    }
    /// What the store could not take has used up its number too, except for
    /// one that is itself too long for the store.
    fn leave_number(&mut self, number: u64) {
        if self.full() {
            self.next_id = number - 1;
        }
    }
    fn learn(
        &mut self,
        source: u64,
        corrections: &[Correction],
        selections: &[Word],
        time: u64,
        classify: impl Fn(&Correction) -> Option<bool>,
    ) {
        let key = |word: &Word| (reading_key(&word.reading), word.value.clone());
        let find = |model: &Self, (reading, value): &(String, String)| {
            let mut entries = model.entries.iter();
            let same = |c: &Correction| c.reading == *reading && c.accepted == *value;
            entries
                .find(|(_, entry)| entry.choice && same(&entry.correction))
                .map(|(&id, _)| id)
        };
        let words: Vec<_> = selections
            .iter()
            .map(key)
            .filter(|(reading, value)| {
                valid_selection(reading, value) && !self.blocked.contains(reading)
            })
            .collect();
        let mut own: BTreeSet<u64> = words.iter().filter_map(|w| find(self, w)).collect();
        let mut changed = false;
        for word in words {
            let version = self.next_id + 1;
            self.next_id = version;
            let found = find(self, &word);
            let id = found.unwrap_or(version);
            own.insert(id);
            let made = Made {
                source,
                version,
                time,
            };
            let learned = self.attempt(&own, |model| {
                let entry = model.entries.entry(id).or_insert_with(|| Entry {
                    before: None,
                    correction: Correction {
                        reading: word.0,
                        accepted: word.1,
                        rejected: None,
                        evidence: Evidence::Weak,
                    },
                    vocabulary: false,
                    choice: true,
                    made: vec![],
                });
                entry.made.push(made);
            });
            changed |= learned;
            if !learned && found.is_none() {
                own.remove(&id);
            }
            self.leave_number(version);
        }
        for correction in corrections {
            let Some(vocabulary) = classify(correction) else {
                continue;
            };
            let mut correction = correction.clone();
            correction.reading = reading_key(&correction.reading);
            if self.blocked.contains(&correction.reading) {
                continue;
            }
            let id = self.next_id + 1;
            self.next_id = id;
            own.insert(id);
            let learned = self.attempt(&own, |model| {
                let made = Made {
                    source,
                    version: 0,
                    time,
                };
                let entry = Entry {
                    before: None,
                    correction,
                    vocabulary,
                    choice: false,
                    made: vec![made],
                };
                model.entries.insert(id, entry);
            });
            changed |= learned;
            if !learned {
                own.remove(&id);
            }
            self.leave_number(id);
        }
        if changed {
            self.undoable.insert(source);
        }
        while self.undoable.len() > self.limits.receipts {
            self.undoable.pop_first();
        }
    }
    fn undo(&mut self, source: u64) {
        if !self.undoable.contains(&source) {
            return;
        }
        let by = |entry: &Entry| entry.made.iter().any(|made| made.source == source);
        let entries = self.entries.iter().filter(|(_, entry)| by(entry));
        let own = entries.map(|(&id, _)| id).collect();
        self.attempt(&own, |model| {
            model.undoable.remove(&source);
            for entry in model.entries.values_mut() {
                entry.made.retain(|made| made.source != source);
            }
            let left = |entry: &Entry| entry.before.is_some() || !entry.made.is_empty();
            model.entries.retain(|_, entry| left(entry));
        });
    }
    /// Whether the request is carried out.
    fn manage(&mut self, action: &AdminAction) -> bool {
        let before = self.clone();
        let done = match action {
            AdminAction::Delete(id) => self.entries.remove(id).is_some(),
            AdminAction::Clear => {
                self.entries.clear();
                true
            }
            AdminAction::Block(reading) => {
                let key = reading_key(reading);
                self.entries.retain(|_, e| e.correction.reading != key);
                if !self.blocked.contains(&key) {
                    self.blocked.push(key);
                }
                true
            }
            AdminAction::Unblock(reading) => {
                let key = reading_key(reading);
                let listed = self.blocked.contains(&key);
                self.blocked.retain(|blocked| *blocked != key);
                listed
            }
        };
        // Nothing gives way to an exclusion.
        if !done || self.full() {
            *self = before;
            return false;
        }
        // A batch of which nothing is left cannot be undone any more.
        let made = self.entries.values().flat_map(|entry| &entry.made);
        let left: BTreeSet<u64> = made.map(|made| made.source).collect();
        self.undoable.retain(|source| left.contains(source));
        true
    }
    /// Nothing can be undone after a restart.
    fn restart(&mut self) {
        let records = self.store().records;
        for (id, entry) in &mut self.entries {
            entry.before = Some(records[id].clone());
            entry.made.clear();
        }
        self.undoable.clear();
    }
}

/// What the files hold, without the disk: thousands of steps need not wait
/// for it each time.
#[derive(Default)]
struct Memory {
    snapshot: Vec<u8>,
    jobs: Vec<Vec<u8>>,
}
impl Memory {
    fn save(&mut self, store: &Store, mode: Save<'_>) -> io::Result<usize> {
        match mode {
            Save::Flush(len) => return Ok(len),
            Save::Append(delta, len) => {
                // The size that is kept up from batch to batch is exact.
                assert_eq!(store.encode()?.len(), len);
                self.jobs.push(serde_json::to_vec(delta)?);
                return Ok(len);
            }
            Save::Checkpoint { .. } => {
                self.snapshot = store.encode()?;
                self.jobs.clear();
            }
        }
        Ok(self.snapshot.len())
    }
    /// Reads the store as `Store::load` and `Journal::recover` do.
    fn load(&self) -> Store {
        let mut store = Store::default();
        if !self.snapshot.is_empty() {
            store = serde_json::from_slice(&self.snapshot).unwrap();
        }
        for job in &self.jobs {
            let delta: Delta = serde_json::from_slice(job).unwrap();
            delta.replay(&mut store).unwrap();
        }
        let next_id = store.next_id;
        assert!(store.records.iter().all(|(&id, r)| r.valid(id, next_id)));
        store.rebuild_index();
        store
    }
}

enum Disk {
    Memory(Arc<Mutex<Memory>>),
    Folder(tempfile::TempDir),
}
impl Disk {
    fn load(&self) -> Store {
        match self {
            Self::Memory(memory) => memory.lock().unwrap().load(),
            Self::Folder(folder) => Store::load(&folder.path().join("learning.json")).unwrap(),
        }
    }
}

type Saver = Box<dyn FnMut(&Store, Save<'_>) -> io::Result<usize> + Send>;
struct Session {
    learning: LearningService,
    /// While this is set nothing can be saved.
    broken: Arc<AtomicBool>,
}
impl Session {
    /// Starts from what the disk holds. `counted`: the size of that is known,
    /// so that the first change is appended.
    fn start(disk: &Disk, limits: Limits, counted: bool, odd: bool) -> Self {
        let mut store = disk.load();
        store.limits = limits;
        let broken = Arc::new(AtomicBool::new(false));
        let refuse = broken.clone();
        let mut saved_len = None;
        let mut save: Saver = match disk {
            Disk::Memory(memory) => {
                if counted && !memory.lock().unwrap().snapshot.is_empty() {
                    saved_len = Some(store.encode().unwrap().len());
                }
                let memory = memory.clone();
                Box::new(move |store, mode| memory.lock().unwrap().save(store, mode))
            }
            Disk::Folder(folder) => {
                let journal = store.journal.take();
                saved_len = journal.as_ref().and_then(Journal::saved_len);
                let mut files = Files {
                    path: folder.path().join("learning.json"),
                    journal,
                    state: Arc::default(),
                };
                Box::new(move |store, mode| files.save(store, mode))
            }
        };
        let learning = LearningService::start_worker(
            store,
            move || Some(move |correction: &Correction| classify(correction, odd)),
            saved_len,
            Arc::default(),
            move |store, mode| {
                if refuse.load(Relaxed) && !matches!(mode, Save::Flush(_)) {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                save(store, mode)
            },
        )
        .unwrap();
        Self { learning, broken }
    }
    /// Waits until every job before this has been done. While the files are
    /// up to date this writes nothing.
    fn settle(&self) -> bool {
        self.learning.flush_patiently().is_ok()
    }
}
/// The dictionary can change between two starts, and with it whether the
/// same correction adds vocabulary.
fn classify(correction: &Correction, odd: bool) -> Option<bool> {
    match correction.accepted.as_str() {
        "未知" => None,
        "位" => Some(true),
        "右" => Some(odd),
        _ => Some(false),
    }
}

const READINGS: [&str; 3] = ["あ", "ｱ", "いい"];
const VALUES: [&str; 5] = ["亜\"", "位", "右", "とても長い表記の語", "未知"];

fn run(seed: u64, steps: usize, disk: &Disk) {
    let mut random = Random(seed);
    let limits = Limits {
        records: 2 + random.below(12) as usize,
        bytes: match random.below(3) {
            0 => MAX_STORE_BYTES,
            _ => 400 + random.below(2_000) as usize,
        },
        receipts: 1 + random.below(6) as usize,
    };
    let mut model = Model::new(limits);
    let mut odd = false;
    let mut session = Session::start(disk, limits, true, odd);
    let mut source = 0;
    for step in 0..steps {
        let name = format!("seed {seed}, step {step}");
        // A change that cannot be saved leaves everything as it was.
        let broken = random.below(12) == 0;
        if broken {
            session.settle();
            session.broken.store(true, Relaxed);
        }
        let before = model.clone();
        match random.below(100) {
            0..60 => {
                source += 1;
                let selections: Vec<_> = (0..random.of(&[0, 1, 1, 2, 4]))
                    .map(|_| Word {
                        reading: random.of(&READINGS).into(),
                        value: random.of(&VALUES).into(),
                    })
                    .collect();
                let corrections: Vec<_> = (0..random.of(&[0, 0, 1, 2]))
                    // So few that many of them are made again.
                    .map(|_| {
                        let strong = random.below(2) == 0;
                        Correction {
                            reading: random.of(&READINGS).into(),
                            accepted: random.of(&["位", "右", "右", "未知"]).into(),
                            rejected: strong.then(|| "別".into()),
                            evidence: if strong {
                                Evidence::Strong
                            } else {
                                Evidence::Weak
                            },
                        }
                    })
                    .collect();
                let time = random.time();
                model.learn(source, &corrections, &selections, time, |correction| {
                    classify(correction, odd)
                });
                let learning = &session.learning;
                assert!(learning.learned(source, corrections, selections, time));
            }
            60..85 => {
                // One of the batches that can be undone, in any order, or the
                // one before them.
                let back = random.below(limits.receipts as u64 + 1).min(source);
                model.undo(source - back);
                assert!(session.learning.undo(source - back));
            }
            85..94 => {
                let reading = random.of(&READINGS).to_string();
                let action = match random.below(8) {
                    0..3 => AdminAction::Delete(random.below(model.next_id + 2)),
                    3..5 => AdminAction::Block(reading),
                    5..7 => AdminAction::Unblock(reading),
                    _ => AdminAction::Clear,
                };
                let done = model.manage(&action);
                let told = session.learning.manage_patiently(action);
                assert_eq!(told.is_ok(), done && !broken, "{name}");
            }
            _ => {
                session.settle();
                let store = disk.load();
                drop(session);
                // Whatever the last save missed is written when the engine
                // ends, unless nothing can be.
                assert_eq!(disk.load().encode().unwrap(), store.encode().unwrap());
                odd = !odd;
                model.restart();
                session = Session::start(disk, limits, random.below(4) != 0, odd);
                continue;
            }
        }
        if broken {
            model = before;
            session.settle();
            session.broken.store(false, Relaxed);
        }
        // More jobs can follow before the thread gets to these, and right
        // after one that could not be saved.
        if random.below(3) == 0 {
            continue;
        }
        assert!(session.settle(), "{name}");
        let mut expected = model.store();
        expected.rebuild_index();
        session
            .learning
            .read(|published| compare(&name, published, &expected))
            .unwrap();
        compare(&name, &disk.load(), &expected);
        assert!(expected.records.len() <= limits.records, "{name}");
        assert!(expected.encode().is_ok(), "{name}");
    }
}
fn compare(name: &str, actual: &Store, expected: &Store) {
    let text = |store: &Store| serde_json::to_string(store).unwrap();
    assert_eq!(text(actual), text(expected), "{name}");
    let index = |store: &Store| -> Vec<_> {
        let entries = store.index.iter().map(|(reading, entry)| {
            let ReadingIndex {
                ids,
                preferences,
                vocabulary,
                rejected,
            } = ReadingIndex::clone(entry);
            (reading.clone(), ids, preferences, vocabulary, rejected)
        });
        entries.collect()
    };
    assert_eq!(index(actual), index(expected), "{name}");
}

#[test]
fn a_full_store_agrees_with_a_plain_model_through_random_sequences() {
    for seed in 0..24 {
        run(seed, 100, &Disk::Memory(Arc::default()));
    }
}
#[test]
fn random_sequences_survive_restarts_from_real_files() {
    for seed in 1_000..1_002 {
        run(seed, 60, &Disk::Folder(tempfile::tempdir().unwrap()));
    }
}
