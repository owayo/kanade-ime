// SPDX-License-Identifier: MIT
//! Hiragana that a search leaves as the converter displayed it.
//!
//! The weights learned mostly from encyclopedic text. There a katakana name
//! is followed by another name far more often than by an honorific or a
//! polite ending, so beside katakana they score `サンデス` above `さんです`
//! and a name of three parts above a name and `さん`. The converter's
//! dictionary knows those words, and a search that respells several segments
//! at once would undo them. One hiragana is left to the weights: the
//! converter often cuts an unknown foreign word there. So is a segment
//! displayed in hiragana alone, which can be a word that the dictionary lacks.
//!
//! With those words kept, the weights turn to the name instead and write it
//! in hiragana, so katakana of the display stays katakana or becomes kanji.

/// Hiragana in a row, displayed directly after katakana, keep their spelling.
const AFTER_KATAKANA: usize = 2;
/// Hiragana of a display with other characters that no spelling writes in
/// katakana.
const AFTER_STEM: usize = 2;
/// Katakana of the display that no spelling writes in hiragana.
const KATAKANA: usize = 2;

fn hiragana(c: char) -> bool {
    ('ぁ'..='ゖ').contains(&c)
}

fn katakana(c: char) -> bool {
    matches!(c, 'ァ'..='ヺ' | 'ー')
}

// How many kana of `shown` the other spelling writes in the other script, as
// far from either end as the two agree otherwise. `other` gives a kana of the
// script that is counted in the other script.
fn respelled(shown: &[char], spelling: &[char], other: fn(char) -> Option<char>) -> usize {
    fn count<'a>(
        shown: impl Iterator<Item = &'a char>,
        spelling: impl Iterator<Item = &'a char>,
        other: fn(char) -> Option<char>,
    ) -> usize {
        let mut count = 0;
        for (&old, &new) in shown.zip(spelling) {
            if other(old) == Some(new) {
                count += 1;
            } else if old != new {
                break;
            }
        }
        count
    }
    count(shown.iter(), spelling.iter(), other).max(count(
        shown.iter().rev(),
        spelling.iter().rev(),
        other,
    ))
}

fn as_katakana(c: char) -> Option<char> {
    hiragana(c).then(|| char::from_u32(u32::from(c) + 0x60))?
}

fn as_hiragana(c: char) -> Option<char> {
    ('ァ'..='ヶ')
        .contains(&c)
        .then(|| char::from_u32(u32::from(c) - 0x60))?
}

/// Whether a search may write `spelling` for `shown`, the displayed spellings
/// of one segment or of several in a row. `before` is the character displayed
/// ahead of them.
///
/// The hiragana after katakana are looked for in the spelling, segment by
/// segment and in order, so the word before them may be respelled.
pub(super) fn respellable(shown: &[&str], spelling: &str, mut before: Option<char>) -> bool {
    let spelling: Vec<char> = spelling.chars().collect();
    let whole: Vec<char> = shown.iter().flat_map(|segment| segment.chars()).collect();
    if respelled(&whole, &spelling, as_katakana) >= AFTER_STEM
        && !whole.iter().copied().all(hiragana)
    {
        return false;
    }
    if respelled(&whole, &spelling, as_hiragana) >= KATAKANA {
        return false;
    }
    let mut rest: &[char] = &spelling;
    for segment in shown {
        let segment: Vec<char> = segment.chars().collect();
        let mut at = 0;
        while at < segment.len() {
            let run = segment[at..].iter().take_while(|c| hiragana(**c)).count();
            let previous = if at == 0 {
                before
            } else {
                Some(segment[at - 1])
            };
            if run >= AFTER_KATAKANA && previous.is_some_and(katakana) {
                let kept = &segment[at..at + run];
                let Some(found) = rest.windows(run).position(|window| window == kept) else {
                    return false;
                };
                rest = &rest[found + run..];
            }
            at += run.max(1);
        }
        before = segment.last().copied().or(before);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::respellable;

    #[test]
    fn words_after_katakana_keep_their_hiragana() {
        // An honorific and a polite ending after a name, in the name's
        // segment and in the next one.
        assert!(!respellable(&["ジョンさん"], "ジョンサン", None));
        assert!(!respellable(&["プレゼンです"], "プレゼンデス", Some('は')));
        assert!(!respellable(&["さんです"], "サンデス", Some('ス')));
        assert!(!respellable(&["さんに"], "三に", Some('ズ')));
        assert!(!respellable(&["さんに"], "3に", Some('ー')));
        assert!(!respellable(&["スミスさんですね"], "スミス三ですね", None));
        assert!(!respellable(&["スミス", "さん"], "スミス三", None));
        // The same words keep their place when the names around them are respelled.
        assert!(respellable(&["ロバートさんと"], "ロヴァートさんと", None));
        assert!(respellable(&["メアリーさんが"], "メアリさんが", Some('、')));
        assert!(respellable(&["マリさんと絵美"], "真理さんと恵美", None));
        assert!(respellable(&["マリさんと", "絵美"], "真理さんと恵美", None));
        // After anything but katakana, hiragana may become kanji.
        assert!(respellable(&["さんに"], "三に", Some('第')));
        assert!(respellable(&["こうえんで"], "公園で", Some('の')));
        assert!(respellable(
            &["ジョンさん", "こうえんで"],
            "ジョンさん公園で",
            None
        ));
        // The price: hiragana that should have been kanji stay there as well.
        assert!(!respellable(&["テレビきょく"], "テレビ局", None));
    }

    #[test]
    fn hiragana_after_other_characters_are_not_written_in_katakana() {
        assert!(!respellable(
            &["杏奈ちゃんです"],
            "アンナチャンです",
            Some('の')
        ));
        assert!(respellable(
            &["杏奈ちゃんです"],
            "アンナちゃんです",
            Some('の')
        ));
        assert!(!respellable(&["食べもの"], "タベモノ", None));
        assert!(!respellable(
            &["ジョンさん", "こんにちは"],
            "ジョンサン今日は",
            None
        ));
        // Kanji are left to the weights.
        assert!(respellable(&["東京で"], "トウキョウで", None));
        assert!(respellable(&["甲斐"], "カイ", Some('の')));
    }

    #[test]
    fn katakana_of_the_display_is_not_written_in_hiragana() {
        assert!(!respellable(&["アリシア"], "ありしあ", None));
        assert!(!respellable(
            &["イーサン", "さんからです"],
            "イーさんさんからです",
            Some('は')
        ));
        assert!(respellable(&["コウエン"], "公園", Some('の')));
        assert!(respellable(&["スミス"], "スミッス", None));
    }

    #[test]
    fn a_word_that_the_dictionary_lacks_may_become_katakana() {
        // The converter cut a foreign word before a particle that is none.
        assert!(respellable(&["クリスチャンか"], "クリスチャンカ", None));
        assert!(respellable(&["種た"], "シュタ", Some('の')));
        // It displayed a word in hiragana alone.
        assert!(respellable(&["ある"], "アル", Some('は')));
        assert!(respellable(
            &["くららさんですけど"],
            "クララさんですけど",
            None
        ));
        assert!(respellable(&["ばずった"], "バズった", Some('、')));
        // Not after katakana of the display: the converter knew that word.
        assert!(!respellable(&["ある"], "アル", Some('シ')));
    }
}
