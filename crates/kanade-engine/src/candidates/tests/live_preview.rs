// SPDX-License-Identifier: MIT
//! Real key, poll and ACK handling with ready-made synthetic worker responses.
use super::*;
use kanade_learn::{Correction, Store};
use kanade_session::{Error, Result};

/// How long a test waits for the learning thread when it is not about that
/// wait. Beside many other writers a synced write can outlast the five
/// seconds of a request.
const PATIENT: std::time::Duration = std::time::Duration::from_secs(60);

const APP: &str = "com.example.Editor";

#[derive(Default)]
pub(super) struct LiveBackend {
    next: Option<Snapshot>,
    selected: Option<Snapshot>,
    reading: String,
    submits: usize,
    cancels: usize,
    undos: usize,
}

impl ConversionEngine for LiveBackend {
    fn create_session(&mut self) -> Result<SessionId> {
        Ok(SessionId::scripted(1))
    }
    fn delete_session(&mut self, _: SessionId) -> Result<()> {
        Ok(())
    }
    fn set_privacy(&mut self, _: Privacy) -> Result<()> {
        Ok(())
    }
    fn key(&mut self, _: SessionId, key: &Key, _: &str) -> Result<Snapshot> {
        match key.special() {
            SpecialKey::Space => return self.next.take().ok_or(Error::Protocol),
            SpecialKey::Escape => self.cancels += 1,
            SpecialKey::None => self.reading.push_str(&key.text),
            _ => return Err(Error::Protocol),
        }
        let mut snapshot = conversion(&[(&self.reading, &self.reading)], &[]);
        snapshot.consumed = true;
        snapshot.converting = false;
        Ok(snapshot)
    }
    fn select(&mut self, _: SessionId, value: &str) -> Result<Snapshot> {
        let snapshot = self.selected.as_mut().ok_or(Error::StaleCandidate)?;
        let segment = &mut snapshot.preedit.segments[snapshot.focused_segment];
        segment.value = value.into();
        segment.value_utf16 = utf16_len(value);
        Ok(snapshot.clone())
    }
    fn submit(&mut self, _: SessionId) -> Result<Snapshot> {
        self.submits += 1;
        let selected = self.selected.take().ok_or(Error::Protocol)?;
        Ok(Snapshot {
            consumed: true,
            undo_backend_commit: true,
            commit: Some(Commit {
                value: surface(&selected.preedit),
                reading: reading(&selected.preedit),
                ..Default::default()
            }),
            ..Default::default()
        })
    }
    fn delete_candidate_history(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
        Err(Error::StaleCandidate)
    }
    fn reset(&mut self, _: SessionId) -> Result<()> {
        self.reading.clear();
        Ok(())
    }
    fn undo_learning(&mut self, _: SessionId) -> Result<()> {
        self.undos += 1;
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
    fn add_history(&mut self, _: &str, _: &str) -> Result<()> {
        Err(Error::Protocol)
    }
}

struct LiveEditor {
    engine: Engine<LiveBackend>,
    connection: u64,
    _dir: tempfile::TempDir,
}

impl LiveEditor {
    fn new(terms: &[(&str, &str, bool)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::default();
        for &(reading, value, vocabulary) in terms {
            store
                .apply(
                    Correction {
                        reading: reading.into(),
                        accepted: value.into(),
                        rejected: None,
                        evidence: Evidence::Strong,
                    },
                    0,
                    vocabulary,
                )
                .unwrap();
        }
        let learning = LearningService::with_store(
            store,
            dir.path().join("learning.json"),
            dir.path().join("absent.hsd"),
        )
        .unwrap();
        let mut engine = Engine::new(LiveBackend::default(), Some(learning));
        engine.configure(config::Config {
            live_conversion: true,
            live_delay_ms: 0,
            ..Default::default()
        });
        let connection = engine.open(&Hello::for_input()).unwrap().connection;
        Self {
            engine,
            connection,
            _dir: dir,
        }
    }

    fn session(&self) -> &Session {
        &self.engine.sessions[&self.connection]
    }

    fn send(&mut self, request: Request) -> KeyReply {
        let response = self
            .engine
            .handle(self.connection, request)
            .unwrap()
            .unwrap();
        let Some(response::Body::Key(reply)) = response.body else {
            panic!("missing key reply")
        };
        self.engine
            .handle(
                self.connection,
                Request {
                    body: Some(request::Body::Ack(Ack {
                        revision: reply.revision,
                        event_seq: reply.event_seq,
                        applied: true,
                    })),
                },
            )
            .unwrap();
        reply
    }

    fn press(&mut self, text: &str, special: SpecialKey) -> KeyReply {
        self.send(self.key_request(Key {
            text: text.into(),
            special: special as i32,
            ..Default::default()
        }))
    }

    fn key_request(&self, key: Key) -> Request {
        Request {
            body: Some(request::Body::Key(KeyRequest {
                revision: Some(self.session().revision),
                event_seq: self.session().last_seq() + 1,
                key: Some(key),
                context: Some(Context {
                    privacy: Privacy::Normal as i32,
                    app: APP.into(),
                    ..Default::default()
                }),
                passed_through: false,
            })),
        }
    }

    fn compose(&mut self, mut snapshot: Snapshot) -> KeyReply {
        let reply = self.press(&reading(&snapshot.preedit), SpecialKey::None);
        snapshot.consumed = true;
        self.engine.backend.selected = Some(snapshot.clone());
        self.engine.backend.next = Some(snapshot);
        reply
    }

    fn arm(&mut self, snapshot: Snapshot) -> Request {
        let reply = self.compose(snapshot);
        Request {
            body: Some(request::Body::Poll(CandidatePoll {
                revision: reply.revision,
                candidate_revision: reply.candidates.unwrap().candidate_revision,
                preview_event_seq: Some(reply.event_seq + 1),
            })),
        }
    }

    fn preview(&mut self, snapshot: Snapshot) -> String {
        let request = self.arm(snapshot);
        let reply = self.send(request);
        assert!(reply.commit.is_none() && reply.candidates.is_none());
        assert!(self.session().choices.is_empty());
        // An eager build followed by clear() keeps the full allocation alive.
        assert_eq!(self.session().choices.capacity(), 0);
        surface(reply.preedit.as_ref().unwrap())
    }

    fn publish(&self, reading: &str, value: &str) {
        let learning = self.engine.learning.as_ref().unwrap();
        assert!(learning.learned(
            1,
            vec![],
            vec![Word {
                reading: reading.into(),
                value: value.into(),
            }],
            0
        ));
        learning.flush_with_timeout(PATIENT).unwrap();
    }
}

fn many_candidates(count: usize) -> Snapshot {
    let values: Vec<_> = (0..count).map(|i| format!("候補{i}")).collect();
    conversion(
        &[("こうせい", &values[0])],
        &values.iter().map(String::as_str).collect::<Vec<_>>(),
    )
}

#[test]
fn live_keys_keep_the_candidate_buffer_when_preserving_or_opening_the_preview() {
    let mut editor = LiveEditor::new(&[]);
    let shown = editor.preview(many_candidates(128));
    let buffer = editor.session().snapshot.candidates.as_ptr();
    let mut shortcut = editor.key_request(Key {
        text: "s".into(),
        modifiers: MOD_CONTROL,
        ..Default::default()
    });
    let Some(request::Body::Key(key)) = &mut shortcut.body else {
        unreachable!()
    };
    key.passed_through = true;
    let passed = editor.send(shortcut);
    assert!(!passed.consumed && passed.candidates.is_none());
    assert_eq!(surface(passed.preedit.as_ref().unwrap()), shown);
    assert_eq!(editor.session().snapshot.candidates.as_ptr(), buffer);
    let page = editor.press("", SpecialKey::PageDown);
    assert!(page.consumed && page.candidates.is_none());
    assert_eq!(editor.session().snapshot.candidates.as_ptr(), buffer);

    let open = editor.key_request(Key {
        special: SpecialKey::Space as i32,
        ..Default::default()
    });
    let reply = editor.send(open.clone());
    assert_eq!(editor.send(open), reply);
    let page = reply.candidates.unwrap();
    assert_eq!(page.items[0].value, shown);
    assert_eq!(page.selected, 0);
    assert_eq!(editor.session().snapshot.candidates.as_ptr(), buffer);
}

#[test]
fn paging_keeps_the_live_preview_until_henkan_opens_the_list() {
    let mut editor = LiveEditor::new(&[]);
    let shown = editor.preview(many_candidates(12));
    for key in [SpecialKey::PageUp, SpecialKey::PageDown] {
        let reply = editor.press("", key);
        assert!(reply.consumed && reply.commit.is_none() && reply.candidates.is_none());
        assert_eq!(surface(reply.preedit.as_ref().unwrap()), shown);
    }
    let page = editor.press("", SpecialKey::Henkan).candidates.unwrap();
    assert_eq!(page.items[0].value, shown);
    assert_eq!(page.selected, 0);
    assert_eq!(editor.engine.backend.cancels, 0);
}

#[test]
fn paging_after_an_app_change_discards_the_previous_live_spelling() {
    let mut editor = LiveEditor::new(&[]);
    editor.preview(many_candidates(12));
    editor
        .engine
        .sessions
        .get_mut(&editor.connection)
        .unwrap()
        .app = "com.example.Other".into();
    let reply = editor.press("", SpecialKey::PageDown);
    assert!(reply.consumed && reply.commit.is_none() && reply.candidates.is_none());
    assert_eq!(surface(reply.preedit.as_ref().unwrap()), "こうせい");
    assert_eq!(editor.engine.backend.cancels, 1);
}

#[test]
fn spoken_amounts_are_selectable_without_a_model_and_commit_once() {
    for (reading, shown, kanji, digits) in [
        ("ごひゃくえん", "御百円", "五百円", "500円"),
        ("さんぜんえん", "産前円", "三千円", "3000円"),
        ("ごひゃくにん", "御百人", "五百人", "500人"),
        ("ごひゃっこ", "御百個", "五百個", "500個"),
        (
            "いちまんにせんえん",
            "一万にせん円",
            "一万二千円",
            "12000円",
        ),
    ] {
        let mut editor = LiveEditor::new(&[]);
        editor.compose(conversion(&[(reading, shown)], &[shown, reading]));
        let reply = editor.press("", SpecialKey::Space);
        let page = reply.candidates.unwrap();
        assert_eq!(surface(reply.preedit.as_ref().unwrap()), kanji);
        assert_eq!(page.selected, 0);
        assert_eq!(page.items[0].value, kanji);
        assert_eq!(page.items[1].value, digits);
        assert!(!page.items[0].ai_recommended);
        assert_eq!(page.items[2].value, shown);
        let commit = editor.press("2", SpecialKey::None).commit.unwrap();
        assert_eq!(commit.value, digits);
        assert_eq!(commit.reading, reading);
        assert!(commit.synthetic && commit.transient);
        let retry = editor
            .session()
            .last_event
            .as_ref()
            .unwrap()
            .request
            .clone();
        assert_eq!(editor.send(retry).commit, Some(commit));
        assert_eq!(editor.engine.backend.submits, 0);
    }
}

#[test]
fn numbers_keep_ordinary_words_and_existing_candidates() {
    for (reading, shown) in [
        ("にじゅう", "二重"),
        ("いちご", "苺"),
        ("ごご", "午後"),
        ("ごひゃく", "御百"),
        ("せん", "線"),
    ] {
        let mut editor = LiveEditor::new(&[]);
        editor.compose(conversion(&[(reading, shown)], &[shown, reading]));
        let reply = editor.press("", SpecialKey::Space);
        assert_eq!(surface(reply.preedit.as_ref().unwrap()), shown);
        let page = reply.candidates.unwrap();
        assert_eq!(page.items[0].value, shown);
        if reading == "ごひゃく" {
            assert_eq!(page.items[1].value, "五百");
            assert_eq!(page.items[2].value, "500");
        }
    }
    let mut editor = LiveEditor::new(&[]);
    editor.compose(conversion(
        &[("さんびゃくえん", "三百円")],
        &["三百円", "参百円"],
    ));
    let reply = editor.press("", SpecialKey::Space);
    let page = reply.candidates.unwrap();
    assert_eq!(page.items[0].source, CandidateSource::Mozc as i32);
    assert_eq!(page.items[1].value, "300円");
    assert_eq!(page.items.iter().filter(|c| c.value == "三百円").count(), 1);
}

#[test]
fn a_separate_counter_survives_without_learning_and_explicit_preferences_win() {
    for learning in [false, true] {
        let mut editor = LiveEditor::new(&[("ごひゃく", "ご百", false)]);
        editor.engine.configure(config::Config {
            learning,
            ..Default::default()
        });
        let mut snapshot = conversion(&[("ごひゃく", "御百"), ("えん", "円")], &["御百", "ご百"]);
        snapshot.focused_segment = 0;
        snapshot.preedit.segments[0].focused = true;
        snapshot.preedit.segments[1].focused = false;
        editor.compose(snapshot);
        let reply = editor.press("", SpecialKey::Space);
        let page = reply.candidates.unwrap();
        let expected = if learning { "ご百" } else { "五百" };
        assert_eq!(page.items[0].value, expected);
        assert_eq!(page.selected, 0);
        assert_eq!(
            surface(reply.preedit.as_ref().unwrap()),
            format!("{expected}円")
        );
        let digits = page.items.iter().find(|item| item.value == "500").unwrap();
        assert_eq!(digits.source(), CandidateSource::Numeral);
        let selected = editor.press(&digits.number.to_string(), SpecialKey::None);
        assert!(selected.commit.is_none());
        assert_eq!(surface(selected.preedit.as_ref().unwrap()), "500円");
        let commit = editor.press("", SpecialKey::Enter).commit.unwrap();
        assert_eq!(commit.value, "500円");
        assert_eq!(commit.reading, "ごひゃくえん");
    }
}

#[test]
fn choosing_a_segment_from_a_whole_reading_preview_restores_the_conversion() {
    for click in [true, false] {
        let mut editor = LiveEditor::new(&[]);
        editor.engine.set_date(dates::Date::new(2028, 2, 29));
        editor.compose(conversion(
            &[("こんげつ", "今月"), ("まつ", "末")],
            &["末", "待つ"],
        ));
        editor.press("", SpecialKey::Space);
        let preview = editor.press("", SpecialKey::Down);
        assert_eq!(surface(preview.preedit.as_ref().unwrap()), "2028-02-29");
        let page = preview.candidates.unwrap();
        let item = page.items.iter().find(|item| item.value == "待つ").unwrap();
        let selected = if click {
            editor.send(Request {
                body: Some(request::Body::Select(SelectRequest {
                    revision: preview.revision,
                    event_seq: preview.event_seq + 1,
                    handle: item.handle,
                    submit: true,
                    privacy: Privacy::Normal as i32,
                })),
            })
        } else {
            editor.press(&item.number.to_string(), SpecialKey::None)
        };
        assert!(selected.commit.is_none());
        assert_eq!(editor.engine.backend.submits, 0);
        let preedit = selected.preedit.unwrap();
        assert_eq!(surface(&preedit), "今月待つ");
        assert!(preedit.segments[1].focused);
        assert_eq!(
            editor.press("", SpecialKey::Enter).commit.unwrap().value,
            "今月待つ"
        );
        assert_eq!(editor.engine.backend.submits, 1);
    }
}

#[test]
fn a_number_crossing_segments_can_return_to_the_original_conversion() {
    let mut editor = LiveEditor::new(&[]);
    let mut snapshot = conversion(
        &[("さんまん", "三万"), ("ごせんえん", "誤千円")],
        &["三万", "さんまん"],
    );
    snapshot.focused_segment = 0;
    snapshot.preedit.segments[0].focused = true;
    snapshot.preedit.segments[1].focused = false;
    editor.compose(snapshot);
    let preview = |reply: KeyReply| surface(reply.preedit.as_ref().unwrap());
    assert_eq!(preview(editor.press("", SpecialKey::Space)), "三万五千円");
    assert_eq!(preview(editor.press("", SpecialKey::Space)), "35000円");
    assert_eq!(preview(editor.press("", SpecialKey::Space)), "三万誤千円");
    assert_eq!(preview(editor.press("", SpecialKey::Up)), "35000円");
    let commit = editor.press("", SpecialKey::Enter).commit.unwrap();
    assert_eq!(commit.value, "35000円");
    assert_eq!(commit.reading, "さんまんごせんえん");
}

#[test]
fn live_preview_skips_the_list_and_freezes_even_an_empty_preference() {
    for count in [9, 128] {
        let mut editor = LiveEditor::new(&[]);
        let preview = editor.preview(many_candidates(count));
        editor.publish("こうせい", "候補2");
        let opened = editor.press("", SpecialKey::Space);
        let page = opened.candidates.unwrap();
        assert!(preview == "候補0" && page.items[0].value == preview);
        assert!(surface(opened.preedit.as_ref().unwrap()) == preview);
        assert_eq!(page.selected, 0);
        // この読みには絵文字辞書からも候補が入る。Mozc の順序を全件照合する。
        let choices = &editor.session().choices;
        assert_eq!(page.total as usize, choices.len());
        assert!(
            choices
                .iter()
                .filter(|c| c.source == CandidateSource::Mozc)
                .map(|c| c.value.as_str())
                .eq((0..count).map(|i| format!("候補{i}")))
        );
        assert!(!editor.session().automatic);
    }
}

#[test]
fn live_order_keeps_the_first_duplicate_and_only_ranks_ordinary_choices() {
    let mut editor = LiveEditor::new(&[
        ("こうせい", "公正", false),
        ("こうせい", "校正", true),
        ("こうせい", "更生", false),
        ("こうせい", "厚生", true),
    ]);
    let mut snapshot = conversion(
        &[("この", "この"), ("こうせい", "構成")],
        &["構成", "更生", "更生", "校正", "公正"],
    );
    snapshot.candidates[1].transliteration = true;
    let preview = editor.preview(snapshot);
    assert!(preview == "この校正");
    editor.publish("こうせい", "構成");
    editor.engine.configure(config::Config {
        page_size: 5,
        ..Default::default()
    });
    let opened = editor.press("", SpecialKey::Space);
    assert!(surface(opened.preedit.as_ref().unwrap()) == preview);
    let page = opened.candidates.unwrap();
    assert!(
        page.items
            .iter()
            .map(|c| c.value.as_str())
            .eq(["校正", "厚生", "更生", "公正", "構成"])
    );
    assert_eq!(page.items[0].source, CandidateSource::Mozc as i32);
    assert_eq!(page.items[1].source, CandidateSource::Learned as i32);
    assert!(editor.session().automatic && !editor.session().manual);
    assert!(editor.session().selection_intents.is_empty());
}

#[test]
fn live_emoji_replacement_is_ineligible_until_the_dictionary_is_disabled() {
    let mut editor = LiveEditor::new(&[("あかいはーと", "❤", false)]);
    let snapshot = conversion(&[("あかいはーと", "赤いハート")], &["赤いハート", "❤", "❤︎"]);
    assert!(editor.preview(snapshot) == "赤いハート");
    editor.engine.configure(config::Config {
        emoji_dictionary: false,
        ..Default::default()
    });
    let opened = editor.press("", SpecialKey::Space);
    assert!(surface(opened.preedit.as_ref().unwrap()) == "❤");
    assert!(opened.candidates.unwrap().items[0].value == "❤");
}

#[test]
fn live_space_uses_the_original_date_across_midnight() {
    let mut editor = LiveEditor::new(&[]);
    editor.engine.set_date(dates::Date::new(2028, 2, 29));
    assert!(editor.preview(conversion(&[("こんげつまつ", "今月末")], &["今月末"])) == "今月末");
    editor.engine.set_date(dates::Date::new(2028, 3, 1));
    let page = editor.press("", SpecialKey::Space).candidates.unwrap();
    assert!(page.items[1].value == "2028-02-29");
}

#[test]
fn live_enter_with_a_modifier_and_punctuation_submit_the_displayed_spelling_once() {
    for (text, special, modifiers, suffix) in [
        ("", SpecialKey::Enter, MOD_CONTROL, ""),
        ("", SpecialKey::Enter, MOD_SHIFT, ""),
        (".", SpecialKey::None, 0, "。"),
        (",", SpecialKey::None, 0, "、"),
        ("?", SpecialKey::None, MOD_SHIFT, "？"),
        ("！", SpecialKey::None, 0, "！"),
    ] {
        let mut editor = LiveEditor::new(&[("こうせい", "校正", false)]);
        editor.engine.settings.punctuation_commit = true;
        let shown = editor.preview(conversion(
            &[("この", "この"), ("こうせい", "構成")],
            &["構成", "校正"],
        ));
        assert_eq!(shown, "この校正");
        let request = editor.key_request(Key {
            text: text.into(),
            special: special as i32,
            modifiers,
            ..Default::default()
        });
        let reply = editor.send(request.clone());
        assert!(reply.consumed && reply.preedit.as_ref().unwrap().segments.is_empty());
        let commit = reply.commit.as_ref().unwrap();
        assert_eq!(commit.value, format!("{shown}{suffix}"));
        assert_eq!(commit.reading, format!("このこうせい{suffix}"));
        assert_eq!(editor.send(request), reply);
        assert_eq!(editor.engine.backend.submits, 1);
        assert_eq!(editor.engine.backend.cancels, 0);
    }
}

#[test]
fn live_punctuation_after_a_displayed_digit_stays_in_composition() {
    let mut editor = LiveEditor::new(&[]);
    editor.engine.settings.punctuation_commit = true;
    editor.preview(conversion(&[("だいさん", "第３")], &["第３"]));
    let reply = editor.press("。", SpecialKey::None);
    assert!(reply.commit.is_none());
    assert_eq!(surface(reply.preedit.as_ref().unwrap()), "だいさん。");
    assert_eq!(editor.engine.backend.submits, 0);
}

#[test]
fn rejected_live_punctuation_reverts_the_same_submission() {
    let mut editor = LiveEditor::new(&[]);
    editor.engine.settings.punctuation_commit = true;
    editor.preview(conversion(&[("かいぎ", "会議")], &["会議"]));
    let request = editor.key_request(Key {
        text: ".".into(),
        ..Default::default()
    });
    let id = editor.connection;
    let reply = editor.engine.handle(id, request.clone()).unwrap();
    assert_eq!(editor.engine.handle(id, request).unwrap(), reply);
    let pending = editor.session().pending.as_ref().unwrap();
    assert_eq!(pending.commit.as_ref().unwrap().value, "会議。");
    assert!(pending.automatic && pending.selections.is_empty());
    assert_eq!(editor.engine.backend.undos, 0);
    let ack = Request {
        body: Some(request::Body::Ack(Ack {
            revision: Some(pending.revision),
            event_seq: pending.seq,
            applied: false,
        })),
    };
    assert_eq!(editor.engine.handle(id, ack), Err(Code::Unavailable));
    assert_eq!(editor.engine.backend.submits, 1);
    assert_eq!(editor.engine.backend.undos, 1);
}

#[test]
fn live_enter_retries_submit_once_and_editing_restores_the_reading() {
    for enter in [true, false] {
        let mut editor = LiveEditor::new(&[("こうせい", "校正", false)]);
        let preview = editor.preview(conversion(&[("こうせい", "構成")], &["構成", "校正"]));
        if enter {
            let reply = editor.press("", SpecialKey::Enter);
            assert!(reply.commit.unwrap().value == preview);
            let retry = editor
                .session()
                .last_event
                .as_ref()
                .unwrap()
                .request
                .clone();
            assert!(editor.send(retry).commit.unwrap().value == preview);
            assert_eq!(editor.engine.backend.submits, 1);
        } else {
            let reply = editor.press("は", SpecialKey::None);
            assert!(reply.commit.is_none());
            assert!(surface(reply.preedit.as_ref().unwrap()) == "こうせいは");
            assert_eq!(editor.engine.backend.submits, 0);
            assert_eq!(editor.engine.backend.cancels, 1);
        }
    }
}

#[test]
#[ignore = "合成応答の仮表示と後続キーを release で計測する"]
fn benchmark_live_preview() {
    use std::hint::black_box;
    const RUNS: u32 = 500;
    let mut editor = LiveEditor::new(&[]);
    for count in [9, 128] {
        let snapshot = many_candidates(count);
        for case in ["preview", "edit", "open"] {
            let mut samples = Vec::new();
            for _ in 0..8 {
                let mut elapsed = std::time::Duration::ZERO;
                for _ in 0..RUNS {
                    let context = editor.session().revision.context + 1;
                    editor
                        .engine
                        .handle(
                            editor.connection,
                            Request {
                                body: Some(request::Body::Reset(Reset { context })),
                            },
                        )
                        .unwrap();
                    let poll = editor.arm(snapshot.clone());
                    let start = Instant::now();
                    black_box(editor.send(poll));
                    match case {
                        "edit" => {
                            black_box(editor.press("は", SpecialKey::None));
                        }
                        "open" => {
                            black_box(editor.press("", SpecialKey::Space));
                        }
                        _ => {}
                    }
                    elapsed += start.elapsed();
                }
                samples.push((elapsed / RUNS).as_nanos());
            }
            samples[1..].sort_unstable();
            println!("{case} {count} {} ns", samples[4]);
        }
    }
}
