// SPDX-License-Identifier: MIT
//! Frontends inside an AppContainer against the engine on Windows.
//!
//! An AppContainer is the sandbox of packaged applications and of the
//! system's own search and settings windows. A text service is loaded into
//! those hosts like into any other. The test runs a frontend in a process of
//! its own inside such a sandbox, made without registering anything, against
//! an engine on a private endpoint with a temporary data directory.
#![cfg(all(windows, feature = "fault-injection"))]
mod windows_support;

use kanade_ipc::{
    Context, Key, KeyReply, Privacy, SpecialKey,
    frontend::{Client, Document},
    windows::{Pipe, Program},
};
use std::{ffi::OsStr, path::Path, process::Command, time::Duration};
use windows_support::{Engine, engine_binary, sandbox, stand_in_binary};

#[test]
#[ignore = "requires the pinned dictionary and the sandbox frontend"]
fn a_connected_app_container_uses_each_new_width_on_its_first_space() {
    use kanade_engine::{InputChange, config::Config, rust_backend::RustBackend};
    use kanade_ipc::{self as ipc, windows};
    use kanade_session::SpaceCharacterForm;

    let endpoint = windows::instance_endpoint(&windows_support::label("space")).unwrap();
    let mut listener = windows::Listener::bind_to(&endpoint).unwrap();
    // The frontend verifies this test server just as it verifies the engine.
    windows::identify_to_packages().unwrap();
    let expected = windows::native_executable().unwrap();
    let published = windows::SpacePublisher::create(false).unwrap();
    let backend = RustBackend::open_default().unwrap();
    let mut engine = kanade_engine::Engine::new(backend, None);
    let server = std::thread::spawn(move || {
        let mut pipe = listener.accept().unwrap();
        pipe.begin(ipc::FRAME_TIMEOUT);
        let Some(ipc::request::Body::Hello(hello)) =
            ipc::receive::<ipc::Request, _>(&mut pipe).unwrap().body
        else {
            panic!("expected input handshake");
        };
        let mut welcome = engine.open(&hello).unwrap();
        let connection = welcome.connection;
        welcome.space_event = published.id;
        ipc::send(
            &mut pipe,
            &ipc::Response {
                body: Some(ipc::response::Body::Welcome(welcome)),
            },
        )
        .unwrap();

        for (width, fullwidth) in [
            (SpaceCharacterForm::FullWidth, true),
            (SpaceCharacterForm::HalfWidth, false),
        ] {
            assert_eq!(
                engine.configure(Config {
                    space_character_form: width,
                    ..Config::default()
                }),
                InputChange::Applied
            );
            published.publish(fullwidth);
            // A Test that passes its observation can be followed by one Down.
            // Each press has at most one claimed edit and its own applied ACK.
            for attempt in 0..2 {
                pipe.begin(ipc::FRAME_TIMEOUT);
                let key = ipc::receive::<ipc::Request, _>(&mut pipe).unwrap();
                let Some(ipc::request::Body::Key(request)) = &key.body else {
                    panic!("expected Space");
                };
                assert!(
                    request
                        .key
                        .as_ref()
                        .is_some_and(ipc::frontend::is_plain_space)
                );
                let passed = request.passed_through;
                let reply = engine.handle(connection, key).unwrap().unwrap();
                let Some(ipc::response::Body::Key(edit)) = &reply.body else {
                    panic!("expected key reply");
                };
                assert_eq!(
                    edit.commit.as_ref().map(|value| value.value.as_str()),
                    (fullwidth && !passed).then_some("\u{3000}")
                );
                ipc::send(&mut pipe, &reply).unwrap();
                let ack = ipc::receive::<ipc::Request, _>(&mut pipe).unwrap();
                assert!(
                    matches!(&ack.body, Some(ipc::request::Body::Ack(ack)) if ack.applied && ack.event_seq == edit.event_seq)
                );
                assert!(engine.handle(connection, ack).unwrap().is_none());
                if !fullwidth || !passed {
                    break;
                }
                assert_eq!(attempt, 0);
            }
        }
    });
    let observed = sandbox::run(
        &stand_in_binary(),
        &[
            OsStr::new("space"),
            OsStr::new(&endpoint),
            expected.as_os_str(),
        ],
        Duration::from_secs(20),
    );
    if !matches!(observed, Ok(Some(0))) {
        // Release accept even if a failing child never reached the listener.
        drop(windows::Pipe::connect_to(
            &endpoint,
            &windows::Program::Native(expected),
        ));
    }
    let served = server.join();
    assert_eq!(observed.unwrap(), Some(0));
    served.unwrap();
}

/// A sandboxed program may start the settings program where that one is
/// installed. It then runs in the same sandbox, under the very path that the
/// engine expects of a peer that manages settings and stored learning.
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_settings_program_inside_an_app_container_manages_nothing() {
    let folder = tempfile::tempdir().unwrap();
    let place = |program: std::path::PathBuf, name: &str| {
        let copy = folder.path().join(name);
        std::fs::copy(program, &copy).unwrap();
        copy
    };
    let engine = Engine::start_copy(
        &place(engine_binary(), "kanade-engine.exe"),
        "sandboxed-settings",
        "",
    );
    // The stand-in has the name and the place of the settings program.
    let settings = place(stand_in_binary(), "kanade-ui.exe");
    let mode = |mode| {
        [
            OsStr::new(mode),
            OsStr::new(&engine.endpoint),
            OsStr::new("kanade-engine.exe"),
        ]
    };
    let refused = || {
        let events = engine.events();
        events
            .iter()
            .any(|event| event.starts_with("management-refused"))
    };
    let outside = Command::new(&settings).args(mode("manage")).status();
    assert_eq!(outside.unwrap().code(), Some(0));
    assert!(!refused());

    let limit = Duration::from_secs(20);
    let inside = sandbox::run(&settings, &mode("manage"), limit).unwrap();
    assert_eq!(inside, Some(2), "events: {:?}", engine.events());
    assert!(windows_support::wait_until(limit, refused));
    // A sandboxed program converts as before, whatever its name is.
    let typed = sandbox::run(&settings, &mode("type"), limit).unwrap();
    assert_eq!(typed, Some(0), "events: {:?}", engine.events());
}

/// An update moves the files of running programs and puts the new ones in
/// their place. A settings window that stays open is still the program that
/// was installed. A program that was started elsewhere never was, even when
/// its file is the one in that place now.
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_settings_program_left_open_across_an_update_still_manages() {
    let folder = tempfile::tempdir().unwrap();
    for part in ["Kanade", r"Kanade\other", "Config.Msi"] {
        std::fs::create_dir(folder.path().join(part)).unwrap();
    }
    let installed = folder.path().join("Kanade");
    let image = installed.join("kanade-engine.exe");
    std::fs::copy(engine_binary(), &image).unwrap();
    let settings = installed.join("kanade-ui.exe");
    std::fs::copy(stand_in_binary(), &settings).unwrap();
    let elsewhere = installed.join(r"other\kanade-ui.exe");
    std::fs::copy(stand_in_binary(), &elsewhere).unwrap();
    let engine = Engine::start_copy(&image, "moved-settings", "");
    let refused = || {
        let events = engine.events();
        let refusals = events
            .iter()
            .filter(|e| e.starts_with("management-refused"));
        refusals.count()
    };
    // Each waits with its window open until it is told to ask.
    let open = |program: &Path, signal: &str, expected: &str| {
        let signal = folder.path().join(signal);
        let child = Command::new(program)
            .args([OsStr::new("manage-after"), signal.as_os_str()])
            .args([&engine.endpoint, expected])
            .spawn()
            .unwrap();
        (child, signal)
    };
    let ask = |(mut child, signal): (std::process::Child, std::path::PathBuf)| {
        std::fs::write(signal, "").unwrap();
        child.wait().unwrap().code()
    };
    let before = open(&settings, "before", "kanade-engine.exe");
    let stranger = open(&elsewhere, "stranger", r"..\kanade-engine.exe");
    for (number, file) in [&image, &settings].into_iter().enumerate() {
        let moved = folder.path().join(format!(r"Config.Msi\{number}.rbf"));
        std::fs::rename(file, &moved).unwrap();
        std::fs::copy(&moved, file).unwrap();
    }
    assert_eq!(ask(before), Some(0), "events: {:?}", engine.events());
    let reopened = open(&settings, "reopened", "kanade-engine.exe");
    assert_eq!(ask(reopened), Some(0), "events: {:?}", engine.events());
    assert_eq!(refused(), 0);

    std::fs::rename(&settings, folder.path().join(r"Config.Msi\2.rbf")).unwrap();
    std::fs::rename(&elsewhere, &settings).unwrap();
    assert_eq!(ask(stranger), Some(2), "events: {:?}", engine.events());
    let limit = Duration::from_secs(20);
    assert!(windows_support::wait_until(limit, || refused() == 1));
}

/// Keep the other application's connection alive while the sandbox looks.
/// ACKs have no reply. First observe the learned order outside the sandbox,
/// or a slow update could make a failure to isolate the two apps go unnoticed.
fn choose_elsewhere(engine: &Engine, program: &Path) -> (Client<Pipe>, String) {
    struct Editor(KeyReply);
    impl Document for Editor {
        fn apply(&mut self, reply: &KeyReply) -> bool {
            self.0 = reply.clone();
            true
        }
        fn finish_reading(&mut self, _: &str) -> bool {
            panic!("the engine disconnected");
        }
    }
    let enter = |keys: &str| {
        let pipe = Pipe::connect_to(&engine.endpoint, &Program::Win32(program.into())).unwrap();
        let mut client = Client::connect(pipe).unwrap();
        let mut editor = Editor(KeyReply::default());
        for letter in keys.chars() {
            let mut key = Key::default();
            if letter == ' ' {
                key.special = SpecialKey::Space as i32;
            } else {
                key.text = letter.into();
            }
            let context = Context {
                privacy: Privacy::Normal as i32,
                app: r"C:\apps\other.exe".into(),
                ..Default::default()
            };
            assert!(client.key(key, context, false, &mut editor));
        }
        (client, editor.0)
    };
    let (client, reply) = enter("kami 3");
    let chosen = reply.commit.unwrap().value;
    let learned = || {
        let page = enter("kami ").1.candidates.unwrap_or_default();
        page.items.first().is_some_and(|item| item.value == chosen)
    };
    assert!(
        windows_support::wait_until(Duration::from_secs(10), learned),
        "the choice was not learned: {:?}",
        engine.events()
    );
    (client, chosen)
}

/// What was chosen in another application comes first in the next
/// conversion. A sandboxed process that claims an ordinary field of an
/// application that learns gets none of it, nor the names of applications.
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn an_app_container_gets_nothing_that_was_typed_elsewhere() {
    let settings =
        "use_dictionary_suggest = false\nlearning_excluded_apps = ['C:\\excluded\\app.exe']\n";
    // All there is to get: the policy, the order and the excluded
    // applications. The converter keeps no history to suggest from. In the
    // sandbox the word has the place that it had when it was chosen.
    for (sandboxed, expected) in [(false, 100 + 2 + 4), (true, 300)] {
        // Each has an engine of its own, so that no session ends before it
        // has looked.
        let engine = Engine::start_with_files("elsewhere", &[("kanade/settings.toml", settings)]);
        let (_other, chosen) = choose_elsewhere(&engine, &engine_binary());
        let look = [
            OsStr::new("look"),
            OsStr::new(&engine.endpoint),
            OsStr::new("kanade-engine.exe"),
            OsStr::new(&chosen),
        ];
        let found = if sandboxed {
            sandbox::run(&stand_in_binary(), &look, Duration::from_secs(20)).unwrap()
        } else {
            let status = Command::new(stand_in_binary()).args(look).status();
            status.unwrap().code().map(|code| code as u32)
        };
        assert_eq!(found, Some(expected), "events: {:?}", engine.events());
    }
}

/// An application can be installed in a folder named after its version and
/// started through a link to that folder. It then calls itself by the link.
/// An exclusion of the path it had two versions ago holds all the same: the
/// engine compares the path that the system has for the process as well.
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn an_exclusion_holds_for_a_later_version_that_is_started_through_a_link() {
    let folder = tempfile::tempdir().unwrap();
    // The system tells paths without short names, which a temporary folder
    // may have in its own.
    let root = std::fs::canonicalize(folder.path()).unwrap();
    let root = root.to_str().unwrap().trim_start_matches(r"\\?\");
    let installed = folder.path().join("1.2.3");
    std::fs::create_dir(&installed).unwrap();
    let engine_copy = installed.join("kanade-engine.exe");
    std::fs::copy(engine_binary(), &engine_copy).unwrap();
    std::fs::copy(stand_in_binary(), installed.join("tool.exe")).unwrap();
    let linked = Command::new("cmd")
        .args(["/d", "/c", "mklink", "/J"])
        .args([&folder.path().join("current"), &installed])
        .stdout(std::process::Stdio::null())
        .status();
    assert!(linked.unwrap().success());
    // Where the application learns, the word comes first. Elsewhere it keeps
    // the place it had when it was chosen, and the engine says that the
    // application does not learn: a frontend from before this comparison
    // would not find itself among the exclusions.
    let (learns, excluded) = (100 + 2 + 4, 300 + 4);
    for (entry, started, expected) in [
        (format!(r"{root}\other\tool.exe"), "current", learns),
        (format!(r"{root}\1.0.0\tool.exe"), "current", excluded),
        ("tool.exe".into(), "current", excluded),
        // The other way round: the link is excluded, and the program started
        // where it is.
        (format!(r"{root}\current\tool.exe"), "1.2.3", excluded),
        (format!(r"{root}\current\tool"), "1.2.3", excluded),
    ] {
        let settings =
            format!("use_dictionary_suggest = false\nlearning_excluded_apps = ['{entry}']\n");
        let engine = Engine::start_copy(&engine_copy, "linked", &settings);
        let (_other, chosen) = choose_elsewhere(&engine, &engine_copy);
        let result = Command::new(folder.path().join(started).join("tool.exe"))
            .args(["look", &engine.endpoint, "kanade-engine.exe", &chosen])
            .status();
        assert_eq!(result.unwrap().code(), Some(expected), "{entry}");
    }
}

/// The input DLL reports a panic that it caught in an application. Every
/// application can claim one, so the engine takes the place from a program on
/// the desktop only. Either way the connection opens no session, and input
/// goes on.
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_reported_panic_is_recorded_with_its_place_from_the_desktop_only() {
    let engine = Engine::start("reported-panics");
    let build = kanade_ipc::FrontendPanic::at(None).build.to_string();
    let claim = |line: &'static str| {
        [
            OsStr::new("report"),
            OsStr::new(&engine.endpoint),
            OsStr::new("kanade-engine.exe"),
            OsStr::new(&build),
            OsStr::new("2"),
            OsStr::new(line),
        ]
    };
    let limit = Duration::from_secs(20);
    let recorded = |expected: &str| {
        let found = || engine.events().iter().any(|event| event == expected);
        assert!(
            windows_support::wait_until(limit, found),
            "{expected}: {:?}",
            engine.events()
        );
    };
    let inside = sandbox::run(&stand_in_binary(), &claim("321"), limit).unwrap();
    assert_eq!(inside, Some(0), "events: {:?}", engine.events());
    recorded("frontend-panicked");
    let outside = Command::new(stand_in_binary()).args(claim("123")).status();
    assert_eq!(outside.unwrap().code(), Some(0));
    recorded("frontend-panicked at=kanade-tip/src/native.rs:123");
    let events = engine.events();
    assert!(
        !events.iter().any(|event| event.contains("321")),
        "{events:?}"
    );
    assert_eq!(type_in_sandbox(&engine, "kanade-engine.exe"), Some(0));
}

/// Runs the stand-in frontend in an AppContainer against `engine`, which
/// names the expected engine relative to the folder of both programs. The
/// frontend exits with 0 when its word was committed, and with 1000 plus the
/// system's error when it could not connect at all.
fn type_in_sandbox(engine: &Engine, expected: &str) -> Option<u32> {
    sandbox::run(
        &stand_in_binary(),
        &[
            OsStr::new("type"),
            OsStr::new(&engine.endpoint),
            OsStr::new(expected),
        ],
        Duration::from_secs(20),
    )
    .unwrap()
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_frontend_in_an_app_container_connects_and_types() {
    let engine = Engine::start("sandbox");
    // A frontend connects only after it has checked which program serves
    // the pipe. A sandboxed one may not open another process, so the engine
    // lets packages identify it. Without that this is 1005, access denied:
    // the pipe opens, the check fails, and such a host never converts.
    //
    // A sandbox may also not see the drive letter of the volume that holds
    // the engine. The system then reports the engine by its native path, and
    // a Win32 path never matches: this was 1000 on some CI runners whose
    // checkout is on another volume than the system. The frontend names the
    // engine by its native path, as the text service does.
    let typed = type_in_sandbox(&engine, "kanade-engine.exe");
    assert_eq!(typed, Some(0), "events: {:?}", engine.events());
    let events = engine.events();
    for refusal in ["connection-rejected", "sandboxed-hosts-unreachable"] {
        assert!(
            !events.iter().any(|event| event.starts_with(refusal)),
            "{events:?}"
        );
    }
    // The whole path is compared: a program of the same name in another
    // folder is not the engine, and the frontend refuses it.
    let refused = type_in_sandbox(&engine, r"other\kanade-engine.exe");
    assert_eq!(refused, Some(1000), "events: {:?}", engine.events());
    assert!(engine.running());
}
