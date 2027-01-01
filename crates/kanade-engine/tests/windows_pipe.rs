// SPDX-License-Identifier: MIT
//! The engine process on Windows: its named pipe and its own survival.
//! Every test starts its own engine on a private endpoint with a temporary
//! data directory, so an installed engine is never reached.
#![cfg(windows)]
mod engine_events;
mod generated_edits;
mod windows_support;

use engine_events::troubled;
use kanade_ipc::{
    frontend::{Client, Document},
    windows::Pipe,
    *,
};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Barrier},
    time::{Duration, Instant},
};
use windows_support::{
    Elsewhere, Engine, Frozen, Small, children, engine_command, exit_code, files, label, register,
    set_read_only, wait_until,
};

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn management_handshake_never_accepts_a_key_or_returns_suggestions() {
    let engine = Engine::start("management-only");
    let mut management = engine.pipe().unwrap();
    send(
        &mut management,
        &Request {
            body: Some(request::Body::Hello(Hello {
                min_version: SUGGESTION_VERSION,
                max_version: CURRENT_VERSION,
                management_only: true,
            })),
        },
    )
    .unwrap();
    let welcome: Response = receive(&mut management).unwrap();
    assert!(matches!(welcome.body, Some(response::Body::Welcome(w))
        if w.version >= SUGGESTION_VERSION && w.connection == 0 && w.key_policy.is_none()));
    send(
        &mut management,
        &Request {
            body: Some(request::Body::Key(KeyRequest {
                revision: Some(Revision {
                    connection: 0,
                    context: 1,
                    composition: 0,
                }),
                event_seq: 1,
                key: Some(Key {
                    text: "a".into(),
                    ..Default::default()
                }),
                context: Some(Context {
                    privacy: Privacy::Normal as i32,
                    app: "com.example.Editor".into(),
                    ..Default::default()
                }),
                passed_through: false,
            })),
        },
    )
    .unwrap();
    assert!(receive::<Response, _>(&mut management).is_err());
}

#[derive(Default)]
struct Editor {
    committed: String,
    preedit: String,
    page: Option<CandidatePage>,
}
impl Document for Editor {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        if let Some(commit) = &reply.commit {
            self.committed.push_str(&commit.value);
        }
        self.preedit = reply.preedit.as_ref().map(surface).unwrap_or_default();
        self.page.clone_from(&reply.candidates);
        true
    }
    fn finish_reading(&mut self, reading: &str) -> bool {
        self.committed.push_str(reading);
        self.preedit.clear();
        true
    }
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn live_preview_round_trip_uses_one_mark_and_one_commit() {
    let engine = Engine::start_with_files(
        "live",
        &[(
            "kanade/settings.toml",
            "live_conversion = true\nlive_delay_ms = 100\n",
        )],
    );
    let mut client = engine.client().unwrap();
    let mut editor = Editor::default();
    let context = Context {
        privacy: Privacy::Normal as i32,
        app: "com.example.Editor".into(),
        ..Default::default()
    };
    for ch in "nihongo".chars() {
        assert!(client.key(
            Key {
                text: ch.into(),
                ..Default::default()
            },
            context.clone(),
            false,
            &mut editor
        ));
    }
    let page = editor.page.clone().unwrap();
    assert!(page.suggestion);
    assert_eq!(page.poll_interval_ms(), Some(100));
    assert_eq!(editor.preedit, "にほんご");
    std::thread::sleep(Duration::from_millis(110));
    assert!(client.poll_candidates(&page).unwrap().is_none());
    client.poll_with_preview(&page, &mut editor).unwrap();
    assert_eq!(editor.preedit, "日本語");
    assert!(editor.page.is_none() && editor.committed.is_empty());
    let enter = Key {
        special: SpecialKey::Enter as i32,
        ..Default::default()
    };
    assert!(client.key(enter, context, false, &mut editor));
    assert!(editor.preedit.is_empty());
    assert_eq!(editor.committed, "日本語");
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn composing_suggestions_reach_a_windows_client_and_its_document() {
    let engine = Engine::start("suggestions");
    let mut client = engine.client().unwrap();
    let mut editor = Editor::default();
    let context = Context {
        privacy: Privacy::Normal as i32,
        app: "com.example.Editor".into(),
        ..Default::default()
    };
    for ch in "nihongo".chars() {
        let key = Key {
            text: ch.into(),
            ..Default::default()
        };
        assert!(client.would_consume(&key, Privacy::Normal));
        assert!(client.key(key, context.clone(), false, &mut editor));
    }
    let page = editor.page.as_ref().unwrap();
    assert!(page.suggestion);
    assert_eq!(page.highlighted_row(), None);
    let choice = page.items[0].value.clone();
    assert_eq!(editor.preedit, "にほんご");
    let tab = Key {
        special: SpecialKey::Tab as i32,
        ..Default::default()
    };
    assert!(client.would_consume(&tab, Privacy::Normal));
    assert!(client.key(tab, context, false, &mut editor));
    let page = editor.page.as_ref().unwrap();
    assert_eq!(page.highlighted_row(), Some(0));
    assert_eq!(editor.preedit, "にほんご");
    assert!(client.select(page.items[0].handle.unwrap(), Privacy::Normal, &mut editor));
    assert_eq!(editor.committed, choice);
    assert!(editor.preedit.is_empty() && editor.page.is_none());
}
fn context() -> Context {
    Context {
        privacy: Privacy::Private as i32,
        ..Default::default()
    }
}
fn letters(client: &mut Client<Pipe>, editor: &mut Editor, text: &str) -> bool {
    text.chars().all(|letter| {
        client.key(
            Key {
                text: letter.into(),
                ..Default::default()
            },
            context(),
            false,
            editor,
        )
    })
}
fn press(client: &mut Client<Pipe>, editor: &mut Editor, key: SpecialKey) -> bool {
    client.key(
        Key {
            special: key as i32,
            ..Default::default()
        },
        context(),
        false,
        editor,
    )
}
/// Types a word, converts it and commits the first candidate.
fn convert(client: &mut Client<Pipe>, editor: &mut Editor) -> bool {
    letters(client, editor, "nihon")
        && press(client, editor, SpecialKey::Space)
        && press(client, editor, SpecialKey::Enter)
}
/// A frontend that just started: connects and converts one word.
fn fresh_frontend_converts(engine: &Engine) -> bool {
    let Ok(mut client) = engine.client() else {
        return false;
    };
    let mut editor = Editor::default();
    convert(&mut client, &mut editor) && editor.committed == "日本"
}
fn hello() -> Vec<u8> {
    let mut frame = Vec::new();
    send(
        &mut frame,
        &Request {
            body: Some(request::Body::Hello(Hello::for_input())),
        },
    )
    .unwrap();
    frame
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn menu_status_observes_the_engine_without_changing_composition() {
    let engine = Engine::start("menu-status");
    let mut client = engine.client().unwrap();
    let mut editor = Editor::default();
    assert!(letters(&mut client, &mut editor, "ni"));
    let status = || RuntimeStatus::query(&mut engine.pipe().unwrap()).unwrap();
    assert_eq!(
        status().menu_labels(),
        ["変換エンジンの動作：動作中", "AI：オフ"]
    );
    assert!(letters(&mut client, &mut editor, "hon"));
    assert!(press(&mut client, &mut editor, SpecialKey::Space));
    assert!(press(&mut client, &mut editor, SpecialKey::Enter));
    assert_eq!(editor.committed, "日本");
    assert_eq!(status().engine_running, Some(true));
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_peer_that_connects_and_leaves_does_not_stop_the_listener() {
    let engine = Engine::start("leave");
    assert!(fresh_frontend_converts(&engine));
    // A host can end, or give up on its handshake, at any point after its
    // pipe opened: before the engine accepted it, before it sent anything,
    // in the middle of a frame, or before reading the reply.
    let barrier = Arc::new(Barrier::new(8));
    let peers: Vec<_> = (0..8)
        .map(|peer| {
            let endpoint = engine.endpoint.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let deadline = Instant::now() + Duration::from_secs(20);
                let mut opened = 0;
                while opened < 40 && Instant::now() < deadline {
                    let Ok(mut pipe) = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&endpoint)
                    else {
                        // Every instance is taken for a moment.
                        std::thread::yield_now();
                        continue;
                    };
                    opened += 1;
                    match (peer + opened) % 4 {
                        0 => {}
                        1 => drop(pipe.write_all(&[9, 0])),
                        2 => drop(pipe.write_all(&[200, 0, 0, 0, 1, 2, 3])),
                        _ => drop(pipe.write_all(&hello())),
                    }
                }
                opened
            })
        })
        .collect();
    let opened: usize = peers.into_iter().map(|peer| peer.join().unwrap()).sum();
    // The engine still accepts frontends, and it is the same process.
    assert!(
        wait_until(Duration::from_secs(10), || fresh_frontend_converts(&engine)),
        "no frontend can connect after {opened} peers left; events: {:?}",
        engine.events()
    );
    assert_eq!(opened, 320, "the pipe stopped being offered");
    assert!(engine.running());
    assert!(
        !engine
            .events()
            .iter()
            .any(|event| event.starts_with("fatal-"))
    );
    // Nothing they left behind counts against the connection limit.
    let full: Vec<_> = (0..32)
        .map(|_| {
            let mut found = None;
            wait_until(Duration::from_secs(10), || {
                found = engine.client().ok();
                found.is_some()
            });
            found.expect("a connection slot stayed taken")
        })
        .collect();
    drop(full);
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn many_frontends_convert_at_once_without_losing_a_connection() {
    let engine = Engine::start("many");
    const FRONTENDS: usize = 16;
    const ROUNDS: usize = 25;
    let barrier = Arc::new(Barrier::new(FRONTENDS));
    let frontends: Vec<_> = (0..FRONTENDS)
        .map(|_| {
            let mut client = engine.client().unwrap();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let mut editor = Editor::default();
                for round in 0..ROUNDS {
                    assert!(
                        convert(&mut client, &mut editor),
                        "round {round} was not consumed"
                    );
                    assert!(client.is_connected(), "round {round} lost its connection");
                    assert!(!client.is_held(), "round {round} left a held composition");
                }
                editor.committed
            })
        })
        .collect();
    for frontend in frontends {
        assert_eq!(frontend.join().unwrap(), "日本".repeat(ROUNDS));
    }
    assert!(engine.running());
    // All of them were served: no request failed, expired or was given up.
    let events = engine.events();
    assert!(!events.iter().any(|event| troubled(event)), "{events:?}");
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn frontends_that_connect_at_the_same_moment_are_all_served() {
    // How long opening the pipe waits for an instance. A refusal after that
    // long means that the engine's listener got no processor meanwhile.
    const BUSY: Duration = Duration::from_millis(50);
    let engine = Engine::start("together");
    let connect = || {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let started = Instant::now();
            match engine.pipe() {
                Err(error)
                    if error.raw_os_error() == Some(231)
                        && started.elapsed() >= BUSY
                        && Instant::now() < deadline => {}
                result => break result,
            }
        }
    };
    for peers in 2..=8 {
        for round in 0..20 {
            let barrier = Barrier::new(peers);
            std::thread::scope(|scope| {
                for _ in 0..peers {
                    scope.spawn(|| {
                        barrier.wait();
                        let pipe = connect();
                        let mut pipe = pipe.unwrap_or_else(|error| {
                            panic!("{peers} at once, round {round}: {error}")
                        });
                        RuntimeStatus::query(&mut pipe).unwrap();
                    });
                }
            });
        }
    }
    assert!(fresh_frontend_converts(&engine));
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_frontend_that_leaves_during_a_request_frees_its_session() {
    let engine = Engine::start("midway");
    for round in 0..96 {
        let mut pipe = engine.pipe().unwrap();
        send(
            &mut pipe,
            &Request {
                body: Some(request::Body::Hello(Hello::for_input())),
            },
        )
        .unwrap();
        let welcome: Response = receive(&mut pipe).unwrap();
        let Some(response::Body::Welcome(welcome)) = welcome.body else {
            panic!("expected a welcome");
        };
        let key = Request {
            body: Some(request::Body::Key(KeyRequest {
                revision: Some(Revision {
                    connection: welcome.connection,
                    context: 1,
                    composition: 0,
                }),
                event_seq: 1,
                key: Some(Key {
                    text: "k".into(),
                    ..Default::default()
                }),
                context: Some(context()),
                passed_through: false,
            })),
        };
        match round % 3 {
            // Leaves without reading the reply to a whole request.
            0 => send(&mut pipe, &key).unwrap(),
            // Leaves in the middle of a frame.
            1 => {
                let mut frame = Vec::new();
                send(&mut frame, &key).unwrap();
                pipe.write_all(&frame[..frame.len() / 2]).unwrap();
            }
            // Leaves while a composition is displayed.
            _ => {
                send(&mut pipe, &key).unwrap();
                let _: Response = receive(&mut pipe).unwrap();
            }
        }
    }
    // More frontends left than the engine admits at once. If one of them had
    // kept its session or its slot, these could not all connect.
    let full: Vec<_> = (0..32)
        .map(|_| {
            let mut found = None;
            wait_until(Duration::from_secs(10), || {
                found = engine.client().ok();
                found.is_some()
            });
            found.expect("a session stayed taken")
        })
        .collect();
    drop(full);
    assert!(wait_until(Duration::from_secs(10), || {
        fresh_frontend_converts(&engine)
    }));
    assert!(engine.running());
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_full_engine_refuses_one_more_frontend_and_says_so() {
    let engine = Engine::start("full");
    let mut frontends: Vec<_> = (0..32).map(|_| engine.client().unwrap()).collect();
    assert!(engine.client().is_err());
    assert!(wait_until(Duration::from_secs(5), || {
        engine
            .events()
            .iter()
            .any(|event| event.starts_with("connection-refused-at-capacity"))
    }));
    // The frontends that were connected are not disturbed.
    let mut editor = Editor::default();
    assert!(convert(&mut frontends[0], &mut editor));
    assert_eq!(editor.committed, "日本");
    frontends.pop();
    assert!(wait_until(Duration::from_secs(10), || {
        fresh_frontend_converts(&engine)
    }));
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn saved_input_settings_hold_from_the_first_key_and_for_every_fresh_frontend() {
    let settings = "space_character_form = \"full_width\"\n\
                    punctuation_method = \"comma_period\"\n\
                    symbol_method = \"square_bracket_slash\"\n";
    let mut engine = Engine::start_with_files("input", &[("kanade/settings.toml", settings)]);
    // Settings requests leave the editing session's input settings and
    // undo state alone, even if the editor is waiting for its document.
    let mut management = engine.pipe().unwrap();
    send(
        &mut management,
        &Request {
            body: Some(request::Body::Hello(Hello {
                min_version: 2,
                max_version: 2,
                management_only: true,
            })),
        },
    )
    .unwrap();
    let welcome: Response = receive(&mut management).unwrap();
    assert!(matches!(welcome.body, Some(response::Body::Welcome(w)) if w.connection == 0));
    drop(management);
    let space = || Key {
        special: SpecialKey::Space as i32,
        ..Default::default()
    };
    // A frontend that just connected: its first key is a Space with nothing
    // composed, then punctuation and symbols, then a reading to convert.
    let typed_by_a_fresh_frontend = |engine: &Engine| {
        let mut client = engine.client().ok()?;
        let mut editor = Editor::default();
        // The welcome says who owns the Space; the frontend asks nobody.
        let owned = client.would_consume(&space(), Privacy::Private);
        let taken = client.deliver(space(), context(), &mut editor);
        let marks = letters(&mut client, &mut editor, ",.[]/").then(|| editor.preedit.clone())?;
        (press(&mut client, &mut editor, SpecialKey::Enter)
            && convert(&mut client, &mut editor)
            && client.is_connected())
        .then_some((owned, taken, marks, editor.committed))
    };
    let chosen = (
        true,
        true,
        "，．［］／".to_owned(),
        "\u{3000}，．［］／日本".to_owned(),
    );
    assert_eq!(typed_by_a_fresh_frontend(&engine), Some(chosen.clone()));
    // The next frontend to connect types with the same settings.
    assert_eq!(typed_by_a_fresh_frontend(&engine), Some(chosen));
    // Starting and typing wrote nothing to the file.
    let file = engine.data().join("kanade/settings.toml");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), settings);
    // A file without a choice, as every file from before these settings is:
    // the Space is the application's, and the marks are the usual ones.
    std::fs::write(&file, "font_size = 20.0\n").unwrap();
    engine.restart();
    let usual = (
        false,
        false,
        "、。「」・".to_owned(),
        "、。「」・日本".to_owned(),
    );
    assert_eq!(typed_by_a_fresh_frontend(&engine), Some(usual));
    let events = engine.events();
    assert!(
        !events
            .iter()
            .any(|event| event.starts_with("fatal-") || event.starts_with("settings-unreadable")),
        "{events:?}"
    );
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn typing_continues_after_the_engine_was_frozen() {
    // A machine that sleeps stops every process and wakes with every pending
    // time limit already past. Freeze the engine for longer than any limit.
    let engine = Engine::start("frozen");
    let mut client = engine.client().unwrap();
    let mut editor = Editor::default();
    let suspend_idle = |client: &mut Client<Pipe>| {
        // A key returns after writing its one-way edit ACK. A reply to a
        // stale poll on the same pipe proves the engine has processed that
        // ACK without advancing the key sequence or changing the reading.
        let stale = CandidatePage {
            candidate_revision: u64::MAX,
            refinement_pending: true,
            ..Default::default()
        };
        let reply = client
            .poll_candidates(&stale)
            .unwrap()
            .expect("poll skipped");
        assert!(!reply.refinement_pending);
        Frozen::suspend(&[engine.id()])
    };
    for round in 0..3 {
        assert!(letters(&mut client, &mut editor, "ka"));
        let frozen = suspend_idle(&mut client);
        std::thread::sleep(KEY_TIMEOUT + Duration::from_millis(500));
        drop(frozen);
        // Nothing was in flight, so the same connection and session continue.
        assert!(letters(&mut client, &mut editor, "na"), "round {round}");
        assert!(!client.is_held(), "round {round}");
        assert!(press(&mut client, &mut editor, SpecialKey::Enter));
        assert_eq!(editor.committed, "かな".repeat(round + 1));
    }
    // A key that was waiting for its reply while everything was frozen is
    // used up; the frontend holds the reading and continues on a new session.
    assert!(letters(&mut client, &mut editor, "ka"));
    let frozen = suspend_idle(&mut client);
    let started = Instant::now();
    assert!(letters(&mut client, &mut editor, "n"));
    assert!(started.elapsed() >= KEY_TIMEOUT - Duration::from_millis(100));
    assert!(client.is_held());
    drop(frozen);
    assert!(wait_until(Duration::from_secs(20), || {
        client.needs_transport()
            && engine
                .pipe()
                .is_ok_and(|pipe| client.reattach(pipe).is_ok())
    }));
    assert!(letters(&mut client, &mut editor, "na"));
    assert!(!client.is_held());
    assert!(press(&mut client, &mut editor, SpecialKey::Enter));
    assert_eq!(editor.committed, "かな".repeat(4));
    assert!(engine.running());
    assert!(
        !engine
            .events()
            .iter()
            .any(|event| event.starts_with("fatal-"))
    );
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_frontend_notices_a_replaced_engine_before_its_next_key() {
    let mut engine = Engine::start("replaced");
    let mut client = engine.client().unwrap();
    let mut editor = Editor::default();
    assert!(convert(&mut client, &mut editor));
    assert!(!client.needs_transport());
    engine.restart();
    // Without this the first key after a restart would fail its exchange and
    // reach the application as a plain letter.
    assert!(client.needs_transport());
    client.reattach(engine.pipe().unwrap()).unwrap();
    assert!(convert(&mut client, &mut editor));
    assert_eq!(editor.committed, "日本日本");
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn readings_come_back_with_every_character_after_the_engine_is_replaced() {
    // What is typed on the letter keys and then on the keypad, whether it is
    // converted, and what the next key gives on a new connection.
    let readings = [
        ("kyou", "", true, "きょうあ"),
        ("kan", "", true, "かんあ"),
        ("2024nen", "", true, "2024ねんあ"),
        ("100en", "", true, "100えんあ"),
        ("3.14", "", true, "3。14あ"),
        ("1,000", "", true, "1、000あ"),
        ("nani?", "", true, "なに？あ"),
        ("sugoi!", "", true, "すごい！あ"),
        ("kan", "", false, "かな"),
        ("2024nen", "", false, "２０２４ねな"),
        ("a", "1", false, "あ1あ"),
    ];
    let western = [("kyou,", "", true, "きょう，あ")];
    for (settings, readings) in [
        ("numpad_character_form = \"half_width\"\n", &readings[..]),
        ("punctuation_method = \"comma_period\"\n", &western[..]),
    ] {
        let files = [("kanade/settings.toml", settings)];
        let mut engine = Engine::start_with_files("readings", &files);
        let mut frontends: Vec<_> = readings
            .iter()
            .map(|&(keys, keypad, convert, _)| {
                let mut client = engine.client().unwrap();
                let mut editor = Editor::default();
                assert!(letters(&mut client, &mut editor, keys));
                for digit in keypad.chars() {
                    let digit = Key {
                        text: digit.into(),
                        keypad: KeypadFallback::ToApplication as i32,
                        ..Default::default()
                    };
                    assert!(client.key(digit, context(), false, &mut editor));
                }
                assert!(!convert || press(&mut client, &mut editor, SpecialKey::Space));
                (client, editor)
            })
            .collect();
        engine.restart();
        for ((client, editor), &(keys, _, _, expected)) in frontends.iter_mut().zip(readings) {
            // The frontend keeps what it displays and asks the new session
            // for the reading with the next key.
            let displayed = editor.preedit.clone();
            assert!(client.needs_transport() && client.is_held());
            client.reattach(engine.pipe().unwrap()).unwrap();
            assert_eq!(editor.preedit, displayed);
            assert!(letters(client, editor, "a"));
            assert!(!client.is_held(), "{keys}: {:?}", engine.events());
            assert_eq!(editor.preedit, expected);
            assert!(editor.committed.is_empty());
        }
        let events = engine.events();
        let refused = |event: &String| event.starts_with("request-rejected request=restore");
        assert!(!events.iter().any(refused), "{events:?}");
    }
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn an_engine_started_at_sign_in_has_no_console_window_to_close() {
    let engine = Engine::start_as_at_sign_in("console");
    assert!(fresh_frontend_converts(&engine));
    // A console window can be closed, and closing it ends every process
    // attached to it without a record. The engine gets no console at all.
    assert!(children(engine.id(), "conhost.exe").is_empty());
    assert_eq!(windows_support::console_windows(&[engine.id()]), 0);
}

#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_panic_while_handling_a_request_is_recorded_and_the_engine_stays() {
    use kanade_engine::server::fault;
    let engine = Engine::start("panic");
    let mut bystander = engine.client().unwrap();
    let mut bystander_editor = Editor::default();
    assert!(letters(&mut bystander, &mut bystander_editor, "ka"));
    for round in 1..=3 {
        let mut client = engine.client().unwrap();
        let mut editor = Editor::default();
        // The connection learns of the failure at once instead of waiting for
        // its limit, so the frontend passes the key on without a pause.
        let started = Instant::now();
        let key = Key {
            text: fault::PANIC_KEY.into(),
            ..Default::default()
        };
        assert!(!client.key(key, context(), false, &mut editor));
        assert!(started.elapsed() < REQUEST_TIMEOUT, "round {round}");
        assert!(
            wait_until(Duration::from_secs(20), || fresh_frontend_converts(&engine)),
            "round {round}: {:?}",
            engine.events()
        );
    }
    assert!(engine.running());
    let events = engine.events();
    let panics: Vec<_> = events
        .iter()
        .filter(|event| event.starts_with("panicked "))
        .collect();
    assert_eq!(panics.len(), 3, "{events:?}");
    for panic in panics {
        // Which thread and which source line, never the message.
        assert!(panic.contains("thread=main"), "{panic}");
        assert!(panic.contains("at=kanade-engine/src/server.rs:"), "{panic}");
    }
    // A successful conversion can arrive before the diagnostics thread
    // writes the last recovery event.
    assert!(
        wait_until(Duration::from_secs(5), || {
            engine
                .events()
                .iter()
                .filter(|event| event.starts_with("recovered-from-panic"))
                .count()
                == 3
        }),
        "{:?}",
        engine.events()
    );
    assert!(!engine.log().contains(fault::PANIC_MESSAGE));
    // The composition another frontend was showing is held, not committed.
    assert!(letters(&mut bystander, &mut bystander_editor, "n"));
    assert!(bystander.is_held());
    assert_eq!(bystander_editor.committed, "");
}

/// A letter that keeps the engine's thread for `delay` before it is typed.
#[cfg(feature = "fault-injection")]
fn slow_letter(text: &str, delay: Duration) -> Key {
    Key {
        text: kanade_engine::server::fault::slow_key(text, delay),
        ..Default::default()
    }
}

#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_key_that_takes_long_is_answered_and_every_other_session_stays_as_it_was() {
    let engine = Engine::start("slow-key");
    let mut typing = engine.client().unwrap();
    let mut typed = Editor::default();
    let mut converting = engine.client().unwrap();
    let mut shown = Editor::default();
    let mut idle = engine.client().unwrap();
    let mut empty = Editor::default();
    assert!(letters(&mut typing, &mut typed, "ka"));
    assert!(letters(&mut converting, &mut shown, "nihon"));
    assert!(press(&mut converting, &mut shown, SpecialKey::Space));
    assert_eq!(shown.preedit, "日本");
    // Longer than the steps of one key may take together. What the others
    // send meanwhile waits, for less than queued work may.
    let delay = Duration::from_millis(500);
    std::thread::scope(|scope| {
        let slow = scope.spawn(|| {
            let started = Instant::now();
            let consumed = typing.key(slow_letter("n", delay), context(), false, &mut typed);
            (consumed, started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(100));
        let newcomer = scope.spawn(|| fresh_frontend_converts(&engine));
        let other = scope.spawn(|| convert(&mut idle, &mut empty));
        // What was converted is committed as it was shown.
        assert!(press(&mut converting, &mut shown, SpecialKey::Enter));
        assert_eq!(shown.committed, "日本");
        let (consumed, waited) = slow.join().unwrap();
        assert!(consumed && waited >= delay, "{waited:?}");
        assert!(newcomer.join().unwrap() && other.join().unwrap());
    });
    assert!(typing.is_connected() && !typing.is_held());
    assert!(letters(&mut typing, &mut typed, "i"));
    assert_eq!(typed.preedit, "かに");
    // A reply that comes later than queued work may wait is still delivered,
    // and the acknowledgement that follows it is taken.
    assert!(letters(&mut converting, &mut shown, "nihon"));
    assert!(press(&mut converting, &mut shown, SpecialKey::Space));
    let delay = QUEUE_TIMEOUT + Duration::from_millis(100);
    assert!(typing.key(slow_letter("n", delay), context(), false, &mut typed));
    assert!(letters(&mut typing, &mut typed, "a"));
    assert!(typing.is_connected() && !typing.is_held());
    assert!(press(&mut typing, &mut typed, SpecialKey::Enter));
    assert_eq!(typed.committed, "かにな");
    assert!(press(&mut converting, &mut shown, SpecialKey::Enter));
    assert_eq!(shown.committed, "日本".repeat(2));
    assert_eq!(empty.committed, "日本");
    // Nobody was refused, and nothing gave up.
    let events = engine.events();
    let trouble = |event: &String| event.starts_with("request-") || troubled(event);
    assert!(!events.iter().any(trouble), "{events:?}");
}

/// One turn takes several seconds, far longer than a connection waits for the
/// engine. A frontend that connects meanwhile tries again with every key, and
/// its host stands still for as long as each attempt takes. Only the handshake
/// that came before the engine could know of the long turn is held up.
#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_long_turn_holds_up_one_handshake_and_nobody_after_it() {
    let engine = Engine::start("long-turn");
    let mut stuck = engine.client().unwrap();
    let mut composing = engine.client().unwrap();
    let mut shown = Editor::default();
    assert!(letters(&mut composing, &mut shown, "ka"));
    let long = Duration::from_secs(6);
    let mut waits = Vec::new();
    let mut next = std::thread::scope(|scope| {
        scope.spawn(|| {
            // Its connection gives up. Nothing was composed, so the key goes
            // to the application.
            let mut editor = Editor::default();
            assert!(!stuck.key(slow_letter("a", long), context(), false, &mut editor));
        });
        let began = Instant::now();
        loop {
            let started = Instant::now();
            match engine.client() {
                // The key has not arrived yet.
                Ok(_) if waits.is_empty() => {}
                Ok(client) => break client,
                Err(_) => waits.push(started.elapsed()),
            }
            assert!(began.elapsed() < Duration::from_secs(40), "{waits:?}");
            if waits.len() == 3 {
                // A key on a connection that was open before is refused as
                // fast. The reading stays on display.
                let started = Instant::now();
                assert!(letters(&mut composing, &mut shown, "n"));
                assert!(started.elapsed() < REQUEST_TIMEOUT);
                assert!(composing.is_held());
            }
            // The next key, a tenth of a second later.
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    // Were the others held up as well, there would be three and more of them,
    // and the host would have stood still for most of the turn. A loaded
    // machine may add a pause of its own.
    let long_waits = waits.iter().filter(|wait| **wait >= QUEUE_TIMEOUT);
    assert!(long_waits.count() <= 2, "{waits:?}");
    let held_up: Duration = waits.iter().sum();
    assert!(
        held_up < REQUEST_TIMEOUT * 2,
        "held up for {held_up:?}: {waits:?}"
    );
    // The turn did take long, and the others were told at once.
    assert!(waits.len() > 10, "{waits:?}");
    // The first handshake after it is accepted, and everybody goes on.
    let mut editor = Editor::default();
    assert!(convert(&mut next, &mut editor));
    assert_eq!(editor.committed, "日本");
    assert!(composing.needs_transport());
    composing.reattach(engine.pipe().unwrap()).unwrap();
    assert!(letters(&mut composing, &mut shown, "na"));
    assert!(press(&mut composing, &mut shown, SpecialKey::Enter));
    assert_eq!(shown.committed, "かな");
    let events = engine.events();
    for request in ["hello", "key"] {
        let refused = format!("request-rejected request={request} code=unavailable");
        assert!(
            events.iter().any(|event| event.starts_with(&refused)),
            "{events:?}"
        );
    }
    // Nothing else went wrong: the engine itself goes on.
    let failed = |event: &String| troubled(event) && !event.starts_with("request-");
    assert!(!events.iter().any(failed), "{events:?}");
}

/// A document shows the chosen candidate while the key of another frontend has
/// kept the engine busy for longer than queued work may wait. Nobody waits for
/// the acknowledgement. It is taken up after that key: the choice is learned,
/// and the frontend goes on in the same session.
#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_choice_acknowledged_during_a_long_turn_is_learned() {
    struct Shown<F> {
        editor: Editor,
        before_commit: F,
    }
    impl<F: FnMut()> Document for Shown<F> {
        fn apply(&mut self, reply: &KeyReply) -> bool {
            if reply.commit.is_some() {
                (self.before_commit)();
            }
            self.editor.apply(reply)
        }
        fn finish_reading(&mut self, reading: &str) -> bool {
            self.editor.finish_reading(reading)
        }
    }
    /// Converts in an ordinary field, where choices are learned.
    fn display(client: &mut Client<Pipe>, document: &mut impl Document) -> bool {
        let letters = "nihon".chars().map(|letter| Key {
            text: letter.into(),
            ..Default::default()
        });
        let space = Key {
            special: SpecialKey::Space as i32,
            ..Default::default()
        };
        letters.chain([space]).all(|key| {
            let context = Context {
                privacy: Privacy::Normal as i32,
                app: "com.example.Editor".into(),
                ..Default::default()
            };
            client.key(key, context, false, document)
        })
    }
    let engine = Engine::start("late-acknowledgement");
    let mut client = engine.client().unwrap();
    let mut other = engine.client().unwrap();
    let (begin, begun) = std::sync::mpsc::channel();
    let chosen = std::thread::scope(|scope| {
        scope.spawn(move || {
            begun.recv().unwrap();
            // The connection gives up on it after a while, the engine does not.
            let long = slow_letter("a", Duration::from_secs(4));
            other.key(long, context(), false, &mut Editor::default());
        });
        let mut document = Shown {
            editor: Editor::default(),
            before_commit: || {
                begin.send(()).unwrap();
                // A handshake that fails has waited in vain, so by then the
                // engine has been busy for long enough.
                let busy = || engine.client().is_err();
                assert!(wait_until(Duration::from_secs(20), busy));
            },
        };
        assert!(display(&mut client, &mut document));
        let second = document.editor.page.as_ref().unwrap().items[1].clone();
        assert_ne!(document.editor.preedit, second.value);
        assert!(client.select(second.handle.unwrap(), Privacy::Normal, &mut document));
        assert_eq!(document.editor.committed, second.value);
        second.value
    });
    assert!(wait_until(Duration::from_secs(20), || engine
        .client()
        .is_ok()));
    assert!(!client.needs_transport(), "{:?}", engine.events());
    // It is learned in the background.
    let learned = || {
        let mut editor = Editor::default();
        let mut fresh = engine.client().unwrap();
        display(&mut fresh, &mut editor) && editor.preedit == chosen
    };
    assert!(wait_until(Duration::from_secs(10), learned));
    let mut editor = Editor::default();
    assert!(display(&mut client, &mut editor) && !client.is_held());
    assert_eq!(editor.preedit, chosen);
    let events = engine.events();
    // Handshakes were refused meanwhile, and no acknowledgement was.
    let failed = |event: &String| {
        event.contains("request=ack") || troubled(event) && !event.starts_with("request-")
    };
    assert!(!events.iter().any(failed), "{events:?}");
}

/// Everything at once, for `KANADE_SOAK_SECONDS` (twenty by default):
/// frontends that convert without a pause, peers that connect and leave, and
/// an engine that is frozen for longer than any limit every few seconds.
/// Whatever each frontend meets, the engine process must still be the same
/// one at the end, with no fatal record and no panic.
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn mixed_load_for_a_while_never_ends_the_engine() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let seconds = std::env::var("KANADE_SOAK_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(20);
    let engine = Arc::new(Engine::start("soak"));
    let process = engine.id();
    let stop = Arc::new(AtomicBool::new(false));
    let converted = Arc::new(AtomicUsize::new(0));
    let interrupted = Arc::new(AtomicUsize::new(0));
    let frontends: Vec<_> = (0..8)
        .map(|_| {
            let (engine, stop) = (engine.clone(), stop.clone());
            let (converted, interrupted) = (converted.clone(), interrupted.clone());
            std::thread::spawn(move || {
                let mut client = None;
                let mut editor = Editor::default();
                let mut own = 0;
                while !stop.load(Ordering::Acquire) {
                    let Some(connected) = client.as_mut() else {
                        client = engine.client().ok();
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    if connected.needs_transport()
                        && !engine
                            .pipe()
                            .is_ok_and(|pipe| connected.reattach(pipe).is_ok())
                    {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    let before = editor.committed.len();
                    if convert(connected, &mut editor) && &editor.committed[before..] == "日本" {
                        own += 1;
                        converted.fetch_add(1, Ordering::Relaxed);
                    } else {
                        // The engine was frozen while this was in flight.
                        // End what is displayed, as leaving the field does.
                        interrupted.fetch_add(1, Ordering::Relaxed);
                        assert!(!connected.finish(&mut editor));
                    }
                }
                own
            })
        })
        .collect();
    let leavers: Vec<_> = (0..2)
        .map(|_| {
            let (endpoint, stop) = (engine.endpoint.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    if let Ok(mut pipe) = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&endpoint)
                    {
                        let _ = pipe.write_all(&hello()[..3]);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut round = 0;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(2));
        round += 1;
        if round % 3 == 0 {
            let frozen = Frozen::suspend(&[process]);
            std::thread::sleep(KEY_TIMEOUT + Duration::from_millis(300));
            drop(frozen);
        }
    }
    stop.store(true, Ordering::Release);
    let each: Vec<usize> = frontends
        .into_iter()
        .map(|frontend| frontend.join().unwrap())
        .collect();
    for leaver in leavers {
        leaver.join().unwrap();
    }
    let events = engine.events();
    println!(
        "{seconds} s: {} conversions, {} interrupted, per frontend {each:?}, {} failure records",
        converted.load(Ordering::Relaxed),
        interrupted.load(Ordering::Relaxed),
        events.iter().filter(|event| troubled(event)).count()
    );
    assert!(engine.running());
    assert_eq!(engine.id(), process);
    assert!(
        !events
            .iter()
            .any(|event| event.starts_with("fatal-") || event.starts_with("panicked")),
        "{events:?}"
    );
    // Nobody was shut out: every frontend converted between the disturbances.
    assert!(each.iter().all(|&own| own > 0), "{each:?}");
    assert!(wait_until(Duration::from_secs(20), || {
        fresh_frontend_converts(&engine)
    }));
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn files_that_cannot_be_read_leave_conversion_working_and_unchanged() {
    // Written by a newer version, and cut off in the middle of a record.
    let settings = "learning = true\nfrom_a_newer_version = 1\n";
    let learning = "{\"records\":[{\"id\":";
    let mut engine = Engine::start_with_files(
        "unreadable",
        &[
            ("kanade/settings.toml", settings),
            ("kanade/learning.json", learning),
        ],
    );
    assert!(fresh_frontend_converts(&engine));
    let events = engine.events();
    for expected in [
        "settings-unreadable file=settings reason=invalid-contents",
        "learning-store-unreadable file=learning reason=invalid-contents",
    ] {
        assert!(events.iter().any(|event| event == expected), "{events:?}");
    }
    assert!(
        !events.iter().any(|event| event.starts_with("fatal-")),
        "{events:?}"
    );
    engine.stop();
    let read = |path: &str| std::fs::read_to_string(engine.data().join(path)).unwrap();
    assert_eq!(read("kanade/settings.toml"), settings);
    assert_eq!(read("kanade/learning.json"), learning);
}

/// Another program has the settings, the learning store and the registered
/// words open, without sharing them, and lets them go only after the engine has
/// started without them. Nobody opens the settings application.
#[test]
fn files_in_use_for_the_whole_start_are_read_while_nobody_types() {
    use std::{fs::File, os::windows::fs::OpenOptionsExt};
    let small = Small::new();
    let mut held = vec![];
    let engine = Engine::start_prepared(
        "busy-files",
        |data| {
            let folder = data.join("kanade");
            std::fs::create_dir(&folder).unwrap();
            let settings = folder.join("settings.toml");
            std::fs::write(&settings, "punctuation_method = \"comma_period\"\n").unwrap();
            let learning = folder.join("learning.json");
            let mut store = kanade_learn::Store::default();
            let chosen = kanade_learn::Correction {
                reading: "あい".into(),
                accepted: "藍".into(),
                rejected: None,
                evidence: kanade_learn::Evidence::Weak,
            };
            store.apply(chosen, 1, false).unwrap();
            store.save(&learning).unwrap();
            let words = register(data, "ああ", "登録語");
            for file in [settings, learning, words] {
                let open = File::options().read(true).share_mode(0).open(file);
                held.push(open.unwrap());
            }
        },
        |command| small.given_to(command),
    );
    // What a frontend that connects now makes of two keys and a comma, and of
    // the same keys without the comma when Space and Enter follow them.
    let converted = |second: &str| {
        let mut client = engine.client().unwrap();
        let mut editor = Editor::default();
        let ordinary = || Context {
            privacy: Privacy::Normal as i32,
            app: "com.example.Editor".into(),
            ..Default::default()
        };
        for text in ["a", second, ","] {
            let key = Key {
                text: text.into(),
                ..Default::default()
            };
            assert!(client.key(key, ordinary(), false, &mut editor));
        }
        let typed = std::mem::take(&mut editor.preedit);
        for special in [SpecialKey::Backspace, SpecialKey::Space, SpecialKey::Enter] {
            let key = Key {
                special: special as i32,
                ..Default::default()
            };
            assert!(client.key(key, ordinary(), false, &mut editor));
        }
        (typed, editor.committed)
    };
    let named = |expected: &[&str]| {
        let events = engine.events();
        expected.iter().all(|name| events.iter().any(|e| e == name))
    };
    let unread = [
        "settings-unreadable file=settings reason=in-use",
        "learning-store-unreadable file=learning reason=in-use",
        "user-dictionary-unreadable file=user-dictionary reason=in-use",
    ];
    assert!(
        wait_until(Duration::from_secs(30), || named(&unread)),
        "{:?}",
        engine.events()
    );
    assert_eq!(converted("i"), ("あい、".into(), "愛".into()));
    assert_ne!(converted("a").1, "登録語");
    drop(held);
    let recovered = [
        "settings-recovered",
        "learning-store-recovered",
        "user-dictionary-recovered",
    ];
    assert!(
        wait_until(Duration::from_secs(30), || named(&recovered)),
        "{:?}",
        engine.events()
    );
    assert_eq!(converted("i"), ("あい，".into(), "藍".into()));
    // Settings that could not be read keep applications from the registered
    // words as well, so these are offered only now.
    assert_eq!(converted("a").1, "登録語");
    assert!(engine.running());
}

/// Words that a backup or a scan has open at the moment of the start come a
/// little later. They neither hold the start up nor are missed for good.
#[test]
fn registered_words_in_use_for_a_moment_do_not_hold_up_the_start() {
    use std::{fs::File, os::windows::fs::OpenOptionsExt};
    let small = Small::new();
    let mut held = None;
    let engine = Engine::start_prepared(
        "busy-words",
        |data| {
            let words = register(data, "ああ", "登録語");
            held = Some(
                File::options()
                    .read(true)
                    .share_mode(0)
                    .open(words)
                    .unwrap(),
            );
        },
        |command| small.given_to(command),
    );
    // It serves while the file is still held.
    assert!(fresh_frontend_converts(&engine));
    drop(held);
    let recovered = || {
        let events = engine.events();
        events.iter().any(|e| e == "user-dictionary-recovered")
    };
    assert!(
        wait_until(Duration::from_secs(30), recovered),
        "{:?}",
        engine.events()
    );
}

/// The attribute can come with a copy of the data directory, or from a change
/// to every file in it. The lock holds nothing: it is only locked.
#[test]
fn a_read_only_lock_keeps_out_a_second_engine_and_not_the_first() {
    let small = Small::new();
    let mut lock = PathBuf::new();
    let engine = Engine::start_prepared(
        "read-only-lock",
        |data| {
            lock = data.join("engine.lock");
            std::fs::write(&lock, "").unwrap();
            set_read_only(&lock, true);
        },
        |command| small.given_to(command),
    );
    assert!(fresh_frontend_converts(&engine), "{:?}", engine.events());
    // The lock still keeps another engine from the same data.
    let mut second = engine_command(&label("read-only-second"), engine.data());
    small.given_to(&mut second);
    let mut second = second.spawn().unwrap();
    let code = exit_code(&mut second, Duration::from_secs(30));
    let _ = second.kill();
    assert_eq!(code, Some(2), "{:?}", engine.events());
    let refused = |event: &&String| *event == "fatal-already-running";
    assert_eq!(engine.events().iter().filter(refused).count(), 1);
    assert!(engine.running());
    // Nobody took the attribute off.
    assert!(std::fs::metadata(&lock).unwrap().permissions().readonly());
    set_read_only(&lock, false);
}

#[test]
fn an_engine_whose_files_are_all_read_only_converts_and_records_it_elsewhere() {
    let small = Small::new();
    let mut engine = Engine::start_with("read-only-files", |command| small.given_to(command));
    assert!(fresh_frontend_converts(&engine));
    engine.stop();
    let written = files(engine.data());
    for file in &written {
        set_read_only(file, true);
    }
    let before = engine.log();
    let elsewhere = Elsewhere::new();
    engine.restart_elsewhere(&elsewhere, &small);
    assert!(fresh_frontend_converts(&engine), "{:?}", elsewhere.events());
    let events = elsewhere.events();
    assert_eq!(events[0], "log-unwritable reason=permission-denied");
    assert!(
        !events.iter().any(|event| event.starts_with("fatal-")),
        "{events:?}"
    );
    engine.stop();
    assert_eq!(engine.log(), before);
    for file in &written {
        set_read_only(file, false);
    }
}

/// Approves a folder for each name. Each has a dictionary that offers its name
/// for one reading.
fn approve_projects(data: &Path, sources: &Path, names: &[&str]) {
    use kanade_indexer::{Generation, Project, Registry, Term, directory_binding, write_json};
    let projects = data.join("kanade/projects");
    let mut registry = Registry::default();
    for (approval, name) in (1..).zip(names) {
        let root = sources.join(name);
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        registry.projects.push(Project {
            id: (*name).into(),
            approval,
            directory_binding: Some(directory_binding(&root).unwrap()),
            root,
            monitoring: false,
            apps: vec!["com.example.Editor".into()],
            enabled: true,
            readings: Default::default(),
        });
        let term = Term {
            reading: "カナデ".into(),
            value: (*name).into(),
        };
        let generation = Generation {
            generation: 1,
            approval,
            files: [("source.rs".into(), vec![term])].into(),
        };
        let folder = projects.join(name);
        write_json(&folder.join("generation-1.json"), &generation).unwrap();
        write_json(&folder.join("current.json"), &1u64).unwrap();
    }
    registry.save(&projects).unwrap();
    let settings = data.join("kanade/settings.toml");
    std::fs::write(settings, "project_dictionary = true\n").unwrap();
}
/// The project terms that the first conversion of a new frontend offers.
fn offered(engine: &Engine) -> Vec<String> {
    let mut client = engine.client().unwrap();
    let mut editor = Editor::default();
    let context = Context {
        privacy: Privacy::Normal as i32,
        app: "com.example.Editor".into(),
        ..Default::default()
    };
    let space = Key {
        special: SpecialKey::Space as i32,
        ..Default::default()
    };
    let letters = "kanade".chars().map(|letter| Key {
        text: letter.into(),
        ..Default::default()
    });
    for key in letters.chain(Some(space)) {
        assert!(client.key(key, context.clone(), false, &mut editor));
    }
    let page = editor.page.expect("a conversion");
    page.items
        .into_iter()
        .filter(|item| item.source == CandidateSource::Project as i32)
        .map(|item| item.value)
        .collect()
}
/// Waits for the project dictionaries' part of the log, which has a thread of
/// its own.
fn records(engine: &Engine, expected: &[&str]) -> bool {
    wait_until(Duration::from_secs(30), || {
        let mut events = engine.events();
        events.retain(|event| event.starts_with("project-"));
        events == expected
    })
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn an_approved_folder_that_does_not_answer_holds_up_neither_the_start_nor_input() {
    let sources = tempfile::tempdir().unwrap();
    let mut held = None;
    let mut engine = Engine::start_prepared(
        "folder-held",
        |data| {
            approve_projects(data, sources.path(), &["far", "near"]);
            held = Some(kanade_indexer::fault::hold(&sources.path().join("far")));
        },
        |_| {},
    );
    // It serves, although one look has not come to an end yet.
    assert!(fresh_frontend_converts(&engine));
    assert!(offered(&engine).is_empty());
    drop(held);
    assert!(wait_until(Duration::from_secs(30), || {
        offered(&engine) == ["far", "near"]
    }));
    // An ordinary start leaves nothing in the log either.
    engine.restart();
    assert!(wait_until(Duration::from_secs(30), || {
        offered(&engine) == ["far", "near"]
    }));
    assert!(records(&engine, &[]));
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn project_dictionaries_that_cannot_be_read_are_recorded_and_looked_for_again() {
    let sources = tempfile::tempdir().unwrap();
    let (root, away) = (sources.path().join("lost"), sources.path().join("away"));
    let mut engine = Engine::start_prepared(
        "projects-unreadable",
        |data| {
            approve_projects(data, sources.path(), &["kept", "lost"]);
            std::fs::rename(&root, &away).unwrap();
        },
        |_| {},
    );
    assert!(fresh_frontend_converts(&engine));
    assert!(wait_until(Duration::from_secs(30), || {
        offered(&engine) == ["kept"]
    }));
    let left_out = "project-dictionaries-left-out count=1";
    assert!(records(&engine, &[left_out]));
    // Nobody asks for a reload after the volume has come back.
    std::fs::rename(&away, &root).unwrap();
    assert!(wait_until(Duration::from_secs(60), || {
        offered(&engine) == ["kept", "lost"]
    }));
    let complete = "project-dictionaries-left-out count=0";
    assert!(records(&engine, &[left_out, complete]));
    // Approvals that end in the middle of one tell of no project at all.
    let registry = engine.data().join("kanade/projects/registry.json");
    let saved = std::fs::read(&registry).unwrap();
    std::fs::write(&registry, &saved[..saved.len() / 2]).unwrap();
    engine.restart();
    let unreadable = "project-approvals-unreadable";
    assert!(records(&engine, &[left_out, complete, unreadable]));
    assert!(fresh_frontend_converts(&engine));
    assert!(offered(&engine).is_empty());
    let events = engine.events();
    assert!(
        !events.iter().any(|event| event.starts_with("fatal-")),
        "{events:?}"
    );
    engine.stop();
    assert_eq!(std::fs::read(&registry).unwrap(), saved[..saved.len() / 2]);
    for private in ["lost", "kept", "away", "Editor", "registry"] {
        assert!(!engine.log().contains(private), "{private}");
    }
}

#[test]
fn the_engine_is_built_without_a_console() {
    // Subsystem 2 is the windowed one: the system gives such a process no
    // console window, however it is started.
    let image = std::fs::read(env!("CARGO_BIN_EXE_kanade-engine")).unwrap();
    let header = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;
    assert_eq!(&image[header..header + 4], b"PE\0\0");
    let subsystem = u16::from_le_bytes(image[header + 92..header + 94].try_into().unwrap());
    assert_eq!(subsystem, 2);
}
