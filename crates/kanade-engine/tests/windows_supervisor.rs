// SPDX-License-Identifier: MIT
//! The supervisor process on Windows: it starts the engine again whenever it
//! ends and records how it ended. Every test uses a private endpoint and a
//! temporary data directory, so an installed engine is never reached.
#![cfg(windows)]
mod windows_support;

use kanade_ipc::{
    frontend::{Client, Document},
    windows::Pipe,
    *,
};
use std::time::Duration;
use windows_support::{Engine, label, leaves_crash_records, terminate, wait_until};

#[derive(Default)]
struct Editor(String);
impl Document for Editor {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        if let Some(commit) = &reply.commit {
            self.0.push_str(&commit.value);
        }
        true
    }
    fn finish_reading(&mut self, reading: &str) -> bool {
        self.0.push_str(reading);
        true
    }
}
fn convert(client: &mut Client<Pipe>, editor: &mut Editor) -> bool {
    let context = || Context {
        privacy: Privacy::Private as i32,
        ..Default::default()
    };
    let letters = "nihon".chars().map(|letter| Key {
        text: letter.into(),
        ..Default::default()
    });
    let specials = [SpecialKey::Space, SpecialKey::Enter].map(|special| Key {
        special: special as i32,
        ..Default::default()
    });
    letters
        .chain(specials)
        .all(|key| client.key(key, context(), false, editor))
}
fn count(events: &[String], event: &str) -> usize {
    events.iter().filter(|line| *line == event).count()
}
/// Each engine checks the optional dictionary asynchronously, even if it
/// cannot start. The learning log has its own single-event test.
fn startup_events(events: &[String]) -> impl Iterator<Item = &str> {
    events
        .iter()
        .map(String::as_str)
        .filter(|event| *event != "correction-dictionary-unreadable")
}

/// Keep the startup sequence independent of slow successful calls.
fn names(events: &[String]) -> Vec<&str> {
    assert!(count(events, "correction-dictionary-unreadable") <= 1);
    startup_events(events)
        .map(|event| event.split(' ').next().unwrap_or_default())
        .filter(|name| *name != "worker-call-slow")
        .collect()
}

#[test]
fn an_engine_that_cannot_start_is_tried_again_and_each_exit_is_recorded() {
    let label = label("unstartable");
    // A development build opens the dictionary that this variable names.
    let missing_dictionary = |command: &mut std::process::Command| {
        command.arg("--supervise").env(
            "KANADE_RUST_DICTIONARY",
            r"C:\kanade-test\no-such-dictionary.knd",
        );
    };
    let supervisor = Engine::spawn_with(&label, missing_dictionary);
    assert!(
        wait_until(Duration::from_secs(30), || {
            supervisor
                .events()
                .iter()
                .any(|event| event == "engine-restarted count=2")
        }),
        "{:?}",
        supervisor.events()
    );
    let events = supervisor.events();
    // The engine says why it could not start; the supervisor says how it
    // ended and that it started it again.
    let (names, details): (Vec<_>, Vec<_>) = startup_events(&events)
        .take(7)
        .map(|event| event.split_once(' ').unwrap_or((event, "")))
        .unzip();
    assert_eq!(
        names,
        [
            "watch-started",
            "rust-dictionary-rejected",
            "engine-exited",
            "engine-restarted",
            "rust-dictionary-rejected",
            "engine-exited",
            "engine-restarted",
        ]
    );
    // There is no dictionary, so the start stopped before any connection was
    // admitted. The record says so in a predefined word and nothing else.
    assert_eq!(
        details,
        ["", "", "code=1", "count=1", "", "code=1", "count=2"]
    );
    // A second supervisor for the same endpoint leaves the first in charge.
    let mut second = Engine::spawn_with(&label, missing_dictionary);
    assert_eq!(second.exit_code(Duration::from_secs(10)), Some(0));
    assert!(second.events().is_empty());
    assert!(supervisor.running());
    assert_eq!(count(&supervisor.events(), "watch-started"), 1);
}

#[test]
fn an_unknown_mode_is_refused() {
    let mut engine = Engine::spawn_with(&label("usage"), |command| {
        command.arg("--watch");
    });
    assert_eq!(engine.exit_code(Duration::from_secs(10)), Some(64));
    assert!(engine.events().is_empty());
}

/// A crash record holds the stacks of a process, and these hold the reading
/// that is being typed. The mode is checked and not a crash: where the mode
/// is missing, a crash here would leave a record and might be sent on.
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn neither_the_supervisor_nor_the_engine_leaves_a_crash_record() {
    use std::os::windows::process::CommandExt;
    let supervisor = Engine::start_supervised_with("crash-record", |command| {
        // CREATE_DEFAULT_ERROR_MODE, which a program gets at sign-in. The
        // shell that runs this test may have another one to hand down.
        command.creation_flags(0x0400_0000);
    });
    let engines = supervisor.supervised();
    assert_eq!(engines.len(), 1);
    for process in [supervisor.id()].iter().chain(&engines) {
        assert!(!leaves_crash_records(*process), "{process}");
    }
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn an_engine_that_ends_is_started_again_and_frontends_continue() {
    let mut supervisor = Engine::start_supervised("ended");
    let mut client = supervisor.client().unwrap();
    let mut editor = Editor::default();
    assert!(convert(&mut client, &mut editor));
    for round in 1..=3 {
        let [engine] = supervisor.supervised()[..] else {
            panic!("expected one engine");
        };
        // Ended from outside, as by a closed console window or a task manager.
        terminate(engine);
        supervisor.wait_for_start(round + 1);
        assert_ne!(supervisor.supervised(), [engine]);
        // The frontend notices before its next key and continues on the new
        // engine, so no key reaches the application as a plain letter.
        assert!(client.needs_transport());
        assert!(wait_until(Duration::from_secs(10), || {
            supervisor
                .pipe()
                .is_ok_and(|pipe| client.reattach(pipe).is_ok())
        }));
        assert!(convert(&mut client, &mut editor));
    }
    assert_eq!(editor.0, "日本".repeat(4));
    let events = supervisor.events();
    assert_eq!(count(&events, "watch-started"), 1);
    assert_eq!(count(&events, "engine-started"), 4);
    assert_eq!(count(&events, "engine-exited code=1"), 3);
    for restart in 1..=3 {
        assert_eq!(
            count(&events, &format!("engine-restarted count={restart}")),
            1
        );
    }
    assert!(supervisor.running());
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn an_engine_started_by_other_means_is_taken_over_only_after_it_ends() {
    // An engine that an older sign-in entry started directly.
    let other = Engine::start("other");
    let supervisor = Engine::spawn_with(other.label(), |command| {
        command.arg("--supervise");
    });
    assert!(wait_until(Duration::from_secs(10), || {
        supervisor.events() == ["watch-started"]
    }));
    std::thread::sleep(Duration::from_secs(5));
    // No second engine was started against the one that serves.
    assert_eq!(supervisor.events(), ["watch-started"]);
    assert!(supervisor.supervised().is_empty());
    assert!(other.running());
    drop(other);
    assert!(
        wait_until(Duration::from_secs(30), || {
            supervisor
                .events()
                .iter()
                .any(|event| event == "engine-started")
        }),
        "{:?}",
        supervisor.events()
    );
    let mut client = supervisor.client().unwrap();
    let mut editor = Editor::default();
    assert!(convert(&mut client, &mut editor));
    assert_eq!(editor.0, "日本");
    // The engine it started says that its converter is ready before it serves.
    let events = supervisor.events();
    assert_eq!(
        names(&events),
        ["watch-started", "rust-core-started", "engine-started"],
        "{events:?}"
    );
}
