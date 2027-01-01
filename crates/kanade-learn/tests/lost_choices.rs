// SPDX-License-Identifier: MIT
//! Choices come faster than they can be saved.
use kanade_ipc::{
    Word,
    diagnostics::{self, Component},
};
use kanade_learn::service::LearningService;
use std::time::Duration;

/// Beside many other writers a synced write can outlast the wait of a request.
const PATIENT: Duration = Duration::from_secs(60);

// The diagnostics queue belongs to the process. This test runs on its own.
#[test]
fn a_choice_that_finds_no_room_is_recorded_once_and_without_its_text() {
    let temp = tempfile::tempdir().unwrap();
    let logs = temp.path().join("logs");
    diagnostics::start(Component::Engine, Some(&logs));
    let path = temp.path().join("learning.json");
    let learning = LearningService::start(path, temp.path().join("absent.hsd")).unwrap();
    let mut source = 0;
    let mut learn = || {
        source += 1;
        let word = Word {
            reading: "こうせい".into(),
            value: format!("語{source}"),
        };
        learning.learned(source, vec![], vec![word], source)
    };
    // Each save waits for the disk, and nobody waits for the saves. They would
    // have to be as quick as this loop to end it without a loss.
    let refused = (0..100_000).any(|_| !learn());
    assert!(refused && learning.health().save_failed);
    for _ in 0..8 {
        learn();
    }
    learning.flush_with_timeout(PATIENT).unwrap();
    diagnostics::flush(PATIENT);
    let log = std::fs::read_to_string(logs.join("engine-events.log")).unwrap();
    let events = log.lines().filter_map(|line| line.splitn(3, ' ').nth(2));
    let lost: Vec<_> = events.filter(|event| event.contains("save")).collect();
    assert_eq!(lost, ["learning-save-failed stage=queue"]);
    assert!(!log.contains("こうせい") && !log.contains('語'));
}
