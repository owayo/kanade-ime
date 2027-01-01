// SPDX-License-Identifier: MIT
//! Apply a bounded preference for common spellings after exact lattice search.
//! Only the surface is scored. The underlying segmentation and path cost stay intact.
use crate::{
    Candidate, Conversion, Dictionary, SearchError,
    search::{MAX_LIMIT, ranking_pool},
};
use aho_corasick::AhoCorasick;
use std::sync::LazyLock;

// A common phrase can appear in every candidate. Let one other distinct
// phrase break the tie, without accumulating credit for repetition.
const PREFERENCE: i64 = 2400;
const SECOND_PREFERENCE: i64 = PREFERENCE / 4;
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

static SUPPLEMENTARY: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::new(include_str!("../../../data/supplementary-phrases.txt").lines())
        .expect("supplementary dictionary phrases")
});

fn score(candidate: &Candidate) -> i64 {
    let mut matches = SPELLINGS.find_iter(&candidate.surface);
    let Some(first) = matches.next() else {
        return candidate.cost;
    };
    // find_iter skips overlapping matches. The same pattern must not win
    // twice, even when the two occurrences are far apart.
    let mut cost = candidate.cost - PREFERENCE;
    if matches.any(|next| next.pattern() != first.pattern()) {
        cost -= SECOND_PREFERENCE;
    }
    cost
}

/// Return a prefix of a single ranking, regardless of the requested list size.
/// Use [crate::convert] directly when verifying exact path costs against an oracle.
pub fn ranked(dict: &Dictionary, reading: &str, limit: usize) -> Result<Conversion, SearchError> {
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(SearchError::InvalidLimit);
    }
    let mut result = ranking_pool(dict, reading)?;
    // Decide once for the entire pool, before truncating. An unrelated match
    // shared by both spellings must not dilute the original preference.
    let candidates = &mut result.candidates;
    if candidates.len() > 1 {
        if candidates.iter().any(|c| SPELLINGS.is_match(&c.surface)) {
            candidates.sort_by_cached_key(score);
        } else {
            candidates.sort_by_cached_key(|c| {
                c.cost - i64::from(SUPPLEMENTARY.is_match(&c.surface)) * PREFERENCE
            });
        }
    }
    result.candidates.truncate(limit);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert;

    #[test]
    fn supplementary_phrases_change_order_only_once_and_preserve_costs() {
        let dict = Dictionary::parse(
            "1\n0\n",
            &["ひをよわめる\t0\t0\t1\t日を弱める\nひをよわめる\t0\t0\t451\t火を弱める\n"],
        )
        .unwrap();
        for limit in [1, 9] {
            let result = ranked(&dict, "ひをよわめる", limit).unwrap();
            assert_eq!(result.candidates[0].surface, "火を弱める");
            assert_eq!(result.candidates[0].cost, 451);
        }
        let dict = Dictionary::parse(
            "1\n0\n",
            &["ひをよわめる\t0\t0\t1\t日を弱める\nひをよわめる\t0\t0\t1501\t火を弱める\n"],
        )
        .unwrap();
        let result = ranked(&dict, "ひをよわめるひをよわめる", 9).unwrap();
        assert_ne!(result.candidates[0].surface, "火を弱める火を弱める");
    }

    #[test]
    fn a_shared_or_overlapping_supplement_cannot_mask_a_primary_phrase() {
        let dict = Dictionary::parse(
            "1\n0\n",
            &["おゆがわく\t0\t0\t1\tお湯が湧く\nおゆがわく\t0\t0\t901\tお湯が沸く\n\
               ひをよわめる\t0\t0\t1\t火を弱める\n\
               うすいこおりがはる\t0\t0\t1\t薄い氷が貼る\nうすいこおりがはる\t0\t0\t901\t薄い氷が張る\n"],
        )
        .unwrap();
        for (reading, expected) in [
            ("おゆがわくひをよわめる", "お湯が沸く火を弱める"),
            ("うすいこおりがはる", "薄い氷が張る"),
        ] {
            assert_eq!(
                ranked(&dict, reading, 1).unwrap().candidates[0].surface,
                expected
            );
        }
    }

    #[test]
    fn a_short_phrase_can_recover_a_spelling_beyond_the_first_page() {
        let mut words = String::new();
        for (i, spelling) in [
            "上", "神", "髪", "加味", "かみ", "カミ", "噛み", "守", "香美", "紙",
        ]
        .iter()
        .enumerate()
        {
            words.push_str(&format!("かみ\t0\t0\t{i}\t{spelling}\n"));
        }
        words.push_str("にかく\t0\t0\t1\tに書く\n");
        let dict = Dictionary::parse("1\n0\n", &[&words]).unwrap();
        let input = "かみにかく";
        let exact = convert(&dict, input, 9).unwrap();
        assert!(!exact.candidates.iter().any(|c| c.surface == "紙に書く"));
        assert!(matches!(
            convert(&dict, input, 10),
            Err(SearchError::InvalidLimit)
        ));
        let result = ranked(&dict, input, 9).unwrap();
        assert!(!result.truncated);
        assert_eq!(result.candidates.len(), 9);
        assert_eq!(result.candidates[0].surface, "紙に書く");
        assert_eq!(
            ranked(&dict, input, 1).unwrap().candidates[0].surface,
            "紙に書く"
        );
    }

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

    #[test]
    fn a_shared_phrase_does_not_mask_an_independent_choice() {
        let dict = Dictionary::parse(
            "1\n0\n",
            &["しょくじをしたあとで\t0\t0\t1\t食事をした後で\nかぜをひく\t0\t0\t1\t風をひく\nかぜをひく\t0\t0\t321\t風邪をひく\n"],
        )
        .unwrap();
        let ranked = ranked(&dict, "しょくじをしたあとでかぜをひく", 2).unwrap();
        assert_eq!(ranked.candidates[0].surface, "食事をした後で風邪をひく");
        assert_eq!(ranked.candidates[0].cost, 322);
        assert_eq!(ranked.candidates[1].surface, "食事をした後で風をひく");
    }

    #[test]
    fn repetition_earns_nothing_and_three_phrases_cannot_beat_the_cap() {
        let value = |surface: &str| {
            score(&Candidate {
                surface: surface.into(),
                cost: PREFERENCE + SECOND_PREFERENCE,
                segments: vec![],
            })
        };
        assert_eq!(value("食事をした。食事をした"), SECOND_PREFERENCE);
        assert_eq!(value("食事をした。風邪をひく。猫を飼いたい"), 0);
    }
}
