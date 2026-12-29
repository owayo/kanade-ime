// SPDX-License-Identifier: MIT
//! A panic leaves a record of where it started and nothing of what it said.
//! The hook and the writer belong to the process. Start each in its own child.
use kanade_ipc::diagnostics::{self, Component, Thread};
use std::{path::Path, process::Command, time::Duration};

#[test]
fn a_panic_is_recorded_by_thread_and_position_without_its_message() {
    const CHILD: &str = "KANADE_TEST_PANIC_LOG";
    let Ok(file) = std::env::var(CHILD) else {
        for file in ["engine-events.log", "input-events.log"] {
            let output = Command::new(std::env::current_exe().unwrap())
                .arg("--nocapture")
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
