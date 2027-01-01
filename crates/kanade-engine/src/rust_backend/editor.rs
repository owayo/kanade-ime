// SPDX-License-Identifier: MIT
//! 未確定の文字列を、表示する文字の単位で編集する。
//!
//! 打った内容は「まとまり」の列で持つ。ローマ字は、続きのキーで表示が変わらなくなる
//! 位置で区切り、まとまりごとに `Composer` へ打ち直して表示を作る。記号、数字、
//! そのまま入れた文字は、一文字で一つのまとまりになる。
//!
//! - 続きを待つローマ字には、カーソルが直後にあるときだけ次のキーがつながる。
//! - 待っている `n` は、カーソルが離れるか後ろに文字が入ると「ん」になる。
//! - 複数の文字になったまとまりの途中を編集するときは、表示どおりの文字へ置き換えて
//!   から編集する。表示と読みは変わらず、そのまとまりの打鍵だけを失う。
//! - 大文字を打つと、そこから続く ASCII の並びを英字として扱い、打ったとおりに入れる。
//!   大文字が二つ以上続いた直後の小文字からは、かなへ戻る。
//! - `reading()` は `preedit()` と同じ文字数になる。違うのは、待っている `n` を「ん」に
//!   することと、全角数字を半角にすることだけで、UTF-16 の位置は両方に使える。
//!
//! 入力の内容が診断出力に混じらないよう、どの型にも `Debug` を実装しない。
use kanade_composer::Composer;
use kanade_session::InputSettings;

/// 一つの未確定文字列に入る打鍵の数。そのまま入れた文字は一文字を一打鍵と数える。
const MAX_KEYS: usize = 256;
/// 先頭への挿入で後ろの 256 文字を残したまま、母音を待てる長さ。
const PENDING_KEYS: usize = 3;

/// `~` で打つ波ダッシュ。Windows では全角チルダにする。
const WAVE: char = if cfg!(windows) { '～' } else { '〜' };

#[derive(Clone)]
struct Chunk {
    /// 打ったキー。そのまま入れた文字では、その文字を半角にしたもの。
    raw: String,
    /// 表示する文字。空にならない。
    text: String,
    /// 続きのキーを待っている。
    open: bool,
}

impl Chunk {
    /// そのまま表示する一文字。
    fn fixed(ch: char) -> Self {
        Self::mark(narrow(ch), ch)
    }

    /// `key` を打って `shown` を表示する一文字。
    fn mark(key: char, shown: char) -> Self {
        Self {
            raw: key.into(),
            text: shown.into(),
            open: false,
        }
    }

    fn chars(&self) -> usize {
        self.text.chars().count()
    }

    /// 母音を待つ `n` で終わっている。
    fn waiting_n(&self) -> bool {
        self.open && self.text.ends_with('n')
    }
}

#[derive(Clone, Default)]
pub(super) struct Editor {
    chunks: Vec<Chunk>,
    /// カーソルより前にある表示文字の数。
    cursor: usize,
}

impl Editor {
    /// 接続が切れたときの未変換の表示を戻す。変換用の読みでは「ん」になって
    /// いる子音も、表示に n が残っていれば次の母音とつなげられる。
    pub(super) fn restore_preedit(shown: &str, cursor_utf16: u32) -> Option<Self> {
        let mut editor = Self::restore(shown, cursor_utf16)?;
        if !editor.latin().0 && editor.cursor != 0 {
            let (index, _) = editor.locate(editor.cursor - 1);
            if let Some(chunk) = editor.chunks.get_mut(index)
                && chunk.text == "n"
                && chunk.raw == "n"
            {
                chunk.open = true;
            }
        }
        Some(editor)
    }

    /// キーや文字を打つ。ローマ字はかなにし、記号は設定に従う。全部を受け取れたとき
    /// だけ反映する。表示できない文字があるか、打鍵の上限を超えるなら何も変えない。
    pub(super) fn insert(&mut self, text: &str, input: InputSettings) -> bool {
        self.edit(text, |editor, ch| editor.type_char(ch, input))
    }

    /// テンキーの数字や空白のように、変換しない文字をそのまま入れる。
    pub(super) fn literal(&mut self, text: &str) -> bool {
        self.edit(text, |editor, ch| {
            editor.put(Chunk::fixed(ch));
            true
        })
    }

    /// 文書が受け取った読みを、表示もカーソルもそのままに作り直す。カーソルの直前で
    /// 続きを待っていたローマ字は打ち直し、次のキーとつながるようにする。空の読み、
    /// 上限を超える読み、表示できない文字、文字の途中を指すカーソルは断る。
    pub(super) fn restore(reading: &str, cursor_utf16: u32) -> Option<Self> {
        // 先頭で打ちかけのローマ字を保持したまま切断した場合も復元する。
        let extra = reading
            .bytes()
            .take(PENDING_KEYS)
            .take_while(u8::is_ascii_alphabetic)
            .count();
        if reading.is_empty()
            || reading.chars().count() > MAX_KEYS + extra
            || !reading.chars().all(printable)
        {
            return None;
        }
        let mut units = 0;
        let mut split = (cursor_utf16 == 0).then_some(0);
        for (at, ch) in reading.char_indices() {
            units += ch.len_utf16() as u32;
            if units == cursor_utf16 {
                split = Some(at + ch.len_utf8());
            }
        }
        let (before, after) = reading.split_at(split?);
        // 続きを待つローマ字は三文字まで。長いほうから試す。
        let waiting = before
            .bytes()
            .rev()
            .take(PENDING_KEYS)
            .take_while(u8::is_ascii_lowercase)
            .count();
        let mut editor = (0..=waiting)
            .rev()
            .find_map(|keys| Self::retyped(before, keys))?;
        // カーソルより後ろは並べるだけにする。打った扱いにすると、直前で待っている
        // ローマ字の表示が変わることがある。
        editor.chunks.extend(after.chars().map(Chunk::fixed));
        Some(editor)
    }

    /// 末尾の `keys` 文字を打ち直し、それより前は文字のまま並べる。打ち直した部分が
    /// 同じ表示と読みのまま続きを待つときだけ成功する。
    fn retyped(text: &str, keys: usize) -> Option<Self> {
        let (fixed, typed) = text.split_at(text.len() - keys);
        // 固定部分に打鍵待ちの文字はない。各文字を挿入するたびにカーソルを
        // 探し直すと復元が文字数の二乗に比例するので、一度に組み立てる。
        let chunks: Vec<_> = fixed.chars().map(Chunk::fixed).collect();
        let kept = chunks.len();
        let mut editor = Self {
            chunks,
            cursor: kept,
        };
        if keys == 0 {
            return Some(editor);
        }
        let waits = editor.insert(typed, InputSettings::default())
            && matches!(
                &editor.chunks[kept..],
                [chunk] if chunk.open && chunk.text == typed && !chunk.waiting_n()
            );
        waits.then_some(editor)
    }

    /// カーソルの前の一文字を消す。消す文字がなければ `false`。
    pub(super) fn backspace(&mut self) -> bool {
        let Some(position) = self.cursor.checked_sub(1) else {
            return false;
        };
        if !self.remove(position) {
            return false;
        }
        self.cursor = position;
        self.settle();
        true
    }

    /// カーソルの後ろの一文字を消す。消す文字がなければ `false`。
    pub(super) fn delete(&mut self) -> bool {
        if !self.remove(self.cursor) {
            return false;
        }
        self.settle();
        true
    }

    pub(super) fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
        self.settle();
    }

    pub(super) fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.len());
        self.settle();
    }

    pub(super) fn home(&mut self) {
        self.cursor = 0;
        self.settle();
    }

    pub(super) fn end(&mut self) {
        self.cursor = self.len();
        self.settle();
    }

    /// 表示する文字列。続きを待つローマ字は打ったままの字で見せる。
    pub(super) fn preedit(&self) -> String {
        self.chunks
            .iter()
            .map(|chunk| chunk.text.as_str())
            .collect()
    }

    /// 変換に渡す読み。待っている `n` は「ん」に、全角数字は半角にする。
    pub(super) fn reading(&self) -> String {
        let mut reading = String::new();
        for chunk in &self.chunks {
            let stem = chunk.text.strip_suffix('n').filter(|_| chunk.open);
            reading.extend(stem.unwrap_or(&chunk.text).chars().map(|ch| match ch {
                '０'..='９' => narrow(ch),
                _ => ch,
            }));
            if stem.is_some() {
                reading.push('ん');
            }
        }
        reading
    }

    /// カーソルの位置。`preedit()` と `reading()` のどちらにも使える。
    pub(super) fn cursor_utf16(&self) -> u32 {
        self.shown()
            .take(self.cursor)
            .map(|ch| ch.len_utf16() as u32)
            .sum()
    }

    /// 打ったキーの並び。キーが分からない文字は、その文字を半角にして返す。
    pub(super) fn raw(&self) -> String {
        self.chunks.iter().map(|chunk| chunk.raw.as_str()).collect()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    fn shown(&self) -> impl Iterator<Item = char> + '_ {
        self.chunks.iter().flat_map(|chunk| chunk.text.chars())
    }

    fn len(&self) -> usize {
        self.chunks.iter().map(Chunk::chars).sum()
    }

    fn keys(&self) -> usize {
        self.chunks
            .iter()
            .map(|chunk| chunk.raw.chars().count())
            .sum()
    }

    /// 末尾で次のキーを待っている部分を取り出す。英字入力では大文字が
    /// 1 文字か連続するかで次の小文字の扱いが変わる。
    fn take_pending(&mut self) -> Self {
        let mut cut = self.chunks.len();
        if self.chunks.last().is_some_and(|last| last.open) {
            cut -= 1;
        } else if self.latin().0
            && let Some(start) = self
                .chunks
                .iter()
                .rposition(|c| c.text.starts_with(|ch: char| ch.is_ascii_uppercase()))
        {
            cut = start;
            if cut > 0
                && self.chunks[cut - 1]
                    .text
                    .ends_with(|ch: char| ch.is_ascii_uppercase())
            {
                cut -= 1;
            }
        }
        let chunks = self.chunks.split_off(cut);
        let cursor = chunks.iter().map(Chunk::chars).sum::<usize>();
        self.cursor -= cursor;
        Self { chunks, cursor }
    }

    /// 「…ky｜い」に a を足すときは「…」だけを確定し「きゃ｜い」を残す。
    /// 先頭で 256 文字がすべてカーソルの後ろにあるときも、後ろは確定しない。
    pub(super) fn continue_at_limit(
        &self,
        insert: impl Fn(&mut Self) -> bool,
    ) -> Option<(Self, Self)> {
        let mut prefix = self.clone();
        let at = prefix.boundary();
        let suffix = prefix.chunks.split_off(at);
        let mut next = prefix.take_pending();
        if !insert(&mut next) {
            // 促音が連続すると「っ…っk」が一つのまとまりになる。
            // 確定できる部分と末尾の子音を、切断時と同じ手順で分け直す。
            let mut rebuilt = Self::restore_preedit(&next.preedit(), next.cursor_utf16())?;
            next = rebuilt.take_pending();
            if rebuilt.is_empty() || !insert(&mut next) {
                return None;
            }
            prefix.cursor += rebuilt.cursor;
            prefix.chunks.extend(rebuilt.chunks);
        }
        let suffix_keys: usize = suffix.iter().map(|c| c.raw.chars().count()).sum();
        if next.keys() + suffix_keys > MAX_KEYS {
            let waiting = next.take_pending();
            prefix.cursor += next.cursor;
            prefix.chunks.extend(next.chunks);
            next = waiting;
        }
        next.chunks.extend(suffix);
        (next.keys() <= MAX_KEYS + PENDING_KEYS).then_some((prefix, next))
    }

    /// 写しに一文字ずつ入れ、全部を受け取れて上限に収まるときだけ置き換える。
    fn edit(&mut self, text: &str, mut accept: impl FnMut(&mut Self, char) -> bool) -> bool {
        if text.is_empty() || !text.chars().all(printable) {
            return false;
        }
        let mut next = self.clone();
        if !text.chars().all(|ch| accept(&mut next, ch)) || next.keys() > MAX_KEYS {
            return false;
        }
        *self = next;
        true
    }

    fn type_char(&mut self, ch: char, input: InputSettings) -> bool {
        let (latin, capitals) = self.latin();
        match ch {
            'a'..='z' if !latin || capitals > 1 => self.key(ch),
            // `n'` は「ん」を区切る。ほかの位置では記号として打つ。
            '\'' if !latin && self.waits_after_n() => self.key(ch),
            '!'..='~' if !latin && !ch.is_ascii_alphabetic() => {
                self.put(Chunk::mark(ch, mark(ch, input)));
                true
            }
            _ => {
                self.put(Chunk::fixed(ch));
                true
            }
        }
    }

    /// カーソルの直前まで続く ASCII の並びをたどり、英字として打っている途中かどうかと、
    /// 末尾に続く大文字の数を返す。表示だけで決まるので、作り直したあとも変わらない。
    fn latin(&self) -> (bool, usize) {
        let before: Vec<char> = self.shown().take(self.cursor).collect();
        let start = before
            .iter()
            .rposition(|ch| !matches!(ch, ' '..='~'))
            .map_or(0, |at| at + 1);
        let (mut latin, mut capitals) = (false, 0);
        for ch in &before[start..] {
            if ch.is_ascii_uppercase() {
                latin = true;
                capitals += 1;
            } else {
                if ch.is_ascii_lowercase() && capitals > 1 {
                    latin = false;
                }
                capitals = 0;
            }
        }
        (latin, capitals)
    }

    /// `position` 番目の表示文字を含むまとまりと、その中での位置。まとまりの境目では
    /// 後ろ側を、末尾ではまとまりの数を返す。
    fn locate(&self, position: usize) -> (usize, usize) {
        let mut rest = position;
        for (index, chunk) in self.chunks.iter().enumerate() {
            let chars = chunk.chars();
            if rest < chars {
                return (index, rest);
            }
            rest -= chars;
        }
        (self.chunks.len(), 0)
    }

    fn waits_after_n(&self) -> bool {
        let (index, offset) = self.locate(self.cursor);
        offset == 0 && index > 0 && self.chunks[index - 1].waiting_n()
    }

    /// カーソルがまとまりの途中にあれば、そのまとまりを表示どおりの文字に分ける。
    /// カーソルの直後にあるまとまりの番号を返す。
    fn boundary(&mut self) -> usize {
        let (index, offset) = self.locate(self.cursor);
        if offset == 0 {
            return index;
        }
        let fixed: Vec<Chunk> = self.chunks[index].text.chars().map(Chunk::fixed).collect();
        self.chunks.splice(index..=index, fixed);
        index + offset
    }

    /// ローマ字のキーを打つ。直前のまとまりが続きを待っていれば、それに足して打ち直す。
    fn key(&mut self, key: char) -> bool {
        let index = self.boundary();
        let joined = index.checked_sub(1).filter(|&at| self.chunks[at].open);
        let (range, mut keys, replaced) = match joined {
            Some(at) => (
                at..index,
                self.chunks[at].raw.clone(),
                self.chunks[at].chars(),
            ),
            None => (index..index, String::new(), 0),
        };
        keys.push(key);
        let Some(typed) = compose(&keys) else {
            return false;
        };
        self.cursor = self.cursor - replaced + typed.iter().map(Chunk::chars).sum::<usize>();
        self.chunks.splice(range, typed);
        self.settle();
        true
    }

    /// ローマ字にならない一文字をカーソルの位置に入れる。直前で待っていたローマ字は、
    /// `Composer` が次のキーで決めるのと同じ形にする。
    fn put(&mut self, chunk: Chunk) {
        let index = self.boundary();
        if let Some(before) = index.checked_sub(1).map(|at| &mut self.chunks[at])
            && before.open
            && let Some(text) = followed(&before.raw)
            && text != before.text
        {
            self.cursor = self.cursor - before.chars() + text.chars().count();
            before.text = text;
            before.open = false;
        }
        self.cursor += chunk.chars();
        self.chunks.insert(index, chunk);
        self.settle();
    }

    /// 待っている `n` を `n` のまま見せるのは、カーソルが直後にある間だけにする。
    fn settle(&mut self) {
        let mut end = 0;
        for chunk in &mut self.chunks {
            end += chunk.chars();
            if chunk.waiting_n() && end != self.cursor {
                chunk.text.pop();
                chunk.text.push('ん');
                chunk.open = false;
            }
        }
    }

    /// `position` 番目の表示文字を消す。同じまとまりに残る文字は、キーを一つ抜いて
    /// 打ち直せるならそうし、できなければ表示どおりの文字にする。
    fn remove(&mut self, position: usize) -> bool {
        let (index, offset) = self.locate(position);
        let Some(chunk) = self.chunks.get(index) else {
            return false;
        };
        let rest: String = chunk
            .text
            .chars()
            .enumerate()
            .filter(|&(at, _)| at != offset)
            .map(|(_, ch)| ch)
            .collect();
        let kept = if rest.is_empty() {
            Vec::new()
        } else {
            without_key(chunk, offset, &rest)
                .unwrap_or_else(|| rest.chars().map(Chunk::fixed).collect())
        };
        self.chunks.splice(index..=index, kept);
        true
    }
}

/// キーの並びを、あとのキーで表示が変わらない位置で区切る。続きを待つ残りは最後の
/// まとまりになる。`Composer` が受け取らないキーがあれば `None`。
fn compose(keys: &str) -> Option<Vec<Chunk>> {
    let mut composer = Composer::default();
    let mut chunks = Vec::new();
    let (mut start, mut shown) = (0, 0);
    for (at, key) in keys.char_indices() {
        composer.push(key).ok()?;
        let text = composer.preedit();
        if waits(&mut composer, &text) {
            continue;
        }
        let end = at + key.len_utf8();
        chunks.push(Chunk {
            raw: keys[start..end].to_owned(),
            text: text.get(shown..)?.to_owned(),
            open: false,
        });
        (start, shown) = (end, text.len());
    }
    if start < keys.len() {
        chunks.push(Chunk {
            raw: keys[start..].to_owned(),
            text: composer.preedit().get(shown..)?.to_owned(),
            open: true,
        });
    }
    chunks
        .iter()
        .all(|chunk| !chunk.text.is_empty())
        .then_some(chunks)
}

/// 続きを待つキーがあるか。母音を足して単独の「あ」が増えるだけなら、待っていない。
/// 上限で試せないときは待っているものとする。待っていないまとまりに足して打ち直しても
/// 結果は変わらない。
fn waits(composer: &mut Composer, text: &str) -> bool {
    if composer.push('a').is_err() {
        return true;
    }
    let alone = composer.preedit().strip_prefix(text) == Some("あ");
    composer.backspace();
    !alone
}

/// 続きを待つキーの後ろに、ローマ字にならない文字が来たときの表示。待っていた `n` は
/// 「ん」になる。上限で試せないときは `None`。
fn followed(keys: &str) -> Option<String> {
    let mut composer = Composer::default();
    for key in keys.chars() {
        composer.push(key).ok()?;
    }
    composer.push(',').ok()?;
    composer.preedit().strip_suffix('、').map(str::to_owned)
}

/// 消した文字と同じ位置のキーを一つ抜いて打ち直す。位置は末尾から数え、次に先頭から
/// 数える。残りの表示をそのまま再現できるときだけ採用する。
fn without_key(chunk: &Chunk, offset: usize, rest: &str) -> Option<Vec<Chunk>> {
    if !chunk.raw.is_ascii() {
        return None;
    }
    let from_end = chunk.raw.len().checked_sub(chunk.chars() - offset)?;
    let places = [Some(from_end), (offset != from_end).then_some(offset)];
    places.into_iter().flatten().find_map(|at| {
        let mut keys = chunk.raw.clone();
        if at >= keys.len() {
            return None;
        }
        keys.remove(at);
        let typed = compose(&keys)?;
        typed
            .iter()
            .flat_map(|chunk| chunk.text.chars())
            .eq(rest.chars())
            .then_some(typed)
    })
}

/// 一行の未確定文字列に置ける文字。制御文字、行と段落の区切り、文字の向きを変える
/// 制御、注釈の制御、非文字を除く。
fn printable(ch: char) -> bool {
    !(ch.is_control()
        || matches!(
            ch,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{fdd0}'..='\u{fdef}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffc}'
        )
        || ch as u32 & 0xfffe == 0xfffe)
}

/// かなを打っているときに、英字でない ASCII のキーが打つ文字。
fn mark(key: char, input: InputSettings) -> char {
    let [comma, period] = input.punctuation.marks();
    let [open, close, slash] = input.symbols.marks();
    match key {
        ',' => comma,
        '.' => period,
        '[' => open,
        ']' => close,
        '/' => slash,
        '-' => 'ー',
        '~' => WAVE,
        '"' => '”',
        '\'' => '’',
        '\\' => '￥',
        _ => char::from_u32(key as u32 + 0xfee0).unwrap_or(key),
    }
}

/// 全角の英数字と記号、全角の空白を半角にする。
fn narrow(ch: char) -> char {
    match ch {
        '！'..='～' => char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch),
        '　' => ' ',
        _ => ch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_session::{PunctuationMethod, SymbolMethod};

    // 失敗しても入力の内容が出ないよう、文字列は `assert_eq!` で比べない。
    // 表の検査は行番号だけを出す。

    fn settings() -> InputSettings {
        InputSettings::default()
    }

    fn typed(text: &str) -> Editor {
        let mut editor = Editor::default();
        assert!(editor.insert(text, settings()));
        editor
    }

    fn shows(editor: &Editor, preedit: &str, reading: &str, cursor: u32) -> bool {
        editor.preedit() == preedit
            && editor.reading() == reading
            && editor.cursor_utf16() == cursor
    }

    /// `<` `>` `^` `$` でカーソルを動かし、`B` `D` で前後を消し、ほかは打つ。
    fn run(script: &str) -> Editor {
        let mut editor = Editor::default();
        for step in script.chars() {
            match step {
                '<' => editor.left(),
                '>' => editor.right(),
                '^' => editor.home(),
                '$' => editor.end(),
                'B' => {
                    editor.backspace();
                }
                'D' => {
                    editor.delete();
                }
                key => assert!(editor.insert(key.encode_utf8(&mut [0; 4]), settings())),
            }
        }
        editor
    }

    fn next(state: &mut u32) -> usize {
        *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (*state >> 8) as usize
    }

    #[test]
    fn typing_at_the_end_matches_the_composer_key_by_key() {
        const KEYS: &[u8] = b"abcdefghijklmnopqrstuvwxyznnnyyxtshaiueo,.-0139";
        for seed in 1..=24_u32 {
            let mut state = seed;
            let mut editor = Editor::default();
            let mut composer = Composer::default();
            let mut keys = String::new();
            for step in 0..1_500 {
                let key = char::from(KEYS[next(&mut state) % KEYS.len()]);
                let accepted = editor.insert(key.encode_utf8(&mut [0; 4]), settings());
                assert!(
                    accepted == composer.push(key).is_ok(),
                    "seed {seed}, step {step}"
                );
                if accepted {
                    keys.push(key);
                } else {
                    // 上限では何も変わらない。確かめてから次の文字列を始める。
                    assert!(keys.len() == MAX_KEYS, "seed {seed}, step {step}");
                }
                assert!(
                    editor.preedit() == composer.preedit()
                        && editor.reading() == composer.reading()
                        && editor.raw() == keys
                        && editor.cursor_utf16() as usize
                            == editor.preedit().encode_utf16().count(),
                    "seed {seed}, step {step}"
                );
                if !accepted || next(&mut state).is_multiple_of(97) {
                    editor = Editor::default();
                    composer.clear();
                    keys.clear();
                }
            }
        }
    }

    #[test]
    fn waiting_keys_join_the_next_key_only_at_the_caret() {
        let cases = [
            // 待っている子音は、カーソルが戻ればつながる。
            ("k<>a", "か", "か", 1),
            ("sh^$a", "しゃ", "しゃ", 2),
            // 待っている n は、カーソルが離れると「ん」になる。
            ("kan", "かn", "かん", 2),
            ("kan<", "かん", "かん", 1),
            ("kan<>a", "かんあ", "かんあ", 3),
            ("kan^", "かん", "かん", 0),
            ("kana", "かな", "かな", 2),
            ("kan'a", "かんあ", "かんあ", 3),
            ("kann", "かん", "かん", 2),
            ("kanna", "かんあ", "かんあ", 3),
            ("kannn", "かんn", "かんん", 3),
            ("kannna", "かんな", "かんな", 3),
            ("kann<>e", "かんえ", "かんえ", 3),
            // 文字の間に打ったローマ字も、その場で組み立てる。
            ("kaki<k", "かkき", "かkき", 2),
            ("kaki<ku", "かくき", "かくき", 2),
            ("kaki<n", "かnき", "かんき", 2),
            ("kaki<n$", "かんき", "かんき", 3),
            ("kaki<na", "かなき", "かなき", 2),
            // 後ろにローマ字でない文字が来ると、待っていた n は「ん」になる。
            ("kan!", "かん！", "かん！", 3),
            ("kan1", "かん１", "かん1", 3),
            ("kanA", "かんA", "かんA", 3),
            ("ny,", "んy、", "んy、", 3),
            ("k,<<a", "あk、", "あk、", 1),
            ("k,<a", "か、", "か、", 1),
        ];
        for (index, (script, preedit, reading, cursor)) in cases.into_iter().enumerate() {
            assert!(
                shows(&run(script), preedit, reading, cursor),
                "case {index}"
            );
        }
    }

    #[test]
    fn editing_inside_a_syllable_keeps_what_is_displayed() {
        let cases = [
            ("kya<a", "きあゃ", 2, "きaゃ"),
            ("kya<B", "ゃ", 0, "ゃ"),
            ("kya<D", "き", 1, "き"),
            ("kyaB", "き", 1, "き"),
            ("kyaBa", "きあ", 2, "きa"),
            ("kka<B", "か", 0, "ka"),
            ("kkaB", "っ", 1, "っ"),
            ("kkaBka", "っか", 2, "っka"),
            ("nna<B", "あ", 0, "a"),
            ("nnna<B", "な", 0, "na"),
            ("nnaB", "ん", 1, "nn"),
            ("nka<a", "んあか", 2, "んaか"),
            ("shi<<D", "", 0, ""),
            ("tcha<<xtu", "っっちゃ", 2, "っxtuちゃ"),
            ("kyouha<<B", "きうは", 1, "きuha"),
            ("kyouha<<<B", "ょうは", 0, "ょuha"),
            ("kyouha^>D", "きうは", 1, "きuha"),
        ];
        for (index, (script, text, cursor, raw)) in cases.into_iter().enumerate() {
            let editor = run(script);
            assert!(shows(&editor, text, text, cursor), "case {index}");
            assert!(editor.raw() == raw, "case {index}");
        }
    }

    #[test]
    fn deleting_a_waiting_key_keeps_the_rest_waiting() {
        let cases = [
            ("kyBa", "か", "ka"),
            ("kyBBa", "あ", "a"),
            ("kkyBa", "っか", "kka"),
            ("shBBshi", "し", "shi"),
            ("xtsBBa", "ぁ", "xa"),
            ("nyBa", "な", "na"),
            ("ky<Da", "か", "ka"),
            ("ky<Ba", "あy", "ay"),
            ("ky<B>a", "や", "ya"),
            ("kanBi", "かい", "kai"),
            ("nnnBa", "んあ", "nna"),
        ];
        for (index, (script, text, raw)) in cases.into_iter().enumerate() {
            let editor = run(script);
            assert!(
                editor.preedit() == text && editor.reading() == text,
                "case {index}"
            );
            assert!(editor.raw() == raw, "case {index}");
        }
        let mut editor = Editor::default();
        assert!(!editor.backspace() && !editor.delete());
        assert!(editor.insert("a", settings()));
        assert!(!editor.delete() && editor.backspace() && editor.is_empty());
        assert!(!editor.backspace());
    }

    #[test]
    fn punctuation_and_symbols_follow_the_settings() {
        for (index, punctuation) in PunctuationMethod::ALL.into_iter().enumerate() {
            for symbols in SymbolMethod::ALL {
                let input = InputSettings {
                    punctuation,
                    symbols,
                    ..Default::default()
                };
                let expected: String = punctuation
                    .marks()
                    .into_iter()
                    .chain(symbols.marks())
                    .collect();
                let mut editor = Editor::default();
                assert!(editor.insert(",.[]/", input), "case {index}");
                assert!(
                    editor.preedit() == expected && editor.reading() == expected,
                    "case {index}"
                );
                assert!(editor.raw() == ",.[]/", "case {index}");
            }
        }
        assert!(shows(
            &typed("a,i.[u]/"),
            "あ、い。「う」・",
            "あ、い。「う」・",
            8
        ));
    }

    #[test]
    fn digits_symbols_and_capitals() {
        let wave = WAVE.to_string();
        let cases = [
            (
                "2025nen",
                "２０２５ねn".to_owned(),
                "2025ねん".to_owned(),
                "2025nen",
            ),
            ("ra-men", "らーめn".into(), "らーめん".into(), "ra-men"),
            (
                "a!?(b)",
                "あ！？（b）".into(),
                "あ！？（b）".into(),
                "a!?(b)",
            ),
            ("a~", format!("あ{wave}"), format!("あ{wave}"), "a~"),
            ("\"a'\\", "”あ’￥".into(), "”あ’￥".into(), "\"a'\\"),
            (
                "@#$%&*+=:;<>^_`{|}",
                "＠＃＄％＆＊＋＝：；＜＞＾＿｀｛｜｝".into(),
                "＠＃＄％＆＊＋＝：；＜＞＾＿｀｛｜｝".into(),
                "@#$%&*+=:;<>^_`{|}",
            ),
            // 大文字からは英字として打つ。
            ("Google", "Google".into(), "Google".into(), "Google"),
            ("iPhone", "いPhone".into(), "いPhone".into(), "iPhone"),
            ("Wi-Fi6", "Wi-Fi6".into(), "Wi-Fi6".into(), "Wi-Fi6"),
            ("Don't", "Don't".into(), "Don't".into(), "Don't"),
            // 大文字が続いたあとの小文字は、かなに戻る。
            ("PDFdesu", "PDFです".into(), "PDFです".into(), "PDFdesu"),
            ("PDFd1", "PDFd１".into(), "PDFd1".into(), "PDFd1"),
            ("USB-C.a", "USB-C.a".into(), "USB-C.a".into(), "USB-C.a"),
            ("A4desu", "A4desu".into(), "A4desu".into(), "A4desu"),
            ("nA", "んA".into(), "んA".into(), "nA"),
        ];
        for (index, (keys, preedit, reading, raw)) in cases.into_iter().enumerate() {
            let editor = typed(keys);
            assert!(
                editor.preedit() == preedit && editor.reading() == reading,
                "case {index}"
            );
            assert!(editor.raw() == raw, "case {index}");
        }
        // 英字の並びの外に出れば、かなに戻る。
        assert!(shows(&run("Go^a"), "あGo", "あGo", 1));
        assert!(shows(&run("Go<<a"), "あGo", "あGo", 1));
        assert!(shows(&run("Go<a"), "Gao", "Gao", 2));
    }

    #[test]
    fn direct_text_moves_by_displayed_characters_not_utf16_units() {
        let mut editor = Editor::default();
        assert!(editor.insert("あ😀ｱ", settings()));
        assert!(editor.insert("ka", settings()));
        assert!(shows(&editor, "あ😀ｱか", "あ😀ｱか", 5));
        for expected in [4, 3, 1, 0, 0] {
            editor.left();
            assert!(editor.cursor_utf16() == expected);
        }
        for expected in [1, 3, 4, 5, 5] {
            editor.right();
            assert!(editor.cursor_utf16() == expected);
        }
        editor.left();
        editor.left();
        assert!(editor.backspace());
        assert!(shows(&editor, "あｱか", "あｱか", 1));
        assert!(editor.insert("𠮷", settings()) && editor.delete());
        assert!(shows(&editor, "あ𠮷か", "あ𠮷か", 3));
        editor.home();
        editor.end();
        assert!(editor.cursor_utf16() == 4 && editor.raw() == "あ𠮷ka");
        // 全角の英数字は読みでは数字だけを半角にし、打鍵としては半角で返す。
        let wide = typed("Ａ１！");
        assert!(shows(&wide, "Ａ１！", "Ａ1！", 3) && wide.raw() == "A1!");
    }

    #[test]
    fn literal_text_is_inserted_as_it_is() {
        let mut editor = typed("kan");
        assert!(editor.literal("1+2"));
        assert!(shows(&editor, "かん1+2", "かん1+2", 5));
        assert!(editor.literal("３．５") && editor.literal(" ") && editor.literal("k"));
        assert!(shows(&editor, "かん1+2３．５ k", "かん1+23．5 k", 10));
        assert!(editor.raw() == "kan1+23.5 k");
        // そのまま入れた字は、次のキーとつながらない。
        assert!(editor.insert("a", settings()));
        assert!(editor.preedit() == "かん1+2３．５ kあ");
        for refused in [
            "", "\n", "a\u{7f}", "\u{0}", "\u{85}", "\u{2028}", "\u{202e}", "\u{ffff}",
        ] {
            assert!(!editor.literal(refused) && !editor.insert(refused, settings()));
        }
        assert!(editor.preedit() == "かん1+2３．５ kあ" && editor.cursor_utf16() == 11);
    }

    #[test]
    fn the_key_limit_refuses_without_changing_anything() {
        let mut editor = typed(&"ka".repeat(127));
        assert!(editor.insert("k", settings()));
        // 二打鍵のうち一つしか入らないときは、どちらも入れない。
        assert!(!editor.insert("ya", settings()) && !editor.literal("12"));
        assert!(editor.preedit() == "か".repeat(127) + "k" && editor.raw().len() == 255);
        assert!(editor.insert("a", settings()));
        for text in ["a", "A", "1", "あ", "😀"] {
            assert!(!editor.insert(text, settings()) && !editor.literal(text));
        }
        let full = "か".repeat(128);
        assert!(shows(&editor, &full, &full, 128) && editor.raw() == "ka".repeat(128));
        // 二打鍵で打った一文字を消すと、二打鍵ぶん空く。
        editor.left();
        assert!(editor.backspace() && editor.insert("ii", settings()));
        assert!(!editor.insert("i", settings()));
        assert!(editor.preedit() == "か".repeat(126) + "いいか");
        // 三打鍵で打った二文字の間に打つと、その二文字は二打鍵と数える。
        let mut editor = typed(&("kya".to_owned() + &"a".repeat(253)));
        editor.home();
        editor.right();
        assert!(editor.insert("i", settings()) && !editor.insert("i", settings()));
        assert!(editor.preedit() == "きいゃ".to_owned() + &"あ".repeat(253));
        // 子音だけを上限まで打っても、消して続きを打てる。
        let mut editor = typed(&"k".repeat(256));
        assert!(!editor.insert("a", settings()) && editor.backspace());
        assert!(editor.insert("a", settings()) && !editor.insert("a", settings()));
        assert!(editor.preedit() == "っ".repeat(255) + "あ");
    }

    #[test]
    fn restore_keeps_the_text_the_caret_and_waiting_keys() {
        let cases = [
            ("かsh", 3, "a", "かしゃ"),
            ("かk", 2, "a", "かか"),
            ("たny", 3, "o", "たにょ"),
            ("かxts", 4, "u", "かっ"),
            // 「ん」になった読みは、もう次の母音とつながらない。
            ("かん", 2, "a", "かんあ"),
            ("かn", 2, "a", "かnあ"),
            ("かka", 3, "a", "かkaあ"),
            // カーソルの直前だけが続きを待つ。
            ("かkき", 2, "a", "かかき"),
            ("かkき", 3, "a", "かkきあ"),
            ("かkき", 0, "a", "あかkき"),
            ("Gk", 2, "a", "Gka"),
            ("PDFd", 4, "e", "PDFで"),
            ("Google", 6, "s", "Googles"),
            ("あ😀い", 3, "u", "あ😀うい"),
            ("1２", 2, "i", "1２い"),
        ];
        for (index, (reading, cursor, keys, after)) in cases.into_iter().enumerate() {
            let mut editor = Editor::restore(reading, cursor).unwrap();
            assert!(
                editor.preedit() == reading && editor.cursor_utf16() == cursor,
                "case {index}"
            );
            assert!(
                editor.reading() == reading.replace('２', "2"),
                "case {index}"
            );
            assert!(
                editor.insert(keys, settings()) && editor.preedit() == after,
                "case {index}"
            );
        }
        // 表示から戻すときは、カーソルの直前で待っていた n も次の母音とつながる。
        let cases = [
            ("かn", 2, "かん", "a", "かな"),
            ("かkn", 3, "かkん", "a", "かkな"),
            ("かnき", 2, "かんき", "i", "かにき"),
            ("PDFn", 4, "PDFん", "o", "PDFの"),
            // 英字の途中の n と、カーソルから離れた n はそのままにする。
            ("Japan", 5, "Japan", "a", "Japana"),
            ("かnき", 3, "かnき", "a", "かnきあ"),
            ("２ny", 3, "2ny", "a", "２にゃ"),
        ];
        for (index, (shown, cursor, reading, keys, after)) in cases.into_iter().enumerate() {
            let mut editor = Editor::restore_preedit(shown, cursor).unwrap();
            assert!(shows(&editor, shown, reading, cursor), "shown case {index}");
            assert!(
                editor.insert(keys, settings()) && editor.preedit() == after,
                "shown case {index}"
            );
        }
        // 文字の途中、末尾の先、空、表示できない文字、上限を超える長さは断る。
        assert!(Editor::restore_preedit("あ😀い", 2).is_none());
        assert!(Editor::restore("あ😀い", 2).is_none());
        assert!(Editor::restore("あ😀い", 5).is_none());
        assert!(Editor::restore("", 0).is_none());
        assert!(Editor::restore("あ\nい", 1).is_none());
        assert!(Editor::restore(&"あ".repeat(257), 0).is_none());
        let full = Editor::restore(&"あ".repeat(256), 256).unwrap();
        assert!(full.cursor_utf16() == 256 && !full.is_empty());
    }

    #[test]
    fn random_edits_keep_the_reading_the_caret_and_the_limit() {
        const TYPED: &[&str] = &[
            "a", "i", "u", "e", "o", "k", "s", "t", "n", "n", "n", "h", "y", "y", "w", "x", "c",
            "'", ",", ".", "-", "1", "!", "[", "A", "Z", " ", "あ", "ン", "😀", "１", "kya", "nn",
        ];
        const LITERAL: &[&str] = &["1", "９", "+", " ", "n", "😀"];
        let fold = |text: &str| text.replace('n', "ん");
        let chars = |text: &str, units: u32| {
            let mut left = units;
            text.chars()
                .take_while(|ch| {
                    let inside = left > 0;
                    left = left.saturating_sub(ch.len_utf16() as u32);
                    inside
                })
                .count()
        };
        for seed in 1..=8_u32 {
            let mut state = seed;
            let mut editor = Editor::default();
            for step in 0..2_500 {
                let at = format!("seed {seed}, step {step}");
                let (preedit, reading) = (editor.preedit(), editor.reading());
                let cursor = chars(&preedit, editor.cursor_utf16());
                let split = |text: &str, index: usize| {
                    let byte = text
                        .char_indices()
                        .nth(index)
                        .map_or(text.len(), |(at, _)| at);
                    (text[..byte].to_owned(), text[byte..].to_owned())
                };
                let (head, tail) = split(&reading, cursor);
                match next(&mut state) % 16 {
                    0 => {
                        editor.left();
                        assert!(editor.reading() == reading, "{at}");
                        assert!(
                            chars(&editor.preedit(), editor.cursor_utf16())
                                == cursor.saturating_sub(1),
                            "{at}"
                        );
                    }
                    1 => {
                        editor.right();
                        assert!(editor.reading() == reading, "{at}");
                        assert!(
                            chars(&editor.preedit(), editor.cursor_utf16())
                                == (cursor + 1).min(reading.chars().count()),
                            "{at}"
                        );
                    }
                    2 => {
                        if next(&mut state).is_multiple_of(2) {
                            editor.home();
                            assert!(editor.cursor_utf16() == 0, "{at}");
                        } else {
                            editor.end();
                            assert!(
                                editor.cursor_utf16() as usize == preedit.encode_utf16().count(),
                                "{at}"
                            );
                        }
                        assert!(editor.reading() == reading, "{at}");
                    }
                    3 | 4 => {
                        let removed = editor.backspace();
                        assert!(removed == (cursor > 0), "{at}");
                        if removed {
                            let (kept, _) = split(&head, cursor - 1);
                            assert!(fold(&editor.reading()) == fold(&(kept + &tail)), "{at}");
                            assert!(
                                chars(&editor.preedit(), editor.cursor_utf16()) == cursor - 1,
                                "{at}"
                            );
                        }
                    }
                    5 => {
                        let removed = editor.delete();
                        assert!(removed == !tail.is_empty(), "{at}");
                        if removed {
                            let (_, kept) = split(&tail, 1);
                            assert!(
                                fold(&editor.reading()) == fold(&(head.clone() + &kept)),
                                "{at}"
                            );
                            assert!(
                                chars(&editor.preedit(), editor.cursor_utf16()) == cursor,
                                "{at}"
                            );
                        }
                    }
                    6 => {
                        let text = LITERAL[next(&mut state) % LITERAL.len()];
                        let keys = editor.raw().chars().count();
                        let accepted = editor.literal(text);
                        assert!(accepted == (keys < MAX_KEYS), "{at}");
                        if accepted {
                            let added = text.replace('９', "9");
                            assert!(
                                fold(&editor.reading()) == fold(&(head.clone() + &added + &tail)),
                                "{at}"
                            );
                        }
                    }
                    7 if next(&mut state).is_multiple_of(8) => editor = Editor::default(),
                    _ => {
                        let text = TYPED[next(&mut state) % TYPED.len()];
                        let before = (editor.raw(), editor.cursor_utf16());
                        if editor.insert(text, settings()) {
                            // カーソルより後ろは、打っても変わらない。
                            assert!(fold(&editor.reading()).ends_with(&fold(&tail)), "{at}");
                            let now = chars(&editor.preedit(), editor.cursor_utf16());
                            assert!(
                                editor.reading().chars().count() - now == tail.chars().count(),
                                "{at}"
                            );
                        } else {
                            assert!(
                                editor.preedit() == preedit && editor.reading() == reading,
                                "{at}"
                            );
                            assert!((editor.raw(), editor.cursor_utf16()) == before, "{at}");
                        }
                    }
                }
                let (preedit, reading) = (editor.preedit(), editor.reading());
                assert!(editor.raw().chars().count() <= MAX_KEYS, "{at}");
                assert!(editor.is_empty() == preedit.is_empty(), "{at}");
                assert!(
                    preedit.chars().count() <= editor.raw().chars().count(),
                    "{at}"
                );
                // 読みと表示は一文字ずつ対応し、UTF-16 の長さも同じになる。
                assert!(
                    preedit.chars().count() == reading.chars().count()
                        && preedit.chars().zip(reading.chars()).all(|(shown, read)| {
                            shown.len_utf16() == read.len_utf16()
                                && (shown == read
                                    || (shown == 'n' && read == 'ん')
                                    || (('０'..='９').contains(&shown) && read == narrow(shown)))
                        }),
                    "{at}"
                );
                // 表示と読みのどちらからでも、同じ文字列とカーソルに戻せる。
                if !editor.is_empty() && step % 4 == 0 {
                    let cursor = editor.cursor_utf16();
                    let shown = Editor::restore(&preedit, cursor).unwrap();
                    assert!(
                        shown.preedit() == preedit && shown.cursor_utf16() == cursor,
                        "{at}"
                    );
                    let read = Editor::restore(&reading, cursor).unwrap();
                    assert!(
                        read.preedit() == reading
                            && read.reading() == reading
                            && read.cursor_utf16() == cursor,
                        "{at}"
                    );
                }
            }
        }
    }
}
