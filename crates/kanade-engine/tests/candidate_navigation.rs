// SPDX-License-Identifier: MIT
//! Navigation with prebuilt Mozc replies. Only Engine::handle is timed.
use kanade_engine::{Engine, config::Config, dates::Date};
use kanade_ipc::*;
use kanade_learn::service::LearningService;
use kanade_session::{ConversionEngine, FocusCandidate, Result, SessionId, Snapshot};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    time::Instant,
};

// Count only the test thread, not the learning worker or the test runner.
// Constant TLS initialization keeps the allocator from allocating recursively.
thread_local! {
    static ALLOCS: Cell<Option<usize>> = const { Cell::new(None) };
}
fn count() {
    let _ = ALLOCS.try_with(|n| {
        if let Some(value) = n.get() {
            n.set(Some(value.wrapping_add(1)));
        }
    });
}
struct Counting;
#[global_allocator]
static ALLOCATOR: Counting = Counting;
// SAFETY: All requests, including every free, are forwarded unchanged to System.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count();
        unsafe { System.realloc(ptr, layout, size) }
    }
}

fn conversion(reading: &str, count: usize, selected: usize) -> Snapshot {
    let value = format!("候補{selected}");
    let width = utf16_len(&value);
    Snapshot {
        consumed: true,
        converting: true,
        selected,
        preedit: Preedit {
            cursor_utf16: width,
            segments: vec![Segment {
                reading: reading.into(),
                value,
                focused: true,
                value_utf16: width,
            }],
        },
        candidates: (0..count)
            .map(|i| FocusCandidate {
                reading: reading.into(),
                value: format!("候補{i}"),
                annotation: String::new(),
                transliteration: false,
                history_deletable: i == 0,
            })
            .collect(),
        ..Default::default()
    }
}

struct Script(std::vec::IntoIter<Snapshot>);
impl ConversionEngine for Script {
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
        assert!(!matches!(
            key.special(),
            SpecialKey::PageUp | SpecialKey::PageDown
        ));
        Ok(self.0.next().unwrap())
    }
    fn select(&mut self, _: SessionId, value: &str) -> Result<Snapshot> {
        let reply = self.0.next().unwrap();
        assert_eq!(value, reply.preedit.segments[0].value);
        Ok(reply)
    }
    fn submit(&mut self, _: SessionId) -> Result<Snapshot> {
        unreachable!()
    }
    fn delete_candidate_history(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
        unreachable!()
    }
    fn reset(&mut self, _: SessionId) -> Result<()> {
        assert_eq!(self.0.len(), 0);
        Ok(())
    }
    fn undo_learning(&mut self, _: SessionId) -> Result<()> {
        unreachable!()
    }
    fn sync(&mut self) -> Result<()> {
        unreachable!()
    }
    fn add_history(&mut self, _: &str, _: &str) -> Result<()> {
        unreachable!()
    }
}

struct Editor {
    engine: Engine<Script>,
    revision: Revision,
    seq: u64,
    allocations: usize,
    nanos: u128,
}
impl Editor {
    fn new(mut frames: Vec<Snapshot>, learning: Option<LearningService>) -> Self {
        let mut typed = frames[0].preedit.clone();
        typed.segments[0].focused = false;
        typed.segments[0].value = typed.segments[0].reading.clone();
        typed.cursor_utf16 = utf16_len(&typed.segments[0].value);
        typed.segments[0].value_utf16 = typed.cursor_utf16;
        frames.insert(
            0,
            Snapshot {
                preedit: typed,
                consumed: true,
                ..Default::default()
            },
        );
        let mut engine = Engine::new(Script(frames.into_iter()), learning);
        let connection = engine.open(&Hello::for_input()).unwrap().connection;
        let mut editor = Self {
            engine,
            revision: Revision {
                connection,
                context: 1,
                composition: 0,
            },
            seq: 0,
            allocations: 0,
            nanos: 0,
        };
        editor.press(SpecialKey::None);
        editor
    }

    fn select(&self, handle: Option<CandidateHandle>) -> Request {
        Request {
            body: Some(request::Body::Select(SelectRequest {
                revision: Some(self.revision),
                event_seq: self.seq + 1,
                handle,
                submit: false,
                privacy: Privacy::Normal as i32,
            })),
        }
    }

    fn press(&mut self, key: SpecialKey) -> KeyReply {
        self.send(Request {
            body: Some(request::Body::Key(KeyRequest {
                revision: Some(self.revision),
                event_seq: self.seq + 1,
                key: Some(Key {
                    special: key as i32,
                    text: if key == SpecialKey::None {
                        "a".into()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                }),
                context: Some(Context {
                    app: "com.example.Editor".into(),
                    privacy: Privacy::Normal as i32,
                    ..Default::default()
                }),
                passed_through: false,
            })),
        })
    }

    fn send(&mut self, request: Request) -> KeyReply {
        let connection = self.revision.connection;
        ALLOCS.set(Some(0));
        let started = Instant::now();
        let result = self.engine.handle(connection, request);
        self.nanos = started.elapsed().as_nanos();
        self.allocations = ALLOCS.replace(None).unwrap();
        let Some(response::Body::Key(reply)) = result.unwrap().unwrap().body else {
            panic!("expected a key response")
        };
        self.seq = reply.event_seq;
        self.revision = reply.revision.unwrap();
        self.engine
            .handle(
                connection,
                Request {
                    body: Some(request::Body::Ack(Ack {
                        revision: reply.revision,
                        event_seq: self.seq,
                        applied: true,
                    })),
                },
            )
            .unwrap();
        reply
    }
}

#[test]
fn page_keys_use_the_displayed_order_and_wrap_to_page_starts() {
    use SpecialKey::{Henkan, PageDown, PageUp};
    let frame = |selected| conversion("にほんご", 7, selected);
    let mut editor = Editor::new([0, 1, 3, 6, 0, 6, 3].map(frame).into(), None);
    editor.engine.configure(Config {
        page_size: 3,
        ..Default::default()
    });
    // No page yet. Neither key should move the reading's caret or reach Mozc.
    for key in [PageUp, PageDown] {
        let reply = editor.press(key);
        assert!(reply.consumed && reply.commit.is_none() && reply.candidates.is_none());
        let reading = reply.preedit.unwrap();
        assert!(reading.matches_reading("にほんご", 4));
    }
    assert_eq!(editor.press(Henkan).candidates.unwrap().selected, 0);
    assert_eq!(editor.press(Henkan).candidates.unwrap().selected, 1);
    for (key, start) in [
        (PageDown, 3),
        (PageDown, 6),
        (PageDown, 0),
        (PageUp, 6),
        (PageUp, 3),
    ] {
        let reply = editor.press(key);
        assert!(reply.consumed && reply.commit.is_none());
        let page = reply.candidates.unwrap();
        assert_eq!((page.start, page.selected), (start, start));
        assert_eq!(page.highlighted_row(), Some(0));
        assert_eq!(
            page.items[0].value,
            surface(reply.preedit.as_ref().unwrap())
        );
    }
}

#[test]
fn page_keys_include_synthetic_rows_and_return_to_the_original_mozc_candidate() {
    let frame = |selected| conversion("こんげつまつ", 3, selected);
    let mut editor = Editor::new(vec![frame(0), frame(2)], None);
    editor.engine.configure(Config {
        page_size: 2,
        ..Default::default()
    });
    editor.engine.set_date(Date::new(2024, 2, 1));
    let first = editor.press(SpecialKey::Space).candidates.unwrap();
    assert_eq!(first.total, 5);
    let date = editor.press(SpecialKey::PageDown);
    let page = date.candidates.unwrap();
    assert_eq!(page.selected, 2);
    assert_eq!(page.items[0].source(), CandidateSource::Date);
    let expected = page.items[0].value.clone();
    assert_eq!(surface(date.preedit.as_ref().unwrap()), expected);
    let last = editor.press(SpecialKey::PageDown);
    assert_eq!(last.candidates.unwrap().selected, 4);
    assert_eq!(surface(last.preedit.as_ref().unwrap()), "候補2");
    let back = editor.press(SpecialKey::PageUp);
    assert_eq!(surface(back.preedit.as_ref().unwrap()), expected);
    let commit = editor.press(SpecialKey::Enter).commit.unwrap();
    assert_eq!(commit.value, expected);
    assert!(commit.synthetic && commit.transient);
}

#[test]
fn a_page_key_preserves_the_reading_and_selection_when_there_is_only_one_page() {
    let frame = |selected| conversion("にほんご", 2, selected);
    let mut editor = Editor::new(vec![frame(0), frame(1)], None);
    editor.press(SpecialKey::Space);
    let moved = editor.press(SpecialKey::Down);
    for key in [SpecialKey::PageUp, SpecialKey::PageDown] {
        let reply = editor.press(key);
        assert!(reply.consumed && reply.commit.is_none());
        assert_eq!(reply.candidates.unwrap().selected, 1);
        assert_eq!(reply.preedit, moved.preedit);
    }
}

#[test]
fn a_move_renews_handles_and_a_click_refreshes_changed_annotations() {
    let frame = |selected| conversion("にほんご", 128, selected);
    let mut clicked = frame(2);
    clicked.candidates[5].annotation = "更新".into();
    clicked.candidates[127].value = "更新後".into();
    let mut next = clicked.clone();
    next.selected = 0;
    next.preedit = frame(0).preedit;
    let mut last = next.clone();
    last.selected = 127;
    last.preedit.segments[0].value = last.candidates[127].value.clone();
    let mut editor = Editor::new(vec![frame(0), frame(1), clicked, next, last], None);
    let first = editor.press(SpecialKey::Space).candidates.unwrap();
    let moved = editor.press(SpecialKey::Down).candidates.unwrap();
    assert_eq!(moved.selected, 1);
    assert_eq!(moved.total, 128);
    assert!(moved.candidate_revision > first.candidate_revision);
    let stale = editor.select(first.items[2].handle);
    assert_eq!(
        editor.engine.handle(editor.revision.connection, stale),
        Err(failure::Code::Stale)
    );
    let click = editor.select(moved.items[2].handle);
    let selected = editor.send(click.clone());
    // The click has been acknowledged and its handle has since expired.
    assert_eq!(editor.send(click), selected);
    let page = selected.candidates.unwrap();
    assert_eq!(page.items[5].annotation, "更新");
    assert_eq!(page.selected, 2);
    editor.send(editor.select(page.items[0].handle));
    let end = editor.press(SpecialKey::Up).candidates.unwrap();
    assert_eq!(end.selected, 127);
    assert_eq!(end.items.last().unwrap().value, "更新後");
}

#[test]
fn a_new_surface_can_introduce_emoji_and_a_setting_can_remove_them() {
    let frame = |selected| {
        let mut snapshot = conversion("にほんご", 3, selected);
        snapshot.candidates[1].value = "ロケット".into();
        if selected == 1 {
            snapshot.preedit.segments[0].value = "ロケット".into();
            snapshot.preedit.segments[0].value_utf16 = 4;
            snapshot.preedit.cursor_utf16 = 4;
        }
        snapshot
    };
    let mut editor = Editor::new(vec![frame(0), frame(1), frame(2), frame(0)], None);
    assert_eq!(editor.press(SpecialKey::Space).candidates.unwrap().total, 3);
    let page = editor.press(SpecialKey::Down).candidates.unwrap();
    assert!(
        page.items
            .iter()
            .any(|c| c.source == CandidateSource::Emoji as i32 && c.value == "🚀")
    );
    let moved = editor.press(SpecialKey::Down).candidates.unwrap();
    assert_eq!(moved.selected, 2);
    assert_eq!(moved.total, page.total);
    let row = |item: &CandidateItem| (item.number, item.value.clone(), item.source);
    assert!(moved.items.iter().map(row).eq(page.items.iter().map(row)));
    editor.engine.configure(Config {
        emoji_dictionary: false,
        ..Default::default()
    });
    let disabled = editor.press(SpecialKey::Down).candidates.unwrap();
    assert_eq!((disabled.total, disabled.selected), (3, 0));

    let mut editor = Editor::new(vec![frame(0), frame(1), frame(2)], None);
    editor.press(SpecialKey::Space);
    editor.press(SpecialKey::Down);
    editor.press(SpecialKey::Down);
    let preview = editor.press(SpecialKey::Down);
    assert_eq!(surface(preview.preedit.as_ref().unwrap()), "🚀");
    let commit = editor.press(SpecialKey::Enter).commit.unwrap();
    assert_eq!(commit.value, "🚀");
    assert!(commit.synthetic && commit.transient);
}

#[test]
fn moving_past_a_surface_match_reuses_off_page_choices() {
    let measure = |count| {
        let mut first = conversion("にほんご", count, 0);
        first.candidates[0].value = "ロケット".into();
        first.preedit.segments[0].value = "ロケット".into();
        first.preedit.segments[0].value_utf16 = 4;
        first.preedit.cursor_utf16 = 4;
        let mut next = conversion("にほんご", count, 1);
        next.candidates = first.candidates.clone();
        let mut editor = Editor::new(vec![first, next], None);
        editor.press(SpecialKey::Space);
        let page = editor.press(SpecialKey::Down).candidates.unwrap();
        assert_eq!(page.items[6].value, "🚀");
        editor.allocations
    };
    assert!(measure(128) < measure(9) + 119);
}

#[test]
fn synthetic_previews_and_shortcuts_do_not_copy_hidden_candidates() {
    let measure = |count| {
        let mut editor = Editor::new(vec![conversion("こんげつまつ", count, 0)], None);
        editor.engine.set_date(Date::new(2024, 2, 1));
        let original = editor.press(SpecialKey::Space).candidates.unwrap();
        let shortcut = editor.send(Request {
            body: Some(request::Body::Key(KeyRequest {
                revision: Some(editor.revision),
                event_seq: editor.seq + 1,
                key: Some(Key {
                    text: "s".into(),
                    modifiers: MOD_CONTROL,
                    ..Default::default()
                }),
                context: Some(Context {
                    app: "com.example.Editor".into(),
                    privacy: Privacy::Normal as i32,
                    ..Default::default()
                }),
                passed_through: true,
            })),
        });
        assert!(!shortcut.consumed && shortcut.commit.is_none());
        assert_eq!(shortcut.candidates.unwrap().total, original.total);
        let passed = editor.allocations;
        let mut moves = [0; 2];
        for (slot, allocations) in moves.iter_mut().enumerate() {
            let preview = editor.press(SpecialKey::Down);
            *allocations = editor.allocations;
            let item = &original.items[slot + 1];
            assert_eq!(item.source(), CandidateSource::Date);
            assert_eq!(surface(preview.preedit.as_ref().unwrap()), item.value);
        }
        let commit = editor.press(SpecialKey::Enter).commit.unwrap();
        assert!(commit.synthetic && commit.transient);
        assert_eq!(commit.value, original.items[2].value);
        [passed, moves[0], moves[1], editor.allocations]
    };
    let small = measure(9);
    let large = measure(128);
    for (a, b) in small.into_iter().zip(large) {
        assert!(b < a + 119, "allocations: {small:?} -> {large:?}");
    }
}

#[test]
fn a_new_calendar_observation_can_add_date_choices() {
    let frame = |selected| conversion("こんげつまつ", 2, selected);
    let mut editor = Editor::new(vec![frame(0), frame(1)], None);
    assert_eq!(editor.press(SpecialKey::Space).candidates.unwrap().total, 2);
    editor.engine.set_date(Date::new(2024, 2, 1));
    let page = editor.press(SpecialKey::Down).candidates.unwrap();
    assert!(
        page.items
            .iter()
            .any(|c| c.source == CandidateSource::Date as i32 && c.value == "2024-02-29")
    );
    assert_eq!(page.selected, 3);
}

fn measure(count: usize, rebuild: bool, learning: &LearningService) -> (usize, u128) {
    let first = conversion("にほんご", count, 0);
    let mut next = conversion("にほんご", count, 1);
    // A single changed metadata bit forces the normal rebuild at unchanged
    // string lengths and page size. No snapshots are built during handle.
    next.candidates[count - 1].transliteration = rebuild;
    let mut editor = Editor::new(vec![first, next], Some(learning.clone()));
    editor.press(SpecialKey::Space);
    let page = editor.press(SpecialKey::Down).candidates.unwrap();
    assert_eq!(page.selected, 1);
    assert_eq!(page.total as usize, count);
    (editor.allocations, editor.nanos)
}

#[test]
fn moving_within_the_page_does_not_allocate_for_every_off_page_candidate() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("store.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let (small, _) = measure(9, false, &learning);
    let (large, _) = measure(128, false, &learning);
    let (changed, _) = measure(128, true, &learning);
    // Permit bookkeeping, but not one allocation per hidden row.
    assert!(large < small + 119);
    assert!(large + 119 < changed);
}

#[test]
#[ignore = "release で合成候補の移動を計測する"]
fn benchmark_navigation() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("store.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    for count in [9, 128] {
        for rebuild in [false, true] {
            let mut calls = Vec::new();
            let mut times = Vec::new();
            for i in 0..1100 {
                let (allocs, ns) = measure(count, rebuild, &learning);
                if i >= 100 {
                    calls.push(allocs);
                    times.push(ns);
                }
            }
            calls.sort_unstable();
            times.sort_unstable();
            println!(
                "count={count} rebuild={rebuild} allocations_median={} p95_ns={}",
                calls[499], times[949]
            );
        }
    }
}
