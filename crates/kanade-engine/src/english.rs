// SPDX-License-Identifier: MIT
use kanade_ipc::{Key, MOD_SHIFT, SpecialKey};
use kanade_session::Snapshot;

const SOURCE: &str = include_str!("../data/english-spellings.tsv");

pub(super) struct Spellings {
    readings: &'static [[u8; 4]],
    latin: &'static [[u8; 4]],
}

impl Spellings {
    pub(super) const fn bundled() -> &'static Self {
        static INDEX: Spellings = Spellings {
            readings: include_bytes!(concat!(env!("OUT_DIR"), "/readings.bin"))
                .as_chunks()
                .0,
            latin: include_bytes!(concat!(env!("OUT_DIR"), "/latin.bin"))
                .as_chunks()
                .0,
        };
        &INDEX
    }

    pub(super) fn lookup(&self, reading: &str) -> Option<&'static str> {
        if reading.len() > 48 * 6 {
            return None;
        }
        let key = hasami::kana::reading_key(reading);
        let row = |offset| {
            SOURCE[u32::from_le_bytes(offset) as usize..]
                .split_once('\t')
                .unwrap()
        };
        let i = self
            .readings
            .binary_search_by(|&offset| row(offset).0.cmp(&key))
            .ok()?;
        row(self.readings[i]).1.lines().next()
    }

    pub(super) fn literal(&self, spelling: &str) -> Option<&'static str> {
        let word = |offset| {
            SOURCE[u32::from_le_bytes(offset) as usize..]
                .split(['\t', '\n'])
                .next()
                .unwrap()
        };
        // Only the stored word is folded. The caller already supplies a lowercase key.
        let i = self
            .latin
            .binary_search_by(|&offset| {
                word(offset)
                    .bytes()
                    .map(|b| b.to_ascii_lowercase())
                    .cmp(spelling.bytes())
            })
            .ok()?;
        Some(word(self.latin[i]))
    }
}

/// Only uninterrupted ASCII typing at the end of the current composition.
/// A kana edit can delete several romaji keys at once, so discard the hint
/// when the backend edits the preedit rather than guessing the remaining keys.
pub(super) fn update_literal(
    spelling: &mut Option<String>,
    before: &Snapshot,
    after: &Snapshot,
    key: &Key,
) {
    if after.preedit.segments.is_empty() || !after.consumed {
        *spelling = None;
        return;
    }
    if after.converting {
        return;
    }
    if key.special != SpecialKey::None as i32
        || key.modifiers & !MOD_SHIFT != 0
        || key.text.is_empty()
        || !key.text.bytes().all(|b| b.is_ascii_alphabetic())
    {
        *spelling = None;
        return;
    }
    if before.preedit.segments.is_empty() || after.commit.is_some() {
        *spelling = Some(String::new());
    }
    if let Some(word) = spelling {
        if word.len() + key.text.len() <= 64 {
            word.extend(key.text.bytes().map(|b| char::from(b.to_ascii_lowercase())));
        } else {
            *spelling = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_index_matches_every_spelling_and_reading() {
        use std::collections::BTreeMap;

        const INDEX: &Spellings = Spellings::bundled();
        let readings: BTreeMap<_, _> = include_str!("../data/english-spellings.tsv")
            .lines()
            .map(|line| line.split_once('\t').unwrap())
            .collect();
        let mut latin = BTreeMap::new();
        for (&reading, &row) in &readings {
            for input in [reading, &format!("{reading}!")] {
                let key = hasami::kana::reading_key(input);
                assert_eq!(INDEX.lookup(input), readings.get(key.as_str()).copied());
            }
            for word in row.split('\t') {
                let key = word.to_ascii_lowercase();
                if word != key {
                    latin.insert(key, word);
                } else {
                    latin.entry(key).or_insert(word);
                }
            }
        }
        for key in latin.keys() {
            for input in [key, &key.to_ascii_uppercase(), &format!("{key}!")] {
                assert_eq!(INDEX.literal(input), latin.get(input).copied());
            }
        }
    }

    #[test]
    fn exact_readings_keep_case_and_distinct_homophones() {
        let data = Spellings::bundled();
        for key in ["まんでー", "マンデー", "ﾏﾝﾃﾞｰ", "まんでい"] {
            assert_eq!(data.lookup(key).unwrap().split('\t').next(), Some("Monday"));
        }
        for (key, expected) in [
            ("さんでー", "Sunday"),
            ("せぷてんばー", "September"),
            ("こーひー", "coffee"),
            ("ぐーぐる", "Google"),
            ("らいと", "light"),
            ("らいと", "right"),
        ] {
            assert!(data.lookup(key).unwrap().split('\t').any(|w| w == expected));
        }
        assert!(data.lookup("まんでーにいく").is_none());
    }
}
