mod keyboard;

use super::*;
use std::{
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
};
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR},
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
    },
    core::w,
};

const KANADE_TIP: &str =
    "0411:{6DAFA84E-C56A-42BE-983E-0D18F3DC5B21}{A1C81465-D31B-41D4-B7C4-35641955F560}";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DefaultInput {
    #[default]
    Unknown,
    Other,
    Kanade,
    Saving,
    Failed,
}

impl DefaultInput {
    fn refresh(&mut self, page: SettingsPage, read: impl FnOnce() -> Self) {
        if page == SettingsPage::Conversion && *self != Self::Saving {
            *self = read();
        }
    }

    fn from_registry(status: WIN32_ERROR, data: &[u16]) -> Self {
        match status {
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Self::Other,
            ERROR_SUCCESS => match String::from_utf16(data.strip_suffix(&[0]).unwrap_or(data)) {
                Ok(value) if value.eq_ignore_ascii_case(KANADE_TIP) => Self::Kanade,
                Ok(_) => Self::Other,
                Err(_) => Self::Unknown,
            },
            _ => Self::Unknown,
        }
    }

    fn after_save(code: Option<i32>) -> Self {
        if code == Some(0) {
            Self::Kanade
        } else {
            Self::Failed
        }
    }
}

fn read_default_input() -> DefaultInput {
    // A TIP contains a language ID and two GUIDs. Treat oversized values as a read failure.
    let mut data = [0u16; 256];
    let mut size = std::mem::size_of_val(&data) as u32;
    // SAFETY: size is the byte capacity of the writable UTF-16 buffer.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Control Panel\International\User Profile"),
            w!("InputMethodOverride"),
            RRF_RT_REG_SZ,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return DefaultInput::from_registry(status, &[]);
    }
    if !size.is_multiple_of(2) {
        return DefaultInput::Unknown;
    }
    DefaultInput::from_registry(status, &data[..size as usize / 2])
}

// Only an explicit button press runs the International module to set and verify the override.
fn set_default_input() -> Option<i32> {
    let executable = PathBuf::from(std::env::var_os("SystemRoot")?)
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let script = include_str!("default_input.ps1");
    let command = format!("& {{ {script}\n}} '{KANADE_TIP}'");
    Command::new(executable)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &command,
        ])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?
        .code()
}

impl Settings {
    pub(super) fn refresh_default_input(&mut self, cx: &mut Context<Self>) {
        let previous = self.default_input;
        self.default_input.refresh(self.page, read_default_input);
        if self.default_input != previous {
            cx.notify();
        }
    }

    fn apply_default_input(&mut self, cx: &mut Context<Self>) {
        if self.default_input == DefaultInput::Saving {
            return;
        }
        self.default_input = DefaultInput::Saving;
        let task = cx.background_spawn(async { set_default_input() });
        cx.spawn(async move |view, cx| {
            let code = task.await;
            let _ = view.update(cx, |this, cx| {
                this.default_input = DefaultInput::after_save(code);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn default_input_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        use DefaultInput::*;
        let detail = match self.default_input {
            Unknown => "現在の既定の入力方式を確認できませんでした。",
            Other => "奏を既定にすると、次回のサインインから奏で入力できます。",
            Kanade => "奏が既定の入力方式に設定されています。",
            Saving => "奏を既定の入力方式に設定しています。",
            Failed => {
                "変更を確認できませんでした。Windows の「既定の入力方式の上書き」で奏を選んでください。"
            }
        };
        section("Windows の既定の入力方式").child(
            card().p_3().gap_2().child(detail).child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .when(self.default_input != Kanade, |row| {
                        row.child(
                            button(
                                "default-input-kanade",
                                "奏を既定にする",
                                "奏を既定の入力方式にする",
                            )
                            .inactive(self.default_input == Saving)
                            .on_click(cx.listener(|this, _, _, cx| this.apply_default_input(cx))),
                        )
                    })
                    .child(
                        button(
                            "windows-keyboard-settings",
                            "キーボードの詳細設定を開く",
                            "Windows の「既定の入力方式の上書き」を表示する",
                        )
                        .on_click(|_, _, cx| {
                            cx.open_url("ms-settings:typing");
                            keyboard::show_advanced_settings();
                        }),
                    ),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{DefaultInput::*, *};
    use windows::Win32::Foundation::ERROR_ACCESS_DENIED;

    fn override_value(value: &str) -> DefaultInput {
        let data: Vec<_> = value.encode_utf16().chain([0]).collect();
        DefaultInput::from_registry(ERROR_SUCCESS, &data)
    }

    #[test]
    fn missing_or_empty_override_is_not_an_error() {
        assert_eq!(
            DefaultInput::from_registry(ERROR_FILE_NOT_FOUND, &[]),
            Other
        );
        assert_eq!(
            DefaultInput::from_registry(ERROR_PATH_NOT_FOUND, &[]),
            Other
        );
        assert_eq!(override_value(""), Other);
    }

    #[test]
    fn only_the_kanade_tip_matches_regardless_of_case() {
        assert_eq!(override_value("0409:00000409"), Other);
        assert_eq!(override_value(KANADE_TIP), Kanade);
        assert_eq!(override_value(&KANADE_TIP.to_ascii_lowercase()), Kanade);
    }

    #[test]
    fn a_failed_read_cannot_confirm_an_override() {
        assert_eq!(
            DefaultInput::from_registry(ERROR_ACCESS_DENIED, &[]),
            Unknown
        );
        assert_eq!(
            DefaultInput::from_registry(ERROR_SUCCESS, &[0xd800, 0]),
            Unknown
        );
    }

    #[test]
    fn returning_to_conversion_and_reactivating_reflects_external_changes() {
        let mut input = DefaultInput::default();
        input.refresh(SettingsPage::default(), || Other);
        assert_eq!(input, Other);
        for page in SettingsPage::ALL {
            if page != SettingsPage::Conversion {
                input.refresh(page, || panic!("unexpected registry read on {page:?}"));
            }
        }
        input.refresh(SettingsPage::Conversion, || Kanade);
        assert_eq!(input, Kanade);
        input.refresh(SettingsPage::Conversion, || Other);
        assert_eq!(input, Other);
    }

    #[test]
    fn only_the_setters_verified_success_confirms_a_change() {
        let mut input = Saving;
        input.refresh(SettingsPage::Conversion, || panic!("save in progress"));
        assert_eq!(input, Saving);
        assert_eq!(DefaultInput::after_save(Some(0)), Kanade);
        assert_eq!(DefaultInput::after_save(Some(3)), Failed);
        assert_eq!(DefaultInput::after_save(Some(1)), Failed);
        assert_eq!(DefaultInput::after_save(None), Failed);
    }
}
