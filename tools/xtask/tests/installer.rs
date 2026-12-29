#![cfg(target_os = "macos")]

use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);
static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "kanade-installer-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::create_dir(path.join("methods")).unwrap();
        Self(path)
    }
    fn installer(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kanade-installer"));
        command
            .arg("install-macos")
            .env("HOME", &self.0)
            .env("KANADE_INSTALL_DIR", self.0.join("methods"))
            .env("KANADE_DATA_DIR", self.0.join("data"));
        command
    }
    fn command(&self) -> Command {
        let mut command = self.installer();
        command.arg("--dry-run");
        command
    }
    fn bundle(&self, id: &str) -> PathBuf {
        let path = self.0.join("methods/Kanade.app");
        fs::create_dir_all(path.join("Contents")).unwrap();
        fs::write(path.join("Contents/Info.plist"), format!("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>{id}</string></dict></plist>")).unwrap();
        path
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn invalid_arguments_and_help_never_begin_an_uninstall() {
    let fixture = Fixture::new();
    // The empty methods directory must stay empty, even of a lock file.
    for args in [
        &["--uninstall", "--dryrun"][..],
        &["--uninstall", "--enable"],
        &["--uninstall", "--bundle", "/Applications/Example.app"],
        &["--uninstall", "--preview-pkg"],
        &["--uninstall", "--uninstall"],
        &["--status", "--uninstall"],
        &["--bundle", "--uninstall"],
        &["--bundle", "/Applications/Example.app", "--unexpected"],
        &["--input-source-helper", "{}", "--uninstall"],
    ] {
        let result = fixture.installer().args(args).output().unwrap();
        assert!(!result.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("install-macos"),
            "{args:?}"
        );
    }
    for args in [&["--uninstall", "--help"][..], &["--help"]] {
        let result = fixture.installer().args(args).output().unwrap();
        assert!(result.status.success());
        assert!(String::from_utf8_lossy(&result.stdout).contains("--dry-run"));
    }
    assert_eq!(fs::read_dir(fixture.0.join("methods")).unwrap().count(), 0);
    assert!(!fixture.0.join("Library").exists());
}

#[test]
fn dmg_uninstall_preflight_accepts_the_running_installers_own_payload() {
    let fixture = Fixture::new();
    let payload = fixture.0.join("DMG payload/Kanade.app");
    let executable = payload.join("Contents/MacOS/kanade-installer");
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_kanade-installer"), &executable).unwrap();
    let installed = fixture.bundle("dev.kanade.inputmethod.Kanade");
    let run = |bundle: &std::path::Path, flag: &str| {
        Command::new(&executable)
            .args(["install-macos", "--bundle"])
            .arg(bundle)
            .args(["--uninstall", flag])
            .env("HOME", &fixture.0)
            .env("KANADE_INSTALL_DIR", fixture.0.join("methods"))
            .env("KANADE_DATA_DIR", fixture.0.join("data"))
            .output()
            .unwrap()
    };
    assert!(!run(&installed, "--dry-run").status.success());
    let result = run(&payload, "--dry-run");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("uninstall preflight passed"));
    assert!(installed.is_dir() && executable.is_file());
}

#[test]
fn archive_installer_needs_an_absolute_bundle_path() {
    let fixture = Fixture::new();
    let result = fixture
        .command()
        .args(["--bundle", "relative/Kanade.app"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(!fixture.0.join("methods/Kanade.app").exists());
    assert!(!fixture.0.join("Library/LaunchAgents").exists());
}

#[test]
fn uninstall_preflight_preserves_the_app_and_personal_data() {
    let fixture = Fixture::new();
    let bundle = fixture.bundle("dev.kanade.inputmethod.Kanade");
    fs::create_dir(fixture.0.join("data")).unwrap();
    let data = fixture.0.join("data/settings.toml");
    fs::write(&data, "keep=true\n").unwrap();
    let result = fixture.command().arg("--uninstall").output().unwrap();
    assert!(result.status.success());
    assert!(bundle.join("Contents/Info.plist").is_file());
    assert_eq!(fs::read_to_string(data).unwrap(), "keep=true\n");
    assert!(!fixture.0.join("Library/LaunchAgents").exists());
}

#[test]
fn uninstall_preserves_a_different_application() {
    let fixture = Fixture::new();
    let bundle = fixture.bundle("com.example.Other");
    let metadata = fs::read(bundle.join("Contents/Info.plist")).unwrap();
    let result = fixture.command().arg("--uninstall").output().unwrap();
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("the bundle belongs to a different application")
    );
    assert_eq!(
        fs::read(bundle.join("Contents/Info.plist")).unwrap(),
        metadata
    );
}

#[test]
fn archive_install_refuses_a_different_application_before_replacement() {
    let fixture = Fixture::new();
    let bundle = fixture.bundle("com.example.Other");
    let metadata = fs::read(bundle.join("Contents/Info.plist")).unwrap();
    let result = fixture
        .command()
        .arg("--bundle")
        .arg(&bundle)
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("the source bundle belongs to a different application")
    );
    assert_eq!(
        fs::read(bundle.join("Contents/Info.plist")).unwrap(),
        metadata
    );
    assert!(!fixture.0.join("Library/LaunchAgents").exists());
}

#[test]
fn input_source_helper_refuses_a_lease_that_does_not_leave_kanade() {
    // Refused before any Text Input Sources call, so nothing is read or
    // selected on the machine that runs this test.
    let layout = r#"{"id":"com.apple.keylayout.ABC","bundle":null,"mode":null,"selectable":true,"enabled":true,"ascii":true}"#;
    for (request, refusal) in [
        ("SelectTemporary", "invalid temporary input-source request"),
        ("Restore", "invalid input-source restoration request"),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_kanade-installer"))
            .args(["install-macos", "--input-source-helper"])
            .arg(format!(
                r#"{{"{request}":{{"original":{layout},"temporary":{layout}}}}}"#
            ))
            .output()
            .unwrap();
        // An ordinary failure, not the status of an unconfirmed input source.
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains(refusal));
    }
}

#[test]
fn uninstall_without_an_app_reports_unknown_copies_and_preserves_data() {
    let fixture = Fixture::new();
    let previous = fixture.0.join("methods/.Kanade.previous");
    let next = fixture.0.join("methods/.Kanade.next");
    fs::rename(fixture.bundle("dev.kanade.inputmethod.Kanade"), &previous).unwrap();
    fs::rename(fixture.bundle("com.example.Other"), &next).unwrap();
    fs::write(fixture.0.join("data"), "personal").unwrap();
    let preview = fixture.command().arg("--uninstall").output().unwrap();
    assert!(preview.status.success() && previous.is_dir() && next.is_dir());
    let result = fixture.installer().arg("--uninstall").output().unwrap();
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains(".Kanade.next"));
    assert!(!previous.exists() && next.is_dir());
    assert_eq!(
        fs::read_to_string(fixture.0.join("data")).unwrap(),
        "personal"
    );
}

#[test]
fn uninstall_refuses_an_agent_bound_to_another_installation() {
    let fixture = Fixture::new();
    let bundle = fixture.bundle("dev.kanade.inputmethod.Kanade");
    let agents = fixture.0.join("Library/LaunchAgents");
    fs::create_dir_all(&agents).unwrap();
    let path = agents.join("dev.kanade.engine.plist");
    let metadata = b"<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>ProgramArguments</key><array><string>/Applications/Other.app/Contents/MacOS/engine</string></array></dict></plist>";
    fs::write(&path, metadata).unwrap();
    let result = fixture.command().arg("--uninstall").output().unwrap();
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("the LaunchAgent belongs to another installation")
    );
    assert!(bundle.is_dir());
    assert_eq!(fs::read(path).unwrap(), metadata);
}

#[path = "../src/install/update.rs"]
mod update;

struct Service {
    loaded: std::cell::Cell<bool>,
    fail_new: bool,
    fail_restore: bool,
    app: PathBuf,
}

impl update::Agent for Service {
    fn loaded(&self) -> anyhow::Result<bool> {
        Ok(self.loaded.get())
    }
    fn stop(&self) -> anyhow::Result<()> {
        assert!(self.loaded.replace(false));
        Ok(())
    }
    fn start(&self, path: &std::path::Path) -> anyhow::Result<()> {
        assert!(!self.loaded.get());
        let plist = fs::read(path)?;
        assert_eq!(
            fs::read(&self.app)?,
            plist,
            "application and plist must match"
        );
        if plist == b"old" {
            anyhow::ensure!(!self.fail_restore, "old service failed");
        } else {
            anyhow::ensure!(!self.fail_new, "new service failed");
        }
        self.loaded.set(true);
        Ok(())
    }
}

#[test]
fn update_restores_the_old_version_plist_and_only_a_previously_loaded_service() {
    for (loaded, configured) in [(true, true), (false, true), (false, false)] {
        for (fail_new, fail_restore) in [(true, false), (false, false), (true, true)] {
            let fixture = Fixture::new();
            let path = fixture.0.join("agent.plist");
            let service = Service {
                loaded: std::cell::Cell::new(loaded),
                fail_new,
                fail_restore,
                app: fixture.0.join("app"),
            };
            fs::write(&service.app, b"old").unwrap();
            if configured {
                fs::write(&path, b"old").unwrap();
            }
            let error = update::replace(
                &service,
                &path,
                b"new",
                || Ok(fs::write(&service.app, b"new")?),
                || Ok(()),
                || Ok(fs::write(&service.app, b"old")?),
                || anyhow::bail!("connection timed out"),
            )
            .unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(if fail_new {
                "new service failed"
            } else {
                "connection timed out"
            }));
            assert_eq!(
                message.contains("old service failed"),
                loaded && fail_restore
            );
            assert_eq!(service.loaded.get(), loaded && !fail_restore);
            assert_eq!(fs::read(&service.app).unwrap(), b"old");
            assert_eq!(path.exists(), configured);
            if configured {
                assert_eq!(fs::read(&path).unwrap(), b"old");
            }
        }
    }
}

#[test]
fn only_a_reported_registration_failure_allows_package_sign_in_guidance() {
    use update::{Registration, registration};
    let run = |script: &str| -> anyhow::Result<_> {
        Ok(Command::new("/bin/sh").args(["-c", script]).output()?)
    };
    let unavailable = Command::new(Fixture::new().0.join("absent")).output();
    assert!(registration(unavailable.map_err(Into::into), true).is_err());
    for script in [
        "exit 1",
        "kill -TERM $$",
        "echo broken",
        "echo '{}'",
        "echo broken; exit 75",
        r#"echo '{"registration_error":0}'; exit 75"#,
        r#"echo '{"registration_error":-1}'; exit 1"#,
    ] {
        assert!(registration(run(script), true).is_err(), "{script}");
    }
    let pending = r#"echo '{"registration_error":-1}'; exit 75"#;
    assert!(registration(run(pending), false).is_err());
    assert_eq!(
        registration(run(pending), true).unwrap(),
        Registration::SignIn(-1)
    );
    let success = r#"echo '{"installed":1,"enabled":0,"enabled_modes":[],"current":"example","icon_files":[]}'"#;
    assert_eq!(
        registration(run(success), true).unwrap(),
        Registration::Complete
    );
}
