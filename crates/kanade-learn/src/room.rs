// SPDX-License-Identifier: MIT
//! Which records give way when a full store takes up a new one.
use super::*;
use std::collections::BTreeSet;

/// How much a store holds at most.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub records: usize,
    pub bytes: usize,
    /// How many of the latest batches can be undone.
    pub receipts: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            records: MAX_RECORDS,
            bytes: MAX_STORE_BYTES,
            receipts: 1024,
        }
    }
}

/// How soon a record gives way, the smallest first. The ID at the end leaves
/// no two records equal, so the order does not depend on how it came about.
type Rank = (u8, u64, u64, u64);
/// An older copy of a correction that was made again. It only adds a count.
const DUPLICATE: u8 = 0;
/// A choice. The ones made least often go first, and among those the one
/// that was last made longest ago.
const CHOICE: u8 = 1;
/// A correction on weak evidence that added no vocabulary, the oldest first.
const WEAK: u8 = 2;
/// Vocabulary and corrections on strong evidence stay until nothing else is
/// left. Then the oldest goes first.
const KEPT: u8 = 3;

fn rank(record: &Record, duplicate: bool) -> Rank {
    if record.selection_count > 0 {
        let count = u64::from(record.selection_count);
        return (CHOICE, count, record.last_selected, record.id);
    }
    let class = if duplicate {
        DUPLICATE
    } else if record.vocabulary || record.correction.evidence == Evidence::Strong {
        KEPT
    } else {
        WEAK
    };
    (class, 0, 0, record.id)
}
/// Whether two records hold the same correction. Each time it was made left
/// a record of its own. One with another rejected spelling is not the same:
/// without it that spelling would be offered again.
fn same_correction(a: &Record, b: &Record) -> bool {
    a.selection_count == 0
        && b.selection_count == 0
        && a.vocabulary == b.vocabulary
        && a.correction == b.correction
}
/// Sorts the records of one correction together, in the order they were made.
fn copies_in_order(record: &Record) -> (&str, &str, Option<&str>, bool, bool, u64) {
    let correction = &record.correction;
    (
        &correction.reading,
        &correction.accepted,
        correction.rejected.as_deref(),
        correction.evidence == Evidence::Strong,
        record.vocabulary,
        record.id,
    )
}

/// Every record of a store by how soon it gives way. It is built when room is
/// first needed and then kept from one batch to the next, so that a full
/// store is not looked through for every choice. Whoever changes records
/// without a `Room` must drop it.
pub(super) type Ranks = BTreeSet<Rank>;

/// What one batch needs to know to make room for its records.
pub(super) struct Room<'a> {
    /// The size of the store in canonical form. Legacy data is measured only
    /// when a record is first put in: a batch of invalid or blocked words
    /// needs no encoding.
    pub bytes: Option<usize>,
    pub ranks: &'a mut Option<Ranks>,
    /// Batches that can still be undone. Their records stay, so that an undo
    /// finds what it takes back.
    receipts: &'a Receipts,
    /// The IDs of these records in order, once room was needed.
    held: Option<Vec<u64>>,
    /// The records that the batch itself selects, adds or takes back. They
    /// do not give way to each other either.
    pub own: Vec<u64>,
    /// The records that gave way to the batch.
    pub evicted: Vec<u64>,
}
impl<'a> Room<'a> {
    pub fn new(bytes: Option<usize>, ranks: &'a mut Option<Ranks>, receipts: &'a Receipts) -> Self {
        Self {
            bytes,
            ranks,
            receipts,
            held: None,
            own: vec![],
            evicted: vec![],
        }
    }
    pub fn measure(&mut self, store: &Store) -> io::Result<usize> {
        match self.bytes {
            Some(bytes) => Ok(bytes),
            None => Ok(*self.bytes.insert(serde_json::to_vec(store)?.len())),
        }
    }
}

impl Store {
    /// Puts a record in, in the place of the one that has its ID.
    pub(super) fn put(
        &mut self,
        record: Record,
        room: &mut Room<'_>,
    ) -> io::Result<Option<Record>> {
        let id = record.id;
        let bytes = room.measure(self)? + record_bytes(&record)?;
        let replaced = match self.records.get(&id) {
            Some(old) => record_bytes(old)?,
            // The first record of a store has no comma before it.
            None => usize::from(self.records.is_empty()),
        };
        room.bytes = Some(bytes - replaced);
        let previous = self.records.insert(id, record);
        let record = &self.records[&id];
        if previous.is_none() {
            let key = reading_key(&record.correction.reading);
            Arc::make_mut(self.index.entry(key).or_default())
                .ids
                .push(id);
        }
        if let Some(ranks) = room.ranks {
            if let Some(previous) = &previous {
                ranks.remove(&rank(previous, false));
            }
            ranks.insert(rank(record, false));
            // The copy that was the newest until now is an older one.
            if let Some(copy) = self.earlier_copy(record) {
                ranks.remove(&rank(copy, false));
                ranks.insert(rank(copy, true));
            }
        }
        Ok(previous)
    }
    /// Takes a record out.
    pub(super) fn take(&mut self, id: u64, room: &mut Room<'_>) -> io::Result<()> {
        let bytes = room.measure(self)?;
        let size = self.records.get(&id).map_or(Ok(0), record_bytes)?;
        let Some(record) = self.records.remove(&id) else {
            return Ok(());
        };
        // The last record of a store had no comma to give back.
        room.bytes = Some(bytes - size + usize::from(self.records.is_empty()));
        self.refresh_after_removal(&reading_key(&record.correction.reading));
        if let Some(ranks) = room.ranks {
            if !ranks.remove(&rank(&record, false)) {
                ranks.remove(&rank(&record, true));
            } else if let Some(copy) = self.earlier_copy(&record) {
                // With the newest copy gone, the one before it is the newest.
                ranks.remove(&rank(copy, true));
                ranks.insert(rank(copy, false));
            }
        }
        Ok(())
    }
    /// The newest of the records that hold the same correction as `record`
    /// and are older than it.
    fn earlier_copy(&self, record: &Record) -> Option<&Record> {
        if record.selection_count > 0 {
            return None;
        }
        let entry = self.index.get(&reading_key(&record.correction.reading))?;
        let older = entry.ids.iter().filter(|id| **id < record.id);
        older
            .filter_map(|id| self.records.get(id))
            .filter(|copy| same_correction(copy, record))
            .max_by_key(|copy| copy.id)
    }
    fn ranks(&self) -> Ranks {
        let mut ranks = Vec::with_capacity(self.records.len());
        let mut corrections: Vec<&Record> = vec![];
        for entry in self.index.values() {
            let records = entry.ids.iter().filter_map(|id| self.records.get(id));
            corrections.clear();
            for record in records {
                if record.selection_count > 0 {
                    ranks.push(rank(record, false));
                } else {
                    corrections.push(record);
                }
            }
            // Copies of one correction are next to each other, the newest last.
            corrections.sort_unstable_by(|a, b| copies_in_order(a).cmp(&copies_in_order(b)));
            for (at, record) in corrections.iter().enumerate() {
                let newer = corrections.get(at + 1);
                let duplicate = newer.is_some_and(|newer| same_correction(record, newer));
                ranks.push(rank(record, duplicate));
            }
        }
        ranks.into_iter().collect()
    }
    /// Lets the records that matter least give way until the store is within
    /// its limits. What the batch itself put in stays, and so does what a
    /// batch refers to that can still be undone. They are all chosen before
    /// the first one goes: `false`, and every record is still there, when the
    /// others together do not make enough room.
    pub(super) fn give_way(&mut self, room: &mut Room<'_>) -> io::Result<bool> {
        let mut count = self.records.len();
        let mut bytes = room.measure(self)?;
        let limits = self.limits;
        let full = |count, bytes| count > limits.records || bytes > limits.bytes;
        if !full(count, bytes) {
            return Ok(true);
        }
        let receipts = room.receipts;
        let held = room.held.get_or_insert_with(|| {
            let mut ids: Vec<u64> = receipts.values().flatten().map(Change::id).collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        });
        let ranks = room.ranks.get_or_insert_with(|| self.ranks());
        let mut chosen = vec![];
        for (_, _, _, id) in ranks.iter() {
            if room.own.contains(id) || held.binary_search(id).is_ok() {
                continue;
            }
            // A record of the batch stays, so each of these takes its comma
            // along.
            bytes -= record_bytes(&self.records[id])?;
            count -= 1;
            chosen.push(*id);
            if !full(count, bytes) {
                break;
            }
        }
        if full(count, bytes) {
            return Ok(false);
        }
        for id in &chosen {
            self.take(*id, room)?;
        }
        room.evicted.append(&mut chosen);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(value: &str) -> Word {
        Word {
            reading: "えらぶ".into(),
            value: value.into(),
        }
    }
    fn correction(accepted: &str, rejected: Option<&str>) -> Correction {
        Correction {
            reading: "なおす".into(),
            accepted: accepted.into(),
            rejected: rejected.map(Into::into),
            evidence: match rejected {
                Some(_) => Evidence::Strong,
                None => Evidence::Weak,
            },
        }
    }
    fn size(store: &Store) -> usize {
        serde_json::to_vec(store).unwrap().len()
    }

    /// Learns one batch after the other, as the learning thread does.
    #[derive(Default)]
    struct Session {
        store: Store,
        ranks: Option<Ranks>,
        receipts: Receipts,
    }
    impl Session {
        fn ids(&self) -> Vec<u64> {
            self.store.records.keys().copied().collect()
        }
        /// Returns the records that gave way, or `None` when something had
        /// to be left out.
        fn learn(&mut self, words: &[&str], corrections: &[Correction]) -> Option<Vec<u64>> {
            let words = words.iter().map(|value| word(value)).collect();
            let corrections = corrections.iter().map(|c| (c.clone(), false));
            let mut room = Room::new(None, &mut self.ranks, &self.receipts);
            let learned = self.store.learn(words, corrections, 0, &mut room);
            let bytes = room.bytes;
            self.check(bytes);
            let source = self.receipts.len() as u64 + 1;
            self.receipts.insert(source, learned.changes);
            (!learned.dropped).then_some(learned.evicted)
        }
        /// Takes a batch back and returns the records that changed.
        fn undo(&mut self, source: u64) -> Vec<u64> {
            let changes = self.receipts.remove(&source).unwrap();
            let mut room = Room::new(None, &mut self.ranks, &self.receipts);
            let changed = self.store.undo_batch(&changes, &mut room).unwrap();
            let bytes = room.bytes;
            self.check(bytes);
            changed
        }
        /// The size and the order that are kept up are those of the store,
        /// which is within its limits again.
        fn check(&self, bytes: Option<usize>) {
            assert_eq!(bytes, Some(size(&self.store)));
            assert!(bytes <= Some(self.store.limits.bytes));
            assert!(self.store.records.len() <= self.store.limits.records);
            if let Some(ranks) = &self.ranks {
                assert_eq!(*ranks, self.store.ranks());
            }
        }
    }

    #[test]
    fn records_give_way_in_the_order_of_what_is_lost_with_them() {
        let mut session = Session::default();
        let store = &mut session.store;
        let strong = correction("強い", Some("別"));
        let weak = correction("弱い", None);
        // 1 and 3 are made again as 5 and 4. Only 2 adds vocabulary.
        for (correction, vocabulary) in [
            (&strong, false),
            (&correction("語彙", None), true),
            (&weak, false),
            (&weak, false),
            (&strong, false),
        ] {
            store.apply(correction.clone(), 0, vocabulary).unwrap();
        }
        // 6 is made three times, 9 and then 10 once, and 11 twice.
        for value in ["三回", "三回", "三回", "一回", "次の一回", "二回", "二回"] {
            store.record_selection(word(value), 0).unwrap();
        }
        assert_eq!(session.ids(), [1, 2, 3, 4, 5, 6, 9, 10, 11]);
        session.store.limits.records = 9;
        let mut order = vec![];
        for new in ["い", "ろ", "は", "に", "ほ", "へ", "と", "ち", "り"] {
            order.extend(session.learn(&[new], &[]).unwrap());
        }
        assert_eq!(order, [1, 3, 9, 10, 11, 6, 4, 2, 5]);
        // All that is left can still be undone.
        let left = session.ids();
        assert_eq!(session.learn(&["ぬ"], &[]), None);
        assert_eq!(session.ids(), left);
    }

    #[test]
    fn a_correction_made_again_takes_the_place_of_its_older_copy() {
        let mut session = Session::default();
        let strong = correction("強い", Some("別"));
        session.store.apply(strong.clone(), 0, false).unwrap();
        session.store.record_selection(word("一回"), 0).unwrap();
        session.store.limits.records = 2;
        assert_eq!(session.learn(&[], &[strong]), Some(vec![1]));
        // One with another rejected spelling is not a copy of it.
        let other = correction("強い", Some("別の表記"));
        assert_eq!(
            session.learn(&[], std::slice::from_ref(&other)),
            Some(vec![2])
        );
        for rejected in ["別", "別の表記"] {
            assert!(session.store.rejects("なおす", rejected));
        }
        // The copy goes although the other correction is older.
        session.receipts.clear();
        assert_eq!(session.learn(&[], &[other]), Some(vec![4]));
        assert_eq!(session.ids(), [3, 5]);
    }

    #[test]
    fn an_older_copy_counts_again_once_the_newer_one_is_taken_back() {
        let mut session = Session::default();
        let strong = correction("強い", Some("別"));
        session.store.apply(strong.clone(), 0, false).unwrap();
        for value in ["一", "二"] {
            session.store.record_selection(word(value), 0).unwrap();
        }
        // The order is known from the first time that room is needed.
        session.store.limits.records = 3;
        assert_eq!(session.learn(&["三"], &[]), Some(vec![2]));
        session.store.limits.records = 4;
        assert_eq!(session.learn(&[], &[strong]), Some(vec![]));
        assert_eq!(session.undo(2), [5]);
        // So another choice goes before the correction that is left.
        session.store.limits.records = 3;
        assert_eq!(session.learn(&["四"], &[]), Some(vec![3]));
        assert_eq!(session.ids(), [1, 4, 6]);
    }

    #[test]
    fn the_words_of_a_batch_do_not_give_way_to_each_other() {
        let mut session = Session::default();
        for value in ["一", "二"] {
            session.store.record_selection(word(value), 0).unwrap();
        }
        session.store.limits.records = 2;
        // The oldest choice is made again after the new one.
        assert_eq!(session.learn(&["三", "一"], &[]), Some(vec![2]));
        assert_eq!(session.store.records[&1].selection_count, 2);
        // Once these cannot be undone, both go for two new ones. The third
        // finds only words of its own batch.
        session.receipts.clear();
        assert_eq!(session.learn(&["四", "五", "六"], &[]), None);
        assert_eq!(session.ids(), [5, 6]);
    }

    #[test]
    fn nothing_gives_way_to_a_record_that_does_not_fit_even_then() {
        let mut session = Session::default();
        for value in ["一", "二"] {
            session.store.record_selection(word(value), 0).unwrap();
        }
        assert_eq!(session.learn(&["三"], &[]), Some(vec![]));
        session.store.limits.bytes = size(&session.store);
        // This needs the room of all three, and the last can be undone.
        let long = "長".repeat(64);
        assert_eq!(session.learn(&[&long], &[]), None);
        assert_eq!(session.ids(), [1, 2, 3]);
        // One of the usual length needs the room of one.
        assert_eq!(session.learn(&["五"], &[]), Some(vec![1]));
        session.receipts.clear();
        assert_eq!(session.learn(&[&long], &[]), Some(vec![2, 3, 5]));
        assert_eq!(session.ids(), [6]);
    }

    #[test]
    fn the_size_stays_exact_while_a_store_is_empty() {
        let mut session = Session::default();
        assert_eq!(session.learn(&["一"], &[]), Some(vec![]));
        let one = size(&session.store);
        assert_eq!(session.undo(1), [1]);
        // The long word does not fit, and the other one only just does not.
        session.store.limits.bytes = one - 1;
        let long = "長".repeat(64);
        assert_eq!(session.learn(&[&long, "二"], &[]), None);
        assert!(session.ids().is_empty());
        session.store.limits.bytes = one;
        assert_eq!(session.learn(&[&long, "三"], &[]), None);
        assert_eq!(session.ids(), [5]);
    }

    #[test]
    fn a_choice_can_be_taken_back_to_what_was_longer() {
        let mut session = Session::default();
        session.store.record_selection(word("一"), 0).unwrap();
        // The time of a session that ran for long has more digits.
        let store = &mut session.store;
        store.record_selection(word("二"), u64::MAX).unwrap();
        assert_eq!(session.learn(&["二"], &[]), Some(vec![]));
        session.store.limits.bytes = size(&session.store);
        assert_eq!(session.undo(1), [2, 1]);
        assert_eq!(session.ids(), [2]);
        let record = &session.store.records[&2];
        assert_eq!((record.selection_count, record.last_selected), (1, 2));
        assert_eq!(record.time, u64::MAX);
    }
}
