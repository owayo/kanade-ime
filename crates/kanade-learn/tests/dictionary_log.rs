use kanade_ipc::diagnostics::{self, Component};
use kanade_learn::{Correction, Evidence, service::LearningService};
use std::time::Duration;

/// Beside many other writers a synced write can outlast the wait of a request.
const PATIENT: Duration = Duration::from_secs(60);

// The diagnostics queue belongs to the process. This test runs on its own.
#[test]
fn the_dictionary_failure_is_logged_once_without_paths_or_input() {
    let temp = tempfile::tempdir().unwrap();
    diagnostics::start(Component::Engine, Some(temp.path()));
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("missing.hsd"),
    )
    .unwrap();
    for id in 1..=2 {
        let correction = Correction {
            reading: "こうせい".into(),
            accepted: "校正".into(),
            rejected: Some("構成".into()),
            evidence: Evidence::Strong,
        };
        assert!(learning.corrections(id, vec![correction], id));
    }
    learning.flush_with_timeout(PATIENT).unwrap();
    diagnostics::flush(Duration::from_secs(5));
    let log = std::fs::read_to_string(temp.path().join("engine-events.log")).unwrap();
    let (time, event) = log.split_once(' ').unwrap();
    assert!(time.parse::<u64>().is_ok());
    let pid = std::process::id();
    assert_eq!(
        event,
        format!("pid={pid} correction-dictionary-unreadable\n")
    );
}
