// SPDX-License-Identifier: MIT
//! When the saved input settings (the width of an idle space, punctuation and
//! symbols) are handed to the worker, and what frontends are told of them.
//! A scripted backend records every call; no worker is involved.
use kanade_engine::{Engine, InputChange, config::Config};
use kanade_ipc::*;
use kanade_session::{
    ConversionEngine, Error, FocusCandidate, InputSettings, PunctuationMethod, Result, SessionId,
    Snapshot, SpaceCharacterForm,
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

const APP: &str = "com.example.Editor";
const CANDIDATES: [&str; 3] = ["一", "二", "三"];

/// Every call the engine makes, in order.
type Calls = Arc<Mutex<Vec<String>>>;
#[derive(Default)]
struct Composition {
    reading: String,
    /// The candidate shown, once the reading was converted.
    chosen: Option<usize>,
}
/// Types as its input settings say, as far as these tests look: the marks
/// of `,` and `.`, and a Space with nothing composed.
#[derive(Default)]
struct Backend {
    calls: Calls,
    refuse_input: Arc<AtomicBool>,
    input: InputSettings,
    next: u64,
    sessions: HashMap<SessionId, Composition>,
}
impl Backend {
    fn log(&self, call: impl Into<String>) {
        self.calls.lock().unwrap().push(call.into());
    }
    fn shown(&self, id: SessionId) -> Snapshot {
        let composition = &self.sessions[&id];
        let value = match composition.chosen {
            Some(chosen) => CANDIDATES[chosen].to_owned(),
            None => composition.reading.clone(),
        };
        Snapshot {
            consumed: true,
            converting: composition.chosen.is_some(),
            selected: composition.chosen.unwrap_or(0),
            candidates: if composition.chosen.is_some() {
                CANDIDATES
                    .iter()
                    .map(|value| FocusCandidate {
                        value: (*value).into(),
                        reading: composition.reading.clone(),
                        annotation: String::new(),
                        transliteration: false,
                        history_deletable: false,
                    })
                    .collect()
            } else {
                vec![]
            },
            preedit: Preedit {
                cursor_utf16: utf16_len(&value),
                segments: if value.is_empty() {
                    vec![]
                } else {
                    vec![Segment {
                        reading: composition.reading.clone(),
                        value_utf16: utf16_len(&value),
                        focused: composition.chosen.is_some(),
                        value,
                    }]
                },
            },
            ..Default::default()
        }
    }
    fn commit(&mut self, id: SessionId) -> Snapshot {
        let shown = self.shown(id);
        let composition = std::mem::take(self.sessions.get_mut(&id).unwrap());
        let value = surface(&shown.preedit);
        Snapshot {
            consumed: !value.is_empty(),
            undo_backend_commit: !value.is_empty(),
            commit: (!value.is_empty()).then(|| Commit {
                reading: composition.reading,
                value,
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}
impl ConversionEngine for Backend {
    fn add_history(&mut self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    fn create_session(&mut self) -> Result<SessionId> {
        self.next += 1;
        let id = SessionId::scripted(self.next);
        self.sessions.insert(id, Composition::default());
        Ok(id)
    }
    fn delete_session(&mut self, id: SessionId) -> Result<()> {
        self.log("delete");
        self.sessions.remove(&id);
        Ok(())
    }
    fn set_privacy(&mut self, privacy: Privacy) -> Result<()> {
        self.log(format!("privacy:{privacy:?}"));
        Ok(())
    }
    fn set_input(&mut self, input: InputSettings) -> Result<()> {
        self.log(format!("input:{:?}/{:?}", input.space, input.punctuation));
        if self.refuse_input.load(Ordering::Relaxed) {
            return Err(Error::Protocol);
        }
        self.input = input;
        Ok(())
    }
    fn input(&self) -> InputSettings {
        self.input
    }
    fn key(&mut self, id: SessionId, key: &Key, preceding: &str) -> Result<Snapshot> {
        if !preceding.is_empty() {
            self.log("preceding");
        }
        self.log("key");
        let marks = self.input.punctuation.marks();
        let fullwidth = self.input.fullwidth_idle_space();
        let composition = self.sessions.get_mut(&id).ok_or(Error::Protocol)?;
        if key.special == SpecialKey::Enter as i32 {
            return Ok(self.commit(id));
        }
        if key.special == SpecialKey::Space as i32 {
            if !composition.reading.is_empty() {
                composition.chosen = Some(0);
                return Ok(self.shown(id));
            }
            // With nothing composed the worker types a fullwidth space, or
            // leaves a halfwidth one to the application.
            return Ok(Snapshot {
                consumed: fullwidth,
                commit: fullwidth.then(|| Commit {
                    value: "\u{3000}".into(),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        composition.reading.push_str(&match key.text.as_str() {
            "," => marks[0].to_string(),
            "." => marks[1].to_string(),
            text => text.to_owned(),
        });
        Ok(self.shown(id))
    }
    fn select(&mut self, id: SessionId, value: &str) -> Result<Snapshot> {
        self.log("select");
        let chosen = CANDIDATES.iter().position(|candidate| *candidate == value);
        self.sessions.get_mut(&id).ok_or(Error::Protocol)?.chosen =
            Some(chosen.ok_or(Error::StaleCandidate)?);
        Ok(self.shown(id))
    }
    fn delete_candidate_history(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
        Err(Error::StaleCandidate)
    }
    fn submit(&mut self, id: SessionId) -> Result<Snapshot> {
        self.log("submit");
        Ok(self.commit(id))
    }
    fn reset(&mut self, id: SessionId) -> Result<()> {
        self.log("reset");
        self.sessions.insert(id, Composition::default());
        Ok(())
    }
    fn undo_learning(&mut self, _: SessionId) -> Result<()> {
        self.log("undo");
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        self.log("sync");
        Ok(())
    }
}

/// One frontend and what it last heard from the engine.
struct Peer {
    connection: u64,
    revision: Revision,
    seq: u64,
    context: Context,
    /// Who owns an idle Space, as the last welcome or reply said.
    idle_space: bool,
}
struct Fixture {
    engine: Engine<Backend>,
    calls: Calls,
    refuse_input: Arc<AtomicBool>,
}
fn fixture() -> Fixture {
    let backend = Backend::default();
    let (calls, refuse_input) = (backend.calls.clone(), backend.refuse_input.clone());
    Fixture {
        engine: Engine::new(backend, None),
        calls,
        refuse_input,
    }
}
fn settings(space: SpaceCharacterForm, punctuation: PunctuationMethod) -> Config {
    Config {
        space_character_form: space,
        punctuation_method: punctuation,
        ..Default::default()
    }
}
const WIDE: SpaceCharacterForm = SpaceCharacterForm::FullWidth;
const NARROW: SpaceCharacterForm = SpaceCharacterForm::HalfWidth;
const JAPANESE: PunctuationMethod = PunctuationMethod::ToutenKuten;
const WESTERN: PunctuationMethod = PunctuationMethod::CommaPeriod;
impl Fixture {
    fn open(&mut self) -> Peer {
        let welcome = self.engine.open(&Hello::for_input()).unwrap();
        assert!(welcome.version >= LIVE_VERSION);
        Peer {
            connection: welcome.connection,
            revision: Revision {
                connection: welcome.connection,
                context: 1,
                composition: 0,
            },
            seq: 0,
            context: Context {
                privacy: Privacy::Normal as i32,
                app: APP.into(),
                ..Default::default()
            },
            idle_space: welcome.key_policy.unwrap().idle_space,
        }
    }
    /// Sends a key and returns its reply without acknowledging it.
    fn send(&mut self, peer: &mut Peer, key: Key, passed_through: bool) -> KeyReply {
        peer.seq += 1;
        let request = Request {
            body: Some(request::Body::Key(KeyRequest {
                revision: Some(peer.revision),
                event_seq: peer.seq,
                key: Some(key),
                context: Some(peer.context.clone()),
                passed_through,
            })),
        };
        let response = self.engine.handle(peer.connection, request).unwrap();
        let Some(response::Body::Key(reply)) = response.unwrap().body else {
            panic!("expected a key reply");
        };
        peer.revision = reply.revision.unwrap();
        peer.idle_space = reply.key_policy.unwrap().idle_space;
        reply
    }
    fn ack(
        &mut self,
        peer: &Peer,
        reply: &KeyReply,
        applied: bool,
    ) -> std::result::Result<Option<Response>, failure::Code> {
        let request = Request {
            body: Some(request::Body::Ack(Ack {
                revision: reply.revision,
                event_seq: reply.event_seq,
                applied,
            })),
        };
        self.engine.handle(peer.connection, request)
    }
    /// A key the document accepted.
    fn press(&mut self, peer: &mut Peer, key: Key) -> KeyReply {
        let reply = self.send(peer, key, false);
        assert_eq!(self.ack(peer, &reply, true), Ok(None));
        reply
    }
    fn written(&self) -> Vec<String> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .filter(|call| call.starts_with("input:"))
            .cloned()
            .collect()
    }
    fn count(&self, name: &str) -> usize {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|call| *call == name).count()
    }
}
fn typed(text: &str) -> Key {
    Key {
        text: text.into(),
        ..Default::default()
    }
}
fn special(key: SpecialKey) -> Key {
    Key {
        special: key as i32,
        ..Default::default()
    }
}
fn shown(reply: &KeyReply) -> String {
    reply.preedit.as_ref().map(surface).unwrap_or_default()
}
fn committed(reply: &KeyReply) -> Option<&str> {
    reply.commit.as_ref().map(|commit| commit.value.as_str())
}

#[test]
fn continued_conversion_keeps_the_submission_pending_until_the_combined_edit_is_acknowledged() {
    for key in [
        typed("k"),
        Key {
            modifiers: MOD_SHIFT,
            ..typed("K")
        },
        typed("ぬ"),
        typed("3"), // The third candidate is outside the displayed page.
    ] {
        let mut f = fixture();
        f.engine.configure(Config {
            page_size: 2,
            ..Default::default()
        });
        let mut peer = f.open();
        f.press(&mut peer, typed("に"));
        f.press(&mut peer, special(SpecialKey::Space));
        f.press(&mut peer, special(SpecialKey::Down));
        let reply = f.send(&mut peer, key.clone(), false);
        assert!(reply.consumed && committed(&reply) == Some("二"));
        assert!(shown(&reply) == key.text);
        assert_eq!(f.count("submit"), 1);
        assert_eq!(f.count("undo"), 0);
        assert_eq!(f.ack(&peer, &reply, false), Err(failure::Code::Unavailable));
        assert_eq!(f.count("undo"), 1);
    }
}

#[test]
fn a_click_disables_learning_before_selection_after_another_session_typed() {
    for (privacy, expected) in [
        (Privacy::Private, "privacy:Private"),
        (Privacy::Unknown, "privacy:Unknown"),
        (Privacy::Normal, "privacy:Unknown"),
    ] {
        let mut f = fixture();
        let mut peer = f.open();
        let mut other = f.open();
        peer.context.privacy = privacy as i32;
        other.context.app = "org.example.Other".into();
        f.press(&mut peer, typed("に"));
        let conversion = f.press(&mut peer, special(SpecialKey::Space));
        let handle = conversion.candidates.unwrap().items[1].handle;
        if privacy == Privacy::Normal {
            // The frontend still reports the old policy. The engine must
            // enforce the exclusion even for a click on an existing page.
            f.engine.configure(Config {
                learning_excluded_apps: vec![APP.into()],
                ..Default::default()
            });
        }
        // The worker's learning mode is shared by both sessions.
        f.calls.lock().unwrap().clear();
        f.press(&mut other, typed("あ"));
        let click = Request {
            body: Some(request::Body::Select(SelectRequest {
                revision: Some(peer.revision),
                event_seq: peer.seq + 1,
                handle,
                submit: true,
                privacy: peer.context.privacy,
            })),
        };
        let response = f.engine.handle(peer.connection, click).unwrap().unwrap();
        let Some(response::Body::Key(reply)) = response.body else {
            panic!("expected a selection reply");
        };
        assert_eq!(committed(&reply), Some("二"));
        assert_eq!(
            *f.calls.lock().unwrap(),
            ["privacy:Normal", "key", expected, "select", "submit"],
            "{privacy:?}"
        );
        assert_eq!(f.ack(&peer, &reply, true), Ok(None));
    }
}

#[test]
fn only_a_normal_allowed_key_passes_preceding_text_to_the_worker() {
    for privacy in [Privacy::Private, Privacy::Unknown, Privacy::Normal] {
        let mut f = fixture();
        let mut peer = f.open();
        peer.context.preceding_text = "今日は".into();
        peer.context.surrounding_available = true;
        f.press(&mut peer, typed("あ"));
        assert_eq!(f.count("preceding"), 1);
        peer.context.privacy = privacy as i32;
        if privacy == Privacy::Normal {
            f.engine.configure(Config {
                learning_excluded_apps: vec![APP.into()],
                ..Default::default()
            });
        }
        f.press(&mut peer, typed("い"));
        assert_eq!(f.count("key"), 2);
        assert_eq!(f.count("preceding"), 1, "{privacy:?}");
    }
}

#[test]
fn live_preview_requires_an_ack_and_a_matching_timer_and_rejection_ends_just_its_session() {
    let mut f = fixture();
    let mut peer = f.open();
    let mut other = f.open();
    f.engine.configure(Config {
        live_conversion: true,
        live_delay_ms: 100,
        ..Default::default()
    });
    let key = f.send(&mut peer, typed("ひとつ"), false);
    let page = key.candidates.as_ref().unwrap();
    let timer = CandidatePoll {
        revision: key.revision,
        candidate_revision: page.candidate_revision,
        preview_event_seq: Some(2),
    };
    let poll = |timer| Request {
        body: Some(request::Body::Poll(timer)),
    };
    std::thread::sleep(std::time::Duration::from_millis(110));
    let no_edit = |reply: Option<Response>| {
        assert!(matches!(
            reply.unwrap().body,
            Some(response::Body::Candidates(CandidateUpdate {
                candidates: None,
                ..
            }))
        ));
    };
    no_edit(f.engine.handle(peer.connection, poll(timer)).unwrap());
    f.ack(&peer, &key, true).unwrap();
    for stale in [
        CandidatePoll {
            candidate_revision: 0,
            ..timer
        },
        CandidatePoll {
            preview_event_seq: None,
            ..timer
        },
        CandidatePoll {
            revision: Some(Revision {
                context: 2,
                ..peer.revision
            }),
            ..timer
        },
    ] {
        no_edit(f.engine.handle(peer.connection, poll(stale)).unwrap());
    }
    assert_eq!(f.count("key"), 1);
    let reply = f
        .engine
        .handle(peer.connection, poll(timer))
        .unwrap()
        .unwrap();
    assert_eq!(
        f.engine.handle(peer.connection, poll(timer)).unwrap(),
        Some(reply.clone())
    );
    assert_eq!(f.count("key"), 2);
    let Some(response::Body::Key(preview)) = reply.body else {
        panic!("missing preview")
    };
    assert_eq!(shown(&preview), "一");
    assert!(preview.commit.is_none());
    assert_eq!(
        f.ack(&peer, &preview, false),
        Err(failure::Code::Unavailable)
    );
    assert_eq!(f.count("undo"), 0);
    assert_eq!(f.count("reset"), 1);
    assert_eq!(f.count("delete"), 1);
    assert_eq!(shown(&f.press(&mut other, typed("に"))), "に");
}

#[test]
fn live_timer_skips_short_decorated_or_unfinished_readings_and_learning_exclusions() {
    for (text, excluded, armed) in [
        ("えーー", false, false),
        ("ーーー", false, false),
        ("ほげｋ", false, false),
        ("ひと", false, false),
        ("ひとつ", false, true),
        ("ひとつ", true, false),
        ("こーひー", false, true),
        ("ひとつ。", false, false),
    ] {
        let mut f = fixture();
        let mut peer = f.open();
        f.engine.configure(Config {
            live_conversion: true,
            learning_excluded_apps: if excluded { vec![APP.into()] } else { vec![] },
            ..Default::default()
        });
        let key = f.press(&mut peer, typed(text));
        assert_eq!(
            key.candidates
                .as_ref()
                .and_then(CandidatePage::poll_interval_ms),
            armed.then_some(300)
        );
        assert_eq!(f.count("key"), 1);
    }
}

#[test]
fn settings_that_change_nothing_typed_send_the_worker_nothing() {
    let mut f = fixture();
    let mut peer = f.open();
    // A first start hands over the settings the worker was started with.
    assert_eq!(f.engine.configure(Config::default()), InputChange::Applied);
    // Display settings, switches and the same settings saved again.
    for changed in [
        Config {
            font_size: 24.0,
            page_size: 5,
            ..Default::default()
        },
        Config {
            learning: false,
            punctuation_commit: true,
            emoji_dictionary: false,
            learning_excluded_apps: vec![APP.into()],
            ..Default::default()
        },
        Config::default(),
        Config::default(),
    ] {
        assert_eq!(f.engine.configure(changed), InputChange::Applied);
        assert_eq!(f.engine.settle_input(), InputChange::Applied);
    }
    // The same during a composition: there is nothing to wait for.
    f.press(&mut peer, typed("k"));
    let display = Config {
        font_size: 30.0,
        ..Default::default()
    };
    assert_eq!(f.engine.configure(display), InputChange::Applied);
    assert!(f.written().is_empty());
}

#[test]
fn a_change_with_nothing_composed_is_written_once_and_told_to_every_frontend() {
    let mut f = fixture();
    let mut open = f.open();
    assert!(!open.idle_space);
    assert_eq!(
        f.engine.configure(settings(WIDE, WESTERN)),
        InputChange::Applied
    );
    assert_eq!(f.written(), ["input:FullWidth/CommaPeriod"]);
    // Saved again, and settled again: the worker already types that way.
    assert_eq!(
        f.engine.configure(settings(WIDE, WESTERN)),
        InputChange::Applied
    );
    assert_eq!(f.engine.settle_input(), InputChange::Applied);
    assert_eq!(f.written().len(), 1);
    // A new connection hears of it before its first key.
    let mut fresh = f.open();
    assert!(fresh.idle_space);
    let space = f.press(&mut fresh, special(SpecialKey::Space));
    assert!(space.consumed);
    assert_eq!(committed(&space), Some("\u{3000}"));
    // A frontend that was open all along has not heard yet. It leaves its
    // Space to the application, and the reply tells it for the next one.
    let passed = f.send(&mut open, special(SpecialKey::Space), true);
    assert!(!passed.consumed && passed.commit.is_none());
    assert!(open.idle_space);
    assert_eq!(f.ack(&open, &passed, true), Ok(None));
    // The key left to the application was not shown to the worker.
    assert_eq!(f.count("key"), 1);
    let comma = f.press(&mut open, typed(","));
    assert_eq!(shown(&comma), "，");
    // Back to halfwidth: one more write, and frontends hear of that too.
    f.press(&mut open, special(SpecialKey::Enter));
    assert_eq!(
        f.engine.configure(settings(NARROW, WESTERN)),
        InputChange::Applied
    );
    assert_eq!(
        f.written(),
        ["input:FullWidth/CommaPeriod", "input:HalfWidth/CommaPeriod"]
    );
    assert!(!f.open().idle_space);
    // The frontend that still believes the key is its own sends it. The
    // worker declines it, so the application types the space, once.
    assert!(fresh.idle_space);
    let declined = f.send(&mut fresh, special(SpecialKey::Space), false);
    assert!(!declined.consumed && declined.commit.is_none());
    assert!(shown(&declined).is_empty());
    assert!(!fresh.idle_space);
}

#[test]
fn a_change_waits_for_the_composition_and_the_acknowledgement_then_is_written_once() {
    let mut f = fixture();
    let mut composing = f.open();
    let mut idle = f.open();
    // The edit of this key is not acknowledged yet.
    let first = f.send(&mut composing, typed("k"), false);
    assert_eq!(
        f.engine.configure(settings(WIDE, WESTERN)),
        InputChange::Deferred
    );
    assert_eq!(f.engine.settle_input(), InputChange::Deferred);
    assert_eq!(f.ack(&composing, &first, true), Ok(None));
    // Acknowledged, and the composition is still displayed.
    assert_eq!(f.engine.settle_input(), InputChange::Deferred);
    assert!(f.written().is_empty());
    // Input goes on as before the change, for every frontend.
    let comma = f.press(&mut composing, typed(","));
    assert_eq!(shown(&comma), "k、");
    assert!(!composing.idle_space && !f.open().idle_space);
    let passed = f.send(&mut idle, special(SpecialKey::Space), true);
    assert!(!idle.idle_space);
    assert_eq!(f.ack(&idle, &passed, true), Ok(None));
    assert_eq!(f.engine.settle_input(), InputChange::Deferred);
    // The commit is in the reply; the document has not confirmed it.
    let enter = f.send(&mut composing, special(SpecialKey::Enter), false);
    assert_eq!(committed(&enter), Some("k、"));
    assert_eq!(f.engine.settle_input(), InputChange::Deferred);
    assert!(f.written().is_empty());
    let before = f.calls.lock().unwrap().len();
    assert_eq!(f.ack(&composing, &enter, true), Ok(None));
    // Nothing is left to wait for. One write, after everything else.
    assert_eq!(f.engine.settle_input(), InputChange::Applied);
    assert_eq!(
        f.calls.lock().unwrap()[before..],
        ["input:FullWidth/CommaPeriod"]
    );
    assert_eq!(f.engine.settle_input(), InputChange::Applied);
    assert_eq!(f.written().len(), 1);
    // Both frontends hear of it with their next reply.
    let comma = f.press(&mut composing, typed(","));
    assert_eq!(shown(&comma), "，");
    assert!(composing.idle_space);
    let passed = f.send(&mut idle, special(SpecialKey::Space), true);
    assert!(idle.idle_space && !passed.consumed);
}

#[test]
fn a_rejected_or_abandoned_edit_is_undone_before_the_change_is_written() {
    for abandoned in [false, true] {
        let mut f = fixture();
        let mut peer = f.open();
        f.press(&mut peer, typed("k"));
        let enter = f.send(&mut peer, special(SpecialKey::Enter), false);
        assert_eq!(committed(&enter), Some("k"));
        f.calls.lock().unwrap().clear();
        // Saved while the document has not confirmed the commit. The worker
        // is told nothing: the write would end what its session can undo.
        assert_eq!(
            f.engine.configure(settings(NARROW, WESTERN)),
            InputChange::Deferred
        );
        assert!(f.calls.lock().unwrap().is_empty());
        if abandoned {
            // The frontend went away without acknowledging.
            f.engine.close(peer.connection);
        } else {
            assert_eq!(f.ack(&peer, &enter, false), Err(failure::Code::Unavailable));
        }
        assert_eq!(f.engine.settle_input(), InputChange::Applied);
        let calls = f.calls.lock().unwrap().clone();
        let undone = calls.iter().position(|call| call == "undo").unwrap();
        let written = calls
            .iter()
            .position(|call| call.starts_with("input:"))
            .unwrap();
        assert!(undone < written, "{calls:?}");
        assert_eq!(calls.last().unwrap(), "input:HalfWidth/CommaPeriod");
    }
}

#[test]
fn changes_saved_while_waiting_are_written_once_as_the_last_one() {
    let mut f = fixture();
    let mut peer = f.open();
    f.press(&mut peer, typed("k"));
    for (space, punctuation) in [(WIDE, JAPANESE), (WIDE, WESTERN), (NARROW, WESTERN)] {
        assert_eq!(
            f.engine.configure(settings(space, punctuation)),
            InputChange::Deferred
        );
    }
    assert!(f.written().is_empty());
    f.press(&mut peer, special(SpecialKey::Enter));
    assert_eq!(f.engine.settle_input(), InputChange::Applied);
    assert_eq!(f.written(), ["input:HalfWidth/CommaPeriod"]);
    // A change taken back before it could be written is never written.
    f.press(&mut peer, typed("k"));
    assert_eq!(
        f.engine.configure(settings(WIDE, JAPANESE)),
        InputChange::Deferred
    );
    assert_eq!(
        f.engine.configure(settings(NARROW, WESTERN)),
        InputChange::Applied
    );
    f.press(&mut peer, special(SpecialKey::Enter));
    assert_eq!(f.engine.settle_input(), InputChange::Applied);
    assert_eq!(f.written().len(), 1);
    // Ending the composition by a reset of its context counts as well.
    f.press(&mut peer, typed("k"));
    assert_eq!(
        f.engine.configure(settings(WIDE, WESTERN)),
        InputChange::Deferred
    );
    let reset = Request {
        body: Some(request::Body::Reset(Reset { context: 2 })),
    };
    f.engine.handle(peer.connection, reset).unwrap();
    assert_eq!(f.engine.settle_input(), InputChange::Applied);
    assert_eq!(f.written().len(), 2);
}

#[test]
fn a_write_the_worker_did_not_take_is_reported_and_frontends_are_not_told_of_it() {
    let mut f = fixture();
    f.refuse_input.store(true, Ordering::Relaxed);
    assert_eq!(
        f.engine.configure(settings(WIDE, WESTERN)),
        InputChange::Failed
    );
    // What the worker types is not known; nobody is told of the new
    // settings. The engine process replaces the worker before more input.
    assert!(!f.open().idle_space);
    assert_eq!(f.engine.settle_input(), InputChange::Failed);
    assert_eq!(f.written().len(), 2);
    // Once a write succeeds, as the first configuration of a replacement
    // does, they are in force.
    f.refuse_input.store(false, Ordering::Relaxed);
    assert_eq!(f.engine.settle_input(), InputChange::Applied);
    assert!(f.open().idle_space);
    assert_eq!(f.written().len(), 3);
}

#[test]
fn punctuation_commit_follows_the_marks_the_worker_types() {
    for punctuation in PunctuationMethod::ALL {
        let mut f = fixture();
        let chosen = Config {
            punctuation_commit: true,
            punctuation_method: punctuation,
            ..Default::default()
        };
        assert_eq!(f.engine.configure(chosen), InputChange::Applied);
        let mut peer = f.open();
        let [comma, period] = punctuation.marks();
        for (key, mark) in [(",", comma), (".", period)] {
            assert_eq!(shown(&f.press(&mut peer, typed("k"))), "k");
            let reply = f.press(&mut peer, typed(key));
            assert_eq!(
                committed(&reply),
                Some(format!("k{mark}").as_str()),
                "{punctuation:?}"
            );
            assert!(shown(&reply).is_empty());
            // After a digit the mark belongs to a number and stays composed.
            f.press(&mut peer, typed("1"));
            let number = f.press(&mut peer, typed(key));
            assert!(number.commit.is_none(), "{punctuation:?}");
            assert_eq!(shown(&number), format!("1{mark}"));
            f.press(&mut peer, special(SpecialKey::Enter));
        }
        // The question and exclamation marks commit under every choice.
        for mark in ["？", "！", "?", "!"] {
            f.press(&mut peer, typed("k"));
            let reply = f.press(&mut peer, typed(mark));
            assert_eq!(committed(&reply), Some(format!("k{mark}").as_str()));
        }
        // A mark of another choice is an ordinary character here. It can
        // still arrive, by a conversion to fullwidth alphanumerics for one.
        for other in ['、', '。', '，', '．'] {
            if [comma, period].contains(&other) {
                continue;
            }
            f.press(&mut peer, typed("k"));
            let reply = f.press(&mut peer, typed(&other.to_string()));
            assert!(reply.commit.is_none(), "{punctuation:?} {other}");
            assert_eq!(shown(&reply), format!("k{other}"));
            f.press(&mut peer, special(SpecialKey::Enter));
        }
    }
}

#[test]
fn punctuation_commit_keeps_the_old_marks_until_the_change_is_written() {
    let mut f = fixture();
    let japanese = Config {
        punctuation_commit: true,
        ..Default::default()
    };
    f.engine.configure(japanese.clone());
    let mut peer = f.open();
    f.press(&mut peer, typed("k"));
    let western = Config {
        punctuation_method: WESTERN,
        ..japanese
    };
    assert_eq!(f.engine.configure(western), InputChange::Deferred);
    // The worker still types the old mark, and it still commits.
    let reply = f.press(&mut peer, typed(","));
    assert_eq!(committed(&reply), Some("k、"));
    assert_eq!(f.engine.settle_input(), InputChange::Applied);
    f.press(&mut peer, typed("k"));
    let reply = f.press(&mut peer, typed(","));
    assert_eq!(committed(&reply), Some("k，"));
}

#[test]
fn space_converts_a_reading_and_moves_through_candidates_under_every_setting() {
    for form in SpaceCharacterForm::ALL {
        let mut f = fixture();
        // Only the worker's own candidates, so that their number is known.
        let chosen = Config {
            space_character_form: form,
            emoji_dictionary: false,
            calculated_dates: false,
            ..Default::default()
        };
        assert_eq!(f.engine.configure(chosen), InputChange::Applied);
        let mut peer = f.open();
        assert_eq!(peer.idle_space, form != NARROW);
        f.press(&mut peer, typed("ぬ"));
        let converted = f.press(&mut peer, special(SpecialKey::Space));
        assert!(converted.consumed && converted.commit.is_none());
        assert_eq!(shown(&converted), "一");
        let page = converted.candidates.unwrap();
        assert_eq!((page.selected, page.total), (0, 3));
        // With the candidates displayed the key moves to the next one. It
        // neither types a space nor reaches the application.
        for expected in ["二", "三", "一"] {
            let next = f.press(&mut peer, special(SpecialKey::Space));
            assert!(next.consumed && next.commit.is_none(), "{form:?}");
            assert_eq!(shown(&next), expected);
        }
        assert_eq!(f.count("select"), 3);
        let enter = f.press(&mut peer, special(SpecialKey::Enter));
        assert_eq!(committed(&enter), Some("一"));
        // With nothing composed again, the setting decides.
        let idle = f.press(&mut peer, special(SpecialKey::Space));
        assert_eq!(idle.consumed, form != NARROW);
        assert_eq!(committed(&idle), (form != NARROW).then_some("\u{3000}"));
    }
}

#[test]
fn application_shortcuts_preserve_the_reading_and_selected_conversion() {
    fn values(page: &CandidatePage) -> Vec<&str> {
        page.items.iter().map(|item| item.value.as_str()).collect()
    }
    for convert in [false, true] {
        let mut f = fixture();
        let mut peer = f.open();
        let mut before = f.press(&mut peer, typed("ぬ"));
        if convert {
            f.press(&mut peer, special(SpecialKey::Space));
            before = f.press(&mut peer, special(SpecialKey::Down));
            assert_eq!(shown(&before), "二");
        }
        let key_calls = f.count("key");
        for (modifiers, text) in [
            (MOD_CONTROL, "\u{13}"),
            (MOD_CONTROL, "\u{3}"),
            (MOD_ALT, "f"),
            (MOD_ALT, "\\"),
            (MOD_META, "s"),
        ] {
            let shortcut = Key {
                modifiers,
                ..typed(text)
            };
            assert!(!before.key_policy.unwrap().would_consume(&shortcut));
            let observed = f.send(&mut peer, shortcut, true);
            assert!(!observed.consumed && observed.commit.is_none());
            assert_eq!(observed.preedit, before.preedit);
            if convert {
                let page = observed.candidates.as_ref().unwrap();
                assert_eq!(page.selected, 1);
                assert_eq!(values(page), values(before.candidates.as_ref().unwrap()));
            }
            f.ack(&peer, &observed, true).unwrap();
        }
        assert_eq!(f.count("key"), key_calls);
        let enter = f.press(&mut peer, special(SpecialKey::Enter));
        assert_eq!(committed(&enter), Some(shown(&before).as_str()));
        assert!(
            f.press(&mut peer, special(SpecialKey::Enter))
                .commit
                .is_none()
        );
    }
}

#[test]
fn keypad_uses_applied_settings_and_observations_do_not_edit_candidates() {
    use kanade_session::NumpadCharacterForm::{DirectInput, FullWidth};
    let mut f = fixture();
    let mut peer = f.open();
    let pad = Key {
        keypad: KeypadFallback::ToApplication as i32,
        ..typed("2")
    };
    // With no setting the historical TSF passthrough still wins, even if
    // a frontend requested ownership based on an outdated policy.
    let old = f.press(&mut peer, pad.clone());
    assert!(!old.consumed);
    assert_eq!(
        old.key_policy.unwrap().keypad_policy(),
        KeypadPolicy::PlatformDefault
    );
    assert_eq!(f.count("key"), 0);
    assert_eq!(
        f.engine.configure(Config {
            numpad_character_form: FullWidth,
            ..Default::default()
        }),
        InputChange::Applied
    );
    f.press(&mut peer, typed("ぬ"));
    let converted = f.press(&mut peer, special(SpecialKey::Space));
    assert_eq!(shown(&converted), "一");
    assert_eq!(
        f.engine.configure(Config {
            numpad_character_form: DirectInput,
            ..Default::default()
        }),
        InputChange::Deferred
    );
    let key_calls = f.count("key");
    for (key, passed) in [
        (pad.clone(), true),
        (
            Key {
                modifiers: MOD_CONTROL,
                ..pad.clone()
            },
            false,
        ),
        (
            Key {
                text: "x".into(),
                ..pad.clone()
            },
            false,
        ),
    ] {
        let observation = f.send(&mut peer, key, passed);
        assert!(!observation.consumed && observation.commit.is_none());
        assert_eq!(shown(&observation), "一");
        assert_eq!(
            observation.key_policy.unwrap().keypad_policy(),
            KeypadPolicy::Compose
        );
        f.ack(&peer, &observation, true).unwrap();
    }
    assert_eq!(f.count("key"), key_calls);
    let digit = f.send(&mut peer, typed("2"), false);
    assert_eq!(committed(&digit), Some("二")); // number-row shortcut
    assert_eq!(f.engine.settle_input(), InputChange::Deferred);
    f.ack(&peer, &digit, true).unwrap();
    assert_eq!(f.engine.settle_input(), InputChange::Applied);
    let direct = f.press(&mut peer, pad);
    assert!(!direct.consumed && direct.commit.is_none());
    assert_eq!(
        direct.key_policy.unwrap().keypad_policy(),
        KeypadPolicy::Direct
    );
}

#[test]
fn a_keypad_decimal_is_not_sentence_punctuation() {
    let mut f = fixture();
    assert_eq!(
        f.engine.configure(Config {
            numpad_character_form: kanade_session::NumpadCharacterForm::FullWidth,
            punctuation_method: WESTERN,
            punctuation_commit: true,
            ..Default::default()
        }),
        InputChange::Applied
    );
    let mut peer = f.open();
    let decimal = f.press(
        &mut peer,
        Key {
            keypad: KeypadFallback::AsText as i32,
            ..typed(".")
        },
    );
    assert_eq!(shown(&decimal), "．");
    assert!(decimal.commit.is_none());
    f.press(&mut peer, special(SpecialKey::Enter));
    let punctuation = f.press(&mut peer, typed("."));
    assert_eq!(committed(&punctuation), Some("．"));
}
