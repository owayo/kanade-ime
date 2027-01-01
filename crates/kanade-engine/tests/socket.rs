#![cfg(unix)]
mod engine_events;
mod generated_edits;

use engine_events::troubled;
use kanade_ipc::{
    frontend::{Client, Document},
    unix::DeadlineStream,
    *,
};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
struct Server(Child);
impl Server {
    // bind creates the path before listen can accept clients. Wait only on
    // initial startup, before any request exists. Later disconnects must fail.
    fn first_connection(&mut self, path: &std::path::Path) -> std::os::unix::net::UnixStream {
        use std::io::ErrorKind;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(stream) => return stream,
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) =>
                {
                    assert!(
                        self.0.try_wait().unwrap().is_none(),
                        "engine exited before listening"
                    );
                    assert!(Instant::now() < deadline, "engine did not start listening");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("unexpected startup error: {err}"),
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[derive(Default)]
struct Editor {
    committed: String,
    preedit: String,
}
impl Document for Editor {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        if let Some(commit) = &reply.commit {
            self.committed.push_str(&commit.value);
        }
        self.preedit = reply.preedit.as_ref().map(reading).unwrap_or_default();
        true
    }
    fn finish_reading(&mut self, value: &str) -> bool {
        self.committed.push_str(value);
        self.preedit.clear();
        true
    }
}
fn context() -> Context {
    Context {
        privacy: Privacy::Private as i32,
        ..Default::default()
    }
}
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn socket_conversion_and_engine_loss_preserve_the_last_applied_reading() {
    let temp = tempfile::Builder::new()
        .prefix("kanade-")
        .tempdir_in("/tmp")
        .unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_kanade-engine"))
            .env("TMPDIR", temp.path())
            .env("KANADE_DATA_DIR", temp.path().join("data"))
            .env("KANADE_ALLOW_UNSIGNED", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let socket = temp.path().join("kanade-ime/engine.sock");
    let stream = server.first_connection(&socket);
    let mut client = Client::connect(DeadlineStream::new(stream, KEY_TIMEOUT).unwrap()).unwrap();
    let mut editor = Editor::default();
    // An idle Space belongs to the application. The engine must not commit
    // a fullwidth space for a key that the frontend passed through.
    let space = Key {
        special: SpecialKey::Space as i32,
        ..Default::default()
    };
    assert!(!client.would_consume(&space, Privacy::Private));
    assert_eq!(
        client.key_result(space, context(), true, &mut editor),
        Some(false)
    );
    assert!(editor.committed.is_empty() && editor.preedit.is_empty());
    for ch in "nihon".chars() {
        assert!(client.key(
            Key {
                text: ch.to_string(),
                ..Default::default()
            },
            context(),
            false,
            &mut editor
        ));
    }
    assert!(client.key(
        Key {
            special: SpecialKey::Space as i32,
            ..Default::default()
        },
        context(),
        false,
        &mut editor
    ));
    assert!(client.key(
        Key {
            special: SpecialKey::Enter as i32,
            ..Default::default()
        },
        context(),
        false,
        &mut editor
    ));
    assert_eq!(editor.committed, "日本");
    for ch in "kana".chars() {
        assert!(client.key(
            Key {
                text: ch.to_string(),
                ..Default::default()
            },
            context(),
            false,
            &mut editor
        ));
    }
    assert_eq!(editor.preedit, "かな");
    server.0.kill().unwrap();
    server.0.wait().unwrap();
    // Losing the engine inserts nothing. The key that found it gone is used
    // up, and the composition stays until the user ends it.
    assert!(client.key(
        Key {
            text: "a".into(),
            ..Default::default()
        },
        context(),
        false,
        &mut editor,
    ));
    assert_eq!(editor.committed, "日本");
    assert_eq!(editor.preedit, "かな");
    assert!(client.is_held());
    assert!(!client.is_connected());
    assert!(client.key(
        Key {
            special: SpecialKey::Enter as i32,
            ..Default::default()
        },
        context(),
        false,
        &mut editor,
    ));
    assert_eq!(editor.committed, "日本かな");
    assert!(editor.preedit.is_empty());
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn repeated_source_changes_commit_once_and_allow_fresh_composition() {
    let temp = tempfile::Builder::new()
        .prefix("kanade-switch-")
        .tempdir_in("/tmp")
        .unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_kanade-engine"))
            .env("TMPDIR", temp.path())
            .env("KANADE_DATA_DIR", temp.path().join("data"))
            .env("KANADE_ALLOW_UNSIGNED", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let socket = temp.path().join("kanade-ime/engine.sock");
    for cycle in 0..24 {
        let stream = if cycle == 0 {
            server.first_connection(&socket)
        } else {
            std::os::unix::net::UnixStream::connect(&socket).unwrap()
        };
        let mut client =
            Client::connect(DeadlineStream::new(stream, Duration::from_secs(2)).unwrap()).unwrap();
        let mut editor = Editor::default();
        for ch in "nihongo".chars() {
            assert!(client.key(
                Key {
                    text: ch.to_string(),
                    ..Default::default()
                },
                context(),
                false,
                &mut editor,
            ));
        }
        assert_eq!(editor.preedit, "にほんご");
        if cycle % 2 == 0 {
            assert!(client.key(
                Key {
                    special: SpecialKey::Space as i32,
                    ..Default::default()
                },
                context(),
                false,
                &mut editor,
            ));
        }
        assert!(client.commit_for_source_change(context(), &mut editor));
        assert!(client.commit_for_source_change(context(), &mut editor));
        assert_eq!(
            editor.committed,
            if cycle % 2 == 0 {
                "日本語"
            } else {
                "にほんご"
            }
        );
        assert!(editor.preedit.is_empty());
    }
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn project_generations_reload_without_management_requests_and_revocation_fails_closed() {
    use kanade_indexer::{Generation, Project, Registry, Term, write_json};
    let temp = tempfile::Builder::new()
        .prefix("kanade-projects-")
        .tempdir_in("/tmp")
        .unwrap();
    let data = temp.path().join("data");
    let projects = data.join("kanade/projects");
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let file = source.join("sample.rs");
    std::fs::write(&file, "pub struct Sample;").unwrap();
    let mut registry = Registry {
        revision: 0,
        projects: vec![Project {
            id: "sample".into(),
            approval: 0,
            root: source.canonicalize().unwrap(),
            apps: vec!["com.example.Editor".into()],
            enabled: true,
            monitoring: false,
            directory_binding: None,
            readings: Default::default(),
        }],
    };
    registry.save(&projects).unwrap();
    let publish = |generation: u64, value: &str| {
        write_json(
            &projects.join(format!("sample/generation-{generation}.json")),
            &Generation {
                generation,
                approval: 0,
                files: std::collections::BTreeMap::from([(
                    "sample.rs".into(),
                    vec![Term {
                        reading: "かなで".into(),
                        value: value.into(),
                    }],
                )]),
            },
        )
        .unwrap();
        write_json(&projects.join("sample/current.json"), &generation).unwrap();
    };
    publish(1, "ProjectFirst");
    kanade_engine::config::Config {
        project_dictionary: true,
        learning: false,
        ..Default::default()
    }
    .save(&data.join("kanade/settings.toml"))
    .unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_kanade-engine"))
            .env("TMPDIR", temp.path())
            .env("KANADE_DATA_DIR", &data)
            .env("KANADE_ALLOW_UNSIGNED", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let socket = temp.path().join("kanade-ime/engine.sock");
    struct Candidates(Vec<String>);
    impl Document for Candidates {
        fn apply(&mut self, reply: &KeyReply) -> bool {
            self.0 = reply
                .candidates
                .iter()
                .flat_map(|p| &p.items)
                .filter(|i| i.source == CandidateSource::Project as i32)
                .map(|i| i.value.clone())
                .collect();
            true
        }
        fn finish_reading(&mut self, _: &str) -> bool {
            true
        }
    }
    // This is a catalogue propagation contract. Cold session creation and test-thread
    // scheduling are not frontend latency measurements; engine key deadlines still apply.
    struct FunctionalTransport(DeadlineStream);
    impl kanade_ipc::frontend::Transport for FunctionalTransport {
        fn exchange(&mut self, request: &Request) -> std::io::Result<Response> {
            self.0.begin(Duration::from_secs(2));
            send(&mut self.0, request)?;
            receive(&mut self.0)
        }
        fn notify(&mut self, request: &Request) -> std::io::Result<()> {
            self.0.begin(Duration::from_secs(2));
            send(&mut self.0, request)
        }
    }
    let mut first = Some(server.first_connection(&socket));
    let mut values = || {
        let stream = first
            .take()
            .unwrap_or_else(|| std::os::unix::net::UnixStream::connect(&socket).unwrap());
        let mut client = Client::connect(FunctionalTransport(
            DeadlineStream::new(stream, Duration::from_secs(2)).unwrap(),
        ))
        .unwrap();
        let mut document = Candidates(vec![]);
        let context = Context {
            app: "com.example.Editor".into(),
            privacy: Privacy::Private as i32,
            ..Default::default()
        };
        for ch in "kanade".chars() {
            assert!(client.key(
                Key {
                    text: ch.to_string(),
                    ..Default::default()
                },
                context.clone(),
                false,
                &mut document
            ));
        }
        assert!(client.key(
            Key {
                special: SpecialKey::Space as i32,
                ..Default::default()
            },
            context,
            false,
            &mut document
        ));
        document.0
    };
    let mut await_values = |expected: &[&str]| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if values().iter().map(String::as_str).collect::<Vec<_>>() == expected {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "project reload deadline exceeded"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    await_values(&["ProjectFirst"]);
    publish(2, "ProjectSecond");
    await_values(&["ProjectSecond"]);
    std::fs::write(projects.join("registry.json"), "{").unwrap();
    await_values(&[]);
    write_json(&projects.join("registry.json"), &registry).unwrap();
    await_values(&["ProjectSecond"]);
    kanade_indexer::remove_project(&projects, "sample").unwrap();
    await_values(&[]);
    assert!(!projects.join("sample").exists());
    assert_eq!(std::fs::read_to_string(file).unwrap(), "pub struct Sample;");
}

/// An engine with the pinned dictionary in a private directory.
struct Fixture {
    _temp: tempfile::TempDir,
    server: Server,
    socket: std::path::PathBuf,
}
impl Fixture {
    fn start() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("kanade-keep-")
            .tempdir_in("/tmp")
            .unwrap();
        let socket = temp.path().join("kanade-ime/engine.sock");
        Self {
            server: Self::serve(temp.path(), &socket),
            _temp: temp,
            socket,
        }
    }
    fn serve(temp: &std::path::Path, socket: &std::path::Path) -> Server {
        let mut server = Server(
            Command::new(env!("CARGO_BIN_EXE_kanade-engine"))
                .env("TMPDIR", temp)
                .env("KANADE_DATA_DIR", temp.join("data"))
                .env("KANADE_ALLOW_UNSIGNED", "1")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(
                server.0.try_wait().unwrap().is_none(),
                "engine exited before accepting connections"
            );
            if std::os::unix::net::UnixStream::connect(socket).is_ok() {
                break server;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    /// Ends this engine and starts another on the same socket and data.
    fn restart(&mut self) {
        self.server.0.kill().unwrap();
        self.server.0.wait().unwrap();
        self.server = Self::serve(self._temp.path(), &self.socket);
    }
    fn stream(&self) -> std::io::Result<DeadlineStream> {
        DeadlineStream::new(
            std::os::unix::net::UnixStream::connect(&self.socket)?,
            KEY_TIMEOUT,
        )
    }
    fn client(&self) -> Client<DeadlineStream> {
        Client::connect(self.stream().unwrap()).unwrap()
    }
    fn engine_is_running(&mut self) -> bool {
        self.server.0.try_wait().unwrap().is_none()
    }
    /// The engine's events without their timestamp and process ID: a name,
    /// then its details.
    fn events(&self) -> Vec<String> {
        std::fs::read_to_string(self._temp.path().join("data/logs/engine-events.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.splitn(3, ' ').nth(2).map(str::to_owned))
            .collect()
    }
}
fn typing(client: &mut Client<DeadlineStream>, editor: &mut Editor, text: &str) {
    for ch in text.chars() {
        assert!(client.key(
            Key {
                text: ch.to_string(),
                ..Default::default()
            },
            context(),
            false,
            editor
        ));
    }
}
fn press(client: &mut Client<DeadlineStream>, editor: &mut Editor, key: SpecialKey) -> bool {
    client.key(
        Key {
            special: key as i32,
            ..Default::default()
        },
        context(),
        false,
        editor,
    )
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn an_idle_connection_and_its_composition_stay_usable() {
    let fixture = Fixture::start();
    let mut client = fixture.client();
    let mut editor = Editor::default();
    typing(&mut client, &mut editor, "ka");
    // Quiet for longer than any frame or request limit.
    std::thread::sleep(FRAME_TIMEOUT + KEY_TIMEOUT);
    assert!(!client.needs_transport());
    typing(&mut client, &mut editor, "na");
    assert_eq!(editor.preedit, "かな");
    assert!(press(&mut client, &mut editor, SpecialKey::Enter));
    assert_eq!(editor.committed, "かな");
    assert!(client.is_connected());
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn readings_come_back_with_every_character_after_the_engine_is_replaced() {
    // What is typed on the letter keys and then on the keypad, whether it is
    // converted, and what the next key gives on a new connection.
    let readings = [
        ("kyou", "", true, "きょうあ"),
        ("kan", "", true, "かんあ"),
        ("2024nen", "", true, "2024ねんあ"),
        ("100en", "", true, "100えんあ"),
        ("3.14", "", true, "3。14あ"),
        ("1,000", "", true, "1、000あ"),
        ("nani?", "", true, "なに？あ"),
        ("sugoi!", "", true, "すごい！あ"),
        ("kan", "", false, "かな"),
        ("2024nen", "", false, "２０２４ねな"),
        ("a", "1", false, "あ1あ"),
    ];
    let western = [("kyou,", "", true, "きょう，あ")];
    let mut fixture = Fixture::start();
    let directory = fixture._temp.path().join("data/kanade");
    std::fs::create_dir_all(&directory).unwrap();
    for (settings, readings) in [
        ("numpad_character_form = \"half_width\"\n", &readings[..]),
        ("punctuation_method = \"comma_period\"\n", &western[..]),
    ] {
        std::fs::write(directory.join("settings.toml"), settings).unwrap();
        fixture.restart();
        let mut frontends: Vec<_> = readings
            .iter()
            .map(|&(keys, keypad, convert, _)| {
                let mut client = fixture.client();
                let mut editor = Editor::default();
                typing(&mut client, &mut editor, keys);
                for digit in keypad.chars() {
                    let digit = Key {
                        text: digit.into(),
                        keypad: KeypadFallback::ToApplication as i32,
                        ..Default::default()
                    };
                    assert!(client.key(digit, context(), false, &mut editor));
                }
                assert!(!convert || press(&mut client, &mut editor, SpecialKey::Space));
                (client, editor)
            })
            .collect();
        fixture.restart();
        for ((client, editor), &(keys, _, _, expected)) in frontends.iter_mut().zip(readings) {
            // The frontend keeps what it displays and asks the new session
            // for the reading with the next key.
            let displayed = editor.preedit.clone();
            assert!(client.needs_transport() && client.is_held());
            client.reattach(fixture.stream().unwrap()).unwrap();
            assert_eq!(editor.preedit, displayed);
            typing(client, editor, "a");
            assert!(!client.is_held(), "{keys}: {:?}", fixture.events());
            assert_eq!(editor.preedit, expected);
            assert!(editor.committed.is_empty());
        }
        let events = fixture.events();
        let refused = |event: &String| event.starts_with("request-rejected request=restore");
        assert!(!events.iter().any(refused), "{events:?}");
    }
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn a_frame_left_unfinished_is_closed_while_other_connections_continue() {
    use std::io::{Read, Write};
    let fixture = Fixture::start();
    let mut client = fixture.client();
    let mut editor = Editor::default();
    let mut stalled = std::os::unix::net::UnixStream::connect(&fixture.socket).unwrap();
    send(
        &mut stalled,
        &Request {
            body: Some(request::Body::Hello(Hello {
                min_version: 1,
                max_version: CURRENT_VERSION,
                ..Default::default()
            })),
        },
    )
    .unwrap();
    let welcome: Response = receive(&mut stalled).unwrap();
    assert!(matches!(welcome.body, Some(response::Body::Welcome(_))));
    // Two bytes of a header, then nothing.
    stalled.write_all(&[9, 0]).unwrap();
    stalled.set_read_timeout(Some(FRAME_TIMEOUT * 3)).unwrap();
    let started = Instant::now();
    let mut byte = [0];
    assert_eq!(stalled.read(&mut byte).unwrap(), 0);
    assert!(started.elapsed() < FRAME_TIMEOUT * 2);
    typing(&mut client, &mut editor, "ka");
    assert_eq!(editor.preedit, "か");
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn shortcuts_and_a_rejected_edit_elsewhere_do_not_end_other_compositions() {
    let mut fixture = Fixture::start();
    let mut client = fixture.client();
    let mut editor = Editor::default();
    // A key the frontend leaves to the application while nothing is composed.
    assert!(!client.key(
        Key {
            text: "¥".into(),
            ..Default::default()
        },
        context(),
        true,
        &mut editor
    ));
    typing(&mut client, &mut editor, "ka");
    // Application shortcuts must leave both a reading and a conversion intact.
    let shortcuts = |client: &mut Client<DeadlineStream>, editor: &mut Editor| {
        for (modifiers, text) in [
            (MOD_META, "s"),
            (MOD_META, "V"),
            (MOD_CONTROL, "\u{13}"),
            (MOD_ALT, "f"),
        ] {
            let key = Key {
                text: text.into(),
                modifiers,
                ..Default::default()
            };
            assert_eq!(client.deliver_result(key, context(), editor), Some(false));
            assert!(client.is_connected() && !client.is_held());
        }
    };
    shortcuts(&mut client, &mut editor);
    assert_eq!(editor.preedit, "か");
    // Another frontend's document rejects an edit; only its session ends.
    struct Rejecting;
    impl Document for Rejecting {
        fn apply(&mut self, _: &KeyReply) -> bool {
            false
        }
        fn finish_reading(&mut self, _: &str) -> bool {
            false
        }
    }
    let mut other = fixture.client();
    assert!(other.key(
        Key {
            text: "a".into(),
            ..Default::default()
        },
        context(),
        false,
        &mut Rejecting
    ));
    typing(&mut client, &mut editor, "na");
    assert_eq!(editor.preedit, "かな");
    assert!(press(&mut client, &mut editor, SpecialKey::Enter));
    assert_eq!(editor.committed, "かな");
    typing(&mut client, &mut editor, "nihon");
    assert!(press(&mut client, &mut editor, SpecialKey::Space));
    shortcuts(&mut client, &mut editor);
    assert_eq!(editor.committed, "かな");
    assert!(press(&mut client, &mut editor, SpecialKey::Enter));
    assert_eq!(editor.committed, "かな日本");
    assert!(editor.preedit.is_empty());
    assert!(client.is_connected() && !client.is_held());
    assert!(fixture.engine_is_running());
    // Only the other document rejected its edit. Its one-way ACK can
    // finish after the last reply on this connection.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let failures: Vec<_> = fixture
            .events()
            .into_iter()
            .filter(|e| troubled(e))
            .collect();
        if !failures.is_empty() {
            assert_eq!(failures, ["request-rejected request=ack code=unavailable"]);
            break;
        }
        assert!(Instant::now() < deadline, "missing rejected ACK");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// An engine that converts with a dictionary of two words. Everything it uses
/// of the user's is in a folder of its own.
#[cfg(debug_assertions)]
struct Small {
    root: tempfile::TempDir,
}
#[cfg(debug_assertions)]
impl Small {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("kanade-small-")
            .tempdir_in("/tmp")
            .unwrap();
        let words = "あい\t0\t0\t2\t愛\nあい\t0\t0\t9\t藍\n";
        let dictionary = kanade_converter::Dictionary::parse("1\n0\n", &[words]).unwrap();
        std::fs::write(
            root.path().join("dictionary.knd"),
            dictionary.image().unwrap(),
        )
        .unwrap();
        std::fs::create_dir(root.path().join("data")).unwrap();
        Self { root }
    }
    fn path(&self, name: &str) -> std::path::PathBuf {
        self.root.path().join(name)
    }
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kanade-engine"));
        command
            .env("TMPDIR", self.root.path())
            .env("HOME", self.root.path())
            .env("KANADE_DATA_DIR", self.path("data"))
            .env("KANADE_RUST_DICTIONARY", self.path("dictionary.knd"))
            .env("KANADE_ALLOW_UNSIGNED", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }
    fn connect(&self) -> std::io::Result<Client<DeadlineStream>> {
        Self::connect_to(&self.path("kanade-ime/engine.sock"))
    }
    fn connect_to(socket: &std::path::Path) -> std::io::Result<Client<DeadlineStream>> {
        let stream = std::os::unix::net::UnixStream::connect(socket)?;
        Client::connect(DeadlineStream::new(stream, KEY_TIMEOUT)?)
    }
    /// Starts it and waits until it takes connections.
    fn start(&self) -> Server {
        let mut server = Server(self.command().spawn().unwrap());
        let served = wait_until(Duration::from_secs(30), || {
            assert!(
                server.0.try_wait().unwrap().is_none(),
                "{:?}",
                self.events()
            );
            self.connect().is_ok()
        });
        assert!(served, "{:?}", self.events());
        server
    }
    /// Every log it wrote, by its path from the root.
    fn logs(&self) -> Vec<std::path::PathBuf> {
        let mut found = vec![];
        let mut folders = vec![self.root.path().to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.ends_with("engine-events.log") {
                    found.push(path.strip_prefix(self.root.path()).unwrap().to_owned());
                }
            }
        }
        found
    }
    fn events(&self) -> Vec<String> {
        self.logs()
            .iter()
            .flat_map(|log| {
                let text = std::fs::read_to_string(self.root.path().join(log)).unwrap();
                text.lines()
                    .filter_map(|line| line.splitn(3, ' ').nth(2).map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}
#[cfg(debug_assertions)]
fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}
/// The code a process ends with by itself.
#[cfg(debug_assertions)]
fn exit_code(server: &mut Server, limit: Duration) -> Option<i32> {
    let mut code = None;
    wait_until(limit, || {
        code = server.0.try_wait().unwrap().map(|status| status.code());
        code.is_some()
    });
    code.flatten()
}
#[cfg(debug_assertions)]
fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}
/// Registers one word in a data directory that has none, as the settings
/// application does.
#[cfg(debug_assertions)]
fn register(data: &std::path::Path, reading: &str, value: &str) -> std::path::PathBuf {
    use kanade_session::dictionary::{Edit, NewEntry, prepare, read};
    let profile = data.join("mozc");
    let edit = Edit::Upsert {
        revision: read(&profile, 0).unwrap().revision,
        dictionary_index: None,
        entry_index: None,
        entry: NewEntry {
            reading: reading.into(),
            value: value.into(),
            pos: "noun".into(),
            comment: String::new(),
        },
    };
    prepare(&profile, edit).unwrap().publish().unwrap();
    profile.join("user_dictionary.db")
}
/// Nothing is denied to the administrator.
#[cfg(debug_assertions)]
fn everything_is_allowed() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// The socket lies among temporary files. A clean-up that removes it leaves an
/// engine nobody can connect to, which the system does not tell the engine.
#[cfg(debug_assertions)]
#[test]
fn an_engine_whose_socket_was_removed_ends_and_the_next_one_is_reached() {
    let small = Small::new();
    let mut server = small.start();
    let mut client = small.connect().unwrap();
    let mut editor = Editor::default();
    // Longer than it takes to look at the path, with nobody connecting.
    std::thread::sleep(Duration::from_secs(8));
    assert!(server.0.try_wait().unwrap().is_none());
    small.connect().unwrap();
    std::fs::remove_file(small.path("kanade-ime/engine.sock")).unwrap();
    // A connection that exists goes on. A new one fails.
    typing(&mut client, &mut editor, "a");
    assert_eq!(editor.preedit, "あ");
    let refused = small.connect().err().unwrap();
    assert_eq!(refused.kind(), std::io::ErrorKind::NotFound);
    // A service manager starts an engine again that ends with a failure.
    let code = exit_code(&mut server, Duration::from_secs(30));
    let events = small.events();
    assert_eq!(code, Some(1), "{events:?}");
    let end = ["socket-lost reason=not-found", "fatal-listener-lost"];
    assert!(events.ends_with(&end.map(str::to_owned)), "{events:?}");
    let _next = small.start();
    assert!(client.is_held() || client.needs_transport());
    let stream = std::os::unix::net::UnixStream::connect(small.path("kanade-ime/engine.sock"));
    let stream = DeadlineStream::new(stream.unwrap(), KEY_TIMEOUT).unwrap();
    client.reattach(stream).unwrap();
    typing(&mut client, &mut editor, "i");
    assert_eq!(editor.preedit, "あい");
}

/// A process that may open no more files can take no connection. It says so,
/// does not try without a pause, and ends if that goes on.
#[cfg(all(debug_assertions, target_os = "linux"))]
#[test]
fn an_engine_that_can_take_no_connection_records_it_and_ends_after_a_while() {
    let small = Small::new();
    let mut server = small.start();
    let id = server.0.id();
    // Its lowest unused number. Those below are in use, by connections as
    // well, and no other may be given out from here on.
    let _clients: Vec<_> = (0..3).map(|_| small.connect().unwrap()).collect();
    let open = |number: &u64| {
        let path = format!("/proc/{id}/fd/{number}");
        std::fs::symlink_metadata(path).is_ok()
    };
    let unused = (0..).find(|number| !open(number)).unwrap();
    let limit = libc::rlimit {
        rlim_cur: unused,
        rlim_max: unused,
    };
    let set = unsafe {
        libc::prlimit(
            id as libc::pid_t,
            libc::RLIMIT_NOFILE,
            &limit,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(set, 0);
    let started = Instant::now();
    // The system keeps it waiting; the engine is never handed it.
    let _waiting =
        std::os::unix::net::UnixStream::connect(small.path("kanade-ime/engine.sock")).unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || {
            small
                .events()
                .iter()
                .any(|event| event == "listener-failed")
        }),
        "{:?}",
        small.events()
    );
    let code = exit_code(&mut server, Duration::from_secs(30));
    let events = small.events();
    assert_eq!(code, Some(1), "{events:?}");
    // Ten attempts, each after a longer pause.
    assert!(started.elapsed() >= Duration::from_secs(4));
    let end = ["listener-failed repeated=9", "fatal-listener-lost"];
    assert!(events.ends_with(&end.map(str::to_owned)), "{events:?}");
}

#[cfg(debug_assertions)]
#[test]
fn a_read_only_lock_keeps_out_a_second_engine_and_not_the_first() {
    if everything_is_allowed() {
        return;
    }
    let small = Small::new();
    drop(small.start());
    let lock = small.path("kanade-ime/engine.lock");
    set_mode(&lock, 0o400);
    let mut server = small.start();
    let mut second = Server(small.command().spawn().unwrap());
    assert_eq!(exit_code(&mut second, Duration::from_secs(30)), Some(2));
    assert!(server.0.try_wait().unwrap().is_none());
    small.connect().unwrap();
    let events = small.events();
    let refused = |event: &&String| *event == "fatal-already-running";
    assert_eq!(events.iter().filter(refused).count(), 1, "{events:?}");
}

/// `TMPDIR` names the socket, and with it the engine that a frontend reaches.
/// It says nothing about the data.
#[cfg(debug_assertions)]
#[test]
fn a_second_engine_is_kept_out_of_the_data_wherever_its_socket_is() {
    let small = Small::new();
    let mut server = small.start();
    let elsewhere = small.path("elsewhere");
    let folder = elsewhere.join("kanade-ime");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::create_dir(&folder).unwrap();
    set_mode(&folder, 0o700);
    // Another engine may come to serve this one. It is not for the second.
    let socket = folder.join("engine.sock");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let second = |data: &std::path::Path| {
        let mut command = small.command();
        command
            .env("TMPDIR", &elsewhere)
            .env("KANADE_DATA_DIR", data);
        Server(command.spawn().unwrap())
    };
    let refused = exit_code(&mut second(&small.path("data")), Duration::from_secs(15));
    assert_eq!(refused, Some(2));
    assert!(socket.exists());
    assert!(server.0.try_wait().unwrap().is_none());
    small.connect().unwrap();
    // The data is free again once the first one has ended.
    drop(server);
    let serves = |mut server: Server| {
        let served = wait_until(Duration::from_secs(30), || {
            assert!(server.0.try_wait().unwrap().is_none());
            Small::connect_to(&socket).is_ok()
        });
        assert!(served);
    };
    serves(second(&small.path("data")));
    let events = small.events();
    let refused = |event: &&String| *event == "fatal-already-running";
    assert_eq!(events.iter().filter(refused).count(), 1, "{events:?}");

    // The socket can lie in the data directory itself.
    serves(second(&folder));
}

/// Records that the data directory does not take are kept for this user alone,
/// in a place that tells which directory they belong to only by a hash.
#[cfg(debug_assertions)]
#[test]
fn an_engine_that_cannot_write_its_data_directory_records_it_elsewhere() {
    use std::os::unix::fs::PermissionsExt;
    if everything_is_allowed() {
        return;
    }
    let small = Small::new();
    let data = small.path("data");
    set_mode(&data, 0o500);
    let _server = small.start();
    let events = small.events();
    assert_eq!(events[0], "log-unwritable reason=permission-denied");
    assert_eq!(
        events[1],
        "data-directory-unlocked reason=permission-denied"
    );
    assert!(
        events.iter().any(|event| event == "engine-started"),
        "{events:?}"
    );
    let [log] = &small.logs()[..] else {
        panic!("{:?}", small.logs());
    };
    let folder = small.path(log.parent().unwrap().to_str().unwrap());
    let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    if cfg!(target_os = "macos") {
        assert!(log.starts_with("Library/Logs/Kanade"), "{log:?}");
    } else {
        let name = folder.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("kanade-ime-logs-"), "{log:?}");
    }
    set_mode(&data, 0o700);
}

/// The user was kept from these files when the engine started, and is given
/// access while it runs.
#[cfg(debug_assertions)]
#[test]
fn files_that_could_not_be_opened_at_start_are_read_while_nobody_types() {
    if everything_is_allowed() {
        return;
    }
    let small = Small::new();
    let folder = small.path("data/kanade");
    std::fs::create_dir(&folder).unwrap();
    let settings = folder.join("settings.toml");
    std::fs::write(&settings, "punctuation_method = \"comma_period\"\n").unwrap();
    let learning = folder.join("learning.json");
    let mut store = kanade_learn::Store::default();
    let chosen = kanade_learn::Correction {
        reading: "あい".into(),
        accepted: "藍".into(),
        rejected: None,
        evidence: kanade_learn::Evidence::Weak,
    };
    store.apply(chosen, 1, false).unwrap();
    store.save(&learning).unwrap();
    let words = register(&small.path("data"), "ああ", "登録語");
    for file in [&settings, &learning, &words] {
        set_mode(file, 0o000);
    }
    let _server = small.start();
    let converted = |second: &str| {
        let mut client = small.connect().unwrap();
        let mut editor = Editor::default();
        let ordinary = || Context {
            privacy: Privacy::Normal as i32,
            app: "com.example.Editor".into(),
            ..Default::default()
        };
        let keys = ["a", second].map(|text| Key {
            text: text.into(),
            ..Default::default()
        });
        let specials = [SpecialKey::Space, SpecialKey::Enter].map(|special| Key {
            special: special as i32,
            ..Default::default()
        });
        for key in keys.into_iter().chain(specials) {
            assert!(client.key(key, ordinary(), false, &mut editor));
        }
        editor.committed
    };
    assert_eq!(converted("i"), "愛");
    assert_ne!(converted("a"), "登録語");
    let events = small.events();
    for expected in [
        "settings-unreadable file=settings reason=permission-denied",
        "learning-store-unreadable file=learning reason=permission-denied",
        "user-dictionary-unreadable file=user-dictionary reason=permission-denied",
    ] {
        assert!(events.iter().any(|event| event == expected), "{events:?}");
    }
    for file in [&settings, &learning, &words] {
        set_mode(file, 0o600);
    }
    let recovered = || {
        let events = small.events();
        [
            "settings-recovered",
            "learning-store-recovered",
            "user-dictionary-recovered",
        ]
        .iter()
        .all(|name| events.iter().any(|event| event == name))
    };
    assert!(
        wait_until(Duration::from_secs(30), recovered),
        "{:?}",
        small.events()
    );
    assert_eq!(converted("i"), "藍");
    assert_eq!(converted("a"), "登録語");
}

/// No application or pinned dictionary is needed: a development build opens
/// the dictionary that `KANADE_RUST_DICTIONARY` names.
#[cfg(debug_assertions)]
#[test]
fn rust_process_restores_the_last_acknowledged_cursor_without_replaying_a_key() {
    let dir = tempfile::Builder::new()
        .prefix("kanade-core-")
        .tempdir_in("/tmp")
        .unwrap();
    let dictionary = dir.path().join("dictionary.knd");
    let data = dir.path().join("data");
    let socket = dir.path().join("kanade-ime/engine.sock");
    let start = || {
        let mut process = Server(
            Command::new(env!("CARGO_BIN_EXE_kanade-engine"))
                .env("TMPDIR", dir.path())
                .env("KANADE_DATA_DIR", &data)
                .env("KANADE_RUST_DICTIONARY", &dictionary)
                .env("KANADE_ALLOW_UNSIGNED", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(socket) = std::os::unix::net::UnixStream::connect(&socket) {
                break (process, DeadlineStream::new(socket, KEY_TIMEOUT).unwrap());
            }
            assert!(process.0.try_wait().unwrap().is_none() && Instant::now() < until);
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let dict = kanade_converter::Dictionary::parse("1\n0\n", &["あい\t0\t0\t2\t愛\n"]).unwrap();
    std::fs::write(&dictionary, dict.image().unwrap()).unwrap();
    let (mut first, transport) = start();
    let mut field = Editor::default();
    let mut client = Client::connect(transport).unwrap();
    let letter = |text: &str| Key {
        text: text.into(),
        ..Default::default()
    };
    let command = |special: SpecialKey| Key {
        special: special as i32,
        ..Default::default()
    };
    for k in [
        letter("a"),
        letter("i"),
        command(SpecialKey::Space),
        command(SpecialKey::Enter),
    ] {
        assert!(client.key(k, context(), false, &mut field));
    }
    assert!(field.committed == "愛");
    for k in [letter("a"), letter("u"), command(SpecialKey::Left)] {
        assert!(client.key(k, context(), false, &mut field));
    }
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    assert!(client.key(letter("o"), context(), false, &mut field));
    assert!(client.is_held() && field.preedit == "あう" && field.committed == "愛");
    let (_second, transport) = start();
    client.reattach(transport).unwrap();
    assert!(client.key(letter("i"), context(), false, &mut field));
    assert!(field.preedit == "あいう" && !client.is_held());
    assert!(client.key(command(SpecialKey::Enter), context(), false, &mut field));
    assert!(field.committed == "愛あいう" && field.preedit.is_empty());
}

/// A single engine accepts up to 32 connections. Give each a distinct reading
/// on each round and alternate editing, converting, cancelling and committing.
/// All clients must keep their own state and acknowledge exactly one commit.
#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn simultaneous_connections_keep_edits_and_commits_separate() {
    let events = std::env::var("KANADE_TEST_EVENTS_PER_LOAD")
        .map_or(10_000, |s| s.parse::<usize>().unwrap().max(10_000));
    for count in [1usize, 8, 32] {
        let mut fixture = Fixture::start();
        let clients: Vec<_> = (0..count).map(|_| fixture.client()).collect();
        let barrier = std::sync::Barrier::new(count);
        // At least 10,000 key events per concurrency level, across clients.
        let rounds = events.div_ceil(8 * count);
        std::thread::scope(|scope| {
            for (id, mut client) in clients.into_iter().enumerate() {
                let ready = &barrier;
                scope.spawn(move || {
                    let mut editor = Editor::default();
                    let vowel = ["a", "i", "u", "e", "o"];
                    let kana = ["あ", "い", "う", "え", "お"];
                    ready.wait();
                    for round in 0..rounds {
                        let n = (id + round) % 125;
                        let index = [n / 25, n / 5 % 5, n % 5];
                        let expected = index.map(|i| kana[i]).concat();
                        typing(&mut client, &mut editor, &index.map(|i| vowel[i]).concat());
                        assert!(editor.preedit == expected);
                        assert!(press(&mut client, &mut editor, SpecialKey::Backspace));
                        typing(&mut client, &mut editor, vowel[index[2]]);
                        assert!(press(&mut client, &mut editor, SpecialKey::Space));
                        assert!(press(&mut client, &mut editor, SpecialKey::Escape));
                        assert!(editor.preedit == expected && editor.committed.is_empty());
                        assert!(press(&mut client, &mut editor, SpecialKey::Enter));
                        assert!(editor.committed == expected && editor.preedit.is_empty());
                        assert!(client.is_connected() && !client.is_held());
                        editor.committed.clear();
                    }
                });
            }
        });
        assert!(fixture.engine_is_running());
        assert!(!fixture.events().iter().any(|event| troubled(event)));
    }
}

/// An engine with a dictionary of one word and a command changed by `prepare`.
#[cfg(all(debug_assertions, feature = "fault-injection"))]
fn small_engine(dir: &std::path::Path, prepare: impl FnOnce(&mut Command)) -> Server {
    let dictionary = dir.join("dictionary.knd");
    let words = kanade_converter::Dictionary::parse("1\n0\n", &["あい\t0\t0\t2\t愛\n"]).unwrap();
    std::fs::write(&dictionary, words.image().unwrap()).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_kanade-engine"));
    command
        .env("TMPDIR", dir)
        .env("KANADE_DATA_DIR", dir.join("data"))
        .env("KANADE_RUST_DICTIONARY", &dictionary)
        .env("KANADE_ALLOW_UNSIGNED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    prepare(&mut command);
    Server(command.spawn().unwrap())
}

/// macOS has no supervisor, and the LaunchAgent sees only how the engine ends.
/// One that does not get on therefore ends itself, with a failure. Nothing of
/// it is in the way of the next.
#[cfg(all(debug_assertions, feature = "fault-injection"))]
#[test]
fn an_engine_that_does_not_get_on_ends_with_a_failure_and_says_where() {
    use kanade_engine::server::fault;
    let endless = Duration::from_secs(3600);
    let directory = || {
        tempfile::Builder::new()
            .prefix("kanade-stuck-")
            .tempdir_in("/tmp")
            .unwrap()
    };
    let exit_code = |mut engine: Server| {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = engine.0.try_wait().unwrap() {
                break status.code();
            }
            assert!(Instant::now() < until, "the engine did not end");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let stalled = |dir: &std::path::Path| -> Vec<String> {
        std::fs::read_to_string(dir.join("data/logs/engine-events.log"))
            .unwrap()
            .lines()
            .filter_map(|line| line.splitn(3, ' ').nth(2).map(str::to_owned))
            .filter(|event| event.starts_with("fatal-"))
            .collect()
    };
    // Sixty looks at a start that does not end.
    let dir = directory();
    let engine = small_engine(dir.path(), |command| {
        command
            .env(fault::WATCH_INTERVAL, "50")
            .env(fault::SLOW_START, endless.as_millis().to_string());
    });
    assert_eq!(exit_code(engine), Some(1));
    assert_eq!(
        stalled(dir.path()),
        ["fatal-engine-stalled turn=start elapsed_ms=3000"]
    );

    // Twelve looks at a key whose conversion does not end.
    let dir = directory();
    let connect = |engine: &mut Server| {
        let socket = dir.path().join("kanade-ime/engine.sock");
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(stream) = std::os::unix::net::UnixStream::connect(&socket) {
                break DeadlineStream::new(stream, KEY_TIMEOUT).unwrap();
            }
            assert!(engine.0.try_wait().unwrap().is_none() && Instant::now() < until);
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let mut engine = small_engine(dir.path(), |command| {
        command.env(fault::WATCH_INTERVAL, "250");
    });
    let mut client = Client::connect(connect(&mut engine)).unwrap();
    let mut editor = Editor::default();
    typing(&mut client, &mut editor, "a");
    let stuck = Key {
        text: fault::slow_key("u", endless),
        ..Default::default()
    };
    assert!(client.key(stuck, context(), false, &mut editor));
    assert!(client.is_held() && editor.preedit == "あ");
    assert_eq!(exit_code(engine), Some(1));
    assert_eq!(
        stalled(dir.path()),
        ["fatal-engine-stalled turn=key elapsed_ms=3000"]
    );
    // The next one takes the same socket and data directory. The key that was
    // not answered is not typed again by anyone but the user.
    let mut next = small_engine(dir.path(), |_| {});
    client.reattach(connect(&mut next)).unwrap();
    typing(&mut client, &mut editor, "i");
    assert_eq!(editor.preedit, "あい");
    assert!(press(&mut client, &mut editor, SpecialKey::Enter));
    assert_eq!(editor.committed, "あい");
}
