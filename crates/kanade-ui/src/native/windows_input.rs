mod keyboard;

use super::*;
use std::{
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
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

/// How long the program that changes the default may take. On a slow computer
/// Windows PowerShell and its International module take seconds to load.
const DEFAULT_INPUT_LIMIT: Duration = Duration::from_secs(30);

/// Runs the International module to set the override and to check it. Only a
/// press of the button starts it. A test build does not have it: it would
/// change the default of whoever runs the tests.
#[cfg(not(test))]
fn default_input_program() -> Option<Command> {
    let executable = PathBuf::from(std::env::var_os("SystemRoot")?)
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let script = include_str!("default_input.ps1");
    let command = format!("& {{ {script}\n}} '{KANADE_TIP}'");
    let mut program = Command::new(executable);
    program.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &command,
    ]);
    Some(program)
}
#[cfg(test)]
use tests::default_input_program;

fn set_default_input() -> Option<i32> {
    finish(start(default_input_program()?)?, DEFAULT_INPUT_LIMIT)
}

fn start(mut program: Command) -> Option<Child> {
    program
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// The exit code of the program, or none if it has not ended by `limit`. It is
/// stopped then, and only then. Closing the settings leaves it to complete the
/// change that the user asked for.
fn finish(mut program: Child, limit: Duration) -> Option<i32> {
    if let Some(status) = ended(&mut program, limit) {
        return status.code();
    }
    let _ = program.kill();
    // Windows may not be able to end it at once. That must not take the place
    // of the wait that was given up.
    ended(&mut program, Duration::from_secs(5));
    None
}

fn ended(program: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let started = Instant::now();
    loop {
        match program.try_wait() {
            Ok(None) if started.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(status) => return status,
            Err(_) => return None,
        }
    }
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
    use std::{cell::RefCell, fs::File};
    use windows::Win32::Foundation::ERROR_ACCESS_DENIED;

    const STAND_IN: &str = "KANADE_TEST_DEFAULT_INPUT";
    const CLOSED: &str = "KANADE_TEST_CLOSED_SETTINGS";
    /// Long enough for a computer that is busy with other work.
    const PATIENCE: Duration = Duration::from_secs(60);

    thread_local! {
        static PROGRAM: RefCell<Option<Command>> = const { RefCell::new(None) };
    }
    /// What a test starts in the place of Windows PowerShell, and nothing if
    /// the test has not named a program.
    pub(super) fn default_input_program() -> Option<Command> {
        PROGRAM.take()
    }

    /// Not a test of its own. The tests below start this executable again to
    /// run only this function. It changes nothing: it holds a lock for as
    /// long as it runs and ends with the exit code that it is told. Left
    /// alone it ends as well, after any test has lost its patience.
    #[test]
    fn stand_in() {
        let Some(folder) = std::env::var_os(STAND_IN).map(PathBuf::from) else {
            return;
        };
        let running = File::create(folder.join("running")).unwrap();
        running.lock().unwrap();
        std::fs::write(folder.join("started"), "").unwrap();
        let started = Instant::now();
        while started.elapsed() < 2 * PATIENCE {
            let told = std::fs::read_to_string(folder.join("end")).unwrap_or_default();
            if let Ok(code) = told.parse() {
                std::process::exit(code);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The folder through which a test and its stand-in see each other.
    struct StandIn(PathBuf);
    impl StandIn {
        /// Beside this program. Other work on the computer may clear the
        /// shared folder for temporary files while the tests run.
        fn new(name: &str) -> Self {
            let folder = std::env::current_exe()
                .unwrap()
                .with_file_name(format!("{name}-{}", std::process::id()));
            std::fs::create_dir(&folder).unwrap();
            Self(folder)
        }
        fn command(&self) -> Command {
            let mut command = this_test("stand_in");
            command.env(STAND_IN, &self.0);
            command
        }
        /// Starts the stand-in and returns once it runs.
        fn start(&self) -> Child {
            let mut program = start(self.command()).unwrap();
            self.wait(|stand_in| {
                let ended = program.try_wait().unwrap();
                assert!(ended.is_none(), "the stand-in did not run: {ended:?}");
                stand_in.started()
            });
            program
        }
        fn end_with(&self, code: i32) {
            std::fs::write(self.0.join("end"), code.to_string()).unwrap();
        }
        fn started(&self) -> bool {
            self.0.join("started").exists()
        }
        /// Windows gives the lock back when the process ends, in any way.
        fn running(&self) -> bool {
            File::open(self.0.join("running")).is_ok_and(|file| file.try_lock().is_err())
        }
        fn wait(&self, mut until: impl FnMut(&Self) -> bool) {
            let started = Instant::now();
            while !until(self) {
                assert!(started.elapsed() < PATIENCE);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    impl Drop for StandIn {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn this_test(name: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            &format!("native::windows_input::tests::{name}"),
            "--nocapture",
        ]);
        command
    }

    #[test]
    fn a_program_that_does_not_end_is_stopped_at_the_limit() {
        let stand_in = StandIn::new("limit");
        let program = stand_in.start();
        assert!(stand_in.running());
        assert_eq!(finish(program, Duration::from_millis(100)), None);
        stand_in.wait(|stand_in| !stand_in.running());
    }

    #[test]
    fn a_program_that_ends_in_time_gives_its_exit_code() {
        for code in [0, 3] {
            let stand_in = StandIn::new("code");
            stand_in.end_with(code);
            let program = start(stand_in.command()).unwrap();
            assert_eq!(finish(program, PATIENCE), Some(code));
        }
    }

    /// The user has asked for the change, so it is completed even if the
    /// settings are closed before it is.
    #[test]
    fn a_change_goes_on_after_the_settings_are_closed() {
        if let Some(folder) = std::env::var_os(CLOSED) {
            let stand_in = StandIn(folder.into());
            let program = stand_in.start();
            std::thread::spawn(move || finish(program, PATIENCE));
            std::process::exit(0);
        }
        let stand_in = StandIn::new("closed");
        let settings = this_test("a_change_goes_on_after_the_settings_are_closed")
            .env(CLOSED, &stand_in.0)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(settings.success(), "{settings}");
        assert!(stand_in.running());
        stand_in.end_with(0);
        stand_in.wait(|stand_in| !stand_in.running());
    }

    #[cfg(feature = "window-tests")]
    #[gpui::test]
    fn the_button_starts_one_program_and_shows_how_it_ended(cx: &mut gpui::TestAppContext) {
        use super::testing::{click, click_only, open};
        let (settings, cx) = open(cx, SettingsPage::Conversion);
        let state =
            |cx: &mut gpui::VisualTestContext| settings.read_with(cx, |this, _| this.default_input);
        // No stand-in, no program.
        click("default-input-kanade", cx);
        assert_eq!(state(cx), Failed);
        for (code, result) in [(3, Failed), (0, Kanade)] {
            let stand_in = StandIn::new("button");
            stand_in.end_with(code);
            PROGRAM.set(Some(stand_in.command()));
            click_only("default-input-kanade", cx);
            assert_eq!(state(cx), Saving);
            assert!(!stand_in.started(), "the click waited for the program");
            // A second program would find no stand-in and end as a failure.
            click_only("default-input-kanade", cx);
            cx.run_until_parked();
            assert!(stand_in.started());
            assert_eq!(state(cx), result);
        }
    }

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
