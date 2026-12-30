use crate::settings_save::{self, Edit, Outcome};
use anyhow::Result;
use gpui::{
    App, Bounds, Context, QuitMode, TitlebarOptions, Window, WindowBounds, WindowOptions, div,
    prelude::*, px, rgb, size,
};
use kanade_engine::config::Config;
#[cfg(target_os = "macos")]
use kanade_ipc::settings_log::{
    Component as LogComponent, Event as LogEvent, record as settings_log,
};
use kanade_ipc::{Manage, StoreState, manage::Action};
mod control;
mod dictionary_panel;
mod icon;
mod learning_panel;
#[cfg(target_os = "macos")]
mod macos;
mod model_panel;
mod records_panel;
mod text_field;
#[cfg(windows)]
mod windows_input;
const WINDOW_SIZE: gpui::Size<gpui::Pixels> = size(px(680.0), px(700.0));
const WINDOW_MIN_SIZE: gpui::Size<gpui::Pixels> = size(px(560.0), px(420.0));
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SettingsPage {
    #[default]
    Conversion,
    Appearance,
    Dictionary,
    Learning,
    Records,
}
impl SettingsPage {
    const ALL: [Self; 5] = [
        Self::Conversion,
        Self::Appearance,
        Self::Dictionary,
        Self::Learning,
        Self::Records,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Conversion => "入力・変換",
            Self::Appearance => "候補表示",
            Self::Dictionary => "ユーザー辞書",
            Self::Learning => "学習設定",
            Self::Records => "候補・訂正記録",
        }
    }
}

struct Settings {
    #[cfg(windows)]
    default_input: windows_input::DefaultInput,
    learning_editor: Option<learning_panel::Editor>,
    learning_busy: bool,
    learning_epoch: u64,
    navigation_focus: gpui::FocusHandle,
    scroll: gpui::ScrollHandle,
    page: SettingsPage,
    models: Option<crate::models::Status>,
    bundled_model: Option<std::path::PathBuf>,
    model_busy: bool,
    model_notice: Option<&'static str>,
    model_remove_confirm: bool,
    config: Config,
    settings_loaded: bool,
    /// What the engine could read, as of the last refresh.
    stores: crate::Stores,
    loading: bool,
    records: records_panel::Records,
    status: String,
    pending_clear: Option<Action>,
    dictionary: dictionary_panel::DictionaryPanel,
}
impl Settings {
    fn new(cx: &mut Context<Self>) -> Self {
        Self {
            #[cfg(windows)]
            default_input: Default::default(),
            learning_editor: None,
            learning_busy: false,
            learning_epoch: 0,
            navigation_focus: cx.focus_handle(),
            scroll: gpui::ScrollHandle::new(),
            page: SettingsPage::default(),
            bundled_model: model_panel::bundled_model(),
            models: None,
            model_busy: false,
            model_notice: None,
            model_remove_confirm: false,
            config: Config::default(),
            settings_loaded: false,
            stores: crate::Stores::UNKNOWN,
            loading: false,
            records: Default::default(),
            status: String::new(),
            pending_clear: None,
            dictionary: Default::default(),
        }
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.loading || self.learning_busy {
            return;
        }
        self.loading = true;
        self.status = "設定を取得しています。".into();
        let task = cx.background_spawn(async { settings_save::read(settings_save::exchange) });
        cx.spawn(async move |view, cx| {
            let config = task.await;
            let _ = view.update(cx, |this, cx| {
                this.loading = false;
                #[cfg(target_os = "macos")]
                settings_log(
                    LogComponent::Settings,
                    if config.is_ok() {
                        LogEvent::Loaded
                    } else {
                        LogEvent::LoadFailed
                    },
                );
                this.status = if config.is_ok() {
                    String::new()
                } else {
                    "設定を取得できませんでした。エンジンの接続を確認してください。".into()
                };
                this.replace_settings(config.ok());
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn replace_settings(&mut self, current: Option<(Config, crate::Stores)>) {
        self.settings_loaded = false;
        if let Some((config, stores)) = current {
            self.settings_loaded = stores.settings != StoreState::Unreadable;
            self.config = config;
            self.stores = stores;
        }
    }
    fn update(&mut self, change: impl FnOnce(&mut Config), cx: &mut Context<Self>) {
        if !self.ready() || self.learning_editor.is_some() {
            return;
        }
        let mut next = self.config.clone();
        change(&mut next);
        self.save_settings(Edit::Settings(next), cx);
    }
    fn save_settings(&mut self, edit: Edit, cx: &mut Context<Self>) {
        let before = self.config.clone();
        self.loading = true;
        let epoch = matches!(edit, Edit::Exclusions(_)).then_some(self.learning_epoch);
        self.learning_busy = epoch.is_some();
        self.status = "設定を保存しています。".into();
        let task = cx.background_spawn(async move { edit.save(&before, settings_save::exchange) });
        cx.spawn(async move |view, cx| {
            let outcome = task.await;
            let _ = view.update(cx, |this, cx| {
                this.loading = false;
                if let Some(epoch) = epoch {
                    this.finish_learning_apps(epoch, matches!(outcome, Outcome::Rejected), cx);
                }
                this.apply_save(outcome);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn apply_save(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Saved(config, reach) => {
                // The file is saved in every case. The input settings can
                // reach the conversion worker later than that.
                self.status = match reach {
                    crate::Reach::Deferred => {
                        "保存しました。変換エンジンの設定は、未確定の入力が終わると反映されます。"
                    }
                    crate::Reach::Failed => {
                        "保存しました。変換エンジンに反映できなかったため、変換の準備をやり直しています。"
                    }
                    crate::Reach::Unconfirmed => {
                        "保存しました。変換エンジンへの反映は確認できていません。"
                    }
                    crate::Reach::Applied if config.learning != self.config.learning => {
                        "保存しました。学習設定の変更後は入力ソースを切り替えてください。"
                    }
                    crate::Reach::Applied => "保存しました。",
                }
                .into();
                self.config = config;
            }
            Outcome::Rejected => {
                self.status = "保存できませんでした。エンジンの接続を確認してください。".into();
            }
            Outcome::ReadBack(current, notice) => {
                self.replace_settings(current);
                self.status = notice.into();
            }
        }
    }
    fn clear_mozc(&mut self) {
        let Some(action) = self.pending_clear.take() else {
            return;
        };
        self.status = match crate::manage(Manage {
            action: action as i32,
            ..Default::default()
        }) {
            Ok(value) if value["cleared"] == true => {
                "Mozc の学習を消去しました。Kanade の訂正記録は保持しています。"
            }
            Ok(value) if value["reason"] == "composition_in_progress" => {
                "未確定入力を終えてから、もう一度消去してください。"
            }
            _ => "消去を確認できませんでした。エンジンの接続を確認してください。",
        }
        .into();
    }
}
const PAGE: u32 = 0xf6f7fa;
const CARD: u32 = 0xffffff;
const INK: u32 = 0x202938;
const MUTED: u32 = 0x657080;
const ACCENT: u32 = 0x355d9a;
const DANGER: u32 = 0xa43a46;
const LINE: u32 = 0xd9dde5;
const HOVER: u32 = 0xeef1f6;
fn app_heading(title: &'static str, window: &Window) -> gpui::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_3()
        .child(
            gpui::img(icon::for_scale(window.scale_factor()))
                .size(px(icon::POINTS))
                .flex_none(),
        )
        .child(
            div()
                .text_2xl()
                .font_weight(gpui::FontWeight::BOLD)
                .child(title),
        )
}
fn button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    aria: &'static str,
) -> control::Control {
    let id = id.into();
    control::Control::new(id.clone(), div().id(id))
        .role(gpui::Role::Button)
        .aria_label(aria)
        .flex_none()
        .px_3()
        .py_1()
        .rounded_md()
        .bg(rgb(CARD))
        .border_1()
        .border_color(rgb(LINE))
        .cursor_pointer()
        .hover(|style| style.bg(rgb(HOVER)))
        .child(label.into())
}
fn radio_button(
    id: impl Into<gpui::SharedString>,
    label: &'static str,
    name: impl Into<gpui::SharedString>,
    chosen: bool,
) -> control::Control {
    let name = name.into();
    let button = id.into();
    control::Control::new(button.clone(), div().id(button))
        .role(gpui::Role::RadioButton)
        .aria_label(format!("{label}：{name}"))
        .aria_toggled(if chosen {
            gpui::Toggled::True
        } else {
            gpui::Toggled::False
        })
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .px_3()
        .py_1()
        .rounded_md()
        .bg(rgb(CARD))
        .border_1()
        .border_color(rgb(LINE))
        .cursor_pointer()
        .hover(|style| style.bg(rgb(HOVER)))
        // The mark and the border keep showing the choice while
        // the focus colours the button.
        .when(chosen, |button| {
            button
                .bg(rgb(HOVER))
                .text_color(rgb(ACCENT))
                .border_color(rgb(ACCENT))
        })
        .child(
            div()
                .flex_none()
                .size(px(10.0))
                .rounded_full()
                .border_1()
                .border_color(rgb(if chosen { ACCENT } else { MUTED }))
                .when(chosen, |mark| mark.bg(rgb(ACCENT))),
        )
        .child(name)
}
fn radio_group(id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(gpui::Role::RadioGroup)
        .aria_label(label)
        .flex()
        .flex_wrap()
        .gap_2()
}
fn section(title: &'static str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_sm().text_color(rgb(MUTED)).child(title))
}
fn card() -> gpui::Div {
    div()
        .rounded_lg()
        .bg(rgb(CARD))
        .border_1()
        .border_color(rgb(LINE))
        .flex()
        .flex_col()
}
fn separator() -> gpui::Div {
    div().h(px(1.0)).bg(rgb(LINE))
}
fn caption(label: &'static str, detail: impl Into<gpui::SharedString>) -> gpui::Div {
    div()
        .flex()
        .flex_1()
        .min_w_0()
        .flex_col()
        .gap_1()
        .child(label)
        .child(div().text_sm().text_color(rgb(MUTED)).child(detail.into()))
}
/// One end of a numeric setting: element ID, accessible label and the change.
type SettingStep = (&'static str, &'static str, fn(&mut Config));
/// A setting with a few values, of which exactly one holds.
struct Choice<T> {
    id: &'static str,
    label: &'static str,
    detail: &'static str,
    /// What each value is called on screen, in the order shown.
    options: Vec<(gpui::SharedString, T)>,
    current: T,
    change: fn(&mut Config, T),
}
impl Settings {
    /// Whether the settings can be changed now. Not while the engine cannot
    /// read its settings file, which it then never writes.
    fn ready(&self) -> bool {
        self.settings_loaded
            && !self.loading
            && !self.learning_busy
            && self.stores.settings != StoreState::Unreadable
    }
    /// Why the engine runs without its settings or its learning store, and
    /// what brings them back. Shown until a refresh finds them readable.
    fn store_notice(&self) -> Option<gpui::Div> {
        let settings = self.stores.settings == StoreState::Unreadable;
        let learning = self.stores.learning == StoreState::Unreadable;
        if !settings && !learning {
            return None;
        }
        // The engine names the file it opened; this application may run with
        // another data directory.
        let file = |named: &str, name: &str| {
            if named.is_empty() {
                name.to_string()
            } else {
                named.to_string()
            }
        };
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .bg(rgb(0xffecee))
                .when(settings, |notice| {
                    notice.child(format!(
                        "設定ファイル（{}）を読めないため、学習や Tsumugi などの機能を止めています。このファイルは書き換えません。直すか削除してから「更新」を押すと、読み直します。",
                        file(&self.stores.settings_file, "settings.toml")
                    ))
                })
                .when(learning, |notice| {
                    notice.child(format!(
                        "学習の記録（{}）を読めないため、Kanade の学習を止めています。このファイルは書き換えません。直すか削除してから{}し直すと、読み直します。",
                        file(&self.stores.learning_file, "learning.json"),
                        if cfg!(windows) { "サインイン" } else { "ログイン" }
                    ))
                }),
        )
    }
    fn toggle(
        &self,
        id: &'static str,
        label: &'static str,
        detail: impl Into<gpui::SharedString>,
        on: bool,
        change: fn(&mut Config),
        cx: &mut Context<Self>,
    ) -> control::Control {
        // Defaults are shown until the engine answers; do not present them as
        // the saved state.
        let (state, active) = if !self.settings_loaded {
            ("未取得", false)
        } else if on {
            ("オン", true)
        } else {
            ("オフ", false)
        };
        let editable = self.ready() && self.learning_editor.is_none();
        control::Control::new(id, div().id(id))
            .role(gpui::Role::Switch)
            .aria_label(label)
            .aria_toggled(if active {
                gpui::Toggled::True
            } else {
                gpui::Toggled::False
            })
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .p_3()
            .cursor_pointer()
            .hover(|style| style.bg(rgb(HOVER)))
            .when(!editable, |row| row.opacity(0.5))
            .inactive(!editable)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.update(change, cx);
            }))
            .child(caption(label, detail))
            .child(
                div()
                    .flex_none()
                    .px_3()
                    .py_1()
                    .rounded_full()
                    .text_sm()
                    .when(active, |pill| pill.bg(rgb(ACCENT)).text_color(rgb(CARD)))
                    .when(!active, |pill| pill.bg(rgb(HOVER)).text_color(rgb(MUTED)))
                    .child(state),
            )
    }
    /// A group of radio buttons for a setting with a few values. Each
    /// button is a tab stop and is chosen with Enter or Space, like the
    /// buttons and switches beside it, and reports whether it is the chosen
    /// one. Until the settings are loaded none is shown as chosen.
    fn choice<T: Copy + PartialEq + 'static>(
        &self,
        choice: Choice<T>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let Choice {
            id,
            label,
            detail,
            options,
            current,
            change,
        } = choice;
        let ready = self.ready();
        let loaded = self.settings_loaded;
        let buttons = options
            .into_iter()
            .enumerate()
            .map(|(index, (name, value))| {
                let chosen = loaded && value == current;
                radio_button(format!("{id}-{index}"), label, name, chosen)
                    .inactive(!ready)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update(|config| change(config, value), cx);
                    }))
            });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .when(!ready, |row| row.opacity(0.5))
            .child(caption(label, detail))
            .child(radio_group(id, label).children(buttons))
    }
    fn stepper(
        &self,
        label: &'static str,
        detail: &'static str,
        value: String,
        smaller: SettingStep,
        larger: SettingStep,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .p_3()
            .when(!self.ready(), |row| row.opacity(0.5))
            .child(caption(label, detail))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .child(
                        button(smaller.0, "−", smaller.1)
                            .inactive(!self.ready())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.update(smaller.2, cx);
                            })),
                    )
                    .child(
                        div()
                            .w(px(44.0))
                            .text_center()
                            .child(if self.settings_loaded {
                                value
                            } else {
                                "—".into()
                            }),
                    )
                    .child(
                        button(larger.0, "＋", larger.1)
                            .inactive(!self.ready())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.update(larger.2, cx);
                            })),
                    ),
            )
    }
    fn mozc_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        section("Mozc の学習")
            .child(
                div().flex().gap_2().children(
                    [
                        (
                            "clear-conversion",
                            "Mozc の変換学習を消去…",
                            Action::ClearMozcConversion,
                        ),
                        (
                            "clear-prediction",
                            "Mozc の予測学習を消去…",
                            Action::ClearMozcPrediction,
                        ),
                    ]
                    .into_iter()
                    .map(|(id, label, action)| {
                        button(id, label, label).on_click(cx.listener(move |this, _, _, cx| {
                            this.pending_clear = Some(action);
                            this.status.clear();
                            cx.notify();
                        }))
                    }),
                ),
            )
            .children(self.pending_clear.map(|action| {
                let scope = if action == Action::ClearMozcConversion {
                    "変換"
                } else {
                    "予測"
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0xffecee))
                    .child(format!(
                        "Mozc の{scope}学習を消去します。この操作は取り消せません。"
                    ))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                button(
                                    "confirm-clear",
                                    "消去する",
                                    "選択した Mozc の学習を消去する",
                                )
                                .text_color(rgb(DANGER))
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.clear_mozc();
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                button("cancel-clear", "キャンセル", "学習の消去をキャンセルする")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pending_clear = None;
                                        cx.notify();
                                    })),
                            ),
                    )
            }))
    }
}
impl Settings {
    fn select_page(&mut self, page: SettingsPage, cx: &mut Context<Self>) {
        if self.page == page
            || self.learning_editor.is_some()
            || (self.page == SettingsPage::Dictionary && !self.leave_dictionary(page, cx))
        {
            return;
        }
        self.page = page;
        #[cfg(windows)]
        self.refresh_default_input(cx);
        if self.settings_loaded {
            self.status.clear();
        }
        self.pending_clear = None;
        self.model_remove_confirm = false;
        self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        match page {
            SettingsPage::Dictionary => self.reload_dictionary(cx),
            SettingsPage::Records => self.reload_records(cx),
            SettingsPage::Conversion => self.monitor_models(cx),
            _ => {}
        }
        cx.notify();
    }

    fn navigation(&self, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            .items_center()
            .children(SettingsPage::ALL.into_iter().map(|page| {
                let label = page.label();
                button(label, label, label)
                    .role(gpui::Role::Tab)
                    .aria_selected(page == self.page)
                    .inactive(page != self.page && self.learning_editor.is_some())
                    .when(page == self.page, |item| {
                        item.bg(rgb(HOVER))
                            .text_color(rgb(ACCENT))
                            .border_color(rgb(ACCENT))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.select_page(page, cx)))
            }))
    }

    fn conversion_page(&self, cx: &mut Context<Self>) -> gpui::Div {
        let page = div().flex().flex_col().gap_4();
        #[cfg(windows)]
        let page = page.child(self.default_input_section(cx));
        page.child(self.model_section(cx))
            .children(self.live_section(cx))
            .child(self.characters_section(cx))
            .children(self.suggestions_section(cx))
            .child(
                section("追加候補").child(
                    card()
                        .child(self.toggle(
                            "calculated-dates",
                            "日付の候補",
                            "「こんげつまつ」などの読みに、計算した日付の候補を追加します。",
                            self.config.calculated_dates,
                            |c| c.calculated_dates = !c.calculated_dates,
                            cx,
                        ))
                        .child(separator())
                        .child(self.toggle(
                            "emoji-dictionary",
                            "絵文字の候補",
                            "読みに一致する絵文字の候補を追加します。",
                            self.config.emoji_dictionary,
                            |c| c.emoji_dictionary = !c.emoji_dictionary,
                            cx,
                        )),
                ),
            )
            .children(self.model_management(cx))
    }

    fn live_section(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        // Older engines included the reserved live_conversion flag but
        // rejected enabling it. The timing controls identify support.
        if !self.stores.supports_setting("live_delay_ms")
            || !self.stores.supports_setting("live_min_chars")
        {
            return None;
        }
        Some(section("ライブ変換").child(
            card()
                .child(self.toggle(
                    "live-conversion",
                    "入力を止めたら変換",
                    "ひらがなを漢字かな交じりで仮表示します。Enter で確定、Esc で読みへ戻り、Space で候補を選べます。学習しない入力欄では動作しません。",
                    self.config.live_conversion,
                    |c| c.live_conversion = !c.live_conversion,
                    cx,
                ))
                .when(self.config.live_conversion, |card| {
                    card.child(separator())
                        .child(self.stepper(
                            "変換までの待ち時間（ミリ秒）",
                            "入力中に表示が切り替わるときは、待ち時間を長くしてください。",
                            self.config.live_delay_ms.to_string(),
                            ("live-faster", "待ち時間を短くする", |c| {
                                c.live_delay_ms = c.live_delay_ms.saturating_sub(50).max(100)
                            }),
                            ("live-slower", "待ち時間を長くする", |c| {
                                c.live_delay_ms = (c.live_delay_ms + 50).min(1000)
                            }),
                            cx,
                        ))
                        .child(separator())
                        .child(self.stepper(
                            "変換を始める文字数",
                            "読みがこの長さに達すると、入力を止めたときに変換します。",
                            self.config.live_min_chars.to_string(),
                            ("live-shorter", "開始文字数を減らす", |c| {
                                c.live_min_chars = c.live_min_chars.saturating_sub(1).max(2)
                            }),
                            ("live-longer", "開始文字数を増やす", |c| {
                                c.live_min_chars = (c.live_min_chars + 1).min(10)
                            }),
                            cx,
                        ))
                }),
        ))
    }

    /// What the keys for a space, punctuation and symbols type. The
    /// choices of punctuation and symbols are named by the characters
    /// themselves.
    fn characters_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        use kanade_mozc::{
            NumpadCharacterForm, PunctuationMethod, SpaceCharacterForm, SymbolMethod,
        };
        fn typed<const N: usize>(marks: [char; N]) -> gpui::SharedString {
            marks.iter().collect::<String>().into()
        }
        let [comma, period] = self.config.punctuation_method.marks();
        section("入力文字").child(
            card()
                .when(self.stores.supports_setting("space_character_form"), |card| {
                    card.child(self.choice(
                        Choice {
                            id: "space-character-form",
                            label: "スペースの入力",
                            detail: "未確定の文字がないときに Space キーで入力する空白です。「入力モードに従う」は、ひらがな入力では全角です。読みの入力中は、どれを選んでも Space キーで変換します。",
                            options: vec![
                                ("入力モードに従う".into(), SpaceCharacterForm::InputMode),
                                ("常に全角".into(), SpaceCharacterForm::FullWidth),
                                ("常に半角".into(), SpaceCharacterForm::HalfWidth),
                            ],
                            current: self.config.space_character_form,
                            change: |config, form| config.space_character_form = form,
                        },
                        cx,
                    ))
                    .child(separator())
                })
                .when(self.stores.supports_setting("numpad_character_form"), |card| {
                    card.child(self.choice(
                        Choice {
                            id: "numpad-character-form",
                            label: "テンキーの入力",
                            detail: "テンキーの数字と演算記号に適用します。「半角」は変換前の文字として入力し、「直接入力」はその場で確定します。",
                            options: vec![
                                ("従来の動作".into(), NumpadCharacterForm::PlatformDefault),
                                ("入力モードに従う".into(), NumpadCharacterForm::InputMode),
                                ("全角".into(), NumpadCharacterForm::FullWidth),
                                ("半角".into(), NumpadCharacterForm::HalfWidth),
                                ("直接入力".into(), NumpadCharacterForm::DirectInput),
                            ],
                            current: self.config.numpad_character_form,
                            change: |config, form| config.numpad_character_form = form,
                        },
                        cx,
                    ))
                    .child(separator())
                })
                .when(self.stores.supports_setting("punctuation_method"), |card| {
                    card.child(self.choice(
                        Choice {
                            id: "punctuation-method",
                            label: "句読点",
                            detail: "「,」と「.」のキーで入力する文字です。",
                            options: PunctuationMethod::ALL
                                .map(|method| (typed(method.marks()), method))
                                .into(),
                            current: self.config.punctuation_method,
                            change: |config, method| config.punctuation_method = method,
                        },
                        cx,
                    ))
                    .child(separator())
                })
                .when(self.stores.supports_setting("symbol_method"), |card| {
                    card.child(self.choice(
                        Choice {
                            id: "symbol-method",
                            label: "記号",
                            detail: "「[」「]」「/」のキーで入力する文字です。",
                            options: SymbolMethod::ALL
                                .map(|method| (typed(method.marks()), method))
                                .into(),
                            current: self.config.symbol_method,
                            change: |config, method| config.symbol_method = method,
                        },
                        cx,
                    ))
                    .child(separator())
                })
                .child(self.toggle(
                    "punctuation-commit",
                    "句読点で確定",
                    format!(
                        "変換前の読みに「{period}」「{comma}」「？」「！」を続けて入力すると、そのまま確定します。"
                    ),
                    self.config.punctuation_commit,
                    |c| c.punctuation_commit = !c.punctuation_commit,
                    cx,
                )),
        )
    }

    fn suggestions_section(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let history = self.stores.supports_setting("use_history_suggest");
        let dictionary = self.stores.supports_setting("use_dictionary_suggest");
        let size = self.stores.supports_setting("suggestions_size");
        if !(history || dictionary || size) {
            return None;
        }
        Some(section("入力中のサジェスト").child(
            card()
                .when(history, |card| card.child(self.toggle(
                    "history-suggest",
                    "入力履歴から候補を表示",
                    "オフにすると、Mozc は予測履歴の登録と候補への表示を止めます。オンに戻すと、以前の履歴も候補に使います。",
                    self.config.use_history_suggest,
                    |c| c.use_history_suggest = !c.use_history_suggest,
                    cx,
                )))
                .when(history && dictionary, |card| card.child(separator()))
                .when(dictionary, |card| card.child(self.toggle(
                    "dictionary-suggest",
                    "システム辞書から候補を表示",
                    "読みを入力している間、Mozc の辞書から候補を表示します。",
                    self.config.use_dictionary_suggest,
                    |c| c.use_dictionary_suggest = !c.use_dictionary_suggest,
                    cx,
                )))
                .when(size && (history || dictionary), |card| card.child(separator()))
                .when(size, |card| card.child(self.stepper(
                    "サジェストの候補数",
                    "変換前に表示する候補の上限を 1〜9 件から選べます。",
                    self.config.suggestions_size.to_string(),
                    ("fewer-suggestions", "サジェストの候補数を減らす", |c| {
                        c.suggestions_size = c.suggestions_size.saturating_sub(1).max(1)
                    }),
                    ("more-suggestions", "サジェストの候補数を増やす", |c| {
                        c.suggestions_size = (c.suggestions_size + 1).min(9)
                    }),
                    cx,
                ))),
        ))
    }

    fn appearance_page(&self, cx: &mut Context<Self>) -> gpui::Div {
        section("変換候補ウインドウ").child(
            card()
                .child(self.stepper(
                    "文字サイズ",
                    "12〜40 の範囲で変更できます。",
                    self.config.font_size.to_string(),
                    ("smaller", "候補の文字を小さくする", |c| {
                        c.font_size = (c.font_size - 1.0).max(12.0)
                    }),
                    ("larger", "候補の文字を大きくする", |c| {
                        c.font_size = (c.font_size + 1.0).min(40.0)
                    }),
                    cx,
                ))
                .child(separator())
                .child(self.stepper(
                    "1 ページの候補数",
                    "数字キーで選べる候補の数です。1〜9 の範囲で変更できます。",
                    self.config.page_size.to_string(),
                    (
                        "fewer-candidates",
                        "1 ページの候補を減らす",
                        |c| c.page_size = c.page_size.saturating_sub(1).max(1),
                    ),
                    ("more-candidates", "1 ページの候補を増やす", |c| {
                        c.page_size = (c.page_size + 1).min(9)
                    }),
                    cx,
                )),
        )
    }

    fn learning_page(&self, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(card().child(self.toggle(
                "learning",
                "候補・訂正学習",
                "選んで確定した候補と、確定後の訂正を記録し、次の候補順に反映します。",
                self.config.learning,
                |c| c.learning = !c.learning,
                cx,
            )))
            .child(self.learning_section(cx))
            .child(self.mozc_section(cx))
    }
}
impl Render for Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.page {
            SettingsPage::Conversion => self.conversion_page(cx),
            SettingsPage::Appearance => self.appearance_page(cx),
            SettingsPage::Dictionary => self.dictionary_list(cx),
            SettingsPage::Learning => self.learning_page(cx),
            SettingsPage::Records => self.records_list(cx),
        };
        let (toolbar, scroll) = match self.page {
            SettingsPage::Dictionary => (
                Some(self.dictionary_toolbar(cx)),
                self.dictionary.scroll.clone(),
            ),
            SettingsPage::Records => (Some(self.records_toolbar(cx)), self.scroll.clone()),
            _ => (None, self.scroll.clone()),
        };
        div()
            .size_full()
            .track_focus(&self.navigation_focus)
            .bg(rgb(PAGE))
            .text_color(rgb(INK))
            .font_family(if cfg!(target_os = "macos") {
                "Hiragino Sans"
            } else {
                "Yu Gothic UI"
            })
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .px_6()
                    .pt_5()
                    .pb_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(app_heading("Kanade の設定", window))
                            .when(
                                !self.loading
                                    && (!self.settings_loaded
                                        || self.stores.settings == StoreState::Unreadable),
                                |row| {
                                    row.child(
                                        button("refresh-settings", "更新", "設定を読み直す")
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.refresh(cx)),
                                            ),
                                    )
                                },
                            ),
                    )
                    .child(self.navigation(cx))
                    .when(!self.status.is_empty(), |header| {
                        header.child(
                            div()
                                .text_sm()
                                .text_color(rgb(MUTED))
                                .child(self.status.clone()),
                        )
                    })
                    .when_some(self.store_notice(), |header, notice| header.child(notice))
                    .when_some(self.learning_close_notice(cx), |header, notice| {
                        header.child(notice)
                    }),
            )
            .children(toolbar)
            .child(
                div()
                    .id("settings-body")
                    .track_scroll(&scroll)
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .px_6()
                    .pb_6()
                    .child(control::scroll_begin())
                    .child(body.flex_none())
                    .child(control::scroll_end(scroll)),
            )
    }
}
pub fn run() -> Result<()> {
    #[cfg(target_os = "macos")]
    settings_log(LogComponent::Settings, LogEvent::Started);
    let application = gpui_platform::application().with_quit_mode(QuitMode::LastWindowClosed);
    // macOS では下の Apple イベント処理が先に再表示要求を受け取る。
    // GPUI に届いた要求も同じ処理に渡す。
    application.on_reopen(|cx| {
        #[cfg(target_os = "macos")]
        settings_log(LogComponent::Settings, LogEvent::Reopened);
        show_settings(cx);
    });
    application.run(|cx| {
        text_field::init(cx);
        control::init(cx);
        #[cfg(target_os = "macos")]
        {
            install_commands(cx);
            // GPUI だけでは別の操作スペースやディスプレイにある画面の再表示を検知できない。
            let reopen = cx.to_async();
            macos::on_reopen(move || {
                // GPUI の更新中に届くことがあるため、更新後に処理する。
                reopen
                    .spawn(async move |cx| {
                        cx.update(|cx| {
                            settings_log(LogComponent::Settings, LogEvent::Reopened);
                            show_settings(cx);
                        });
                    })
                    .detach();
            });
        }
        show_settings(cx);
    });
    Ok(())
}
struct OpeningSettings;
impl gpui::Global for OpeningSettings {}

/// 起動時と再表示時で同じ設定ウィンドウを使う。
fn show_settings(cx: &mut App) {
    // 作成タスクが完了するまで windows() に現れない間も、再表示で二重に開かない。
    if cx.has_global::<OpeningSettings>() {
        return;
    }
    if let Some(window) = cx.windows().first().copied() {
        activate_settings(window, cx);
    } else {
        cx.set_global(OpeningSettings);
        // ポインターのあるディスプレイに開く。
        #[cfg(target_os = "macos")]
        let display = macos::pointer_display().map(|id| gpui::DisplayId::new(id.into()));
        #[cfg(not(target_os = "macos"))]
        let display = None;
        let bounds = Bounds::centered(display, WINDOW_SIZE, cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                display_id: display,
                window_min_size: Some(WINDOW_MIN_SIZE),
                titlebar: Some(TitlebarOptions {
                    title: Some(concat!("Kanade の設定 v", env!("CARGO_PKG_VERSION")).into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                cx.new(|cx| {
                    let view = cx.weak_entity();
                    window.on_window_should_close(cx, move |_, cx| {
                        view.update(cx, |this: &mut Settings, cx| {
                            this.confirm_settings_close(cx)
                        })
                        .unwrap_or(true)
                    });
                    cx.observe_window_activation(window, |this: &mut Settings, window, cx| {
                        let active = window.is_window_active();
                        #[cfg(target_os = "macos")]
                        settings_log(
                            LogComponent::Settings,
                            if active {
                                LogEvent::WindowActivated
                            } else {
                                LogEvent::WindowDeactivated
                            },
                        );
                        if active {
                            #[cfg(windows)]
                            this.refresh_default_input(cx);
                            if this.page == SettingsPage::Conversion {
                                this.monitor_models(cx);
                            }
                        }
                    })
                    .detach();
                    let mut state = Settings::new(cx);
                    #[cfg(windows)]
                    state.refresh_default_input(cx);
                    window.focus(&state.navigation_focus, cx);
                    state.refresh(cx);
                    state.monitor_models(cx);
                    state
                })
            },
        );
        cx.spawn(async move |cx| {
            let result = opened.await;
            cx.update(|cx| {
                cx.remove_global::<OpeningSettings>();
                match result {
                    Ok(window) => activate_settings(window.into(), cx),
                    Err(_) => {
                        #[cfg(target_os = "macos")]
                        settings_log(LogComponent::Settings, LogEvent::WindowFailed);
                        eprintln!("kanade-ui: settings window could not open");
                        cx.quit();
                    }
                }
            });
        })
        .detach();
    }
}

fn activate_settings(window: gpui::AnyWindowHandle, cx: &mut App) {
    cx.activate(true);
    #[cfg(target_os = "macos")]
    {
        settings_log(LogComponent::Settings, LogEvent::WindowRequested);
        present(window, cx);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = window.update(cx, |_, window, _| window.activate_window());
}
/// 復元と位置調整をして前面に出し、表示状態を定義済みのイベントだけで記録する。
#[cfg(target_os = "macos")]
fn present(window: gpui::AnyWindowHandle, cx: &mut App) {
    cx.spawn(async move |cx| {
        let Some(native) = window
            .update(cx, |_, window, _| macos::native_window(window))
            .ok()
            .flatten()
        else {
            return;
        };
        // AppKit はウィンドウの変更を GPUI に同期通知するため、更新を抜けてから呼ぶ。
        let presented = macos::present(&native);
        if presented.restored {
            settings_log(LogComponent::Settings, LogEvent::WindowRestored);
        }
        if presented.relocated {
            settings_log(LogComponent::Settings, LogEvent::WindowRelocated);
        }
        // 表示順が反映されてから、遮蔽の有無と操作スペースを確認する。
        cx.background_executor()
            .timer(std::time::Duration::from_millis(600))
            .await;
        if window.update(cx, |_, _, _| ()).is_err() {
            return;
        }
        settings_log(
            LogComponent::Settings,
            match macos::visibility(&native) {
                macos::Visibility::Visible => LogEvent::WindowVisible,
                macos::Visibility::Occluded => LogEvent::WindowOccluded,
                macos::Visibility::OffSpace => LogEvent::WindowOffSpace,
            },
        );
    })
    .detach();
}
#[cfg(target_os = "macos")]
gpui::actions!(kanade_settings, [CloseWindow, MinimizeWindow, Quit]);
/// Standard window commands. Without an application menu, a GPUI application
/// has no Close, Minimize or Quit shortcut.
#[cfg(target_os = "macos")]
fn install_commands(cx: &mut App) {
    use gpui::{KeyBinding, Menu, MenuItem};
    cx.on_action(|_: &Quit, cx| {
        // Actions run inside the focused window's update. Read its root only
        // after that update ends, or the nested update would fail.
        cx.defer(|cx| request_settings_close(true, cx));
    });
    cx.on_action(|_: &CloseWindow, cx| {
        cx.defer(|cx| request_settings_close(false, cx));
    });
    cx.on_action(|_: &MinimizeWindow, cx| {
        if let Some(window) = cx.windows().first().copied() {
            let _ = window.update(cx, |_, window, _| window.minimize_window());
        }
    });
    cx.bind_keys([
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", MinimizeWindow, None),
        KeyBinding::new("cmd-q", Quit, None),
    ]);
    cx.set_menus([
        Menu::new("Kanade の設定").items([MenuItem::action("Kanade の設定を終了", Quit)]),
        Menu::new("ウインドウ").items([
            MenuItem::action("閉じる", CloseWindow),
            MenuItem::action("しまう", MinimizeWindow),
        ]),
    ]);
}
#[cfg(target_os = "macos")]
fn request_settings_close(quit: bool, cx: &mut App) {
    let Some(window) = cx.windows().first().copied() else {
        if quit {
            cx.quit();
        }
        return;
    };
    let allowed = window.downcast::<Settings>().is_none_or(|settings| {
        settings
            .update(cx, |this, _, cx| this.confirm_settings_close(cx))
            .unwrap_or(false)
    });
    if allowed {
        if quit {
            cx.quit();
        } else {
            let _ = window.update(cx, |_, window, _| window.remove_window());
        }
    }
}
struct Review {
    findings: Vec<crate::writing::Finding>,
}
impl Render for Review {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .font_family(if cfg!(target_os = "macos") {
                "Hiragino Sans"
            } else {
                "Yu Gothic UI"
            })
            .id("writing-review")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .p_6()
            .gap_4()
            .bg(rgb(0xf6f7fa))
            .text_color(rgb(0x202938))
            .child(div().text_2xl().child("文章の確認"))
            .child("指摘は変換や訂正学習に反映しません。元の文書で修正してください。")
            .child(format!("{} 件の指摘", self.findings.len()))
            .children(self.findings.iter().map(|f| {
                div()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(0xffffff))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(format!(
                        "{}  文字位置 {}〜{}",
                        f.rule, f.start_utf16, f.end_utf16
                    ))
                    .child(f.message.clone())
                    .child(f.hint.clone().unwrap_or_default())
            }))
    }
}
pub fn review_window(findings: Vec<crate::writing::Finding>) -> Result<()> {
    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            let opened = cx.open_window(WindowOptions::default(), move |_, cx| {
                cx.new(|_| Review { findings })
            });
            cx.spawn(async move |cx| {
                let result = opened.await;
                cx.update(|cx| match result {
                    Ok(_) => cx.activate(true),
                    Err(_) => cx.quit(),
                });
            })
            .detach();
        });
    Ok(())
}
