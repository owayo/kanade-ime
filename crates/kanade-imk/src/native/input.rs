use kanade_ipc::{
    CandidateHandle, Context, Key, Privacy,
    frontend::{Client, Document, Transport},
};
use std::cell::RefCell;

pub(super) enum Input {
    Key(Key, Context),
    /// The choice and what the field is now.
    Select(CandidateHandle, Privacy),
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
            Input::Select(handle, privacy) => client.select(handle, privacy, self),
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
    use super::super::{MarkEcho, NSNotFound, NSRange, mark_matches};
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
                request::Body::Key(_) | request::Body::Poll(_) | request::Body::Restore(_) => {
                    response::Body::Key(self.selection.take().ok_or(io::ErrorKind::BrokenPipe)?)
                }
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
            key_policy: Some(KeyPolicySummary {
                enabled: true,
                composing: !reading.is_empty(),
                ..Default::default()
            }),
            preedit: (!reading.is_empty()).then(|| Preedit {
                segments: vec![Segment {
                    reading: reading.into(),
                    value: reading.into(),
                    ..Default::default()
                }],
                cursor_utf16: utf16_len(reading),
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
        shown: String,
        marked: String,
        unreadable: bool,
    }

    impl View {
        fn can_write(&self) -> bool {
            self.shown.is_empty()
                || mark_matches(
                    &self.shown,
                    utf16_len(&self.shown) as usize,
                    Some(NSRange::new(10, utf16_len(&self.marked) as usize)),
                    None,
                    |_| (!self.unreadable).then(|| self.marked.clone()),
                    || unreachable!(),
                )
        }
    }

    impl Document for View {
        fn apply(&mut self, reply: &KeyReply) -> bool {
            if self.reactivate_on_edit {
                self.reactivated = true;
            }
            if std::mem::take(&mut self.reject_once) || !self.can_write() {
                return false;
            }
            self.shown = reply.preedit.as_ref().map(surface).unwrap_or_default();
            self.marked.clone_from(&self.shown);
            self.row = reply
                .candidates
                .as_ref()
                .and_then(|page| page.items.first()?.handle);
            if let Some(commit) = &reply.commit {
                self.commits.push(commit.value.clone());
            }
            true
        }

        fn finish_reading(&mut self, reading: &str) -> bool {
            if !self.can_write() {
                return false;
            }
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
            self.shown.clear();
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
    fn host_edits_survive_keys_live_and_sentence_previews_restore_and_held_enter() {
        enum Edit {
            Key,
            Live,
            LiveScored,
            Sentence,
            Restore,
            Enter,
        }
        for edit in [
            Edit::Key,
            Edit::Live,
            Edit::LiveScored,
            Edit::Sentence,
            Edit::Restore,
            Edit::Enter,
        ] {
            let mut next = reply(2, "かな", None);
            next.preedit.as_mut().unwrap().segments[0].value = "仮名".into();
            if matches!(edit, Edit::Live | Edit::LiveScored) {
                next.candidates = None;
            }
            let held = matches!(edit, Edit::Restore | Edit::Enter);
            let (mut client, mut view) = open_page((!held).then_some(next));
            view.marked = "かに".into();
            let key = |special: SpecialKey| {
                Input::Key(
                    Key {
                        special: special as i32,
                        ..Default::default()
                    },
                    Context::default(),
                )
            };
            match edit {
                Edit::Key => assert!(view.dispatch(&mut client, key(SpecialKey::Space))),
                Edit::Live | Edit::LiveScored | Edit::Sentence => {
                    // Only an explicit conversion polls with visible rows.
                    // Both live edits leave the list closed.
                    let current = if matches!(edit, Edit::Sentence) {
                        reply(1, "かな", None).candidates.unwrap()
                    } else {
                        CandidatePage::default()
                    };
                    let page = CandidatePage {
                        candidate_revision: 1,
                        live_delay_ms: if matches!(edit, Edit::Live) { 100 } else { 0 },
                        refinement_pending: !matches!(edit, Edit::Live),
                        ..current
                    };
                    assert!(client.poll_with_preview(&page, &mut view).is_err());
                }
                Edit::Restore | Edit::Enter => {
                    assert!(view.dispatch(&mut client, key(SpecialKey::Down)));
                    assert!(client.is_held());
                    if matches!(edit, Edit::Restore) {
                        let mut restore = reply(1, "かな", None);
                        restore.candidates = None;
                        client
                            .reattach(Peer {
                                selection: Some(restore),
                            })
                            .unwrap();
                        assert!(view.dispatch(&mut client, key(SpecialKey::Space)));
                    } else {
                        assert!(view.dispatch(&mut client, key(SpecialKey::Enter)));
                    }
                }
            }
            assert!(client.edit_rejected());
            assert!(!view.return_client(&RefCell::new(None), client));
            assert!(view.discarded && view.row.is_none() && view.commits.is_empty());
            assert_eq!(view.marked, "かに");
        }
    }

    #[test]
    fn unreadable_and_matching_marks_allow_input_but_missing_or_resized_marks_do_not() {
        for unreadable in [true, false] {
            let (mut client, mut view) = open_page(Some(reply(2, "かなで", None)));
            view.unreadable = unreadable;
            assert!(view.dispatch(
                &mut client,
                Input::Key(
                    Key {
                        text: "d".into(),
                        ..Default::default()
                    },
                    Context::default()
                )
            ));
            assert_eq!(view.marked, "かなで");
        }
        let unexpected = || unreachable!();
        assert!(mark_matches(
            "𠮷",
            2,
            None,
            None,
            |_| unreachable!(),
            unexpected
        ));
        assert!(mark_matches(
            "𠮷",
            2,
            Some(NSRange::new(1, 2)),
            None,
            |_| Some("𠮷".into()),
            unexpected
        ));
        for range in [
            NSRange::new(NSNotFound as usize, 0),
            NSRange::new(NSNotFound as usize, 2),
            NSRange::new(usize::MAX, 2),
            NSRange::new(1, 1),
        ] {
            assert!(!mark_matches(
                "𠮷",
                2,
                Some(range),
                None,
                |_| unreachable!(),
                unexpected
            ));
        }
    }

    #[test]
    fn empty_substring_needs_the_mark_and_its_exact_utf16_caret() {
        let empty = |_| Some(String::new());
        let first = Some(NSRange::new(0, 1));
        assert!(mark_matches("s", 1, first, None, empty, || Some(
            NSRange::new(1, 0)
        )));
        assert!(!mark_matches("s", 2, first, None, empty, || unreachable!()));

        let mark = Some(NSRange::new(7, 3));
        let caret = || Some(NSRange::new(9, 0));
        assert!(mark_matches("𠮷野", 2, mark, None, empty, caret));
        for selection in [
            None,
            Some(NSRange::new(NSNotFound as usize, 0)),
            Some(NSRange::new(8, 0)),
            Some(NSRange::new(9, 1)),
        ] {
            assert!(!mark_matches("𠮷野", 2, mark, None, empty, || selection));
        }
        for actual in ["𠮷", "𠮷田"] {
            assert!(!mark_matches(
                "𠮷野",
                2,
                mark,
                None,
                |_| Some(actual.into()),
                || unreachable!()
            ));
        }
    }

    #[test]
    fn stale_document_must_match_the_immediate_post_write_observation() {
        let range = NSRange::new(0, 2);
        for actual in ["ab", "  ", "x", ""] {
            for selection in [NSRange::new(19, 0), NSRange::new(1, 0), NSRange::new(8, 3)] {
                let echo = MarkEcho::new(range, actual, selection).unwrap();
                let check = |range, text: &str, selected| {
                    mark_matches(
                        "さい",
                        2,
                        Some(range),
                        Some(echo),
                        |_| Some(text.into()),
                        || selected,
                    )
                };
                assert!(check(range, actual, Some(selection)));
                assert!(check(range, "さい", Some(selection)));
                assert!(!check(range, "別字", Some(selection)));
                assert!(!check(range, actual, Some(NSRange::new(20, 0))));
                assert!(!check(range, actual, Some(NSRange::new(8, 4))));
                assert!(!check(range, actual, None));
                assert!(!check(NSRange::new(6, 2), actual, Some(selection)));
                assert!(!check(NSRange::new(0, 1), actual, Some(selection)));
                assert!(!check(
                    NSRange::new(NSNotFound as usize, 0),
                    actual,
                    Some(selection)
                ));
            }
        }
    }

    #[test]
    fn echo_rejects_unavailable_or_overflowing_selections_and_overlong_reads() {
        let range = NSRange::new(3, 2);
        assert!(MarkEcho::new(range, "ab", NSRange::new(NSNotFound as usize, 0)).is_none());
        assert!(MarkEcho::new(range, "ab", NSRange::new(9, usize::MAX)).is_none());
        assert!(MarkEcho::new(range, "𠮷野", NSRange::new(5, 0)).is_none());
        let selected = NSRange::new(5, 0);
        let prior = MarkEcho::new(range, "𠮷", selected);
        assert!(mark_matches(
            "あい",
            2,
            Some(range),
            prior,
            |_| Some("𠮷".into()),
            || Some(selected)
        ));
        assert!(!mark_matches(
            "あい",
            2,
            Some(range),
            None,
            |_| Some("𠮷".into()),
            || Some(selected)
        ));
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
                assert!(view.dispatch(
                    &mut client,
                    Input::Select(view.row.unwrap(), Privacy::Normal)
                ));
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
            assert!(view.dispatch(&mut old, Input::Select(view.row.unwrap(), Privacy::Normal)));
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
                Input::Select(view.row.unwrap(), Privacy::Normal)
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
            assert!(view.dispatch(
                &mut client,
                Input::Select(view.row.unwrap(), Privacy::Normal)
            ));
            assert!(!client.is_held());
            assert_eq!(view.commits, [commit]);
            assert_eq!(
                view.row.map(|row| row.candidate_revision),
                (!remaining.is_empty()).then_some(2)
            );
        }
    }
}
