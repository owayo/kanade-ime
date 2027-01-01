//! Candidate-choice learning is Kanade's own. The converter keeps no history.
use kanade_engine::{Engine, rust_backend::RustBackend};
use kanade_ipc::*;
use kanade_learn::service::LearningService;
use std::time::{Duration, Instant};

/// How long a test waits for the learning thread when it is not about that
/// wait. Beside many other writers a synced write can outlast the five
/// seconds of a request.
const PATIENT: std::time::Duration = std::time::Duration::from_secs(60);

struct Editor {
    engine: Engine<RustBackend>,
    id: u64,
    revision: Revision,
    seq: u64,
    last: KeyReply,
    privacy: Privacy,
    app: String,
}
impl Editor {
    fn new(learning: LearningService) -> Self {
        Self::with_version(learning, 2)
    }
    fn with_version(learning: LearningService, version: u32) -> Self {
        let backend = RustBackend::open_default().unwrap();
        let mut engine = Engine::new(backend, Some(learning));
        let welcome = engine
            .open(&Hello {
                min_version: OLDEST_VERSION,
                max_version: version,
                ..Default::default()
            })
            .unwrap();
        Self {
            engine,
            id: welcome.connection,
            revision: Revision {
                connection: welcome.connection,
                context: 1,
                composition: 0,
            },
            seq: 0,
            last: KeyReply::default(),
            privacy: Privacy::Normal,
            app: "com.apple.TextEdit".into(),
        }
    }
    fn response(&mut self, request: Request) -> KeyReply {
        let response = self.engine.handle(self.id, request).unwrap().unwrap();
        self.receive(response)
    }
    fn receive(&mut self, response: Response) -> KeyReply {
        let Some(response::Body::Key(reply)) = response.body else {
            panic!("key reply required")
        };
        self.revision = reply.revision.unwrap();
        self.last = reply.clone();
        reply
    }
    fn acknowledge(&mut self, applied: bool) {
        self.engine
            .handle(
                self.id,
                Request {
                    body: Some(request::Body::Ack(Ack {
                        revision: self.last.revision,
                        event_seq: self.last.event_seq,
                        applied,
                    })),
                },
            )
            .unwrap();
    }
    fn key(&mut self, text: &str, special: SpecialKey) {
        self.key_event(Key {
            text: text.into(),
            special: special as i32,
            ..Default::default()
        });
    }
    fn key_request(&self, key: Key) -> Request {
        Request {
            body: Some(request::Body::Key(KeyRequest {
                revision: Some(self.revision),
                event_seq: self.seq + 1,
                key: Some(key),
                context: Some(Context {
                    privacy: self.privacy as i32,
                    app: self.app.clone(),
                    ..Default::default()
                }),
                passed_through: false,
            })),
        }
    }
    fn key_event(&mut self, key: Key) {
        let request = self.key_request(key);
        self.seq += 1;
        self.response(request);
        self.acknowledge(true);
    }
    fn enter(&mut self) -> (Request, Duration) {
        let displayed = surface(self.last.preedit.as_ref().unwrap());
        let request = self.key_request(Key {
            special: SpecialKey::Enter as i32,
            ..Default::default()
        });
        let retry = request.clone();
        self.seq += 1;
        let start = Instant::now();
        let response = self.engine.handle(self.id, request).unwrap().unwrap();
        let elapsed = start.elapsed();
        let reply = self.receive(response);
        let commit = reply.commit.unwrap();
        assert!(!commit.synthetic && commit.value == displayed);
        (retry, elapsed)
    }
    fn convert(&mut self) {
        self.convert_reading("kousei");
    }
    fn convert_reading(&mut self, romaji: &str) {
        for ch in romaji.chars() {
            self.key(&ch.to_string(), SpecialKey::None);
        }
        self.key("", SpecialKey::Space);
    }
    fn type_reading(&mut self) {
        for ch in "nihongo".chars() {
            self.key(&ch.to_string(), SpecialKey::None);
        }
    }
    fn suggestion(&self) -> &CandidatePage {
        let page = self
            .last
            .candidates
            .as_ref()
            .expect("composing suggestions");
        assert!(page.suggestion);
        assert!(!page.refinement_pending);
        assert!(page.items.iter().all(|item| item.number == 0
            && item.source() == CandidateSource::Mozc
            && !item.ai_recommended));
        page
    }
    fn selection_request(&self, handle: CandidateHandle, submit: bool) -> Request {
        Request {
            body: Some(request::Body::Select(SelectRequest {
                revision: Some(self.revision),
                event_seq: self.seq + 1,
                handle: Some(handle),
                submit,
                privacy: self.privacy as i32,
            })),
        }
    }
    fn choose_third(&mut self) -> String {
        let item = self.last.candidates.as_ref().unwrap().items[2].clone();
        self.seq += 1;
        self.response(Request {
            body: Some(request::Body::Select(SelectRequest {
                revision: Some(self.revision),
                event_seq: self.seq,
                handle: item.handle,
                submit: true,
                privacy: self.privacy as i32,
            })),
        });
        assert!(
            self.last
                .commit
                .as_ref()
                .unwrap()
                .words
                .iter()
                .any(|word| word.reading == item.reading && word.value == item.value)
        );
        item.value
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn learned_synthetic_word_commits_once_with_punctuation_or_continued_typing() {
    use kanade_learn::{Correction, Evidence, Store};
    for (typed, committed, marked) in [(".", "攻声。", "n"), ("a", "攻声", "あn")] {
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::default();
        store
            .apply(
                Correction {
                    reading: "こうせい".into(),
                    accepted: "攻声".into(),
                    rejected: Some("構成".into()),
                    evidence: Evidence::Strong,
                },
                0,
                true,
            )
            .unwrap();
        let learning = LearningService::with_store(
            store,
            temp.path().join("learning.json"),
            temp.path().join("absent.hsd"),
        )
        .unwrap();
        let mut editor = Editor::with_version(learning, SUGGESTION_VERSION);
        editor.engine.configure(kanade_engine::config::Config {
            punctuation_commit: true,
            use_dictionary_suggest: false,
            ..Default::default()
        });
        editor.convert();
        let learned = editor
            .last
            .candidates
            .as_ref()
            .unwrap()
            .items
            .iter()
            .position(|c| c.source() == CandidateSource::Learned)
            .unwrap();
        for _ in 0..learned {
            editor.key("", SpecialKey::Down);
        }
        editor.key(typed, SpecialKey::None);
        assert_eq!(editor.last.commit.as_ref().unwrap().value, committed);
        let mut request = editor.key_request(Key {
            text: "n".into(),
            ..Default::default()
        });
        let Some(request::Body::Key(key)) = &mut request.body else {
            unreachable!()
        };
        let context = key.context.as_mut().unwrap();
        context.preceding_text = committed.into();
        context.surrounding_available = true;
        editor.seq += 1;
        let next = editor.response(request.clone());
        assert!(next.commit.is_none());
        assert_eq!(surface(next.preedit.as_ref().unwrap()), marked);
        assert_eq!(editor.response(request), next);
        editor.acknowledge(true);
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn default_learning_works_across_two_non_textedit_apps() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let mut editor = Editor::new(learning.clone());
    editor.app = "com.example.FirstEditor".into();
    editor.convert();
    let chosen = editor.choose_third();
    editor.acknowledge(true);
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(1));
    drop(editor);
    let mut editor = Editor::new(learning);
    editor.app = "com.example.SecondEditor".into();
    editor.convert();
    assert_eq!(
        editor.last.candidates.as_ref().unwrap().items[0].value,
        chosen
    );
    assert_eq!(editor.last.candidates.as_ref().unwrap().selected, 0);
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn exclusions_stop_a_stale_client_and_allow_learning_again_after_removal() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let mut editor = Editor::new(learning.clone());
    editor.app = "com.example.Editor".into();
    editor.convert();
    editor.choose_third();
    editor.engine.configure(kanade_engine::config::Config {
        learning_excluded_apps: vec![editor.app.clone()],
        ..Default::default()
    });
    // The original choice stays private even if the exclusion is removed
    // before the document acknowledges the edit.
    editor.engine.configure(Default::default());
    editor.acknowledge(true);
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(0));
    // The frontend is still claiming Normal on the original connection.
    editor.engine.configure(kanade_engine::config::Config {
        learning_excluded_apps: vec![editor.app.clone()],
        ..Default::default()
    });
    editor.convert();
    editor.choose_third();
    editor.acknowledge(true);
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(0));
    editor.engine.configure(Default::default());
    editor.convert();
    editor.choose_third();
    editor.acknowledge(true);
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(1));
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn learning_requires_a_known_normal_field_for_the_whole_reading() {
    for privacy in [Privacy::Private, Privacy::Unknown] {
        let temp = tempfile::tempdir().unwrap();
        let (mut editor, learning) = suggestions_editor(temp.path(), CURRENT_VERSION);
        editor.privacy = privacy;
        editor.key("k", SpecialKey::None);
        editor.privacy = Privacy::Normal;
        editor.convert_reading("ousei");
        editor.choose_third();
        editor.acknowledge(true);
        learning.flush().unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(0));

        editor.convert();
        editor.choose_third();
        editor.acknowledge(true);
        learning.flush().unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(1));
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn the_key_committing_one_word_can_start_another_in_a_new_field() {
    for (first, next) in [
        (Privacy::Private, Privacy::Normal),
        (Privacy::Normal, Privacy::Private),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let (mut editor, learning) = suggestions_editor(temp.path(), CURRENT_VERSION);
        editor.privacy = first;
        editor.convert();
        editor.key("", SpecialKey::Down);
        editor.privacy = next;
        editor.key("k", SpecialKey::None);
        assert!(editor.last.commit.is_some());
        learning.flush().unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(0));

        editor.convert_reading("ousei");
        editor.choose_third();
        editor.acknowledge(true);
        learning.flush().unwrap();
        assert_eq!(
            learning.read(|s| s.records().count()),
            Some(usize::from(next == Privacy::Normal))
        );
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn a_restored_reading_has_no_evidence_of_the_original_field() {
    let temp = tempfile::tempdir().unwrap();
    let (mut editor, learning) = suggestions_editor(temp.path(), CURRENT_VERSION);
    editor.seq += 1;
    editor.response(Request {
        body: Some(request::Body::Restore(RestoreRequest {
            revision: Some(editor.revision),
            event_seq: editor.seq,
            reading: "こうせい".into(),
            context: Some(Context {
                privacy: Privacy::Normal as i32,
                app: editor.app.clone(),
                ..Default::default()
            }),
            ..Default::default()
        })),
    });
    editor.acknowledge(true);
    editor.key("", SpecialKey::Space);
    editor.choose_third();
    editor.acknowledge(true);
    learning.flush().unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(0));

    editor.convert();
    editor.choose_third();
    editor.acknowledge(true);
    learning.flush().unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(1));
}

/// A field can turn private between the last key and a click on a candidate.
#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn a_choice_in_a_field_that_has_turned_private_is_made_and_not_learned() {
    for (version, privacy, learned) in [
        (CURRENT_VERSION, Privacy::Normal, true),
        (CURRENT_VERSION, Privacy::Private, false),
        (CURRENT_VERSION, Privacy::Unknown, false),
        // An older frontend says nothing of the field.
        (RESTORE_CURSOR_VERSION, Privacy::default(), false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let (mut editor, learning) = suggestions_editor(temp.path(), version);
        editor.convert();
        editor.privacy = privacy;
        // Checks that the chosen spelling is committed.
        let chosen = editor.choose_third();
        editor.acknowledge(true);
        learning.flush_with_timeout(PATIENT).unwrap();
        assert_eq!(
            learning.read(|s| s.records().count()),
            Some(usize::from(learned)),
            "version {version}, {privacy:?}"
        );
        // The next conversion in an ordinary field begins with it only if it
        // was learned.
        editor.privacy = Privacy::Normal;
        editor.convert();
        let first = &editor.last.candidates.as_ref().unwrap().items[0].value;
        assert_eq!(*first == chosen, learned, "version {version}, {privacy:?}");
        editor.key("", SpecialKey::Escape);
        // The converter keeps no history of its own: with an empty store of
        // Kanade's the order is the original one, whatever the field was.
        editor.engine.sync().unwrap();
        drop(editor);
        let empty = LearningService::start(
            temp.path().join("empty.json"),
            temp.path().join("absent.hsd"),
        )
        .unwrap();
        let mut fresh = Editor::with_version(empty, CURRENT_VERSION);
        fresh.convert();
        let first = &fresh.last.candidates.as_ref().unwrap().items[0].value;
        assert_ne!(*first, chosen, "version {version}, {privacy:?}");
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn a_choice_is_refused_in_a_password_field_and_an_older_suggestion_is_still_accepted() {
    let temp = tempfile::tempdir().unwrap();
    let (mut editor, _) = suggestions_editor(temp.path(), CURRENT_VERSION);
    editor.convert();
    let handle = editor.last.candidates.as_ref().unwrap().items[2].handle;
    editor.privacy = Privacy::Password;
    let request = editor.selection_request(handle.unwrap(), true);
    assert_eq!(
        editor.engine.handle(editor.id, request),
        Err(failure::Code::Privacy)
    );

    // Older frontends look at the field themselves before they send this,
    // and say nothing of it. What one says all the same counts.
    for (said, expected) in [
        (Privacy::Password, Some(failure::Code::Privacy)),
        (Privacy::Private, Some(failure::Code::Stale)),
        (Privacy::default(), None),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let (mut editor, _) = suggestions_editor(temp.path(), RESTORE_CURSOR_VERSION);
        editor.type_reading();
        let first = editor.suggestion().items[0].clone();
        editor.privacy = said;
        let request = editor.selection_request(first.handle.unwrap(), true);
        editor.seq += 1;
        match editor.engine.handle(editor.id, request) {
            Ok(response) => {
                assert_eq!(expected, None);
                let reply = editor.receive(response.unwrap());
                assert_eq!(reply.commit.unwrap().value, first.value);
            }
            Err(code) => assert_eq!(Some(code), expected, "{said:?}"),
        }
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn third_choice_is_acknowledged_once_and_becomes_first_with_a_fresh_engine() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let mut editor = Editor::new(learning.clone());
    editor.convert();
    let chosen = editor.choose_third();
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(0));
    editor.acknowledge(true);
    editor.acknowledge(true);
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(1));
    drop(editor);
    drop(learning);

    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let mut editor = Editor::new(learning.clone());
    editor.convert();
    let page = editor.last.candidates.as_ref().unwrap();
    assert_eq!(page.items[0].value, chosen);
    assert_eq!(page.selected, 0);
    assert_eq!(surface(editor.last.preedit.as_ref().unwrap()), chosen);
    // Accepting the default must not reinforce an automatic preference.
    editor.enter();
    editor.acknowledge(true);
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(1));
    assert_eq!(
        learning.read(|s| {
            serde_json::to_value(s.records().next().unwrap()).unwrap()["selection_count"].as_u64()
        }),
        Some(Some(1))
    );
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn explicit_choices_with_particles_or_inflections_learn_the_whole_segment() {
    enum Method {
        Digit,
        Click,
        Navigation,
    }
    for romaji in ["kyouha", "kanjiwo", "kaita", "hashide", "kikaiga"] {
        for method in [Method::Digit, Method::Click, Method::Navigation] {
            let temp = tempfile::tempdir().unwrap();
            let learning = LearningService::start(
                temp.path().join("learning.json"),
                temp.path().join("absent.hsd"),
            )
            .unwrap();
            let mut editor = Editor::new(learning.clone());
            editor.convert_reading(romaji);
            let reading = reading(editor.last.preedit.as_ref().unwrap());
            let chosen = editor.last.candidates.as_ref().unwrap().items[1].clone();
            assert_eq!(chosen.source(), CandidateSource::Mozc);
            let request = match method {
                Method::Digit => editor.key_request(Key {
                    text: "2".into(),
                    ..Default::default()
                }),
                Method::Click => editor.selection_request(chosen.handle.unwrap(), true),
                Method::Navigation => {
                    editor.key("", SpecialKey::Down);
                    editor.key_request(Key {
                        special: SpecialKey::Enter as i32,
                        ..Default::default()
                    })
                }
            };
            editor.seq += 1;
            let commit = editor.response(request).commit.unwrap();
            assert_eq!(commit.value, chosen.value);
            learning.flush_with_timeout(PATIENT).unwrap();
            assert_eq!(learning.read(|s| s.records().count()), Some(0));
            editor.acknowledge(true);
            learning.flush_with_timeout(PATIENT).unwrap();
            assert_eq!(learning.read(|s| s.records().count()), Some(1));
            assert_eq!(
                learning.read(|s| s.preferences(&reading)),
                Some(vec![chosen.value.clone()])
            );
            drop(editor);

            let mut fresh = Editor::new(learning);
            fresh.convert_reading(romaji);
            let page = fresh.last.candidates.as_ref().unwrap();
            assert_eq!(page.selected, 0);
            assert_eq!(page.items[0].value, chosen.value);
            assert_eq!(surface(fresh.last.preedit.as_ref().unwrap()), chosen.value);
        }
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn navigation_and_digit_choices_learn_only_the_final_committed_choice() {
    for digit in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let learning = LearningService::start(
            temp.path().join("learning.json"),
            temp.path().join("absent.hsd"),
        )
        .unwrap();
        let mut editor = Editor::new(learning.clone());
        editor.convert();
        let chosen = editor.last.candidates.as_ref().unwrap().items[2]
            .value
            .clone();
        if digit {
            editor.key("3", SpecialKey::None);
        } else {
            editor.key("", SpecialKey::Down);
            editor.key("", SpecialKey::Down);
            learning.flush_with_timeout(PATIENT).unwrap();
            assert_eq!(learning.read(|s| s.records().count()), Some(0));
            editor.key("", SpecialKey::Enter);
        }
        learning.flush_with_timeout(PATIENT).unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(1));
        assert_eq!(
            learning.read(|s| s.records().next().unwrap().correction.accepted.clone()),
            Some(chosen.clone())
        );
        drop(editor);
        let mut editor = Editor::new(learning);
        editor.convert();
        assert_eq!(
            editor.last.candidates.as_ref().unwrap().items[0].value,
            chosen
        );
        assert_eq!(editor.last.candidates.as_ref().unwrap().selected, 0);
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn navigation_learns_only_the_committed_ordinary_candidate() {
    let down = (SpecialKey::Down, 0);
    let tab = (SpecialKey::Tab, 0);
    let back = (SpecialKey::Tab, MOD_SHIFT);
    // The row each sequence ends on. Moving back from the first row ends on
    // a kana spelling of the reading, which is not a choice to learn.
    for (keys, expected) in [
        (&[][..], None),
        (&[back], None),
        (&[down], Some(1)),
        (&[down, down, (SpecialKey::Space, MOD_SHIFT)], Some(1)),
        (&[tab], Some(1)),
        (&[tab, tab], Some(2)),
        (&[tab, tab, back], Some(1)),
        (&[(SpecialKey::Down, MOD_SHIFT)], Some(1)),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut editor, learning) = suggestions_editor(dir.path(), 2);
        editor.convert();
        let initial = surface(editor.last.preedit.as_ref().unwrap());
        let offered: Vec<_> = editor
            .last
            .candidates
            .as_ref()
            .unwrap()
            .items
            .iter()
            .map(|item| item.value.clone())
            .collect();
        for &(special, modifiers) in keys {
            editor.key_event(Key {
                special: special as i32,
                modifiers,
                ..Default::default()
            });
        }
        let shown = surface(editor.last.preedit.as_ref().unwrap());
        if !keys.is_empty() {
            assert_ne!(shown, initial);
        }
        editor.key("", SpecialKey::Enter);
        assert_eq!(editor.last.commit.as_ref().unwrap().value, shown);
        learning.flush_with_timeout(PATIENT).unwrap();
        if let Some(row) = expected {
            assert_eq!(shown, offered[row]);
            assert_eq!(
                learning.read(|s| s.preferences("こうせい")),
                Some(vec![shown.clone()])
            );
        }
        assert_eq!(
            learning.read(|s| s.records().count()),
            Some(usize::from(expected.is_some()))
        );
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn cancellation_failed_ack_and_disabling_before_ack_do_not_learn() {
    for case in 0..4 {
        let temp = tempfile::tempdir().unwrap();
        let learning = LearningService::start(
            temp.path().join("learning.json"),
            temp.path().join("absent.hsd"),
        )
        .unwrap();
        let mut editor = Editor::new(learning.clone());
        editor.convert();
        if case == 0 {
            editor.key("", SpecialKey::Down);
            editor.key("", SpecialKey::Escape);
            editor.key("", SpecialKey::Escape);
        } else {
            editor.choose_third();
            match case {
                1 => {
                    assert!(
                        editor
                            .engine
                            .handle(
                                editor.id,
                                Request {
                                    body: Some(request::Body::Ack(Ack {
                                        revision: editor.last.revision,
                                        event_seq: editor.last.event_seq,
                                        applied: false
                                    }))
                                }
                            )
                            .is_err()
                    );
                }
                2 => {
                    editor.engine.configure(kanade_engine::config::Config {
                        learning: false,
                        ..Default::default()
                    });
                    editor.acknowledge(true);
                }
                3 => editor.engine.close(editor.id),
                _ => unreachable!(),
            }
        }
        learning.flush_with_timeout(PATIENT).unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(0));
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn private_unknown_excluded_and_disabled_contexts_neither_use_nor_update_preferences() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let mut training = Editor::new(learning.clone());
    training.convert();
    let chosen = training.choose_third();
    training.acknowledge(true);
    learning.flush_with_timeout(PATIENT).unwrap();
    drop(training);
    for (privacy, app, enabled) in [
        (Privacy::Private, "com.example.Editor", true),
        (Privacy::Unknown, "com.example.Editor", true),
        (Privacy::Normal, "com.example.Excluded", true),
        (Privacy::Normal, "com.example.Editor", false),
        (Privacy::Normal, "", true),
    ] {
        let mut editor = Editor::new(learning.clone());
        editor.privacy = privacy;
        editor.app = app.into();
        editor.engine.configure(kanade_engine::config::Config {
            learning: enabled,
            learning_excluded_apps: vec!["com.example.Excluded".into()],
            ..Default::default()
        });
        editor.convert();
        assert_ne!(
            editor.last.candidates.as_ref().unwrap().items[0].value,
            chosen
        );
        editor.choose_third();
        editor.acknowledge(true);
        learning.flush_with_timeout(PATIENT).unwrap();
        assert_eq!(
            learning.read(|s| s
                .records()
                .map(|r| u64::from(r.selection_count))
                .sum::<u64>()),
            Some(1)
        );
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn another_composition_keeps_its_order_while_learning_is_published() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let mut current = Editor::new(learning.clone());
    current.convert();
    let original: Vec<_> = current
        .last
        .candidates
        .as_ref()
        .unwrap()
        .items
        .iter()
        .map(|c| c.value.clone())
        .collect();
    let mut training = Editor::new(learning.clone());
    training.convert();
    training.choose_third();
    training.acknowledge(true);
    learning.flush_with_timeout(PATIENT).unwrap();
    current.key("", SpecialKey::Down);
    assert_eq!(current.last.candidates.as_ref().unwrap().selected, 1);
    assert_eq!(
        current
            .last
            .candidates
            .as_ref()
            .unwrap()
            .items
            .iter()
            .map(|c| c.value.clone())
            .collect::<Vec<_>>(),
        original
    );
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn a_multisegment_commit_records_only_the_explicitly_selected_term() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let mut editor = Editor::new(learning.clone());
    for ch in "nihongonyuuryoku".chars() {
        editor.key(&ch.to_string(), SpecialKey::None);
    }
    editor.key("", SpecialKey::Space);
    editor.key("", SpecialKey::Right);
    assert!(editor.last.preedit.as_ref().unwrap().segments.len() >= 2);
    let term = editor.last.candidates.as_ref().unwrap().items[2].clone();
    let click = editor.selection_request(term.handle.unwrap(), true);
    editor.seq += 1;
    let selected = editor.response(click.clone());
    assert!(selected.commit.is_none());
    assert_eq!(editor.response(click), selected);
    editor.acknowledge(true);
    editor.enter();
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(0));
    editor.acknowledge(true);
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(1));
    assert_eq!(
        learning.read(|s| s.records().next().unwrap().correction.accepted.clone()),
        Some(term.value)
    );
}

fn suggestions_editor(dir: &std::path::Path, version: u32) -> (Editor, LearningService) {
    let learning =
        LearningService::start(dir.join("learning.json"), dir.join("absent.hsd")).unwrap();
    (Editor::with_version(learning.clone(), version), learning)
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn enter_submits_the_displayed_conversion() {
    let temp = tempfile::tempdir().unwrap();
    let (mut editor, _) = suggestions_editor(temp.path(), 2);
    for reading in ["kami", "nihongonyuuryoku"] {
        submit_conversion(&mut editor, reading);
    }
}

fn submit_conversion(editor: &mut Editor, reading: &str) -> Duration {
    for ch in reading.chars() {
        editor.key(&ch.to_string(), SpecialKey::None);
    }
    editor.key("", SpecialKey::Space);
    if reading == "nihongonyuuryoku" {
        editor.key("", SpecialKey::Right);
        assert!(editor.last.preedit.as_ref().unwrap().segments.len() >= 2);
    }
    let (_, elapsed) = editor.enter();
    editor.acknowledge(true);
    elapsed
}

#[test]
#[ignore = "requires the pinned dictionary; run in release with --nocapture --test-threads=1"]
fn benchmark_enter_latency() {
    let temp = tempfile::tempdir().unwrap();
    let (mut editor, _) = suggestions_editor(temp.path(), 2);
    let readings = ["kami", "kousei", "kouen", "nihongo", "nihongonyuuryoku"];
    let mut times = Vec::with_capacity(500);
    for index in 0..550 {
        let elapsed = submit_conversion(&mut editor, readings[index % readings.len()]);
        if index >= 50 {
            times.push(elapsed);
        }
    }
    times.sort_unstable();
    let p95 = times[(times.len() * 95).div_ceil(100) - 1];
    eprintln!(
        "Enter samples={} p95_us={:.1}",
        times.len(),
        p95.as_secs_f64() * 1e6
    );
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn enter_after_navigation_retries_once_and_rolls_back_a_rejected_edit() {
    check_navigation_learning(CommitKey::Enter);
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn typing_after_navigation_retries_once_and_learns_only_an_applied_edit() {
    check_navigation_learning(CommitKey::Character);
}

#[derive(Clone, Copy)]
enum CommitKey {
    Enter,
    Character,
}

fn check_navigation_learning(key: CommitKey) {
    use kanade_engine::config::Config;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Outcome {
        Reject,
        Disconnect,
        Reset,
        Apply,
    }
    for outcome in [
        Outcome::Reject,
        Outcome::Disconnect,
        Outcome::Reset,
        Outcome::Apply,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let (mut editor, learning) = suggestions_editor(temp.path(), SUGGESTION_VERSION);
        let history_only = Config {
            use_history_suggest: true,
            use_dictionary_suggest: false,
            ..Default::default()
        };
        editor.engine.configure(history_only.clone());
        for ch in "kami".chars() {
            editor.key(&ch.to_string(), SpecialKey::None);
        }
        assert!(editor.last.candidates.is_none());
        editor.key("", SpecialKey::Space);
        let baseline = surface(editor.last.preedit.as_ref().unwrap());
        editor.key("", SpecialKey::Down);
        let chosen = surface(editor.last.preedit.as_ref().unwrap());
        assert!(chosen != baseline);
        let retry = match key {
            CommitKey::Enter => editor.enter().0,
            CommitKey::Character => {
                let request = editor.key_request(Key {
                    text: "k".into(),
                    ..Default::default()
                });
                editor.seq += 1;
                let reply = editor.response(request.clone());
                assert!(surface(reply.preedit.as_ref().unwrap()) == "k");
                request
            }
        };
        let reply = editor.last.clone();
        assert!(reply.consumed && reply.event_seq == editor.seq);
        assert!(
            reply
                .commit
                .as_ref()
                .is_some_and(|c| !c.synthetic && c.value == chosen)
        );
        assert!(editor.response(retry.clone()) == reply);
        learning.flush_with_timeout(PATIENT).unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(0));
        match outcome {
            Outcome::Reject => {
                let reject = Request {
                    body: Some(request::Body::Ack(Ack {
                        revision: reply.revision,
                        event_seq: reply.event_seq,
                        applied: false,
                    })),
                };
                assert_eq!(
                    editor.engine.handle(editor.id, reject),
                    Err(failure::Code::Unavailable)
                );
            }
            Outcome::Disconnect => editor.engine.close(editor.id),
            Outcome::Reset => {
                let reset = Request {
                    body: Some(request::Body::Reset(Reset { context: 2 })),
                };
                let reset = editor.engine.handle(editor.id, reset).unwrap().unwrap();
                assert!(matches!(reset.body, Some(response::Body::Ack(true))));
            }
            Outcome::Apply => {
                editor.acknowledge(true);
                assert!(editor.response(retry) == reply);
                editor.acknowledge(true);
                if matches!(key, CommitKey::Character) {
                    editor.key("a", SpecialKey::None);
                    assert!(editor.last.commit.is_none());
                    assert!(surface(editor.last.preedit.as_ref().unwrap()) == "か");
                }
            }
        }
        let applied = outcome == Outcome::Apply;
        learning.flush_with_timeout(PATIENT).unwrap();
        assert_eq!(
            learning.read(|s| s.records().map(|r| r.selection_count).sum::<u32>()),
            Some(u32::from(applied))
        );
        editor.engine.sync().unwrap();
        drop(editor);

        // A fresh engine on the same store begins with the choice only when
        // the document applied it. Nothing else remembers the navigation.
        let mut reopened = Editor::with_version(learning, SUGGESTION_VERSION);
        reopened.engine.configure(history_only);
        reopened.convert_reading("kami");
        let first = surface(reopened.last.preedit.as_ref().unwrap());
        assert!(
            first == if applied { chosen } else { baseline },
            "{outcome:?}"
        );
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn explicit_clicks_and_digits_commit_the_first_candidate() {
    for click in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let (mut editor, _) = suggestions_editor(temp.path(), 2);
        editor.convert();
        let first = editor.last.candidates.as_ref().unwrap().items[0].clone();
        if click {
            let request = editor.selection_request(first.handle.unwrap(), true);
            editor.seq += 1;
            editor.response(request);
            editor.acknowledge(true);
        } else {
            editor.key("1", SpecialKey::None);
        }
        assert!(editor.last.commit.as_ref().unwrap().value == first.value);
    }
}

fn live_settings() -> kanade_engine::config::Config {
    kanade_engine::config::Config {
        live_conversion: true,
        live_delay_ms: 100,
        ..Default::default()
    }
}

impl Editor {
    fn timer(&self) -> Request {
        let page = self.last.candidates.as_ref().expect("timer page");
        assert_eq!(page.live_delay_ms, 100);
        Request {
            body: Some(request::Body::Poll(CandidatePoll {
                revision: Some(self.revision),
                candidate_revision: page.candidate_revision,
                preview_event_seq: Some(self.seq + 1),
            })),
        }
    }
    fn preview(&mut self) {
        let request = self.timer();
        let before = reading(self.last.preedit.as_ref().unwrap());
        std::thread::sleep(std::time::Duration::from_millis(110));
        self.seq += 1;
        let preview = self.response(request.clone());
        assert!(preview.commit.is_none() && preview.candidates.is_none());
        assert_eq!(preview.event_seq, self.seq);
        let marked = preview.preedit.as_ref().unwrap();
        assert_eq!(reading(marked), before);
        assert_eq!(marked.cursor_utf16, utf16_len(&surface(marked)));
        assert_eq!(self.response(request.clone()), preview);
        self.acknowledge(true);
        assert_eq!(self.response(request), preview);
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn live_conversion_leaves_older_and_protected_clients_in_composition() {
    let dir = tempfile::tempdir().unwrap();
    let (mut editor, _) = suggestions_editor(dir.path(), SUGGESTION_VERSION);
    editor.engine.configure(live_settings());
    editor.type_reading();
    assert_eq!(editor.suggestion().live_delay_ms, 0);
    editor.key("", SpecialKey::Enter);
    assert_eq!(editor.last.commit.as_ref().unwrap().value, "にほんご");
    let dir = tempfile::tempdir().unwrap();
    let (mut editor, _) = suggestions_editor(dir.path(), LIVE_VERSION);
    editor.engine.configure(live_settings());
    for privacy in [Privacy::Private, Privacy::Unknown] {
        editor.privacy = privacy;
        editor.type_reading();
        assert!(editor.last.candidates.is_none());
        editor.key("", SpecialKey::Enter);
        assert_eq!(editor.last.commit.as_ref().unwrap().value, "にほんご");
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn live_timer_cannot_replace_a_chosen_suggestion_or_a_newer_reading() {
    let dir = tempfile::tempdir().unwrap();
    let (mut editor, _) = suggestions_editor(dir.path(), LIVE_VERSION);
    editor.engine.configure(live_settings());
    editor.type_reading();
    let timer = editor.timer();
    editor.key("", SpecialKey::Tab);
    let suggestion = editor.suggestion();
    assert!(suggestion.suggestion_selected);
    assert_eq!(suggestion.live_delay_ms, 0);
    let chosen = suggestion.items[0].value.clone();
    std::thread::sleep(std::time::Duration::from_millis(110));
    let response = editor.engine.handle(editor.id, timer).unwrap().unwrap();
    assert!(matches!(
        response.body,
        Some(response::Body::Candidates(CandidateUpdate {
            candidates: None,
            ..
        }))
    ));
    editor.key("", SpecialKey::Enter);
    assert_eq!(editor.last.commit.as_ref().unwrap().value, chosen);
    editor.type_reading();
    let timer = editor.timer();
    editor.key("a", SpecialKey::None);
    std::thread::sleep(std::time::Duration::from_millis(110));
    let response = editor.engine.handle(editor.id, timer).unwrap().unwrap();
    assert!(matches!(
        response.body,
        Some(response::Body::Candidates(CandidateUpdate {
            candidates: None,
            ..
        }))
    ));
    editor.engine.configure(Default::default());
    let timer = editor.timer();
    let response = editor.engine.handle(editor.id, timer).unwrap().unwrap();
    assert!(matches!(
        response.body,
        Some(response::Body::Candidates(CandidateUpdate {
            candidates: None,
            ..
        }))
    ));
    editor.key("", SpecialKey::Enter);
    assert_eq!(editor.last.commit.as_ref().unwrap().value, "にほんごあ");
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn live_preview_shares_the_explicit_preference_and_preserves_romaji() {
    let dir = tempfile::tempdir().unwrap();
    let (mut editor, learning) = suggestions_editor(dir.path(), LIVE_VERSION);
    editor.convert();
    let chosen = editor.choose_third();
    editor.acknowledge(true);
    learning.flush_with_timeout(PATIENT).unwrap();
    drop(editor);
    let mut editor = Editor::with_version(learning, LIVE_VERSION);
    editor.engine.configure(live_settings());
    for ch in "kousei".chars() {
        editor.key(&ch.to_string(), SpecialKey::None);
    }
    editor.preview();
    assert_eq!(surface(editor.last.preedit.as_ref().unwrap()), chosen);
    editor.key("", SpecialKey::Space);
    assert_eq!(surface(editor.last.preedit.as_ref().unwrap()), chosen);
    assert_eq!(editor.last.candidates.as_ref().unwrap().selected, 0);
    editor.key("", SpecialKey::Enter);
    editor.type_reading();
    editor.preview();
    editor.key_event(frontend::function_key(10, 0).unwrap());
    assert!(editor.last.commit.is_none());
    assert_eq!(surface(editor.last.preedit.as_ref().unwrap()), "nihongo");
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn live_commit_keys_preserve_the_spelling_and_use_the_applied_punctuation() {
    use kanade_engine::config::Config;
    use kanade_session::{NumpadCharacterForm, PunctuationMethod};

    let dir = tempfile::tempdir().unwrap();
    let (mut editor, learning) = suggestions_editor(dir.path(), LIVE_VERSION);
    for (text, modifiers, punctuation, suffix) in [
        (".", 0, PunctuationMethod::ToutenKuten, "。"),
        ("", MOD_CONTROL, PunctuationMethod::ToutenKuten, ""),
        (",", 0, PunctuationMethod::CommaPeriod, "，"),
        ("?", MOD_SHIFT, PunctuationMethod::CommaPeriod, "？"),
        ("!", MOD_SHIFT, PunctuationMethod::ToutenPeriod, "！"),
    ] {
        editor.engine.configure(Config {
            punctuation_commit: !text.is_empty(),
            punctuation_method: punctuation,
            ..live_settings()
        });
        editor.type_reading();
        editor.preview();
        let shown = surface(editor.last.preedit.as_ref().unwrap());
        assert_eq!(shown, "日本語");
        let mut key = Key {
            text: text.into(),
            modifiers,
            ..Default::default()
        };
        if text.is_empty() {
            key.special = SpecialKey::Enter as i32;
        }
        editor.key_event(key.clone());
        assert!(editor.last.consumed && editor.last.preedit.as_ref().unwrap().segments.is_empty());
        assert_eq!(
            editor.last.commit.as_ref().unwrap().value,
            format!("{shown}{suffix}")
        );
        if !text.is_empty() {
            // ライブ変換を経由しない同じキーの表記と一致する。
            editor.key_event(key);
            assert_eq!(editor.last.commit.as_ref().unwrap().value, suffix);
        }
    }
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(0));

    for (keypad, expected) in [(false, "にほんご。"), (true, "にほんご．")] {
        editor.engine.configure(Config {
            punctuation_commit: keypad,
            numpad_character_form: NumpadCharacterForm::FullWidth,
            ..live_settings()
        });
        editor.type_reading();
        editor.preview();
        let mut key = Key {
            text: ".".into(),
            ..Default::default()
        };
        if keypad {
            key.keypad = KeypadFallback::AsText as i32;
        }
        editor.key_event(key);
        assert!(editor.last.commit.is_none());
        assert_eq!(surface(editor.last.preedit.as_ref().unwrap()), expected);
        editor.key("", SpecialKey::Enter);
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn live_preview_edits_the_same_reading_and_submits_on_enter() {
    let dir = tempfile::tempdir().unwrap();
    let (mut editor, learning) = suggestions_editor(dir.path(), LIVE_VERSION);
    editor.engine.configure(live_settings());
    editor.type_reading();
    editor.preview();
    assert_eq!(surface(editor.last.preedit.as_ref().unwrap()), "日本語");
    editor.key("n", SpecialKey::None);
    assert!(editor.last.commit.is_none());
    assert!(
        editor
            .last
            .candidates
            .as_ref()
            .is_none_or(|p| p.live_delay_ms == 0)
    );
    for ch in "yuuryoku".chars() {
        editor.key(&ch.to_string(), SpecialKey::None);
        assert!(editor.last.commit.is_none());
    }
    editor.preview();
    let marked = editor.last.preedit.as_ref().unwrap();
    assert_eq!(marked.segments.len(), 1); // Whole reading until the first clause movement.
    assert_eq!(reading(marked), "にほんごにゅうりょく");
    let displayed = surface(marked);
    editor.key("", SpecialKey::Enter);
    assert_eq!(editor.last.commit.as_ref().unwrap().value, displayed);
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(0));
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn live_preview_does_not_steal_editing_or_number_keys_without_suggestions() {
    let dir = tempfile::tempdir().unwrap();
    let (mut editor, _) = suggestions_editor(dir.path(), LIVE_VERSION);
    editor.engine.configure(kanade_engine::config::Config {
        use_history_suggest: false,
        use_dictionary_suggest: false,
        ..live_settings()
    });
    for (special, text, expected) in [
        (SpecialKey::Backspace, "", "にほん"),
        (SpecialKey::Escape, "", "にほんご"),
        (SpecialKey::None, "2", "にほんご２"),
        (SpecialKey::Left, "", "にほんご"),
    ] {
        editor.type_reading();
        assert!(editor.last.candidates.as_ref().unwrap().items.is_empty());
        editor.preview();
        editor.key(text, special);
        assert!(editor.last.commit.is_none());
        let marked = editor.last.preedit.as_ref().unwrap();
        assert_eq!(surface(marked), expected);
        if special == SpecialKey::Left {
            assert_eq!(marked.cursor_utf16, 3);
        }
        editor.key("", SpecialKey::Escape);
    }
    editor.type_reading();
    editor.preview();
    editor.key("", SpecialKey::Space);
    assert!(!editor.last.candidates.as_ref().unwrap().items.is_empty());
    assert!(editor.last.commit.is_none());
    let selected = editor.last.candidates.as_ref().unwrap().items[1]
        .value
        .clone();
    editor.key("2", SpecialKey::None);
    assert_eq!(editor.last.commit.as_ref().unwrap().value, selected);
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn composing_suggestions_navigate_without_replacing_the_reading_or_stealing_conversion() {
    let dir = tempfile::tempdir().unwrap();
    let (mut editor, learning) = suggestions_editor(dir.path(), SUGGESTION_VERSION);
    editor.type_reading();
    let shown = editor.last.preedit.clone();
    let page = editor.suggestion().clone();
    assert!(!page.suggestion_selected);
    assert_eq!(page.items.len(), 3);
    editor.key_event(Key {
        special: SpecialKey::Tab as i32,
        modifiers: MOD_SHIFT,
        ..Default::default()
    });
    assert_eq!(editor.suggestion().selected as usize, page.items.len() - 1);
    editor.key("", SpecialKey::Down);
    assert!(editor.suggestion().suggestion_selected);
    assert_eq!(editor.suggestion().selected, 0);
    editor.key("", SpecialKey::Tab);
    assert_eq!(editor.suggestion().selected, 1);
    editor.key("", SpecialKey::Up);
    assert_eq!(editor.suggestion().selected, 0);
    assert_eq!(editor.last.preedit, shown);
    editor.key("", SpecialKey::Escape);
    assert!(editor.last.candidates.is_none());
    assert_eq!(editor.last.preedit, shown);
    editor.key("", SpecialKey::Enter);
    assert_eq!(editor.last.commit.as_ref().unwrap().value, "にほんご");
    editor.type_reading();
    assert!(!editor.suggestion().suggestion_selected);
    editor.key_event(Key {
        text: "q".into(),
        modifiers: MOD_META,
        ..Default::default()
    });
    assert!(!editor.last.consumed);
    assert!(editor.last.candidates.is_none());
    assert_eq!(editor.last.preedit, shown);
    editor.key("", SpecialKey::Enter);
    editor.type_reading();
    assert!(!editor.suggestion().suggestion_selected);
    editor.key("", SpecialKey::Enter);
    assert_eq!(editor.last.commit.as_ref().unwrap().value, "にほんご");
    editor.type_reading();
    editor.key("", SpecialKey::Tab);
    editor.key("2", SpecialKey::None);
    assert!(editor.last.commit.is_none());
    assert!(surface(editor.last.preedit.as_ref().unwrap()).ends_with(['2', '２']));
    editor.key("", SpecialKey::Space);
    let converted = editor
        .last
        .candidates
        .as_ref()
        .expect("ordinary conversion");
    assert!(!converted.suggestion);
    assert_eq!(converted.items[0].number, 1);
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(0));
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn composing_suggestions_commit_by_keyboard_or_click_and_learn_only_after_ack() {
    for (click, applied) in [(false, true), (true, true), (true, false)] {
        let dir = tempfile::tempdir().unwrap();
        let (mut editor, learning) = suggestions_editor(dir.path(), SUGGESTION_VERSION);
        editor.type_reading();
        let stale = editor.suggestion().items[0].handle.unwrap();
        let choice = editor.suggestion().items[0].clone();
        if click {
            let select = editor.selection_request(stale, false);
            editor.seq += 1;
            editor.response(select);
            assert!(editor.suggestion().suggestion_selected);
            editor.acknowledge(true);
        } else {
            editor.key("", SpecialKey::Tab);
        }
        let stale = editor.selection_request(stale, true);
        assert_eq!(
            editor.engine.handle(editor.id, stale),
            Err(failure::Code::Stale)
        );
        let submit = if click {
            editor.selection_request(editor.suggestion().items[0].handle.unwrap(), true)
        } else {
            Request {
                body: Some(request::Body::Key(KeyRequest {
                    revision: Some(editor.revision),
                    event_seq: editor.seq + 1,
                    key: Some(Key {
                        special: SpecialKey::Enter as i32,
                        ..Default::default()
                    }),
                    context: Some(Context {
                        privacy: Privacy::Normal as i32,
                        app: editor.app.clone(),
                        ..Default::default()
                    }),
                    passed_through: false,
                })),
            }
        };
        editor.seq += 1;
        let reply = editor.response(submit.clone());
        assert_eq!(reply.commit.as_ref().unwrap().value, choice.value);
        assert_eq!(editor.response(submit), reply);
        learning.flush_with_timeout(PATIENT).unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(0));
        let ack = Request {
            body: Some(request::Body::Ack(Ack {
                revision: Some(editor.revision),
                event_seq: editor.seq,
                applied,
            })),
        };
        if applied {
            assert_eq!(editor.engine.handle(editor.id, ack.clone()), Ok(None));
            assert_eq!(editor.engine.handle(editor.id, ack), Ok(None));
        } else {
            assert_eq!(
                editor.engine.handle(editor.id, ack),
                Err(failure::Code::Unavailable)
            );
        }
        learning.flush_with_timeout(PATIENT).unwrap();
        assert_eq!(
            learning.read(|s| s.records().map(|r| r.selection_count).sum::<u32>()),
            Some(u32::from(applied))
        );
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn composing_suggestions_respect_versions_privacy_source_changes_and_separate_size() {
    for (version, privacy) in [
        (1, Privacy::Normal),
        (2, Privacy::Normal),
        (3, Privacy::Normal),
        (SUGGESTION_VERSION, Privacy::Private),
        (SUGGESTION_VERSION, Privacy::Unknown),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut editor, _) = suggestions_editor(dir.path(), version);
        editor.privacy = privacy;
        editor.type_reading();
        assert!(editor.last.candidates.is_none());
        editor.key("", SpecialKey::Space);
        assert!(!editor.last.candidates.as_ref().unwrap().suggestion);
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut editor, _) = suggestions_editor(dir.path(), SUGGESTION_VERSION);
    let config = kanade_engine::config::Config {
        suggestions_size: 1,
        page_size: 9,
        ..Default::default()
    };
    editor.engine.configure(config.clone());
    // A change of anything else leaves the displayed suggestions alone.
    editor.type_reading();
    let suggested = editor.suggestion().items[0].value.clone();
    let config = kanade_engine::config::Config {
        punctuation_method: kanade_session::PunctuationMethod::CommaPeriod,
        ..config
    };
    assert_eq!(
        editor.engine.configure(config.clone()),
        kanade_engine::InputChange::Applied
    );
    editor.key("", SpecialKey::Tab);
    assert_eq!(editor.suggestion().highlighted_row(), Some(0));
    editor.key("", SpecialKey::Enter);
    assert_eq!(editor.last.commit.as_ref().unwrap().value, suggested);
    // Those of a source that was switched off can no longer be chosen.
    editor.type_reading();
    assert_eq!(editor.suggestion().items.len(), 1);
    let handle = editor.suggestion().items[0].handle.unwrap();
    assert_eq!(
        editor.engine.configure(kanade_engine::config::Config {
            use_history_suggest: false,
            use_dictionary_suggest: false,
            ..config
        }),
        kanade_engine::InputChange::Applied
    );
    let click = editor.selection_request(handle, true);
    editor.seq += 1;
    let closed = editor.response(click);
    assert!(closed.consumed && closed.commit.is_none() && closed.candidates.is_none());
    editor.acknowledge(true);
    editor.key("", SpecialKey::Enter);
    assert!(editor.last.commit.is_some());
    editor.type_reading();
    assert!(editor.last.candidates.is_none());
    editor.key("", SpecialKey::Space);
    assert!(editor.last.candidates.as_ref().unwrap().items.len() > 1);
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn password_and_excluded_contexts_invalidate_a_visible_suggestion_handle() {
    for password in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut editor, learning) = suggestions_editor(dir.path(), SUGGESTION_VERSION);
        editor.type_reading();
        let handle = editor.suggestion().items[0].handle.unwrap();
        if password {
            let request = Request {
                body: Some(request::Body::Key(KeyRequest {
                    revision: Some(editor.revision),
                    event_seq: editor.seq + 1,
                    key: Some(Key {
                        text: "a".into(),
                        ..Default::default()
                    }),
                    context: Some(Context {
                        privacy: Privacy::Password as i32,
                        app: editor.app.clone(),
                        ..Default::default()
                    }),
                    passed_through: false,
                })),
            };
            assert_eq!(
                editor.engine.handle(editor.id, request),
                Err(failure::Code::Privacy)
            );
        } else {
            editor.engine.configure(kanade_engine::config::Config {
                learning_excluded_apps: vec![editor.app.clone()],
                ..Default::default()
            });
        }
        let click = editor.selection_request(handle, true);
        if password {
            assert_eq!(
                editor.engine.handle(editor.id, click),
                Err(failure::Code::Stale)
            );
        } else {
            let closed = editor.response(click);
            assert!(closed.commit.is_none() && closed.candidates.is_none());
        }
        learning.flush_with_timeout(PATIENT).unwrap();
        assert_eq!(learning.read(|s| s.records().count()), Some(0));
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn keypad_digits_during_suggestions_and_conversion_keep_their_physical_meaning() {
    use kanade_engine::{InputChange, config::Config};
    use kanade_session::{NumpadCharacterForm as Numpad, SpaceCharacterForm};

    let dir = tempfile::tempdir().unwrap();
    let (mut editor, learning) = suggestions_editor(dir.path(), SUGGESTION_VERSION);
    // The default Windows keypad belongs to the host. Observing it must keep
    // the displayed reading and its highlighted suggestion intact.
    editor.type_reading();
    editor.key("", SpecialKey::Tab);
    let before = editor.last.preedit.clone();
    let highlighted = editor.suggestion().items[0].value.clone();
    editor.key_event(Key {
        text: "2".into(),
        keypad: KeypadFallback::ToApplication as i32,
        ..Default::default()
    });
    assert!(!editor.last.consumed && editor.last.commit.is_none());
    assert_eq!(editor.last.preedit, before);
    assert!(editor.suggestion().suggestion_selected);
    assert_eq!(editor.suggestion().items[0].value, highlighted);
    editor.key("", SpecialKey::Escape);
    editor.key("", SpecialKey::Enter);
    for (form, digit) in [
        (Numpad::HalfWidth, "2"),
        (Numpad::FullWidth, "２"),
        (Numpad::InputMode, "２"),
        (Numpad::DirectInput, "2"),
    ] {
        let configured = editor.engine.configure(Config {
            numpad_character_form: form,
            space_character_form: SpaceCharacterForm::FullWidth,
            suggestions_size: 2,
            ..Config::default()
        });
        assert_eq!(configured, InputChange::Applied);
        editor.key("", SpecialKey::Space);
        assert_eq!(editor.last.commit.as_ref().unwrap().value, "\u{3000}");
        for physical in [false, true] {
            editor.type_reading();
            assert_eq!(editor.suggestion().items.len(), 2);
            editor.key("", SpecialKey::Tab);
            assert!(editor.suggestion().suggestion_selected);
            let reading = surface(editor.last.preedit.as_ref().unwrap());
            let mut key = Key {
                text: "2".into(),
                ..Default::default()
            };
            if physical {
                key.keypad = KeypadFallback::ToApplication as i32;
            }
            editor.key_event(key);
            if physical && form == Numpad::DirectInput {
                assert_eq!(
                    editor.last.commit.as_ref().unwrap().value,
                    format!("{reading}2")
                );
                assert!(
                    editor
                        .last
                        .preedit
                        .as_ref()
                        .is_none_or(|p| p.segments.is_empty())
                );
            } else {
                assert!(editor.last.commit.is_none());
                let text = surface(editor.last.preedit.as_ref().unwrap());
                if physical {
                    assert_eq!(text, format!("{reading}{digit}"));
                } else {
                    assert!(text == format!("{reading}２") || text == format!("{reading}2"));
                }
                editor.key("", SpecialKey::Enter);
                assert_eq!(editor.last.commit.as_ref().unwrap().value, text);
            }
        }
    }
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|s| s.records().count()), Some(0));

    // The same two physical keys take different paths on a numbered conversion page.
    editor.type_reading();
    editor.key("", SpecialKey::Space);
    let page = editor.last.candidates.as_ref().unwrap();
    assert!(!page.suggestion);
    let second = page.items[1].value.clone();
    editor.key("2", SpecialKey::None);
    assert_eq!(editor.last.commit.as_ref().unwrap().value, second);
    editor.type_reading();
    editor.key("", SpecialKey::Space);
    let displayed = surface(editor.last.preedit.as_ref().unwrap());
    editor.key_event(Key {
        text: "2".into(),
        keypad: KeypadFallback::ToApplication as i32,
        ..Default::default()
    });
    assert_eq!(
        editor.last.commit.as_ref().unwrap().value,
        format!("{displayed}2")
    );
}
