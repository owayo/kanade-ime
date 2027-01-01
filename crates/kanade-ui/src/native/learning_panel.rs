use super::text_field::TextField;
use super::*;
use gpui::{Entity, Focusable};
use kanade_engine::config::LearningExclusionsEdit;

/// How an application is named here. On Windows it is a program, by its path
/// or its file name; see `kanade_ipc::learning_app_excluded`.
#[cfg(windows)]
mod words {
    pub(super) const FIELD: &str = "実行ファイルのパスかファイル名";
    pub(super) const HOW: Option<&str> = Some(
        "アプリは、実行ファイルのフルパスか、ファイル名（notepad.exe など）で指定します。フォルダー名に付いた版番号（1.2.3 など）が更新で変わっても、除外は続きます。ファイル名だけなら、同じ名前のアプリすべてが対象です。",
    );
}
#[cfg(not(windows))]
mod words {
    pub(super) const FIELD: &str = "学習しないアプリのID";
    pub(super) const HOW: Option<&str> = None;
}
/// What names the application that the user chose as a file, or what to tell
/// the user where nothing does.
#[cfg(windows)]
use crate::chosen_program::name as chosen_app;
#[cfg(target_os = "macos")]
fn chosen_app(path: &std::path::Path) -> Result<String, &'static str> {
    macos::application_id(path).ok_or("アプリを選んでください。")
}

pub(super) struct Editor {
    epoch: u64,
    previous: Vec<String>,
    fields: Vec<Entity<TextField>>,
    reviewed: Option<Vec<String>>,
    frozen: bool,
    discard: bool,
    close_after_discard: bool,
}
impl Editor {
    fn draft(&self, cx: &App) -> LearningExclusionsEdit {
        LearningExclusionsEdit {
            previous: self.previous.clone(),
            apps: self
                .fields
                .iter()
                .map(|field| field.read(cx).text())
                .collect(),
        }
    }
    fn composing(&self, cx: &App) -> bool {
        self.fields.iter().any(|field| field.read(cx).composing())
    }
}
impl Settings {
    fn discard_learning_apps(&mut self, cx: &mut Context<Self>) {
        if self.learning_busy {
            return;
        }
        let Some(editor) = self.learning_editor.take() else {
            return;
        };
        if editor.close_after_discard {
            cx.quit();
        } else {
            self.status = if editor.frozen {
                "編集を閉じました。送信済みの変更は取り消していません。"
            } else {
                "編集を破棄しました。"
            }
            .into();
            cx.notify();
        }
    }
    pub(super) fn learning_close_notice(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if !self.learning_editor.as_ref()?.discard {
            return None;
        }
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .bg(rgb(0xffecee))
                .child("保存していない除外アプリの編集を破棄しますか？")
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            button(
                                "keep-learning-apps",
                                "編集を続ける",
                                "除外アプリの編集を続ける",
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(editor) = &mut this.learning_editor {
                                    editor.discard = false;
                                    editor.close_after_discard = false;
                                }
                                cx.notify();
                            })),
                        )
                        .child(
                            button(
                                "close-discard-learning-apps",
                                "破棄して閉じる",
                                "除外アプリの編集を破棄して設定を閉じる",
                            )
                            .inactive(self.learning_busy)
                            .on_click(cx.listener(|this, _, _, cx| this.discard_learning_apps(cx))),
                        ),
                ),
        )
    }
    fn learning_app_field(value: String, cx: &mut Context<Self>) -> Entity<TextField> {
        let field = cx.new(|cx| TextField::new(words::FIELD, value, cx));
        cx.observe(&field, |this, _, cx| {
            if let Some(editor) = &mut this.learning_editor {
                editor.reviewed = None;
            }
            cx.notify();
        })
        .detach();
        field
    }
    fn open_learning_apps(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ready() || self.learning_editor.is_some() {
            return;
        }
        self.learning_epoch = self.learning_epoch.saturating_add(1);
        let fields: Vec<_> = self
            .config
            .learning_excluded_apps
            .iter()
            .map(|app| Self::learning_app_field(app.clone(), cx))
            .collect();
        if let Some(field) = fields.first() {
            window.focus(&field.read(cx).focus_handle(cx), cx);
        }
        self.learning_editor = Some(Editor {
            epoch: self.learning_epoch,
            previous: self.config.learning_excluded_apps.clone(),
            fields,
            reviewed: None,
            frozen: false,
            discard: false,
            close_after_discard: false,
        });
        cx.notify();
    }
    pub(super) fn confirm_learning_close(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(editor) = &mut self.learning_editor
            && !editor.frozen
        {
            editor.discard = true;
            editor.close_after_discard = true;
            cx.notify();
            return false;
        }
        true
    }
    fn save_learning_apps(&mut self, cx: &mut Context<Self>) {
        if !self.ready() {
            return;
        }
        let Some(editor) = &mut self.learning_editor else {
            return;
        };
        let edit = editor.draft(cx);
        if editor.frozen
            || editor.composing(cx)
            || editor.reviewed.as_ref() != Some(&edit.apps)
            || edit.apply(&self.config).is_err()
        {
            return;
        }
        editor.frozen = true;
        for field in &editor.fields {
            field.update(cx, |field, cx| field.enable(false, cx));
        }
        self.save_settings(Edit::Exclusions(edit), cx);
    }
    pub(super) fn finish_learning_apps(
        &mut self,
        epoch: u64,
        rejected: bool,
        cx: &mut Context<Self>,
    ) {
        self.learning_busy = false;
        let Some(editor) = &mut self.learning_editor else {
            return;
        };
        if editor.epoch != epoch {
            return;
        }
        if rejected {
            editor.frozen = false;
            editor.reviewed = None;
            for field in &editor.fields {
                field.update(cx, |field, cx| field.enable(true, cx));
            }
        } else {
            // Only the read-back list may be displayed as current. An
            // uncertain submission is never made editable for resubmission.
            self.learning_editor = None;
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    fn choose_learning_app(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.learning_editor else {
            return;
        };
        if editor.frozen || self.learning_busy || editor.fields.len() >= 64 {
            return;
        }
        let epoch = editor.epoch;
        self.learning_busy = true;
        let chooser = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("学習しないアプリを選択".into()),
        });
        cx.spawn(async move |view, cx| {
            let path = match chooser.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            let app = if let Some(path) = path {
                let app = cx.background_executor();
                Some(app.spawn(async move { chosen_app(&path) }).await)
            } else {
                None
            };
            let _ = view.update(cx, |this, cx| {
                this.learning_busy = false;
                if let Some(Err(reason)) = app {
                    this.status = reason.into();
                }
                if let Some(Ok(app)) = app
                    && this.learning_editor.as_ref().is_some_and(|editor| {
                        editor.epoch == epoch
                            && !editor.frozen
                            && editor.fields.len() < 64
                            && !editor
                                .fields
                                .iter()
                                .any(|field| field.read(cx).text() == app)
                    })
                {
                    let field = Self::learning_app_field(app, cx);
                    if let Some(editor) = &mut this.learning_editor {
                        editor.fields.push(field);
                        editor.reviewed = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    pub(super) fn learning_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        let guidance = if cfg!(target_os = "macos") {
            "macOS では通常のウインドウとプライベートウインドウを区別できません。初期設定ではどちらでも学習します。ブラウザーをここに追加すると、両方で学習を止められます。全アプリで止めるには「候補・訂正学習」をオフにします。"
        } else {
            "Windows では、アプリがプライベートと指定した欄で学習を止めます。アプリをここに追加すると、そのアプリのすべての欄で学習を止められます。全アプリで止めるには「候補・訂正学習」をオフにします。"
        };
        let mut body = card()
            .p_3()
            .gap_3()
            .child(div().text_sm().text_color(rgb(MUTED)).child(guidance));
        if let Some(editor) = &self.learning_editor {
            if editor.frozen {
                return section("学習しないアプリ").child(body.child("除外一覧を確認しています。"));
            }
            let editable = self.ready();
            if let Some(how) = words::HOW {
                body = body.child(div().text_sm().text_color(rgb(MUTED)).child(how));
            }
            body = body.children(editor.fields.iter().map(|field| {
                let id = field.entity_id();
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(field.clone())
                    .child(
                        button(
                            ("remove-learning-app", id),
                            "除外を解除",
                            "このアプリの学習除外を解除する",
                        )
                        .inactive(!editable)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.learning_busy
                                && let Some(editor) = &mut this.learning_editor
                                && !editor.frozen
                            {
                                editor.fields.retain(|field| field.entity_id() != id);
                                editor.reviewed = None;
                                cx.notify();
                            }
                        })),
                    )
            }));
            body = body.child(
                div().flex().gap_2().flex_wrap().child(
                    button(
                        "add-learning-app",
                        if cfg!(windows) {
                            "入力欄を追加"
                        } else {
                            "IDの入力欄を追加"
                        },
                        "除外アプリの入力欄を追加する",
                    )
                    .inactive(!editable || editor.fields.len() >= 64)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.learning_busy
                            || this
                                .learning_editor
                                .as_ref()
                                .is_none_or(|editor| editor.frozen || editor.fields.len() >= 64)
                        {
                            return;
                        }
                        let field = Self::learning_app_field(String::new(), cx);
                        window.focus(&field.read(cx).focus_handle(cx), cx);
                        if let Some(editor) = &mut this.learning_editor {
                            editor.fields.push(field);
                            editor.reviewed = None;
                        }
                        cx.notify();
                    })),
                ),
            );
            #[cfg(any(windows, target_os = "macos"))]
            {
                body = body.child(
                    button(
                        "choose-learning-app",
                        "アプリを選択…",
                        "学習しないアプリを選択する",
                    )
                    .inactive(!editable || editor.fields.len() >= 64)
                    .on_click(cx.listener(|this, _, _, cx| this.choose_learning_app(cx))),
                );
            }
            let valid =
                editable && !editor.composing(cx) && editor.draft(cx).apply(&self.config).is_ok();
            body = body.child(
                button(
                    "review-learning-apps",
                    "除外アプリを確認…",
                    "除外アプリの変更内容を確認する",
                )
                .inactive(!valid)
                .on_click(cx.listener(|this, _, _, cx| {
                    if !this.learning_busy
                        && let Some(editor) = &mut this.learning_editor
                    {
                        let edit = editor.draft(cx);
                        if !editor.frozen
                            && !editor.composing(cx)
                            && edit.apply(&this.config).is_ok()
                        {
                            editor.reviewed = Some(edit.apps);
                        }
                    }
                    cx.notify();
                })),
            );
            if let Some(apps) = &editor.reviewed {
                body = body
                    .child(div().p_3().bg(rgb(0xeaf3ff)).child(if apps.is_empty() {
                        "すべてのアプリの除外を解除します。".to_string()
                    } else {
                        format!("この一覧のアプリでは学習しません：{}", apps.join("、"))
                    }))
                    .child(
                        button(
                            "save-learning-apps",
                            "この除外設定で保存",
                            "確認した除外アプリを保存する",
                        )
                        .inactive(!valid)
                        .on_click(cx.listener(|this, _, _, cx| this.save_learning_apps(cx))),
                    );
            }
            body = body.child(
                button(
                    "discard-learning-apps",
                    "編集を破棄",
                    "保存前の除外アプリの編集を破棄する",
                )
                .inactive(self.learning_busy)
                .on_click(cx.listener(|this, _, _, cx| this.discard_learning_apps(cx))),
            );
        } else {
            body = body
                .child(if !self.settings_loaded {
                    "未取得".into()
                } else if self.config.learning_excluded_apps.is_empty() {
                    "除外なし".into()
                } else {
                    self.config.learning_excluded_apps.join("、")
                })
                .child(
                    button(
                        "edit-learning-apps",
                        "除外アプリを編集…",
                        "学習しないアプリを編集する",
                    )
                    .inactive(!self.ready())
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_learning_apps(window, cx)),
                    ),
                );
        }
        section("学習しないアプリ").child(body)
    }
}

#[cfg(all(test, windows, feature = "window-tests"))]
mod tests {
    use super::{
        super::testing::{click, compose, open},
        *,
    };
    use crate::no_engine::asked;
    use gpui::TestAppContext;

    /// An application is often typed with the input method still on.
    #[gpui::test]
    fn an_application_left_while_composing_can_be_reviewed(cx: &mut TestAppContext) {
        let (settings, cx) = open(cx, SettingsPage::Learning);
        click("edit-learning-apps", cx);
        click("add-learning-app", cx);
        let field = settings.read_with(cx, |this, _| {
            this.learning_editor.as_ref().unwrap().fields[0].clone()
        });
        compose(&field, "memo.exe", cx);
        let reviewed = |cx: &mut gpui::VisualTestContext| {
            click("review-learning-apps", cx);
            settings.read_with(cx, |this, _| {
                this.learning_editor.as_ref().unwrap().reviewed.clone()
            })
        };
        assert_eq!(reviewed(cx), None);
        assert!(field.read_with(cx, |field, _| field.composing()));
        cx.simulate_click(gpui::point(px(2.), px(2.)), gpui::Modifiers::none());
        assert_eq!(reviewed(cx), Some(vec!["memo.exe".to_string()]));
        assert_eq!(asked(), 0);
    }
}
