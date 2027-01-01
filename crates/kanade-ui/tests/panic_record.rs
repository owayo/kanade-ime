// SPDX-License-Identifier: MIT
//! A panic of the settings program leaves the position where it started. The
//! program is run as it is built, without a window and without an engine.
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const REVIEWED: &str = "これは しけんの ぶんしょう です。";

/// Reviews a text and prints what it found. `read` is whether somebody takes
/// that. Returns the exit code and what came on standard error.
fn review(data: &Path, read: bool) -> (Option<i32>, String) {
    let mut program = Command::new(env!("CARGO_BIN_EXE_kanade-ui"))
        .arg("assist-json")
        .env("KANADE_DATA_DIR", data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut found = program.stdout.take().filter(|_| read);
    // The program reads its input to the end before it prints.
    let mut input = program.stdin.take().unwrap();
    input.write_all(REVIEWED.as_bytes()).unwrap();
    drop(input);
    if let Some(found) = &mut found {
        found.read_to_string(&mut String::new()).unwrap();
    }
    let mut said = String::new();
    program
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    (program.wait().unwrap().code(), said)
}

fn folder(name: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("kanade-ui-{name}-{}", std::process::id()));
    std::fs::create_dir(&folder).unwrap();
    folder
}

#[test]
fn a_panic_leaves_one_line_with_its_position_and_nothing_else() {
    let data = folder("panic");
    let (code, said) = review(&data, false);
    assert_eq!(code, Some(101));
    assert_eq!(said.replace("\r\n", "\n"), "kanade-ui: interface failure\n");
    let log = std::fs::read_to_string(data.join("logs/settings-events.log")).unwrap();
    std::fs::remove_dir_all(&data).unwrap();
    // Printing to a pipe that nobody reads panics inside the standard library.
    let record = log.strip_suffix('\n').unwrap();
    let record = record.splitn(3, ' ').nth(2).unwrap();
    let position = record
        .strip_prefix("panicked thread=main at=std/src/io/stdio.rs:")
        .unwrap_or_else(|| panic!("{record}"));
    assert!(position.parse::<u32>().is_ok(), "{record}");
    for quoted in ["しけん", "stdout", "pipe"] {
        assert!(!log.contains(quoted), "{quoted}");
    }
}

#[test]
fn a_run_without_a_panic_creates_nothing() {
    let data = folder("no-panic");
    let (code, said) = review(&data, true);
    let left = std::fs::read_dir(&data).unwrap().count();
    std::fs::remove_dir_all(&data).unwrap();
    assert_eq!((code, said.as_str()), (Some(0), ""));
    assert_eq!(left, 0);
}
