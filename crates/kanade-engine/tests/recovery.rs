// SPDX-License-Identifier: MIT
//! Engine contracts for keeping sessions alive and for rebuilding a lost
//! composition, with a scripted backend and the pinned worker.
use kanade_engine::Engine;
use kanade_ipc::*;
use kanade_mozc::{ConversionEngine, Error, FocusCandidate, Mozc, Result, SessionId, Snapshot};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const ALLOWED: &str = "com.apple.TextEdit";

/// Every call the engine makes, in order.
type Calls = Arc<Mutex<Vec<String>>>;
#[derive(Default)]
struct Backend {
    calls: Calls,
    next: u64,
    refuse_undo: bool,
    readings: HashMap<SessionId, String>,
    deadline: Option<Instant>,
    slow_close: Option<Arc<Mutex<SlowClose>>>,
}

/// Simulate two 700 ms replies without depending on the test host's scheduling.
/// A second connection arrives 100 ms into the first call.
#[derive(Default)]
struct SlowClose {
    now: Option<Instant>,
    deadlines: Vec<Option<Instant>>,
}
impl SlowClose {
    fn wait(&mut self, deadline: Option<Instant>) -> Result<()> {
        self.deadlines.push(deadline);
        let now = self.now.get_or_insert_with(Instant::now);
        let limit = deadline.unwrap_or(*now + WORKER_TIMEOUT);
        *now += Duration::from_millis(700);
        if *now > limit {
            *now = limit;
            return Err(Error::Timeout);
        }
        Ok(())
    }
}
impl Backend {
    fn log(&self, call: impl Into<String>) {
        self.calls.lock().unwrap().push(call.into());
    }
    fn snapshot(&self, id: SessionId) -> Snapshot {
        let reading = &self.readings[&id];
        Snapshot {
            consumed: true,
            preedit: Preedit {
                cursor_utf16: utf16_len(reading),
                segments: if reading.is_empty() {
                    vec![]
                } else {
                    vec![Segment {
                        reading: reading.clone(),
                        value: reading.clone(),
                        focused: false,
                        value_utf16: utf16_len(reading),
                    }]
                },
            },
            ..Default::default()
        }
    }
}
impl ConversionEngine for Backend {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }
    fn add_history(&mut self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    fn create_session(&mut self) -> Result<SessionId> {
        self.next += 1;
        let id = SessionId::scripted(self.next);
        self.readings.insert(id, String::new());
        Ok(id)
    }
    fn delete_session(&mut self, id: SessionId) -> Result<()> {
        self.log("delete");
        if let Some(slow) = &self.slow_close {
            slow.lock().unwrap().wait(self.deadline)?;
        }
        self.readings.remove(&id);
        Ok(())
    }
    fn set_privacy(&mut self, privacy: Privacy) -> Result<()> {
        self.log(format!("privacy:{privacy:?}"));
        Ok(())
    }
    fn key_with_suggestions(
        &mut self,
        id: SessionId,
        key: &Key,
        preceding: &str,
        request_suggestion: bool,
    ) -> Result<Snapshot> {
        self.log(format!("suggest:{request_suggestion}"));
        self.key(id, key, preceding)
    }
    fn key(&mut self, id: SessionId, key: &Key, _: &str) -> Result<Snapshot> {
        self.log("key");
        let reading = self.readings.get_mut(&id).ok_or(Error::Protocol)?;
        if key.special == SpecialKey::Enter as i32 {
            let committed = std::mem::take(reading);
            return Ok(Snapshot {
                consumed: !committed.is_empty(),
                undo_mozc_commit: !committed.is_empty(),
                commit: (!committed.is_empty()).then(|| Commit {
                    reading: committed.clone(),
                    value: committed,
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        reading.push_str(&key.text);
        Ok(self.snapshot(id))
    }
    fn select(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
        Err(Error::StaleCandidate)
    }
    fn delete_candidate_history(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
        Err(Error::StaleCandidate)
    }
    fn submit(&mut self, _: SessionId) -> Result<Snapshot> {
        Err(Error::Protocol)
    }
    fn reset(&mut self, id: SessionId) -> Result<()> {
        self.log("reset");
        self.readings.insert(id, String::new());
        Ok(())
    }
    fn undo_learning(&mut self, _: SessionId) -> Result<()> {
        self.log("undo");
        if let Some(slow) = &self.slow_close {
            slow.lock().unwrap().wait(self.deadline)?;
        }
        if self.refuse_undo {
            Err(Error::Protocol)
        } else {
            Ok(())
        }
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
    fn restore_at(&mut self, id: SessionId, reading: &str, _: u32) -> Result<Snapshot> {
        // Simulate a backend that ignores an absolute move and stays at the end.
        self.restore(id, reading)
    }
    fn restore(&mut self, id: SessionId, reading: &str) -> Result<Snapshot> {
        self.log(format!("restore:{reading}"));
        if reading.contains('変') {
            // The worker would not reproduce this text as typed.
            return Err(Error::Unrestorable);
        }
        self.readings.insert(id, reading.to_owned());
        // Mozc can suggest words when it receives the restored kana as input.
        Ok(Snapshot {
            suggesting: true,
            candidates: vec![FocusCandidate {
                reading: reading.into(),
                value: "漢字".into(),
                annotation: String::new(),
                transliteration: false,
                history_deletable: false,
            }],
            ..self.snapshot(id)
        })
    }
}

struct Peer {
    connection: u64,
    revision: Revision,
}
fn engine() -> (Engine<Backend>, Calls) {
    let backend = Backend::default();
    let calls = backend.calls.clone();
    (Engine::new(backend, None), calls)
}
fn open(engine: &mut Engine<impl ConversionEngine>, max_version: u32) -> Peer {
    let welcome = engine
        .open(&Hello {
            max_version,
            ..Hello::for_input()
        })
        .unwrap();
    // These peers each advertise a supported version, including legacy peers.
    assert_eq!(welcome.version, max_version);
    Peer {
        connection: welcome.connection,
        revision: Revision {
            connection: welcome.connection,
            context: 1,
            composition: 0,
        },
    }
}
fn private() -> Context {
    Context {
        privacy: Privacy::Private as i32,
        ..Default::default()
    }
}
fn restore(revision: Revision, seq: u64, reading: &str, context: Context) -> Request {
    Request {
        body: Some(request::Body::Restore(RestoreRequest {
            revision: Some(revision),
            event_seq: seq,
            reading: reading.into(),
            context: Some(context),
            cursor_utf16: None,
        })),
    }
}
fn key(revision: Revision, seq: u64, key: Key, passed_through: bool) -> Request {
    key_in(revision, seq, key, passed_through, private())
}
fn key_in(
    revision: Revision,
    seq: u64,
    key: Key,
    passed_through: bool,
    context: Context,
) -> Request {
    Request {
        body: Some(request::Body::Key(KeyRequest {
            revision: Some(revision),
            event_seq: seq,
            key: Some(key),
            context: Some(context),
            passed_through,
        })),
    }
}
fn typed(text: &str) -> Key {
    Key {
        text: text.into(),
        ..Default::default()
    }
}
fn enter() -> Key {
    Key {
        special: SpecialKey::Enter as i32,
        ..Default::default()
    }
}
fn ack(reply: &KeyReply, applied: bool) -> Request {
    Request {
        body: Some(request::Body::Ack(Ack {
            revision: reply.revision,
            event_seq: reply.event_seq,
            applied,
        })),
    }
}
fn reply(result: std::result::Result<Option<Response>, failure::Code>) -> KeyReply {
    match result.unwrap().unwrap().body.unwrap() {
        response::Body::Key(reply) => reply,
        _ => panic!("expected a key reply"),
    }
}
fn count(calls: &Calls, prefix: &str) -> usize {
    let calls = calls.lock().unwrap();
    calls.iter().filter(|call| call.starts_with(prefix)).count()
}

#[test]
fn only_an_identical_edit_replays_the_reply_across_polls_and_acknowledgements() {
    let (mut engine, calls) = engine();
    let peer = open(&mut engine, CURRENT_VERSION);
    let connection = peer.connection;
    let first = key(peer.revision, 1, typed("か"), false);
    let applied = reply(engine.handle(connection, first.clone()));
    let revision = applied.revision.unwrap();
    calls.lock().unwrap().clear();

    // A read-only poll can carry the next sequence without using it.
    let poll = Request {
        body: Some(request::Body::Poll(CandidatePoll {
            revision: Some(revision),
            candidate_revision: 1,
            preview_event_seq: Some(2),
        })),
    };
    for acknowledged in [false, true] {
        if acknowledged {
            assert_eq!(engine.handle(connection, ack(&applied, true)), Ok(None));
        }
        let update = engine.handle(connection, poll.clone()).unwrap().unwrap();
        assert!(matches!(update.body, Some(response::Body::Candidates(_))));
        for conflict in [
            key(peer.revision, 1, typed("き"), false),
            restore(peer.revision, 1, "か", private()),
            Request {
                body: Some(request::Body::Select(SelectRequest {
                    revision: Some(peer.revision),
                    event_seq: 1,
                    ..Default::default()
                })),
            },
        ] {
            assert_eq!(
                engine.handle(connection, conflict),
                Err(failure::Code::Sequence)
            );
        }
        assert_eq!(reply(engine.handle(connection, first.clone())), applied);
    }
    assert!(calls.lock().unwrap().is_empty());
    let next = reply(engine.handle(connection, key(revision, 2, enter(), false)));
    assert_eq!(next.commit.unwrap().value, "か");
    assert_eq!(count(&calls, "key"), 1);
}

#[test]
fn restore_rebuilds_the_reading_without_a_commit_and_follows_event_rules() {
    let (mut engine, calls) = engine();
    let peer = open(&mut engine, CURRENT_VERSION);
    let request = restore(peer.revision, 1, "かんｋ", private());
    let restored = reply(engine.handle(peer.connection, request.clone()));
    assert_eq!(restored.event_seq, 1);
    assert_eq!(restored.revision.unwrap().composition, 1);
    assert_eq!(reading(restored.preedit.as_ref().unwrap()), "かんｋ");
    assert!(restored.commit.is_none() && restored.candidates.is_none());
    let policy = restored.key_policy.unwrap();
    assert!(policy.composing && !policy.can_undo_learning);
    // The same request again returns the cached reply; the worker is not asked twice.
    assert_eq!(reply(engine.handle(peer.connection, request)), restored);
    assert_eq!(count(&calls, "restore"), 1);
    // A different request under the same number is not a retry.
    assert_eq!(
        engine.handle(
            peer.connection,
            restore(peer.revision, 1, "かん", private())
        ),
        Err(failure::Code::Sequence)
    );
    // The restored edit must be acknowledged before anything else.
    let revision = restored.revision.unwrap();
    assert_eq!(
        engine.handle(peer.connection, key(revision, 2, typed("a"), false)),
        Err(failure::Code::Sequence)
    );
    assert_eq!(
        engine.handle(peer.connection, ack(&restored, true)),
        Ok(None)
    );
    assert!(engine.composing());
    let next = reply(engine.handle(peer.connection, key(revision, 2, typed("a"), false)));
    assert_eq!(reading(next.preedit.as_ref().unwrap()), "かんｋa");
    assert_eq!(engine.handle(peer.connection, ack(&next, true)), Ok(None));
    // A session that already has events cannot adopt another reading.
    assert_eq!(
        engine.handle(
            peer.connection,
            restore(next.revision.unwrap(), 3, "かん", private())
        ),
        Err(failure::Code::Sequence)
    );
    assert_eq!(count(&calls, "restore"), 1);
    assert_eq!(count(&calls, "undo"), 0);
}

#[test]
#[ignore = "requires the locked Mozc artifact"]
fn reconnect_edits_the_acknowledged_reading_at_the_same_cursor() {
    use frontend::{Client, Document, Transport};
    use std::{
        cell::{Cell, RefCell},
        io,
    };

    struct Link<'a> {
        engine: &'a RefCell<Engine<Mozc>>,
        connection: u64,
        open: &'a Cell<bool>,
    }
    impl Transport for Link<'_> {
        fn exchange(&mut self, request: &Request) -> io::Result<Response> {
            let mut engine = self.engine.borrow_mut();
            if let Some(request::Body::Hello(hello)) = &request.body {
                let welcome = engine.open(hello).unwrap();
                self.connection = welcome.connection;
                return Ok(Response {
                    body: Some(response::Body::Welcome(welcome)),
                });
            }
            Ok(engine
                .handle(self.connection, request.clone())
                .unwrap()
                .unwrap())
        }
        fn notify(&mut self, request: &Request) -> io::Result<()> {
            assert_eq!(
                self.engine
                    .borrow_mut()
                    .handle(self.connection, request.clone()),
                Ok(None)
            );
            Ok(())
        }
        fn is_open(&mut self) -> bool {
            self.open.get()
        }
    }
    impl Drop for Link<'_> {
        fn drop(&mut self) {
            self.engine.borrow_mut().close(self.connection);
        }
    }
    #[derive(Default)]
    struct Edits(Vec<(String, u32)>);
    impl Document for Edits {
        fn apply(&mut self, reply: &KeyReply) -> bool {
            assert!(reply.commit.is_none());
            let preedit = reply.preedit.as_ref().unwrap();
            assert_eq!(reading(preedit), surface(preedit));
            self.0.push((reading(preedit), preedit.cursor_utf16));
            true
        }
        fn finish_reading(&mut self, _: &str) -> bool {
            panic!("editing must keep the reading marked")
        }
    }

    let profile = tempfile::tempdir().unwrap();
    let worker = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
    let engine = RefCell::new(Engine::new(worker, None));
    let special = |key: SpecialKey| Key {
        special: key as i32,
        ..Default::default()
    };
    for (keys, initial, cursor, edit, expected, after) in [
        ("kana", "かな", 1, special(SpecialKey::Backspace), "な", 0),
        ("kana", "かな", 0, special(SpecialKey::Delete), "な", 0),
        ("kana", "かな", 2, special(SpecialKey::Backspace), "か", 1),
        ("kan", "かｎ", 2, typed("i"), "かに", 2),
    ] {
        for reconnect in [false, true] {
            let open = Cell::new(true);
            let link = || Link {
                engine: &engine,
                connection: 0,
                open: &open,
            };
            let mut client = Client::connect(link()).unwrap();
            let mut doc = Edits::default();
            for ch in keys.chars() {
                assert!(client.key(typed(&ch.to_string()), private(), false, &mut doc));
            }
            for _ in cursor..utf16_len(initial) {
                assert!(client.key(special(SpecialKey::Left), private(), false, &mut doc));
            }
            let before = (initial.to_owned(), cursor);
            assert_eq!(doc.0.last(), Some(&before));
            doc.0.clear();
            if reconnect {
                open.set(false);
                assert!(client.needs_transport());
                open.set(true);
                client.reattach(link()).unwrap();
            }
            assert!(client.key(edit.clone(), private(), false, &mut doc));
            if reconnect {
                assert_eq!(doc.0.first(), Some(&before));
            }
            assert_eq!(doc.0.len(), 1 + usize::from(reconnect));
            assert_eq!(doc.0.last(), Some(&(expected.to_owned(), after)));
            assert!(!client.is_held());
        }
    }
}

#[test]
#[ignore = "requires the locked Mozc artifact"]
fn restore_counts_a_surrogate_pair_as_one_mozc_cursor_step() {
    let profile = tempfile::tempdir().unwrap();
    let mut worker = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
    worker.set_privacy(Privacy::Private).unwrap();
    let id = worker.create_session().unwrap();
    let restored = worker.restore_at(id, "あ😀い", 3).unwrap();
    assert_eq!(restored.preedit.cursor_utf16, 3);
    let backspace = Key {
        special: SpecialKey::Backspace as i32,
        ..Default::default()
    };
    let edit = worker.key(id, &backspace, "").unwrap();
    assert_eq!(reading(&edit.preedit), "あい");
    assert_eq!(edit.preedit.cursor_utf16, 1);
    worker.delete_session(id).unwrap();
}

#[test]
#[ignore = "requires the locked Mozc artifact"]
fn restore_hides_worker_suggestions_only_until_typing_resumes() {
    let profile = tempfile::tempdir().unwrap();
    let worker = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
    let mut engine = Engine::new(worker, None);
    for privacy in [Privacy::Normal, Privacy::Private] {
        let context = Context {
            app: ALLOWED.into(),
            privacy: privacy as i32,
            ..Default::default()
        };
        for (initial, keys) in [
            ("かんじ", [("a", "かんじあ"), ("i", "かんじあい")]),
            ("にほん", [("g", "にほんｇ"), ("o", "にほんご")]),
        ] {
            let peer = open(&mut engine, CURRENT_VERSION);
            let request = restore(peer.revision, 1, initial, context.clone());
            let mut edit = reply(engine.handle(peer.connection, request));
            assert_eq!(reading(edit.preedit.as_ref().unwrap()), initial);
            assert!(edit.candidates.is_none() && edit.commit.is_none());
            engine.handle(peer.connection, ack(&edit, true)).unwrap();

            for (text, expected) in keys {
                let request = key_in(
                    edit.revision.unwrap(),
                    edit.event_seq + 1,
                    typed(text),
                    false,
                    context.clone(),
                );
                edit = reply(engine.handle(peer.connection, request));
                assert_eq!(reading(edit.preedit.as_ref().unwrap()), expected);
                assert!(edit.commit.is_none());
                if privacy == Privacy::Private {
                    assert!(edit.candidates.is_none());
                }
                engine.handle(peer.connection, ack(&edit, true)).unwrap();
            }
            if privacy == Privacy::Normal && initial == "にほん" {
                let page = edit.candidates.expect("suggestions for にほんご");
                assert!(page.suggestion && !page.items.is_empty());
            }
            engine.close(peer.connection);
        }
    }
}

#[test]
fn restore_requires_the_negotiated_version() {
    let (mut engine, calls) = engine();
    for version in [1, 2] {
        let peer = open(&mut engine, version);
        assert_eq!(
            engine.handle(
                peer.connection,
                restore(peer.revision, 1, "かんじ", private())
            ),
            Err(failure::Code::Invalid)
        );
        // The refusal changes nothing: the session takes keys as before.
        let typed = reply(engine.handle(peer.connection, key(peer.revision, 1, typed("a"), false)));
        assert_eq!(reading(typed.preedit.as_ref().unwrap()), "a");
    }
    assert_eq!(count(&calls, "restore"), 0);
}

#[test]
fn restore_validates_the_negotiated_cursor_and_checks_the_backend_position() {
    let (mut engine, calls) = engine();
    let at = |peer: &Peer, cursor| {
        let mut request = restore(peer.revision, 1, "あ😀い", private());
        let Some(request::Body::Restore(restore)) = &mut request.body else {
            unreachable!()
        };
        restore.cursor_utf16 = Some(cursor);
        request
    };
    let legacy = open(&mut engine, LIVE_VERSION);
    let peer = open(&mut engine, CURRENT_VERSION);
    // No cursor in version 5, no split surrogate, no offset past the end.
    for (target, cursor) in [(&legacy, 1), (&peer, 2), (&peer, 5)] {
        assert_eq!(
            engine.handle(target.connection, at(target, cursor)),
            Err(failure::Code::Invalid)
        );
    }
    assert_eq!(count(&calls, "restore"), 0);
    assert_eq!(
        engine.handle(peer.connection, at(&peer, 3)),
        Err(failure::Code::Invalid)
    );
    assert_eq!(count(&calls, "reset"), 1);
    assert!(!engine.composing());
    let request = at(&peer, 4);
    let restored = reply(engine.handle(peer.connection, request.clone()));
    assert_eq!(reply(engine.handle(peer.connection, request)), restored);
    // The cursor belongs to the event identity, even for the same reading.
    assert_eq!(
        engine.handle(peer.connection, at(&peer, 0)),
        Err(failure::Code::Sequence)
    );
    assert_eq!(count(&calls, "restore"), 2);
}

#[test]
fn restore_rejects_other_epochs_and_later_events() {
    let (mut engine, calls) = engine();
    let peer = open(&mut engine, CURRENT_VERSION);
    let other = open(&mut engine, CURRENT_VERSION);
    for (revision, seq, expected) in [
        (other.revision, 1, failure::Code::Stale),
        (
            Revision {
                context: 2,
                ..peer.revision
            },
            1,
            failure::Code::Stale,
        ),
        (
            Revision {
                composition: 1,
                ..peer.revision
            },
            1,
            failure::Code::Stale,
        ),
        (peer.revision, 2, failure::Code::Sequence),
        (peer.revision, 0, failure::Code::Sequence),
    ] {
        assert_eq!(
            engine.handle(peer.connection, restore(revision, seq, "かんじ", private())),
            Err(expected)
        );
    }
    let first = reply(engine.handle(peer.connection, key(peer.revision, 1, typed("a"), false)));
    engine.handle(peer.connection, ack(&first, true)).unwrap();
    assert_eq!(
        engine.handle(
            peer.connection,
            restore(first.revision.unwrap(), 2, "かんじ", private())
        ),
        Err(failure::Code::Sequence)
    );
    assert_eq!(count(&calls, "restore"), 0);
}

#[test]
fn restore_switches_learning_off_before_text_reaches_the_worker() {
    for (context, expected) in [
        (private(), Some("privacy:Private")),
        (Context::default(), Some("privacy:Unknown")),
        // Explicit exclusions and unidentified applications fail closed.
        (
            Context {
                privacy: Privacy::Normal as i32,
                app: "org.example.other".into(),
                ..Default::default()
            },
            Some("privacy:Unknown"),
        ),
        (
            Context {
                privacy: Privacy::Normal as i32,
                ..Default::default()
            },
            Some("privacy:Unknown"),
        ),
        (
            Context {
                privacy: Privacy::Normal as i32,
                app: "org.example.new".into(),
                ..Default::default()
            },
            Some("privacy:Normal"),
        ),
        (
            Context {
                privacy: Privacy::Normal as i32,
                app: ALLOWED.into(),
                ..Default::default()
            },
            Some("privacy:Normal"),
        ),
        (
            Context {
                privacy: Privacy::Password as i32,
                ..Default::default()
            },
            None,
        ),
    ] {
        let (mut engine, calls) = engine();
        engine.configure(kanade_engine::config::Config {
            learning_excluded_apps: vec!["org.example.other".into()],
            ..Default::default()
        });
        let peer = open(&mut engine, CURRENT_VERSION);
        calls.lock().unwrap().clear();
        let result = engine.handle(
            peer.connection,
            restore(peer.revision, 1, "かんじ", context),
        );
        let calls = calls.lock().unwrap();
        match expected {
            Some(privacy) => {
                assert!(reply(result).candidates.is_none());
                assert_eq!(*calls, [privacy, "restore:かんじ"]);
            }
            None => {
                assert_eq!(result, Err(failure::Code::Privacy));
                assert!(calls.is_empty());
            }
        }
    }
}

#[test]
fn unusable_readings_are_refused_and_leave_the_session_usable() {
    let (mut engine, calls) = engine();
    let peer = open(&mut engine, CURRENT_VERSION);
    let long = "あ".repeat(MAX_PREEDIT / 3 + 1);
    for reading in ["", "か\u{0}", "か\nん", long.as_str()] {
        assert_eq!(
            engine.handle(
                peer.connection,
                restore(peer.revision, 1, reading, private())
            ),
            Err(failure::Code::Invalid)
        );
    }
    assert_eq!(count(&calls, "restore"), 0);
    // The worker could not reproduce this reading as typed.
    assert_eq!(
        engine.handle(
            peer.connection,
            restore(peer.revision, 1, "変換", private())
        ),
        Err(failure::Code::Invalid)
    );
    assert!(!engine.composing());
    assert!(engine.worker_healthy());
    let typed = reply(engine.handle(peer.connection, key(peer.revision, 1, typed("a"), false)));
    assert_eq!(reading(typed.preedit.as_ref().unwrap()), "a");
}

#[test]
fn a_failure_in_one_session_keeps_the_worker_and_other_compositions() {
    let (mut engine, calls) = engine();
    let first = open(&mut engine, CURRENT_VERSION);
    let second = open(&mut engine, CURRENT_VERSION);
    let kept = reply(engine.handle(
        second.connection,
        key(second.revision, 1, typed("か"), false),
    ));
    engine.handle(second.connection, ack(&kept, true)).unwrap();
    // The first frontend's document rejected its edit. That session ends.
    let rejected =
        reply(engine.handle(first.connection, key(first.revision, 1, typed("あ"), false)));
    calls.lock().unwrap().clear();
    assert_eq!(
        engine.handle(first.connection, ack(&rejected, false)),
        Err(failure::Code::Unavailable)
    );
    assert_eq!(*calls.lock().unwrap(), ["reset", "delete"]);
    // The worker is not replaced for it, so the other composition goes on.
    assert!(engine.worker_healthy());
    assert!(engine.composing());
    let more = reply(engine.handle(
        second.connection,
        key(kept.revision.unwrap(), 2, typed("な"), false),
    ));
    assert_eq!(reading(more.preedit.as_ref().unwrap()), "かな");
    assert_eq!(
        engine.handle(first.connection, key(first.revision, 2, typed("a"), false)),
        Err(failure::Code::Stale)
    );
}

#[test]
fn suggestion_requests_follow_each_peer_after_applying_privacy() {
    const EXCLUDED: &str = "org.example.excluded";
    let (mut engine, calls) = engine();
    let config = kanade_engine::config::Config {
        learning_excluded_apps: vec![EXCLUDED.into()],
        ..Default::default()
    };
    engine.configure(config.clone());
    let mut normal = open(&mut engine, SUGGESTION_VERSION);
    let context = |privacy: Privacy, app: &str| Context {
        app: app.into(),
        privacy: privacy as i32,
        ..Default::default()
    };
    let mut seq = 0;
    let mut type_normal = |engine: &mut Engine<Backend>, expected: &str| {
        calls.lock().unwrap().clear();
        seq += 1;
        let request = key_in(
            normal.revision,
            seq,
            typed("i"),
            false,
            context(Privacy::Normal, ALLOWED),
        );
        let edit = reply(engine.handle(normal.connection, request.clone()));
        assert_eq!(reply(engine.handle(normal.connection, request)), edit);
        assert_eq!(*calls.lock().unwrap(), ["privacy:Normal", expected, "key"]);
        engine.handle(normal.connection, ack(&edit, true)).unwrap();
        normal.revision = edit.revision.unwrap();
    };
    use Privacy::{Normal, Password, Private, Unknown};
    for (version, privacy, app, applied) in [
        (CURRENT_VERSION, Private, ALLOWED, "privacy:Private"),
        (CURRENT_VERSION, Unknown, ALLOWED, "privacy:Unknown"),
        (CURRENT_VERSION, Normal, EXCLUDED, "privacy:Unknown"),
        (RESTORE_VERSION, Normal, ALLOWED, "privacy:Normal"),
        (CURRENT_VERSION, Password, ALLOWED, ""),
    ] {
        let other = open(&mut engine, version);
        calls.lock().unwrap().clear();
        let request = key_in(other.revision, 1, typed("a"), false, context(privacy, app));
        let result = engine.handle(other.connection, request);
        if privacy == Privacy::Password {
            assert_eq!(result, Err(failure::Code::Privacy));
            assert!(calls.lock().unwrap().is_empty());
        } else {
            let edit = reply(result);
            assert_eq!(*calls.lock().unwrap(), [applied, "suggest:false", "key"]);
            engine.handle(other.connection, ack(&edit, true)).unwrap();
        }
        type_normal(&mut engine, "suggest:true");
    }

    // The new sources wait for the compositions to end. An old source list
    // cannot be shown, even on the same normal connection.
    engine.configure(kanade_engine::config::Config {
        use_dictionary_suggest: false,
        ..config
    });
    type_normal(&mut engine, "suggest:false");
}

#[test]
fn a_key_left_to_the_application_cannot_start_a_composition() {
    let (mut engine, calls) = engine();
    let peer = open(&mut engine, CURRENT_VERSION);
    // Sending this to the scripted worker would start a composition.
    let passed = reply(engine.handle(peer.connection, key(peer.revision, 1, typed("¥"), true)));
    assert!(!passed.consumed);
    assert!(passed.commit.is_none());
    assert!(passed.preedit.unwrap().segments.is_empty());
    assert_eq!(count(&calls, "key"), 0);
    assert_eq!(count(&calls, "reset"), 0);
    assert!(engine.worker_healthy());
    engine
        .handle(
            peer.connection,
            ack(
                &KeyReply {
                    preedit: None,
                    ..passed
                },
                true,
            ),
        )
        .unwrap();
    assert!(!engine.composing());
    let typed = reply(engine.handle(
        peer.connection,
        key(passed.revision.unwrap(), 2, typed("か"), false),
    ));
    assert_eq!(reading(typed.preedit.as_ref().unwrap()), "か");
}

#[test]
fn a_slow_close_with_a_pending_commit_ends_before_a_queued_connection_expires() {
    let slow = Arc::new(Mutex::new(SlowClose::default()));
    let mut engine = Engine::new(
        Backend {
            slow_close: Some(slow.clone()),
            ..Default::default()
        },
        None,
    );
    let peer = open(&mut engine, CURRENT_VERSION);
    let first = reply(engine.handle(peer.connection, key(peer.revision, 1, typed("か"), false)));
    engine.handle(peer.connection, ack(&first, true)).unwrap();
    let commit = reply(engine.handle(
        peer.connection,
        key(first.revision.unwrap(), 2, enter(), false),
    ));
    assert!(commit.commit.is_some());

    let start = Instant::now();
    let queued_until = start + Duration::from_millis(100) + QUEUE_TIMEOUT;
    engine.close(peer.connection);
    let slow = slow.lock().unwrap();
    let end = slow.now.unwrap();
    assert!(end < queued_until, "close took {:?}", end - start);
    let [Some(revert), Some(delete)] = slow.deadlines[..] else {
        panic!("expected deadlines for both worker calls");
    };
    assert_eq!(revert, delete);
    assert_eq!(end, delete);
    assert!((start + WORKER_TIMEOUT..=Instant::now() + WORKER_TIMEOUT).contains(&revert));
}

#[test]
fn closing_with_an_unacknowledged_commit_takes_back_what_the_worker_learned() {
    for acknowledged in [false, true] {
        let (mut engine, calls) = engine();
        let peer = open(&mut engine, CURRENT_VERSION);
        let typed =
            reply(engine.handle(peer.connection, key(peer.revision, 1, typed("か"), false)));
        engine.handle(peer.connection, ack(&typed, true)).unwrap();
        let committed = reply(engine.handle(
            peer.connection,
            key(typed.revision.unwrap(), 2, enter(), false),
        ));
        assert_eq!(committed.commit.as_ref().unwrap().value, "か");
        if acknowledged {
            engine
                .handle(peer.connection, ack(&committed, true))
                .unwrap();
        }
        calls.lock().unwrap().clear();
        // The frontend gave up waiting, or went away, and never acknowledged.
        engine.close(peer.connection);
        let expected: &[&str] = if acknowledged {
            &["delete"]
        } else {
            &["undo", "delete"]
        };
        assert_eq!(*calls.lock().unwrap(), expected);
    }
}

#[test]
fn resetting_a_context_reverts_only_its_unacknowledged_commit() {
    for (acknowledged, refuse_undo) in [(false, false), (true, false), (false, true)] {
        let backend = Backend {
            refuse_undo,
            ..Default::default()
        };
        let calls = backend.calls.clone();
        let mut engine = Engine::new(backend, None);
        let peer = open(&mut engine, CURRENT_VERSION);
        let input =
            reply(engine.handle(peer.connection, key(peer.revision, 1, typed("か"), false)));
        engine.handle(peer.connection, ack(&input, true)).unwrap();
        let commit = reply(engine.handle(
            peer.connection,
            key(input.revision.unwrap(), 2, enter(), false),
        ));
        assert_eq!(commit.commit.as_ref().unwrap().value, "か");
        if acknowledged {
            engine.handle(peer.connection, ack(&commit, true)).unwrap();
        }
        calls.lock().unwrap().clear();
        let reset = Request {
            body: Some(request::Body::Reset(Reset { context: 2 })),
        };
        let result = engine.handle(peer.connection, reset);
        if refuse_undo {
            assert_eq!(result, Err(failure::Code::Unavailable));
            assert_eq!(*calls.lock().unwrap(), ["undo", "delete"]);
            assert_eq!(
                engine.handle(peer.connection, ack(&commit, true)),
                Err(failure::Code::Stale)
            );
            assert!(engine.worker_healthy());
            continue;
        }
        let response = result.unwrap().unwrap();
        assert_eq!(response.body, Some(response::Body::Ack(true)));
        let expected: &[&str] = if acknowledged {
            &["reset"]
        } else {
            &["undo", "reset"]
        };
        assert_eq!(*calls.lock().unwrap(), expected);
        assert!(engine.handle(peer.connection, ack(&commit, true)).is_err());
        let fresh = Revision {
            context: 2,
            ..peer.revision
        };
        let next = reply(engine.handle(peer.connection, key(fresh, 1, typed("な"), false)));
        assert_eq!(reading(next.preedit.as_ref().unwrap()), "な");
    }
}
