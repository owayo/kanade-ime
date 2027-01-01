use super::*;
use crate::models::{self, CatalogEntry, Status};
use std::{path::PathBuf, time::Duration};

const CONSENT: &str = "「有効にする」を選ぶと、モデルのライセンスと端末内での処理に同意します。";

enum ModelChoice<'a> {
    Unchanged,
    Unavailable,
    Set(bool),
    Import {
        model: &'a CatalogEntry,
        consent: bool,
    },
    Qualify,
}

// A checked radio can still retry qualification after the preference was saved.
fn model_selected(state: Option<&Status>, enable: bool) -> bool {
    state.is_some_and(|state| state.enabled == enable)
}

fn model_choice(state: Option<&Status>, enable: bool) -> ModelChoice<'_> {
    let Some(state) = state.filter(|s| !s.busy() && !s.can_retry_removal()) else {
        return ModelChoice::Unavailable;
    };
    if !enable || state.ready {
        return if state.enabled == enable {
            ModelChoice::Unchanged
        } else {
            ModelChoice::Set(enable)
        };
    }
    if state.runtime != "available" {
        return ModelChoice::Unavailable;
    }
    if state.needs_import() {
        return match state.catalog_entry() {
            Some(model) => ModelChoice::Import {
                model,
                consent: state.has_consent(model),
            },
            None => ModelChoice::Unavailable,
        };
    }
    ModelChoice::Qualify
}

fn model_hint(state: &Status, learning_off: bool) -> Option<String> {
    if state.busy() {
        // A routine read at startup has no job and needs no prompt.
        let job = state.job.as_ref()?;
        let progress = if job.phase == "copying" {
            format!("モデルを取り込んでいます（{}%）。", job.copied)
        } else {
            "AI変換を準備しています。".into()
        };
        return Some(format!("{progress}設定を閉じても準備は続きます。"));
    }
    if state.ready {
        return (state.enabled && learning_off)
            .then(|| "学習がオフの間は、通常の変換候補が表示されます。".into());
    }
    if state.can_retry_removal() {
        return Some("ページ下部の「AIモデル」で削除を再試行してください。".into());
    }
    let failed = state.job.as_ref().is_some_and(|job| job.phase == "failed");
    (state.enabled || state.runtime != "available" || failed).then(|| state.message().into())
}

pub(super) fn bundled_model() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    #[cfg(windows)]
    let resources = exe.parent()?.to_owned();
    #[cfg(target_os = "macos")]
    let resources = exe.parent()?.parent()?.join("Resources");
    let path = resources.join("models/tsumugi.gguf");
    path.is_file().then_some(path)
}

impl Settings {
    pub(super) fn monitor_models(&mut self, cx: &mut Context<Self>) {
        if self.model_busy {
            return;
        }
        self.model_busy = true;
        self.model_notice = None;
        cx.spawn(async move |view, cx| {
            loop {
                let result = cx.background_spawn(async { models::status() }).await;
                let delay = view.update(cx, |this, cx| {
                    // Only repeat reads. Never replay an operation after a lost reply.
                    let delay = match &result {
                        _ if this.page != SettingsPage::Conversion => None,
                        Ok(state) if state.busy() => Some(Duration::from_millis(500)),
                        Err(_) => Some(Duration::from_secs(5)),
                        _ => None,
                    };
                    this.model_notice = result
                        .is_err()
                        .then_some("AI変換の設定を読み込めませんでした。自動で再接続します。");
                    this.models = result.ok();
                    this.model_busy = delay.is_some();
                    cx.notify();
                    delay
                });
                let Ok(Some(delay)) = delay else {
                    break;
                };
                cx.background_executor().timer(delay).await;
            }
        })
        .detach();
        cx.notify();
    }

    fn model_operation(
        &mut self,
        operation: impl FnOnce() -> Result<serde_json::Value> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.model_busy || !self.ready() {
            return;
        }
        self.model_busy = true;
        self.model_remove_confirm = false;
        self.model_notice = None;
        let task = cx.background_spawn(async move {
            let result = operation();
            let status = models::status().ok();
            (result, status)
        });
        cx.spawn(async move |view, cx| {
            let (result, status) = task.await;
            let _ = view.update(cx, |this, cx| {
                this.model_busy = false;
                this.models = status;
                if this.models.as_ref().is_none_or(Status::busy) {
                    this.monitor_models(cx);
                } else {
                    this.model_notice = match result.as_ref() {
                        Ok(value)
                            if value["saved"] == true
                                || matches!(value["result"].as_str(), Some("started" | "removed" | "not_installed")) => None,
                        Ok(value) if value["result"] == "consent_required" => {
                            Some("利用条件が変更されました。最新の内容を確認してください。")
                        }
                        _ if this.models.as_ref().is_some_and(Status::can_retry_removal) => None,
                        Ok(value) if value["result"] == "failed" => {
                            Some("モデルの削除を完了できませんでした。ファイルへのアクセスを確認してください。")
                        }
                        _ => Some("変更を確認できませんでした。もう一度お試しください。"),
                    };
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn choose_model(&mut self, model: CatalogEntry, cx: &mut Context<Self>) {
        if self.model_busy || !self.ready() {
            return;
        }
        if let Some(path) = self.bundled_model.clone() {
            self.model_operation(move || models::import_and_activate(&path, &model), cx);
            return;
        }
        self.model_busy = true;
        self.model_notice = None;
        let chooser = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("配布元から取得したGGUFファイルを選択".into()),
        });
        cx.spawn(async move |view, cx| {
            let choice = chooser.await;
            let _ = view.update(cx, |this, cx| {
                this.model_busy = false;
                match choice {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            this.model_operation(
                                move || models::import_and_activate(&path, &model),
                                cx,
                            );
                        }
                    }
                    Ok(Ok(None)) => {}
                    _ => {
                        this.model_notice =
                            Some("ファイルを選択できませんでした。もう一度お試しください。")
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn model_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        let state = self.models.as_ref();
        let editable = self.ready() && !self.model_busy;
        let mut terms = None;
        let mut choices = radio_group("ai-conversion", "AI変換");
        for (enable, id, title) in [
            (true, "llm-enabled", "有効にする"),
            (false, "llm-disabled", "無効にする"),
        ] {
            let action = model_choice(state, enable);
            let choice = radio_button(id, "AI変換", title, model_selected(state, enable))
                .inactive(!editable || matches!(action, ModelChoice::Unavailable));
            choices = choices.child(match action {
                ModelChoice::Set(enabled) => choice.on_click(cx.listener(move |this, _, _, cx| {
                    this.model_operation(move || models::set_enabled(enabled), cx);
                })),
                ModelChoice::Qualify => choice.on_click(cx.listener(|this, _, _, cx| {
                    this.model_operation(models::qualify_and_activate, cx);
                })),
                ModelChoice::Import { model, consent } => {
                    terms = Some(self.model_terms(model, consent));
                    let model = model.clone();
                    choice
                        .when(!consent, |choice| choice.aria_description(CONSENT))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.choose_model(model.clone(), cx);
                        }))
                }
                ModelChoice::Unchanged | ModelChoice::Unavailable => choice,
            });
        }
        let learning_off = self.settings_loaded && !self.config.learning;
        section("AI変換").child(
            card()
                .p_3()
                .gap_2()
                .child(div().text_sm().text_color(rgb(MUTED)).child(
                    "学習を許可したアプリで、文脈に合う候補を優先します。処理は端末内で行います。",
                ))
                .child(choices)
                .children(terms)
                .when_some(
                    state.and_then(|s| model_hint(s, learning_off)),
                    |view, hint| view.child(div().text_sm().child(hint)),
                )
                .when_some(self.model_notice, |view, notice| {
                    view.child(div().text_sm().text_color(rgb(DANGER)).child(notice))
                }),
        )
    }

    fn model_terms(&self, model: &CatalogEntry, consent: bool) -> gpui::Div {
        let source = model.source_url.clone();
        let license = model.license_url.clone();
        div().flex().flex_col().gap_1().text_sm()
            .when(!consent, |view| view
                .child(CONSENT)
                .child("カーソル直前の最大40文字・読み・候補を使います。AI変換では外部送信・保存・ログ記録を行いません。"))
            .when(self.bundled_model.is_none(), |view| view.child(
                "「有効にする」を選んだ後、配布元から入手した GGUF ファイルを選んでください。",
            ))
            .child(div().flex().flex_wrap().gap_2().items_center()
                .child(format!("{}（約 {} MB） · {}", model.name, model.size.div_ceil(1_000_000), model.attribution))
                .child(button("model-license", format!("ライセンス（{}）", model.license), "モデルのライセンスを開く")
                    .border_0().px_1().text_color(rgb(ACCENT)).underline()
                    .on_click(move |_, _, cx| cx.open_url(&license)))
                .child(button("model-source", "配布元", "モデルの配布元を開く")
                    .border_0().px_1().text_color(rgb(ACCENT)).underline()
                    .on_click(move |_, _, cx| cx.open_url(&source))))
    }

    pub(super) fn model_management(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let state = self.models.as_ref()?;
        let editable = !self.model_busy && self.ready();
        if state.can_retry_removal() {
            return Some(
                section("AIモデル")
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(DANGER))
                            .child(state.message()),
                    )
                    .child(
                        div().flex().child(
                            button(
                                "retry-remove-model",
                                "削除を再試行",
                                "残ったモデルと記録を削除する",
                            )
                            .text_color(rgb(DANGER))
                            .inactive(!editable)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.model_operation(models::remove, cx)
                            })),
                        ),
                    ),
            );
        }
        let installed = state.installed.as_ref()?;
        let body = card().p_3().gap_2().child(
            div().flex().items_center().justify_between().gap_2().flex_wrap()
                .child(div().text_sm().text_color(rgb(MUTED)).child(if installed.consent_current {
                    format!("{} · 利用条件に同意済み", installed.label())
                } else {
                    installed.label()
                }))
                .child(button("model-details", if self.model_remove_confirm { "閉じる" } else { "モデルの管理…" }, "取り込んだモデルを管理する")
                    .text_sm()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model_remove_confirm = !this.model_remove_confirm;
                        cx.notify();
                    }))),
        ).when(self.model_remove_confirm, |view| view.child(
            div().flex().flex_col().gap_2().p_3().rounded_md().bg(rgb(HOVER))
                .child(div().text_sm().child("モデルを削除するとAI変換が無効になり、同意と検証の記録も消去されます。取り込み元のファイルは保持します。"))
                .child(div().flex().child(button("confirm-remove-model", "モデルを削除する", "取り込んだモデルと同意記録を削除する")
                    .text_color(rgb(DANGER))
                    .inactive(!editable)
                    .on_click(cx.listener(|this, _, _, cx| this.model_operation(models::remove, cx))))),
        ));
        Some(section("AIモデル").child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ModelChoice::*;

    fn installed() -> Status {
        serde_json::from_value(serde_json::json!({
            "ready": true, "enabled": false, "state": "qualified",
            "runtime": "available", "reason": "none",
            "catalog": [{
                "id": "fixture", "name": "Fixture", "size": 1,
                "license": "fixture", "license_url": "https://example.com/license",
                "source_url": "https://example.com/model", "attribution": "Example",
                "terms_sha256": "fixture-terms"
            }],
            "installed": {"id": "fixture", "consent_current": true}
        }))
        .unwrap()
    }

    #[test]
    fn routine_reads_are_silent_and_only_preparation_shows_progress() {
        let mut state = installed();
        assert!(model_hint(&state, false).is_none());
        state.enabled = true;
        assert!(model_hint(&state, false).is_none());
        assert!(model_hint(&state, true).unwrap().contains("学習"));
        state.ready = false;
        state.state = "loading".into();
        assert!(model_hint(&state, false).is_none());
        assert!(model_selected(Some(&state), true));
        assert!(matches!(model_choice(Some(&state), true), Unavailable));
        state.state = "qualifying".into();
        state.job = Some(models::Job {
            phase: "copying".into(),
            error: "none".into(),
            copied: 35,
        });
        assert!(model_hint(&state, false).unwrap().contains("35%"));
    }

    #[test]
    fn switching_a_qualified_model_only_changes_the_preference() {
        let mut state = installed();
        assert!(model_selected(Some(&state), false));
        assert!(!model_selected(Some(&state), true));
        assert!(matches!(model_choice(Some(&state), false), Unchanged));
        assert!(matches!(model_choice(Some(&state), true), Set(true)));
        state.enabled = true;
        assert!(model_selected(Some(&state), true));
        assert!(!model_selected(Some(&state), false));
        assert!(matches!(model_choice(Some(&state), true), Unchanged));
        assert!(matches!(model_choice(Some(&state), false), Set(false)));
    }

    #[test]
    fn enabling_reuses_consent_only_for_the_current_model_and_terms() {
        let mut state = installed();
        state.ready = false;
        state.reason = "runtime_changed".into();
        assert!(matches!(model_choice(Some(&state), true), Qualify));
        state.reason = "model_missing".into();
        assert!(matches!(
            model_choice(Some(&state), true),
            Import { consent: true, .. }
        ));
        state.installed.as_mut().unwrap().consent_current = false;
        state.reason = "consent_changed".into();
        assert!(matches!(
            model_choice(Some(&state), true),
            Import { consent: false, .. }
        ));
        state.installed = None;
        state.state = "not_installed".into();
        state.reason = "none".into();
        assert!(model_selected(Some(&state), false));
        assert!(!model_selected(Some(&state), true));
        assert!(matches!(
            model_choice(Some(&state), true),
            Import { consent: false, .. }
        ));
    }

    #[test]
    fn pending_activation_cannot_be_repeated_and_failure_allows_retry_or_disable() {
        let mut state = installed();
        state.ready = false;
        state.enabled = true;
        state.state = "qualifying".into();
        state.job = Some(models::Job {
            phase: "ranking".into(),
            error: "none".into(),
            copied: 0,
        });
        for enable in [true, false] {
            assert!(!model_selected(None, enable));
            assert!(matches!(model_choice(None, enable), Unavailable));
            assert!(matches!(model_choice(Some(&state), enable), Unavailable));
        }
        state.job.as_mut().unwrap().phase = "failed".into();
        state.state = "faulted".into();
        assert!(model_selected(Some(&state), true));
        assert!(!model_selected(Some(&state), false));
        assert!(model_hint(&state, false).unwrap().contains("失敗"));
        assert!(matches!(model_choice(Some(&state), true), Qualify));
        assert!(matches!(model_choice(Some(&state), false), Set(false)));
        state.runtime = "missing".into();
        assert!(model_selected(Some(&state), true));
        assert!(matches!(model_choice(Some(&state), true), Unavailable));
        assert!(matches!(model_choice(Some(&state), false), Set(false)));
    }

    #[test]
    fn a_processor_that_cannot_run_the_model_offers_only_to_switch_it_off() {
        let mut state = installed();
        state.ready = false;
        state.runtime = "unsupported".into();
        state.reason = "runtime_unsupported".into();
        // The reason is shown before anything was tried.
        assert!(model_hint(&state, false).unwrap().contains("CPU"));
        assert!(matches!(model_choice(Some(&state), true), Unavailable));
        assert!(matches!(model_choice(Some(&state), false), Unchanged));
        state.installed = None;
        state.state = "not_installed".into();
        assert!(model_hint(&state, false).unwrap().contains("CPU"));
        assert!(matches!(model_choice(Some(&state), true), Unavailable));
        // The setting that an earlier version saved can be switched off.
        state.enabled = true;
        assert!(model_selected(Some(&state), true));
        assert!(matches!(model_choice(Some(&state), true), Unavailable));
        assert!(matches!(model_choice(Some(&state), false), Set(false)));
    }
}
