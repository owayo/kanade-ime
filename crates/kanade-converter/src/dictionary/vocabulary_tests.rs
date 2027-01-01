// SPDX-License-Identifier: MIT
use super::{Dictionary, Word, new_readings};
use crate::ranked;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::Path};

// Removing just the declared additions must recover the pinned base
// byte for byte, including every homophone and all connection costs.
fn recover_base(dict: &Dictionary, additions: &[Word<'_>]) -> Dictionary {
    let mut next = additions.iter().peekable();
    let mut original = Vec::with_capacity(dict.len());
    for key in &dict.keys[1..] {
        let mut words = dict.words_for(key);
        if let Some(expected) = next.next_if(|w| w.reading == key.reading(&dict.text)) {
            let word = words.next().unwrap();
            assert!(words.next().is_none());
            assert!(word.surface == expected.surface);
            assert_eq!(
                (word.left, word.right, word.cost),
                (expected.left, expected.right, expected.cost)
            );
            for suffix in ["", "を", "の", "です", "について"] {
                let reading = format!("{}{suffix}", word.reading);
                let expected = format!("{}{suffix}", expected.surface);
                assert!(
                    matches(dict, &reading, &expected).0,
                    "new reading at row {}",
                    additions.len() - next.len()
                );
            }
        } else {
            original.extend(words);
        }
    }
    assert!(next.next().is_none());
    let base = Dictionary::from_words(dict.dimension, dict.connections.clone(), original).unwrap();
    let digest: String = Sha256::digest(base.image().unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        digest,
        include_str!("../../../../data/kanade-base.sha256").trim()
    );
    base
}

fn check_completions(base: &Dictionary, dict: &Dictionary, additions: &[Word<'_>]) {
    let mut seen = BTreeSet::new();
    for (row, word) in additions.iter().enumerate() {
        for (len, (end, _)) in word.reading.char_indices().enumerate().skip(1) {
            let prefix = &word.reading[..end];
            if !seen.insert(prefix) {
                continue;
            }
            let before = base.completions(prefix, 9);
            let after = dict.completions(prefix, 9);
            if len <= 2 {
                assert!(
                    before
                        .iter()
                        .map(|w| w.surface)
                        .eq(after.iter().map(|w| w.surface)),
                    "short prefix at row {}",
                    row + 1
                );
            } else if let Some(first) = before.first() {
                assert!(
                    after.iter().any(|w| w.surface == first.surface),
                    "lost previous first suggestion at row {}",
                    row + 1
                );
            }
        }
    }
}

fn matches(dict: &Dictionary, reading: &str, expected: &str) -> (bool, bool) {
    let result = ranked(dict, reading, 9).unwrap();
    assert!(!result.truncated && !result.candidates.is_empty());
    (
        result.candidates[0].surface == expected,
        result
            .candidates
            .iter()
            .any(|item| item.surface == expected),
    )
}

fn compare(base: &Dictionary, dict: &Dictionary, cases: &str, minimum: (usize, usize)) {
    let mut first = 0;
    let mut page = 0;
    for (i, row) in cases.lines().enumerate() {
        let (reading, expected) = row.split_once('\t').unwrap();
        let before = matches(base, reading, expected);
        let after = matches(dict, reading, expected);
        assert!(!before.0 || after.0, "lost first choice at row {}", i + 1);
        assert!(!before.1 || after.1, "lost candidate at row {}", i + 1);
        first += usize::from(after.0);
        page += usize::from(after.1);
    }
    assert!(
        first >= minimum.0 && page >= minimum.1,
        "first {first}, top nine {page}"
    );
}

#[test]
fn bundled_vocabulary_preserves_base_and_sentence_conversions() {
    let archive = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/kanade.knd.gz");
    let bytes = Dictionary::unpack_distribution(&archive).unwrap();
    let dict = Dictionary::open_indexed(&bytes).unwrap();
    let rows = include_str!("../../../../data/kanade-words.tsv");
    let additions = new_readings(rows, dict.dimension).unwrap();
    let base = recover_base(&dict, &additions);
    check_completions(&base, &dict, &additions);
    compare(
        &base,
        &dict,
        include_str!("../../../../eval/dictionary-sentences.tsv"),
        (51, 59),
    );
    compare(
        &base,
        &dict,
        include_str!("../../../../eval/dictionary-controls.tsv"),
        (17, 21),
    );
}
