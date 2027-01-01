//! The base dictionary and Kanade's own readings, packed for prefix lookup.
//!
//! Distinct readings are sorted, and each one links to the longest other
//! reading that it starts with. One binary search finds the closest reading to
//! an input, and its links then lead through every stored prefix of the input.
use std::fmt;

mod packed;
mod prediction;
#[cfg(test)]
mod vocabulary_tests;

/// Label of the rows that map a misspelt reading to the intended word.
const SPELLING_CORRECTION: &str = "SPELLING_CORRECTION";

/// The key of the empty reading. It has no words and ends every chain of links.
const ROOT: usize = 0;

/// One dictionary entry. Like [`Dictionary`], it has no `Debug`, so that its
/// text cannot reach diagnostic output by accident.
#[derive(Clone, Copy)]
pub struct Word<'a> {
    pub reading: &'a str,
    pub surface: &'a str,
    /// The connection ID that faces the preceding word.
    pub left: u16,
    /// The connection ID that faces the following word.
    pub right: u16,
    pub cost: i16,
}

/// Why the source was rejected. It holds positions only, never the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DictionaryError {
    /// The connection costs do not fill the declared square matrix.
    Matrix,
    /// A row is malformed, or names an ID outside the matrix. `shard` is an
    /// index into the given shards, and `line` counts from 1.
    Row { shard: usize, line: usize },
    /// A size does not fit into the fields of the index.
    TooLarge,
    /// An invalid or unsupported packed dictionary.
    Packed,
}

impl fmt::Display for DictionaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Matrix => f.write_str("connection costs do not fill the declared matrix"),
            Self::Row { shard, line } => {
                write!(f, "dictionary shard {shard} is invalid at line {line}")
            }
            Self::TooLarge => f.write_str("dictionary is too large to index"),
            Self::Packed => f.write_str("invalid packed dictionary"),
        }
    }
}

impl std::error::Error for DictionaryError {}

/// A distinct reading. In the text, the surfaces of its words follow it.
#[derive(Default)]
struct Key {
    text: u32,
    words: u32,
    /// The longest other reading that this one starts with.
    parent: u32,
    len: u16,
    count: u16,
}

impl Key {
    fn reading<'a>(&self, text: &'a str) -> &'a str {
        &text[self.text as usize..][..usize::from(self.len)]
    }
}

/// A word without its text. `len` is the size of its surface.
struct Entry {
    left: u16,
    right: u16,
    cost: i16,
    len: u16,
}

/// An immutable set of words, and the costs of connecting them.
pub struct Dictionary {
    dimension: usize,
    connections: Box<[i16]>,
    text: Box<str>,
    /// Sorted by reading, so that the root comes first.
    keys: Box<[Key]>,
    entries: Box<[Entry]>,
    predictions: std::sync::OnceLock<Vec<prediction::Block>>,
}

impl Dictionary {
    /// Builds the dictionary from the text files of Mozc's open dictionary.
    ///
    /// `matrix` starts with the number of connection IDs, followed by one cost
    /// per line. The right ID of the preceding word selects the row, and the
    /// left ID of the following word the column. ID 0 is either end of the input.
    ///
    /// Each line of a shard has a reading, a left ID, a right ID, a cost and a
    /// surface, separated by tabs. Spelling corrections have a label in a sixth
    /// column; they are checked, then left out.
    pub fn parse(matrix: &str, shards: &[&str]) -> Result<Self, DictionaryError> {
        let (dimension, connections) = parse_matrix(matrix).ok_or(DictionaryError::Matrix)?;
        let mut words = Vec::new();
        for (shard, rows) in shards.iter().enumerate() {
            for (line, row) in (1..).zip(rows.lines()) {
                let invalid = DictionaryError::Row { shard, line };
                let mut columns = row.split('\t');
                let word = parse_word(&mut columns, dimension).ok_or(invalid)?;
                match (columns.next(), columns.next()) {
                    (None, _) => words.push(word),
                    (Some(SPELLING_CORRECTION), None) => {}
                    _ => return Err(invalid),
                }
            }
        }
        Self::from_words(dimension, connections, words)
    }

    /// Offline only. Add one spelling per new reading, never override an
    /// existing reading's parts of speech, spellings or costs.
    pub fn with_new_readings(&self, rows: &str) -> Result<Self, DictionaryError> {
        let additions = new_readings(rows, self.dimension)?;
        for (index, word) in additions.iter().enumerate() {
            if self
                .keys
                .binary_search_by(|k| k.reading(&self.text).cmp(word.reading))
                .is_ok()
            {
                return Err(DictionaryError::Row {
                    shard: 0,
                    line: index + 1,
                });
            }
        }
        let mut words = Vec::with_capacity(self.len() + additions.len());
        words.extend(self.keys[1..].iter().flat_map(|key| self.words_for(key)));
        words.extend(additions);
        Self::from_words(self.dimension, self.connections.clone(), words)
    }

    fn from_words(
        dimension: usize,
        connections: Box<[i16]>,
        mut words: Vec<Word<'_>>,
    ) -> Result<Self, DictionaryError> {
        // Every column takes part, so the order of the source has no effect.
        words.sort_unstable_by_key(|w| (w.reading, w.cost, w.surface, w.left, w.right));

        let mut text = String::new();
        let mut keys = vec![Key::default()];
        let mut entries = Vec::with_capacity(words.len());
        for group in words.chunk_by(|a, b| a.reading == b.reading) {
            let reading = group[0].reading;
            let parent = longest_prefix(&keys, &text, keys.len() - 1, reading);
            keys.push(Key {
                text: narrow(text.len())?,
                words: narrow(entries.len())?,
                parent: narrow(parent)?,
                len: narrow(reading.len())?,
                count: narrow(group.len())?,
            });
            text.push_str(reading);
            for word in group {
                text.push_str(word.surface);
                entries.push(Entry {
                    left: word.left,
                    right: word.right,
                    cost: word.cost,
                    len: narrow(word.surface.len())?,
                });
            }
        }
        Ok(Self {
            dimension,
            connections,
            text: text.into_boxed_str(),
            keys: keys.into_boxed_slice(),
            entries: entries.into_boxed_slice(),
            predictions: Default::default(),
        })
    }

    /// The number of words that a lookup can return. Repeated rows all count.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Visits every word whose reading `input` starts with, until `visit`
    /// returns `false`. Shorter readings come first, then lower costs.
    pub fn visit_prefixes<'a>(&'a self, input: &str, mut visit: impl FnMut(Word<'a>) -> bool) {
        let text: &'a str = &self.text;
        // The root is never after the input, so `after` is at least 1.
        let after = self.keys.partition_point(|key| key.reading(text) <= input);
        let mut at = longest_prefix(&self.keys, text, after - 1, input);
        let mut found = Vec::new();
        while at != ROOT {
            let key = &self.keys[at];
            found.push(key);
            at = key.parent as usize;
        }
        for key in found.into_iter().rev() {
            for word in self.words_for(key) {
                if !visit(word) {
                    return;
                }
            }
        }
    }

    fn words_for<'a>(&'a self, key: &Key) -> impl Iterator<Item = Word<'a>> + use<'a> {
        let reading = key.reading(&self.text);
        let mut start = key.text as usize + reading.len();
        let first = key.words as usize;
        self.entries[first..first + usize::from(key.count)]
            .iter()
            .map(move |entry| {
                let end = start + usize::from(entry.len);
                let surface = &self.text[start..end];
                start = end;
                Word {
                    reading,
                    surface,
                    left: entry.left,
                    right: entry.right,
                    cost: entry.cost,
                }
            })
    }

    /// The cost of placing a word with the ID `left` after one with the ID
    /// `right`. Both must be 0 or come from a word of this dictionary.
    pub(crate) fn connection(&self, right: u16, left: u16) -> i16 {
        debug_assert!(usize::from(left) < self.dimension);
        self.connections[usize::from(right) * self.dimension + usize::from(left)]
    }
}

// Keep the editable list in reading order. Short and ambiguous readings
// need separate review before they can join a future edition.
fn new_readings(rows: &str, dimension: usize) -> Result<Vec<Word<'_>>, DictionaryError> {
    let mut result = Vec::new();
    let mut previous = "";
    for (index, row) in rows.lines().enumerate() {
        let invalid = DictionaryError::Row {
            shard: 0,
            line: index + 1,
        };
        let mut columns = row.split('\t');
        let word = parse_word(&mut columns, dimension).ok_or(invalid)?;
        if columns.next().is_some()
            || word.reading <= previous
            || !(4..=256).contains(&word.reading.chars().count())
            || !word
                .reading
                .chars()
                .all(|c| matches!(c, 'ぁ'..='ゔ' | 'ー'))
            || word.surface.contains(char::is_whitespace)
            || word.cost <= 0
            || word.left == 0
            || word.right == 0
        {
            return Err(invalid);
        }
        previous = word.reading;
        result.push(word);
    }
    Ok(result)
}

/// Reads the number of IDs, then one cost for every pair of them.
fn parse_matrix(matrix: &str) -> Option<(usize, Box<[i16]>)> {
    let mut lines = matrix.lines();
    let dimension = lines.next()?.parse::<usize>().ok()?;
    // The declared size may be wrong, so no memory is reserved for it.
    let costs = lines
        .map(|cost| cost.parse().ok())
        .collect::<Option<Box<[i16]>>>()?;
    let complete = dimension.checked_mul(dimension) == Some(costs.len());
    (dimension > 0 && complete).then_some((dimension, costs))
}

/// Reads the five columns of a word, and checks its text and IDs.
fn parse_word<'a>(
    mut columns: impl Iterator<Item = &'a str>,
    dimension: usize,
) -> Option<Word<'a>> {
    // Fields are evaluated as written here, which is the order of the columns.
    let word = Word {
        reading: columns.next()?,
        left: columns.next()?.parse().ok()?,
        right: columns.next()?.parse().ok()?,
        cost: columns.next()?.parse().ok()?,
        surface: columns.next()?,
    };
    // A control character is a damaged line ending rather than part of a word.
    let printable = |text: &str| !text.is_empty() && !text.contains(char::is_control);
    let known = |id: u16| usize::from(id) < dimension;
    let valid =
        printable(word.reading) && printable(word.surface) && known(word.left) && known(word.right);
    valid.then_some(word)
}

/// Follows the links from the key at `at` to the longest reading that `input`
/// starts with.
///
/// Nothing is missed if `at` is the last key that is not after `input`: any
/// string between a prefix of `input` and `input` itself also starts with that
/// prefix, so the links of that key pass through it.
fn longest_prefix(keys: &[Key], text: &str, mut at: usize, input: &str) -> usize {
    while !input.starts_with(keys[at].reading(text)) {
        at = keys[at].parent as usize;
    }
    at
}

/// Converts a size to the type of an index field.
fn narrow<T: TryFrom<usize>>(size: usize) -> Result<T, DictionaryError> {
    T::try_from(size).map_err(|_| DictionaryError::TooLarge)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two IDs, with a different cost for each pair.
    const MATRIX: &str = "2\n0\n-1\n32767\n-32768\n";

    type Row<'a> = (&'a str, &'a str, u16, u16, i16);

    fn dictionary(shards: &[&str]) -> Dictionary {
        Dictionary::parse(MATRIX, shards).unwrap()
    }

    #[test]
    fn adding_a_reading_keeps_the_base_and_rebuilds_prefixes_and_predictions() {
        let original = "かな\t1\t1\t3\t仮名\nかなにゅうりょく\t1\t1\t8\tかな入力";
        let extra = "かなにゅう\t1\t1\t5\t仮名入";
        let base = dictionary(&[original]);
        base.prepare_predictions();
        let extended = base.with_new_readings(extra).unwrap();
        let direct = dictionary(&[extra, original]);
        assert!(extended.image().unwrap() == direct.image().unwrap());
        assert!(extended.startup_index().unwrap() == direct.startup_index().unwrap());
        assert_eq!(prefixes(&extended, "かなにゅうりょく").len(), 3);
        assert_eq!(prefixes(&base, "かなにゅうりょく").len(), 2);
        assert!(extended.completions("かな", 1)[0].surface == "仮名入");
        assert!(base.completions("かな", 1)[0].surface == "かな入力");
    }

    #[test]
    fn additions_reject_conflicts_and_malformed_rows_by_number() {
        let base = dictionary(&["こうしん\t1\t1\t10\t更新"]);
        let first = "あんない\t1\t1\t9\t案内";
        for row in [
            first,
            "あいさつ\t1\t1\t2\t挨拶",
            "こうしん\t1\t1\t8\t行進",
            "かんじ\t1\t1\t3\t漢字",
            "かん字へんかん\t1\t1\t3\t漢字変換",
            "しいたけ\t1\t1\t3\t椎茸\textra",
            "しいたけ\t0\t1\t3\t椎茸",
            "しいたけ\t1\t2\t3\t椎茸",
            "しいたけ\t1\t1\t-1\t椎茸",
            "しいたけ\t1\t1\t3\t椎 茸",
        ] {
            assert_eq!(
                base.with_new_readings(&format!("{first}\n{row}")).err(),
                Some(DictionaryError::Row { shard: 0, line: 2 })
            );
        }
    }

    #[test]
    fn predict_only_longer_readings_in_cost_order_without_duplicate_surfaces() {
        let dict = dictionary(&[
            "か\t0\t0\t0\t蚊\nかい\t0\t0\t5\t貝\nかい\t0\t0\t4\t貝\nかき\t0\t0\t2\t柿\nき\t0\t0\t0\t木\n",
        ]);
        assert!(dict.completions("", 9).is_empty());
        assert!(dict.completions("か", 0).is_empty());
        let choices = dict.completions("か", 3);
        assert_eq!(choices.len(), 2);
        assert!(choices[0].surface == "柿" && choices[1].surface == "貝");
        assert!(dict.completions("かい", 9).is_empty());
    }

    fn prefixes<'a>(dictionary: &'a Dictionary, input: &str) -> Vec<Row<'a>> {
        let mut found = Vec::new();
        dictionary.visit_prefixes(input, |w| {
            found.push((w.reading, w.surface, w.left, w.right, w.cost));
            true
        });
        found
    }

    #[test]
    fn the_preceding_right_id_selects_the_row_of_a_connection() {
        for matrix in [MATRIX, "2\r\n0\r\n-1\r\n32767\r\n-32768"] {
            let dictionary = Dictionary::parse(matrix, &[]).unwrap();
            let costs = [(0, 0), (0, 1), (1, 0), (1, 1)]
                .map(|(right, left)| dictionary.connection(right, left));
            assert_eq!(costs, [0, -1, i16::MAX, i16::MIN]);
        }
    }

    #[test]
    fn a_matrix_must_have_exactly_the_declared_size() {
        for matrix in [
            "",
            "0\n",
            "1\n",
            "1\n0\n0\n",
            "1\n0\n\n",
            "1\n32768\n",
            "1\nx\n",
            "-1\n0\n",
            "2\n0\n0\n0\n",
            // Gigabytes if reserved, then squares that wrap round to the count.
            "65536\n0\n",
            "4294967296\n",
            "18446744073709551615\n0\n",
        ] {
            let error = Dictionary::parse(matrix, &[]).err();
            assert_eq!(error, Some(DictionaryError::Matrix), "{matrix:?}");
        }
    }

    #[test]
    fn words_are_sorted_whatever_the_order_of_the_source() {
        let first = "きょう\t1\t1\t5\t京\n\
                     きょうと\t1\t1\t9\t京都\n\
                     きょう\t1\t0\t-7\t今日\n";
        let second = "く\t1\t1\t0\t九\n\
                      きょう\t0\t1\t-7\t今日\n\
                      きょう\t0\t0\t-7\t共\n\
                      き\t1\t1\t3\t木\n";
        let expected = [
            ("き", "木", 1, 1, 3),
            ("きょう", "今日", 0, 1, -7),
            ("きょう", "今日", 1, 0, -7),
            ("きょう", "共", 0, 0, -7),
            ("きょう", "京", 1, 1, 5),
            ("きょうと", "京都", 1, 1, 9),
        ];
        for shards in [[first, second], [second, first]] {
            let dictionary = dictionary(&shards);
            assert_eq!(dictionary.len(), 7);
            assert_eq!(prefixes(&dictionary, "きょうとし"), expected);
        }
    }

    #[test]
    fn prefixes_match_a_plain_scan() {
        // All strings of up to four characters, which take one to four bytes.
        let mut strings = vec![String::new()];
        for length in 0..4 {
            let longer: Vec<_> = strings
                .iter()
                .filter(|s| s.chars().count() == length)
                .flat_map(|s| ['a', 'あ', 'い', '𠮷'].map(|c| format!("{s}{c}")))
                .collect();
            strings.extend(longer);
        }
        for step in 1..=20 {
            // Each step leaves out other readings. The rest still grow in length.
            let stored: Vec<_> = strings[step..]
                .iter()
                .step_by(step)
                .map(String::as_str)
                .collect();
            let rows: Vec<_> = stored
                .iter()
                .map(|s| format!("{s}\t0\t0\t0\t{s}\n"))
                .collect();
            let dictionary = dictionary(&[&rows.concat()]);
            for input in &strings {
                let expected: Vec<Row<'_>> = stored
                    .iter()
                    .filter(|s| input.starts_with(**s))
                    .map(|&s| (s, s, 0, 0, 0))
                    .collect();
                assert_eq!(prefixes(&dictionary, input), expected);
            }
        }
    }

    #[test]
    fn a_refused_word_ends_the_visit() {
        let rows = "あ\t0\t0\t1\t亜\nあ\t0\t0\t2\t阿\nあい\t0\t0\t0\t愛\n";
        let dictionary = dictionary(&[rows]);
        for limit in 1..=3 {
            let mut visits = 0;
            dictionary.visit_prefixes("あいう", |_| {
                visits += 1;
                visits < limit
            });
            assert_eq!(visits, limit);
        }
    }

    #[test]
    fn a_malformed_row_is_reported_by_its_position() {
        let error = DictionaryError::Row { shard: 1, line: 2 };
        assert_eq!(error.to_string(), "dictionary shard 1 is invalid at line 2");
        for row in [
            "\n",
            "い",
            "い\t0\t0\t0",
            "\t0\t0\t0\t胃",
            "い\t0\t0\t0\t",
            "い\t2\t0\t0\t胃",
            "い\t0\t2\t0\t胃",
            "い\t-1\t0\t0\t胃",
            "い\t0\t65536\t0\t胃",
            "い\t0\t0\t32768\t胃",
            "い\t0\t0\t0.5\t胃",
            "い\t0\t0\t0\t胃\r",
            "い\t0\t0\t0\t胃\t",
            "い\t0\t0\t0\t胃\tUNKNOWN_LABEL",
            "い\t0\t0\t0\t胃\tSPELLING_CORRECTION\t",
            "い\t2\t0\t0\t胃\tSPELLING_CORRECTION",
        ] {
            let shard = format!("あ\t0\t0\t0\t亜\n{row}");
            let result = Dictionary::parse(MATRIX, &["", &shard]);
            assert_eq!(result.err(), Some(error), "{row:?}");
        }
    }

    #[test]
    fn spelling_corrections_are_left_out() {
        let rows = "あ\t0\t0\t0\t亜\nあい\t0\t0\t0\t愛\tSPELLING_CORRECTION\n";
        let dictionary = dictionary(&[rows]);
        assert_eq!(dictionary.len(), 1);
        assert_eq!(prefixes(&dictionary, "あい"), [("あ", "亜", 0, 0, 0)]);
    }

    #[test]
    fn crlf_and_a_missing_final_line_ending_are_accepted() {
        let dictionary = dictionary(&["あ\t0\t1\t-1\t亜\r\nあい\t1\t0\t1\t愛"]);
        let expected = [("あ", "亜", 0, 1, -1), ("あい", "愛", 1, 0, 1)];
        assert_eq!(prefixes(&dictionary, "あい"), expected);
    }

    #[test]
    fn an_empty_vocabulary_has_no_prefixes() {
        let sources: [&[&str]; 2] = [&[], &["", ""]];
        for shards in sources {
            let dictionary = dictionary(shards);
            assert!(dictionary.is_empty());
            assert_eq!(dictionary.len(), 0);
            assert!(prefixes(&dictionary, "あ").is_empty());
        }
    }

    #[test]
    fn sizes_beyond_the_index_are_rejected_instead_of_wrapping() {
        let parse = |reading, surface, count| {
            let row = format!(
                "{}\t0\t0\t0\t{}\n",
                "a".repeat(reading),
                "b".repeat(surface)
            );
            Dictionary::parse(MATRIX, &[&row.repeat(count)]).map(|dictionary| dictionary.len())
        };
        let limit = usize::from(u16::MAX);
        assert_eq!(parse(limit, limit, 1), Ok(1));
        assert_eq!(parse(1, 1, limit), Ok(limit));
        let over = limit + 1;
        for (reading, surface, count) in [(over, 1, 1), (1, over, 1), (1, 1, over)] {
            let result = parse(reading, surface, count);
            assert_eq!(result, Err(DictionaryError::TooLarge));
        }
    }
}
