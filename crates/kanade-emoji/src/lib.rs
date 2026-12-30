//! Immutable, exact-match emoji readings. Network access and morphology belong
//! only to the explicit data-generation task, never to a conversion request.
mod data;
pub use data::{Data, Hit, LIMIT};
use std::{cmp::Ordering, ops::Range};

pub const MAX_KEY_BYTES: usize = 256;

/// Normalize lookup text only. Emoji output must never pass through this function.
pub fn normalize(text: &str) -> String {
    if text.len() > MAX_KEY_BYTES {
        return String::new();
    }
    let text = text.trim();
    let text = if text.len() > 2 && text.starts_with(':') && text.ends_with(':') {
        &text[1..text.len() - 1]
    } else {
        text
    };
    hasami::kana::reading_key(text)
        .replace('_', " ")
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Source spellings with text/emoji variation selectors identify the same emoji.
/// ZWJ, skin modifiers, regional indicators and tag sequences remain significant.
pub fn identity(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '\u{fe0e}' | '\u{fe0f}'))
        .collect()
}

pub struct Catalog {
    text: &'static str,
    entries: &'static [[u8; 4]],
    keys: &'static [[u8; 4]],
    hits: &'static [[u8; 2]],
    ranges: &'static [[u8; 4]],
}

fn span(offsets: &[[u8; 4]], i: usize) -> Range<usize> {
    u32::from_le_bytes(offsets[i]) as usize..u32::from_le_bytes(offsets[i + 1]) as usize
}

impl Catalog {
    /// The executable contains the complete index. No initialization is needed.
    pub const fn bundled() -> &'static Self {
        static INDEX: Catalog = Catalog {
            text: include_str!(concat!(env!("OUT_DIR"), "/catalog.txt")),
            entries: include_bytes!(concat!(env!("OUT_DIR"), "/entries.bin"))
                .as_chunks()
                .0,
            keys: include_bytes!(concat!(env!("OUT_DIR"), "/keys.bin"))
                .as_chunks()
                .0,
            hits: include_bytes!(concat!(env!("OUT_DIR"), "/hits.bin"))
                .as_chunks()
                .0,
            ranges: include_bytes!(concat!(env!("OUT_DIR"), "/ranges.bin"))
                .as_chunks()
                .0,
        };
        &INDEX
    }

    fn entry(&self, i: usize) -> &str {
        &self.text[span(self.entries, i)]
    }

    pub fn lookup(&self, text: &str) -> Vec<&str> {
        let key = normalize(text);
        // Binary search needs both the start and end of each variable-length key.
        let (mut start, mut end) = (0, self.keys.len() - 1);
        while start < end {
            let i = (start + end) / 2;
            match self.text[span(self.keys, i)].cmp(&key) {
                Ordering::Less => start = i + 1,
                Ordering::Greater => end = i,
                Ordering::Equal => {
                    return self.hits[span(self.ranges, i)]
                        .iter()
                        .map(|&id| self.entry(usize::from(u16::from_le_bytes(id))))
                        .collect();
                }
            }
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Data {
        serde_json::from_slice(include_bytes!("../data/catalog.json")).unwrap()
    }

    #[test]
    fn bundled_index_matches_every_reading_in_source_order() {
        const INDEX: &Catalog = Catalog::bundled();
        let data = source();
        for key in data.readings.keys() {
            for input in [
                key,
                &key.to_ascii_uppercase(),
                &format!(":{key}:"),
                &key.replace(' ', "_"),
                &format!("{key}!"),
            ] {
                let expected: Vec<_> = data
                    .readings
                    .get(&normalize(input))
                    .into_iter()
                    .flatten()
                    .take(LIMIT)
                    .filter_map(|hit| data.entries.get(hit.emoji as usize).map(String::as_str))
                    .collect();
                assert_eq!(INDEX.lookup(input), expected);
            }
        }
    }

    #[test]
    fn keys_preserve_shortcodes_signs_and_kana_distinctions() {
        assert_eq!(normalize(" :THUMBS_UP: "), "thumbs up");
        assert_eq!(normalize("か\u{3099}っこう"), normalize("ｶﾞｯｺｳ"));
        assert_ne!(normalize("+1"), normalize("-1"));
        assert_eq!(normalize(":)"), ":)");
        assert_ne!(normalize("こー"), normalize("こう"));
        assert!(normalize(&"a".repeat(MAX_KEY_BYTES + 1)).is_empty());
    }

    #[test]
    fn bundled_readings_keep_qualified_sequences_and_colloquial_aliases() {
        let data = Catalog::bundled();
        for (key, expected) in [
            ("いいね", "👍"),
            ("ロケット", "🚀"),
            ("赤いハート", "❤️"),
            (":thumbsup:", "👍"),
            ("+1", "👍"),
            ("-1", "👎"),
        ] {
            assert!(
                data.lookup(key).contains(&expected),
                "missing fixture alias"
            );
        }
        assert_eq!(identity("❤"), identity("❤️"));
        assert_ne!(identity("♥"), identity("❤️"));
        for value in ["1️⃣", "🏳️‍🌈", "🇯🇵", "👍🏽", "👨‍👩‍👧‍👦"]
        {
            assert!((0..data.entries.len() - 1).any(|i| data.entry(i) == value));
        }
        assert!(data.lookup("存在しない絵文字の読み").is_empty());
        assert!((0..data.ranges.len() - 1).all(|i| span(data.ranges, i).len() <= LIMIT));
    }

    #[test]
    fn bundled_skin_tones_require_an_explicit_alias() {
        let data = Catalog::bundled();
        let is_tone = |c| matches!(c, '\u{1f3fb}'..='\u{1f3ff}');
        for (key, expected) in [
            ("いいね", "👍"),
            ("女性", "👩"),
            ("じょせい", "👩"),
            ("男性", "👨"),
            ("だんせい", "👨"),
            ("握手", "🤝"),
            ("あくしゅ", "🤝"),
            ("拍手", "👏"),
            ("はくしゅ", "👏"),
            ("woman", "👩"),
        ] {
            let hits = data.lookup(key);
            assert!(hits.contains(&expected), "missing base emoji for {key}");
            assert!(
                !hits.iter().any(|s| s.contains(is_tone)),
                "unexpected skin tone for {key}"
            );
        }
        assert!(data.lookup("薄い肌色").contains(&"👍🏻"));
        assert!(data.lookup("女性: 薄い肌色").contains(&"👩🏻"));
    }
}
