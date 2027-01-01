// SPDX-License-Identifier: MIT
//! A store that holds as many records as it may.
use kanade_ipc::{
    Word,
    diagnostics::{self, Component},
};
use kanade_learn::service::LearningService;
use std::time::Duration;

/// A store of this size takes a development build longer than a request waits.
const PATIENT: Duration = Duration::from_secs(60);
const LIMIT: u64 = 10_000;

/// A snapshot with `count` choices, each made once, the oldest first.
fn snapshot(count: u64) -> String {
    let kana = ['ア', 'イ', 'ウ', 'エ', 'オ', 'カ', 'キ', 'ク', 'ケ', 'コ'];
    let records: serde_json::Map<_, _> = (1..=count)
        .map(|id| {
            let reading: String = format!("{id:05}")
                .bytes()
                .map(|digit| kana[usize::from(digit - b'0')])
                .collect();
            let correction = serde_json::json!({
                "reading": reading, "accepted": format!("語{id}"), "rejected": null, "evidence": "Weak"
            });
            let record = serde_json::json!({
                "id": id, "correction": correction, "time": 0, "vocabulary": false,
                "selection_count": 1, "last_selected": id
            });
            (id.to_string(), record)
        })
        .collect();
    serde_json::json!({ "records": records, "next_id": count, "blocked": [] }).to_string()
}

// The diagnostics queue belongs to the process. This test runs on its own.
#[test]
fn a_new_choice_at_the_record_limit_replaces_the_least_used_record() {
    let logs = tempfile::tempdir().unwrap();
    diagnostics::start(Component::Engine, Some(logs.path()));
    let choice = Word {
        reading: "こうせい".into(),
        value: "校正".into(),
    };
    for count in [LIMIT - 1, LIMIT] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        std::fs::write(&path, snapshot(count)).unwrap();
        let learning = LearningService::start(path, temp.path().join("absent.hsd")).unwrap();
        assert!(learning.learned(1, vec![], vec![choice.clone()], 1));
        learning.flush_with_timeout(PATIENT).unwrap();
        // The choice is learned on either side of the limit.
        assert_eq!(
            learning.read(|store| store.preferences("こうせい")),
            Some(vec!["校正".to_string()]),
            "from {count} records"
        );
        let ids = learning
            .read(|store| store.records().map(|record| record.id).collect::<Vec<_>>())
            .unwrap();
        assert_eq!(ids.len() as u64, LIMIT);
        // At the limit the oldest of the choices made least often gave way.
        assert_eq!(ids[0], if count == LIMIT { 2 } else { 1 });
        assert_eq!(learning.health().full, count == LIMIT);
    }
    // Nothing can give way where excluded readings take up all the room.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("learning.json");
    let store =
        |blocked: &str| format!(r#"{{"records":{{}},"next_id":0,"blocked":["{blocked}"]}}"#);
    let blocked = "x".repeat(4 * 1024 * 1024 - store("").len());
    std::fs::write(&path, store(&blocked)).unwrap();
    let learning = LearningService::start(path, temp.path().join("absent.hsd")).unwrap();
    for source in 1..=3 {
        assert!(learning.learned(source, vec![], vec![choice.clone()], 1));
    }
    learning.flush_with_timeout(PATIENT).unwrap();
    assert_eq!(learning.read(|store| store.records().count()), Some(0));
    assert!(learning.health().full);
    diagnostics::flush(Duration::from_secs(5));
    let log = std::fs::read_to_string(logs.path().join("engine-events.log")).unwrap();
    let events: Vec<_> = log
        .lines()
        .map(|line| line.splitn(3, ' ').nth(2).unwrap())
        .filter(|event| !event.starts_with("correction-dictionary-unreadable"))
        .collect();
    // One record for the store that was full, one for the three choices that
    // were left out, and nothing of what was typed.
    assert_eq!(
        events,
        [
            "learning-store-trimmed",
            "learning-store-full",
            "learning-store-full repeated=2"
        ]
    );
}
