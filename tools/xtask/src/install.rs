use super::*;
// The handoff policy calls no system API, and the bundle layout and the
// helper-process plumbing only the standard library, so every host compiles
// and tests them. Only the macOS installer runs them.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[path = "install/bundles.rs"]
mod bundles;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[path = "install/handoff.rs"]
mod handoff;
#[cfg(target_os = "macos")]
#[path = "install/input_source.rs"]
mod input_source;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[path = "install/subprocess.rs"]
mod subprocess;
#[cfg(target_os = "macos")]
#[path = "install/update.rs"]
mod update;
#[cfg(target_os = "macos")]
use update::Agent;

fn kanade_bundle_id(id: &str) -> bool {
    matches!(
        id,
        "dev.kanade.inputmethod" | "dev.kanade.inputmethod.Kanade"
    )
}

#[cfg(target_os = "macos")]
fn bundle_identifier(bundle: &Path) -> Result<String> {
    output(
        Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", "Print :CFBundleIdentifier"])
            .arg(bundle.join("Contents/Info.plist")),
    )
}

/// Ends the process as returning `result` from `main` would. An installation
/// that the input-source handoff ended before the installed Kanade was
/// stopped gets a status of its own, which the DMG launcher explains.
pub fn exit(result: Result<()>) -> std::process::ExitCode {
    use std::io::Write as _;
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            // Like the standard library, do not let a closed standard error
            // turn the status into that of a panic.
            let _ = writeln!(std::io::stderr(), "Error: {error:?}");
            std::process::ExitCode::from(handoff::exit_code(&error))
        }
    }
}
#[cfg(target_os = "macos")]
pub(super) fn unregister_build_copy(path: &Path) -> Result<()> {
    if !path.is_dir() {
        return Ok(());
    }
    let result = Command::new("/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister")
        .arg("-u").arg(path).output()?;
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    // kLSApplicationNotFoundErr is expected for a copy that was never registered.
    ensure!(
        result.status.success() || message.contains("-10814"),
        "build-copy unregistration failed"
    );
    Ok(())
}
#[cfg(target_os = "macos")]
fn discover_input_source() -> Result<serde_json::Value> {
    use objc2_foundation::NSString;
    use std::ffi::c_void;
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn TISCreateInputSourceList(properties: *const c_void, all: u8) -> *const c_void;
        fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
        static kTISPropertyBundleID: *const c_void;
        static kTISPropertyInputModeID: *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            count: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        fn CFRelease(value: *const c_void);
    }
    let id = NSString::from_str("dev.kanade.inputmethod.Kanade");
    let keys = [unsafe { kTISPropertyBundleID }];
    let values = [(&*id as *const NSString).cast::<c_void>()];
    let properties = unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        )
    };
    ensure!(!properties.is_null(), "input-source properties unavailable");
    let count = |all| {
        let array = unsafe { TISCreateInputSourceList(properties, u8::from(all)) };
        if array.is_null() {
            return 0;
        }
        let count = unsafe { CFArrayGetCount(array) };
        unsafe { CFRelease(array) };
        count
    };
    let installed = count(true);
    unsafe { CFRelease(properties) };
    let sources = unsafe { TISCreateInputSourceList(std::ptr::null(), 0) };
    ensure!(!sources.is_null(), "enabled input sources unavailable");
    let mut enabled = 0;
    let mut enabled_modes = Vec::new();
    for index in 0..unsafe { CFArrayGetCount(sources) } {
        let source = unsafe { CFArrayGetValueAtIndex(sources, index) };
        let bundle = unsafe { TISGetInputSourceProperty(source, kTISPropertyBundleID) };
        if bundle.is_null() || unsafe { &*bundle.cast::<NSString>() }.to_string() != id.to_string()
        {
            continue;
        }
        enabled += 1;
        let mode = unsafe { TISGetInputSourceProperty(source, kTISPropertyInputModeID) };
        if !mode.is_null() {
            enabled_modes.push(unsafe { &*mode.cast::<NSString>() }.to_string());
        }
    }
    unsafe { CFRelease(sources) };
    Ok(
        serde_json::json!({"installed":installed,"enabled":enabled,"enabled_modes":enabled_modes,"current":current_input_source()?}),
    )
}
#[cfg(target_os = "macos")]
fn current_input_source() -> Result<String> {
    use std::ffi::c_void;
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn TISCopyCurrentKeyboardInputSource() -> *const c_void;
        fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
        static kTISPropertyInputSourceID: *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: *const c_void);
        fn CFStringGetCString(
            value: *const c_void,
            buffer: *mut u8,
            size: isize,
            encoding: u32,
        ) -> u8;
    }
    let source = unsafe { TISCopyCurrentKeyboardInputSource() };
    ensure!(
        !source.is_null(),
        "cannot determine the current input source"
    );
    let id = unsafe { TISGetInputSourceProperty(source, kTISPropertyInputSourceID) };
    let mut text = [0u8; 512];
    let valid =
        !id.is_null() && unsafe { CFStringGetCString(id, text.as_mut_ptr(), 512, 0x08000100) } != 0;
    unsafe { CFRelease(source) };
    ensure!(valid, "cannot determine the current input source");
    let end = text.iter().position(|c| *c == 0).unwrap_or(0);
    ensure!(end > 0, "cannot determine the current input source");
    Ok(String::from_utf8(text[..end].to_vec())?)
}
#[cfg(target_os = "macos")]
fn stop_previous_frontends(source: &Path, target: &Path, previous: &Path) -> Result<()> {
    use objc2_app_kit::NSRunningApplication;
    use objc2_foundation::{NSDate, NSRunLoop, NSString};
    use std::time::{Duration, Instant};
    objc2::rc::autoreleasepool(|_| {
        for id in [
            "dev.kanade.inputmethod",
            "dev.kanade.inputmethod.Kanade",
            "dev.kanade.settings",
        ] {
            let allowed: Vec<_> = [source, target, previous]
                .into_iter()
                .map(|p| {
                    if id == "dev.kanade.settings" {
                        p.join("Contents/Helpers/Settings.app")
                    } else {
                        p.to_path_buf()
                    }
                })
                .filter_map(|p| p.canonicalize().ok())
                .collect();
            let applications = NSRunningApplication::runningApplicationsWithBundleIdentifier(
                &NSString::from_str(id),
            );
            for index in 0..applications.count() {
                let application = applications.objectAtIndex(index);
                let path = application
                    .bundleURL()
                    .and_then(|url| url.path())
                    .map(|path| PathBuf::from(path.to_string()))
                    .and_then(|path| path.canonicalize().ok());
                ensure!(
                    path.as_ref().is_some_and(|path| allowed.contains(path)),
                    "another Kanade installation is running; close it before updating"
                );
                if application.isTerminated() {
                    continue;
                }
                ensure!(
                    application.terminate(),
                    "the previous IME did not accept a quit request"
                );
                let started = Instant::now();
                while !application.isTerminated() {
                    ensure!(
                        started.elapsed() < Duration::from_secs(5),
                        "the previous IME is still running; close it before updating"
                    );
                    NSRunLoop::currentRunLoop()
                        .runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.1));
                }
            }
        }
        Ok(())
    })
}

#[cfg(target_os = "macos")]
fn inspect_input_source(
    path: &Path,
    register: bool,
    enable: bool,
    package: bool,
) -> Result<update::Registration> {
    let metadata: serde_json::Value = serde_json::from_slice(
        &fs::read(path.join("Contents/Resources/kanade-build.json"))
            .context("update the installed bundle before checking its registration")?,
    )?;
    ensure!(
        metadata["registration_cli"] == 1,
        "unsupported input-source registration helper"
    );
    let mut command = Command::new(path.join("Contents/MacOS/kanade-imk"));
    command.arg(if register {
        "--register-input-source"
    } else {
        "--input-source-status"
    });
    if enable {
        command.arg("--enable");
    }
    let output = subprocess::Running::start(&mut command)
        .and_then(|mut child| child.wait(std::time::Duration::from_secs(15)));
    update::registration(output, register && package)
}
#[cfg(target_os = "macos")]
fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
#[cfg(target_os = "macos")]
struct LaunchAgent<'a> {
    domain: &'a str,
    service: &'a str,
}

#[cfg(target_os = "macos")]
impl Agent for LaunchAgent<'_> {
    fn loaded(&self) -> Result<bool> {
        Ok(Command::new("launchctl")
            .args(["print", self.service])
            .output()?
            .status
            .success())
    }
    fn stop(&self) -> Result<()> {
        run(Command::new("launchctl").args(["bootout", self.service]))
            .context("could not unload engine LaunchAgent")
    }
    fn start(&self, path: &Path) -> Result<()> {
        use std::time::{Duration, Instant};
        let domain = self.domain;
        let started = Instant::now();
        loop {
            let result = Command::new("launchctl")
                .args(["bootstrap", domain])
                .arg(path)
                .output()?;
            if result.status.success() {
                return Ok(());
            }
            ensure!(
                started.elapsed() < Duration::from_secs(5),
                "engine LaunchAgent could not restart: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            );
            // launchd may still be removing the old service after bootout returns.
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
#[cfg(target_os = "macos")]
fn verify_engine(path: &Path) -> Result<()> {
    use std::time::{Duration, Instant};
    let client = path.join("Contents/Helpers/Settings.app/Contents/MacOS/kanade-ui");
    let started = Instant::now();
    eprintln!("変換エンジンの起動を待っています");
    check_engine(
        || started.elapsed(),
        std::thread::sleep,
        |limit| {
            let mut command = Command::new(&client);
            let result = subprocess::Running::silent(command.arg("settings"))?
                .wait(limit.min(Duration::from_secs(5)))?;
            ensure!(
                result.status.success(),
                "settings client exited with {}",
                result.status
            );
            Ok(())
        },
    )
}

#[cfg(target_os = "macos")]
fn check_engine(
    elapsed: impl Fn() -> std::time::Duration,
    pause: impl FnMut(std::time::Duration),
    probe: impl FnMut(std::time::Duration) -> Result<()>,
) -> Result<()> {
    kanade_ipc::wait_for_engine(elapsed, pause, probe).context(
        "installed settings client could not connect to the engine before the startup deadline",
    )
}

#[cfg(all(target_os = "macos", test))]
#[test]
fn engine_verification_waits_for_slow_startup_and_bounds_the_last_probe() {
    use std::{cell::Cell, time::Duration};
    for available in [true, false] {
        let time = Cell::new(Duration::ZERO);
        let result = check_engine(
            || time.get(),
            |d| time.set(time.get() + d),
            |limit| {
                assert!(!limit.is_zero());
                if available && time.get() >= Duration::from_secs(31) {
                    return Ok(());
                }
                time.set(time.get() + Duration::from_secs(2).min(limit));
                anyhow::bail!("unavailable")
            },
        );
        if available {
            result.unwrap();
            assert!(time.get() >= Duration::from_secs(31));
        } else {
            assert_eq!(time.get(), kanade_ipc::ENGINE_STARTUP_TIMEOUT);
            assert!(format!("{:#}", result.unwrap_err()).contains("unavailable"));
        }
    }
}

#[cfg(target_os = "macos")]
const USAGE: &str = "Usage: install-macos [--bundle PATH] [--enable] [--preview-pkg] [--dry-run]
       install-macos [--bundle OWN_PAYLOAD] --uninstall [--dry-run]
       install-macos --status
       install-macos --help";

#[cfg(target_os = "macos")]
#[derive(Default)]
struct Options {
    enable: bool,
    preview_package: bool,
    uninstall: bool,
    dry_run: bool,
    bundle: Option<PathBuf>,
}

#[cfg(target_os = "macos")]
impl Options {
    fn parse(args: &[String], require_bundle: bool) -> Result<Self> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--uninstall" if !options.uninstall => options.uninstall = true,
                "--enable" if !options.enable => options.enable = true,
                "--preview-pkg" if !options.preview_package => options.preview_package = true,
                "--dry-run" if !options.dry_run => options.dry_run = true,
                "--bundle" if options.bundle.is_none() => {
                    let path = PathBuf::from(args.next().context("--bundle requires a path")?);
                    ensure!(path.is_absolute(), "bundle path must be absolute");
                    options.bundle = Some(path);
                }
                _ => anyhow::bail!("unknown, repeated or incompatible argument: {arg}"),
            }
        }
        if options.uninstall {
            ensure!(
                !options.enable && !options.preview_package,
                "--uninstall cannot enable or install an input source"
            );
            // The DMG launcher always names its own payload. Do not silently
            // ignore a different path and remove the installed app instead.
            if let Some(bundle) = &options.bundle {
                ensure!(
                    bundle
                        .canonicalize()?
                        .join("Contents/MacOS/kanade-installer")
                        == std::env::current_exe()?.canonicalize()?,
                    "--uninstall only accepts the running installer's own bundle"
                );
            }
        } else {
            ensure!(
                !(require_bundle || options.preview_package) || options.bundle.is_some(),
                "an explicit bundle path is required"
            );
        }
        Ok(options)
    }
}

pub fn macos(root: &Path) -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = root;
        bail!("macOS installation requires a Mac");
    }
    #[cfg(target_os = "macos")]
    {
        let args: Vec<_> = std::env::args().skip(2).collect();
        match args.as_slice() {
            [flag, request] if flag == "--input-source-helper" => {
                return input_source::helper(request);
            }
            [flag] if flag == "--status" => {
                println!("{}", serde_json::to_string(&discover_input_source()?)?);
                return Ok(());
            }
            _ if args.iter().any(|arg| arg == "--help") => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => {}
        }
        let Options {
            enable,
            preview_package,
            uninstall,
            dry_run,
            bundle,
        } = Options::parse(&args, root.as_os_str().is_empty()).context(USAGE)?;
        let home = PathBuf::from(std::env::var_os("HOME").context("home directory missing")?);
        let methods = std::env::var_os("KANADE_INSTALL_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("Library/Input Methods"));
        ensure!(
            methods.is_absolute(),
            "installation directory must be absolute"
        );
        let data = std::env::var_os("KANADE_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("Library/Application Support/kanade-ime"));
        ensure!(
            data.is_absolute(),
            "application data directory must be absolute"
        );
        fs::create_dir_all(&methods)?;
        let install_lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(methods.join(".kanade-install.lock"))?;
        install_lock
            .try_lock()
            .context("another Kanade installer is running")?;
        let layout = bundles::Layout::new(&methods, bundle_identifier);
        let target = &layout.target;
        if uninstall {
            if !target.try_exists()? {
                println!("Kanade.app is absent; checking leftover copies");
                return layout.remove_copies(dry_run);
            }
            let bundle_id = bundle_identifier(target)?;
            ensure!(
                kanade_bundle_id(&bundle_id),
                "the bundle belongs to a different application"
            );
            let agent = home.join("Library/LaunchAgents/dev.kanade.engine.plist");
            if agent.exists() {
                let program = output(
                    Command::new("/usr/libexec/PlistBuddy")
                        .args(["-c", "Print :ProgramArguments:0"])
                        .arg(&agent),
                )?;
                ensure!(
                    Path::new(&program) == target.join("Contents/MacOS/kanade-engine"),
                    "the LaunchAgent belongs to another installation"
                );
            }
            if dry_run {
                layout.remove_copies(true)?;
                println!(
                    "uninstall preflight passed; no application or input-source state was changed"
                );
                return Ok(());
            }
            let uid = output(Command::new("id").arg("-u"))?;
            let domain = format!("gui/{uid}");
            let service = format!("{domain}/dev.kanade.engine");
            let mut agent_stopped = false;
            let result = input_source::during(handoff::Operation::Removal, || {
                // First, so that the handoff's last reading immediately
                // precedes the request to quit.
                stop_previous_frontends(target, target, &layout.previous)?;
                if Command::new("launchctl")
                    .args(["print", &service])
                    .output()?
                    .status
                    .success()
                {
                    run(Command::new("launchctl").args(["bootout", &service]))?;
                    agent_stopped = true;
                }
                unregister_build_copy(target)?;
                fs::remove_dir_all(target)?;
                if agent.exists() {
                    fs::remove_file(&agent)?;
                }
                Ok(())
            });
            // Restore only an agent this attempt actually unloaded.
            if result.is_err() && agent_stopped && target.is_dir() && agent.is_file() {
                LaunchAgent {
                    domain: &domain,
                    service: &service,
                }
                .start(&agent)
                .context("failed to restore the engine after uninstall failure")?;
            }
            result?;
            layout.remove_copies(false)?;
            println!("removed Kanade; personal data was retained");
            return Ok(());
        }
        let source = match bundle {
            Some(path) => path.canonicalize()?,
            None => root.join("artifacts/macos.noindex/Kanade.app"),
        };
        let bundle_id = bundle_identifier(&source)?;
        ensure!(
            kanade_bundle_id(&bundle_id),
            "the source bundle belongs to a different application"
        );
        run(Command::new("codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&source))?;
        let signing = Command::new("codesign")
            .args(["-d", "--verbose=2"])
            .arg(&source)
            .output()?;
        ensure!(
            signing.status.success()
                && String::from_utf8_lossy(&signing.stderr)
                    .lines()
                    .any(|line| line.starts_with("Authority=")),
            "installation requires a certificate-signed bundle"
        );
        if dry_run {
            layout.check_target_and_backup()?;
            println!("install preflight passed; no application or input-source state was changed");
            return Ok(());
        }
        // A copy ending in .app would be discovered as a duplicate input
        // method. The staged copy has a hidden name, and one that an earlier
        // installer left under a discovered name goes before this copy is
        // made: nothing under such a name appears or disappears close to the
        // input-source handoff.
        layout.stage(|staging| {
            unregister_build_copy(&source)?;
            run(Command::new("ditto").arg(&source).arg(staging))
        })?;
        input_source::during(handoff::Operation::Update, || {
            // First, so that the handoff's last reading immediately precedes
            // the request to quit.
            stop_previous_frontends(&source, target, &layout.previous)?;
            let agents = home.join("Library/LaunchAgents");
            fs::create_dir_all(&agents)?;
            let path = agents.join("dev.kanade.engine.plist");
            let engine = xml(&target
                .join("Contents/MacOS/kanade-engine")
                .to_string_lossy());
            let data = xml(&data.to_string_lossy());
            let temporary = xml(&output(
                Command::new("getconf").arg("DARWIN_USER_TEMP_DIR"),
            )?);
            let plist = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>dev.kanade.engine</string>
<key>ProgramArguments</key><array><string>{engine}</string></array>
<key>EnvironmentVariables</key><dict>
<key>KANADE_DATA_DIR</key><string>{data}</string>
<key>TMPDIR</key><string>{temporary}</string>
</dict>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>ThrottleInterval</key><integer>10</integer>
</dict></plist>"#
            );
            let uid = output(Command::new("id").arg("-u"))?;
            let domain = format!("gui/{uid}");
            let service = format!("{domain}/dev.kanade.engine");
            update::replace(
                &LaunchAgent {
                    domain: &domain,
                    service: &service,
                },
                &path,
                plist.as_bytes(),
                || layout.swap(),
                || inspect_input_source(target, false, false, false).map(|_| ()),
                || layout.roll_back(),
                || verify_engine(target),
            )?;
            if let update::Registration::SignIn(code) =
                inspect_input_source(target, true, enable, preview_package)?
            {
                println!(
                    "Kanade was installed; log in again and add Kanade in System Settings (registration error {code})"
                );
                return Ok(());
            }
            let started = std::time::Instant::now();
            let global = loop {
                let status: serde_json::Value = serde_json::from_str(&output(
                    Command::new(std::env::current_exe()?).args(["install-macos", "--status"]),
                )?)?;
                if status["installed"].as_u64().unwrap_or(0) > 0
                    || started.elapsed() >= std::time::Duration::from_secs(5)
                {
                    break status;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            };
            println!("input-source status: {}", serde_json::to_string(&global)?);
            if global["installed"].as_u64().unwrap_or(0) == 0 {
                println!("input-source discovery is pending; log in again before adding Kanade");
            } else if enable && global["enabled"].as_u64().unwrap_or(0) == 0 {
                println!("input-source enabling is pending; add Kanade in System Settings");
            } else if global["enabled"].as_u64().unwrap_or(0) > 0
                && global["enabled_modes"].as_array().is_none_or(Vec::is_empty)
            {
                println!(
                    "Kanade's input mode is missing from the enabled list; remove and re-add Kanade in System Settings"
                );
            }
            println!("installed Kanade; input-source discovery status is shown above");
            Ok(())
        })
    }
}
