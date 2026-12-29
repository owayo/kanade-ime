// SPDX-License-Identifier: MIT
//! Real key, poll and ACK handling with ready-made synthetic worker responses.
use super::*;
use kanade_learn::{Correction, Store};
use kanade_mozc::{Error, Result};

const APP: &str = "com.example.Editor";

#[derive(Default)]
pub(super) struct LiveBackend {
    next: Option<Snapshot>,
    selected: Option<Snapshot>,
    reading: String,
    submits: usize,
    cancels: usize,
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
        self.send(Request {
            body: Some(request::Body::Key(KeyRequest {
                revision: Some(self.session().revision),
                event_seq: self.session().last_seq() + 1,
                key: Some(Key {
                    text: text.into(),
                    special: special as i32,
                    ..Default::default()
                }),
                context: Some(Context {
                    privacy: Privacy::Normal as i32,
                    app: APP.into(),
                    ..Default::default()
                }),
                passed_through: false,
            })),
        })
    }

    fn arm(&mut self, mut snapshot: Snapshot) -> Request {
        let reply = self.press(&reading(&snapshot.preedit), SpecialKey::None);
        snapshot.consumed = true;
        self.engine.backend.selected = Some(snapshot.clone());
        self.engine.backend.next = Some(snapshot);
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
        learning.flush().unwrap();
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
