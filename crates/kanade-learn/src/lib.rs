// SPDX-License-Identifier: MIT
#![cfg_attr(
    not(test),
    deny(
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_types
    )
)]
//! 訂正の判定材料は一時的に保持し、学習記録には個々の語だけを残す。
mod journal;
mod room;
pub mod service;
use hasami::{Analyzer, ime::TermShape, kana::reading_key};
use journal::{Delta, Journal};
use kanade_ipc::{Commit, Privacy, Word, diagnostics::StoredFile, utf16_len};
use room::{Limits, Room};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

const FIRST_DELETE_MS: u64 = 10_000;
const IDLE_MS: u64 = 15_000;
const TOTAL_MS: u64 = 60_000;
const MAX_STORE_BYTES: usize = 4 * 1024 * 1024;
const MAX_BLOCKED_READINGS: usize = 4096;
/// How many records a store holds. In a full one an old record gives way to
/// each new one.
pub const MAX_RECORDS: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Evidence {
    Strong,
    Weak,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Correction {
    pub reading: String,
    pub accepted: String,
    pub rejected: Option<String>,
    pub evidence: Evidence,
}
#[derive(Clone)]
struct Receipt {
    id: u64,
    context: u64,
    commit: Commit,
    created: u64,
    touched: u64,
}
enum State {
    Idle,
    Watching(Receipt),
    Deleting {
        receipt: Receipt,
        remaining_utf16: u32,
        evidence: Evidence,
    },
    Retyping {
        receipt: Receipt,
        old: Vec<Word>,
        new: Vec<Word>,
        evidence: Evidence,
    },
}
pub struct Detector {
    state: State,
}
impl Default for Detector {
    fn default() -> Self {
        Self { state: State::Idle }
    }
}
impl Detector {
    pub fn cancel(&mut self) {
        self.state = State::Idle;
    }
    /// Call only after the frontend confirms successful document application.
    pub fn confirmed(
        &mut self,
        id: u64,
        context: u64,
        commit: Commit,
        privacy: Privacy,
        now: u64,
    ) -> Vec<Correction> {
        if privacy != Privacy::Normal || commit.transient || !valid_words(&commit) {
            self.cancel();
            return vec![];
        }
        let state = std::mem::replace(&mut self.state, State::Idle);
        let mut corrections = vec![];
        match state {
            State::Retyping {
                mut receipt,
                old,
                mut new,
                evidence,
            } if timely(&receipt, context, now) => {
                new.extend(commit.words.clone());
                receipt.touched = now;
                let target = reading_key(&join_reading(&old));
                let current = reading_key(&join_reading(&new));
                if current == target {
                    corrections = word_diff(&old, &new, evidence);
                } else if target.starts_with(&current) {
                    self.state = State::Retyping {
                        receipt,
                        old,
                        new,
                        evidence,
                    };
                    return vec![];
                }
            }
            State::Deleting {
                mut receipt,
                remaining_utf16,
                evidence,
            } if timely(&receipt, context, now) => {
                if let Some(old) = suffix_words(&receipt.commit.words, remaining_utf16) {
                    receipt.touched = now;
                    let current = reading_key(&commit.reading);
                    let target = reading_key(&join_reading(&old));
                    if current == target {
                        corrections = word_diff(&old, &commit.words, evidence);
                    } else if target.starts_with(&current) {
                        self.state = State::Retyping {
                            receipt,
                            old,
                            new: commit.words,
                            evidence,
                        };
                        return vec![];
                    }
                }
            }
            _ => {}
        }
        self.state = State::Watching(Receipt {
            id,
            context,
            commit,
            created: now,
            touched: now,
        });
        corrections
    }
    /// `remaining_utf16` comes from a verified document range, never key counts.
    /// Weak evidence is permitted only for simple one-scalar kana/kanji deletion.
    pub fn deletion(
        &mut self,
        context: u64,
        remaining_utf16: u32,
        evidence: Evidence,
        now: u64,
    ) -> Option<u64> {
        let state = std::mem::replace(&mut self.state, State::Idle);
        let (mut receipt, previous) = match state {
            State::Watching(r) if now.saturating_sub(r.created) <= FIRST_DELETE_MS => {
                let len = utf16_len(&r.commit.value);
                (r, len)
            }
            State::Deleting {
                receipt,
                remaining_utf16: previous,
                evidence: old,
            } if old == evidence => (receipt, previous),
            _ => return None,
        };
        if !timely(&receipt, context, now) || remaining_utf16 >= previous {
            return None;
        }
        if evidence == Evidence::Weak
            && !receipt
                .commit
                .value
                .chars()
                .all(|c| matches!(c,'ぁ'..='ゖ'|'ァ'..='ヶ'|'一'..='龯'))
        {
            return None;
        }
        receipt.touched = now;
        let undo = receipt.id;
        self.state = State::Deleting {
            receipt,
            remaining_utf16,
            evidence,
        };
        Some(undo)
    }
}
fn timely(receipt: &Receipt, context: u64, now: u64) -> bool {
    context == receipt.context
        && now >= receipt.touched
        && now.saturating_sub(receipt.touched) <= IDLE_MS
        && now.saturating_sub(receipt.created) <= TOTAL_MS
}
fn valid_words(commit: &Commit) -> bool {
    !commit.reading.is_empty()
        && !commit.value.is_empty()
        && commit.value.len() <= 4096
        && !commit.words.is_empty()
        && commit
            .words
            .iter()
            .all(|w| !w.reading.is_empty() && !w.value.is_empty())
        && join_reading(&commit.words) == commit.reading
        && join_value(&commit.words) == commit.value
}
fn join_reading(words: &[Word]) -> String {
    words.iter().map(|w| w.reading.as_str()).collect()
}
fn join_value(words: &[Word]) -> String {
    words.iter().map(|w| w.value.as_str()).collect()
}
fn suffix_words(words: &[Word], remaining: u32) -> Option<Vec<Word>> {
    let mut at = 0;
    for (i, w) in words.iter().enumerate() {
        if at == remaining {
            return Some(words[i..].to_vec());
        }
        at += utf16_len(&w.value);
    }
    None
}
fn word_diff(old: &[Word], new: &[Word], evidence: Evidence) -> Vec<Correction> {
    let mut start = 0;
    while old.get(start).is_some() && old.get(start) == new.get(start) {
        start += 1;
    }
    let (mut a, mut b) = (old.len(), new.len());
    while a > start && b > start && old.get(a - 1) == new.get(b - 1) {
        a -= 1;
        b -= 1;
    }
    let (Some(old), Some(new)) = (old.get(start..a), new.get(start..b)) else {
        return vec![];
    };
    let reading = reading_key(&join_reading(new));
    let accepted = join_value(new);
    let rejected = join_value(old);
    if reading.is_empty() || accepted == rejected || reading != reading_key(&join_reading(old)) {
        return vec![];
    }
    vec![Correction {
        reading,
        accepted,
        rejected: (evidence == Evidence::Strong).then_some(rejected),
        evidence,
    }]
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub id: u64,
    pub correction: Correction,
    pub time: u64,
    pub vocabulary: bool,
    /// 訂正記録では 0。明示的な候補選択は語ごとに集計する。
    #[serde(default)]
    pub selection_count: u32,
    /// 再起動や時計の変更に左右されない、ストア内の通し番号。
    #[serde(default)]
    pub last_selected: u64,
}
impl Record {
    fn valid(&self, id: u64, next_id: u64) -> bool {
        id != 0
            && self.id == id
            && id <= next_id
            && (self.selection_count == 0) == (self.last_selected == 0)
            && (self.selection_count == 0
                || (!self.vocabulary
                    && self.correction.rejected.is_none()
                    && (id..=next_id).contains(&self.last_selected)
                    && valid_selection(&self.correction.reading, &self.correction.accepted)))
    }
}
fn digits(number: u64) -> usize {
    number.checked_ilog10().map_or(1, |tens| tens as usize + 1)
}
// Quoted decimal key, colon, record, and a comma (except for the first entry).
fn record_bytes(record: &Record) -> io::Result<usize> {
    Ok(digits(record.id) + 4 + serde_json::to_vec(record)?.len())
}
struct SelectionUndo {
    id: u64,
    version: u64,
    previous: Option<Record>,
}
enum Change {
    Correction(u64),
    Selection(SelectionUndo),
}
/// The batches that can still be undone, by their source.
type Receipts = BTreeMap<u64, Vec<Change>>;
/// What one acknowledged batch did to the store.
#[derive(Default)]
struct Learned {
    /// What undoing the batch takes back.
    changes: Vec<Change>,
    /// Records that gave way to it. Undoing the batch does not bring them
    /// back: they went for want of room and not by what the user did.
    evicted: Vec<u64>,
    /// A choice or a correction was left out: no record could give way.
    dropped: bool,
}
impl SelectionUndo {
    /// Remove an earlier contribution from a later rollback snapshot too.
    /// Otherwise undoing two selections out of order could restore the first.
    fn forget(&mut self, undone: &Self) {
        if self.id != undone.id {
            return;
        }
        if let Some(previous) = &mut self.previous {
            if previous.last_selected == undone.version {
                self.previous = undone.previous.clone();
            } else if previous.last_selected > undone.version {
                previous.selection_count = previous.selection_count.saturating_sub(1);
            }
        }
    }
}
// The service saves on shutdown. Reject unknown fields at every level so
// opening a newer store cannot discard data when the service exits.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Store {
    records: BTreeMap<u64, Record>,
    next_id: u64,
    #[serde(default)]
    blocked: Vec<String>,
    #[serde(skip)]
    index: BTreeMap<String, Arc<ReadingIndex>>,
    // Transferred to the writer on startup. Public edits invalidate the
    // disk position so a modified or relocated store starts with a snapshot.
    #[serde(skip)]
    journal: Option<Journal>,
    // The snapshot this store was read from, when the journal beside it was
    // skipped: it holds jobs for the very bytes of that snapshot, which has
    // another time than the journal names. Whoever writes there next keeps
    // that journal under another name first, or removes it together with
    // what the user removes. Reading changes no file.
    #[serde(skip)]
    skipped_journal: Option<PathBuf>,
    #[serde(skip)]
    limits: Limits,
    #[cfg(test)]
    #[serde(skip)]
    rebuilds: usize,
}
/// 記録を読めなかったファイルと、そのときのエラー。
#[derive(Debug)]
pub struct LoadError {
    pub file: StoredFile,
    pub error: io::Error,
}
#[derive(Clone, Default)]
struct ReadingIndex {
    ids: Vec<u64>,
    preferences: Vec<String>,
    vocabulary: Vec<String>,
    rejected: std::collections::BTreeSet<String>,
}
impl ReadingIndex {
    fn refresh(&mut self, records: &BTreeMap<u64, Record>) {
        self.vocabulary.clear();
        self.rejected.clear();
        let mut scores = BTreeMap::<&str, (u64, u64)>::new();
        for id in self.ids.iter().rev() {
            let record = &records[id];
            let accepted = &record.correction.accepted;
            let rank = scores.entry(accepted).or_default();
            rank.0 = (rank.0 + u64::from(record.selection_count.max(1))).min(1_000_000);
            rank.1 = rank.1.max(record.id.max(record.last_selected));
            if record.vocabulary
                && self.vocabulary.len() < 16
                && !self.vocabulary.contains(accepted)
            {
                self.vocabulary.push(accepted.clone());
            }
            if let Some(rejected) = &record.correction.rejected {
                self.rejected.insert(rejected.clone());
            }
        }
        let latest = scores.values().map(|v| v.1).max().unwrap_or(0);
        let mut values: Vec<_> = scores.into_iter().collect();
        // A deliberate new choice beats even a frequent old preference.
        // Other choices use frequency, with recency breaking ties.
        values.sort_by_key(|(_, (frequency, last))| {
            std::cmp::Reverse((
                frequency + if *last == latest { 1_000_001 } else { 0 },
                *last,
            ))
        });
        self.preferences = values
            .into_iter()
            .take(32)
            .map(|v| v.0.to_owned())
            .collect();
    }
}
impl Change {
    fn id(&self) -> u64 {
        match self {
            Self::Correction(id) => *id,
            Self::Selection(undo) => undo.id,
        }
    }
}

impl Store {
    fn rebuild_index(&mut self) {
        #[cfg(test)]
        {
            self.rebuilds += 1;
        }
        self.index.clear();
        for (&id, record) in &self.records {
            let key = reading_key(&record.correction.reading);
            Arc::make_mut(self.index.entry(key).or_default())
                .ids
                .push(id);
        }
        for entry in self.index.values_mut() {
            Arc::make_mut(entry).refresh(&self.records);
        }
    }
    pub fn load(path: &Path) -> io::Result<Self> {
        Self::open(path)
            .map(Option::unwrap_or_default)
            .map_err(|failure| failure.error)
    }
    /// `load` と同じものを読み、読めないときは全件と追記のどちらだったかも返す。
    /// `None` は、まだ記録のファイルがないことを表す。
    pub fn open(path: &Path) -> Result<Option<Self>, LoadError> {
        Self::read_files(path, false)
    }
    /// `open` を、前に `seen` を読めなかった後にやり直す。そのファイルは在ったので、消えて
    /// いても、もともと無かったとはみなさない。置き換えの途中かもしれず、無いものとして
    /// 始めると、戻ってきたファイルに次の保存で上書きする。
    pub fn open_again(path: &Path, seen: StoredFile) -> Result<Self, LoadError> {
        let journal = seen == StoredFile::LearningJournal;
        Self::read_files(path, journal)?.ok_or_else(|| LoadError {
            file: StoredFile::Learning,
            error: io::ErrorKind::NotFound.into(),
        })
    }
    /// `journal` は、追記のファイルが在ると分かっていること。
    fn read_files(path: &Path, journal: bool) -> Result<Option<Self>, LoadError> {
        let failed = |file| move |error| LoadError { file, error };
        let Some((mut store, data, modified)) =
            Self::read_snapshot(path).map_err(failed(StoredFile::Learning))?
        else {
            return Ok(None);
        };
        Journal::recover(&mut store, path, &data, modified, journal)
            .map_err(failed(StoredFile::LearningJournal))?;
        store.rebuild_index();
        Ok(Some(store))
    }
    /// 全件のファイルと、追記の照合に使う内容と更新日時。
    fn read_snapshot(path: &Path) -> io::Result<Option<(Self, Vec<u8>, std::time::SystemTime)>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        // 上限ちょうどのファイルと、上限を超えたファイルを区別する。
        let mut data = Vec::new();
        let modified = file.metadata()?.modified()?;
        file.take(MAX_STORE_BYTES as u64 + 1)
            .read_to_end(&mut data)?;
        if data.len() > MAX_STORE_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let store: Self = serde_json::from_slice(&data).map_err(|_| io::ErrorKind::InvalidData)?;
        if store.records.len() > MAX_RECORDS || store.blocked.len() > MAX_BLOCKED_READINGS {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // 削除で欠番は生じるが、既存の ID を再利用したり別の記録を消したりしてはならない。
        if store
            .records
            .iter()
            .any(|(&id, r)| !r.valid(id, store.next_id))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Some((store, data, modified)))
    }
    pub fn records(&self) -> impl Iterator<Item = &Record> {
        self.records.values()
    }
    pub fn apply(&mut self, correction: Correction, time: u64, vocabulary: bool) -> Option<u64> {
        let learned = self.learn_for_good(vec![], [(correction, vocabulary)], time, None);
        match learned.changes.into_iter().next_back()? {
            Change::Correction(id) => Some(id),
            Change::Selection(_) => unreachable!(),
        }
    }
    /// Learns a batch that nothing will undo, in a store without others.
    fn learn_for_good(
        &mut self,
        selections: Vec<Word>,
        corrections: impl IntoIterator<Item = (Correction, bool)>,
        time: u64,
        bytes: Option<usize>,
    ) -> Learned {
        let receipts = Receipts::new();
        let mut ranks = None;
        let mut room = Room::new(bytes, &mut ranks, &receipts);
        self.learn(selections, corrections, time, &mut room)
    }
    #[cfg(test)]
    fn record_selection(&mut self, word: Word, time: u64) -> Option<SelectionUndo> {
        match self.batch(vec![word], [], time, None).pop()? {
            Change::Selection(undo) => Some(undo),
            Change::Correction(_) => unreachable!(),
        }
    }
    #[cfg(test)]
    fn batch(
        &mut self,
        selections: Vec<Word>,
        corrections: impl IntoIterator<Item = (Correction, bool)>,
        time: u64,
        bytes: Option<usize>,
    ) -> Vec<Change> {
        self.learn_for_good(selections, corrections, time, bytes)
            .changes
    }
    fn selection_ids(&self, reading: &str) -> BTreeMap<String, u64> {
        let mut ids = BTreeMap::new();
        if let Some(entry) = self.index.get(reading) {
            for id in &entry.ids {
                let record = &self.records[id];
                if record.selection_count > 0 && record.correction.reading == reading {
                    ids.entry(record.correction.accepted.clone()).or_insert(*id);
                }
            }
        }
        ids
    }
    /// Records one acknowledged batch. In a full store the records that matter
    /// least give way to new ones; see `room`.
    fn learn(
        &mut self,
        selections: Vec<Word>,
        corrections: impl IntoIterator<Item = (Correction, bool)>,
        time: u64,
        room: &mut Room<'_>,
    ) -> Learned {
        self.journal = None;
        let mut learned = Learned::default();
        let mut touched = BTreeMap::new();
        let selections: Vec<(String, String)> = selections
            .into_iter()
            .map(|word| (reading_key(&word.reading), word.value))
            .filter(|(reading, value)| {
                valid_selection(reading, value) && !self.blocked.contains(reading)
            })
            .collect();
        // Look at the existing records for each reading just once, including
        // choices outside its top 32. All that the batch selects again are
        // found before any record gives way, and none of them does.
        for (reading, value) in &selections {
            let ids = touched
                .entry(reading.clone())
                .or_insert_with(|| self.selection_ids(reading));
            room.own.extend(ids.get(value));
        }
        for (reading, value) in selections {
            let (Some(version), Some(ids)) =
                (self.next_id.checked_add(1), touched.get_mut(&reading))
            else {
                break;
            };
            // Repeated words see earlier changes.
            let previous = ids.get(&value).map(|id| &self.records[id]);
            let id = previous.map_or(version, |r| r.id);
            let record = Record {
                id,
                correction: Correction {
                    reading,
                    accepted: value.clone(),
                    rejected: None,
                    evidence: Evidence::Weak,
                },
                time,
                vocabulary: false,
                selection_count: previous.map_or(1, |r| r.selection_count.saturating_add(1)),
                last_selected: version,
            };
            match self.insert_record(record, version, room) {
                Ok(previous) => {
                    ids.insert(value, id);
                    learned.changes.push(Change::Selection(SelectionUndo {
                        id,
                        version,
                        previous,
                    }));
                }
                Err(_) => learned.dropped = true,
            }
        }
        for (mut correction, vocabulary) in corrections {
            correction.reading = reading_key(&correction.reading);
            if self.blocked.contains(&correction.reading)
                || correction.reading.len() > 256
                || correction.accepted.len() > 256
                || correction.accepted.is_empty()
                || correction.accepted.contains(['@', '/', '\\', ':'])
                || correction.accepted.chars().any(char::is_whitespace)
            {
                continue;
            }
            let Some(id) = self.next_id.checked_add(1) else {
                break;
            };
            let reading = correction.reading.clone();
            let record = Record {
                id,
                correction,
                time,
                vocabulary,
                selection_count: 0,
                last_selected: 0,
            };
            match self.insert_record(record, id, room) {
                Ok(_) => {
                    touched.entry(reading).or_default();
                    learned.changes.push(Change::Correction(id));
                }
                Err(_) => learned.dropped = true,
            }
        }
        learned.evicted = std::mem::take(&mut room.evicted);
        if learned.changes.is_empty() {
            return learned;
        }
        for reading in touched.keys() {
            if let Some(entry) = self.index.get_mut(reading) {
                Arc::make_mut(entry).refresh(&self.records);
            }
        }
        learned
    }
    /// Puts in what a batch selected or added. When no others can make room
    /// for it, the records stay as they were.
    fn insert_record(
        &mut self,
        record: Record,
        version: u64,
        room: &mut Room<'_>,
    ) -> io::Result<Option<Record>> {
        let bytes = room.measure(self)?;
        let used = std::mem::replace(&mut self.next_id, version);
        room.bytes = Some(bytes + digits(version) - digits(used));
        let id = record.id;
        let previous = self.put(record, room)?;
        if previous.is_none() {
            room.own.push(id);
        }
        if self.give_way(room)? {
            return Ok(previous);
        }
        match previous {
            Some(previous) => drop(self.put(previous, room)?),
            None => {
                room.own.pop();
                self.take(id, room)?;
            }
        }
        // Even a choice rejected for size consumes its sequence number. One
        // with another digit may not fit either. It is not used up then: the
        // store could not be saved, and what the batch put in before this
        // would be lost too.
        if room.measure(self)? > self.limits.bytes {
            self.next_id = used;
            room.bytes = Some(bytes);
        }
        Err(io::ErrorKind::StorageFull.into())
    }
    /// Takes back what a batch did, its latest change first, and returns the
    /// IDs of all records that changed. A record can be longer as it was
    /// before than it is now, so that others have to give way for it too.
    fn undo_batch(&mut self, changes: &[Change], room: &mut Room<'_>) -> io::Result<Vec<u64>> {
        // Measured while the records are still what was saved.
        room.measure(self)?;
        let mut ids: Vec<u64> = changes.iter().map(Change::id).collect();
        room.own.extend(&ids);
        let mut touched = std::collections::BTreeSet::new();
        for change in changes.iter().rev() {
            if let Some(record) = self.records.get(&change.id()) {
                touched.insert(reading_key(&record.correction.reading));
            }
            match change {
                Change::Correction(id) => self.take(*id, room)?,
                Change::Selection(undo) => self.undo_selection(undo, room)?,
            }
        }
        if !self.give_way(room)? {
            return Err(io::ErrorKind::StorageFull.into());
        }
        // What a reading prefers follows from the records that are left.
        for key in touched {
            self.refresh_after_removal(&key);
        }
        ids.append(&mut room.evicted);
        Ok(ids)
    }
    fn undo_selection(&mut self, undo: &SelectionUndo, room: &mut Room<'_>) -> io::Result<()> {
        let Some(current) = self.records.get(&undo.id) else {
            return Ok(());
        };
        if current.last_selected < undo.version {
            return Ok(());
        }
        if current.last_selected > undo.version {
            let mut record = current.clone();
            record.selection_count = record.selection_count.saturating_sub(1);
            self.put(record, room)?;
        } else if let Some(record) = &undo.previous {
            self.put(record.clone(), room)?;
        } else {
            self.take(undo.id, room)?;
        }
        Ok(())
    }
    // 残った ID から、その読みの順位・語彙・却下した表記を計算し直す。
    fn refresh_after_removal(&mut self, key: &str) {
        let Some(entry) = self.index.get_mut(key) else {
            return;
        };
        let entry = Arc::make_mut(entry);
        entry.ids.retain(|id| self.records.contains_key(id));
        if entry.ids.is_empty() {
            self.index.remove(key);
        } else {
            entry.refresh(&self.records);
        }
    }
    pub fn undo(&mut self, id: u64) -> bool {
        let Some(record) = self.records.remove(&id) else {
            return false;
        };
        self.journal = None;
        self.refresh_after_removal(&reading_key(&record.correction.reading));
        true
    }
    pub fn delete_reading(&mut self, reading: &str) {
        self.journal = None;
        let key = reading_key(reading);
        if let Some(entry) = self.index.get(&key) {
            // 旧形式では正規化した索引と保存済みの読みが異なることがある。
            // これまでと同じ読みの記録だけを削除する。
            for id in &entry.ids {
                if self.records[id].correction.reading == key {
                    self.records.remove(id);
                }
            }
            self.refresh_after_removal(&key);
        }
    }
    pub fn blocked_readings(&self) -> &[String] {
        &self.blocked
    }
    pub fn block_reading(&mut self, reading: &str) -> io::Result<()> {
        let key = block_reading_key(reading)?;
        if !self.blocked.contains(&key) {
            // 登録できないときは、対象の学習記録も削除しない。
            if self.blocked.len() >= MAX_BLOCKED_READINGS {
                return Err(io::ErrorKind::StorageFull.into());
            }
            self.blocked.push(key);
        }
        self.delete_reading(reading);
        Ok(())
    }
    pub fn unblock_reading(&mut self, reading: &str) -> io::Result<()> {
        let key = block_reading_key(reading)?;
        self.journal = None;
        let before = self.blocked.len();
        self.blocked.retain(|entry| entry != &key);
        if self.blocked.len() == before {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    }
    pub fn clear(&mut self) {
        self.journal = None;
        self.records.clear();
        self.index.clear();
    }
    pub fn preferred(&self, reading: &str, candidates: &[String]) -> Option<String> {
        let key = reading_key(reading);
        self.index
            .get(&key)?
            .preferences
            .iter()
            .find(|v| candidates.contains(v))
            .cloned()
    }
    pub fn preferences(&self, reading: &str) -> Vec<String> {
        self.index
            .get(&reading_key(reading))
            .map(|entry| entry.preferences.clone())
            .unwrap_or_default()
    }
    pub fn rejects(&self, reading: &str, value: &str) -> bool {
        let key = reading_key(reading);
        self.index
            .get(&key)
            .is_some_and(|entry| entry.rejected.contains(value))
    }
    pub fn vocabulary(&self, reading: &str) -> Vec<String> {
        let key = reading_key(reading);
        self.index
            .get(&key)
            .map(|entry| entry.vocabulary.clone())
            .unwrap_or_default()
    }
    fn encode(&self) -> io::Result<Vec<u8>> {
        let data = serde_json::to_vec(self)?;
        if data.len() > self.limits.bytes {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(data)
    }
    /// Replaces the snapshot at `path` and removes its journal. For tools and
    /// tests: the engine saves through `service::LearningService`.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = self.encode()?;
        if self.skipped_journal.as_deref() == Some(path) {
            Journal::keep_skipped(path)?;
        }
        Journal::replace(path, &bytes).map(|_| ())
    }
}
/// 除外と解除は、候補選択を記録するときと同じかなの読みで照合する。
pub fn block_reading_key(reading: &str) -> io::Result<String> {
    if reading.len() > 256 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let key = reading_key(reading);
    if !valid_reading(&key) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(key)
}
fn valid_reading(reading: &str) -> bool {
    !reading.is_empty()
        && reading.len() <= 256
        && reading
            .chars()
            .all(|c| matches!(c, 'ぁ'..='ゖ' | 'ァ'..='ヶ' | 'ー'))
}
fn valid_selection(reading: &str, value: &str) -> bool {
    valid_reading(reading)
        && !value.is_empty()
        && value.len() <= 256
        && value.chars().count() <= 64
        && value.chars().any(char::is_alphabetic)
        && !value.contains(['@', '/', '\\', ':'])
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}
pub fn classify(analyzer: &mut Analyzer, correction: &Correction) -> Option<bool> {
    let report = analyzer.try_classify_term(&correction.accepted).ok()?;
    match report.shape {
        TermShape::KnownWord => Some(report.tokens.iter().all(|t| t.pos.starts_with("名詞,"))),
        TermShape::KnownCompound => Some(true),
        TermShape::ContainsUnknown if report.covers_input => Some(true),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn selected(value: &str) -> Word {
        Word {
            reading: "こうせい".into(),
            value: value.into(),
        }
    }
    #[test]
    fn a_store_that_cannot_be_read_names_the_file_that_is_at_fault() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("learning.json");
        let journal = path.with_added_extension("journal");
        assert!(Store::open(&path).unwrap().is_none(), "nothing was saved");
        let mut store = Store::default();
        store.record_selection(selected("校正"), 0).unwrap();
        store.save(&path).unwrap();
        let read = Store::open(&path).unwrap().unwrap();
        assert_eq!(read.records().count(), 1);
        // A folder cannot be read as a file, on any system.
        let at_fault = |file: &Path| {
            let _ = std::fs::remove_file(file);
            std::fs::create_dir(file).unwrap();
            let failure = Store::open(&path).err().unwrap();
            std::fs::remove_dir(file).unwrap();
            failure.file
        };
        assert_eq!(at_fault(&journal), StoredFile::LearningJournal);
        // Once either was there, it is missed.
        let missed = |seen| {
            let failure = Store::open_again(&path, seen).err().unwrap();
            assert_eq!(failure.error.kind(), io::ErrorKind::NotFound);
            failure.file
        };
        let read = Store::open_again(&path, StoredFile::Learning).unwrap();
        assert_eq!(read.records().count(), 1);
        let both = StoredFile::LearningJournal;
        assert_eq!(missed(both), StoredFile::LearningJournal);
        assert_eq!(at_fault(&path), StoredFile::Learning);
        assert_eq!(missed(StoredFile::Learning), StoredFile::Learning);
        assert_eq!(missed(both), StoredFile::Learning);
        std::fs::write(&path, "{").unwrap();
        let failure = Store::open(&path).err().unwrap();
        assert_eq!(failure.file, StoredFile::Learning);
        assert_eq!(failure.error.kind(), io::ErrorKind::InvalidData);
    }
    #[test]
    fn a_batch_charges_each_json_change_in_order_even_across_a_digit_boundary() {
        let mut store = Store::default();
        for _ in 0..9 {
            store.record_selection(selected("校正"), 0).unwrap();
        }
        // Leave exactly enough room for a failed choice (which consumes
        // sequence 10), a short escaped value, and a count changing 9 -> 10.
        store.blocked.push(String::new());
        let mut target = store.clone();
        target.next_id = 10;
        target.record_selection(selected("語\""), 1).unwrap();
        target.record_selection(selected("校正"), 1).unwrap();
        let padding = MAX_STORE_BYTES - target.encode().unwrap().len();
        store.blocked[0] = "x".repeat(padding);
        let saved_len = store.encode().unwrap().len();
        let changes = store.batch(
            vec![selected("長い語"), selected("語\""), selected("校正")],
            [],
            1,
            Some(saved_len),
        );
        assert_eq!(changes.len(), 2);
        assert_eq!(store.next_id, 12);
        assert_eq!(store.records[&1].selection_count, 10);
        assert_eq!(store.records[&11].last_selected, 11);
        assert_eq!(store.preferences("こうせい"), ["校正", "語\""]);
        assert_eq!(store.encode().unwrap().len(), MAX_STORE_BYTES);
    }
    #[test]
    fn a_batch_can_reselect_a_choice_outside_the_displayed_preferences() {
        let mut store = Store::default();
        let first = store.record_selection(selected("校正"), 0).unwrap();
        let words = (0..32).map(|i| selected(&format!("語{i}"))).collect();
        store.batch(words, [], 0, None);
        assert!(
            !store
                .preferences("こうせい")
                .iter()
                .any(|value| value == "校正")
        );
        let changes = store.batch(vec![selected("校正"), selected("校正")], [], 1, None);
        assert_eq!(changes.len(), 2);
        assert_eq!(store.records.len(), 33);
        assert_eq!(store.records[&first.id].selection_count, 3);
        assert_eq!(store.preferences("こうせい")[0], "校正");
        assert_eq!(store.rebuilds, 0);
    }
    #[test]
    fn a_shorter_timestamp_can_make_room_for_a_later_word_only() {
        let mut store = Store::default();
        store.record_selection(selected("校正"), u64::MAX).unwrap();
        store.blocked.push(String::new());
        let mut target = store.clone();
        target.record_selection(selected("校正"), 0).unwrap();
        target.record_selection(selected("構成"), 0).unwrap();
        store.blocked[0] = "x".repeat(MAX_STORE_BYTES - target.encode().unwrap().len());
        let changes = store.batch(
            vec![selected("更生"), selected("校正"), selected("構成")],
            [],
            0,
            None,
        );
        assert_eq!(changes.len(), 2);
        assert_eq!(store.preferences("こうせい"), ["構成", "校正"]);
        assert_eq!(store.records[&4].selection_count, 1);
        assert_eq!(store.encode().unwrap().len(), MAX_STORE_BYTES);
    }
    #[test]
    fn a_batch_refreshes_only_the_affected_readings_and_keeps_correction_evidence() {
        let mut store = Store::default();
        let other = Word {
            reading: "せんたく".into(),
            value: "選択".into(),
        };
        store.record_selection(other.clone(), 1).unwrap();
        let unchanged = store.index[&reading_key(&other.reading)].clone();
        let correction = Correction {
            reading: "ｺｳｾｲ".into(),
            accepted: "校正".into(),
            rejected: Some("更生".into()),
            evidence: Evidence::Strong,
        };
        let changes = store.batch(
            vec![selected("校正"), selected("構成"), selected("構成")],
            [(correction, true)],
            2,
            None,
        );
        assert_eq!(changes.len(), 4);
        assert_eq!(store.records.len(), 4);
        assert!(Arc::ptr_eq(
            &unchanged,
            &store.index[&reading_key(&other.reading)]
        ));
        assert_eq!(store.preferences("こうせい"), ["校正", "構成"]);
        assert_eq!(store.vocabulary("こうせい"), ["校正"]);
        assert!(store.rejects("こうせい", "更生"));
        store.record_selection(selected("校正"), 3).unwrap();
        assert_eq!(store.records[&2].selection_count, 2);
        assert_eq!(store.records[&5].selection_count, 0);
    }
    #[test]
    fn removing_a_reading_preserves_legacy_spellings_that_share_its_index() {
        let mut store = Store::default();
        store.record_selection(selected("校正"), 0).unwrap();
        store.record_selection(selected("構成"), 0).unwrap();
        store.records.get_mut(&1).unwrap().correction.reading = "ｺｳｾｲ".into();
        store.rebuild_index();
        store.delete_reading("こうせい");
        assert_eq!(store.preferences("こうせい"), ["校正"]);
        assert!(store.undo(1));
        assert!(store.preferences("こうせい").is_empty());
        assert_eq!(store.rebuilds, 1);
    }

    #[test]
    fn deleting_one_record_promotes_the_next_entry_and_preserves_other_readings() {
        let mut store = Store::default();
        for i in 0..33 {
            store
                .record_selection(selected(&format!("候補{i}")), 0)
                .unwrap();
        }
        let other = Word {
            reading: "ことば".into(),
            value: "言葉".into(),
        };
        store.record_selection(other, 0).unwrap();
        let untouched = store.index[&reading_key("ことば")].clone();
        assert_eq!(store.preferences("こうせい").len(), 32);
        assert!(store.undo(33));
        let preferences = store.preferences("こうせい");
        assert_eq!(preferences.len(), 32);
        assert_eq!(preferences[0], "候補31");
        assert_eq!(preferences[31], "候補0");
        store.delete_reading("ｺｳｾｲ");
        assert!(store.preferences("こうせい").is_empty());
        assert_eq!(store.records.len(), 1);
        assert!(Arc::ptr_eq(
            &untouched,
            &store.index[&reading_key("ことば")]
        ));
        assert_eq!(store.rebuilds, 0);
    }

    #[test]
    fn explicit_choices_aggregate_frequency_but_the_latest_choice_wins() {
        let mut store = Store::default();
        for _ in 0..4 {
            store.record_selection(selected("校正"), 0).unwrap();
        }
        store.record_selection(selected("更生"), 0).unwrap();
        store.record_selection(selected("構成"), 0).unwrap();
        assert_eq!(store.preferences("こうせい"), ["構成", "校正", "更生"]);
        assert_eq!(store.records().count(), 3);
        assert_eq!(
            store
                .records()
                .find(|r| r.correction.accepted == "校正")
                .unwrap()
                .selection_count,
            4
        );
        assert!(store.vocabulary("こうせい").is_empty());
        let id = store
            .records()
            .find(|r| r.correction.accepted == "構成")
            .unwrap()
            .id;
        store.record_selection(selected("構成"), 0).unwrap();
        assert_eq!(
            store
                .records()
                .find(|r| r.correction.accepted == "構成")
                .unwrap()
                .id,
            id
        );
        assert!(store.undo(id));
        assert_eq!(store.preferences("こうせい"), ["更生", "校正"]);
    }
    #[test]
    fn selection_records_are_bounded_terms_and_never_synthetic_vocabulary() {
        let mut store = Store::default();
        for value in [
            "",
            "1234567890123456",
            "two words",
            "a@example.com",
            "~/secret",
            "https:example",
            "行\n改行",
            "制御\u{1b}",
        ] {
            assert!(store.record_selection(selected(value), 0).is_none());
        }
        assert!(
            store
                .record_selection(
                    Word {
                        reading: "not-kana".into(),
                        value: "単語".into()
                    },
                    0
                )
                .is_none()
        );
        store.block_reading("こうせい").unwrap();
        assert!(store.record_selection(selected("校正"), 0).is_none());
        assert_eq!(store.records().count(), 0);
    }
    #[test]
    fn full_block_list_preserves_the_record_and_preference_for_a_new_reading() {
        let mut store = Store {
            blocked: (0..MAX_BLOCKED_READINGS)
                .map(|i| format!("よみ{i}"))
                .collect(),
            ..Store::default()
        };
        let choice = store.record_selection(selected("校正"), 0).unwrap();
        let error = store.block_reading("こうせい").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(store.records().next().unwrap().id, choice.id);
        assert_eq!(store.preferences("こうせい"), ["校正"]);
    }
    #[test]
    fn load_rejects_valid_json_one_byte_over_the_limit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let mut data = serde_json::to_vec(&Store::default()).unwrap();
        data.resize(MAX_STORE_BYTES + 1, b' ');
        fs::write(&path, data).unwrap();
        assert!(matches!(Store::load(&path), Err(e) if e.kind() == io::ErrorKind::InvalidData));
    }
    #[test]
    fn a_broken_record_identity_cannot_redirect_or_overwrite_a_later_edit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let mut store = Store::default();
        store.record_selection(selected("校正"), 0).unwrap();
        store.record_selection(selected("構成"), 0).unwrap();
        let correction = store.records[&1].correction.clone();
        store.apply(correction, 0, false).unwrap();
        let mut mismatched = store.clone();
        mismatched.records.get_mut(&1).unwrap().id = 2;
        let mut reversed = store.clone();
        reversed.records.get_mut(&2).unwrap().last_selected = 1;
        let mut behind = store.clone();
        behind.next_id = 2; // 次の採番で ID 3 の訂正記録を上書きしてしまう。
        for invalid in [mismatched, reversed, behind] {
            let bytes = serde_json::to_vec(&invalid).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(matches!(
                Store::load(&path),
                Err(e) if e.kind() == io::ErrorKind::InvalidData
            ));
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }

        // 最新の記録を削除しても、割り当て済みの番号は再利用しない。
        assert!(store.undo(3));
        store.save(&path).unwrap();
        let mut loaded = Store::load(&path).unwrap();
        assert_eq!(loaded.record_selection(selected("更生"), 0).unwrap().id, 4);
    }

    #[test]
    fn one_trailing_byte_over_the_limit_is_not_silently_truncated() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let mut bytes = serde_json::to_vec(&Store::default()).unwrap();
        // 末尾の空白は JSON としては有効。サイズだけで拒否する。
        bytes.resize(MAX_STORE_BYTES, b' ');
        fs::write(&path, &bytes).unwrap();
        Store::load(&path).unwrap();
        bytes.push(b' ');
        fs::write(&path, bytes).unwrap();
        assert!(matches!(
            Store::load(&path),
            Err(e) if e.kind() == io::ErrorKind::InvalidData
        ));
    }

    #[test]
    fn old_correction_files_and_new_selection_counts_survive_loading() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        let mut store = Store::default();
        store
            .apply(
                Correction {
                    reading: "こうせい".into(),
                    accepted: "校正".into(),
                    rejected: None,
                    evidence: Evidence::Strong,
                },
                0,
                true,
            )
            .unwrap();
        let mut old = serde_json::to_value(&store).unwrap();
        for record in old["records"].as_object_mut().unwrap().values_mut() {
            record.as_object_mut().unwrap().remove("selection_count");
            record.as_object_mut().unwrap().remove("last_selected");
        }
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let mut loaded = Store::load(&path).unwrap();
        loaded.record_selection(selected("構成"), 0).unwrap();
        loaded.record_selection(selected("構成"), 0).unwrap();
        loaded.save(&path).unwrap();
        let loaded = Store::load(&path).unwrap();
        assert_eq!(loaded.preferences("ｺｳｾｲ"), ["構成", "校正"]);
        assert_eq!(loaded.vocabulary("こうせい"), ["校正"]);
        assert_eq!(
            loaded
                .records()
                .find(|r| r.selection_count > 0)
                .unwrap()
                .selection_count,
            2
        );
    }
    fn commit(value: &str) -> Commit {
        Commit {
            reading: "こうせい".into(),
            value: value.into(),
            words: vec![Word {
                reading: "こうせい".into(),
                value: value.into(),
            }],
            synthetic: false,
            transient: false,
        }
    }
    #[test]
    fn correction_requires_confirmed_deletion_and_same_reading() {
        let mut d = Detector::default();
        assert!(
            d.confirmed(1, 1, commit("構成"), Privacy::Normal, 0)
                .is_empty()
        );
        assert_eq!(d.deletion(1, 1, Evidence::Strong, 1), Some(1));
        assert_eq!(d.deletion(1, 0, Evidence::Strong, 2), Some(1));
        let learned = d.confirmed(2, 1, commit("校正"), Privacy::Normal, 3);
        assert_eq!(learned.len(), 1);
        assert_eq!(learned[0].rejected.as_deref(), Some("構成"));
    }
    #[test]
    fn transient_commits_are_never_correction_evidence() {
        for (old_transient, new_transient) in [(true, false), (false, true), (true, true)] {
            let mut detector = Detector::default();
            let mut old = commit("構成");
            old.transient = old_transient;
            detector.confirmed(1, 1, old, Privacy::Normal, 0);
            detector.deletion(1, 0, Evidence::Strong, 1);
            let mut new = commit("校正");
            new.transient = new_transient;
            assert!(detector.confirmed(2, 1, new, Privacy::Normal, 2).is_empty());
        }
    }
    #[test]
    fn partial_word_focus_timeouts_and_private_input_do_not_learn() {
        for (context, left, now, privacy) in [
            (2, 0, 2, Privacy::Normal),
            (1, 1, 2, Privacy::Normal),
            (1, 0, 61_000, Privacy::Normal),
            (1, 0, 2, Privacy::Private),
        ] {
            let mut d = Detector::default();
            d.confirmed(1, 1, commit("構成"), Privacy::Normal, 0);
            d.deletion(context, left, Evidence::Strong, 1);
            assert!(
                d.confirmed(2, context, commit("校正"), privacy, now)
                    .is_empty()
            );
        }
    }
    #[test]
    fn weak_evidence_never_rejects_previous_surface() {
        let mut d = Detector::default();
        d.confirmed(1, 1, commit("構成"), Privacy::Normal, 0);
        d.deletion(1, 0, Evidence::Weak, 1);
        assert!(
            d.confirmed(2, 1, commit("校正"), Privacy::Normal, 2)[0]
                .rejected
                .is_none()
        );
    }
    #[test]
    fn split_commits_are_accumulated_until_reading_matches() {
        let mut d = Detector::default();
        d.confirmed(1, 1, commit("構成"), Privacy::Normal, 0);
        d.deletion(1, 0, Evidence::Strong, 1);
        let mut a = commit("校");
        a.reading = "こう".into();
        a.words[0].reading = "こう".into();
        let mut b = commit("正");
        b.reading = "せい".into();
        b.words[0].reading = "せい".into();
        assert!(d.confirmed(2, 1, a, Privacy::Normal, 2).is_empty());
        assert_eq!(d.confirmed(3, 1, b, Privacy::Normal, 3).len(), 1);
    }
    #[test]
    fn undo_restores_preference_and_vocabulary() {
        let mut s = Store::default();
        let id = s
            .apply(
                Correction {
                    reading: reading_key("こうせい"),
                    accepted: "校正".into(),
                    rejected: Some("構成".into()),
                    evidence: Evidence::Strong,
                },
                0,
                true,
            )
            .unwrap();
        assert_eq!(s.preferred("ｺｳｾｲ", &["校正".into()]), Some("校正".into()));
        assert!(s.undo(id));
        assert!(s.vocabulary("こうせい").is_empty());
        assert!(!s.rejects("こうせい", "構成"));
    }
}
