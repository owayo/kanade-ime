// SPDX-License-Identifier: MIT
//! In-process conversion. The engine owns ACKs, history, privacy policy,
//! connection epochs, candidate handles and recovery. Sessions only hold
//! live composition state. They never read a profile or write input to disk.
mod clauses;
mod editor;
mod script;

use self::{clauses::Clauses, editor::Editor};
use kanade_converter::{Dictionary, ranked as convert};
use kanade_ipc::{
    Commit, Key, MOD_SHIFT, Preedit, Privacy, Segment, SpecialKey, Word, frontend, utf16_len,
};
use kanade_session::{
    ConversionEngine, Error, FocusCandidate, InputSettings, NumpadCharacterForm, Result, SessionId,
    Snapshot,
};
use std::{collections::HashMap, io, path::Path, sync::Arc, time::Instant};

pub struct RustBackend {
    dictionary: Arc<Dictionary>,
    sentence_search: bool,
    pub(crate) personal: kanade_session::dictionary::PersonalDictionary,
    sessions: HashMap<SessionId, Session>,
    next: u64,
    input: InputSettings,
    privacy: Privacy,
    deadline: Option<Instant>,
}

impl RustBackend {
    pub fn new(dictionary: Dictionary) -> Self {
        Self::shared(Arc::new(dictionary))
    }

    pub(crate) fn shared(dictionary: Arc<Dictionary>) -> Self {
        dictionary.prepare_predictions();
        Self {
            dictionary,
            sentence_search: false,
            personal: Default::default(),
            sessions: HashMap::new(),
            next: 1,
            input: InputSettings::default(),
            privacy: Privacy::Unknown,
            deadline: None,
        }
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        Dictionary::open(path).map(Self::new)
    }

    pub fn open_default() -> io::Result<Self> {
        // All sessions of one process share the verified distribution. Explicit
        // development dictionaries must be checked on every requested open.
        if std::env::var_os("KANADE_RUST_DICTIONARY").is_some() {
            return Dictionary::open_default().map(Self::new);
        }
        static SYSTEM: std::sync::OnceLock<Arc<Dictionary>> = std::sync::OnceLock::new();
        if let Some(dict) = SYSTEM.get() {
            return Ok(Self::shared(dict.clone()));
        }
        let dict = Dictionary::open_default()?;
        Ok(Self::shared(SYSTEM.get_or_init(|| Arc::new(dict)).clone()))
    }

    fn check(&self) -> Result<()> {
        if self.deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(Error::Timeout);
        }
        if self.privacy == Privacy::Password {
            return Err(Error::Protocol);
        }
        Ok(())
    }

    fn session(&mut self, id: SessionId) -> Result<&mut Session> {
        self.check()?;
        self.sessions.get_mut(&id).ok_or(Error::Protocol)
    }

    fn select_conversion(&mut self, id: SessionId, value: &str) -> Result<&Clauses> {
        let clauses = self
            .session(id)?
            .conversion
            .as_mut()
            .ok_or(Error::StaleCandidate)?;
        if !clauses.select(value) {
            return Err(Error::StaleCandidate);
        }
        Ok(clauses)
    }
}

impl RustBackend {
    pub(crate) fn restart_backend(&mut self, input: InputSettings) {
        self.sessions.clear();
        self.input = input;
        self.deadline = None;
        self.privacy = Privacy::Unknown;
    }
}

impl ConversionEngine for RustBackend {
    fn use_sentence_search(&mut self, enabled: bool) {
        self.sentence_search = enabled;
    }
    fn search_dictionary(&self) -> Option<Arc<Dictionary>> {
        Some(self.dictionary.clone())
    }

    fn create_session(&mut self) -> Result<SessionId> {
        let id = SessionId::in_process(self.next);
        self.next = self.next.checked_add(1).ok_or(Error::Protocol)?;
        self.sessions.insert(id, Session::default());
        Ok(id)
    }

    fn delete_session(&mut self, id: SessionId) -> Result<()> {
        self.sessions.remove(&id).ok_or(Error::Protocol)?;
        Ok(())
    }

    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    fn set_privacy(&mut self, privacy: Privacy) -> Result<()> {
        self.privacy = privacy;
        Ok(())
    }

    fn set_input(&mut self, input: InputSettings) -> Result<()> {
        self.input = input;
        Ok(())
    }

    fn input(&self) -> InputSettings {
        self.input
    }

    fn key(&mut self, id: SessionId, key: &Key, preceding: &str) -> Result<Snapshot> {
        self.key_with_suggestions(id, key, preceding, false)
    }

    fn key_with_suggestions(
        &mut self,
        id: SessionId,
        key: &Key,
        _: &str,
        suggest: bool,
    ) -> Result<Snapshot> {
        self.check()?;
        let session = self.sessions.get_mut(&id).ok_or(Error::Protocol)?;
        session.suggestions.clear();
        let personal = (self.privacy == Privacy::Normal).then_some(&self.personal);
        let starting = session.conversion.is_none();
        let mut out = session.handle(key, &self.dictionary, self.input, personal)?;
        if self.sentence_search
            && starting
            && matches!(key.special(), SpecialKey::Space | SpecialKey::Henkan)
            && let Some(clauses) = &mut session.conversion
        {
            clauses.begin_sentence(&self.dictionary);
            out = clauses.snapshot();
        }
        if suggest
            && self.privacy == Privacy::Normal
            && self.input.suggestions.dictionary
            && out.consumed
            && !out.converting
            && out.commit.is_none()
            && !session.editor.is_empty()
        {
            session.suggest(
                &self.dictionary,
                self.input.suggestions.size,
                &mut out,
                &self.personal,
            );
        }
        Ok(out)
    }

    fn select(&mut self, id: SessionId, value: &str) -> Result<Snapshot> {
        Ok(self.select_conversion(id, value)?.snapshot())
    }

    fn submit_selected(
        &mut self,
        id: SessionId,
        _displayed: &Snapshot,
        value: &str,
    ) -> Result<Snapshot> {
        // Check the current focused clause even when a preview is displayed.
        // The frontend will only use the commit, so skip the intermediate page.
        self.select_conversion(id, value)?;
        self.submit(id)
    }

    fn submit_suggestion(&mut self, id: SessionId, value: &str) -> Result<Snapshot> {
        if self.privacy != Privacy::Normal || !self.input.suggestions.dictionary {
            return Err(Error::StaleCandidate);
        }
        let session = self.session(id)?;
        let item = session
            .suggestions
            .iter()
            .find(|item| item.value == value)
            .ok_or(Error::StaleCandidate)?;
        let commit = word_commit(item.reading.clone(), item.value.clone());
        *session = Session::default();
        Ok(committed(commit))
    }

    fn submit(&mut self, id: SessionId) -> Result<Snapshot> {
        let session = self.session(id)?;
        if session.editor.is_empty() {
            return Err(Error::StaleCandidate);
        }
        Ok(committed(session.take_commit()))
    }

    fn reset(&mut self, id: SessionId) -> Result<()> {
        *self.sessions.get_mut(&id).ok_or(Error::Protocol)? = Session::default();
        Ok(())
    }

    fn restore(&mut self, id: SessionId, reading: &str) -> Result<Snapshot> {
        self.restore_at(id, reading, utf16_len(reading))
    }

    fn restore_at(&mut self, id: SessionId, reading: &str, cursor: u32) -> Result<Snapshot> {
        let session = self.session(id)?;
        *session = Session {
            editor: Editor::restore_preedit(reading, cursor).ok_or(Error::Unrestorable)?,
            ..Default::default()
        };
        Ok(session.snapshot(true))
    }

    fn add_history(&mut self, _: &str, _: &str) -> Result<()> {
        Err(Error::HistoryRejected)
    }

    fn delete_candidate_history(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
        Err(Error::StaleCandidate)
    }

    fn undo_learning(&mut self, _: SessionId) -> Result<()> {
        // No backend learning occurs before or after submission.
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Session {
    editor: Editor,
    conversion: Option<Clauses>,
    last_form: Option<(u8, u8)>,
    suggestions: Vec<FocusCandidate>,
}

fn word_commit(reading: String, value: String) -> Commit {
    Commit {
        words: vec![Word {
            reading: reading.clone(),
            value: value.clone(),
        }],
        reading,
        value,
        ..Default::default()
    }
}

fn committed(commit: Commit) -> Snapshot {
    Snapshot {
        consumed: true,
        commit: Some(commit),
        ..Default::default()
    }
}

impl Session {
    fn snapshot(&self, consumed: bool) -> Snapshot {
        if let Some(clauses) = &self.conversion {
            return Snapshot {
                consumed,
                ..clauses.snapshot()
            };
        }
        let mut snapshot = Snapshot {
            consumed,
            ..Default::default()
        };
        if !self.editor.is_empty() {
            let value = self.editor.preedit();
            snapshot.preedit = Preedit {
                cursor_utf16: self.editor.cursor_utf16(),
                segments: vec![Segment {
                    // A plain preedit has no focused conversion segment. The
                    // client can recover its caret only in this exact text,
                    // including pending romaji and full-width digits.
                    reading: value.clone(),
                    value_utf16: utf16_len(&value),
                    value,
                    focused: false,
                }],
            };
        }
        snapshot
    }

    fn take_commit(&mut self) -> Commit {
        let session = std::mem::take(self);
        if let Some(clauses) = session.conversion {
            return clauses.commit();
        }
        let shown = session.editor.preedit();
        let reading = session.editor.reading();
        // Resolve a pending nasal at the caret even when text follows it.
        // Keep displayed digits and literal Latin text exactly as entered.
        let value = shown
            .chars()
            .zip(reading.chars())
            .map(
                |(ch, kana)| {
                    if ch == 'n' && kana == 'ん' { kana } else { ch }
                },
            )
            .collect();
        word_commit(reading, value)
    }

    fn suggest(
        &mut self,
        dict: &Dictionary,
        size: u32,
        out: &mut Snapshot,
        personal: &kanade_session::dictionary::PersonalDictionary,
    ) {
        let reading = self.editor.reading();
        if !(2..=20).contains(&reading.chars().count())
            || !reading.chars().all(|c| matches!(c, 'ぁ'..='ゖ' | 'ー'))
            || self.editor.cursor_utf16() != utf16_len(&reading)
            || self.editor.preedit() != reading
        {
            return;
        }
        let limit = size.clamp(1, 9) as usize;
        let Ok(exact) = convert(dict, &reading, limit) else {
            return;
        };
        if exact.truncated {
            return;
        }
        let words = dict.completions(&reading, limit);
        let mut add = |key: &str, value: &str| {
            if self.suggestions.len() < limit
                && value != reading
                && !personal.blocked(key, value)
                && !self.suggestions.iter().any(|c| c.value == value)
            {
                self.suggestions.push(FocusCandidate {
                    reading: key.to_owned(),
                    value: value.to_owned(),
                    annotation: String::new(),
                    transliteration: false,
                    history_deletable: false,
                });
            }
        };
        for word in personal.values(&reading, true) {
            add(&reading, word);
        }
        add(&reading, &exact.candidates[0].surface);
        for word in words {
            add(word.reading, word.surface);
        }
        for item in exact.candidates.iter().skip(1) {
            add(&reading, &item.surface);
        }
        out.suggesting = !self.suggestions.is_empty();
        out.candidates.clone_from(&self.suggestions);
    }
}

impl Session {
    fn handle(
        &mut self,
        key: &Key,
        dict: &Dictionary,
        input: InputSettings,
        personal: Option<&kanade_session::dictionary::PersonalDictionary>,
    ) -> Result<Snapshot> {
        let previous = self.last_form.take();
        let shift = key.modifiers == MOD_SHIFT;
        let active = !self.editor.is_empty();
        if frontend::is_conversion_control(key)
            || (key.special() == SpecialKey::Muhenkan && key.modifiers == 0)
        {
            if !active {
                return Ok(Snapshot::default());
            }
            if self.conversion.is_none() {
                self.conversion = Clauses::with_personal(dict, &self.editor.reading(), personal);
            }
            if let Some(clauses) = &mut self.conversion {
                let reading = clauses.focused_reading();
                let raw = if reading == self.editor.reading() {
                    self.editor.raw()
                } else {
                    reading.to_owned()
                };
                let command = if key.special() == SpecialKey::Muhenkan {
                    b'm'
                } else {
                    key.text.bytes().next().ok_or(Error::Protocol)?
                };
                let cycle = previous
                    .filter(|(c, _)| *c == command)
                    .map_or(0, |(_, n)| (n + 1) % 3);
                self.last_form = Some((command, cycle));
                let value = match command {
                    b'm' => script::form(["u", "i", "o"][usize::from(cycle)], reading, &raw),
                    b't' | b'p' => {
                        let adjusted = match cycle {
                            1 => raw.to_ascii_uppercase(),
                            2 => {
                                let mut text = raw.to_ascii_lowercase();
                                if let Some(first) = text.get_mut(..1) {
                                    first.make_ascii_uppercase();
                                }
                                text
                            }
                            _ => raw,
                        };
                        script::form(&key.text, reading, &adjusted)
                    }
                    _ => script::form(&key.text, reading, &raw),
                };
                clauses.transliterate(value);
            }
            return Ok(self.snapshot(true));
        }
        if key.modifiers & !MOD_SHIFT != 0 {
            return Ok(self.snapshot(false));
        }
        if key.special() == SpecialKey::None {
            return self.type_text(key, input);
        }
        if !active {
            if frontend::is_plain_space(key) && input.fullwidth_idle_space() {
                return Ok(committed(word_commit("　".into(), "　".into())));
            }
            return Ok(Snapshot::default());
        }
        if key.special() == SpecialKey::Enter {
            return Ok(committed(self.take_commit()));
        }
        if let Some(clauses) = &mut self.conversion {
            match key.special() {
                SpecialKey::Escape | SpecialKey::Backspace | SpecialKey::Delete => {
                    self.conversion = None;
                }
                SpecialKey::Left | SpecialKey::Right if shift => {
                    clauses.resize(dict, key.special() == SpecialKey::Right);
                }
                SpecialKey::Left | SpecialKey::Right => {
                    clauses.focus(dict, key.special() == SpecialKey::Right);
                }
                SpecialKey::Space | SpecialKey::Henkan | SpecialKey::Tab => clauses.cycle(!shift),
                SpecialKey::Up | SpecialKey::PageUp => clauses.cycle(false),
                SpecialKey::Down | SpecialKey::PageDown => clauses.cycle(true),
                SpecialKey::Home | SpecialKey::End => {
                    self.conversion = None;
                    if key.special() == SpecialKey::Home {
                        self.editor.home();
                    } else {
                        self.editor.end();
                    }
                }
                _ => return Ok(self.snapshot(false)),
            }
            return Ok(self.snapshot(true));
        }
        match key.special() {
            SpecialKey::Escape => *self = Self::default(),
            SpecialKey::Backspace => {
                self.editor.backspace();
            }
            SpecialKey::Delete => {
                self.editor.delete();
            }
            SpecialKey::Left => self.editor.left(),
            SpecialKey::Right => self.editor.right(),
            SpecialKey::Home => self.editor.home(),
            SpecialKey::End => self.editor.end(),
            SpecialKey::Space if shift => {
                if !self.editor.literal(" ") {
                    return Ok(self.snapshot(false));
                }
            }
            SpecialKey::Space | SpecialKey::Henkan | SpecialKey::Down | SpecialKey::Tab => {
                self.conversion = Clauses::with_personal(dict, &self.editor.reading(), personal);
            }
            _ => return Ok(self.snapshot(false)),
        }
        Ok(self.snapshot(true))
    }

    fn type_text(&mut self, key: &Key, input: InputSettings) -> Result<Snapshot> {
        use NumpadCharacterForm::*;
        if key.text.is_empty()
            || key.text.chars().nth(256).is_some()
            || key.text.chars().any(char::is_control)
        {
            return Ok(self.snapshot(false));
        }
        if key.modifiers == MOD_SHIFT
            && key.text.len() == 1
            && key.text.as_bytes()[0].is_ascii_uppercase()
        {
            if self.conversion.is_some() {
                return Ok(Snapshot {
                    commit: Some(self.take_commit()),
                    ..Default::default()
                });
            }
            if self.editor.is_empty() {
                return Ok(Snapshot::default());
            }
        }
        let keypad = frontend::is_keypad_character(key);
        if keypad && input.numpad == DirectInput {
            if self.editor.is_empty() {
                return Ok(Snapshot::default());
            }
            let mut commit = self.take_commit();
            commit.value.push_str(&key.text);
            commit.reading.push_str(&key.text);
            commit.words.push(Word {
                reading: key.text.clone(),
                value: key.text.clone(),
            });
            return Ok(committed(commit));
        }
        let insert = |editor: &mut Editor| match (keypad, input.numpad) {
            (true, HalfWidth) => editor.literal(&key.text),
            (true, InputMode | FullWidth) => editor.literal(&script::full_width(&key.text)),
            _ => editor.insert(&key.text, input),
        };
        if self.conversion.is_none() && insert(&mut self.editor) {
            return Ok(self.snapshot(true));
        }
        // A rollover is one edit and one ACK. Never append an insertion
        // after the text to the right of the caret.
        let (commit, next) = if self.conversion.is_none() {
            let Some((prefix, next)) = self.editor.continue_at_limit(insert) else {
                return Ok(self.snapshot(false));
            };
            self.editor = prefix;
            ((!self.editor.is_empty()).then(|| self.take_commit()), next)
        } else {
            let mut next = Editor::default();
            if !insert(&mut next) {
                return Ok(self.snapshot(false));
            }
            (Some(self.take_commit()), next)
        };
        self.editor = next;
        Ok(Snapshot {
            commit,
            ..self.snapshot(true)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_session::dictionary::{self, Edit, NewEntry, PersonalDictionary};

    #[test]
    fn submitting_a_choice_matches_select_then_submit_in_the_second_clause() {
        let dict = Dictionary::parse(
            "1\n0\n",
            &["た\t0\t0\t1\t田\nか\t0\t0\t1\t可\nか\t0\t0\t2\t蚊\n"],
        )
        .unwrap();
        let mut backend = RustBackend::new(dict);
        backend.set_privacy(Privacy::Private).unwrap();
        let id = backend.create_session().unwrap();
        let prepare = |backend: &mut RustBackend| {
            backend.restore(id, "たか").unwrap();
            let mut press = |special: SpecialKey, modifiers| {
                let key = Key {
                    special: special as i32,
                    modifiers,
                    ..Default::default()
                };
                backend.key(id, &key, "").unwrap()
            };
            press(SpecialKey::Space, 0);
            press(SpecialKey::Left, MOD_SHIFT);
            press(SpecialKey::Right, 0)
        };
        let displayed = prepare(&mut backend);
        assert_eq!(displayed.focused_segment, 1);
        assert!(matches!(
            backend.submit_selected(id, &displayed, "田"),
            Err(Error::StaleCandidate)
        ));
        assert_eq!(backend.sessions[&id].snapshot(true), displayed);
        let combined = backend.submit_selected(id, &displayed, "蚊").unwrap();
        assert_eq!(combined.commit.as_ref().unwrap().value, "田蚊");
        assert!(matches!(backend.submit(id), Err(Error::StaleCandidate)));
        assert_eq!(prepare(&mut backend), displayed);
        backend.select(id, "蚊").unwrap();
        assert_eq!(combined, backend.submit(id).unwrap());
    }

    #[test]
    fn only_a_published_registration_reaches_normal_sessions() {
        let home = tempfile::tempdir().unwrap();
        let profile = home.path();
        let registered = "KanadeFixture";
        let revision = dictionary::read(profile, 0).unwrap().revision;
        let mut update = dictionary::prepare(
            profile,
            Edit::Upsert {
                revision,
                dictionary_index: None,
                entry_index: None,
                entry: NewEntry {
                    reading: "カナデ".into(),
                    value: registered.into(),
                    pos: "noun".into(),
                    comment: String::new(),
                },
            },
        )
        .unwrap();
        let mut backend =
            RustBackend::new(Dictionary::parse("1\n0\n", &["かなで\t0\t0\t1\t奏\n"]).unwrap());
        let id = backend.create_session().unwrap();
        let convert = |backend: &mut RustBackend, privacy| {
            backend.set_privacy(privacy).unwrap();
            backend.restore(id, "かなで").unwrap();
            let out = backend
                .key(
                    id,
                    &Key {
                        special: SpecialKey::Space as i32,
                        ..Default::default()
                    },
                    "",
                )
                .unwrap();
            backend.reset(id).unwrap();
            out.candidates[0].value.clone()
        };
        assert_eq!(convert(&mut backend, Privacy::Normal), "奏");
        update.publish().unwrap();
        backend.personal = update.take_index();
        assert_eq!(convert(&mut backend, Privacy::Normal), registered);
        assert_eq!(convert(&mut backend, Privacy::Private), "奏");
        assert_eq!(convert(&mut backend, Privacy::Unknown), "奏");
        backend.personal = PersonalDictionary::open(profile).unwrap().unwrap();
        assert_eq!(convert(&mut backend, Privacy::Normal), registered);
    }
}
