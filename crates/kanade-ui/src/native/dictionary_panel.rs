use super::text_field::TextField;
use super::*;
use crate::user_dictionary::{
    self as dictionary, Draft, Edit, Entry, Job, JobTracker, Page, Target,
};
use gpui::{Entity, Focusable};
use std::time::{Duration, Instant};

struct Editor {
    draft: Draft,
    fields: Vec<Entity<TextField>>,
    frozen: bool,
    picker: Option<bool>,
}
impl Editor {
    fn new(draft: Draft, cx: &mut Context<Settings>) -> Self {
        let values = if matches!(draft.target, Target::Entry { .. }) {
            vec![
                ("読み", draft.reading.clone()),
                ("単語", draft.value.clone()),
                ("コメント", draft.comment.clone()),
            ]
        } else {
            vec![("辞書名", draft.name.clone())]
        };
        let fields = values
            .into_iter()
            .map(|(label, value)| {
                let field = cx.new(|cx| TextField::new(label, value, cx));
                cx.observe(&field, |_, _, cx| cx.notify()).detach();
                field
            })
            .collect();
        Self {
            draft,
            fields,
            frozen: false,
            picker: None,
        }
    }
    fn value(&self, cx: &App) -> Draft {
        let mut draft = self.draft.clone();
        if matches!(draft.target, Target::Entry { .. }) {
            draft.reading = self.fields[0].read(cx).text();
            draft.value = self.fields[1].read(cx).text();
            draft.comment = self.fields[2].read(cx).text();
        } else {
            draft.name = self.fields[0].read(cx).text();
        }
        draft
    }
    fn composing(&self, cx: &App) -> bool {
        self.fields.iter().any(|f| f.read(cx).composing())
    }
}
#[derive(Clone, Copy)]
enum Discard {
    Stay,
    Navigate(SettingsPage),
    Close,
}

#[derive(Default)]
pub(super) struct DictionaryPanel {
    page: Option<Page>,
    editor: Option<Editor>,
    pending: bool,
    tracker: JobTracker,
    generation: u64,
    offset: u32,
    message: String,
    confirm_delete: Option<(Edit, String)>,
    confirm_discard: Option<Discard>,
    proposal: Option<(String, String)>,
    pub(super) scroll: gpui::ScrollHandle,
}
impl DictionaryPanel {
    fn has_draft(&self) -> bool {
        self.editor.as_ref().is_some_and(|editor| !editor.frozen)
    }

    fn available(&self) -> bool {
        !self.pending && self.page.is_some() && self.active_job().is_none()
    }

    fn active_job(&self) -> Option<&Job> {
        self.tracker.job.as_ref().filter(|job| !job.finished())
    }

    fn close_saved_editor(&mut self) {
        if self.tracker.take_own_success() {
            self.editor = None;
        }
    }
}
impl Settings {
    pub(super) fn confirm_settings_close(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.confirm_learning_close(cx) {
            return false;
        }
        if self.dictionary.has_draft() {
            self.dictionary.confirm_discard = Some(Discard::Close);
            cx.notify();
            return false;
        }
        true
    }

    pub(super) fn leave_dictionary(&mut self, page: SettingsPage, cx: &mut Context<Self>) -> bool {
        if self.dictionary.has_draft() {
            self.dictionary.confirm_discard = Some(Discard::Navigate(page));
            cx.notify();
            return false;
        }
        self.dictionary.confirm_delete = None;
        self.dictionary.confirm_discard = None;
        self.dictionary.proposal = None;
        true
    }

    pub(super) fn reload_dictionary(&mut self, cx: &mut Context<Self>) {
        self.load_dictionary(self.dictionary.offset, cx);
    }

    fn load_dictionary(&mut self, offset: u32, cx: &mut Context<Self>) {
        if self.dictionary.pending {
            return;
        }
        self.dictionary.pending = true;
        self.dictionary.confirm_delete = None;
        self.dictionary.generation = self.dictionary.generation.wrapping_add(1);
        let generation = self.dictionary.generation;
        let mut tracker = self.dictionary.tracker.clone();
        let task = cx.background_spawn(async move {
            tracker
                .refresh(dictionary::jobs, || dictionary::list(offset))
                .map(|page| (page, tracker))
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |this, cx| {
                if this.dictionary.generation != generation { return; }
                this.dictionary.pending = false;
                match result {
                    Ok((page, tracker)) => {
                        if this.dictionary.offset != page.offset {
                            this.dictionary.scroll.set_offset(gpui::point(px(0.), px(0.)));
                        }
                        this.dictionary.offset = page.offset;
                        this.dictionary.page = Some(page);
                        this.dictionary.message = tracker.message().into();
                        this.dictionary.tracker = tracker;
                        this.dictionary.close_saved_editor();
                        if this.dictionary.active_job().is_some() {
                            this.monitor_dictionary(cx);
                        } else if let Some((reading,value))=this.dictionary.proposal.take() {
                            let page=this.dictionary.page.as_ref().expect("loaded page");
                            let mut draft=Draft::new(page,None);
                            draft.reading=reading;draft.value=value;
                            this.dictionary.editor=Some(Editor::new(draft,cx));
                            this.dictionary.scroll.set_offset(gpui::point(px(0.),px(0.)));
                        }
                    }
                    Err(_) => {
                        this.dictionary.page = None;
                        this.dictionary.message = "辞書を取得できませんでした。少し待ってから「一覧・処理状況を更新」を押してください。続くときは、サインインし直してください。".into();
                    }
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }
    fn edit_dictionary_draft(&mut self, draft: Draft, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dictionary.available() {
            return;
        }
        if self.dictionary.has_draft() {
            self.dictionary.message =
                "現在の編集を保存するか、キャンセルしてから別の編集を開いてください。".into();
            cx.notify();
            return;
        }
        let editor = Editor::new(draft, cx);
        window.focus(&editor.fields[0].focus_handle(cx), cx);
        self.dictionary.editor = Some(editor);
        self.dictionary
            .scroll
            .set_offset(gpui::point(px(0.), px(0.)));
        self.dictionary.tracker = JobTracker::default();
        self.dictionary.proposal = None;
        self.dictionary.confirm_delete = None;
        self.dictionary.confirm_discard = None;
        self.dictionary.message.clear();
        cx.notify();
    }
    pub(super) fn register_correction(
        &mut self,
        reading: String,
        value: String,
        cx: &mut Context<Self>,
    ) {
        self.dictionary.proposal = Some((reading, value));
        self.select_page(SettingsPage::Dictionary, cx);
    }

    fn start_dictionary(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dictionary.available()
            || self
                .dictionary
                .page
                .as_ref()
                .is_none_or(|p| p.revision != edit.revision())
        {
            return;
        }
        if self
            .dictionary
            .editor
            .as_ref()
            .is_some_and(|e| e.composing(cx))
        {
            self.dictionary.message = "入力を確定してから保存してください。".into();
            cx.notify();
            return;
        }
        self.dictionary.pending = true;
        self.dictionary.confirm_delete = None;
        self.dictionary.confirm_discard = None;
        if let Some(editor) = &mut self.dictionary.editor {
            editor.frozen = true;
            for field in &editor.fields {
                field.update(cx, |field, cx| field.enable(false, cx));
            }
        }
        window.blur(cx);
        self.dictionary.generation = self.dictionary.generation.wrapping_add(1);
        let generation = self.dictionary.generation;
        let mut tracker = std::mem::take(&mut self.dictionary.tracker);
        self.dictionary.message = "変更を送信しています。".into();
        let task = cx.background_spawn(async move {
            tracker.submit(|| dictionary::start(edit));
            tracker
        });
        cx.spawn(async move |view, cx| {
            let tracker = task.await;
            let _ = view.update(cx, |this, cx| {
                if this.dictionary.generation != generation { return; }
                this.dictionary.pending = false;
                this.dictionary.tracker = tracker;
                if this.dictionary.active_job().is_some() {
                    this.dictionary.message = this.dictionary.tracker.message().into();
                    this.monitor_dictionary(cx);
                } else if this.dictionary.tracker.job.is_some() {
                    this.dictionary.message.clear();
                    this.load_dictionary(this.dictionary.offset, cx);
                } else {
                    this.dictionary.message = "結果を確認できませんでした。同じ変更は再送していません。一覧・処理状況を更新して確認してください。".into();
                    this.dictionary.page = None;
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }
    fn monitor_dictionary(&mut self, cx: &mut Context<Self>) {
        let Some(job) = self.dictionary.active_job().cloned() else {
            return;
        };
        let generation = self.dictionary.generation;
        cx.spawn(async move |view, cx| {
            let deadline = Instant::now() + Duration::from_secs(120);
            loop {
                let request = job.clone();
                let result = cx.background_executor().spawn(async move { dictionary::poll(&request) }).await;
                let keep = view.update(cx, |this, cx| {
                    if this.dictionary.generation != generation { return false; }
                    match result {
                        Ok(job) => {
                            let finished = job.finished();
                            this.dictionary.tracker.job = Some(job);
                            if finished {
                                this.dictionary.close_saved_editor();
                                this.dictionary.message.clear();
                                this.load_dictionary(this.dictionary.offset, cx);
                            } else {
                                this.dictionary.message = this.dictionary.tracker.message().into();
                            }
                            cx.notify(); !finished
                        }
                        Err(_) => {
                            this.dictionary.message = "処理状況を確認できませんでした。変更は再送していません。状態を更新してください。".into();
                            cx.notify(); false
                        }
                    }
                });
                if !matches!(keep, Ok(true)) { break; }
                if Instant::now() >= deadline {
                    let _ = view.update(cx, |this, cx| {
                        if this.dictionary.generation == generation {
                            this.dictionary.message = "処理はまだ続いています。「一覧・処理状況を更新」で確認できます。".into(); cx.notify();
                        }
                    }); break;
                }
                cx.background_executor().timer(Duration::from_millis(500)).await;
            }
        }).detach();
    }
    fn cancel_dictionary(&mut self, cx: &mut Context<Self>) {
        if self.dictionary.pending {
            return;
        }
        let Some(job) = self.dictionary.active_job().cloned() else {
            return;
        };
        self.dictionary.pending = true;
        let task = cx.background_spawn(async move { dictionary::cancel(&job) });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |this, cx| {
                this.dictionary.pending = false;
                this.dictionary.message = if result.is_ok() { "キャンセルを要求しました。処理状況を確認しています。" } else { "保存処理が始まったか、キャンセルを確認できませんでした。処理状況を更新してください。" }.into();
                this.load_dictionary(this.dictionary.offset,cx);
                cx.notify();
            });
        }).detach();
        cx.notify();
    }
    fn dictionary_editor(&self, cx: &mut Context<Self>) -> gpui::Div {
        let Some(editor) = &self.dictionary.editor else {
            return div();
        };
        let draft = editor.value(cx);
        let validation = self.dictionary.page.as_ref().map(|p| draft.validate(p));
        let ready = self.dictionary.available() && !editor.frozen && !editor.composing(cx);
        let can_save = ready && matches!(validation, Some(Ok(())));
        let target = draft.target.clone();
        let mut form =
            card()
                .p_4()
                .gap_3()
                .child(if matches!(target, Target::Entry { entry: Some(_), .. }) {
                    "単語を編集"
                } else if matches!(target, Target::Entry { .. }) {
                    "単語を登録"
                } else {
                    "辞書名"
                });
        for (index, field) in editor.fields.iter().enumerate() {
            let label = if matches!(target, Target::Entry { .. }) {
                ["読み", "単語", "コメント（任意）"][index]
            } else {
                "辞書名"
            };
            form = form.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_sm().text_color(rgb(MUTED)).child(label))
                    .child(field.clone()),
            );
        }
        if let Target::Entry {
            dictionary: selected,
            entry,
        } = target
        {
            let name = self
                .dictionary
                .page
                .as_ref()
                .and_then(|page| {
                    let info = page
                        .dictionaries
                        .iter()
                        .find(|d| Some(d.index) == selected)?;
                    Some(dictionary::dictionary_label(page, info))
                })
                .unwrap_or_else(|| "Kanade 手動登録（自動作成）".into());
            form = form.child(
                button(
                    "dictionary-target",
                    format!("保存先: {name}"),
                    "保存先の辞書を選ぶ",
                )
                .inactive(!ready || entry.is_some())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if ready
                        && entry.is_none()
                        && let Some(e) = &mut this.dictionary.editor
                    {
                        e.picker = if e.picker == Some(false) {
                            None
                        } else {
                            Some(false)
                        };
                        cx.notify();
                    }
                })),
            );
            let pos = dictionary::PARTS_OF_SPEECH
                .iter()
                .find(|(key, _)| *key == draft.pos)
                .map(|(_, label)| *label)
                .unwrap_or(&draft.pos);
            form = form.child(
                button("dictionary-pos", format!("品詞: {pos}"), "単語の品詞を選ぶ")
                    .inactive(!ready)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if ready && let Some(e) = &mut this.dictionary.editor {
                            e.picker = if e.picker == Some(true) {
                                None
                            } else {
                                Some(true)
                            };
                            cx.notify();
                        }
                    })),
            );
            if let Some(pos_picker) = editor.picker {
                let options: Vec<(String, String, Option<u32>)> = if pos_picker {
                    dictionary::PARTS_OF_SPEECH
                        .iter()
                        .map(|(key, label)| (key.to_string(), label.to_string(), None))
                        .collect()
                } else {
                    std::iter::once(("default".into(), "Kanade 手動登録（自動作成）".into(), None))
                        .chain(
                            self.dictionary
                                .page
                                .iter()
                                .flat_map(|p| p.dictionaries.iter())
                                .map(|d| (d.index.to_string(), d.name.clone(), Some(d.index))),
                        )
                        .collect()
                };
                form = form.child(
                    div()
                        .id("dictionary-options")
                        .max_h(px(150.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(options.into_iter().map(|(key, label, index)| {
                            button(
                                format!("dictionary-option-{key}"),
                                label,
                                "この選択肢を使う",
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if let Some(e) = &mut this.dictionary.editor
                                        && !e.frozen
                                    {
                                        if pos_picker {
                                            e.draft.pos = key.clone();
                                        } else if let Target::Entry {
                                            dictionary,
                                            entry: None,
                                        } = &mut e.draft.target
                                        {
                                            *dictionary = index;
                                        }
                                        e.picker = None;
                                        cx.notify();
                                    }
                                },
                            ))
                        })),
                );
            }
        }
        form.child(
            div()
                .text_sm()
                .text_color(rgb(MUTED))
                .child(if editor.composing(cx) {
                    "入力を確定してから保存してください。".into()
                } else if editor.frozen {
                    "送信済みの編集です。状態を確認してから一覧で開き直してください。".into()
                } else {
                    validation
                        .and_then(Result::err)
                        .unwrap_or("内容を確認して「保存」を押してください。")
                        .to_string()
                }),
        )
        .child(
            div()
                .flex()
                .gap_2()
                .child(
                    button("dictionary-save", "保存", "辞書の変更を保存する")
                        .inactive(!can_save)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if !can_save {
                                return;
                            }
                            let Some(editor) = &this.dictionary.editor else {
                                return;
                            };
                            if editor.frozen || editor.composing(cx) {
                                return;
                            }
                            let Some(page) = &this.dictionary.page else {
                                return;
                            };
                            if let Ok(edit) = editor.value(cx).edit(page) {
                                this.start_dictionary(edit, window, cx);
                            }
                        })),
                )
                .child(
                    button("dictionary-discard", "キャンセル", "編集中の内容を破棄する").on_click(
                        cx.listener(|this, _, _, cx| {
                            this.dictionary.confirm_discard = Some(Discard::Stay);
                            cx.notify();
                        }),
                    ),
                ),
        )
    }
    pub(super) fn dictionary_toolbar(&self, cx: &mut Context<Self>) -> gpui::Div {
        let can_edit = self.dictionary.available() && !self.dictionary.has_draft();
        let status = if self.dictionary.pending && self.dictionary.message.is_empty() {
            "辞書を取得しています…"
        } else {
            self.dictionary.message.as_str()
        };
        let mut toolbar = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap_2()
            .px_6()
            .pb_3()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        button(
                            "dictionary-add-entry",
                            "単語を登録…",
                            "単語の登録画面を開く",
                        )
                        .inactive(!can_edit)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(p) = &this.dictionary.page {
                                this.edit_dictionary_draft(Draft::new(p, None), window, cx);
                            }
                        })),
                    )
                    .child(
                        button("dictionary-add", "辞書を作成…", "辞書の作成画面を開く")
                            .inactive(!can_edit)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(p) = &this.dictionary.page {
                                    this.edit_dictionary_draft(
                                        Draft::dictionary(p, None),
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        button(
                            "dictionary-refresh",
                            "一覧・処理状況を更新",
                            "辞書一覧と処理状況を更新する",
                        )
                        .inactive(self.dictionary.pending)
                        .on_click(cx.listener(|this, _, _, cx| this.reload_dictionary(cx))),
                    ),
            )
            .when(!status.is_empty(), |toolbar| {
                toolbar.child(
                    div()
                        .text_sm()
                        .text_color(rgb(MUTED))
                        .child(status.to_owned()),
                )
            });
        if let Some(job) = self.dictionary.active_job() {
            toolbar = toolbar.child(
                div().child(
                    button(
                        "dictionary-cancel-job",
                        "保存前の変更をキャンセル",
                        "保存前の辞書変更をキャンセルする",
                    )
                    .inactive(self.dictionary.pending || job.saved_revision.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.cancel_dictionary(cx))),
                ),
            );
        }
        if let Some((edit, message)) = &self.dictionary.confirm_delete {
            let edit = edit.clone();
            toolbar =
                toolbar.child(
                    card()
                        .p_3()
                        .bg(rgb(0xffecee))
                        .gap_2()
                        .child(message.clone())
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(
                                    button(
                                        "dictionary-confirm-delete",
                                        "削除する",
                                        "確認した辞書の内容を削除する",
                                    )
                                    .inactive(
                                        !self.dictionary.available()
                                            || self.dictionary.page.as_ref().is_none_or(|page| {
                                                edit.revision() != page.revision
                                            }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            this.start_dictionary(edit.clone(), window, cx)
                                        },
                                    )),
                                )
                                .child(
                                    button(
                                        "dictionary-cancel-delete",
                                        "キャンセル",
                                        "削除をキャンセルする",
                                    )
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.dictionary.confirm_delete = None;
                                            cx.notify();
                                        },
                                    )),
                                ),
                        ),
                );
        }
        if let Some(action) = self.dictionary.confirm_discard {
            let (message, label) = match action {
                Discard::Stay if !self.dictionary.has_draft() => (
                    "送信済みの変更はそのまま処理されます。編集フォームを閉じますか？".into(),
                    "フォームを閉じる",
                ),
                Discard::Stay => (
                    "保存していない編集内容を破棄しますか？".into(),
                    "編集を破棄",
                ),
                Discard::Navigate(page) => (
                    format!(
                        "保存していない編集内容を破棄して「{}」に移動しますか？",
                        page.label()
                    ),
                    "破棄して移動",
                ),
                Discard::Close => (
                    "保存していない編集内容を破棄して設定を閉じますか？".into(),
                    "破棄して閉じる",
                ),
            };
            toolbar = toolbar.child(
                card().p_3().gap_2().child(message).child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            button("dictionary-keep-draft", "編集を続ける", "編集に戻る").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.dictionary.confirm_discard = None;
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(button("dictionary-confirm-discard", label, label).on_click(
                            cx.listener(|this, _, window, cx| {
                                let Some(action) = this.dictionary.confirm_discard.take() else {
                                    return;
                                };
                                this.dictionary.editor = None;
                                this.dictionary.proposal = None;
                                window.focus(&this.navigation_focus, cx);
                                match action {
                                    Discard::Stay => cx.notify(),
                                    Discard::Navigate(page) => this.select_page(page, cx),
                                    Discard::Close => cx.quit(),
                                }
                            }),
                        )),
                ),
            );
        }
        toolbar
    }

    pub(super) fn dictionary_list(&self, cx: &mut Context<Self>) -> gpui::Div {
        let available = self.dictionary.available();
        let no_draft = !self.dictionary.has_draft();
        let revision = self
            .dictionary
            .page
            .as_ref()
            .map(|p| p.revision.clone())
            .unwrap_or_default();
        let mut body = div().flex().flex_col().gap_4();
        if self.dictionary.editor.is_some() {
            body = body.child(self.dictionary_editor(cx));
        }
        if let Some(page) = &self.dictionary.page {
            if !page.dictionaries.is_empty() {
                body=body.child(section("辞書").child(div().id("dictionary-names").max_h(px(140.)).overflow_y_scroll().flex().flex_col().gap_2().children(page.dictionaries.iter().map(|d|{
                let info=d.clone(); let deletion=Edit::DeleteDictionary{revision:revision.clone(),dictionary_index:d.index};
                let name = dictionary::dictionary_label(page, d);
                let message=format!("「{name}」と、その中の{}件の単語を削除します。この操作は取り消せません。",d.entries);
                card().p_3().flex_row().flex_wrap().gap_2().items_center()
                    .child(div().flex_1().min_w_0().child(format!("{name}（{}件）",d.entries)))
                    .child(button(("dictionary-rename",d.index as u64),"名前を変更…","辞書名を変更する").inactive(!available || !no_draft).on_click(cx.listener(move |this,_,window,cx| {if let Some(page)=&this.dictionary.page {this.edit_dictionary_draft(Draft::dictionary(page,Some(&info)),window,cx);}})))
                    .child(button(("dictionary-delete",d.index as u64),"削除…","辞書の削除を確認する").inactive(!available || !no_draft).on_click(cx.listener(move |this,_,_,cx|{if this.dictionary.available() && this.dictionary.editor.as_ref().is_none_or(|e|e.frozen) {this.dictionary.confirm_delete=Some((deletion.clone(),message.clone()));cx.notify();}})))
            }))));
            }
            body = body.child(
                section("登録した単語")
                    .child(if page.total == 0 {
                        "登録済みの単語はありません。".into()
                    } else if page.entries.is_empty() {
                        "このページに登録済みの単語はありません。".into()
                    } else {
                        format!(
                            "{}件中 {}〜{}件",
                            page.total,
                            page.offset + 1,
                            page.offset + page.entries.len() as u32,
                        )
                    })
                    .children(page.entries.iter().map(|entry| {
                        let entry: Entry = entry.clone();
                        let editing = entry.clone();
                        let deletion = Edit::Delete {
                            revision: revision.clone(),
                            dictionary_index: entry.dictionary_index,
                            entry_index: entry.entry_index,
                        };
                        let dict = page
                            .dictionaries
                            .iter()
                            .find(|d| d.index == entry.dictionary_index)
                            .map(|d| dictionary::dictionary_label(page, d))
                            .unwrap_or_default();
                        let message = format!(
                            "「{dict}」から「{} → {}」を削除します。この操作は取り消せません。",
                            entry.reading, entry.value
                        );
                        card()
                            .p_3()
                            .gap_2()
                            .child(format!("{} → {}", entry.reading, entry.value))
                            .child(div().text_sm().text_color(rgb(MUTED)).child(format!(
                                "{} · {}",
                                dict,
                                entry.pos.as_deref().unwrap_or("不明")
                            )))
                            .when(!entry.comment.is_empty(), |v| {
                                v.child(div().text_sm().child(entry.comment.clone()))
                            })
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(
                                        button(
                                            format!(
                                                "entry-edit-{}-{}",
                                                entry.dictionary_index, entry.entry_index
                                            ),
                                            "編集…",
                                            "この単語を編集する",
                                        )
                                        .inactive(!available || !no_draft)
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                if let Some(p) = &this.dictionary.page {
                                                    this.edit_dictionary_draft(
                                                        Draft::new(p, Some(&editing)),
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            }),
                                        ),
                                    )
                                    .child(
                                        button(
                                            format!(
                                                "entry-delete-{}-{}",
                                                entry.dictionary_index, entry.entry_index
                                            ),
                                            "削除…",
                                            "この単語の削除を確認する",
                                        )
                                        .inactive(!available || !no_draft)
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                if this.dictionary.available()
                                                    && this
                                                        .dictionary
                                                        .editor
                                                        .as_ref()
                                                        .is_none_or(|e| e.frozen)
                                                {
                                                    this.dictionary.confirm_delete =
                                                        Some((deletion.clone(), message.clone()));
                                                    cx.notify();
                                                }
                                            }),
                                        ),
                                    ),
                            )
                    })),
            );
            let previous = page.offset.saturating_sub(dictionary::PAGE_SIZE);
            let next = page.offset.saturating_add(dictionary::PAGE_SIZE);
            if page.offset > 0 || next < page.total {
                body = body.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            button(
                                "dictionary-previous",
                                "前のページ",
                                "辞書の前のページを表示する",
                            )
                            .inactive(!available || !no_draft || page.offset == 0)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if this.dictionary.available()
                                        && this.dictionary.editor.as_ref().is_none_or(|e| e.frozen)
                                        && this.dictionary.offset > 0
                                    {
                                        this.load_dictionary(previous, cx);
                                    }
                                },
                            )),
                        )
                        .child(
                            button(
                                "dictionary-next",
                                "次のページ",
                                "辞書の次のページを表示する",
                            )
                            .inactive(!available || !no_draft || next >= page.total)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if this.dictionary.available()
                                        && this.dictionary.editor.as_ref().is_none_or(|e| e.frozen)
                                        && this
                                            .dictionary
                                            .page
                                            .as_ref()
                                            .is_some_and(|p| next < p.total)
                                    {
                                        this.load_dictionary(next, cx);
                                    }
                                },
                            )),
                        ),
                );
            }
        }
        body
    }
}

#[cfg(all(test, feature = "window-tests"))]
mod tests {
    use super::{
        super::testing::{click, commit, compose},
        *,
    };
    use crate::no_engine::asked;
    use gpui::{TestAppContext, VisualTestContext};

    /// The form for a new word, with the focus in its reading.
    fn open_form(cx: &mut TestAppContext) -> (Entity<Settings>, &mut VisualTestContext) {
        let (settings, cx) = testing::open(cx, SettingsPage::Dictionary);
        cx.update(|window, cx| {
            settings.update(cx, |this, cx| {
                let page = Page {
                    revision: "first".into(),
                    dictionaries: vec![],
                    entries: vec![],
                    offset: 0,
                    total: 0,
                };
                let draft = Draft::new(&page, None);
                this.dictionary.page = Some(page);
                this.edit_dictionary_draft(draft, window, cx);
            })
        });
        cx.run_until_parked();
        (settings, cx)
    }
    fn field(
        settings: &Entity<Settings>,
        index: usize,
        cx: &mut VisualTestContext,
    ) -> Entity<TextField> {
        settings.read_with(cx, |this, _| {
            this.dictionary.editor.as_ref().unwrap().fields[index].clone()
        })
    }
    /// The text of a field, and whether it counts as being composed.
    fn state(field: &Entity<TextField>, cx: &mut VisualTestContext) -> (String, bool) {
        field.read_with(cx, |field, _| (field.text(), field.composing()))
    }
    /// A form is frozen from the moment it is on its way to the engine.
    fn sent(settings: &Entity<Settings>, cx: &mut VisualTestContext) -> bool {
        settings.read_with(cx, |this, _| {
            this.dictionary.editor.as_ref().unwrap().frozen
        })
    }
    /// A form whose word is complete and whose reading is being composed.
    fn compose_reading<'a>(
        reading: &str,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<Settings>,
        [Entity<TextField>; 3],
        &'a mut VisualTestContext,
    ) {
        let (settings, cx) = open_form(cx);
        let fields = [0, 1, 2].map(|index| field(&settings, index, cx));
        click("単語", cx);
        commit(&fields[1], "仮名", cx);
        click("読み", cx);
        compose(&fields[0], reading, cx);
        (settings, fields, cx)
    }

    #[gpui::test]
    fn a_reading_is_committed_before_the_form_is_saved(cx: &mut TestAppContext) {
        let (settings, [reading, ..], cx) = compose_reading("かな", cx);
        // The button is inactive. A press leaves the focus in the field, and
        // with it the composition, which is the user's to end.
        click("dictionary-save", cx);
        assert_eq!(state(&reading, cx), ("かな".into(), true));
        commit(&reading, "かな", cx);
        assert!(!sent(&settings, cx));
        assert_eq!(asked(), 0);
        click("dictionary-save", cx);
        assert!(sent(&settings, cx));
        assert_eq!(asked(), 1);
    }

    #[gpui::test]
    fn an_inactive_button_leaves_the_focus_in_the_field(cx: &mut TestAppContext) {
        let (settings, cx) = open_form(cx);
        click("dictionary-save", cx);
        cx.simulate_input("x");
        let reading = field(&settings, 0, cx);
        assert_eq!(state(&reading, cx), ("x".into(), false));
        assert_eq!(asked(), 0);
    }

    #[cfg(windows)]
    #[gpui::test]
    fn a_field_left_while_composing_keeps_its_text_and_can_be_saved(cx: &mut TestAppContext) {
        let (settings, [reading, ..], cx) = compose_reading("かな", cx);
        click("コメント", cx);
        assert_eq!(state(&reading, cx), ("かな".into(), false));
        click("dictionary-save", cx);
        assert!(sent(&settings, cx));
        assert_eq!(asked(), 1);
    }

    #[cfg(windows)]
    #[gpui::test]
    fn leaving_for_an_empty_part_of_the_window_ends_a_composition(cx: &mut TestAppContext) {
        let (_settings, [reading, ..], cx) = compose_reading("かな", cx);
        cx.simulate_click(gpui::point(px(2.), px(2.)), gpui::Modifiers::none());
        assert_eq!(state(&reading, cx), ("かな".into(), false));
    }

    /// The input method still holds the string of the composition, and the
    /// platform hands it to the next field that takes text. Windows ends the
    /// composition after a frame in which no field does.
    #[cfg(windows)]
    #[gpui::test]
    fn the_next_field_takes_text_once_the_composition_has_ended(cx: &mut TestAppContext) {
        let (_settings, [reading, _, comment], cx) = compose_reading("かな", cx);
        click("コメント", cx);
        for _ in 0..2 {
            cx.simulate_input("x");
            assert_eq!(state(&comment, cx).0, "");
            // The platform begins a frame. What is painted in it follows.
            cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        cx.simulate_input("x");
        assert_eq!(state(&comment, cx).0, "x");
        assert_eq!(state(&reading, cx).0, "かな");
    }

    #[cfg(windows)]
    #[gpui::test]
    fn a_backspace_after_coming_back_removes_one_character(cx: &mut TestAppContext) {
        let (_settings, [reading, ..], cx) = compose_reading("かなもじ", cx);
        click("コメント", cx);
        click("読み", cx);
        cx.simulate_keystrokes("backspace");
        assert_eq!(state(&reading, cx), ("かなも".into(), false));
    }

    /// The input method of macOS keeps its composition, and goes on with it
    /// when the field has the focus again.
    #[cfg(not(windows))]
    #[gpui::test]
    fn a_field_left_while_composing_goes_on_with_it(cx: &mut TestAppContext) {
        let (_settings, [reading, _, comment], cx) = compose_reading("かな", cx);
        click("コメント", cx);
        assert_eq!(state(&reading, cx), ("かな".into(), true));
        cx.simulate_input("x");
        assert_eq!(state(&comment, cx).0, "x");
        click("読み", cx);
        compose(&reading, "かなも", cx);
        assert_eq!(state(&reading, cx), ("かなも".into(), true));
    }
}
