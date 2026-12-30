use kanade_ipc::{frontend::*, *};
use std::{cell::RefCell, collections::VecDeque, io, rc::Rc};

#[derive(Default)]
struct Calls {
    exchanges: Vec<Request>,
    notifications: Vec<Request>,
    fail_next_notify: bool,
}
struct Script {
    responses: VecDeque<io::Result<Response>>,
    calls: Rc<RefCell<Calls>>,
}
impl Transport for Script {
    fn exchange(&mut self, request: &Request) -> io::Result<Response> {
        self.calls.borrow_mut().exchanges.push(request.clone());
        if let Some(request::Body::Hello(hello)) = &request.body {
            return Ok(Response {
                body: Some(response::Body::Welcome(Welcome {
                    version: negotiate(hello).expect("compatible input protocol"),
                    connection: 7,
                    ..Default::default()
                })),
            });
        }
        self.responses
            .pop_front()
            .unwrap_or_else(|| Err(io::ErrorKind::BrokenPipe.into()))
    }
    fn notify(&mut self, request: &Request) -> io::Result<()> {
        let mut calls = self.calls.borrow_mut();
        calls.notifications.push(request.clone());
        if std::mem::take(&mut calls.fail_next_notify) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }
}
#[derive(Default)]
struct Doc {
    edits: usize,
    shown: Option<CandidatePage>,
    reject: bool,
    recovered: Vec<String>,
}
impl Document for Doc {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        self.edits += 1;
        if self.reject {
            return false;
        }
        self.shown.clone_from(&reply.candidates);
        true
    }
    fn finish_reading(&mut self, reading: &str) -> bool {
        self.recovered.push(reading.into());
        true
    }
}
fn revision() -> Revision {
    Revision {
        connection: 7,
        context: 1,
        composition: 1,
    }
}
fn page(revision: u64) -> CandidatePage {
    CandidatePage {
        candidate_revision: revision,
        total: 3,
        selected: 0,
        font_size: 17.0,
        footer: "はる".into(),
        refinement_pending: revision == 1,
        items: ["春", "張る", "貼る"]
            .into_iter()
            .enumerate()
            .map(|(slot, text)| CandidateItem {
                handle: Some(CandidateHandle {
                    session_epoch: 7,
                    candidate_revision: revision,
                    slot: slot as u32,
                }),
                value: text.into(),
                reading: "はる".into(),
                source: CandidateSource::Mozc as i32,
                number: slot as u32 + 1,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}
fn update(page: Option<CandidatePage>, pending: bool, revision: Revision) -> Response {
    Response {
        body: Some(response::Body::Candidates(CandidateUpdate {
            revision: Some(revision),
            candidates: page,
            pending,
            ..Default::default()
        })),
    }
}
fn prepared(responses: Vec<io::Result<Response>>) -> (Client<Script>, Doc, Rc<RefCell<Calls>>) {
    let first = Response {
        body: Some(response::Body::Key(KeyReply {
            revision: Some(revision()),
            event_seq: 1,
            state_revision: 1,
            consumed: true,
            preedit: Some(Preedit {
                segments: vec![Segment {
                    reading: "はる".into(),
                    value: "春".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            candidates: Some(page(1)),
            key_policy: Some(KeyPolicySummary {
                composing: true,
                enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        })),
    };
    let calls = Rc::new(RefCell::new(Calls::default()));
    let mut client = Client::connect(Script {
        responses: std::iter::once(Ok(first)).chain(responses).collect(),
        calls: calls.clone(),
    })
    .unwrap();
    let mut doc = Doc::default();
    assert!(client.key(Key::default(), Context::default(), false, &mut doc));
    (client, doc, calls)
}

fn reranked_page() -> CandidatePage {
    let mut next = page(2);
    next.items.swap(1, 2);
    for (slot, item) in next.items.iter_mut().enumerate() {
        item.handle.as_mut().unwrap().slot = slot as u32;
        item.number = slot as u32 + 1;
    }
    next
}

#[test]
fn refinement_polls_cover_the_score_lifetime_without_changing_live_preview_delay() {
    let mut pending = page(1);
    assert_eq!(pending.poll_interval_ms(), Some(30));
    assert_eq!(CandidatePage::REFINEMENT_POLLS, 24);
    pending.live_delay_ms = 180;
    assert_eq!(pending.poll_interval_ms(), Some(180));
    assert_eq!(page(2).poll_interval_ms(), None);
}

#[test]
fn candidate_updates_do_not_edit_acknowledge_or_consume_a_key_sequence() {
    let next = reranked_page();
    let (mut client, mut doc, calls) =
        prepared(vec![Ok(update(Some(next.clone()), false, revision()))]);
    assert_eq!(client.poll_candidates(&page(1)).unwrap(), Some(next));
    assert_eq!(doc.edits, 1);
    assert!(doc.recovered.is_empty());
    assert_eq!(calls.borrow().notifications.len(), 1);
    // A following event must still use sequence 2, irrespective of polling.
    client.key(Key::default(), Context::default(), false, &mut doc);
    let calls = calls.borrow();
    assert!(matches!(
        calls.exchanges[2].body,
        Some(request::Body::Poll(_))
    ));
    assert!(matches!(&calls.exchanges[3].body, Some(request::Body::Key(k)) if k.event_seq == 2));
}

#[test]
fn suggestions_never_request_or_replace_a_refinement() {
    let mut suggestion = page(1);
    suggestion.suggestion = true;
    let mut forged = page(2);
    forged.suggestion = true;
    let (mut client, mut doc, calls) = prepared(vec![Ok(update(Some(forged), false, revision()))]);
    assert_eq!(
        client.poll_with_preview(&suggestion, &mut doc).unwrap(),
        PreviewPoll::Ignored
    );
    assert_eq!(calls.borrow().exchanges.len(), 2);
    assert!(client.poll_candidates(&page(1)).is_err());
    assert_eq!(doc.edits, 1);
}

#[test]
fn another_contexts_update_is_ignored() {
    let (mut client, doc, _) = prepared(vec![Ok(update(
        Some(page(2)),
        false,
        Revision {
            context: 2,
            ..revision()
        },
    ))]);
    assert!(client.poll_candidates(&page(1)).unwrap().is_none());
    assert!(client.is_connected());
    assert_eq!(doc.edits, 1);
}

#[test]
fn generated_or_replaced_candidates_are_rejected_without_a_document_edit() {
    let mut forged = page(2);
    forged.items[1].value = "別の語".into();
    let (mut client, doc, _) = prepared(vec![Ok(update(Some(forged), false, revision()))]);
    assert!(client.poll_candidates(&page(1)).is_err());
    assert!(!client.is_connected());
    assert_eq!(doc.edits, 1);
    assert!(doc.recovered.is_empty());
}

#[test]
fn reranking_cannot_move_the_selected_candidate() {
    let mut next = page(2);
    next.items.swap(0, 1);
    for (slot, item) in next.items.iter_mut().enumerate() {
        item.handle.as_mut().unwrap().slot = slot as u32;
        item.number = slot as u32 + 1;
    }
    let (mut client, doc, _) = prepared(vec![Ok(update(Some(next), false, revision()))]);
    assert!(client.poll_candidates(&page(1)).is_err());
    assert!(!client.is_connected());
    assert_eq!(doc.edits, 1);
    assert!(doc.recovered.is_empty());
}

#[test]
fn pending_and_finished_responses_control_polling_without_replacing_handles() {
    let (mut client, _, calls) = prepared(vec![
        Ok(update(None, true, revision())),
        Ok(update(None, false, revision())),
    ]);
    assert!(client.poll_candidates(&page(1)).unwrap().is_none());
    let finished = client.poll_candidates(&page(1)).unwrap().unwrap();
    assert!(!finished.refinement_pending);
    assert_eq!(finished.candidate_revision, 1);
    assert!(client.poll_candidates(&finished).unwrap().is_none());
    assert_eq!(calls.borrow().exchanges.len(), 4);
}

#[test]
fn status_updates_preserve_candidates_and_report_the_actual_outcome() {
    let current = page(1);
    assert_eq!(current.status_line(), "1 / 3　AI 評価中…");
    for (outcome, label) in [
        (RefinementOutcome::Evaluated, "AI 評価済み"),
        (RefinementOutcome::Unavailable, "AI 評価できず・通常候補"),
        (RefinementOutcome::TimedOut, "AI 時間切れ・通常候補"),
        (
            RefinementOutcome::SetupRequired,
            "AI は設定が必要・通常候補",
        ),
        (RefinementOutcome::Unspecified, "通常候補"),
    ] {
        let response = Response {
            body: Some(response::Body::Candidates(CandidateUpdate {
                revision: Some(revision()),
                refinement_outcome: outcome as i32,
                ..Default::default()
            })),
        };
        let (mut client, doc, _) = prepared(vec![Ok(response)]);
        let finished = client.poll_candidates(&current).unwrap().unwrap();
        assert_eq!(finished.items, current.items);
        assert_eq!(finished.status_line(), format!("1 / 3　{label}"));
        assert_eq!(doc.edits, 1);
    }
}

fn preview_reply(value: &str) -> KeyReply {
    KeyReply {
        event_seq: 2,
        state_revision: 2,
        revision: Some(Revision {
            composition: 2,
            ..revision()
        }),
        consumed: true,
        preedit: Some(Preedit {
            segments: vec![Segment {
                reading: "はる".into(),
                value: value.into(),
                value_utf16: 1,
                ..Default::default()
            }],
            cursor_utf16: 1,
        }),
        key_policy: Some(KeyPolicySummary {
            composing: true,
            enabled: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn sentence_preview() -> Response {
    let mut next = page(2);
    next.items[0].source = CandidateSource::Llm as i32;
    next.items[0].value = "晴".into();
    let mut reply = preview_reply(&next.items[0].value);
    reply.candidates = Some(next);
    Response {
        body: Some(response::Body::Key(reply)),
    }
}

#[test]
fn failed_preview_ack_reports_disconnect_and_holds_the_reading_without_replay() {
    let (mut client, mut doc, calls) = prepared(vec![Ok(sentence_preview())]);
    calls.borrow_mut().fail_next_notify = true;
    let result = client.poll_with_preview(&page(1), &mut doc);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotConnected);
    assert!(!client.is_connected());
    assert!(client.is_held());
    assert!(!client.edit_rejected());
    assert!(doc.recovered.is_empty());

    // The native document may have shown these handles before the ACK failed.
    assert!(client.select(page(2).items[0].handle.unwrap(), Privacy::Normal, &mut doc));
    assert_eq!(
        client.poll_with_preview(&page(1), &mut doc).unwrap(),
        PreviewPoll::Ignored
    );
    assert!(!client.finish(&mut doc));
    assert_eq!(doc.recovered, ["はる"]);
    assert_eq!(doc.edits, 2);
    let calls = calls.borrow();
    assert_eq!(calls.exchanges.len(), 3);
    assert_eq!(calls.notifications.len(), 2);
    assert!(matches!(
        &calls.notifications[1].body,
        Some(request::Body::Ack(ack)) if ack.event_seq == 2 && ack.applied
    ));
}

#[test]
fn acknowledged_preview_allows_selection_at_the_new_revision() {
    let selection = Response {
        body: Some(response::Body::Key(KeyReply {
            event_seq: 3,
            revision: Some(Revision {
                composition: 3,
                ..revision()
            }),
            consumed: true,
            commit: Some(Commit {
                value: "晴".into(),
                ..Default::default()
            }),
            ..Default::default()
        })),
    };
    let (mut client, mut doc, calls) = prepared(vec![Ok(sentence_preview()), Ok(selection)]);
    let result = client.poll_with_preview(&page(1), &mut doc).unwrap();
    assert_eq!(result, PreviewPoll::Applied);
    // Even on the final tick, use only the handles installed by Document::apply.
    assert!(result.page_to_show(&page(1), true).is_none());
    let next = doc.shown.as_ref().unwrap();
    assert_eq!(next.items[0].value, "晴");
    assert!(client.is_connected());
    assert!(!client.is_held());
    assert_eq!(calls.borrow().notifications.len(), 2);
    let handle = next.items[0].handle.unwrap();
    assert_eq!(handle.candidate_revision, 2);
    assert!(client.select(handle, Privacy::Normal, &mut doc));
    assert_eq!(doc.edits, 3);
    assert!(matches!(
        &calls.borrow().exchanges[3].body,
        Some(request::Body::Select(s)) if s.event_seq == 3 && s.handle == Some(handle)
            && s.revision == Some(Revision { composition: 2, ..revision() })
    ));
}

#[test]
fn preview_poll_does_not_acknowledge_a_ranking_update() {
    let next = reranked_page();
    let (mut client, mut doc, calls) =
        prepared(vec![Ok(update(Some(next.clone()), false, revision()))]);
    assert_eq!(
        client
            .poll_with_preview(&page(1), &mut doc)
            .unwrap()
            .page_to_show(&page(1), true),
        Some(next)
    );
    assert_eq!(doc.edits, 1);
    assert_eq!(calls.borrow().notifications.len(), 1);
}

#[test]
fn only_pending_polls_can_expire_the_visible_page() {
    let current = page(1);
    let stale = Revision {
        context: 2,
        ..revision()
    };
    let (mut client, mut doc, calls) = prepared(vec![
        Ok(update(Some(page(2)), false, stale)),
        Ok(update(None, true, revision())),
        Ok(update(None, true, revision())),
        Ok(update(None, false, revision())),
    ]);
    for (expired, expected) in [
        (true, None),
        (false, None),
        (true, Some(RefinementOutcome::TimedOut)),
        (true, Some(RefinementOutcome::Unspecified)),
    ] {
        let result = client.poll_with_preview(&current, &mut doc).unwrap();
        let update = result.page_to_show(&current, expired);
        assert_eq!(
            update.as_ref().map(CandidatePage::refinement_outcome),
            expected
        );
        if let Some(page) = update {
            assert_eq!(page.items, current.items);
            assert_eq!(page.candidate_revision, current.candidate_revision);
            assert_eq!(page.poll_interval_ms(), None);
        }
    }
    assert_eq!(doc.edits, 1);
    assert_eq!(calls.borrow().notifications.len(), 1);
}

#[test]
fn rejected_preview_never_returns_a_page_or_replays_the_edit() {
    let (mut client, mut doc, calls) = prepared(vec![Ok(sentence_preview())]);
    doc.reject = true;
    assert!(client.poll_with_preview(&page(1), &mut doc).is_err());
    assert!(client.edit_rejected());
    assert!(!client.is_held());
    assert_eq!(
        client.poll_with_preview(&page(1), &mut doc).unwrap(),
        PreviewPoll::Ignored
    );
    assert_eq!(doc.edits, 2);
    assert_eq!(calls.borrow().notifications.len(), 2);
    assert!(matches!(
        &calls.borrow().notifications[1].body,
        Some(request::Body::Ack(ack)) if ack.event_seq == 2 && !ack.applied
    ));
}

#[test]
fn refused_preview_holds_only_a_verified_unchanged_surface() {
    for lost_ack in [false, true] {
        let (mut client, mut doc, calls) = prepared(vec![Ok(sentence_preview())]);
        calls.borrow_mut().fail_next_notify = lost_ack;
        doc.reject = true;
        assert!(client.poll_with_preview(&page(1), &mut doc).is_err());
        assert!(client.edit_rejected() && !client.is_held());
        client.hold_rejected_preview("春".into());
        assert!(!client.is_connected() && client.is_held() && !client.edit_rejected());
        assert_eq!(
            client.poll_with_preview(&page(1), &mut doc).unwrap(),
            PreviewPoll::Ignored
        );
        let enter = Key {
            special: SpecialKey::Enter as i32,
            ..Default::default()
        };
        assert!(client.key(enter, Context::default(), false, &mut doc));
        assert_eq!(doc.recovered, ["春"]);
        assert!(!client.is_held());
        let calls = calls.borrow();
        assert_eq!(calls.exchanges.len(), 3);
        assert_eq!(calls.notifications.len(), 2);
        assert!(matches!(
            &calls.notifications[1].body,
            Some(request::Body::Ack(ack)) if ack.event_seq == 2 && !ack.applied
        ));
    }
}

#[test]
fn ordinary_key_rejection_cannot_be_held_as_a_preview() {
    let (mut client, mut doc, _) = prepared(vec![Ok(sentence_preview())]);
    doc.reject = true;
    assert!(client.key(Key::default(), Context::default(), false, &mut doc));
    client.hold_rejected_preview("春".into());
    assert!(client.edit_rejected() && !client.is_held());
}

#[test]
fn live_preview_closes_suggestions_without_an_expired_timer_reopening_them() {
    let timer = CandidatePage {
        suggestion: true,
        live_delay_ms: 300,
        refinement_pending: false,
        ..page(1)
    };
    let (mut client, mut doc, calls) = prepared(vec![Ok(Response {
        body: Some(response::Body::Key(preview_reply("春"))),
    })]);
    let result = client.poll_with_preview(&timer, &mut doc).unwrap();
    assert_eq!(result, PreviewPoll::Applied);
    assert!(result.page_to_show(&timer, true).is_none());
    assert!(doc.shown.is_none());
    assert_eq!(doc.edits, 2);
    assert_eq!(calls.borrow().notifications.len(), 2);
}

#[test]
fn a_second_live_edit_cannot_rearm_a_timer_or_show_rows() {
    let timer = CandidatePage {
        live_delay_ms: 300,
        candidate_revision: 1,
        ..Default::default()
    };
    let pending = CandidatePage {
        candidate_revision: 2,
        refinement_pending: true,
        ..Default::default()
    };
    for candidates in [
        None,
        Some(pending.clone()),
        Some(page(3)),
        Some(timer.clone()),
    ] {
        let mut first = preview_reply("春");
        first.candidates = Some(pending.clone());
        let mut second = preview_reply("貼");
        second.event_seq = 3;
        second.state_revision = 3;
        second.revision.as_mut().unwrap().composition = 3;
        let valid = candidates.is_none();
        second.candidates = candidates;
        let (mut client, mut doc, calls) = prepared(
            [first, second]
                .into_iter()
                .map(|reply| {
                    Ok(Response {
                        body: Some(response::Body::Key(reply)),
                    })
                })
                .collect(),
        );
        assert_eq!(
            client.poll_with_preview(&timer, &mut doc).unwrap(),
            PreviewPoll::Applied
        );
        assert_eq!(doc.shown.as_ref(), Some(&pending));
        let result = client.poll_with_preview(&pending, &mut doc);
        assert_eq!(matches!(result, Ok(PreviewPoll::Applied)), valid);
        assert_eq!(doc.edits, if valid { 3 } else { 2 });
        assert_eq!(calls.borrow().notifications.len(), doc.edits);
    }
}

#[test]
fn live_poll_cannot_commit_change_the_reading_or_reopen_candidates() {
    let timer = CandidatePage {
        live_delay_ms: 300,
        candidate_revision: 1,
        ..Default::default()
    };
    for case in 0..5 {
        let mut reply = preview_reply("春");
        match case {
            0 => reply.commit = Some(Commit::default()),
            1 => reply.preedit.as_mut().unwrap().segments[0].reading = "は".into(),
            2 => reply.preedit.as_mut().unwrap().cursor_utf16 = 0,
            3 => reply.candidates = Some(page(2)),
            _ => reply.revision = Some(revision()),
        }
        let (mut client, mut doc, calls) = prepared(vec![Ok(Response {
            body: Some(response::Body::Key(reply)),
        })]);
        assert!(client.poll_with_preview(&timer, &mut doc).is_err());
        assert_eq!(doc.edits, 1);
        assert!(client.is_held());
        assert_eq!(calls.borrow().notifications.len(), 1);
    }
}

#[test]
fn password_bypass_stops_pending_candidate_polling() {
    let (mut client, mut doc, calls) = prepared(vec![]);
    assert!(!client.key(
        Key::default(),
        Context {
            privacy: Privacy::Password as i32,
            ..Default::default()
        },
        false,
        &mut doc,
    ));
    assert!(client.poll_candidates(&page(1)).unwrap().is_none());
    assert_eq!(calls.borrow().exchanges.len(), 2);
    assert_eq!(doc.edits, 1);
}
