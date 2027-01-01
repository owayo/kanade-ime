//! Selection snapshots and rollback with a scripted backend.
use kanade_engine::{Engine, InputChange, config::Config, dates::Date};
use kanade_ipc::*;
use kanade_learn::{
    Correction, Evidence, Store,
    service::{AdminAction, LearningService, Managed},
};
use kanade_session::{ConversionEngine, Error, FocusCandidate, Result, SessionId, Snapshot};
use std::{cell::Cell, rc::Rc};

/// How long a test waits for the learning thread when it is not about that
/// wait. Beside many other writers a synced write can outlast the five
/// seconds of a request.
const PATIENT: std::time::Duration = std::time::Duration::from_secs(60);

struct Backend {
    learning: LearningService,
    history_calls: Rc<Cell<usize>>,
    history_error: Rc<Cell<Option<Error>>>,
    undos: Rc<Cell<usize>>,
    reading: &'static str,
    composing: bool,
    converting: bool,
    selected: String,
    injected: bool,
}
impl Backend {
    fn candidates(&self) -> (&'static str, [&'static str; 3]) {
        match self.reading {
            "かんじを" => ("かんじ", ["感じを", "漢字を", "幹事を"]),
            _ => (self.reading, ["構成", "校正", "公正"]),
        }
    }
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            consumed: true,
            converting: self.converting,
            preedit: Preedit {
                cursor_utf16: utf16_len(&self.selected),
                segments: if self.composing {
                    vec![Segment {
                        reading: self.reading.into(),
                        value: self.selected.clone(),
                        focused: true,
                        value_utf16: utf16_len(&self.selected),
                    }]
                } else {
                    vec![]
                },
            },
            candidates: if self.converting {
                let (reading, values) = self.candidates();
                values
                    .into_iter()
                    .map(|value| FocusCandidate {
                        value: value.into(),
                        reading: reading.into(),
                        annotation: String::new(),
                        transliteration: false,
                        history_deletable: false,
                    })
                    .collect()
            } else {
                vec![]
            },
            ..Default::default()
        }
    }
}
impl ConversionEngine for Backend {
    fn create_session(&mut self) -> Result<SessionId> {
        Ok(SessionId::scripted(1))
    }
    fn delete_session(&mut self, _: SessionId) -> Result<()> {
        Ok(())
    }
    fn set_privacy(&mut self, _: Privacy) -> Result<()> {
        Ok(())
    }
    fn key(&mut self, id: SessionId, key: &Key, _: &str) -> Result<Snapshot> {
        if key.special() == SpecialKey::Enter {
            return self.submit(id);
        }
        if self.converting && key.special() == SpecialKey::Space && key.modifiers == MOD_SHIFT {
            let (_, choices) = self.candidates();
            let index = choices.iter().position(|&s| s == self.selected).unwrap();
            self.selected = choices[(index + choices.len() - 1) % choices.len()].into();
            return Ok(self.snapshot());
        }
        self.composing = key.special != SpecialKey::Escape as i32;
        self.converting = key.special == SpecialKey::Space as i32;
        self.selected = if self.converting {
            self.candidates().1[0]
        } else if key.text == "." {
            "。"
        } else if key.text == "n" {
            "ｎ"
        } else {
            self.reading
        }
        .into();
        Ok(self.snapshot())
    }
    fn select(&mut self, _: SessionId, value: &str) -> Result<Snapshot> {
        self.selected = value.into();
        if !self.injected {
            self.injected = true;
            assert!(self.learning.learned(
                2,
                vec![],
                vec![Word {
                    reading: self.reading.into(),
                    value: "公正".into()
                }],
                0
            ));
            self.learning.flush_with_timeout(PATIENT).unwrap();
        }
        Ok(self.snapshot())
    }
    fn submit(&mut self, _: SessionId) -> Result<Snapshot> {
        self.composing = false;
        self.converting = false;
        let reading = if self.selected == "。" {
            "。"
        } else {
            self.reading
        };
        let word = |reading: &str, value: &str| Word {
            reading: reading.into(),
            value: value.into(),
        };
        let words = match (reading.strip_suffix('を'), self.selected.strip_suffix('を')) {
            (Some(stem), Some(value)) => vec![word(stem, value), word("を", "を")],
            _ => vec![word(reading, &self.selected)],
        };
        Ok(Snapshot {
            consumed: true,
            undo_backend_commit: true,
            commit: Some(Commit {
                reading: reading.into(),
                value: self.selected.clone(),
                words,
                ..Default::default()
            }),
            ..Default::default()
        })
    }
    fn delete_candidate_history(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
        Err(kanade_session::Error::StaleCandidate)
    }
    fn reset(&mut self, _: SessionId) -> Result<()> {
        self.composing = false;
        self.converting = false;
        Ok(())
    }
    fn undo_learning(&mut self, _: SessionId) -> Result<()> {
        self.undos.set(self.undos.get() + 1);
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
    fn set_input(&mut self, _: kanade_session::InputSettings) -> Result<()> {
        Ok(())
    }
    fn add_history(&mut self, reading: &str, value: &str) -> Result<()> {
        assert_eq!((reading, value), ("こうせい", "厚生"));
        self.history_calls.set(self.history_calls.get() + 1);
        self.history_error.take().map_or(Ok(()), Err)
    }
}

struct Editor {
    engine: Engine<Backend>,
    revision: Revision,
    seq: u64,
    history_calls: Rc<Cell<usize>>,
    history_error: Rc<Cell<Option<Error>>>,
    undos: Rc<Cell<usize>>,
    privacy: Privacy,
}

fn editor(learning: &LearningService, inject_publication: bool, reading: &'static str) -> Editor {
    started_with(
        Some(learning.clone()),
        learning,
        inject_publication,
        reading,
    )
}
/// An engine that was given `known` when it started.
fn started_with(
    known: Option<LearningService>,
    learning: &LearningService,
    inject_publication: bool,
    reading: &'static str,
) -> Editor {
    let history_calls = Rc::new(Cell::new(0));
    let history_error = Rc::new(Cell::new(None));
    let undos = Rc::new(Cell::new(0));
    let mut engine = Engine::new(
        Backend {
            learning: learning.clone(),
            history_calls: history_calls.clone(),
            history_error: history_error.clone(),
            undos: undos.clone(),
            reading,
            composing: false,
            converting: false,
            selected: String::new(),
            injected: !inject_publication,
        },
        known,
    );
    let welcome = engine
        .open(&Hello {
            min_version: 2,
            max_version: 2,
            ..Default::default()
        })
        .unwrap();
    let revision = Revision {
        connection: welcome.connection,
        context: 1,
        composition: 0,
    };
    Editor {
        engine,
        revision,
        seq: 0,
        history_calls,
        history_error,
        undos,
        privacy: Privacy::Normal,
    }
}

impl Editor {
    fn send(&mut self, text: &str, key: SpecialKey, document: &str) -> KeyReply {
        self.try_send(text, key, 0, document).unwrap()
    }
    fn try_send(
        &mut self,
        text: &str,
        key: SpecialKey,
        modifiers: u32,
        document: &str,
    ) -> std::result::Result<KeyReply, failure::Code> {
        // Native clients report the last 512 UTF-16 units before this key.
        let units = document.encode_utf16().collect::<Vec<_>>();
        let window = &units[units.len().saturating_sub(512)..];
        let preceding_text = String::from_utf16(match window {
            [0xdc00..=0xdfff, rest @ ..] => rest,
            _ => window,
        })
        .unwrap();
        self.seq += 1;
        let response = self
            .engine
            .handle(
                self.revision.connection,
                Request {
                    body: Some(request::Body::Key(KeyRequest {
                        revision: Some(self.revision),
                        event_seq: self.seq,
                        key: Some(Key {
                            text: text.into(),
                            special: key as i32,
                            modifiers,
                            ..Default::default()
                        }),
                        context: Some(Context {
                            privacy: self.privacy as i32,
                            app: "com.apple.TextEdit".into(),
                            surrounding_available: true,
                            preceding_text,
                        }),
                        passed_through: key == SpecialKey::Backspace,
                    })),
                },
            )?
            .unwrap();
        let Some(response::Body::Key(reply)) = response.body else {
            panic!("key reply required")
        };
        self.revision = reply.revision.unwrap();
        Ok(reply)
    }
    fn ack(&mut self, applied: bool) -> std::result::Result<Option<Response>, failure::Code> {
        self.engine.handle(
            self.revision.connection,
            Request {
                body: Some(request::Body::Ack(Ack {
                    revision: Some(self.revision),
                    event_seq: self.seq,
                    applied,
                })),
            },
        )
    }
    fn press(&mut self, text: &str, key: SpecialKey, document: &str) -> KeyReply {
        let reply = self.send(text, key, document);
        self.ack(true).unwrap();
        reply
    }
    fn choose(&mut self, anchor: &str, source: CandidateSource) -> Commit {
        self.press("a", SpecialKey::None, anchor);
        let page = self
            .press("", SpecialKey::Space, anchor)
            .candidates
            .unwrap();
        let item = page
            .items
            .iter()
            .find(|c| c.source == source as i32)
            .unwrap();
        let reply = self.send(&item.number.to_string(), SpecialKey::None, anchor);
        let commit = reply.commit.unwrap();
        assert_eq!(commit.value, item.value);
        assert!(commit.synthetic);
        assert_eq!(self.history_calls.get(), 0);
        commit
    }
}

fn vocabulary(dir: &tempfile::TempDir) -> LearningService {
    let mut store = Store::default();
    store
        .apply(
            Correction {
                reading: "こうせい".into(),
                accepted: "厚生".into(),
                rejected: Some("構成".into()),
                evidence: Evidence::Strong,
            },
            0,
            true,
        )
        .unwrap();
    LearningService::with_store(
        store,
        dir.path().join("learning.json"),
        dir.path().join("absent.hsd"),
    )
    .unwrap()
}

fn learned_commit(learning: &LearningService, anchor: &str) -> Editor {
    let mut editor = editor(learning, false, "こうせい");
    let commit = editor.choose(anchor, CandidateSource::Learned);
    assert_eq!(commit.value, "厚生");
    assert!(!commit.transient);
    editor.ack(true).unwrap();
    assert_eq!(editor.history_calls.get(), 0);
    editor
}

fn preview_learned(editor: &mut Editor) -> String {
    editor.press("a", SpecialKey::None, "");
    let page = editor.press("", SpecialKey::Space, "").candidates.unwrap();
    let learned = page
        .items
        .iter()
        .position(|c| c.source() == CandidateSource::Learned)
        .unwrap();
    assert!(learned > 0);
    for _ in 0..learned {
        editor.press("", SpecialKey::Down, "");
    }
    page.items[learned - 1].value.clone()
}

/// The store could not be read when the engine started, and is handed over
/// while fields are in use.
#[test]
fn a_store_that_is_read_later_counts_from_the_next_acknowledgement_and_conversion() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::default();
    // Mozc puts this word last.
    let preferred = Correction {
        reading: "こうせい".into(),
        accepted: "公正".into(),
        rejected: None,
        evidence: Evidence::Weak,
    };
    store.apply(preferred, 0, false).unwrap();
    let learning = LearningService::with_store(
        store,
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    // How often 校正 was chosen, as far as the store knows.
    let chosen = || {
        learning.flush_with_timeout(PATIENT).unwrap();
        let count = |store: &Store| {
            let mut records = store.records();
            let record = records.find(|record| record.correction.accepted == "校正");
            record.map_or(0, |record| record.selection_count)
        };
        learning.read(count).unwrap()
    };
    let values = |reply: &KeyReply| -> Vec<String> {
        let items = &reply.candidates.as_ref().unwrap().items;
        let words = items
            .iter()
            .filter(|item| item.source() == CandidateSource::Mozc);
        words.map(|item| item.value.clone()).collect()
    };
    let convert = |editor: &mut Editor, document: &str| -> KeyReply {
        editor.press("a", SpecialKey::None, document);
        editor.press("", SpecialKey::Space, document)
    };
    // Deletes what was committed last, as the next key finds out.
    let take_back = |editor: &mut Editor, document: &str| {
        editor.press("", SpecialKey::Backspace, document);
        let shorter: String = document
            .chars()
            .take(document.chars().count() - 1)
            .collect();
        editor.press("a", SpecialKey::None, &shorter);
        editor.press("", SpecialKey::Escape, &shorter);
    };
    let order = ["構成", "校正", "公正"];

    // A list is on screen. Its order stays until it is closed.
    let mut editor = started_with(None, &learning, false, "こうせい");
    assert_eq!(values(&convert(&mut editor, "")), order);
    editor.engine.set_learning(learning.clone());
    let moved = editor.press("", SpecialKey::Down, "");
    assert_eq!(values(&moved), order);
    assert_eq!(moved.candidates.as_ref().unwrap().selected, 1);
    editor.press("", SpecialKey::Escape, "");
    editor.press("", SpecialKey::Escape, "");
    assert_eq!(values(&convert(&mut editor, ""))[0], "公正");

    // An edit awaits its acknowledgement, and is learned with it. Another was
    // acknowledged before; taking that one back takes nothing from the store.
    let mut editor = started_with(None, &learning, false, "こうせい");
    for (document, known, left) in [("", false, 0), ("校正", true, 1)] {
        convert(&mut editor, document);
        let reply = editor.send("2", SpecialKey::None, document);
        assert_eq!(reply.commit.unwrap().value, "校正");
        if known {
            editor.engine.set_learning(learning.clone());
        }
        editor.ack(true).unwrap();
        assert_eq!(chosen(), left);
    }
    // The learned one is taken back as any other.
    take_back(&mut editor, "校正校正");
    assert_eq!(chosen(), 0);

    let mut editor = started_with(None, &learning, false, "こうせい");
    convert(&mut editor, "");
    editor.press("2", SpecialKey::None, "");
    editor.engine.set_learning(learning.clone());
    let before = learning.read(|store| store.records().count());
    take_back(&mut editor, "校正");
    assert_eq!(chosen(), 0);
    assert_eq!(learning.read(|store| store.records().count()), before);
}

#[test]
fn enter_after_leaving_a_synthetic_preview_commits_the_restored_conversion() {
    let temp = tempfile::tempdir().unwrap();
    let learning = vocabulary(&temp);
    let mut editor = editor(&learning, false, "こうせい");
    let previous = preview_learned(&mut editor);
    let restored = editor.press("", SpecialKey::Up, "").preedit.unwrap();
    let commit = editor.press("", SpecialKey::Enter, "").commit.unwrap();
    assert!(!commit.synthetic && commit.value == surface(&restored));
    assert_eq!(commit.value, previous);
}

fn pending_continuation(learning: &LearningService, text: &str, document: &str) -> Editor {
    let mut editor = editor(learning, false, "こうせい");
    editor.engine.configure(Config {
        punctuation_commit: true,
        ..Default::default()
    });
    preview_learned(&mut editor);
    let reply = editor.send(text, SpecialKey::None, "");
    assert_eq!(reply.commit.unwrap().value, document);
    assert_eq!(reply.preedit.unwrap().segments.is_empty(), text == ".");
    assert_eq!(editor.history_calls.get(), 0);
    editor
}

#[test]
fn history_registers_the_word_once_after_punctuation_or_continued_typing() {
    let temp = tempfile::tempdir().unwrap();
    let learning = vocabulary(&temp);
    for (text, document) in [(".", "厚生。"), ("a", "厚生")] {
        let mut editor = pending_continuation(&learning, text, document);
        editor.ack(true).unwrap();
        assert_eq!(editor.history_calls.get(), 0);
        let next = editor.press("n", SpecialKey::None, document);
        assert!(next.consumed);
        assert_eq!(surface(&next.preedit.unwrap()), "ｎ");
        assert_eq!(editor.history_calls.get(), 1);
        editor.press("a", SpecialKey::None, document);
        assert_eq!(editor.history_calls.get(), 1);
    }
}

#[test]
fn history_survives_an_immediate_enter_for_the_next_reading() {
    let temp = tempfile::tempdir().unwrap();
    let learning = vocabulary(&temp);
    let mut editor = pending_continuation(&learning, "a", "厚生");
    editor.ack(true).unwrap();
    assert_eq!(editor.history_calls.get(), 0);
    let next = editor.press("", SpecialKey::Enter, "厚生");
    assert!(next.commit.is_some());
    assert_eq!(editor.history_calls.get(), 1);
}

#[test]
fn combined_edit_requires_ack_and_the_complete_unchanged_document() {
    let temp = tempfile::tempdir().unwrap();
    let learning = vocabulary(&temp);
    for (text, document, shortened) in [(".", "厚生。", "厚生"), ("a", "厚生", "厚")] {
        let mut rejected = pending_continuation(&learning, text, document);
        assert_eq!(rejected.ack(false), Err(failure::Code::Unavailable));
        assert_eq!(rejected.history_calls.get(), 0);
        assert_eq!(rejected.undos.get(), usize::from(text == "."));

        let mut changed = pending_continuation(&learning, text, document);
        changed.ack(true).unwrap();
        changed.press("n", SpecialKey::None, shortened);
        assert_eq!(changed.history_calls.get(), 0);

        let mut deleting = pending_continuation(&learning, text, document);
        deleting.ack(true).unwrap();
        deleting.press("", SpecialKey::Backspace, document);
        deleting.press("n", SpecialKey::None, document);
        assert_eq!(deleting.history_calls.get(), 0);
    }
}

#[test]
fn history_refusal_does_not_interrupt_the_key_or_retry_the_word() {
    let temp = tempfile::tempdir().unwrap();
    let learning = vocabulary(&temp);
    let mut editor = learned_commit(&learning, "");
    editor.history_error.set(Some(Error::HistoryRejected));
    let next = editor.press("n", SpecialKey::None, "厚生");
    assert_eq!(surface(&next.preedit.unwrap()), "ｎ");
    editor.press("", SpecialKey::Escape, "厚生");
    editor.press("a", SpecialKey::None, "厚生");
    assert_eq!(editor.history_calls.get(), 1);

    for error in [Error::Timeout, Error::Protocol] {
        let mut editor = learned_commit(&learning, "");
        editor.history_error.set(Some(error));
        assert_eq!(
            editor.try_send("n", SpecialKey::None, 0, "厚生"),
            Err(failure::Code::Unavailable)
        );
    }
}

#[test]
fn history_follows_an_acknowledged_commit_across_the_utf16_window_boundary() {
    let temp = tempfile::tempdir().unwrap();
    let learning = vocabulary(&temp);
    for anchor in [
        "短文".into(),
        "前".repeat(510),
        "前".repeat(511),
        "前".repeat(512),
        // The new window drops a whole pair or starts on its low surrogate.
        format!("🚀{}", "前".repeat(510)),
        format!("先🚀{}", "前".repeat(509)),
    ] {
        let mut editor = learned_commit(&learning, &anchor);
        let document = format!("{anchor}厚生");
        editor.press("a", SpecialKey::None, &document);
        assert_eq!(
            editor.history_calls.get(),
            1,
            "anchor length {}",
            utf16_len(&anchor)
        );
        // Return to idle so the second key is eligible for history again.
        let cancelled = editor.press("", SpecialKey::Escape, &document);
        assert!(cancelled.preedit.unwrap().segments.is_empty());
        editor.press("b", SpecialKey::None, &document);
        assert_eq!(editor.history_calls.get(), 1);
    }
}

#[test]
fn history_requires_the_whole_commit_and_an_unambiguous_anchor() {
    let temp = tempfile::tempdir().unwrap();
    let learning = vocabulary(&temp);
    let anchor = "前".repeat(512);
    let repeated = "厚生".repeat(256);
    for (before, after) in [
        (&repeated, format!("{repeated}厚生")),
        (&anchor, format!("{anchor}厚")),
        (&anchor, format!("{anchor}別厚生")),
        (&anchor, format!("{}厚生", "前".repeat(509))),
    ] {
        let mut editor = learned_commit(&learning, before);
        editor.press("a", SpecialKey::None, &after);
        assert_eq!(editor.history_calls.get(), 0);
    }
}

#[test]
fn history_skips_deletion_disabled_history_and_private_input() {
    let temp = tempfile::tempdir().unwrap();
    let learning = vocabulary(&temp);
    let anchor = "前".repeat(512);
    let document = format!("{anchor}厚生");

    let mut deleting = learned_commit(&learning, &anchor);
    deleting.press("", SpecialKey::Backspace, &document);
    // The application has not removed the text yet.
    deleting.press("a", SpecialKey::None, &document);
    assert_eq!(deleting.history_calls.get(), 0);

    let mut disabled = learned_commit(&learning, &anchor);
    assert_eq!(
        disabled.engine.configure(Config {
            use_history_suggest: false,
            ..Default::default()
        }),
        InputChange::Applied
    );
    disabled.press("a", SpecialKey::None, &document);
    assert_eq!(disabled.history_calls.get(), 0);

    let mut private = learned_commit(&learning, &anchor);
    private.privacy = Privacy::Private;
    private.press("a", SpecialKey::None, &document);
    assert_eq!(private.history_calls.get(), 0);
}

#[test]
fn history_skips_rejected_edits_and_transient_commits() {
    let temp = tempfile::tempdir().unwrap();
    let learning = vocabulary(&temp);
    let anchor = "前".repeat(512);
    let mut rejected = editor(&learning, false, "こうせい");
    rejected.choose(&anchor, CandidateSource::Learned);
    assert_eq!(rejected.ack(false), Err(failure::Code::Unavailable));
    assert_eq!(rejected.history_calls.get(), 0);

    let mut date = editor(&learning, false, "こんげつまつ");
    date.engine.set_date(Date::new(2026, 1, 1));
    let commit = date.choose(&anchor, CandidateSource::Date);
    assert!(commit.transient);
    date.ack(true).unwrap();
    date.press("a", SpecialKey::None, &format!("{anchor}{}", commit.value));
    assert_eq!(date.history_calls.get(), 0);
}

#[test]
fn navigation_reflects_cleared_vocabulary_without_a_reading_change() {
    let temp = tempfile::tempdir().unwrap();
    let learning = vocabulary(&temp);
    let mut editor = editor(&learning, false, "こうせい");
    // This reading also has an emoji. Keep the last row a Mozc choice.
    editor.engine.configure(Config {
        emoji_dictionary: false,
        ..Default::default()
    });
    editor.press("a", SpecialKey::None, "");
    let page = editor.press("", SpecialKey::Space, "").candidates.unwrap();
    assert!(
        page.items
            .iter()
            .any(|c| c.source == CandidateSource::Learned as i32)
    );
    let cleared = learning.manage_with_timeout(AdminAction::Clear, PATIENT);
    assert_eq!(cleared.unwrap(), Managed::Saved);
    let moved = editor.press("", SpecialKey::Up, "").candidates.unwrap();
    assert!(
        moved
            .items
            .iter()
            .all(|c| c.source != CandidateSource::Learned as i32)
    );
    assert_eq!(moved.items[moved.selected as usize].value, "公正");
}

#[test]
fn shift_space_replaces_the_previous_choice_only_after_commit_ack() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let mut editor = editor(&learning, false, "こうせい");
    editor.press("a", SpecialKey::None, "");
    editor.press("", SpecialKey::Space, "");
    editor.press("", SpecialKey::Down, "");
    editor.press("", SpecialKey::Down, "");
    let moved = editor
        .try_send("", SpecialKey::Space, MOD_SHIFT, "")
        .unwrap();
    assert_eq!(surface(moved.preedit.as_ref().unwrap()), "校正");
    editor.ack(true).unwrap();
    let commit = editor.send("", SpecialKey::Enter, "").commit.unwrap();
    assert_eq!(commit.value, "校正");
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(0));
    editor.ack(true).unwrap();
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(
        learning.read(|s| s.preferences("こうせい")),
        Some(vec!["校正".into()])
    );
}

#[test]
fn selection_uses_the_segment_reading_and_all_its_committed_words() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let mut editor = editor(&learning, false, "かんじを");
    editor.press("a", SpecialKey::None, "");
    let page = editor.press("", SpecialKey::Space, "").candidates.unwrap();
    assert_eq!(page.items[1].reading, "かんじ");
    assert_eq!(page.items[1].value, "漢字を");
    editor.press("", SpecialKey::Down, "");
    let commit = editor.send("", SpecialKey::Enter, "").commit.unwrap();
    assert_eq!(commit.words.len(), 2);
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(0));
    editor.ack(true).unwrap();
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(1));
    assert_eq!(
        learning.read(|s| s.preferences("かんじを")),
        Some(vec!["漢字を".into()])
    );
    assert_eq!(learning.read(|s| s.preferences("かんじ")), Some(vec![]));

    editor.press("a", SpecialKey::None, "漢字を");
    let next = editor.press("", SpecialKey::Space, "漢字を");
    assert_eq!(surface(next.preedit.as_ref().unwrap()), "漢字を");
    assert_eq!(next.candidates.unwrap().items[0].value, "漢字を");
}

#[test]
fn one_key_uses_one_preference_snapshot_for_selection_and_order() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    learning.learned(
        1,
        vec![],
        vec![Word {
            reading: "こうせい".into(),
            value: "校正".into(),
        }],
        0,
    );
    learning.flush_with_timeout(PATIENT).unwrap();
    let mut editor = editor(&learning, true, "こうせい");
    for (i, (text, key)) in [
        ("a", SpecialKey::None),
        ("", SpecialKey::Space),
        ("", SpecialKey::Enter),
        ("a", SpecialKey::None),
        ("", SpecialKey::Space),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = editor.press(text, key, "");
        if key == SpecialKey::Space {
            let wanted = if i == 1 { "校正" } else { "公正" };
            assert_eq!(surface(reply.preedit.as_ref().unwrap()), wanted);
            assert_eq!(reply.candidates.as_ref().unwrap().items[0].value, wanted);
            assert_eq!(reply.candidates.as_ref().unwrap().selected, 0);
        }
    }
}

fn check_backspaces(anchor: &str, documents: &[&str], undone: bool) {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let mut editor = editor(&learning, false, "こうせい");
    editor.press("a", SpecialKey::None, anchor);
    editor.press("", SpecialKey::Space, anchor);
    let reply = editor.press("2", SpecialKey::None, anchor);
    assert_eq!(reply.commit.unwrap().value, "校正");
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(1));

    let (after, before) = documents.split_last().unwrap();
    for document in before {
        assert!(!editor.press("", SpecialKey::Backspace, document).consumed);
    }
    editor.press("a", SpecialKey::None, after);
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(
        learning.read(|s| s.records().count()),
        Some(usize::from(!undone))
    );
    let page = editor
        .press("", SpecialKey::Space, after)
        .candidates
        .unwrap();
    assert_eq!(page.items[0].value, if undone { "構成" } else { "校正" });
}

#[test]
fn backspaces_undo_selection_across_the_utf16_window_boundary() {
    for anchor in [
        "短文".into(),
        "前".repeat(511),
        "前".repeat(512),
        format!("先頭{}", "🚀".repeat(255)),
        // The window splits the first pair after a deletion or at commit time.
        format!("🚀{}", "前".repeat(510)),
        format!("先🚀{}", "前".repeat(509)),
    ] {
        check_backspaces(
            &anchor,
            &[&format!("{anchor}校正"), &format!("{anchor}校"), &anchor],
            true,
        );
    }
}

#[test]
fn ambiguous_or_unrelated_edits_keep_the_selection() {
    // After one deletion the same window could also mean both characters were deleted.
    let repeated = "校".repeat(512);
    check_backspaces(
        &repeated,
        &[
            &format!("{repeated}校正"),
            &format!("{repeated}校"),
            &repeated,
        ],
        false,
    );

    let anchor = "前".repeat(512);
    let committed = format!("{anchor}校正");
    check_backspaces(&anchor, &[&format!("{committed}追"), &committed], false);
    check_backspaces(&anchor, &[&committed, &format!("{anchor}別校")], false);
    // A 511-unit window cannot have dropped a BMP character at the boundary.
    check_backspaces(
        &anchor,
        &[&committed, &format!("{}校", "前".repeat(510))],
        false,
    );
    check_backspaces(
        &anchor,
        &[&format!("{anchor}校別"), &format!("{anchor}校")],
        false,
    );
}
