// SPDX-License-Identifier: MIT
//! 変換中の読みを文節に分け、文節ごとに候補と選択を保つ。
//!
//! 変換した直後は全文を一文節とし、変換器の全文候補をそのまま並べる。最初の移動か
//! 伸縮で、表示中の表記を変えずに自然な文節へ分ける。その後の伸縮は境界を一文字ずつ
//! 動かす。読みが変わる二文節だけを変換し直し、ほかの文節の選択は保つ。
//!
//! 一度の操作で変換するのは、注目文節の候補一覧と、隣に表示する先頭候補の二回まで。
//! 入力の内容が診断出力に混じらないよう、どの型にも `Debug` を実装しない。
use kanade_converter::{Candidate, Dictionary, ranked as convert};
use kanade_ipc::{Commit, Preedit, Segment, Word, utf16_len};
use kanade_session::{FocusCandidate, Snapshot};

/// 変換器が一度に返せる候補の上限。
const CANDIDATES: usize = 9;

pub(super) struct Clauses {
    /// 空にならない。読みをつなげると、変換を始めたときの読みと常に一致する。
    items: Vec<Clause>,
    /// この文節の候補一覧は必ず作り終えている。
    focus: usize,
    /// 区切りにまだ触れておらず、全文を一文節で見せている。
    whole: bool,
}

struct Clause {
    reading: String,
    /// 操作の間を除いて空にならず、表記は重複しない。一覧を作った後は並べ替えない。
    choices: Vec<Choice>,
    selected: usize,
    /// 候補一覧を作り終えた。注目するまでは表示中の表記だけを持つ。
    listed: bool,
}

struct Choice {
    value: String,
    /// 自然な文節ごとにまとめた語。つなげると文節の読みと `value` になる。
    phrases: Vec<Vec<Word>>,
    transliteration: bool,
}

impl Clauses {
    /// 空の読みと、変換器の上限を超える読みでは `None`。
    #[cfg(test)]
    pub(super) fn new(dict: &Dictionary, reading: &str) -> Option<Self> {
        Self::with_personal(dict, reading, None)
    }

    pub(super) fn with_personal(
        dict: &Dictionary,
        reading: &str,
        personal: Option<&kanade_session::dictionary::PersonalDictionary>,
    ) -> Option<Self> {
        let mut choices = converted(dict, reading, CANDIDATES)?;
        if let Some(personal) = personal {
            let registered = personal.values(reading, false).collect::<Vec<_>>();
            choices.retain(|c| {
                !registered.contains(&c.value.as_str()) && !personal.blocked(reading, &c.value)
            });
            for &value in registered.iter().rev() {
                choices.insert(
                    0,
                    Choice::new(
                        vec![vec![Word {
                            reading: reading.to_owned(),
                            value: value.to_owned(),
                        }]],
                        false,
                    ),
                );
            }
            choices.truncate(CANDIDATES);
            if choices.is_empty() {
                choices.push(Choice::new(
                    vec![vec![Word {
                        reading: reading.to_owned(),
                        value: reading.to_owned(),
                    }]],
                    true,
                ));
            }
        }
        let mut clause = Clause::unlisted(reading.to_owned(), choices);
        clause.extend_homophones(dict, personal);
        // Shift+Tab from the top wraps to a non-learning kana choice.
        clause.add_kana();
        clause.listed = true;
        Some(Self {
            items: vec![clause],
            focus: 0,
            whole: true,
        })
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        let segments: Vec<_> = self
            .items
            .iter()
            .enumerate()
            .map(|(index, clause)| {
                let value = clause.chosen().value.clone();
                Segment {
                    reading: clause.reading.clone(),
                    value_utf16: utf16_len(&value),
                    value,
                    focused: index == self.focus,
                }
            })
            .collect();
        let focused = &self.items[self.focus];
        Snapshot {
            consumed: true,
            converting: true,
            preedit: Preedit {
                cursor_utf16: segments.iter().map(|s| s.value_utf16).sum(),
                segments,
            },
            candidates: focused
                .choices
                .iter()
                .map(|choice| FocusCandidate {
                    value: choice.value.clone(),
                    reading: focused.reading.clone(),
                    annotation: String::new(),
                    transliteration: choice.transliteration,
                    history_deletable: false,
                })
                .collect(),
            selected: focused.selected,
            focused_segment: self.focus,
            ..Default::default()
        }
    }

    /// 注目文節の候補から選ぶ。候補にない表記では何も変えない。
    pub(super) fn select(&mut self, value: &str) -> bool {
        self.items[self.focus].select(value)
    }

    pub(super) fn begin_sentence(&mut self, dict: &Dictionary) {
        self.split(false);
        self.items[self.focus].list(dict);
    }

    pub(super) fn cycle(&mut self, forward: bool) {
        let clause = &mut self.items[self.focus];
        clause.selected = step(clause.selected, clause.choices.len(), forward);
    }

    /// 隣の文節に移り、両端では反対側に回る。分ける前の全文は先頭の文節に注目して
    /// いるとみなし、最初の右移動で二番目、左移動で末尾の文節に移る。
    pub(super) fn focus(&mut self, dict: &Dictionary, forward: bool) {
        self.split(true);
        self.focus = step(self.focus, self.items.len(), forward);
        self.items[self.focus].list(dict);
    }

    /// 注目文節の右端を一文字動かす。分ける前の全文では、先頭の文節の右端を動かす。
    pub(super) fn resize(&mut self, dict: &Dictionary, extend: bool) {
        self.split(false);
        let (at, next) = (self.focus, self.focus + 1);
        // 隣とつなげた読みの中で境界だけを動かすので、どの文字も必ずどちらかに残る。
        let mut text = self.items[at].reading.clone();
        let border = text.len();
        if let Some(clause) = self.items.get(next) {
            text.push_str(&clause.reading);
        }
        let moved = if extend {
            let added = text[border..].chars().next();
            added.map(|c| border + c.len_utf8())
        } else {
            let removed = text[..border].char_indices().next_back();
            removed.map(|(start, _)| start).filter(|&start| start > 0)
        };
        if let Some(border) = moved {
            let (reading, rest) = text.split_at(border);
            let rest = (!rest.is_empty()).then(|| Clause::first(dict, rest));
            let end = self.items.len().min(next + 1);
            self.items.splice(next..end, rest);
            // 読みが変わると表示中の表記は使えない。直後の一覧の先頭を表示する。
            self.items[at] = Clause::unlisted(reading.to_owned(), Vec::new());
            self.whole = false;
        }
        self.items[at].list(dict);
    }

    pub(super) fn commit(&self) -> Commit {
        let chosen = || self.items.iter().map(Clause::chosen);
        Commit {
            reading: self.items.iter().map(|c| c.reading.as_str()).collect(),
            value: chosen().map(|c| c.value.as_str()).collect(),
            words: chosen()
                .flat_map(|c| c.phrases.iter().flatten())
                .cloned()
                .collect(),
            ..Default::default()
        }
    }

    /// 注目文節の表記を置き換える。候補にあればその行を選び、なければ末尾に加える。
    pub(super) fn transliterate(&mut self, value: String) {
        let clause = &mut self.items[self.focus];
        if value.is_empty() || clause.select(&value) {
            return;
        }
        let word = Word {
            reading: clause.reading.clone(),
            value,
        };
        clause.selected = clause.choices.len();
        clause.choices.push(Choice::new(vec![vec![word]], true));
    }

    pub(super) fn focused_reading(&self) -> &str {
        &self.items[self.focus].reading
    }

    /// 全文を文節に分ける。表示中の表記と語の並びは変えない。自然な切れ目がない全文は、
    /// `compounds` のときだけ複合語の中でも分ける。
    fn split(&mut self, compounds: bool) {
        if !self.whole {
            return;
        }
        let shown = self.items[0].chosen();
        let phrases = match shown.phrases.as_slice() {
            [words] if compounds => grouped(words.clone(), true),
            phrases => phrases.to_vec(),
        };
        if phrases.len() < 2 {
            return;
        }
        let transliteration = shown.transliteration;
        let clause = |words: Vec<Word>| {
            let reading = words.iter().map(|w| w.reading.as_str()).collect();
            Clause::unlisted(reading, vec![Choice::new(vec![words], transliteration)])
        };
        self.items = phrases.into_iter().map(clause).collect();
        self.whole = false;
    }
}

impl Clause {
    fn unlisted(reading: String, choices: Vec<Choice>) -> Self {
        Self {
            reading,
            choices,
            selected: 0,
            listed: false,
        }
    }

    /// 先頭の表記だけを決めた文節。残りの候補は注目したときに調べる。
    fn first(dict: &Dictionary, reading: &str) -> Self {
        let choices = converted(dict, reading, 1).unwrap_or_default();
        let mut clause = Self::unlisted(reading.to_owned(), choices);
        if clause.choices.is_empty() {
            clause.add_kana();
        }
        clause
    }

    fn chosen(&self) -> &Choice {
        &self.choices[self.selected]
    }

    fn select(&mut self, value: &str) -> bool {
        let found = self.choices.iter().position(|c| c.value == value);
        self.selected = found.unwrap_or(self.selected);
        found.is_some()
    }

    /// 候補一覧を一度だけ作る。表示中の表記があれば先頭に残す。
    fn list(&mut self, dict: &Dictionary) {
        if self.listed {
            return;
        }
        self.listed = true;
        for choice in converted(dict, &self.reading, CANDIDATES).unwrap_or_default() {
            self.add(choice);
        }
        self.add_kana();
    }

    fn add(&mut self, choice: Choice) {
        if self.choices.iter().all(|c| c.value != choice.value) {
            self.choices.push(choice);
        }
    }

    // The first nine are complete paths. For a short standalone reading keep
    // exact dictionary homophones accessible on later pages as well.
    fn extend_homophones(
        &mut self,
        dict: &Dictionary,
        personal: Option<&kanade_session::dictionary::PersonalDictionary>,
    ) {
        if self.reading.chars().count() > 4 {
            return;
        }
        let reading = self.reading.clone();
        let mut inspected = 0;
        dict.visit_prefixes(&reading, |word| {
            if word.reading != reading {
                return true;
            }
            inspected += 1;
            if !personal.is_some_and(|p| p.blocked(&reading, word.surface))
                && !self.choices.iter().any(|c| c.value == word.surface)
            {
                self.choices.push(Choice::new(
                    vec![vec![Word {
                        reading: reading.clone(),
                        value: word.surface.into(),
                    }]],
                    false,
                ));
            }
            inspected < 64 && self.choices.len() < 32
        });

        static KANJI: std::sync::LazyLock<std::collections::HashMap<&'static str, &'static str>> =
            std::sync::LazyLock::new(|| {
                include_str!("../../../../data/single_kanji.tsv")
                    .lines()
                    .filter_map(|line| line.split_once('\t'))
                    .collect()
            });
        if let Some(values) = KANJI.get(reading.as_str()) {
            for ch in values.chars().take(128) {
                let value = ch.to_string();
                if !personal.is_some_and(|p| p.blocked(&reading, &value)) {
                    self.add(Choice::new(
                        vec![vec![Word {
                            reading: reading.clone(),
                            value,
                        }]],
                        false,
                    ));
                }
            }
        }
    }

    /// 読みのままの表記とカタカナを、変換の結果にかかわらず選べるようにする。語の
    /// 切れ目は先頭の候補に合わせ、かなを選んだ全文も同じ位置で分けられるようにする。
    fn add_kana(&mut self) {
        let base = match self.choices.first() {
            Some(choice) => choice.phrases.clone(),
            None => vec![vec![Word {
                reading: self.reading.clone(),
                value: String::new(),
            }]],
        };
        for spell in [str::to_owned, kanade_llm::katakana] {
            let mut phrases = base.clone();
            for word in phrases.iter_mut().flatten() {
                word.value = spell(&word.reading);
            }
            self.add(Choice::new(phrases, true));
        }
    }
}

impl Choice {
    fn new(phrases: Vec<Vec<Word>>, transliteration: bool) -> Self {
        Self {
            value: phrases.iter().flatten().map(|w| w.value.as_str()).collect(),
            phrases,
            transliteration,
        }
    }
}

fn step(index: usize, count: usize, forward: bool) -> usize {
    (index + if forward { 1 } else { count - 1 }) % count
}

/// 作業量の上限で打ち切られた結果も使う。どの候補も読みの全体を覆っている。
fn converted(dict: &Dictionary, reading: &str, limit: usize) -> Option<Vec<Choice>> {
    let found = convert(dict, reading, limit).ok()?;
    let choice = |c| Choice::new(grouped(words(reading, c), false), false);
    Some(found.candidates.into_iter().map(choice).collect())
}

/// 候補の語の並び。未知の文字は一文字ずつ届くので、記号までは一語にまとめる。
fn words(reading: &str, candidate: Candidate) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    let mut unknown = false;
    for segment in candidate.segments {
        let text = &reading[segment.range];
        let joins = |w: &&mut Word| unknown && segment.unknown && !w.value.ends_with(closes);
        match words.last_mut().filter(joins) {
            Some(word) => {
                word.reading.push_str(text);
                word.value.push_str(&segment.surface);
            }
            None => words.push(Word {
                reading: text.to_owned(),
                value: segment.surface,
            }),
        }
        unknown = segment.unknown;
    }
    words
}

fn grouped(words: Vec<Word>, compounds: bool) -> Vec<Vec<Word>> {
    let mut phrases: Vec<Vec<Word>> = Vec::new();
    for word in words {
        match phrases.last_mut() {
            Some(open) if !starts_phrase(open, &word.value, compounds) => open.push(word),
            _ => phrases.push(vec![word]),
        }
    }
    phrases
}

/// 助詞や記号に続いても文節を始めない、二文字以上のかなの語。
const ATTACHED: &str = "から まで より だけ しか さえ すら こそ など のみ ほど くらい ぐらい \
                        ばかり です でし でしょ だろ だっ って";

/// `open` の次の語から新しい文節を始めるか。変換器は品詞を返さないため、字種と助詞から
/// 推定する。誤って切ると直す手間が増えるので、迷う位置ではつなげる。`compounds` では
/// 「沖縄｜航空」のように、切れ目の手がかりがない長い語の前でも分ける。
fn starts_phrase(open: &[Word], word: &str, compounds: bool) -> bool {
    let before = open.last().map_or("", |w| w.value.as_str());
    let length = word.chars().count();
    // 記号は前の文節に付ける。接頭辞の「お」を含め、一文字だけの文節も作らない。
    if word.starts_with(closes) || (open.len() == 1 && before.chars().nth(1).is_none()) {
        return false;
    }
    let closed = before.ends_with(closes);
    if independent(word) {
        return closed || before.ends_with(hiragana) || (compounds && length > 1);
    }
    let particle = matches!(
        before,
        "は" | "が" | "を" | "に" | "へ" | "と" | "で" | "も"
    );
    (((closed || particle) && length > 1) || (compounds && length > 3))
        && ATTACHED.split(' ').all(|w| w != word)
}

/// 漢字やカタカナを含み、表記から自立語とわかる語。「に対して」や「か月」のように
/// かな一文字で始まる語は除く。ただし「お」と「ご」は、後に続く語の接頭辞とみなす。
fn independent(word: &str) -> bool {
    let kana = |c: char| hiragana(c) || c == 'ー';
    let mut chars = word.chars();
    match (chars.next(), chars.next()) {
        (Some('お' | 'ご'), None) => true,
        _ if word.chars().all(kana) => false,
        (Some(first), Some(second)) => !kana(first) || kana(second) || matches!(first, 'お' | 'ご'),
        _ => true,
    }
}

fn hiragana(c: char) -> bool {
    matches!(c, 'ぁ'..='ゖ')
}

/// 前の文節に付けて、そこで文節を終える記号と空白。
fn closes(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '、' | '。' | '，' | '．' | '！' | '？' | '!' | '?' | '」' | '』' | '）' | ')'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_ipc::{reading, surface};
    use std::collections::HashSet;

    const SENTENCE: &str = "きょうはいしゃにいった";

    /// 1 は自立語、2 は助詞と語尾。助詞から始まる読みだけを不利にする。
    fn dictionary() -> Dictionary {
        let words = "きょう\t1\t1\t10\t今日\n\
                     きょう\t1\t1\t20\t京\n\
                     は\t2\t2\t5\tは\n\
                     いしゃ\t1\t1\t10\t医者\n\
                     いしゃ\t1\t1\t20\t慰謝\n\
                     はいしゃ\t1\t1\t30\t歯医者\n\
                     はいしゃ\t1\t1\t40\t廃車\n\
                     に\t2\t2\t5\tに\n\
                     いっ\t1\t1\t10\t行っ\n\
                     いっ\t1\t1\t20\t言っ\n\
                     た\t2\t2\t5\tた\n\
                     こうくう\t1\t1\t10\t航空\n\
                     よし\t1\t1\t10\t𠮷\n";
        Dictionary::parse("3\n0\n0\n1000\n0\n0\n0\n0\n0\n0\n", &[words]).unwrap()
    }

    /// 注目文節を括弧で囲んだ表示。応答と確定結果がそろっていることも毎回確かめる。
    fn shown(clauses: &Clauses) -> String {
        let out = clauses.snapshot();
        let segments = &out.preedit.segments;
        assert!(out.consumed && out.converting && out.commit.is_none());
        for (index, segment) in segments.iter().enumerate() {
            assert!(!segment.reading.is_empty() && !segment.value.is_empty());
            assert_eq!(segment.value_utf16, utf16_len(&segment.value));
            assert_eq!(segment.focused, index == out.focused_segment);
        }

        let commit = clauses.commit();
        assert_eq!(commit.reading, reading(&out.preedit));
        assert_eq!(commit.value, surface(&out.preedit));
        assert_eq!(out.preedit.cursor_utf16, utf16_len(&commit.value));
        let words = &commit.words;
        assert!(words.iter().all(|w| !w.reading.is_empty()));
        assert!(words.iter().all(|w| !w.value.is_empty()));
        let readings: String = words.iter().map(|w| w.reading.as_str()).collect();
        let values: String = words.iter().map(|w| w.value.as_str()).collect();
        assert_eq!((readings, values), (commit.reading, commit.value));

        let focused = &segments[out.focused_segment];
        assert_eq!(focused.reading, clauses.focused_reading());
        assert_eq!(out.candidates[out.selected].value, focused.value);
        let offered: HashSet<_> = out.candidates.iter().map(|c| &c.value).collect();
        assert_eq!(offered.len(), out.candidates.len());
        assert!(offered.contains(&focused.reading));
        assert!(offered.contains(&kanade_llm::katakana(&focused.reading)));

        let values = segments.iter().map(|s| match s.focused {
            true => format!("[{}]", s.value),
            false => s.value.clone(),
        });
        values.collect::<Vec<_>>().join("|")
    }

    fn words(clauses: &Clauses) -> String {
        let words = clauses.commit().words.into_iter();
        let pairs = words.map(|w| format!("{}/{}", w.reading, w.value));
        pairs.collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn a_new_conversion_keeps_the_ranking_and_offers_kana_after_it() {
        let dict = dictionary();
        let clauses = Clauses::new(&dict, SENTENCE).unwrap();
        assert_eq!(shown(&clauses), "[今日は医者に行った]");
        let offered = clauses.snapshot().candidates;
        let ranked = convert(&dict, SENTENCE, CANDIDATES).unwrap().candidates;
        assert_eq!(ranked.len(), CANDIDATES);
        for (candidate, sentence) in offered.iter().zip(&ranked) {
            assert_eq!(candidate.value, sentence.surface);
            assert_eq!(candidate.reading, SENTENCE);
            assert!(!candidate.transliteration && !candidate.history_deletable);
        }
        let kana: Vec<_> = offered[ranked.len()..]
            .iter()
            .map(|c| (c.value.as_str(), c.transliteration))
            .collect();
        assert_eq!(kana, [(SENTENCE, true), ("キョウハイシャニイッタ", true)]);
    }

    #[test]
    fn widths_count_utf16_units_rather_than_characters() {
        let dict = dictionary();
        let mut clauses = Clauses::new(&dict, "よしに😀").unwrap();
        assert_eq!(shown(&clauses), "[𠮷に😀]");
        assert_eq!(clauses.snapshot().preedit.cursor_utf16, 5);
        clauses.resize(&dict, false);
        assert_eq!(shown(&clauses), "[𠮷]|に😀");
        let preedit = clauses.snapshot().preedit;
        let widths: Vec<_> = preedit.segments.iter().map(|s| s.value_utf16).collect();
        assert_eq!((widths, preedit.cursor_utf16), (vec![2, 3], 5));
    }

    #[test]
    fn the_first_move_divides_the_sentence_without_changing_it() {
        let dict = dictionary();
        for (forward, expected) in [
            (true, "京は|[医者に]|言った"),
            (false, "京は|医者に|[言った]"),
        ] {
            let mut clauses = Clauses::new(&dict, SENTENCE).unwrap();
            assert!(clauses.select("京は医者に言った"));
            let before = words(&clauses);
            assert_eq!(before, "きょう/京 は/は いしゃ/医者 に/に いっ/言っ た/た");
            clauses.focus(&dict, forward);
            assert_eq!(shown(&clauses), expected);
            assert_eq!(words(&clauses), before);
            // 表示中の表記が先頭に残り、その下に別の候補が並ぶ。
            assert_eq!(clauses.snapshot().selected, 0);
            clauses.cycle(true);
            assert_ne!(shown(&clauses), expected);
        }
    }

    #[test]
    fn moves_wrap_around_and_keep_each_selection() {
        let dict = dictionary();
        let mut clauses = Clauses::new(&dict, SENTENCE).unwrap();
        clauses.focus(&dict, true);
        assert!(clauses.select("慰謝に"));
        let offered = clauses.snapshot().candidates;
        clauses.focus(&dict, true);
        assert!(clauses.select("言った"));
        // ほかの文節の候補や、存在しない候補は選べない。
        assert!(!clauses.select("慰謝に") && !clauses.select(""));
        assert_eq!(shown(&clauses), "今日は|慰謝に|[言った]");
        clauses.focus(&dict, true);
        assert_eq!(shown(&clauses), "[今日は]|慰謝に|言った");
        clauses.focus(&dict, false);
        assert_eq!(shown(&clauses), "今日は|慰謝に|[言った]");
        clauses.focus(&dict, false);
        assert_eq!(shown(&clauses), "今日は|[慰謝に]|言った");
        assert!(clauses.snapshot().candidates == offered);
        assert_eq!(
            words(&clauses),
            "きょう/今日 は/は いしゃ/慰謝 に/に いっ/言っ た/た"
        );
    }

    #[test]
    fn one_resize_corrects_a_boundary_and_keeps_distant_selections() {
        let dict = dictionary();
        let mut clauses = Clauses::new(&dict, SENTENCE).unwrap();
        clauses.resize(&dict, true);
        assert_eq!(shown(&clauses), "[今日はい]|しゃに|行った");

        let mut clauses = Clauses::new(&dict, SENTENCE).unwrap();
        clauses.resize(&dict, false);
        assert_eq!(shown(&clauses), "[今日]|歯医者に|行った");
        clauses.focus(&dict, false);
        assert!(clauses.select("言った"));
        clauses.focus(&dict, true);
        clauses.resize(&dict, true);
        assert_eq!(shown(&clauses), "[今日は]|医者に|言った");
        clauses.resize(&dict, false);
        clauses.focus(&dict, true);
        assert_eq!(shown(&clauses), "今日|[歯医者に]|言った");
        assert!(clauses.select("廃車に"));
        assert_eq!(
            words(&clauses),
            "きょう/今日 はいしゃ/廃車 に/に いっ/言っ た/た"
        );
    }

    #[test]
    fn clauses_join_and_divide_without_dropping_unknown_characters() {
        let dict = dictionary();
        let mut clauses = Clauses::new(&dict, "きょうはぺ").unwrap();
        clauses.resize(&dict, true);
        assert_eq!(shown(&clauses), "[今日はぺ]");
        // 一文字の文節はそれ以上縮まない。
        for expected in [
            "[今日は]|ぺ",
            "[今日]|はぺ",
            "[きょ]|うはぺ",
            "[き]|ょうはぺ",
            "[き]|ょうはぺ",
        ] {
            clauses.resize(&dict, false);
            assert_eq!(shown(&clauses), expected);
        }
        for _ in 0..8 {
            clauses.resize(&dict, true);
        }
        assert_eq!(shown(&clauses), "[今日はぺ]");
    }

    #[test]
    fn a_sentence_joined_by_hand_is_not_divided_again() {
        let dict = dictionary();
        let mut clauses = Clauses::new(&dict, "きょうはいしゃ").unwrap();
        for _ in 0..3 {
            clauses.resize(&dict, true);
        }
        assert_eq!(shown(&clauses), "[今日は医者]");
        for forward in [true, false] {
            clauses.focus(&dict, forward);
            assert_eq!(shown(&clauses), "[今日は医者]");
        }
        // 末尾の文節を縮めると、残りが新しい文節になる。
        clauses.resize(&dict, false);
        assert_eq!(shown(&clauses), "[今日はいし]|ゃ");
    }

    #[test]
    fn a_compound_is_divided_by_a_move_but_shrinks_from_its_end() {
        let dict = dictionary();
        let whole = Clauses::new(&dict, "きょうこうくう").unwrap();
        assert_eq!(shown(&whole), "[今日航空]");
        let mut moved = Clauses::new(&dict, "きょうこうくう").unwrap();
        moved.focus(&dict, true);
        assert_eq!(shown(&moved), "今日|[航空]");
        let mut resized = Clauses::new(&dict, "きょうこうくう").unwrap();
        resized.resize(&dict, false);
        assert_eq!(shown(&resized), "[今日こうく]|う");
        // 分けられる語がなければ、全文の一文節のまま残る。
        let mut word = Clauses::new(&dict, "きょうは").unwrap();
        word.focus(&dict, true);
        assert_eq!(shown(&word), "[今日は]");
    }

    #[test]
    fn a_sentence_shown_in_kana_is_divided_at_the_same_places() {
        let dict = dictionary();
        let mut clauses = Clauses::new(&dict, SENTENCE).unwrap();
        clauses.cycle(false);
        assert_eq!(shown(&clauses), "[キョウハイシャニイッタ]");
        clauses.focus(&dict, true);
        assert_eq!(shown(&clauses), "キョウハ|[イシャニ]|イッタ");
        assert!(clauses.select("医者に"));
        assert_eq!(shown(&clauses), "キョウハ|[医者に]|イッタ");
    }

    #[test]
    fn a_transliteration_is_added_once_and_stays_with_its_clause() {
        let dict = dictionary();
        let mut clauses = Clauses::new(&dict, SENTENCE).unwrap();
        clauses.focus(&dict, true);
        let count = clauses.snapshot().candidates.len();
        for _ in 0..2 {
            clauses.transliterate("ｲｼｬﾆ".into());
            assert_eq!(shown(&clauses), "今日は|[ｲｼｬﾆ]|行った");
            assert_eq!(clauses.snapshot().candidates.len(), count + 1);
        }
        assert!(clauses.snapshot().candidates[count].transliteration);
        // 空の表記で入力を消さない。既にある表記は、その候補を選び直す。
        clauses.transliterate(String::new());
        assert_eq!(shown(&clauses), "今日は|[ｲｼｬﾆ]|行った");
        clauses.transliterate("イシャニ".into());
        assert_eq!(shown(&clauses), "今日は|[イシャニ]|行った");
        assert_eq!(clauses.snapshot().candidates.len(), count + 1);
        clauses.cycle(true);
        clauses.focus(&dict, true);
        clauses.focus(&dict, false);
        assert_eq!(shown(&clauses), "今日は|[ｲｼｬﾆ]|行った");
        assert_eq!(
            words(&clauses),
            "きょう/今日 は/は いしゃに/ｲｼｬﾆ いっ/行っ た/た"
        );

        // 全文を置き換えた表記は分けられないので、移動しても残す。
        let mut whole = Clauses::new(&dict, SENTENCE).unwrap();
        whole.transliterate("kyouhaishaniitta".into());
        whole.focus(&dict, true);
        assert_eq!(shown(&whole), "[kyouhaishaniitta]");
    }

    #[test]
    fn candidates_are_visited_once_in_each_direction() {
        let dict = dictionary();
        let mut clauses = Clauses::new(&dict, SENTENCE).unwrap();
        let offered = clauses.snapshot().candidates;
        for index in (1..offered.len()).chain([0]) {
            clauses.cycle(true);
            assert_eq!(shown(&clauses), format!("[{}]", offered[index].value));
        }
        for index in (0..offered.len()).rev() {
            clauses.cycle(false);
            assert_eq!(shown(&clauses), format!("[{}]", offered[index].value));
        }
    }

    #[test]
    fn no_sequence_of_edits_loses_input() {
        let dict = dictionary();
        let long = SENTENCE.repeat(4);
        for input in [SENTENCE, "ぬ😀よしは、ぺ ー9aに", "ん", &long] {
            let mut clauses = Clauses::new(&dict, input).unwrap();
            let mut seed = 1_u32;
            for _ in 0..600 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let forward = seed >> 31 == 1;
                match (seed >> 24) % 8 {
                    0..=2 => clauses.resize(&dict, forward),
                    3 | 4 => clauses.focus(&dict, forward),
                    5 | 6 => clauses.cycle(forward),
                    _ => clauses.transliterate(format!("{}!", clauses.focused_reading())),
                }
                shown(&clauses);
                assert_eq!(clauses.commit().reading, input);
            }
        }
    }

    #[test]
    fn a_truncated_conversion_still_covers_the_reading() {
        // 調べられる語数を超え、末尾に近い語が候補から外れる。
        let rows: String = (0..1_100)
            .map(|i| format!("あ\t0\t0\t{i}\t字{i}\n"))
            .collect();
        let dict = Dictionary::parse("1\n0\n", &[&rows]).unwrap();
        let input = "あ".repeat(256);
        assert!(convert(&dict, &input, 1).unwrap().truncated);
        let mut clauses = Clauses::new(&dict, &input).unwrap();
        shown(&clauses);
        clauses.resize(&dict, false);
        shown(&clauses);
        assert_eq!(clauses.commit().reading, input);
    }

    #[test]
    fn readings_the_converter_rejects_are_left_unconverted() {
        let dict = dictionary();
        assert!(Clauses::new(&dict, "").is_none());
        assert!(Clauses::new(&dict, &"ん".repeat(257)).is_none());
        assert!(Clauses::new(&dict, &"ん".repeat(256)).is_some());
    }

    #[test]
    fn phrases_begin_at_independent_words() {
        let divided = |text: &str, compounds| {
            let word = |w: &str| Word {
                reading: w.into(),
                value: w.into(),
            };
            let phrases = grouped(text.split(' ').map(word).collect(), compounds);
            let joined = |p: &Vec<Word>| p.iter().map(|w| w.value.as_str()).collect::<String>();
            phrases.iter().map(joined).collect::<Vec<_>>().join("|")
        };
        for (text, expected) in [
            ("今日 は 医者 に 行っ た", "今日は|医者に|行った"),
            ("それ は いい です ね", "それは|いいですね"),
            ("学校 に しか 行か ない", "学校にしか|行かない"),
            ("家 に ばかり いる", "家にばかりいる"),
            ("私 は お 茶 を 飲み ます", "私は|お茶を|飲みます"),
            ("私 は ご飯 を 食べる", "私は|ご飯を|食べる"),
            ("それ に対して 考える", "それに対して|考える"),
            ("3 か月 後 に 始める", "3か月後に|始める"),
            ("その 後 、 どう ぞ 。 はい", "その|後、|どうぞ。|はい"),
            ("彼 は 「 行く 」 と 言っ た", "彼は|「行く」と|言った"),
            ("楽しい わ ー", "楽しいわー"),
            ("沖縄 航空 の 便", "沖縄航空の|便"),
        ] {
            assert_eq!(divided(text, false), expected);
            assert!(divided(text, true).split('|').count() >= expected.split('|').count());
        }
        for (text, expected) in [
            ("沖縄 航空 ビルディング", "沖縄|航空|ビルディング"),
            ("神奈川 県 横浜 市", "神奈川県|横浜市"),
            (
                "未来 さん ありがとう ござい ます",
                "未来さん|ありがとうございます",
            ),
            ("入力 し まし た", "入力しました"),
        ] {
            assert!(!divided(text, false).contains('|'));
            assert_eq!(divided(text, true), expected);
        }
    }
}
