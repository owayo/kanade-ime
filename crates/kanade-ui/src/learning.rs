// SPDX-License-Identifier: MIT
//! What the settings window and the command line tell about the learning
//! records besides the records themselves.
use crate::Stores;
use anyhow::{Result, bail};
use kanade_ipc::manage::Action;
use serde_json::Value;

/// Requests that change the learning store. The engine answers them once the
/// change is saved.
pub(crate) fn edits(action: Action) -> bool {
    matches!(
        action,
        Action::DeleteLearning
            | Action::ClearLearning
            | Action::BlockReading
            | Action::UnblockReading
    )
}

/// Nobody knows yet what became of a change to the learning store: the engine
/// was still saving it when the wait ended, or its answer got lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unconfirmed(Action);
impl std::fmt::Display for Unconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = match self.0 {
            Action::BlockReading | Action::UnblockReading => "blocked",
            _ => "list",
        };
        write!(
            f,
            "the engine has not confirmed the change, which may still be made. Run `kanade-ui learning {list}` to see whether it was before you try again"
        )
    }
}
impl std::error::Error for Unconfirmed {}

type Reply = Option<(Value, Stores)>;
/// Tells an edit that was not made from one whose outcome is not known. The
/// replies to other requests stay as they are.
pub(crate) fn outcome(action: Action, reply: Result<Reply>) -> Result<Reply> {
    match reply {
        reply if !edits(action) => reply,
        Ok(Some((value, _))) if value["reason"] == "unconfirmed" => Err(Unconfirmed(action).into()),
        // An engine from before this answer closes the connection instead,
        // and then finishes the change as well.
        Err(error) if error.is::<std::io::Error>() => Err(Unconfirmed(action).into()),
        Ok(None) => {
            bail!("the engine could not make this change. The learning records are as they were")
        }
        reply => reply,
    }
}

/// How many records a store holds at most, if a page of them tells that it
/// is full. An older engine tells neither.
pub fn full(page: &Value) -> Option<u64> {
    page["limit"].as_u64().filter(|_| page["full"] == true)
}

/// What the settings window tells about a page of records.
#[cfg(any(test, all(feature = "native", any(windows, target_os = "macos"))))]
pub(crate) struct Notices {
    /// What the user may want to act on.
    pub problems: Vec<&'static str>,
    pub full: Option<String>,
}
#[cfg(any(test, all(feature = "native", any(windows, target_os = "macos"))))]
impl Notices {
    pub fn of(page: &Value, stores: &Stores) -> Self {
        let mut problems = vec![];
        if stores.correction_dictionary == kanade_ipc::StoreState::Unreadable {
            problems.push("辞書（IPAdic）を開けないため、訂正の学習を停止しています。候補の選択は学習できます。");
        }
        if stores.learning_save_failed {
            problems.push("直近の変更（学習や記録の削除）を保存できなかったため、取り消しました。ディスクの空き容量と、ほかのプログラムが記録のファイルを開いていないかを確認してください。次の変更を保存できると、この表示は消えます。");
        }
        if stores.learning_journal_skipped {
            problems.push("直近の学習の一部を読み込めませんでした。バックアップから戻した場合は、learning.json と learning.json.journal を、更新日時を保つ方法でコピーし直してください。読み込めなかった分は消さず、次に学習したときから learning.json.journal.skipped という名前で残します。コピーし直さない場合は、そのファイルを削除すると、この表示は消えます。");
        }
        Self {
            problems,
            full: full(page).map(|limit| {
                format!(
                    "学習の記録が上限（{limit} 件か 4 MiB）に達しています。新しく学習すると、選んだ回数が少なく古い記録から入れ替わります。"
                )
            }),
        }
    }
    /// What became of a record that the user deleted. The list beside it was
    /// read again right after that.
    pub fn deletion(result: &Result<Value>) -> &'static str {
        match result {
            Ok(_) => "記録を削除しました。",
            Err(error) if error.is::<Unconfirmed>() => {
                "削除の結果をまだ確認できていません。少し待ってから「更新」を押し、記録が残っていないか確かめてください。"
            }
            Err(_) => "記録を削除できませんでした。更新した一覧で確認してください。",
        }
    }
    /// The same when the list could not be read. Nothing on the page shows
    /// then what became of the record.
    pub fn without_list(deletion: Option<&Result<Value>>) -> &'static str {
        match deletion {
            None => "記録を取得できませんでした。「更新」を押してください。",
            Some(Ok(_)) => {
                "記録を削除しましたが、一覧を取得できませんでした。「更新」を押してください。"
            }
            Some(Err(error)) if error.is::<Unconfirmed>() => {
                "削除の結果を確認できず、一覧も取得できませんでした。少し待ってから「更新」を押し、記録が残っていないか確かめてください。"
            }
            Some(Err(_)) => {
                "記録を削除できず、一覧も取得できませんでした。「更新」を押してください。"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_ipc::{Failure, Management, Response, StoreState, failure, response};
    use serde_json::json;

    /// What the client makes of the bytes that the engine sent before it
    /// closed the connection.
    fn received(action: Action, body: Option<response::Body>) -> Result<Reply> {
        let mut wire = vec![];
        if let Some(body) = body {
            kanade_ipc::send(&mut wire, &Response { body: Some(body) }).unwrap();
        }
        let reply = crate::receive_management(&mut wire.as_slice(), action);
        outcome(action, reply)
    }
    fn result(json: Value) -> Option<response::Body> {
        Some(response::Body::Management(Management {
            json: json.to_string(),
            ..Default::default()
        }))
    }
    fn refusal(code: failure::Code) -> Option<response::Body> {
        Some(response::Body::Failure(Failure { code: code as i32 }))
    }

    #[test]
    fn an_edit_without_a_known_outcome_is_told_apart_from_one_that_was_not_made() {
        for (action, done, list) in [
            (Action::DeleteLearning, "deleted", "learning list"),
            (Action::ClearLearning, "cleared", "learning list"),
            (Action::BlockReading, "blocked", "learning blocked"),
            (Action::UnblockReading, "unblocked", "learning blocked"),
        ] {
            assert!(edits(action));
            let (reply, _) = received(action, result(json!({ done: true })))
                .unwrap()
                .unwrap();
            assert_eq!(reply, json!({ done: true }));
            // The engine was still saving, or it is an older one that ended
            // the connection in that case.
            let unconfirmed = json!({ done: false, "reason": "unconfirmed" });
            for body in [result(unconfirmed), None] {
                let error = received(action, body).err().unwrap();
                assert_eq!(error.downcast_ref(), Some(&Unconfirmed(action)));
                assert!(error.to_string().contains(list), "{error}");
            }
            // Nothing was changed.
            for code in [failure::Code::Unavailable, failure::Code::Stale] {
                let error = received(action, refusal(code)).err().unwrap();
                assert!(!error.is::<Unconfirmed>(), "{error}");
            }
        }
        // A list that does not arrive is an error like any other.
        for action in [Action::ListLearning, Action::ListBlockedReadings] {
            let error = received(action, None).err().unwrap();
            assert!(error.is::<std::io::Error>());
            let refused = received(action, refusal(failure::Code::Stale));
            assert!(refused.unwrap().is_none());
        }
    }

    #[test]
    fn the_settings_window_tells_what_keeps_learning_from_being_saved_or_read() {
        for (page, told) in [
            (json!({"total": 3, "limit": 3, "full": true}), true),
            (json!({"total": 2, "limit": 3, "full": false}), false),
            // An engine from before the limit was told.
            (json!({"total": 10_000}), false),
        ] {
            let notices = Notices::of(&page, &Stores::UNKNOWN);
            assert!(notices.problems.is_empty());
            let full = notices.full.is_some_and(|full| full.contains("3 件"));
            assert_eq!(full, told);
        }
        let empty = json!({"records": [], "total": 0, "offset": 0});
        for (stores, part) in [
            (
                Stores {
                    correction_dictionary: StoreState::Unreadable,
                    ..Stores::UNKNOWN
                },
                "IPAdic",
            ),
            (
                Stores {
                    learning_save_failed: true,
                    ..Stores::UNKNOWN
                },
                "保存できなかった",
            ),
            (
                Stores {
                    learning_journal_skipped: true,
                    ..Stores::UNKNOWN
                },
                "更新日時を保つ方法",
            ),
        ] {
            let notices = Notices::of(&empty, &stores);
            assert!(notices.full.is_none());
            let [problem] = notices.problems[..] else {
                panic!("one problem");
            };
            assert!(problem.contains(part), "{problem}");
        }
    }

    #[test]
    fn a_deletion_without_a_known_outcome_asks_to_read_the_list_again() {
        let action = Action::DeleteLearning;
        // With the list read again, and without it.
        let told = |body| {
            let reply = received(action, body).map(|reply| reply.unwrap().0);
            let listed = Notices::deletion(&reply);
            (listed, Notices::without_list(Some(&reply)))
        };
        let (listed, alone) = told(result(json!({"deleted": true})));
        assert!(listed.contains("削除しました") && alone.contains("削除しました"));
        let unconfirmed = json!({"deleted": false, "reason": "unconfirmed"});
        for body in [result(unconfirmed), None] {
            let (listed, alone) = told(body);
            for notice in [listed, alone] {
                assert!(notice.contains("削除の結果を"), "{notice}");
                assert!(notice.contains("「更新」を押し"), "{notice}");
            }
        }
        for code in [failure::Code::Unavailable, failure::Code::Stale] {
            let (listed, alone) = told(refusal(code));
            assert!(listed.contains("削除できませんでした"));
            assert!(alone.contains("削除できず"));
        }
        assert!(!Notices::without_list(None).contains("削除"));
    }
}
