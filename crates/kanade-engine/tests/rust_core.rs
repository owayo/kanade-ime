// SPDX-License-Identifier: MIT
//! Exercise the same session used by the engine process, including retries.
#![forbid(unsafe_code)]

use kanade_converter::Dictionary;
use kanade_engine::{Engine, rust_backend::RustBackend};
use kanade_ipc::{failure::Code, *};

fn key(revision: Revision, event_seq: u64, text: &str, special: SpecialKey) -> Request {
    Request {
        body: Some(request::Body::Key(KeyRequest {
            revision: Some(revision),
            event_seq,
            key: Some(Key {
                text: text.into(),
                special: special as i32,
                ..Default::default()
            }),
            context: Some(Context {
                privacy: Privacy::Private as i32,
                ..Default::default()
            }),
            passed_through: false,
        })),
    }
}

fn select(after: &KeyReply, handle: CandidateHandle, submit: bool) -> Request {
    Request {
        body: Some(request::Body::Select(SelectRequest {
            revision: after.revision,
            event_seq: after.event_seq + 1,
            handle: Some(handle),
            submit,
            privacy: Privacy::Private as i32,
        })),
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

fn send(engine: &mut Engine<RustBackend>, id: u64, request: Request) -> KeyReply {
    let response = engine.handle(id, request.clone()).unwrap();
    assert!(engine.handle(id, request).unwrap() == response);
    let Some(response::Body::Key(reply)) = response.unwrap().body else {
        panic!("expected a key reply");
    };
    assert!(reply.consumed);
    reply
}

fn converted() -> (Engine<RustBackend>, KeyReply, CandidateHandle) {
    let words = "あい\t1\t1\t20\t藍\nあい\t1\t1\t10\t愛\n";
    let backend = RustBackend::new(Dictionary::parse("2\n0\n0\n0\n0\n", &[words]).unwrap());
    let mut engine = Engine::new(backend, None);
    let id = engine
        .open(&Hello {
            min_version: SELECT_PRIVACY_VERSION,
            max_version: SELECT_PRIVACY_VERSION,
            ..Default::default()
        })
        .unwrap()
        .connection;
    let mut rev = Revision {
        connection: id,
        context: 1,
        composition: 0,
    };
    for (seq, text, expected) in [(1, "a", "あ"), (2, "i", "あい")] {
        let reply = send(&mut engine, id, key(rev, seq, text, SpecialKey::None));
        assert!(reply.commit.is_none());
        assert!(surface(reply.preedit.as_ref().unwrap()) == expected);
        rev = reply.revision.unwrap();
        engine.handle(id, ack(&reply, true)).unwrap();
    }
    let space = send(&mut engine, id, key(rev, 3, "", SpecialKey::Space));
    assert!(space.commit.is_none());
    assert!(surface(space.preedit.as_ref().unwrap()) == "愛");
    let page = space.candidates.as_ref().unwrap();
    let item = page.items.iter().find(|item| item.value == "藍").unwrap();
    assert!(item.reading == "あい");
    let handle = item.handle.unwrap();
    engine.handle(id, ack(&space, true)).unwrap();
    (engine, space, handle)
}

#[test]
fn selection_survives_a_stale_handle_and_commit_retries() {
    let (mut engine, space, handle) = converted();
    let id = space.revision.unwrap().connection;
    let selected = send(&mut engine, id, select(&space, handle, false));
    assert!(selected.commit.is_none());
    assert!(surface(selected.preedit.as_ref().unwrap()) == "藍");
    engine.handle(id, ack(&selected, true)).unwrap();

    // Only the handle is old. The revision and event sequence are current.
    let stale = select(&selected, handle, true);
    assert_eq!(engine.handle(id, stale), Err(Code::Stale));
    let enter = key(selected.revision.unwrap(), 5, "", SpecialKey::Enter);
    let reply = send(&mut engine, id, enter);
    let commit = reply.commit.as_ref().unwrap();
    assert!(commit.reading == "あい" && commit.value == "藍");
    assert!(reply.preedit.as_ref().unwrap().segments.is_empty());
    assert!(reply.candidates.is_none());

    let conflict = key(selected.revision.unwrap(), 5, "i", SpecialKey::None);
    assert_eq!(engine.handle(id, conflict), Err(Code::Sequence));
    let mut wrong_revision = selected;
    wrong_revision.event_seq = reply.event_seq;
    assert_eq!(
        engine.handle(id, ack(&wrong_revision, true)),
        Err(Code::Stale)
    );
    let next = key(reply.revision.unwrap(), 6, "i", SpecialKey::None);
    assert_eq!(engine.handle(id, next.clone()), Err(Code::Sequence));
    for _ in 0..2 {
        assert!(engine.handle(id, ack(&reply, true)).unwrap().is_none());
    }
    let fresh = send(&mut engine, id, next);
    assert!(fresh.commit.is_none());
    assert!(surface(fresh.preedit.as_ref().unwrap()) == "い");
    engine.handle(id, ack(&fresh, true)).unwrap();
}

#[test]
fn recovery_ends_every_session_without_replaying_an_edit() {
    let (mut engine, space, handle) = converted();
    let id = space.revision.unwrap().connection;
    engine.recover_worker();
    // The displayed conversion and its handle belong to a session that is gone.
    let click = select(&space, handle, true);
    assert_eq!(engine.handle(id, click), Err(Code::Stale));
    let enter = key(space.revision.unwrap(), 4, "", SpecialKey::Enter);
    assert_eq!(engine.handle(id, enter), Err(Code::Stale));
    // A new connection starts an empty reading with the same converter.
    let fresh = engine
        .open(&Hello {
            min_version: SELECT_PRIVACY_VERSION,
            max_version: SELECT_PRIVACY_VERSION,
            ..Default::default()
        })
        .unwrap()
        .connection;
    assert!(fresh != id);
    let revision = Revision {
        connection: fresh,
        context: 1,
        composition: 0,
    };
    let reply = send(&mut engine, fresh, key(revision, 1, "a", SpecialKey::None));
    assert!(reply.commit.is_none());
    assert!(surface(reply.preedit.as_ref().unwrap()) == "あ");
}

#[test]
fn rejected_document_edit_invalidates_even_the_cached_commit() {
    let (mut engine, space, handle) = converted();
    let id = space.revision.unwrap().connection;
    let click = select(&space, handle, true);
    let reply = send(&mut engine, id, click.clone());
    assert!(reply.commit.as_ref().unwrap().value == "藍");
    assert_eq!(
        engine.handle(id, ack(&reply, false)),
        Err(Code::Unavailable)
    );
    assert_eq!(engine.handle(id, click), Err(Code::Stale));
    assert_eq!(engine.handle(id, ack(&reply, true)), Err(Code::Stale));
}
