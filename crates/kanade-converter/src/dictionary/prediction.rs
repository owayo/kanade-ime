// SPDX-License-Identifier: MIT
//! Rank every completion of a prefix without walking all its words on each key.
//! Keep the nine cheapest distinct surfaces per block. A discarded spelling
//! has at least nine better *distinct* spellings in its own block, so it
//! cannot enter the top nine of any union of complete blocks.
mod prebuilt;

use super::{Dictionary, Word};
use std::ops::Range;

const BLOCK_WORDS: usize = 128;
const MAX_CHOICES: usize = 9;

pub(super) struct Block {
    keys: Range<usize>,
    choices: Box<[Rank]>,
}

#[derive(Clone, Copy)]
struct Rank {
    cost: i32,
    key: u32,
    entry: u32,
    start: u32,
}

impl Rank {
    fn word(self, dict: &Dictionary) -> Word<'_> {
        let entry = &dict.entries[self.entry as usize];
        Word {
            reading: dict.keys[self.key as usize].reading(&dict.text),
            surface: &dict.text[self.start as usize..][..usize::from(entry.len)],
            left: entry.left,
            right: entry.right,
            cost: entry.cost,
        }
    }
}

impl Dictionary {
    /// Prepare immutable summaries at startup, outside synchronous input.
    pub fn prepare_predictions(&self) {
        self.predictions.get_or_init(|| {
            let mut blocks = Vec::new();
            let mut start = 0;
            while start < self.keys.len() {
                // Never split a reading. Even a single key with many words
                // becomes a complete block, never a large partial scan.
                let mut end = start + 1;
                let mut count = usize::from(self.keys[start].count);
                while let Some(key) = self.keys.get(end) {
                    count += usize::from(key.count);
                    if count > BLOCK_WORDS {
                        break;
                    }
                    end += 1;
                }
                let keys = start..end;
                let mut choices = Vec::with_capacity(MAX_CHOICES + 1);
                self.rank_keys(keys.clone(), &mut choices);
                blocks.push(Block {
                    keys,
                    choices: choices.into_boxed_slice(),
                });
                start = end;
            }
            blocks
        });
    }

    /// Stable insertion in dictionary order. Equal costs keep the first row.
    fn rank_word(&self, top: &mut Vec<Rank>, rank: Rank) {
        if top.len() == MAX_CHOICES && rank.cost >= top[MAX_CHOICES - 1].cost {
            return;
        }
        let value = rank.word(self).surface;
        if let Some(old) = top.iter().position(|r| r.word(self).surface == value) {
            if top[old].cost <= rank.cost {
                return;
            }
            top.remove(old);
        }
        let at = top.partition_point(|r| r.cost <= rank.cost);
        top.insert(at, rank);
        top.truncate(MAX_CHOICES);
    }

    fn rank_keys(&self, keys: Range<usize>, top: &mut Vec<Rank>) {
        for i in keys {
            let key = &self.keys[i];
            if key.len > 96 {
                continue;
            }
            let mut offset = key.text + u32::from(key.len);
            for (j, word) in self.words_for(key).enumerate() {
                if word.surface.len() <= 96 {
                    let cost = i32::from(word.cost)
                        + i32::from(self.connection(0, word.left))
                        + i32::from(self.connection(word.right, 0));
                    self.rank_word(
                        top,
                        Rank {
                            cost,
                            key: i as u32,
                            entry: key.words + j as u32,
                            start: offset,
                        },
                    );
                }
                offset += word.surface.len() as u32;
            }
        }
    }

    /// Longer readings only. The two partial blocks together require at most
    /// 254 word visits, regardless of how common the prefix is.
    pub fn completions(&self, prefix: &str, limit: usize) -> Vec<Word<'_>> {
        if prefix.is_empty() || limit == 0 {
            return Vec::new();
        }
        let start = self
            .keys
            .partition_point(|k| k.reading(&self.text) <= prefix);
        let end = start
            + self.keys[start..].partition_point(|k| k.reading(&self.text).starts_with(prefix));
        if start == end {
            return Vec::new();
        }
        self.prepare_predictions();
        let blocks = self.predictions.get().expect("prepared predictions");
        let first = blocks.partition_point(|b| b.keys.end <= start);
        let mut top = Vec::with_capacity(MAX_CHOICES + 1);
        for block in &blocks[first..] {
            if block.keys.start >= end {
                break;
            }
            if start <= block.keys.start && block.keys.end <= end {
                for &rank in &block.choices {
                    self.rank_word(&mut top, rank);
                }
            } else {
                self.rank_keys(
                    start.max(block.keys.start)..end.min(block.keys.end),
                    &mut top,
                );
            }
        }
        top.into_iter()
            .take(limit)
            .map(|rank| rank.word(self))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefix_boundaries_duplicates_and_late_readings_match_exhaustive_ranking() {
        use std::fmt::Write;
        let mut rows = String::new();
        for n in 0..900 {
            let prefix = if n < 30 {
                "あ"
            } else if n < 812 {
                "か"
            } else {
                "き"
            };
            writeln!(rows, "{prefix}{n:03}\t0\t0\t{}\t語{}", 902 - n, n % 35).unwrap();
        }
        for n in 0..300 {
            writeln!(rows, "か999\t0\t0\t{}\t別{n}", 300 - n).unwrap();
        }
        let dict = Dictionary::parse("1\n0\n", &[&rows]).unwrap();
        for prefix in ["あ", "か", "か0", "か1", "か81", "か9", "き", "ん"] {
            let mut expected: Vec<_> = dict
                .keys
                .iter()
                .flat_map(|k| dict.words_for(k))
                .filter(|w| w.reading.starts_with(prefix) && w.reading != prefix)
                .collect();
            expected.sort_by_key(|w| w.cost);
            let mut seen = std::collections::HashSet::new();
            expected.retain(|w| seen.insert(w.surface));
            for limit in 1..=10 {
                let got = dict.completions(prefix, limit);
                assert!(
                    got.iter().map(|w| (w.reading, w.surface)).eq(expected
                        .iter()
                        .take(limit.min(9))
                        .map(|w| (w.reading, w.surface)))
                );
            }
        }
    }
}
