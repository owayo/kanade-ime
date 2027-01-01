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
use windows_support::{
    Denied, Elsewhere, Engine, Frozen, Small, files, label, leaves_crash_records, terminate,
    wait_until,
};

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
fn press(client: &mut Client<Pipe>, editor: &mut Editor, key: Key) -> bool {
    let context = Context {
        privacy: Privacy::Private as i32,
        ..Default::default()
    };
    client.key(key, context, false, editor)
}
fn special(key: SpecialKey) -> Key {
    Key {
        special: key as i32,
        ..Default::default()
    }
}
fn letters(client: &mut Client<Pipe>, editor: &mut Editor, text: &str) -> bool {
    text.chars().all(|letter| {
        let key = Key {
            text: letter.into(),
            ..Default::default()
        };
        press(client, editor, key)
    })
}
fn convert(client: &mut Client<Pipe>, editor: &mut Editor) -> bool {
    letters(client, editor, "nihon")
        && press(client, editor, special(SpecialKey::Space))
        && press(client, editor, special(SpecialKey::Enter))
}
/// A frontend that holds the reading か goes on with it on the next engine.
fn continues_with_its_reading(
    supervisor: &Engine,
    client: &mut Client<Pipe>,
    editor: &mut Editor,
) -> bool {
    client.needs_transport()
        && wait_until(Duration::from_secs(10), || {
            supervisor
                .pipe()
                .is_ok_and(|pipe| client.reattach(pipe).is_ok())
        })
        && letters(client, editor, "na")
        && press(client, editor, special(SpecialKey::Enter))
        && editor.0 == "かな"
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

/// Nothing can be made in the data directory, so neither can its log. An
/// engine that cannot start there still says why, in a folder of the user that
/// is kept or, if that one cannot be used either, among the temporary files.
#[test]
fn an_engine_that_cannot_use_its_data_directory_says_why_elsewhere() {
    for kept in [true, false] {
        let elsewhere = Elsewhere::new();
        let [local, _] = elsewhere.folders();
        let _unkept = (!kept).then(|| Denied::on(&local));
        let mut denied = None;
        let mut engine = Engine::spawn_prepared(
            &label("denied"),
            |data| denied = Some(Denied::on(data)),
            |command| elsewhere.given_to(command),
        );
        assert_eq!(engine.exit_code(Duration::from_secs(30)), Some(1));
        assert!(files(engine.data()).is_empty());
        assert_eq!(
            elsewhere.events(),
            [
                "log-unwritable reason=permission-denied",
                "fatal-configuration reason=permission-denied"
            ]
        );
        let [log] = &elsewhere.logs()[..] else {
            panic!("{:?}", elsewhere.logs());
        };
        let folder = if kept {
            "local/kanade-ime-logs"
        } else {
            "temp"
        };
        assert!(log.starts_with(folder), "{log:?}");
        // The name of its folder tells the directories apart, not what they
        // are called.
        let named = engine.data().file_name().unwrap().to_string_lossy();
        assert!(!log.to_string_lossy().contains(&*named), "{log:?}");
    }
}

/// The supervisor records how that engine ended. Its records belong with those
/// of the engine, there and, once the directory can be used, in its own log.
#[test]
fn a_supervisor_records_such_an_engine_in_the_same_place_and_returns_with_it() {
    let small = Small::new();
    let elsewhere = Elsewhere::new();
    let mut denied = None;
    let supervisor = Engine::spawn_prepared(
        &label("denied-supervised"),
        |data| denied = Some(Denied::on(data)),
        |command| {
            elsewhere.given_to(command);
            small.given_to(command);
            command.arg("--supervise");
        },
    );
    let recorded = |events: &[String], event: &str| events.iter().any(|line| line == event);
    assert!(
        wait_until(Duration::from_secs(30), || {
            recorded(&elsewhere.events(), "engine-restarted count=2")
        }),
        "{:?}",
        elsewhere.events()
    );
    assert!(files(supervisor.data()).is_empty());
    let events = elsewhere.events();
    let unwritable = "log-unwritable reason=permission-denied";
    let fatal = "fatal-configuration reason=permission-denied";
    assert_eq!(
        events[..9],
        [
            unwritable,
            "watch-started",
            unwritable,
            fatal,
            "engine-exited code=1",
            "engine-restarted count=1",
            unwritable,
            fatal,
            "engine-exited code=1",
        ]
    );
    assert_eq!(elsewhere.logs().len(), 1);
    drop(denied);
    // The next engine starts, and its own log has the records of both again.
    assert!(
        wait_until(Duration::from_secs(60), || {
            recorded(&supervisor.events(), "engine-started")
        }),
        "{:?}",
        supervisor.events()
    );
    let [engine] = supervisor.supervised()[..] else {
        panic!("expected one engine");
    };
    terminate(engine);
    assert!(
        wait_until(Duration::from_secs(30), || {
            recorded(&supervisor.events(), "engine-exited code=1")
        }),
        "{:?}",
        supervisor.events()
    );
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

/// Somebody clears the logs before reproducing a problem, and removes the
/// folder with them. What the supervisor records next is how the engine ended.
#[test]
fn an_exit_is_recorded_after_the_log_folder_was_removed() {
    let small = Small::new();
    let supervisor = Engine::start_supervised_with("cleared", |command| small.given_to(command));
    let [engine] = supervisor.supervised()[..] else {
        panic!("expected one engine");
    };
    // A writer may have the file open for the moment of one line.
    let logs = supervisor.data().join("logs");
    assert!(wait_until(Duration::from_secs(10), || {
        std::fs::remove_dir_all(&logs).is_ok() && !logs.exists()
    }));
    terminate(engine);
    // Nothing is left of the first start, so this is the second one.
    let restarted = || count(&supervisor.events(), "engine-started") == 1;
    assert!(
        wait_until(Duration::from_secs(60), restarted),
        "{:?}",
        supervisor.events()
    );
    let events = supervisor.events();
    assert_eq!(count(&events, "engine-exited code=1"), 1, "{events:?}");
    assert_eq!(count(&events, "engine-restarted count=1"), 1, "{events:?}");
    assert_ne!(supervisor.supervised(), [engine]);
}

/// The process is there and does nothing, as if it could not get on. It keeps
/// its pipe, so no frontend starts another engine. The supervisor has the
/// limits of a release, so this takes the forty seconds that it waits. In the
/// same time another engine takes longer than that to start.
#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; takes more than half a minute"]
fn an_engine_that_falls_silent_is_replaced_and_one_that_starts_slowly_is_not() {
    std::thread::scope(|scope| {
        scope.spawn(a_start_that_takes_long_is_waited_for);
        an_engine_that_falls_silent_is_replaced_and_frontends_continue();
    });
}
#[cfg(feature = "fault-injection")]
fn a_start_that_takes_long_is_waited_for() {
    use kanade_engine::server::fault;
    // Forty-five seconds, and the supervisor gives up after forty without a
    // sign. The engine gives one in each interval from its first moment on.
    let supervisor = Engine::start_supervised_with("slow-start", |command| {
        command.env(fault::SLOW_START, "45000");
    });
    let mut client = supervisor.client().unwrap();
    let mut editor = Editor::default();
    assert!(convert(&mut client, &mut editor));
    let events = supervisor.events();
    assert_eq!(
        names(&events),
        ["watch-started", "rust-core-started", "engine-started"],
        "{events:?}"
    );
}
fn an_engine_that_falls_silent_is_replaced_and_frontends_continue() {
    let mut supervisor = Engine::start_supervised("silent");
    let mut client = supervisor.client().unwrap();
    let mut editor = Editor::default();
    assert!(letters(&mut client, &mut editor, "ka"));
    let [engine] = supervisor.supervised()[..] else {
        panic!("expected one engine");
    };
    // Not while it writes its log, which would stay locked for as long.
    let log = supervisor.data().join("logs/engine-events.log");
    let frozen = loop {
        let frozen = Frozen::suspend(&[engine]);
        if std::fs::read(&log).is_ok() {
            break frozen;
        }
        drop(frozen);
    };
    // The key that meets it is used up, and the reading stays on display.
    assert!(letters(&mut client, &mut editor, "x"));
    assert!(client.is_held());
    // The next one has its own time to start, which a loaded machine needs.
    assert!(
        wait_until(Duration::from_secs(90), || {
            count(&supervisor.events(), "engine-restarted count=1") == 1
        }),
        "{:?}",
        supervisor.events()
    );
    supervisor.wait_for_start(2);
    assert_ne!(supervisor.supervised(), [engine]);
    drop(frozen);
    assert!(continues_with_its_reading(
        &supervisor,
        &mut client,
        &mut editor
    ));
    // From here on it is the same as for an engine that ended by itself.
    let events = supervisor.events();
    let end = events
        .iter()
        .skip_while(|event| *event != "engine-unresponsive")
        .take(3);
    assert!(
        end.eq([
            "engine-unresponsive",
            "engine-exited code=1",
            "engine-restarted count=1",
        ]),
        "{events:?}"
    );
    assert!(supervisor.running());
}

#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn an_engine_whose_thread_is_stuck_ends_itself_and_frontends_continue() {
    use kanade_engine::server::fault;
    // Twelve looks, half a second apart, stand for the minute of a release. The
    // supervisor goes on waiting for five seconds at a time.
    let mut supervisor = Engine::start_supervised_with("stuck", |command| {
        command.env(fault::WATCH_INTERVAL, "500");
    });
    let mut client = supervisor.client().unwrap();
    let mut editor = Editor::default();
    assert!(letters(&mut client, &mut editor, "ka"));
    // The conversion of this key does not end. The rest of the process runs.
    let endless = Key {
        text: fault::slow_key("n", Duration::from_secs(3600)),
        ..Default::default()
    };
    assert!(press(&mut client, &mut editor, endless));
    assert!(client.is_held());
    supervisor.wait_for_start(2);
    assert!(continues_with_its_reading(
        &supervisor,
        &mut client,
        &mut editor
    ));
    let events = supervisor.events();
    for event in [
        "fatal-engine-stalled turn=key elapsed_ms=6000",
        "engine-exited code=1",
        "engine-restarted count=1",
    ] {
        assert_eq!(count(&events, event), 1, "{event}: {events:?}");
    }
    // It ended itself; the supervisor had no reason to.
    assert_eq!(count(&events, "engine-unresponsive"), 0, "{events:?}");
}

#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_start_that_does_not_end_is_given_up() {
    use kanade_engine::server::fault;
    // Nobody supervises this one. Sixty looks stand for the five minutes.
    let mut stuck = Engine::spawn_with(&label("stuck-start"), |command| {
        command
            .env(fault::WATCH_INTERVAL, "50")
            .env(fault::SLOW_START, "3600000");
    });
    assert_eq!(stuck.exit_code(Duration::from_secs(60)), Some(1));
    let events = stuck.events();
    let recorded: Vec<_> = startup_events(&events).collect();
    assert_eq!(
        recorded,
        ["fatal-engine-stalled turn=start elapsed_ms=3000"]
    );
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
