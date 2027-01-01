//! Incremental hiragana composition. Only the unfinished suffix can change
//! when another key arrives. Both buffers grow by appending, so undo needs
//! only the two byte offsets at the end of each keystroke.

use std::{fmt, ops::Range};

const MAX_KEYS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputError {
    UnsupportedKey,
    TooLong,
    InvalidRange,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedKey => "unsupported composition key",
            Self::TooLong => "composition key limit reached",
            Self::InvalidRange => "invalid key range",
        })
    }
}

impl std::error::Error for InputError {}

fn supported(key: char) -> bool {
    matches!(key, 'a'..='z' | '0'..='9' | '-' | '\'' | ',' | '.')
}

#[derive(Default, Clone, Copy)]
struct Boundary {
    consumed: usize,
    written: usize,
}

/// In-memory composition for one input context. Deliberately has no Debug impl.
///
/// A double `nn` completes ん just like `n'` and `xn`. The next key starts
/// a new syllable (`nna` → んあ, `nnna` → んな, `nnya` → んや).
#[derive(Default)]
pub struct Composer {
    keys: String,
    converted: String,
    history: Vec<Boundary>,
}

impl Composer {
    fn boundary(&self) -> Boundary {
        self.history.last().copied().unwrap_or_default()
    }

    /// Accept a lowercase ASCII letter, digit, hyphen, apostrophe, comma or
    /// period. Unsupported keys and keys beyond the 256-key limit leave the
    /// composition untouched.
    pub fn push(&mut self, key: char) -> Result<(), InputError> {
        if !supported(key) {
            return Err(InputError::UnsupportedKey);
        }
        if self.keys.len() >= MAX_KEYS {
            return Err(InputError::TooLong);
        }

        self.append(key);
        Ok(())
    }

    fn append(&mut self, key: char) {
        let start = self.boundary().consumed;
        self.keys.push(key);
        let pending = compose_suffix(&self.keys[start..], &mut self.converted);
        self.history.push(Boundary {
            consumed: self.keys.len() - pending,
            written: self.converted.len(),
        });
    }

    /// Number of original keystrokes. This is not a preedit cursor position.
    pub fn key_count(&self) -> usize {
        self.keys.len()
    }

    /// Insert, replace or remove a range of keystrokes. Validate everything
    /// before modifying state. Replaying from the key before the edit lets a
    /// pending consonant on the left combine with the new suffix.
    pub fn replace_keys(
        &mut self,
        range: Range<usize>,
        replacement: &str,
    ) -> Result<(), InputError> {
        if range.start > range.end || range.end > self.keys.len() {
            return Err(InputError::InvalidRange);
        }
        if replacement.len() > MAX_KEYS - (self.keys.len() - range.len()) {
            return Err(InputError::TooLong);
        }
        if !replacement.chars().all(supported) {
            return Err(InputError::UnsupportedKey);
        }
        let tail = self.keys[range.end..].to_owned();
        self.keys.truncate(range.start);
        self.history.truncate(range.start);
        self.converted.truncate(self.boundary().written);
        for key in replacement.chars().chain(tail.chars()) {
            self.append(key);
        }
        Ok(())
    }

    /// Undo one accepted key, even if it completed a multi-kana syllable.
    pub fn backspace(&mut self) -> bool {
        if self.history.pop().is_none() {
            return false;
        }
        self.keys.pop();
        self.converted.truncate(self.boundary().written);
        true
    }

    /// Display unfinished romaji literally, including a lone final n.
    pub fn preedit(&self) -> String {
        self.render(false)
    }

    /// Resolve a final n and use ASCII digits as dictionary keys. The marked
    /// text keeps full-width digits until conversion starts.
    pub fn reading(&self) -> String {
        self.render(true)
    }

    fn render(&self, finalize: bool) -> String {
        let suffix = match &self.keys[self.boundary().consumed..] {
            "n" if finalize => "ん",
            pending => pending,
        };
        let mut text = String::with_capacity(self.converted.len() + suffix.len());
        if finalize {
            text.extend(self.converted.chars().map(|c| match c {
                '０'..='９' => char::from(b'0' + (c as u32 - '０' as u32) as u8),
                _ => c,
            }));
        } else {
            text.push_str(&self.converted);
        }
        text.push_str(suffix);
        text
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.converted.clear();
        self.history.clear();
    }
}

/// Append stable output and return the number of keys still pending.
/// A stem has at most three ASCII bytes (e.g. xts), plus the incoming key.
fn compose_suffix(mut keys: &str, output: &mut String) -> usize {
    while !keys.is_empty() {
        let bytes = keys.as_bytes();
        let last = bytes.len() - 1;
        let vowel = b"aiueo".iter().position(|&v| v == bytes[last]);
        if let Some(column) = vowel {
            if let Some(row) = kana_row(&keys[..last])
                && !row[column].is_empty()
            {
                output.push_str(row[column]);
                return 0;
            }
        } else if keys == "tc" || kana_row(keys).is_some() {
            // tc waits for the h of Hepburn tch.
            break;
        }

        let (symbol, used) = match bytes {
            b"nn" | b"n'" | b"xn" => ('ん', 2),
            [b'n', ..] => ('ん', 1),
            b"tch" => ('っ', 1),
            [a, b, ..] if a == b && a.is_ascii_lowercase() => ('っ', 1),
            [b'-'] => ('ー', 1),
            [b','] => ('、', 1),
            [b'.'] => ('。', 1),
            [digit @ b'0'..=b'9'] => {
                const DIGITS: [char; 10] =
                    ['０', '１', '２', '３', '４', '５', '６', '７', '８', '９'];
                (DIGITS[usize::from(digit - b'0')], 1)
            }
            // Preserve an unrecognized initial and retry the remaining keys.
            _ => (char::from(bytes[0]), 1),
        };
        output.push(symbol);
        keys = &keys[used..];
    }
    keys.len()
}

/// Columns are a, i, u, e, o. Empty cells have no spelling. The same rows
/// recognize pending stems, so aliases cannot drift from prefix handling.
fn kana_row(stem: &str) -> Option<&'static [&'static str; 5]> {
    Some(match stem {
        "" => &["あ", "い", "う", "え", "お"],
        "k" => &["か", "き", "く", "け", "こ"],
        "g" => &["が", "ぎ", "ぐ", "げ", "ご"],
        "s" => &["さ", "し", "す", "せ", "そ"],
        "z" => &["ざ", "じ", "ず", "ぜ", "ぞ"],
        "t" => &["た", "ち", "つ", "て", "と"],
        "d" => &["だ", "ぢ", "づ", "で", "ど"],
        "n" => &["な", "に", "ぬ", "ね", "の"],
        "h" => &["は", "ひ", "ふ", "へ", "ほ"],
        "b" => &["ば", "び", "ぶ", "べ", "ぼ"],
        "p" => &["ぱ", "ぴ", "ぷ", "ぺ", "ぽ"],
        "m" => &["ま", "み", "む", "め", "も"],
        "y" => &["や", "い", "ゆ", "いぇ", "よ"],
        "r" => &["ら", "り", "る", "れ", "ろ"],
        "w" => &["わ", "うぃ", "う", "うぇ", "を"],
        "wy" => &["", "ゐ", "", "ゑ", ""],
        "c" => &["か", "し", "く", "せ", "こ"],

        "sh" => &["しゃ", "し", "しゅ", "しぇ", "しょ"],
        "j" => &["じゃ", "じ", "じゅ", "じぇ", "じょ"],
        "ch" => &["ちゃ", "ち", "ちゅ", "ちぇ", "ちょ"],
        "ts" => &["つぁ", "つぃ", "つ", "つぇ", "つぉ"],
        "ky" => &["きゃ", "きぃ", "きゅ", "きぇ", "きょ"],
        "gy" => &["ぎゃ", "ぎぃ", "ぎゅ", "ぎぇ", "ぎょ"],
        "sy" => &["しゃ", "しぃ", "しゅ", "しぇ", "しょ"],
        "zy" | "jy" => &["じゃ", "じぃ", "じゅ", "じぇ", "じょ"],
        "ty" | "cy" => &["ちゃ", "ちぃ", "ちゅ", "ちぇ", "ちょ"],
        "dy" => &["ぢゃ", "ぢぃ", "ぢゅ", "ぢぇ", "ぢょ"],
        "ny" => &["にゃ", "にぃ", "にゅ", "にぇ", "にょ"],
        "hy" => &["ひゃ", "ひぃ", "ひゅ", "ひぇ", "ひょ"],
        "by" => &["びゃ", "びぃ", "びゅ", "びぇ", "びょ"],
        "py" => &["ぴゃ", "ぴぃ", "ぴゅ", "ぴぇ", "ぴょ"],
        "my" => &["みゃ", "みぃ", "みゅ", "みぇ", "みょ"],
        "ry" => &["りゃ", "りぃ", "りゅ", "りぇ", "りょ"],

        "wh" => &["うぁ", "うぃ", "う", "うぇ", "うぉ"],
        "kw" | "qw" => &["くぁ", "くぃ", "くぅ", "くぇ", "くぉ"],
        "q" => &["くぁ", "くぃ", "く", "くぇ", "くぉ"],
        "qy" => &["くゃ", "くぃ", "くゅ", "くぇ", "くょ"],
        "gw" => &["ぐぁ", "ぐぃ", "ぐぅ", "ぐぇ", "ぐぉ"],
        "sw" => &["すぁ", "すぃ", "すぅ", "すぇ", "すぉ"],
        "zw" => &["ずぁ", "ずぃ", "ずぅ", "ずぇ", "ずぉ"],
        "th" => &["てゃ", "てぃ", "てゅ", "てぇ", "てょ"],
        "dh" => &["でゃ", "でぃ", "でゅ", "でぇ", "でょ"],
        "tw" => &["とぁ", "とぃ", "とぅ", "とぇ", "とぉ"],
        "dw" => &["どぁ", "どぃ", "どぅ", "どぇ", "どぉ"],
        "f" => &["ふぁ", "ふぃ", "ふ", "ふぇ", "ふぉ"],
        "fw" => &["ふぁ", "ふぃ", "ふぅ", "ふぇ", "ふぉ"],
        "fy" => &["ふゃ", "ふぃ", "ふゅ", "ふぇ", "ふょ"],
        "v" => &["ゔぁ", "ゔぃ", "ゔ", "ゔぇ", "ゔぉ"],
        "vy" => &["ゔゃ", "ゔぃ", "ゔゅ", "ゔぇ", "ゔょ"],

        "x" | "l" => &["ぁ", "ぃ", "ぅ", "ぇ", "ぉ"],
        "xy" | "ly" => &["ゃ", "ぃ", "ゅ", "ぇ", "ょ"],
        "xw" | "lw" => &["ゎ", "", "", "", ""],
        "xk" | "lk" => &["ヵ", "", "", "ヶ", ""],
        "xt" | "lt" | "xts" | "lts" => &["", "", "っ", "", ""],
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_keys(keys: &str) -> Composer {
        let mut composer = Composer::default();
        for key in keys.chars() {
            composer.push(key).unwrap();
        }
        composer
    }

    fn check(cases: &[(&str, &str)]) {
        for &(keys, text) in cases {
            let composer = type_keys(keys);
            assert_eq!(composer.preedit(), text);
            assert_eq!(composer.reading(), text);
        }
    }

    #[test]
    fn kunrei_hepburn_and_contracted_sounds() {
        check(&[
            ("sitituhuzi", "しちつふじ"),
            ("shichitsufuji", "しちつふじ"),
            ("syazyutyo", "しゃじゅちょ"),
            ("shajucho", "しゃじゅちょ"),
            ("cyajyujyo", "ちゃじゅじょ"),
            ("didudyadyo", "ぢづぢゃぢょ"),
            ("gyakuhyakupyouryu", "ぎゃくひゃくぴょうりゅ"),
            ("kyigyebyomyanyu", "きぃぎぇびょみゃにゅ"),
            ("wyiwyewo", "ゐゑを"),
        ]);
    }

    #[test]
    fn loanwords_and_small_kana() {
        check(&[
            ("whawiwewhoye", "うぁうぃうぇうぉいぇ"),
            ("shejeche", "しぇじぇちぇ"),
            ("syezyetye", "しぇじぇちぇ"),
            ("kwagwikwekwo", "くぁぐぃくぇくぉ"),
            ("swizwithidhu", "すぃずぃてぃでゅ"),
            ("twudwutsatsitsetso", "とぅどぅつぁつぃつぇつぉ"),
            ("fafifufefofyu", "ふぁふぃふふぇふぉふゅ"),
            ("vavivuvevo-vyu", "ゔぁゔぃゔゔぇゔぉーゔゅ"),
            ("xaxixuxexoxyaxyuxyoxwa", "ぁぃぅぇぉゃゅょゎ"),
            ("lalilulelolyalyulyolwa", "ぁぃぅぇぉゃゅょゎ"),
        ]);
    }

    #[test]
    fn small_kana_match_the_ms_ime_romaji_table() {
        for prefix in ["x", "l"] {
            for (suffix, kana) in [
                ("a", "ぁ"),
                ("i", "ぃ"),
                ("u", "ぅ"),
                ("e", "ぇ"),
                ("o", "ぉ"),
                ("ya", "ゃ"),
                ("yi", "ぃ"),
                ("yu", "ゅ"),
                ("ye", "ぇ"),
                ("yo", "ょ"),
                ("tu", "っ"),
                ("tsu", "っ"),
                ("wa", "ゎ"),
                ("ka", "ヵ"),
                ("ke", "ヶ"),
            ] {
                let keys = format!("{prefix}{suffix}");
                check(&[(&keys, kana)]);
            }
        }
        check(&[
            ("kyakyukyo", "きゃきゅきょ"),
            ("kixyakilyukixyo", "きゃきゅきょ"),
            ("fwafwifwufwefwo", "ふぁふぃふぅふぇふぉ"),
            ("qyaqyiqyuqyeqyo", "くゃくぃくゅくぇくょ"),
        ]);
    }

    #[test]
    fn nasal_boundaries() {
        check(&[
            ("nn", "ん"),
            ("n'", "ん"),
            ("nka", "んか"),
            ("nnka", "んか"),
            ("nya", "にゃ"),
            ("nnya", "んや"),
            ("n'nyu", "んにゅ"),
            ("n'you", "んよう"),
            ("n'an'in'un'en'o", "んあんいんうんえんお"),
            ("nnanninnunnenno", "んあんいんうんえんお"),
            ("nnnannninnnunnnennno", "んなんにんぬんねんの"),
            ("nnnya", "んにゃ"),
            ("xne", "んえ"),
            ("hanneisite", "はんえいして"),
            ("nnna", "んな"),
            ("nnnnyo", "んんよ"),
        ]);
        let mixed = type_keys("n,n.n-n3");
        assert_eq!(mixed.preedit(), "ん、ん。んーん３");
        assert_eq!(mixed.reading(), "ん、ん。んーん3");
    }

    #[test]
    fn sokuon_keeps_the_next_consonant() {
        check(&[
            ("kk", "っk"),
            ("kkkya", "っっきゃ"),
            ("sshu", "っしゅ"),
            ("ttya", "っちゃ"),
            ("ccha", "っちゃ"),
            ("tcha", "っちゃ"),
            ("wwovvuxxa", "っをっゔっぁ"),
            ("xtuxtsultultsu", "っっっっ"),
            ("xtunnnaxtu-", "っんなっー"),
        ]);
    }

    #[test]
    fn reading_preserves_unfinished_sounds_and_does_not_finalize_input() {
        let mut composer = type_keys("tan");
        assert_eq!(composer.reading(), "たん");
        assert_eq!(composer.preedit(), "たn");
        composer.push('y').unwrap();
        assert_eq!(composer.reading(), "たny");
        composer.push('o').unwrap();
        assert_eq!(composer.preedit(), "たにょ");
        check(&[
            ("kash", "かsh"),
            ("nky", "んky"),
            ("xts", "xts"),
            ("kshi", "kし"),
        ]);
        let mixed = type_keys("k,3.'");
        assert_eq!(mixed.preedit(), "k、３。'");
        assert_eq!(mixed.reading(), "k、3。'");
    }

    #[test]
    fn undo_restores_each_intermediate_state() {
        let mut composer = Composer::default();
        let mut snapshots = Vec::new();
        for key in "shinnittya,n'yo.xtsu3nnya-tche".chars() {
            snapshots.push((composer.preedit(), composer.reading()));
            composer.push(key).unwrap();
        }
        for (preedit, reading) in snapshots.into_iter().rev() {
            assert!(composer.backspace());
            assert_eq!(composer.preedit(), preedit);
            assert_eq!(composer.reading(), reading);
        }
        assert!(!composer.backspace());
        let mut composer = type_keys("kya");
        assert!(composer.backspace());
        assert_eq!(composer.preedit(), "ky");
        composer.push('u').unwrap();
        assert_eq!(composer.reading(), "きゅ");
    }

    #[test]
    fn editing_inside_a_syllable_recomposes_both_edges_and_preserves_undo() {
        let mut composer = type_keys("kya");
        composer.replace_keys(1..2, "").unwrap();
        assert_eq!(composer.reading(), "か");
        composer.replace_keys(1..1, "ky").unwrap();
        assert_eq!(composer.reading(), "っきゃ");
        composer.replace_keys(0..3, "nnn").unwrap();
        assert_eq!(composer.reading(), "んな");
        composer.replace_keys(1..3, "'").unwrap();
        assert_eq!(composer.reading(), "んあ");
        assert_eq!(composer.key_count(), 3);
        assert!(composer.backspace());
        assert_eq!(composer.preedit(), "ん");
        assert!(composer.backspace());
        assert_eq!(composer.preedit(), "n");
    }

    #[test]
    fn invalid_edits_leave_the_composition_and_history_intact() {
        let mut composer = type_keys("kya");
        assert_eq!(
            composer.replace_keys(2..4, ""),
            Err(InputError::InvalidRange)
        );
        assert_eq!(
            composer.replace_keys(1..2, "kあ"),
            Err(InputError::UnsupportedKey)
        );
        assert_eq!(
            composer.replace_keys(1..2, &"a".repeat(255)),
            Err(InputError::TooLong)
        );
        assert_eq!(composer.preedit(), "きゃ");
        assert!(composer.backspace());
        assert_eq!(composer.preedit(), "ky");
    }

    #[test]
    fn rejection_does_not_change_pending_keys_or_undo() {
        let mut composer = type_keys("n");
        for key in ['A', ' ', '\n', '\0', 'あ', '１', '🦀'] {
            assert_eq!(composer.push(key), Err(InputError::UnsupportedKey));
            assert_eq!(composer.preedit(), "n");
            assert_eq!(composer.reading(), "ん");
        }
        assert!(composer.backspace());
        assert!(!composer.backspace());
        assert_eq!(composer.preedit(), "");
    }

    #[test]
    fn limit_counts_keystrokes_and_clear_resets_everything() {
        let mut composer = type_keys(&"ka".repeat(128));
        assert_eq!(composer.push('n'), Err(InputError::TooLong));
        assert_eq!(composer.preedit(), "か".repeat(128));
        assert!(composer.backspace());
        composer.push('i').unwrap();
        assert_eq!(composer.reading(), "か".repeat(127) + "き");
        composer.clear();
        assert!(!composer.backspace());
        assert_eq!(composer.reading(), "");
        for key in "0123456789".chars() {
            composer.push(key).unwrap();
        }
        assert_eq!(composer.preedit(), "０１２３４５６７８９");
        assert_eq!(composer.reading(), "0123456789");
        assert_eq!(composer.preedit(), "０１２３４５６７８９");
    }
}
