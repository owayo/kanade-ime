// SPDX-License-Identifier: MIT
//! What the settings window says about files of the engine that it cannot use.
use crate::Stores;
use kanade_engine::config;
use kanade_ipc::{
    StoreProblem, StoreState,
    diagnostics::{Component, Reason, alternative_log},
};
use std::path::{Path, PathBuf};

/// Why the engine runs without its settings or its learning store, and what
/// brings them back.
pub(super) fn unreadable(stores: &Stores) -> Vec<String> {
    // The engine names the file it opened; this application may run with
    // another data directory.
    let file = |named: &str, name: &str| {
        if named.is_empty() {
            name.to_string()
        } else {
            named.to_string()
        }
    };
    let mut notices = vec![];
    if stores.settings == StoreState::Unreadable {
        let file = file(&stores.settings_file, "settings.toml");
        notices.push(if stores.settings_problem == StoreProblem::Unavailable {
            format!("設定ファイル（{file}）を開けないため、学習や Tsumugi などの機能を止めています。{AGAIN}")
        } else {
            format!("設定ファイル（{file}）を読めないため、学習や Tsumugi などの機能を止めています。このファイルは書き換えません。直すか削除してから「更新」を押すと、読み直します。")
        });
    }
    if stores.learning == StoreState::Unreadable {
        let file = file(&stores.learning_file, "learning.json");
        notices.push(if stores.learning_problem == StoreProblem::Unavailable {
            format!("学習の記録（{file}）を開けないため、Kanade の学習を止めています。{AGAIN}")
        } else {
            let sign_in = if cfg!(windows) { "サインイン" } else { "ログイン" };
            format!("学習の記録（{file}）を読めないため、Kanade の学習を止めています。このファイルは書き換えません。直すか削除してから{sign_in}し直すと、読み直します。")
        });
    }
    notices
}
/// Nothing is known to be wrong with what such a file holds, so nobody is told
/// to remove it.
const AGAIN: &str = "ほかのプログラムが使用中か、読み取りを許可されていません。開けるようになると、自動で読み直します。「更新」を押すと、すぐに試します。";

/// Why there may be no engine to answer: one that can make nothing in its data
/// directory ends as soon as it is started. Nothing where that is not so.
pub(super) fn unwritable(data: &Path) -> Option<String> {
    let reason = Reason::of(&config::check_writable(data).err()?);
    let log = alternative_log(Component::Engine, &config::log_directory(data));
    Some(unwritable_notice(data, reason, log))
}
fn unwritable_notice(data: &Path, reason: Reason, log: Option<PathBuf>) -> String {
    let check = match reason {
        Reason::StorageFull => "ディスクの空き容量",
        _ => "フォルダーのアクセス権",
    };
    let mut notice = format!(
        "データフォルダー（{}）に書き込めません。このため、変換エンジンを起動できていない可能性があります。{check}を確認してください。",
        data.display()
    );
    // The engine keeps its records in that folder otherwise.
    if let Some(log) = log {
        notice += &format!("エンジンの記録は {} にあります。", log.display());
    }
    notice
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_contents_that_cannot_be_used_are_to_be_repaired_or_removed() {
        let stores = |settings_problem, learning_problem| Stores {
            settings: StoreState::Unreadable,
            learning: StoreState::Unreadable,
            settings_file: "/data/settings.toml".into(),
            learning_file: "/data/learning.json.journal".into(),
            settings_problem,
            learning_problem,
            ..Stores::UNKNOWN
        };
        // An engine from before the reason is known to have read both files.
        for problem in [StoreProblem::Invalid, StoreProblem::Unspecified] {
            let notices = unreadable(&stores(problem, problem));
            assert_eq!(notices.len(), 2);
            for notice in notices {
                assert!(notice.contains("直すか削除"), "{notice}");
                assert!(notice.contains("書き換えません"), "{notice}");
            }
        }
        let unavailable = StoreProblem::Unavailable;
        let notices = unreadable(&stores(unavailable, unavailable));
        assert!(notices[0].contains("/data/settings.toml"));
        // The file that cannot be opened is named, not the one beside it.
        assert!(notices[1].contains("/data/learning.json.journal"));
        for notice in &notices {
            assert!(!notice.contains("削除"), "{notice}");
            assert!(notice.contains("自動で読み直します"), "{notice}");
        }
        let learning = Stores {
            settings: StoreState::Read,
            ..stores(StoreProblem::Unspecified, unavailable)
        };
        assert_eq!(unreadable(&learning), notices[1..]);
        assert!(unreadable(&Stores::UNKNOWN).is_empty());
    }

    #[test]
    fn a_data_folder_that_cannot_be_written_is_named_with_the_records_about_it() {
        let data = std::env::temp_dir().join(format!("kanade-notices-{}", std::process::id()));
        assert!(unwritable(&data).is_none(), "there is none yet");
        // A file has the name of the folder, so nothing can be made in it.
        std::fs::write(&data, "").unwrap();
        let notice = unwritable(&data);
        std::fs::remove_file(&data).unwrap();
        let notice = notice.unwrap();
        assert!(notice.contains(&*data.to_string_lossy()), "{notice}");

        let data = Path::new("/home/example/kanade-ime");
        let log = PathBuf::from("/home/example/logs/engine-events.log");
        let notice = unwritable_notice(data, Reason::PermissionDenied, Some(log));
        for part in [
            "/home/example/kanade-ime",
            "アクセス権",
            "engine-events.log",
        ] {
            assert!(notice.contains(part), "{notice}");
        }
        let notice = unwritable_notice(data, Reason::StorageFull, None);
        assert!(notice.contains("空き容量"), "{notice}");
        assert!(!notice.contains("記録"), "{notice}");
    }
}
