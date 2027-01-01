// SPDX-License-Identifier: MIT
//! Another program keeps the files of the learning store open.
#![cfg(windows)]
use kanade_ipc::{
    Word,
    diagnostics::{self, Component},
};
use kanade_learn::{
    Store,
    service::{AdminAction, Health, LearningService, Managed},
};
use std::{fs::File, os::windows::fs::OpenOptionsExt, path::Path, time::Duration};

/// Beside many other writers a synced write can outlast the wait of a request.
const PATIENT: Duration = Duration::from_secs(60);

const SHARE_READ: u32 = 1;
const SHARE_WRITE: u32 = 2;

fn hold(path: &Path, share: u32) -> File {
    let mut options = File::options();
    options.read(true).share_mode(share).open(path).unwrap()
}

// The diagnostics queue belongs to the process. This test runs on its own.
#[test]
fn a_save_that_fails_is_recorded() {
    let temp = tempfile::tempdir().unwrap();
    diagnostics::start(Component::Engine, Some(&temp.path().join("logs")));
    let path = temp.path().join("learning.json");
    let journal = path.with_added_extension("journal");
    let learning = LearningService::start(path.clone(), temp.path().join("absent.hsd")).unwrap();
    let mut source = 0;
    let mut learn = |value: &str| {
        source += 1;
        let word = Word {
            reading: "こうせい".into(),
            value: value.into(),
        };
        assert!(learning.learned(source, vec![], vec![word], 1));
    };
    let count = || learning.read(|store| store.records().count()).unwrap();
    // The first choice writes the snapshot and the second starts the journal.
    learn("校正");
    learn("構成");
    learning.flush_with_timeout(PATIENT).unwrap();

    // While nothing can be appended, every choice is still learned and saved.
    for share in [0, SHARE_READ] {
        let held = hold(&journal, share);
        for value in ["公正", "更生"] {
            learn(value);
        }
        learning.flush_with_timeout(PATIENT).unwrap();
        drop(held);
    }
    for value in ["厚生", "攻勢"] {
        learn(value);
    }
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(count(), 6);
    assert_eq!(Store::load(&path).unwrap().records().count(), 6);
    assert_eq!(learning.health(), Health::default());

    // A snapshot that others may write but not delete cannot be replaced.
    // Choices go to the journal, which needs no new snapshot.
    let held = hold(&path, SHARE_READ | SHARE_WRITE);
    learn("後世");
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.health(), Health::default());
    let exclude = || learning.manage_with_timeout(AdminAction::Block("べつ".into()), PATIENT);
    assert!(exclude().is_err());
    assert!(learning.health().save_failed);
    assert!(!path.with_extension("next").exists());
    // The next save would need a snapshot too. What it cannot save is not
    // learned.
    learn("恒星");
    assert!(learning.flush_with_timeout(PATIENT).is_err());
    assert_eq!(count(), 7);
    drop(held);
    // It ends with the first change that is saved.
    learn("恒星");
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(count(), 8);
    assert_eq!(learning.health(), Health::default());
    assert_eq!(exclude().unwrap(), Managed::Saved);

    diagnostics::flush(Duration::from_secs(5));
    let log = std::fs::read_to_string(temp.path().join("logs/engine-events.log")).unwrap();
    let mut failures: Vec<_> = log
        .lines()
        .map(|line| line.splitn(3, ' ').nth(2).unwrap())
        .filter(|event| !event.starts_with("correction-dictionary-unreadable"))
        // The same event in a row is one line with a count.
        .map(|event| event.split(" repeated=").next().unwrap())
        .collect();
    failures.dedup();
    assert_eq!(
        failures,
        [
            "learning-save-failed stage=append",
            "learning-save-failed stage=snapshot"
        ]
    );
}
