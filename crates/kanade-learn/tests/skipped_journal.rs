// SPDX-License-Identifier: MIT
//! A journal that was skipped leaves one record in the log of the engine.
use kanade_ipc::{
    Word,
    diagnostics::{self, Component},
};
use kanade_learn::service::{AdminAction, LearningService, Managed};
use std::{
    fs::File,
    time::{Duration, SystemTime},
};

/// Beside many other writers a synced write can outlast the wait of a request.
const PATIENT: Duration = Duration::from_secs(60);

// The diagnostics queue belongs to the process. This test runs on its own.
#[test]
fn a_journal_that_was_not_applied_is_recorded_once() {
    let temp = tempfile::tempdir().unwrap();
    diagnostics::start(Component::Engine, Some(&temp.path().join("logs")));
    let path = temp.path().join("learning.json");
    let start = || LearningService::start(path.clone(), temp.path().join("absent.hsd")).unwrap();
    let learn = |learning: &LearningService, source, value: &str| {
        let word = Word {
            reading: "こうせい".into(),
            value: value.into(),
        };
        assert!(learning.learned(source, vec![], vec![word], source));
        learning.flush_with_timeout(PATIENT).unwrap();
    };
    let learning = start();
    learn(&learning, 1, "校正");
    learn(&learning, 2, "構成");
    drop(learning);
    // The snapshot is a copy that is as old as the copying.
    let copied = SystemTime::now() + Duration::from_secs(60);
    let file = File::options().write(true).open(&path).unwrap();
    file.set_modified(copied).unwrap();
    drop(file);

    let learning = start();
    learn(&learning, 1, "公正");
    learn(&learning, 2, "更生");
    drop(learning);
    // The kept file is still told of, but nothing is skipped any more.
    let learning = start();
    assert!(learning.health().journal_skipped);
    learn(&learning, 1, "厚生");
    let cleared = learning.manage_with_timeout(AdminAction::Clear, PATIENT);
    assert_eq!(cleared.unwrap(), Managed::Saved);
    drop(learning);

    diagnostics::flush(Duration::from_secs(5));
    let log = std::fs::read_to_string(temp.path().join("logs/engine-events.log")).unwrap();
    let events = log
        .lines()
        .map(|line| line.splitn(3, ' ').nth(2).unwrap())
        .filter(|event| !event.starts_with("correction-dictionary-unreadable"));
    assert!(events.eq(["learning-journal-skipped"]), "{log}");
}
