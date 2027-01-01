// SPDX-License-Identifier: MIT
//! Learning stores whose snapshot has another modification time than the
//! journal beside it names: after a copy, or after a version that reads and
//! writes the snapshot only.
use kanade_ipc::Word;
use kanade_learn::{
    Store,
    service::{AdminAction, LearningService, Managed},
};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Beside many other writers a synced write can outlast the wait of a request.
const PATIENT: Duration = Duration::from_secs(60);

const HOUR: Duration = Duration::from_secs(3_600);
/// The words in the journal. The snapshot has one or none.
const APPENDED: [&str; 5] = ["構成", "公正", "更生", "厚生", "攻勢"];

fn word(value: &str) -> Word {
    Word {
        reading: "こうせい".into(),
        value: value.into(),
    }
}
fn manage(learning: &LearningService, action: AdminAction) -> io::Result<Managed> {
    learning.manage_with_timeout(action, PATIENT)
}
fn modified(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}
fn set_modified(path: &Path, time: SystemTime) {
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}
fn even(time: SystemTime, unit: Duration) -> SystemTime {
    let time = time.duration_since(UNIX_EPOCH).unwrap();
    let over = Duration::from_nanos((time.as_nanos() % unit.as_nanos()) as u64);
    UNIX_EPOCH + (time - over)
}

/// The files of one engine.
struct Files {
    folder: tempfile::TempDir,
    snapshot: PathBuf,
    journal: PathBuf,
    /// Where a skipped journal is kept.
    skipped: PathBuf,
}
impl Files {
    fn new(in_snapshot: &[&str]) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let snapshot = folder.path().join("learning.json");
        let files = Self {
            journal: folder.path().join("learning.json.journal"),
            skipped: folder.path().join("learning.json.journal.skipped"),
            folder,
            snapshot,
        };
        let learning = files.start();
        // The first save writes the snapshot, even without any word.
        for (source, value) in in_snapshot.iter().enumerate() {
            assert!(learning.learned(source as u64, vec![], vec![word(value)], 1));
        }
        learning.flush_with_timeout(PATIENT).unwrap();
        for (source, value) in (10..).zip(APPENDED) {
            assert!(learning.learned(source, vec![], vec![word(value)], 1));
        }
        drop(learning);
        assert_eq!(
            files.words().len(),
            in_snapshot.len() + APPENDED.len(),
            "before the copy"
        );
        files
    }
    fn start(&self) -> LearningService {
        let dictionary = self.folder.path().join("absent.hsd");
        LearningService::start(self.snapshot.clone(), dictionary).unwrap()
    }
    fn words(&self) -> Vec<String> {
        let store = Store::load(&self.snapshot).unwrap();
        store
            .records()
            .map(|record| record.correction.accepted.clone())
            .collect()
    }
    /// The contents and times of all files.
    fn state(&self) -> Vec<(PathBuf, Vec<u8>, SystemTime)> {
        let mut state: Vec<_> = fs::read_dir(self.folder.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .map(|path| (path.clone(), fs::read(&path).unwrap(), modified(&path)))
            .collect();
        state.sort();
        state
    }
    /// What a version from before the journal does: it reads the snapshot,
    /// and an hour later it saves what it made of that.
    fn older_version(&self, edit: impl FnOnce(&mut Store)) {
        let mut store: Store = serde_json::from_slice(&fs::read(&self.snapshot).unwrap()).unwrap();
        edit(&mut store);
        let later = modified(&self.snapshot) + HOUR;
        fs::write(&self.snapshot, serde_json::to_vec(&store).unwrap()).unwrap();
        set_modified(&self.snapshot, later);
    }
    /// A copy that reads and writes the contents. Both files are as old as
    /// their copies then.
    fn rewritten(&self, order: [&Path; 2]) {
        let copied = modified(&self.snapshot) + 2 * HOUR;
        set_modified(order[0], copied);
        set_modified(order[1], copied + Duration::from_millis(10));
    }
    fn skipped_now(&self) -> bool {
        self.start().health().journal_skipped
    }
}

#[test]
fn a_restore_that_rounds_the_time_keeps_the_appended_choices() {
    let second = Duration::from_secs(1);
    // ZIP archives, tar, exFAT. Some tools round up instead of down.
    for (unit, up) in [
        (2 * second, false),
        (2 * second, true),
        (second, false),
        (Duration::from_millis(10), false),
    ] {
        let files = Files::new(&["校正"]);
        for path in [&files.snapshot, &files.journal] {
            let time = even(modified(path), unit);
            set_modified(path, if up { time + unit } else { time });
        }
        let copied = files.state();
        assert_eq!(files.words().len(), 6, "{unit:?}, up: {up}");
        assert!(files.state() == copied, "reading changes no file");

        // The first save writes a snapshot. What is appended after it names
        // the time that this snapshot has, without any rounding.
        let learning = files.start();
        assert!(!learning.health().journal_skipped);
        assert!(learning.learned(20, vec![], vec![word("後世")], 2));
        learning.flush_with_timeout(PATIENT).unwrap();
        assert!(!files.journal.exists());
        assert!(learning.learned(21, vec![], vec![word("恒星")], 2));
        drop(learning);
        assert_eq!(files.words().len(), 8);
        let journal = fs::read_to_string(&files.journal).unwrap();
        let header: serde_json::Value =
            serde_json::from_str(journal.lines().next().unwrap()).unwrap();
        let time = modified(&files.snapshot).duration_since(UNIX_EPOCH);
        assert_eq!(
            header["modified"]["nanos_since_epoch"],
            time.unwrap().subsec_nanos()
        );
        assert!(!files.skipped.exists());
    }
}

#[test]
fn two_seconds_are_the_most_that_a_copy_may_round() {
    let most = Duration::from_secs(2);
    let step = Duration::from_micros(1);
    for (earlier, by, count) in [
        (true, most, 6),
        (true, most + step, 1),
        (false, most, 6),
        (false, most + step, 1),
    ] {
        let files = Files::new(&["校正"]);
        let time = modified(&files.snapshot);
        let time = if earlier { time - by } else { time + by };
        set_modified(&files.snapshot, time);
        assert_eq!(files.words().len(), count, "earlier: {earlier}, {by:?}");
    }
}

/// Every other way in which the snapshot can have the same bytes and another
/// time. Some of them are copies. In the others an older version removed
/// words, also some that only the journal holds and that it could not see.
/// Nothing tells these apart, so none of the words comes back by itself.
#[test]
fn a_journal_of_another_time_brings_no_word_back_and_is_kept() {
    type Happened = fn(&Files);
    let cases: [(&str, &[&str], Happened); 6] = [
        ("copied, the snapshot first", &["校正"], |files| {
            files.rewritten([&files.snapshot, &files.journal]);
        }),
        ("copied, the journal first", &["校正"], |files| {
            files.rewritten([&files.journal, &files.snapshot]);
        }),
        ("everything removed from an empty snapshot", &[], |files| {
            files.older_version(Store::clear);
        }),
        ("a reading excluded and included again", &[], |files| {
            files.older_version(|store| {
                store.block_reading("こうせい").unwrap();
                store.unblock_reading("こうせい").unwrap();
            });
        }),
        ("saved again without any change", &["校正"], |files| {
            files.older_version(|_| {});
        }),
        ("everything removed, and then copied", &[], |files| {
            files.older_version(Store::clear);
            files.rewritten([&files.snapshot, &files.journal]);
        }),
    ];
    for (name, in_snapshot, happened) in cases {
        let files = Files::new(in_snapshot);
        let appended = fs::read(&files.journal).unwrap();
        happened(&files);
        let found = files.state();
        assert_eq!(files.words(), in_snapshot, "{name}");
        // The engine tells of it from its start, and it changes no file
        // while it has nothing to save.
        assert!(files.skipped_now(), "{name}");
        assert!(files.state() == found, "{name}");

        // The first save keeps the journal under its other name.
        let learning = files.start();
        assert!(learning.learned(20, vec![], vec![word("後世")], 2));
        learning.flush_with_timeout(PATIENT).unwrap();
        assert_eq!(fs::read(&files.skipped).unwrap(), appended, "{name}");
        assert!(learning.health().journal_skipped, "{name}");
        drop(learning);
        let expected = [in_snapshot, &["後世"]].concat();
        assert_eq!(files.words(), expected, "{name}");
        // It is told until the user does something about it.
        assert!(files.skipped_now(), "{name}");
        assert_eq!(files.words(), expected, "{name}");
    }
}

#[test]
fn what_the_user_removes_goes_from_a_skipped_journal_too() {
    let remove: [fn() -> AdminAction; 3] = [
        || AdminAction::Delete(1),
        || AdminAction::Clear,
        || AdminAction::Block("こうせい".into()),
    ];
    for action in remove {
        // Before and after the first save moved it.
        for moved in [false, true] {
            let files = Files::new(&["校正"]);
            files.rewritten([&files.snapshot, &files.journal]);
            let learning = files.start();
            if moved {
                assert!(learning.learned(20, vec![], vec![word("後世")], 2));
                learning.flush_with_timeout(PATIENT).unwrap();
            }
            assert_eq!(files.skipped.exists(), moved);
            assert_eq!(manage(&learning, action()).unwrap(), Managed::Saved);
            assert!(!files.skipped.exists() && !files.journal.exists());
            assert!(!learning.health().journal_skipped);
        }
    }
    // Lifting an exclusion removes nothing. A request that is refused does
    // not either.
    let files = Files::new(&["校正"]);
    let blocked = manage(&files.start(), AdminAction::Block("べつ".into()));
    assert_eq!(blocked.unwrap(), Managed::Saved);
    let learning = files.start();
    for (source, value) in (30..).zip(APPENDED) {
        assert!(learning.learned(source, vec![], vec![word(value)], 3));
    }
    drop(learning);
    files.rewritten([&files.snapshot, &files.journal]);
    let learning = files.start();
    assert!(manage(&learning, AdminAction::Delete(1_000)).is_err());
    assert!(!files.skipped.exists() && files.journal.exists());
    assert_eq!(
        manage(&learning, AdminAction::Unblock("べつ".into())).unwrap(),
        Managed::Saved
    );
    assert!(files.skipped.exists() && learning.health().journal_skipped);
}

#[test]
fn nothing_is_reported_as_removed_while_a_skipped_journal_can_hold_it() {
    let files = Files::new(&["校正"]);
    files.rewritten([&files.snapshot, &files.journal]);
    let learning = files.start();
    // A directory cannot be removed as a file.
    fs::create_dir(&files.skipped).unwrap();
    assert!(manage(&learning, AdminAction::Clear).is_err());
    assert_eq!(learning.read(|store| store.records().count()), Some(1));
    assert!(learning.health().save_failed);
    fs::remove_dir(&files.skipped).unwrap();
    assert_eq!(
        manage(&learning, AdminAction::Clear).unwrap(),
        Managed::Saved
    );
    assert!(!files.journal.exists());
    assert!(!learning.health().save_failed && !learning.health().journal_skipped);
    drop(learning);
    assert!(files.words().is_empty());
}

#[test]
fn copying_both_files_again_with_their_times_ends_the_report() {
    let files = Files::new(&["校正"]);
    let backup = files.state();
    let restore = |copied: &[(PathBuf, Vec<u8>, SystemTime)]| {
        for (path, contents, time) in copied {
            fs::write(path, contents).unwrap();
            set_modified(path, *time);
        }
    };
    files.rewritten([&files.snapshot, &files.journal]);
    let learning = files.start();
    assert!(learning.learned(20, vec![], vec![word("後世")], 2));
    drop(learning);
    // The snapshot alone does not bring back what the journal holds.
    restore(&backup[..1]);
    fs::remove_file(&files.journal).unwrap();
    assert!(files.skipped_now() && files.skipped.exists());
    assert_eq!(files.words(), ["校正"]);

    restore(&backup);
    assert!(!files.skipped_now());
    assert!(!files.skipped.exists());
    assert_eq!(files.words().len(), 6);
}

#[test]
fn the_latest_skipped_journal_takes_the_place_of_a_read_only_one() {
    let files = Files::new(&["校正"]);
    let appended = fs::read(&files.journal).unwrap();
    files.rewritten([&files.snapshot, &files.journal]);
    fs::write(&files.skipped, "from before").unwrap();
    let mut permissions = fs::metadata(&files.skipped).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&files.skipped, permissions).unwrap();
    let learning = files.start();
    assert!(learning.learned(20, vec![], vec![word("後世")], 2));
    learning.flush_with_timeout(PATIENT).unwrap();
    assert!(!learning.health().save_failed);
    assert_eq!(fs::read(&files.skipped).unwrap(), appended);
}

#[test]
fn a_journal_that_holds_no_job_yet_is_not_missed() {
    let files = Files::new(&["校正"]);
    let journal = fs::read_to_string(&files.journal).unwrap();
    let (header, _) = journal.split_once('\n').unwrap();
    // The first append was interrupted.
    fs::write(&files.journal, format!("{header}\n{{\"next_id\":2,")).unwrap();
    files.rewritten([&files.snapshot, &files.journal]);
    assert!(!files.skipped_now());
    assert_eq!(files.words(), ["校正"]);
}
