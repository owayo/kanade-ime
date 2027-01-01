//! Explicit dictionary management. Drafts are memory-only and never retried.
use anyhow::{Result, bail};
use kanade_ipc::{Manage, manage::Action};
pub use kanade_session::dictionary::{DictionaryInfo, Edit, Entry, NewEntry, Page};
use serde::Deserialize;

pub const PAGE_SIZE: u32 = 50;

/// The index belongs to this revision. Never include it in a rename request.
pub fn dictionary_label(page: &Page, info: &DictionaryInfo) -> String {
    if page
        .dictionaries
        .iter()
        .any(|d| d.index != info.index && d.name == info.name)
    {
        format!("{}（辞書 {}）", info.name, u64::from(info.index) + 1)
    } else {
        info.name.clone()
    }
}

pub const PARTS_OF_SPEECH: &[(&str, &str)] = &[
    ("noun", "名詞"),
    ("proper_noun", "固有名詞"),
    ("personal_name", "人名"),
    ("place_name", "地名"),
    ("organization_name", "組織名"),
    ("adverb", "副詞"),
    ("interjection", "感動詞"),
    ("symbol", "記号"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Entry {
        dictionary: Option<u32>,
        entry: Option<u32>,
    },
    CreateDictionary,
    RenameDictionary(u32),
}
#[derive(Clone, Debug)]
pub struct Draft {
    pub revision: String,
    pub target: Target,
    pub reading: String,
    pub value: String,
    pub pos: String,
    pub comment: String,
    pub name: String,
}
impl Draft {
    pub fn new(page: &Page, entry: Option<&Entry>) -> Self {
        Self {
            revision: page.revision.clone(),
            target: Target::Entry {
                dictionary: entry.map(|e| e.dictionary_index),
                entry: entry.map(|e| e.entry_index),
            },
            reading: entry.map(|e| e.reading.clone()).unwrap_or_default(),
            value: entry.map(|e| e.value.clone()).unwrap_or_default(),
            pos: entry
                .and_then(|e| e.pos.clone())
                .unwrap_or_else(|| "noun".into()),
            comment: entry.map(|e| e.comment.clone()).unwrap_or_default(),
            name: String::new(),
        }
    }
    pub fn dictionary(page: &Page, existing: Option<&DictionaryInfo>) -> Self {
        Self {
            target: existing
                .map(|d| Target::RenameDictionary(d.index))
                .unwrap_or(Target::CreateDictionary),
            name: existing.map(|d| d.name.clone()).unwrap_or_default(),
            ..Self::new(page, None)
        }
    }
    pub fn validate(&self, page: &Page) -> Result<(), &'static str> {
        if self.revision != page.revision {
            return Err("辞書が変更されました。一覧を更新して編集を開き直してください。");
        }
        fn text(value: &str, required: bool) -> bool {
            (!required || !value.trim().is_empty())
                && value.len() <= 300
                && !value.chars().any(char::is_control)
        }
        match self.target {
            Target::Entry { dictionary, entry } => {
                if dictionary.is_some_and(|i| !page.dictionaries.iter().any(|d| d.index == i))
                    || (entry.is_some() && dictionary.is_none())
                {
                    return Err("保存先が変わりました。一覧から編集を開き直してください。");
                }
                if !text(&self.reading, true)
                    || !text(&self.value, true)
                    || !text(&self.comment, false)
                {
                    return Err(
                        "読みと単語を入力してください。各欄は300バイト以内で、改行は使えません。",
                    );
                }
                if !self.reading.chars().all(|c| c.is_ascii_graphic()
                    || matches!(c, 'ぁ'..='ゖ' | '゙'..='゜' | 'ァ'..='ヺ' | '・' | 'ー' | '、' | '。' | '「'..='』' | '〜' | '！'..='～' | '｡'..='ﾟ')) {
                    return Err("読みには、かな・英数字・対応する記号を入力してください。");
                }
                if self.pos.is_empty() {
                    return Err("品詞を選択してください。");
                }
            }
            Target::CreateDictionary | Target::RenameDictionary(_) if !text(&self.name, true) => {
                return Err("辞書名を300バイト以内で入力してください。改行は使えません。");
            }
            Target::CreateDictionary | Target::RenameDictionary(_) => {
                if let Target::RenameDictionary(index) = self.target {
                    let Some(current) = page.dictionaries.iter().find(|d| d.index == index) else {
                        return Err("辞書が見つかりません。一覧を更新してください。");
                    };
                    if current.name == self.name {
                        return Ok(());
                    }
                }
                if page.dictionaries.iter().any(|d| d.name == self.name) {
                    return Err("この辞書名はすでに使われています。別の名前を入力してください。");
                }
            }
        }
        Ok(())
    }
    pub fn edit(&self, page: &Page) -> Result<Edit> {
        if let Err(message) = self.validate(page) {
            bail!(message);
        }
        let revision = self.revision.clone();
        Ok(match self.target {
            Target::Entry { dictionary, entry } => Edit::Upsert {
                revision,
                dictionary_index: dictionary,
                entry_index: entry,
                entry: NewEntry {
                    reading: self.reading.clone(),
                    value: self.value.clone(),
                    pos: self.pos.clone(),
                    comment: self.comment.clone(),
                },
            },
            Target::CreateDictionary => Edit::CreateDictionary {
                revision,
                name: self.name.clone(),
            },
            Target::RenameDictionary(dictionary_index) => Edit::RenameDictionary {
                revision,
                dictionary_index,
                name: self.name.clone(),
            },
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Queued,
    Preparing,
    WaitingForIdle,
    Loading,
    Ready,
    Failed,
    Cancelled,
}
#[derive(Clone, Debug, Deserialize)]
pub struct Job {
    pub id: String,
    pub state: Stage,
    pub saved_revision: Option<String>,
    pub reason: Option<String>,
}
impl Job {
    pub fn finished(&self) -> bool {
        matches!(self.state, Stage::Ready | Stage::Failed | Stage::Cancelled)
    }
    pub fn message(&self) -> &'static str {
        match self.state {
            Stage::Queued | Stage::Preparing => "変更を準備しています。",
            Stage::WaitingForIdle => "キー入力が2秒ほど止まると保存します。",
            Stage::Loading => "保存しました。入力エンジンに反映しています。",
            Stage::Ready => "保存して入力エンジンに反映しました。",
            Stage::Cancelled if self.reason.as_deref() == Some("wait_expired") => {
                "キー入力が10分間途切れなかったため保存しませんでした。一覧から編集を開き直してください。"
            }
            Stage::Cancelled => "変更をキャンセルしました。",
            Stage::Failed if self.saved_revision.is_some() => {
                "保存済みですが、入力エンジンへの反映を確認できませんでした。再登録せず、状態を更新してください。"
            }
            Stage::Failed if self.reason.as_deref() == Some("revision_conflict") => {
                "辞書が変更されていたため保存しませんでした。一覧から編集を開き直してください。"
            }
            Stage::Failed => "変更を保存できませんでした。一覧を更新して状態を確認してください。",
        }
    }
    fn request_id(&self) -> Result<u64> {
        let id = self.id.parse::<u64>()?;
        if id == 0 {
            bail!("invalid dictionary job identity");
        }
        Ok(id)
    }
}
pub fn list(offset: u32) -> Result<Page> {
    Ok(serde_json::from_value(crate::manage(Manage {
        action: Action::ListMozcDictionary as i32,
        offset,
        ..Default::default()
    })?)?)
}
/// An active job always takes precedence over an earlier completed request.
pub fn observed_job(current: Option<&Job>, jobs: &[Job]) -> Option<Job> {
    jobs.iter()
        .find(|job| !job.finished())
        .or_else(|| current.and_then(|current| jobs.iter().find(|job| job.id == current.id)))
        .cloned()
}

#[cfg(any(test, all(feature = "native", any(windows, target_os = "macos"))))]
#[derive(Clone, Default)]
pub(crate) struct JobTracker {
    pub(crate) job: Option<Job>,
    owned: bool,
    unconfirmed: bool,
}

#[cfg(any(test, all(feature = "native", any(windows, target_os = "macos"))))]
impl JobTracker {
    pub(crate) fn submit(&mut self, send: impl FnOnce() -> Result<Job>) {
        self.job = send().ok();
        self.owned = self.job.is_some();
        self.unconfirmed = !self.owned;
    }

    pub(crate) fn refresh(
        &mut self,
        status: impl FnOnce() -> Result<Vec<Job>>,
        list: impl FnOnce() -> Result<Page>,
    ) -> Result<Page> {
        // Read the page after observing completion. If the job is still active,
        // polling will trigger another refresh when it finishes.
        let job = observed_job(self.job.as_ref(), &status()?);
        let page = list()?;
        self.owned &= job.as_ref().map(|j| &j.id) == self.job.as_ref().map(|j| &j.id);
        self.job = job;
        Ok(page)
    }

    pub(crate) fn message(&self) -> &'static str {
        // Without a reply we cannot attribute even a newly observed job to this edit.
        if self.unconfirmed {
            return "変更の結果を確認できませんでした。同じ変更は再送していません。一覧で内容を確認してください。";
        }
        self.job.as_ref().map_or("", Job::message)
    }

    pub(crate) fn take_own_success(&mut self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|job| job.state == Stage::Ready)
            && std::mem::take(&mut self.owned)
    }
}

pub fn start(edit: Edit) -> Result<Job> {
    Ok(serde_json::from_value(crate::manage(Manage {
        action: Action::EditMozcDictionary as i32,
        json: serde_json::to_string(&edit)?,
        ..Default::default()
    })?)?)
}
pub fn jobs() -> Result<Vec<Job>> {
    Ok(serde_json::from_value(crate::manage(Manage {
        action: Action::DictionaryJobStatus as i32,
        ..Default::default()
    })?)?)
}
pub fn poll(job: &Job) -> Result<Job> {
    let value = crate::manage(Manage {
        action: Action::DictionaryJobStatus as i32,
        job_id: job.request_id()?,
        ..Default::default()
    })?;
    let jobs: Vec<Job> = serde_json::from_value(value)?;
    jobs.into_iter()
        .find(|found| found.id == job.id)
        .ok_or_else(|| anyhow::anyhow!("dictionary job unavailable"))
}
pub fn cancel(job: &Job) -> Result<Job> {
    Ok(serde_json::from_value(crate::manage(Manage {
        action: Action::CancelDictionaryJob as i32,
        job_id: job.request_id()?,
        ..Default::default()
    })?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn page() -> Page {
        Page {
            revision: "first".into(),
            dictionaries: vec![DictionaryInfo {
                index: 3,
                name: "Notes".into(),
                entries: 1,
            }],
            entries: vec![],
            offset: 0,
            total: 0,
        }
    }
    #[test]
    fn legacy_duplicate_names_are_numbered_only_for_display() {
        let mut page = page();
        assert_eq!(dictionary_label(&page, &page.dictionaries[0]), "Notes");
        page.dictionaries.push(DictionaryInfo {
            index: 4,
            name: "Notes".into(),
            entries: 0,
        });
        let [first, second] = page.dictionaries.as_slice() else {
            unreachable!()
        };
        assert_eq!(dictionary_label(&page, first), "Notes（辞書 4）");
        assert_eq!(dictionary_label(&page, second), "Notes（辞書 5）");
        let mut draft = Draft::dictionary(&page, Some(first));
        assert_eq!(draft.name, "Notes");
        assert!(draft.validate(&page).is_ok());
        draft.target = Target::CreateDictionary;
        assert!(draft.validate(&page).is_err());
    }
    #[test]
    fn editing_binds_revision_indices_and_preserves_unlisted_part_of_speech() {
        let page = page();
        let entry = Entry {
            dictionary_index: 3,
            entry_index: 8,
            reading: "たんご".into(),
            value: "単語".into(),
            pos: Some("suggestion_only".into()),
            comment: "note".into(),
        };
        let draft = Draft::new(&page, Some(&entry));
        let Edit::Upsert {
            revision,
            dictionary_index,
            entry_index,
            entry,
        } = draft.edit(&page).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            (revision.as_str(), dictionary_index, entry_index),
            ("first", Some(3), Some(8))
        );
        assert_eq!(entry.pos, "suggestion_only");
        let mut changed = page.clone();
        changed.revision = "second".into();
        assert!(draft.edit(&changed).is_err());
        changed.revision = "first".into();
        changed.dictionaries.clear();
        assert!(draft.edit(&changed).is_err());
    }
    #[test]
    fn manual_registration_accepts_kana_and_refuses_invalid_or_oversize_fields() {
        let page = page();
        let mut draft = Draft::new(&page, None);
        draft.reading = "かな".into();
        draft.value = "仮名".into();
        assert!(draft.edit(&page).is_ok());
        for bad in ["漢字", "a b", "a\n", ""] {
            draft.reading = bad.into();
            assert!(draft.edit(&page).is_err());
        }
        draft.reading = "かな".into();
        draft.value = "字".repeat(101);
        assert!(draft.edit(&page).is_err());
        draft.value = "字".repeat(100);
        assert!(draft.edit(&page).is_ok());
        draft.comment = "\0".into();
        assert!(draft.edit(&page).is_err());
    }
    #[test]
    fn dictionary_names_are_explicit_revision_bound_edits() {
        let page = page();
        let mut draft = Draft::dictionary(&page, None);
        assert!(draft.edit(&page).is_err());
        draft.name = "Work".into();
        assert!(matches!(
            draft.edit(&page).unwrap(),
            Edit::CreateDictionary { .. }
        ));
        let mut rename = Draft::dictionary(&page, Some(&page.dictionaries[0]));
        rename.name = "Home".into();
        assert!(matches!(
            rename.edit(&page).unwrap(),
            Edit::RenameDictionary {
                dictionary_index: 3,
                ..
            }
        ));
    }
    #[test]
    fn saved_but_not_reloaded_is_distinct_and_job_id_is_never_a_json_number() {
        let mut job:Job=serde_json::from_value(serde_json::json!({"id":"18446744073709551615","state":"failed","saved_revision":"new","reason":"reload_failed"})).unwrap();
        assert_eq!(job.request_id().unwrap(), u64::MAX);
        assert!(job.finished());
        assert!(job.message().starts_with("保存済み"));
        job.saved_revision = None;
        job.reason = Some("revision_conflict".into());
        assert!(job.message().contains("保存しませんでした"));
        // An edit that waited in vain was not cancelled by the user.
        job.state = Stage::Cancelled;
        job.reason = Some("wait_expired".into());
        assert!(job.finished() && job.message().contains("保存しませんでした"));
        job.reason = None;
        assert_eq!(job.message(), "変更をキャンセルしました。");
        job.id = "0".into();
        assert!(job.request_id().is_err());
    }
    #[test]
    fn refresh_tracks_other_active_edits_instead_of_an_older_completed_job() {
        let old = Job {
            id: "1".into(),
            state: Stage::Ready,
            saved_revision: Some("saved".into()),
            reason: None,
        };
        let active = Job {
            id: "2".into(),
            state: Stage::WaitingForIdle,
            saved_revision: None,
            reason: None,
        };
        assert_eq!(
            observed_job(Some(&old), &[old.clone(), active.clone()])
                .unwrap()
                .id,
            "2"
        );
        assert_eq!(
            observed_job(Some(&old), std::slice::from_ref(&old))
                .unwrap()
                .id,
            "1"
        );
        assert!(observed_job(Some(&active), &[]).is_none());
    }

    fn job(state: Stage) -> Job {
        Job {
            id: "1".into(),
            state,
            saved_revision: (state == Stage::Ready).then(|| "saved".into()),
            reason: None,
        }
    }

    #[test]
    fn failed_delete_stays_unconfirmed_when_refresh_returns_an_earlier_success() {
        let mut tracker = JobTracker::default();
        let mut replies = [Ok(job(Stage::Ready)), Err(anyhow::anyhow!("no reply"))].into_iter();
        let mut send = || replies.next().expect("must not replay a change");
        tracker.submit(&mut send);
        assert_eq!(tracker.message(), job(Stage::Ready).message());
        assert!(tracker.take_own_success());

        // Deletion from the list bypasses the editor and its reset.
        tracker.submit(send);
        for _ in 0..2 {
            tracker
                .refresh(|| Ok(vec![job(Stage::Ready)]), || Ok(page()))
                .unwrap();
            assert!(tracker.job.is_none());
            assert!(tracker.message().contains("確認できませんでした"));
            assert!(!tracker.message().contains("反映しました"));
        }
        assert!(replies.next().is_none());
    }

    #[test]
    fn unconfirmed_edit_cannot_claim_completion_of_another_job() {
        let mut tracker = JobTracker::default();
        tracker.submit(|| bail!("no reply"));
        for stage in [Stage::Preparing, Stage::Ready] {
            tracker
                .refresh(|| Ok(vec![job(stage)]), || Ok(page()))
                .unwrap();
            assert_eq!(tracker.job.as_ref().unwrap().state, stage);
            assert!(tracker.message().contains("確認できませんでした"));
            assert!(!tracker.take_own_success());
        }
    }

    #[test]
    fn refresh_never_pairs_completion_with_the_page_from_before_the_save() {
        let mut tracker = JobTracker::default();
        tracker.submit(|| Ok(job(Stage::WaitingForIdle)));
        let saved = std::cell::Cell::new(false);
        let refreshed = tracker
            .refresh(
                || {
                    // The edit completes just as the status request is answered.
                    saved.set(true);
                    Ok(vec![job(Stage::Ready)])
                },
                || {
                    let mut result = page();
                    if saved.get() {
                        result.revision = "saved".into();
                        result.total = 1;
                        result.entries.push(Entry {
                            dictionary_index: 3,
                            entry_index: 0,
                            reading: "かな".into(),
                            value: "仮名".into(),
                            pos: Some("noun".into()),
                            comment: String::new(),
                        });
                    }
                    Ok(result)
                },
            )
            .unwrap();
        assert_eq!(tracker.message(), job(Stage::Ready).message());
        assert_eq!(refreshed.revision, "saved");
        assert_eq!(refreshed.entries[0].value, "仮名");
        assert!(tracker.take_own_success());
    }
}
