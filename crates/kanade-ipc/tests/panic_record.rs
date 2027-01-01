// SPDX-License-Identifier: MIT
//! A panic leaves a record of where it started and nothing of what it said.
//! The hook and the writer belong to the process. Start each in its own child.
use kanade_ipc::diagnostics::{self, Component, Thread};
use std::{path::Path, process::Command, time::Duration};

fn only(test: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", test, "--nocapture"]);
    command
}

#[test]
fn a_panic_is_recorded_by_thread_and_position_without_its_message() {
    const CHILD: &str = "KANADE_TEST_PANIC_LOG";
    let Ok(file) = std::env::var(CHILD) else {
        for file in ["engine-events.log", "input-events.log"] {
            let output = only("a_panic_is_recorded_by_thread_and_position_without_its_message")
                .env(CHILD, file)
                .output()
                .unwrap();
            assert!(output.status.success(), "{file}: {output:?}");
            if cfg!(debug_assertions) {
                assert!(String::from_utf8_lossy(&output.stderr).contains("char boundary"));
            } else {
                assert!(output.stderr.is_empty(), "{file}");
            }
        }
        return;
    };
    let component = match file.as_str() {
        "engine-events.log" => Component::Engine,
        "input-events.log" => Component::InputMethod,
        _ => unreachable!(),
    };
    let directory =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("kanade-panic-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    diagnostics::start(component, Some(&directory));
    diagnostics::record_panics();
    // The message quotes what was being processed, as a slicing error does.
    let reading = "ひみつのよみ";
    let named = line!() + 4;
    let connection = std::thread::Builder::new()
        .name(Thread::CONNECTION.into())
        .spawn(move || {
            panic!("byte index 4 is not a char boundary of `{reading}`");
        })
        .unwrap();
    assert!(connection.join().is_err());
    let unnamed = line!() + 2;
    let other = std::thread::spawn(|| {
        let _: u32 = "not a number".parse().unwrap();
    });
    assert!(other.join().is_err());
    diagnostics::flush(Duration::from_secs(5));
    let log = std::fs::read_to_string(directory.join(file)).unwrap();
    std::fs::remove_dir_all(&directory).unwrap();
    let records: Vec<_> = log
        .lines()
        .map(|line| line.splitn(3, ' ').nth(2).unwrap())
        .collect();
    assert_eq!(
        records,
        [
            format!("panicked thread=connection at=panic_record.rs:{named}"),
            // A thread this project did not name is not named in the log.
            format!("panicked thread=other at=panic_record.rs:{unnamed}"),
        ]
    );
    for quoted in [reading, "char boundary", "not a number", "ParseIntError"] {
        assert!(!log.contains(quoted), "{quoted}");
    }
}

/// The settings program has no writer and no log until it fails.
#[test]
fn a_panic_of_the_settings_program_is_the_only_thing_it_records() {
    const CHILD: &str = "KANADE_TEST_SETTINGS_PANIC";
    if std::env::var_os(CHILD).is_none() {
        let output = only("a_panic_of_the_settings_program_is_the_only_thing_it_records")
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        // The hook prints nothing. What the program says is its own affair.
        assert!(output.stderr.is_empty(), "{output:?}");
        return;
    }
    let data = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("kanade-settings-panic-{}", std::process::id()));
    let logs = data.join("logs");
    let folder = logs.clone();
    std::panic::set_hook(Box::new(move |info| {
        diagnostics::record_panic_now(Component::Settings, &folder, info);
    }));
    let word = "ひみつのことば";
    std::thread::spawn(move || assert_eq!(word.chars().count(), 7))
        .join()
        .unwrap();
    assert!(!data.exists());
    let began = line!() + 2;
    let failed = std::thread::spawn(move || {
        let _ = std::panic::catch_unwind(|| panic!("no such word: {word}"));
        // The runtime reports a panic again where it cannot unwind any
        // further, as in a window procedure, before it ends the process.
        panic!("panic in a function that cannot unwind");
    });
    assert!(failed.join().is_err());
    let log = std::fs::read_to_string(logs.join("settings-events.log")).unwrap();
    std::fs::remove_dir_all(&data).unwrap();
    let records: Vec<_> = log
        .lines()
        .map(|line| line.splitn(3, ' ').nth(2).unwrap())
        .collect();
    assert_eq!(
        records,
        [format!("panicked thread=other at=panic_record.rs:{began}")]
    );
    for quoted in [word, "no such word", "unwind"] {
        assert!(!log.contains(quoted), "{quoted}");
    }
}
