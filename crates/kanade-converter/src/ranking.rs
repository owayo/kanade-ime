// SPDX-License-Identifier: MIT
//! Apply a bounded preference for common spellings after exact lattice search.
//! Only the surface is scored. The underlying segmentation and path cost stay intact.
use crate::{Candidate, Conversion, Dictionary, SearchError, convert, search::MAX_LIMIT};
use aho_corasick::AhoCorasick;
use std::sync::LazyLock;

// One preference per sentence, even for overlapping phrases. This way a
// repeated phrase cannot outweigh an arbitrarily large connection penalty.
const PREFERENCE: i64 = 2400;
static SPELLINGS: LazyLock<AhoCorasick> = LazyLock::new(|| {
    let phrases = include_str!("../../../data/collocation.txt")
        .lines()
        .chain(include_str!("../../../data/phrases.txt").lines());
    let preferred = include_str!("../../../data/aux_dictionary.tsv")
        .lines()
        .filter(|line| !line.starts_with('#'))
        // A zero offset only introduces a spelling. It gives no reason to promote it.
        .filter_map(|line| {
            let mut row = line.split('\t');
            let reading = row.next()?;
            let spelling = row.next()?;
            let base = row.next()?;
            let offset = row.nth(1)?.parse::<i32>().ok()?;
            (base == reading && offset < 0).then_some(spelling)
        });
    AhoCorasick::new(phrases.chain(preferred).filter(|s| !s.is_empty()))
        .expect("embedded dictionary phrases")
});

fn score(candidate: &Candidate) -> i64 {
    if SPELLINGS.is_match(&candidate.surface) {
        candidate.cost - PREFERENCE
    } else {
        candidate.cost
    }
}

/// Return a prefix of a single ranking, regardless of the requested list size.
/// Use [convert] directly when verifying exact path costs against an oracle.
pub fn ranked(dict: &Dictionary, reading: &str, limit: usize) -> Result<Conversion, SearchError> {
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(SearchError::InvalidLimit);
    }
    let mut result = convert(dict, reading, MAX_LIMIT)?;
    result.candidates.sort_by_cached_key(score);
    result.candidates.truncate(limit);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phrase_can_cross_a_boundary_and_short_lists_keep_the_same_winner() {
        let dict = Dictionary::parse(
            "1\n0\n",
            &["かぜを\t0\t0\t1\t風を\nかぜを\t0\t0\t19\t風邪を\nひく\t0\t0\t1\tひく\n"],
        )
        .unwrap();
        let input = "かぜをひく";
        assert_eq!(
            convert(&dict, input, 1).unwrap().candidates[0].surface,
            "風をひく"
        );
        let result = ranked(&dict, input, 9).unwrap();
        assert_eq!(result.candidates[0].surface, "風邪をひく");
        assert_eq!(result.candidates[0].cost, 20);
        assert_eq!(result.candidates[0].segments.len(), 2);
        for limit in 1..=9 {
            assert!(
                result
                    .candidates
                    .starts_with(&ranked(&dict, input, limit).unwrap().candidates)
            );
        }
        for limit in [0, 10] {
            assert!(matches!(
                ranked(&dict, input, limit),
                Err(SearchError::InvalidLimit)
            ));
        }
    }

    #[test]
    fn overlapping_phrases_do_not_stack() {
        let candidate = Candidate {
            surface: "食事をしたにも食事をした".into(),
            cost: PREFERENCE + 1,
            segments: vec![],
        };
        assert_eq!(score(&candidate), 1);
    }
}
