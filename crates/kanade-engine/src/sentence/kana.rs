// SPDX-License-Identifier: MIT
//! Kana that a search leaves as the converter displayed them.
//!
//! The weights learned mostly from encyclopedic text. There a katakana name
//! is followed by another name, a number or a noun far more often than by an
//! honorific or a polite ending, so beside katakana they score `サンデス`
//! above `さんです` and `3` above `さん`. The converter's dictionary knows
//! those words, and a search that respells several segments at once would
//! undo them.
//!
//! A search is therefore not offered katakana for hiragana that the converter
//! attached to a word, or any other spelling for the honorific after a
//! katakana name. With those kept, the weights turn to the name instead and
//! write it in hiragana, so katakana of the display stays katakana or becomes
//! kanji. Everything else is left to the weights: one kana, where the
//! converter often cuts a foreign word that it does not know; a segment
//! displayed in hiragana alone, which can be a word that the dictionary
//! lacks; and kanji for hiragana, also after katakana.

/// Hiragana that the converter attached to a word, of which no spelling
/// writes this many in katakana.
const HIRAGANA: usize = 2;
/// Katakana of the display, of which no spelling writes this many in hiragana.
const KATAKANA: usize = 2;
/// The honorific. After katakana its homophones are frequent in an
/// encyclopedia: a number, a mountain, an acid, a product.
const HONORIFIC: [char; 2] = ['さ', 'ん'];

pub(super) fn hiragana(c: char) -> bool {
    ('ぁ'..='ゖ').contains(&c)
}

/// A standalone kanji can lose its spelling when the search corrects
/// a neighbouring word. Do not count particles or a different kanji.
pub(super) fn drops_word(shown: &str, spelling: &str) -> bool {
    let mut chars = shown.chars();
    matches!(chars.next(), Some('一'..='鿿'))
        && chars.next().is_none()
        && !spelling.is_empty()
        && (spelling.chars().all(hiragana) || spelling.chars().all(katakana))
}

/// A neighbouring noun without an inflection or a particle.
pub(super) fn bare_compound(word: &str) -> bool {
    word.chars().count() >= 2 && word.chars().all(|c| matches!(c, '一'..='鿿'))
}

/// Two kanji with an attached ending. Bare homophones are still ranked
/// with the ordinary dictionary costs.
pub(super) fn inflected_compound(word: &str) -> bool {
    let mut chars = word.chars();
    matches!(chars.next(), Some('一'..='鿿'))
        && matches!(chars.next(), Some('一'..='鿿'))
        && !chars.as_str().is_empty()
        && chars.all(hiragana)
}

/// The candidate either inserts kanji into the kana following a retained
/// stem, or spells out part of a prefixed compound in kana.
pub(super) fn changes_script_inside(shown: &str, spelling: &str) -> bool {
    let kanji = |c| matches!(c, '一'..='鿿');
    let Some(first) = shown.chars().next() else {
        return false;
    };
    let Some(rest) = spelling.strip_prefix(first) else {
        return false;
    };
    let tail = &shown[first.len_utf8()..];
    if kanji(first) {
        !tail.is_empty() && tail.chars().all(hiragana) && rest.contains(kanji)
    } else {
        hiragana(first)
            && tail.chars().take(2).filter(|&c| kanji(c)).count() == 2
            && rest.starts_with(hiragana)
            && rest.chars().filter(|&c| kanji(c)).count()
                < tail.chars().filter(|&c| kanji(c)).count()
    }
}

/// A single kanji stem with its kana ending left intact, e.g. 泳ぐ → およぐ.
/// A competing kanji spelling is still a normal conversion.
pub(super) fn drops_stem(shown: &str, spelling: &str) -> bool {
    let mut chars = shown.chars();
    matches!(chars.next(), Some('一'..='鿿'))
        && !chars.as_str().is_empty()
        && spelling
            .strip_suffix(chars.as_str())
            .is_some_and(|stem| !stem.is_empty() && spelling.chars().all(hiragana))
}

/// Keep at least one kanji of a compound and change just one other
/// kanji, or write a repeated word in kana. Never discount a name
/// written in katakana or a change to an ending.
pub(super) fn small_edit(shown: &str, spelling: &str) -> bool {
    let kanji = |c| matches!(c, '一'..='鿿');
    if let Some(word) = shown.strip_suffix('々') {
        return word.chars().count() == 1
            && word.starts_with(kanji)
            && !spelling.is_empty()
            && spelling.chars().all(hiragana);
    }
    if shown.contains(katakana) || shown.chars().count() != spelling.chars().count() {
        return false;
    }
    let mut changed = 0;
    let mut kept = false;
    for (a, b) in shown.chars().zip(spelling.chars()) {
        if a != b {
            if !kanji(a) || !kanji(b) {
                return false;
            }
            changed += 1;
        } else if kanji(a) {
            kept = true;
        }
    }
    kept && changed == 1
}

/// A reading in the middle of a word can also be an auxiliary verb or
/// a nominalizer. Keep the dictionary choice on a narrow lead.
pub(super) fn adds_internal_kanji(shown: &str, spelling: &str) -> bool {
    let kanji = |c| matches!(c, '一'..='鿿');
    let mut original = shown.chars();
    let mut proposed = spelling.chars();
    let mut common = 0;
    let mut after_kana = false;
    while let (Some(a), Some(b)) = (original.next(), proposed.next()) {
        if a != b {
            return common >= 2
                && after_kana
                && hiragana(a)
                && kanji(b)
                && original.all(hiragana)
                && proposed.all(hiragana);
        }
        if !hiragana(a) && !kanji(a) {
            return false;
        }
        common += 1;
        after_kana = hiragana(a);
    }
    false
}

/// The same counter can be spelled with different numerals. A change
/// to the following word too should not ride on that preference.
pub(super) fn respells_count_and_word(shown: &str, spelling: &str) -> bool {
    let tail = shown.trim_start_matches(|c: char| c.is_ascii_digit() || ('０'..='９').contains(&c));
    let next = spelling.trim_start_matches([
        '一', '二', '三', '四', '五', '六', '七', '八', '九', '十', '百', '千', '万', '〇',
    ]);
    tail.len() < shown.len()
        && !tail.is_empty()
        && tail.chars().all(hiragana)
        && next.len() < spelling.len()
        && next.contains(|c| matches!(c, '一'..='鿿'))
}

/// Transliteration of a compound or name, leaving only the ending.
pub(super) fn transliterates_word(shown: &str, spelling: &str) -> bool {
    let kanji = |c| matches!(c, '一'..='鿿');
    let from = shown.trim_end_matches(hiragana);
    let Some(to) = spelling.strip_suffix(&shown[from.len()..]) else {
        return false;
    };
    if let Some(stem) = from.strip_suffix('々') {
        return from.len() < shown.len()
            && stem.chars().count() == 1
            && stem.starts_with(kanji)
            && !to.is_empty()
            && to.chars().all(hiragana);
    }
    from.chars().count() >= 2
        && to.chars().count() >= 2
        && ((from.chars().all(kanji) && (to.chars().all(katakana) || to.chars().all(hiragana)))
            || (from.chars().all(katakana) && to.chars().all(kanji)))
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

// How many hiragana of `shown` the spelling writes in katakana. A spelling in
// katakana throughout writes them all, also those between kanji that the
// comparison from the ends does not reach: 見に行く as ミニイク.
fn in_katakana(shown: &[char], spelling: &[char]) -> usize {
    if spelling.iter().all(|c| katakana(*c) || *c == '・') {
        return shown.iter().filter(|c| hiragana(**c)).count();
    }
    respelled(shown, spelling, as_katakana)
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
pub(super) fn respellable(shown: &[&str], spelling: &str, mut before: Option<char>) -> bool {
    // A change of a nearby noun should not also turn a polite prefix into
    // kanji. Keep the dictionary form when the rest of the word is identical.
    if let [word] = shown
        && let Some(rest) = word.strip_prefix(['お', 'ご'])
        && matches!(rest.chars().next(), Some('一'..='鿿'))
        && spelling.strip_prefix('御') == Some(rest)
    {
        return false;
    }
    let spelling: Vec<char> = spelling.chars().collect();
    let whole: Vec<char> = shown.iter().flat_map(|segment| segment.chars()).collect();
    if respelled(&whole, &spelling, as_hiragana) >= KATAKANA {
        return false;
    }
    // Hiragana are attached to a word of their segment or, where the segment
    // has nothing else, to the katakana ahead of it.
    let attached = before.is_some_and(katakana) || !whole.iter().copied().all(hiragana);
    if attached && in_katakana(&whole, &spelling) >= HIRAGANA {
        return false;
    }
    // Each honorific directly after katakana is found in the spelling, in
    // order, so the name before it may be respelled.
    let mut rest: &[char] = &spelling;
    for segment in shown {
        let segment: Vec<char> = segment.chars().collect();
        for at in 0..segment.len() {
            let previous = if at == 0 {
                before
            } else {
                Some(segment[at - 1])
            };
            if previous.is_some_and(katakana) && segment[at..].starts_with(&HONORIFIC) {
                let found = rest
                    .windows(HONORIFIC.len())
                    .position(|window| window == HONORIFIC);
                let Some(found) = found else {
                    return false;
                };
                rest = &rest[found + HONORIFIC.len()..];
            }
        }
        before = segment.last().copied().or(before);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{drops_stem, respellable};

    #[test]
    fn a_kanji_after_a_retained_kana_prefix_is_an_internal_change() {
        use super::adds_internal_kanji;
        assert!(adds_internal_kanji("もってきた", "もって来た"));
        assert!(adds_internal_kanji("歩いていく", "歩いて行く"));
        assert!(!adds_internal_kanji("歩いていく", "歩いていく"));
        assert!(!adds_internal_kanji("歩いていく", "歩いて行先"));
        assert!(!adds_internal_kanji("手紙を", "手形を"));
        assert!(!adds_internal_kanji("Aからくる", "Aから来る"));
    }

    #[test]
    fn changing_a_numeral_alone_keeps_its_normal_cost() {
        use super::respells_count_and_word;
        assert!(respells_count_and_word("３つのはこ", "三つの箱"));
        assert!(!respells_count_and_word("３つのはこ", "三つのはこ"));
        assert!(!respells_count_and_word("１２", "十二"));
        assert!(!respells_count_and_word("１２月", "十二月"));
    }

    #[test]
    fn a_phonetic_alternative_must_cover_the_word_and_preserve_the_ending() {
        use super::transliterates_word;
        assert!(transliterates_word("砂糖を", "さとうを"));
        assert!(transliterates_word("サトウに", "佐藤に"));
        assert!(transliterates_word("時々は", "ときどきは"));
        assert!(!transliterates_word("砂糖を", "さとうに"));
        assert!(!transliterates_word("砂糖を", "佐藤を"));
        assert!(!transliterates_word("佐藤", "佐とう"));
        assert!(!transliterates_word("佐藤", ""));
    }

    #[test]
    fn distinguish_spelling_inside_a_word_from_a_new_stem() {
        use super::{changes_script_inside, inflected_compound};
        assert!(changes_script_inside("持ちかえる", "持ち帰る"));
        assert!(changes_script_inside("お茶碗", "おちゃ碗"));
        assert!(changes_script_inside("お茶碗", "おちゃわん"));
        assert!(!changes_script_inside("持ちかえる", "餅買える"));
        assert!(!changes_script_inside("お茶", "おちゃ"));
        assert!(!changes_script_inside("お茶碗", "お皿"));
        assert!(!changes_script_inside("", "漢字"));
        assert!(inflected_compound("公園を"));
        assert!(!inflected_compound("公園"));
        assert!(!inflected_compound("公園前"));
        assert!(!inflected_compound("書いた"));
    }

    #[test]
    fn only_a_partial_compound_edit_or_a_repeated_word_is_small() {
        assert!(super::small_edit("開化の", "開花の"));
        assert!(super::small_edit("時々", "ときどき"));
        assert!(!super::small_edit("公園を", "講演を"));
        assert!(!super::small_edit("駅前", "えきまえ"));
        assert!(!super::small_edit("駅前", "駅まえ"));
        assert!(!super::small_edit("新町に", "新町の"));
        assert!(!super::small_edit("新町に", "新町"));
    }

    #[test]
    fn a_kana_reading_must_keep_the_entire_ending() {
        assert!(drops_stem("泳ぐ", "およぐ"));
        assert!(drops_stem("取って", "とって"));
        assert!(!drops_stem("取って", "撮って"));
        assert!(!drops_stem("泳ぐ", "およぎ"));
        assert!(!drops_stem("泳ぐ", "ぐ"));
        assert!(!drops_stem("来月", "らいげつ"));
        assert!(!drops_stem("来", "き"));
        assert!(!drops_stem("およぐ", "およぐ"));
    }

    #[test]
    fn keep_the_prefix_only_for_an_otherwise_unchanged_word() {
        assert!(!respellable(&["ご案内を"], "御案内を", None));
        assert!(!respellable(&["お礼に"], "御礼に", None));
        assert!(respellable(&["ご"], "御", None));
        assert!(respellable(&["ごはん"], "御飯", None));
        assert!(respellable(&["お返し"], "御菓子", None));
        assert!(respellable(&["御礼"], "お礼", None));
    }

    #[test]
    fn the_words_after_a_katakana_name_are_not_written_in_katakana() {
        // An honorific and a polite ending, in the name's segment and in the next one.
        assert!(!respellable(&["ジョンさん"], "ジョンサン", None));
        assert!(!respellable(&["プレゼンです"], "プレゼンデス", Some('は')));
        assert!(!respellable(&["さんです"], "サンデス", Some('ス')));
        assert!(!respellable(&["さんです"], "さんデス", Some('ス')));
        assert!(!respellable(&["くんは"], "クンは", Some('ス')));
        assert!(!respellable(&["ある"], "アル", Some('シ')));
        // Also where the name becomes katakana with them.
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
        // A spelling in katakana throughout writes every hiragana of the display.
        assert!(!respellable(&["見に行く"], "ミニイク", Some('ブ')));
        assert!(respellable(&["見に行く"], "観に行く", Some('ブ')));
        assert!(!respellable(
            &["ジョンさん", "こんにちは"],
            "ジョンサン今日は",
            None
        ));
    }

    #[test]
    fn the_honorific_after_katakana_keeps_its_spelling() {
        assert!(!respellable(&["さんに"], "三に", Some('ズ')));
        assert!(!respellable(&["さんに"], "3に", Some('ー')));
        assert!(!respellable(&["スミスさんですね"], "スミス山ですね", None));
        assert!(!respellable(&["スミス", "さん"], "スミス酸", None));
        // The names around it may be respelled.
        assert!(respellable(&["ロバートさんと"], "ロヴァートさんと", None));
        assert!(respellable(&["マリさんと絵美"], "真理さんと恵美", None));
        assert!(respellable(&["マリさんと", "絵美"], "真理さんと恵美", None));
        // After anything but katakana it is a word like any other.
        assert!(respellable(&["さんに"], "三に", Some('第')));
    }

    #[test]
    fn hiragana_may_become_kanji_also_after_katakana() {
        assert!(respellable(&["ロンドンしない"], "ロンドン市内", None));
        assert!(respellable(&["しは"], "氏は", Some('ス')));
        assert!(respellable(&["テレビきょく"], "テレビ局", None));
        assert!(respellable(&["くんは"], "君は", Some('ス')));
        assert!(respellable(&["こうえんで"], "公園で", Some('の')));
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
}
