use kanade_ipc::{
    CandidateHandle, Context, Key,
    frontend::{Client, Document, Transport},
};
use std::cell::RefCell;

pub(super) enum Input {
    Key(Key, Context),
    Select(CandidateHandle),
}

pub(super) trait CandidateDocument: Document + Sized {
    fn hide_candidates(&mut self);
    fn is_current(&self) -> bool;
    fn discard_mark(&mut self);

    /// IMK can reactivate a controller from inside a document callback.
    /// Never replace a newer connection or clear its UI on the way out.
    fn return_client<T: Transport>(
        &mut self,
        slot: &RefCell<Option<Client<T>>>,
        client: Client<T>,
    ) -> bool {
        if !self.is_current() {
            return false;
        }
        let Ok(mut stored) = slot.try_borrow_mut() else {
            return false;
        };
        if stored.is_some() {
            return false;
        }
        if client.edit_rejected() {
            drop(stored);
            self.discard_mark();
            self.hide_candidates();
            return false;
        }
        *stored = Some(client);
        true
    }

    fn dispatch(&mut self, client: &mut Client<impl Transport>, input: Input) -> bool {
        let consumed = match input {
            Input::Key(key, context) => client.deliver(key, context, self),
            Input::Select(handle) => client.select(handle, self),
        };
        // A held reading survives a disconnect, but its candidate handles do not.
        // Otherwise apply() already displayed the page for any remaining reading.
        if client.is_held() && self.is_current() {
            self.hide_candidates();
        }
        consumed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_ipc::*;
    use std::io;

    struct Peer {
        selection: Option<KeyReply>,
    }

    impl Transport for Peer {
        fn exchange(&mut self, request: &Request) -> io::Result<Response> {
            let body = match request.body.as_ref().unwrap() {
                request::Body::Hello(_) => response::Body::Welcome(Welcome {
                    version: CURRENT_VERSION,
                    connection: 1,
                    ..Default::default()
                }),
                request::Body::Key(key) if key.event_seq == 1 => {
                    response::Body::Key(reply(1, "かな", None))
                }
                request::Body::Key(_) => return Err(io::ErrorKind::BrokenPipe.into()),
                request::Body::Select(select) => {
                    assert_eq!(select.handle.unwrap().candidate_revision, 1);
                    response::Body::Key(self.selection.take().ok_or(io::ErrorKind::BrokenPipe)?)
                }
                _ => panic!("unexpected exchange"),
            };
            Ok(Response { body: Some(body) })
        }

        fn notify(&mut self, request: &Request) -> io::Result<()> {
            assert!(matches!(request.body, Some(request::Body::Ack(_))));
            Ok(())
        }
    }

    fn reply(seq: u64, reading: &str, commit: Option<&str>) -> KeyReply {
        KeyReply {
            revision: Some(Revision {
                connection: 1,
                context: 1,
                composition: seq,
            }),
            event_seq: seq,
            consumed: true,
            preedit: (!reading.is_empty()).then(|| Preedit {
                segments: vec![Segment {
                    reading: reading.into(),
                    value: reading.into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            candidates: (!reading.is_empty()).then(|| CandidatePage {
                candidate_revision: seq,
                total: 1,
                items: vec![CandidateItem {
                    handle: Some(CandidateHandle {
                        session_epoch: 1,
                        candidate_revision: seq,
                        slot: 0,
                    }),
                    value: reading.into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            commit: commit.map(|value| Commit {
                value: value.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[derive(Default)]
    struct View {
        row: Option<CandidateHandle>,
        commits: Vec<String>,
        reject_once: bool,
        reactivate_on_edit: bool,
        reactivated: bool,
        discarded: bool,
    }

    impl Document for View {
        fn apply(&mut self, reply: &KeyReply) -> bool {
            if self.reactivate_on_edit {
                self.reactivated = true;
            }
            if std::mem::take(&mut self.reject_once) {
                return false;
            }
            self.row = reply
                .candidates
                .as_ref()
                .and_then(|page| page.items[0].handle);
            if let Some(commit) = &reply.commit {
                self.commits.push(commit.value.clone());
            }
            true
        }

        fn finish_reading(&mut self, reading: &str) -> bool {
            self.commits.push(reading.into());
            true
        }
    }

    impl CandidateDocument for View {
        fn is_current(&self) -> bool {
            !self.reactivated
        }

        fn discard_mark(&mut self) {
            self.discarded = true;
        }

        fn hide_candidates(&mut self) {
            self.row = None;
        }
    }

    fn open_page(selection: Option<KeyReply>) -> (Client<Peer>, View) {
        let mut client = Client::connect(Peer { selection }).unwrap();
        let mut view = View::default();
        let key = Key {
            text: "a".into(),
            ..Default::default()
        };
        assert!(view.dispatch(&mut client, Input::Key(key, Context::default())));
        assert_eq!(view.row.unwrap().candidate_revision, 1);
        (client, view)
    }

    #[test]
    fn rejected_edit_drops_the_client_and_the_next_key_starts_fresh() {
        for click in [false, true] {
            let slot = RefCell::new(None);
            let mut view = View {
                reject_once: true,
                ..View::default()
            };
            let mut client = Client::connect(Peer {
                selection: Some(reply(2, "", Some("仮名"))),
            })
            .unwrap();
            let key = || {
                Input::Key(
                    Key {
                        text: "k".into(),
                        ..Default::default()
                    },
                    Context::default(),
                )
            };
            if click {
                view.reject_once = false;
                assert!(view.dispatch(&mut client, key()));
                view.reject_once = true;
                assert!(view.dispatch(&mut client, Input::Select(view.row.unwrap())));
            } else {
                assert!(view.dispatch(&mut client, key()));
            }
            assert!(client.edit_rejected());
            assert!(!view.return_client(&slot, client));
            assert!(slot.borrow().is_none() && view.discarded && view.row.is_none());
            let mut fresh = Client::connect(Peer { selection: None }).unwrap();
            assert!(view.dispatch(&mut fresh, key()));
            assert!(view.return_client(&slot, fresh));
            assert_eq!(view.row.unwrap().candidate_revision, 1);
            assert!(view.commits.is_empty());
        }
    }

    #[test]
    fn an_old_client_cannot_replace_a_reentrant_connection_or_clear_its_page() {
        for reactivated in [false, true] {
            let (mut old, mut view) = open_page(Some(reply(2, "", Some("仮名"))));
            view.reject_once = true;
            view.reactivate_on_edit = reactivated;
            assert!(view.dispatch(&mut old, Input::Select(view.row.unwrap())));
            let slot = RefCell::new(Some(Client::connect(Peer { selection: None }).unwrap()));
            assert!(!view.return_client(&slot, old));
            assert!(slot.borrow().as_ref().unwrap().is_connected());
            assert!(!view.discarded && view.row.is_some());
            let mut fresh = slot.borrow_mut().take().unwrap();
            let mut next = View::default();
            assert!(next.dispatch(
                &mut fresh,
                Input::Key(
                    Key {
                        text: "k".into(),
                        ..Default::default()
                    },
                    Context::default()
                )
            ));
            assert_eq!(next.row.unwrap().candidate_revision, 1);

            let (old, _) = open_page(None);
            assert_eq!(view.return_client(&slot, old), !reactivated);
        }
    }

    #[test]
    fn a_disconnect_on_click_or_key_hides_the_page_but_keeps_the_reading() {
        for click in [true, false] {
            let (mut client, mut view) = open_page(None);
            let input = if click {
                Input::Select(view.row.unwrap())
            } else {
                let key = Key {
                    special: SpecialKey::Down as i32,
                    ..Default::default()
                };
                Input::Key(key, Context::default())
            };
            assert!(view.dispatch(&mut client, input));
            assert!(client.is_held());
            assert!(view.row.is_none());
            assert!(view.commits.is_empty());
            let enter = Key {
                special: SpecialKey::Enter as i32,
                ..Default::default()
            };
            assert!(view.dispatch(&mut client, Input::Key(enter, Context::default())));
            assert_eq!(view.commits, ["かな"]);
        }
    }

    #[test]
    fn a_successful_click_uses_the_page_returned_with_the_commit() {
        for (remaining, commit) in [("", "仮名"), ("な", "蚊")] {
            let (mut client, mut view) = open_page(Some(reply(2, remaining, Some(commit))));
            assert!(view.dispatch(&mut client, Input::Select(view.row.unwrap())));
            assert!(!client.is_held());
            assert_eq!(view.commits, [commit]);
            assert_eq!(
                view.row.map(|row| row.candidate_revision),
                (!remaining.is_empty()).then_some(2)
            );
        }
    }
}
