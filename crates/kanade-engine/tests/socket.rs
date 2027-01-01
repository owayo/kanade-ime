#![cfg(unix)]
mod generated_edits;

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
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(
                server.0.try_wait().unwrap().is_none(),
                "engine exited before accepting connections"
            );
            if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        Self {
            _temp: temp,
            server,
            socket,
        }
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
/// Whether a line of `Fixture::events` is the event `name`, with any details.
fn named(event: &str, name: &str) -> bool {
    event.split(' ').next() == Some(name)
}
/// Whether a record tells of a conversion session that failed or was
/// replaced, or of an engine that could not continue. A start, and a call
/// that answered late and in time, are no such record.
fn troubled(event: &str) -> bool {
    event.starts_with("fatal-")
        || (event.starts_with("worker-")
            && !named(event, "worker-started")
            && !named(event, "worker-call-slow"))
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
    let events = fixture.events();
    assert!(!events.iter().any(|event| troubled(event)), "{events:?}");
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
