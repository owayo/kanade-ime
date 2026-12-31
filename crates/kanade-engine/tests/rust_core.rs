// SPDX-License-Identifier: MIT
//! One private session, with the entire reading exposed as one segment.
#![forbid(unsafe_code)]

use kanade_composer::Composer;
use kanade_converter::{Dictionary, convert};
use kanade_engine::Engine;
use kanade_ipc::{failure::Code, *};
use kanade_mozc::{ConversionEngine, Error, FocusCandidate, Result, SessionId, Snapshot};
use std::{cell::Cell, io};

struct RustCore<'a> {
    composer: Composer,
    dictionary: Dictionary,
    candidates: Vec<FocusCandidate>,
    selected: usize,
    calls: &'a Cell<usize>,
}

impl RustCore<'_> {
    fn snapshot(&self) -> Snapshot {
        let value = self.candidates.get(self.selected).map_or_else(
            || self.composer.preedit(),
            |candidate| candidate.value.clone(),
        );
        let width = utf16_len(&value);
        Snapshot {
            consumed: true,
            converting: !self.candidates.is_empty(),
            selected: self.selected,
            candidates: self.candidates.clone(),
            preedit: Preedit {
                cursor_utf16: width,
                segments: vec![Segment {
                    reading: self.composer.reading(),
                    value,
                    value_utf16: width,
                    focused: true,
                }],
            },
            ..Default::default()
        }
    }
}

impl ConversionEngine for RustCore<'_> {
    fn create_session(&mut self) -> Result<SessionId> {
        Ok(SessionId::scripted(1))
    }

    fn delete_session(&mut self, id: SessionId) -> Result<()> {
        self.reset(id)
    }

    fn reset(&mut self, _: SessionId) -> Result<()> {
        self.composer.clear();
        self.candidates.clear();
        self.selected = 0;
        Ok(())
    }

    fn set_privacy(&mut self, privacy: Privacy) -> Result<()> {
        match privacy {
            Privacy::Unknown | Privacy::Private => Ok(()),
            _ => Err(Error::Protocol),
        }
    }

    fn key(&mut self, _: SessionId, key: &Key, _: &str) -> Result<Snapshot> {
        self.calls.set(self.calls.get() + 1);
        if key.modifiers != 0 || !self.candidates.is_empty() {
            return Err(Error::Protocol);
        }
        match key.special() {
            SpecialKey::None => {
                let ch = key.text.parse::<char>().map_err(|_| Error::Protocol)?;
                self.composer.push(ch).map_err(|_| Error::Protocol)?;
            }
            SpecialKey::Space => {
                let reading = self.composer.reading();
                let result = convert(&self.dictionary, &reading, 9).map_err(|_| Error::Protocol)?;
                if result.truncated || result.candidates.is_empty() {
                    return Err(Error::Protocol);
                }
                self.candidates = result
                    .candidates
                    .into_iter()
                    .map(|candidate| FocusCandidate {
                        reading: reading.clone(),
                        value: candidate.surface,
                        annotation: String::new(),
                        transliteration: false,
                        history_deletable: false,
                    })
                    .collect();
            }
            _ => return Err(Error::Protocol),
        }
        Ok(self.snapshot())
    }

    fn select(&mut self, _: SessionId, value: &str) -> Result<Snapshot> {
        self.calls.set(self.calls.get() + 1);
        self.selected = self
            .candidates
            .iter()
            .position(|candidate| candidate.value == value)
            .ok_or(Error::StaleCandidate)?;
        Ok(self.snapshot())
    }

    fn submit(&mut self, id: SessionId) -> Result<Snapshot> {
        self.calls.set(self.calls.get() + 1);
        let selected = self
            .candidates
            .get(self.selected)
            .ok_or(Error::StaleCandidate)?;
        let commit = Commit {
            reading: selected.reading.clone(),
            value: selected.value.clone(),
            words: vec![Word {
                reading: selected.reading.clone(),
                value: selected.value.clone(),
            }],
            ..Default::default()
        };
        self.reset(id)?;
        Ok(Snapshot {
            consumed: true,
            commit: Some(commit),
            ..Default::default()
        })
    }

    fn add_history(&mut self, _: &str, _: &str) -> Result<()> {
        Err(Error::HistoryRejected)
    }

    fn delete_candidate_history(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
        Err(Error::StaleCandidate)
    }

    fn undo_learning(&mut self, _: SessionId) -> Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }

    fn sync(&mut self) -> Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }
}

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

fn send(engine: &mut Engine<RustCore<'_>>, id: u64, request: Request) -> KeyReply {
    let response = engine.handle(id, request.clone()).unwrap();
    assert!(engine.handle(id, request).unwrap() == response);
    let Some(response::Body::Key(reply)) = response.unwrap().body else {
        panic!("expected a key reply");
    };
    assert!(reply.consumed);
    reply
}

fn converted(calls: &Cell<usize>) -> (Engine<RustCore<'_>>, KeyReply, CandidateHandle) {
    let words = "あい\t1\t1\t20\t藍\nあい\t1\t1\t10\t愛\n";
    let backend = RustCore {
        composer: Composer::default(),
        dictionary: Dictionary::parse("2\n0\n0\n0\n0\n", &[words]).unwrap(),
        candidates: vec![],
        selected: 0,
        calls,
    };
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
    assert_eq!(calls.get(), 3);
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
    let calls = Cell::new(0);
    let (mut engine, space, handle) = converted(&calls);
    let id = space.revision.unwrap().connection;
    let selected = send(&mut engine, id, select(&space, handle, false));
    assert!(selected.commit.is_none());
    assert!(surface(selected.preedit.as_ref().unwrap()) == "藍");
    engine.handle(id, ack(&selected, true)).unwrap();

    // Only the handle is old. The revision and event sequence are current.
    let stale = select(&selected, handle, true);
    assert_eq!(engine.handle(id, stale), Err(Code::Stale));
    assert_eq!(calls.get(), 4);
    let enter = key(selected.revision.unwrap(), 5, "", SpecialKey::Enter);
    let reply = send(&mut engine, id, enter);
    assert_eq!(calls.get(), 6); // submit_selected calls select and submit once each.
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
fn rejected_document_edit_invalidates_even_the_cached_commit() {
    let calls = Cell::new(0);
    let (mut engine, space, handle) = converted(&calls);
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
    assert_eq!(calls.get(), 5);
}
