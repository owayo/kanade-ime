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
use windows_support::{Engine, children, label, leaves_crash_records, terminate, wait_until};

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
/// Each engine checks the optional dictionary asynchronously, even if the
/// worker cannot start. The learning log has its own single-event test.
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
/// The `name=number` fields of a record, in their order.
fn numbers(fields: &str) -> Vec<(&str, u32)> {
    fields
        .split(' ')
        .filter_map(|field| field.split_once('='))
        .filter_map(|(name, value)| Some((name, value.parse().ok()?)))
        .collect()
}

#[test]
fn an_engine_that_cannot_start_is_tried_again_and_each_exit_is_recorded() {
    let label = label("unstartable");
    let missing_worker = |command: &mut std::process::Command| {
        command
            .arg("--supervise")
            .env("KANADE_MOZC_WORKER", r"C:\kanade-test\no-such-worker.exe");
    };
    let supervisor = Engine::spawn_with(&label, missing_worker);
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
            "fatal-worker-start",
            "engine-exited",
            "engine-restarted",
            "fatal-worker-start",
            "engine-exited",
            "engine-restarted",
        ]
    );
    assert_eq!(
        [details[0], details[2], details[3], details[5], details[6]],
        ["", "code=1", "count=1", "code=1", "count=2"]
    );
    // There is no worker and no manifest, so the start stopped before any
    // process existed. The record says so in predefined words and durations:
    // of the attempt, of reading the artifact and of creating the process,
    // which was not tried.
    for failed in [details[1], details[4]] {
        let durations = failed
            .strip_prefix("stage=verify-artifact result=io ")
            .map(numbers);
        assert!(
            matches!(
                durations.as_deref(),
                Some([
                    ("elapsed_ms", _),
                    ("verify_ms", _),
                    ("verify_open_ms", 0),
                    ("spawn_ms", 0)
                ])
            ),
            "{failed}"
        );
    }
    // A second supervisor for the same endpoint leaves the first in charge.
    let mut second = Engine::spawn_with(&label, missing_worker);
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
#[ignore = "requires the locked worker and a debug engine; cargo xtask build-worker"]
fn neither_the_engine_nor_its_worker_leaves_a_crash_record() {
    use std::os::windows::process::CommandExt;
    let supervisor = Engine::start_supervised_with("crash-record", |command| {
        // CREATE_DEFAULT_ERROR_MODE, which a program gets at sign-in. The
        // shell that runs this test may have another one to hand down.
        command.creation_flags(0x0400_0000);
    });
    let engines = supervisor.supervised();
    assert_eq!(engines.len(), 1);
    let workers = children(engines[0], "kanade-mozc-worker.exe");
    assert!(!workers.is_empty());
    for process in [supervisor.id()].iter().chain(&engines).chain(&workers) {
        assert!(!leaves_crash_records(*process), "{process}");
    }
}

#[test]
#[ignore = "requires the locked worker and a debug engine; cargo xtask build-worker"]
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
#[ignore = "requires the locked worker and a debug engine; cargo xtask build-worker"]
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
    // The engine it started says how long its worker took to become ready.
    let events = supervisor.events();
    assert_eq!(
        names(&events),
        ["watch-started", "worker-started", "engine-started"],
        "{events:?}"
    );
}

/// At a sign-in the artifact of the worker took 37 seconds to read, of the
/// 30 that a start had for everything. The start gave the verified artifact
/// up, the engine exited and the supervisor started another. Here every
/// reading takes longer than the budget, so an engine that counted it would
/// never start.
#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "requires the locked worker and a debug engine; takes more than half a minute"]
fn an_engine_starts_although_its_worker_takes_longer_to_verify_than_a_start_may_take() {
    use kanade_mozc::fault;
    let reading = Duration::from_secs(31);
    let supervisor = Engine::spawn_with(&label("slow-disk"), |command| {
        command
            .arg("--supervise")
            .env(fault::SLOW_VERIFICATION, reading.as_millis().to_string());
    });
    let started = wait_until(Duration::from_secs(90), || {
        supervisor
            .events()
            .iter()
            .any(|event| event == "engine-started" || event.starts_with("engine-exited"))
    });
    let events = supervisor.events();
    assert!(started, "{events:?}");
    // One engine, started once: nothing was given up and nothing restarted.
    assert_eq!(
        names(&events),
        ["watch-started", "worker-started", "engine-started"],
        "{events:?}"
    );
    // The record of the start says where the time went: all but a little of
    // it was the engine's own reading, which no limit bounds.
    let ready = events
        .iter()
        .find(|event| event.starts_with("worker-started "))
        .expect("the start of the worker is recorded");
    let [
        ("elapsed_ms", elapsed),
        ("verify_ms", verify),
        ("verify_open_ms", opened),
        ("spawn_ms", spawn),
    ] = numbers(ready)[..]
    else {
        panic!("{events:?}");
    };
    let reading = reading.as_millis() as u32;
    assert!(
        verify >= opened && opened >= reading && elapsed >= verify + spawn,
        "{events:?}"
    );
    assert!(elapsed - verify < 30_000, "{events:?}");
    // And the engine converts.
    let pipe = wait_until(Duration::from_secs(10), || supervisor.pipe().is_ok());
    assert!(pipe);
    let mut client = supervisor.client().unwrap();
    let mut editor = Editor::default();
    assert!(convert(&mut client, &mut editor));
    assert_eq!(editor.0, "日本");
}
