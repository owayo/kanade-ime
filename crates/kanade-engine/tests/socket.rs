#![cfg(unix)]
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
fn manage(socket: &std::path::Path, action: manage::Action) -> serde_json::Value {
    let stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
    let mut stream = DeadlineStream::new(stream, Duration::from_secs(5)).unwrap();
    send(
        &mut stream,
        &Request {
            body: Some(request::Body::Hello(Hello {
                min_version: 2,
                max_version: 2,
                management_only: true,
            })),
        },
    )
    .unwrap();
    let response: Response = receive(&mut stream).unwrap();
    assert!(matches!(response.body, Some(response::Body::Welcome(w)) if w.connection == 0));
    send(
        &mut stream,
        &Request {
            body: Some(request::Body::Manage(Manage {
                action: action as i32,
                ..Default::default()
            })),
        },
    )
    .unwrap();
    let response: Response = receive(&mut stream).unwrap();
    let Some(response::Body::Management(response)) = response.body else {
        panic!("expected management response");
    };
    serde_json::from_str(&response.json).unwrap()
}
#[test]
#[ignore = "requires the locked worker and a debug engine; mise run contract"]
fn socket_conversion_and_engine_loss_preserve_the_last_applied_reading() {
    let temp = tempfile::Builder::new()
        .prefix("kanade-")
        .tempdir_in("/tmp")
        .unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_kanade-engine"))
            .env("TMPDIR", temp.path())
            .env("KANADE_DATA_DIR", temp.path().join("data"))
            .env("KANADE_MOZC_WORKER", kanade_mozc::default_worker())
            .env("KANADE_ALLOW_UNSIGNED", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let socket = temp.path().join("kanade-ime/engine.sock");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !socket.exists() {
        assert!(Instant::now() < deadline);
        assert!(server.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    let stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    let mut client = Client::connect(DeadlineStream::new(stream, KEY_TIMEOUT).unwrap()).unwrap();
    let mut editor = Editor::default();
    for action in [
        manage::Action::ClearMozcConversion,
        manage::Action::ClearMozcPrediction,
    ] {
        assert_eq!(manage(&socket, action)["cleared"], true);
    }
    // An idle Space belongs to the application. Mozc's standalone Space
    // binding would commit a fullwidth space if it received this key.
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
    let rejected = manage(&socket, manage::Action::ClearMozcPrediction);
    assert_eq!(rejected["cleared"], false);
    assert_eq!(rejected["reason"], "composition_in_progress");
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
#[ignore = "requires the locked worker and a debug engine; mise run contract"]
fn a_dead_worker_is_restarted_when_a_new_connection_opens() {
    let temp = tempfile::Builder::new()
        .prefix("kanade-restart-")
        .tempdir_in("/tmp")
        .unwrap();
    let server = Server(
        Command::new(env!("CARGO_BIN_EXE_kanade-engine"))
            .env("TMPDIR", temp.path())
            .env("KANADE_DATA_DIR", temp.path().join("data"))
            .env("KANADE_MOZC_WORKER", kanade_mozc::default_worker())
            .env("KANADE_ALLOW_UNSIGNED", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let socket = temp.path().join("kanade-ime/engine.sock");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !socket.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let stream = || {
        let socket = std::os::unix::net::UnixStream::connect(&socket)?;
        DeadlineStream::new(socket, KEY_TIMEOUT)
    };
    let connect = || Client::connect(stream()?);
    let mut idle = connect().unwrap();
    let mut first = Editor::default();
    typing(&mut idle, &mut first, "ka");
    assert!(press(&mut idle, &mut first, SpecialKey::Enter));
    let mut composing = connect().unwrap();
    let mut second = Editor::default();
    typing(&mut composing, &mut second, "kan");
    assert_eq!(second.preedit, "かｎ");
    assert!(!idle.needs_transport() && !composing.needs_transport());
    let children = Command::new("pgrep")
        .args(["-P", &server.0.id().to_string()])
        .output()
        .unwrap();
    let children = String::from_utf8(children.stdout).unwrap();
    let pid = children.lines().next().unwrap().parse::<i32>().unwrap();
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    let mut client = loop {
        if let Ok(client) = connect() {
            break client;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut editor = Editor::default();
    assert!(client.key(
        Key {
            text: "a".into(),
            ..Default::default()
        },
        context(),
        false,
        &mut editor
    ));
    assert_eq!(editor.preedit, "あ");
    // The old sessions are gone before either frontend sends another key.
    assert!(idle.needs_transport() && !idle.is_held());
    idle.reattach(stream().unwrap()).unwrap();
    typing(&mut idle, &mut first, "k");
    assert_eq!(first.preedit, "ｋ");
    assert_eq!(first.committed, "か");
    assert!(composing.needs_transport() && composing.is_held());
    composing.reattach(stream().unwrap()).unwrap();
    typing(&mut composing, &mut second, "i");
    assert_eq!(second.preedit, "かに");
    assert!(!composing.is_held());
    assert!(press(&mut composing, &mut second, SpecialKey::Enter));
    assert_eq!(second.committed, "かに");
    assert!(!client.needs_transport() && !idle.needs_transport());
}

#[test]
#[ignore = "requires the locked worker and a debug engine; make contract"]
fn repeated_source_changes_commit_once_and_allow_fresh_composition() {
    let temp = tempfile::Builder::new()
        .prefix("kanade-switch-")
        .tempdir_in("/tmp")
        .unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_kanade-engine"))
            .env("TMPDIR", temp.path())
            .env("KANADE_DATA_DIR", temp.path().join("data"))
            .env("KANADE_MOZC_WORKER", kanade_mozc::default_worker())
            .env("KANADE_ALLOW_UNSIGNED", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let socket = temp.path().join("kanade-ime/engine.sock");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !socket.exists() {
        assert!(Instant::now() < deadline);
        assert!(server.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    for cycle in 0..24 {
        let stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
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
#[ignore = "requires the locked worker and a debug engine; make contract"]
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
            .env("KANADE_MOZC_WORKER", kanade_mozc::default_worker())
            .env("KANADE_ALLOW_UNSIGNED", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let socket = temp.path().join("kanade-ime/engine.sock");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !socket.exists() {
        assert!(Instant::now() < deadline && server.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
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
    let values = || {
        let stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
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
    let await_values = |expected: &[&str]| {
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

/// An engine with the locked worker in a private directory.
struct Fixture {
    _temp: tempfile::TempDir,
    server: Server,
    socket: std::path::PathBuf,
}
impl Fixture {
    fn start() -> Self {
        Self::start_with(|_| {})
    }
    /// Starts with a command changed by `prepare`.
    fn start_with(prepare: impl FnOnce(&mut Command)) -> Self {
        let temp = tempfile::Builder::new()
            .prefix("kanade-keep-")
            .tempdir_in("/tmp")
            .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_kanade-engine"));
        command
            .env("TMPDIR", temp.path())
            .env("KANADE_DATA_DIR", temp.path().join("data"))
            .env("KANADE_MOZC_WORKER", kanade_mozc::default_worker())
            .env("KANADE_ALLOW_UNSIGNED", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        prepare(&mut command);
        let mut server = Server(command.spawn().unwrap());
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
    /// The worker of live input: the child the engine started on its own
    /// profile. A worker that explores sentences is another child of the
    /// engine, on a temporary profile.
    fn worker(&self) -> Option<i32> {
        let profile = self._temp.path().join("data/mozc");
        let children = Command::new("pgrep")
            .args(["-P", &self.server.0.id().to_string(), "-f"])
            .arg(profile)
            .output()
            .unwrap();
        let children = String::from_utf8(children.stdout).unwrap();
        let mut live = children.lines().filter_map(|pid| pid.parse().ok());
        let worker = live.next();
        assert_eq!(live.next(), None, "two workers on the live profile");
        worker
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
/// Whether a record tells of a worker that failed, ended or was replaced.
/// A worker that started, and one that answered late and in time, are no
/// such record.
fn troubled(event: &str) -> bool {
    event.starts_with("worker-")
        && !named(event, "worker-started")
        && !named(event, "worker-call-slow")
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
#[ignore = "requires the locked worker and a debug engine; mise run contract"]
fn a_slow_worker_keeps_its_process_its_connection_and_the_composition() {
    let mut fixture = Fixture::start();
    let mut client = fixture.client();
    let mut editor = Editor::default();
    typing(&mut client, &mut editor, "kan");
    let worker = fixture.worker().unwrap();
    // The worker stops answering for longer than the 40 ms and 50 ms limits
    // that used to end the session, then continues.
    assert_eq!(unsafe { libc::kill(worker, libc::SIGSTOP) }, 0);
    let resume = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(unsafe { libc::kill(worker, libc::SIGCONT) }, 0);
    });
    let started = Instant::now();
    typing(&mut client, &mut editor, "a");
    assert!(started.elapsed() >= Duration::from_millis(150));
    resume.join().unwrap();
    assert_eq!(editor.preedit, "かな");
    assert!(editor.committed.is_empty());
    assert!(client.is_connected() && !client.is_held());
    assert!(!client.needs_transport());
    assert_eq!(fixture.worker(), Some(worker));
    assert!(fixture.engine_is_running());
    assert!(press(&mut client, &mut editor, SpecialKey::Enter));
    assert_eq!(editor.committed, "かな");
    let events = fixture.events();
    assert!(!events.iter().any(|event| troubled(event)), "{events:?}");
}

#[test]
#[ignore = "requires the locked worker and a debug engine; mise run contract"]
fn a_stuck_worker_is_bounded_and_replaced_and_the_reading_is_restored() {
    let mut fixture = Fixture::start();
    let mut client = fixture.client();
    let mut editor = Editor::default();
    // かｎ: the last letter still waits for its vowel.
    typing(&mut client, &mut editor, "kan");
    assert_eq!(editor.preedit, "かｎ");
    let worker = fixture.worker().unwrap();
    assert_eq!(unsafe { libc::kill(worker, libc::SIGSTOP) }, 0);
    let started = Instant::now();
    // The key is used up, within the frontend's limit, and inserts nothing.
    typing(&mut client, &mut editor, "x");
    assert!(started.elapsed() < KEY_TIMEOUT);
    assert!(client.is_held());
    assert!(editor.committed.is_empty());
    assert_eq!(editor.preedit, "かｎ");
    // The engine survives and starts another worker.
    let deadline = Instant::now() + Duration::from_secs(30);
    while fixture.worker().is_none_or(|pid| pid == worker) {
        assert!(Instant::now() < deadline);
        assert!(fixture.engine_is_running());
        std::thread::sleep(Duration::from_millis(20));
    }
    while client.needs_transport() {
        assert!(Instant::now() < deadline);
        if let Ok(stream) = fixture.stream() {
            let _ = client.reattach(stream);
        }
    }
    // The next key restores the reading first. The waiting ｎ still combines.
    typing(&mut client, &mut editor, "i");
    assert!(!client.is_held());
    assert_eq!(editor.preedit, "かに");
    assert!(editor.committed.is_empty());
    assert!(press(&mut client, &mut editor, SpecialKey::Enter));
    assert_eq!(editor.committed, "かに");
    let events = fixture.events();
    // The record names the call that met its limit.
    assert!(
        events
            .iter()
            .any(|event| named(event, "worker-call-timed-out")
                && event.contains(" call=send-key result=timed-out elapsed_ms=")),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| named(event, "worker-restarted")),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|event| event.starts_with("fatal-")),
        "{events:?}"
    );
}

/// The worker that replaces a stuck one is slow as well, as a cold process on
/// a loaded machine is: the sync that ends its first configuration answers
/// after 1.5 seconds. That is longer than an ordinary call may take and far
/// shorter than a start may. The same would hold for the two workers after it.
#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "requires the locked worker and a debug engine; mise run contract"]
fn a_slow_replacement_worker_is_waited_for_and_the_reading_is_restored() {
    use kanade_mozc::fault;
    let faults = tempfile::tempdir().unwrap();
    let record = faults.path().join("held");
    let mut fixture = Fixture::start_with(|command| {
        command
            .env(fault::SLOW_CONFIGURATION, "2-4:1500")
            .env(fault::RECORD, &record);
    });
    let mut client = fixture.client();
    let mut editor = Editor::default();
    // かｎ: the last letter still waits for its vowel.
    typing(&mut client, &mut editor, "kan");
    assert_eq!(editor.preedit, "かｎ");
    let worker = fixture.worker().unwrap();
    assert_eq!(unsafe { libc::kill(worker, libc::SIGSTOP) }, 0);
    let started = Instant::now();
    // The key is used up, within the frontend's limit, and inserts nothing.
    typing(&mut client, &mut editor, "x");
    assert!(started.elapsed() < KEY_TIMEOUT);
    assert!(client.is_held());
    assert!(editor.committed.is_empty());
    assert_eq!(editor.preedit, "かｎ");
    // The engine waits for the slow replacement. It neither gives up on it
    // and starts a third worker, nor ends.
    let deadline = Instant::now() + Duration::from_secs(30);
    let replaced = |fixture: &Fixture| {
        let events = fixture.events();
        events.iter().any(|event| named(event, "worker-restarted"))
    };
    while fixture.engine_is_running() && !replaced(&fixture) {
        assert!(Instant::now() < deadline, "{:?}", fixture.events());
        std::thread::sleep(Duration::from_millis(20));
    }
    let gave_up =
        |event: &String| named(event, "worker-restart-failed") || event.starts_with("fatal-");
    let events = fixture.events();
    assert!(fixture.engine_is_running(), "the engine ended: {events:?}");
    assert!(!events.iter().any(gave_up), "{events:?}");
    // The same frontend opens a new connection. Its next key restores the
    // reading first, and the waiting ｎ still combines. The key that failed is
    // not typed again by anyone but the user.
    while client.needs_transport() {
        assert!(Instant::now() < deadline);
        if let Ok(stream) = fixture.stream() {
            let _ = client.reattach(stream);
        }
    }
    typing(&mut client, &mut editor, "i");
    assert!(!client.is_held());
    assert_eq!(editor.preedit, "かに");
    assert!(editor.committed.is_empty());
    assert!(press(&mut client, &mut editor, SpecialKey::Enter));
    assert_eq!(editor.committed, "かに");
    assert!(editor.preedit.is_empty());
    // One engine process throughout, and one replacement of its worker.
    assert!(fixture.engine_is_running());
    let events = fixture.events();
    let count = |name: &str| events.iter().filter(|event| named(event, name)).count();
    assert_eq!(count("engine-started"), 1, "{events:?}");
    assert_eq!(count("worker-call-timed-out"), 1, "{events:?}");
    assert_eq!(count("request-rejected"), 1, "{events:?}");
    assert!(
        events
            .iter()
            .any(|event| event == "request-rejected request=key code=unavailable"),
        "{events:?}"
    );
    assert_eq!(count("worker-restarted"), 1, "{events:?}");
    assert!(!events.iter().any(gave_up), "{events:?}");
    assert!(fixture.worker().is_some_and(|pid| pid != worker));
    // The delay was met, once, by the second worker.
    assert_eq!(
        std::fs::read_to_string(&record).unwrap(),
        "worker=2 delay_ms=1500\n"
    );
}

#[test]
#[ignore = "requires the locked worker and a debug engine; mise run contract"]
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
#[ignore = "requires the locked worker and a debug engine; mise run contract"]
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
#[ignore = "requires the locked worker and a debug engine; mise run contract"]
fn shortcuts_and_a_rejected_edit_elsewhere_do_not_restart_the_worker() {
    let mut fixture = Fixture::start();
    let mut client = fixture.client();
    let mut editor = Editor::default();
    let worker = fixture.worker().unwrap();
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
    assert_eq!(fixture.worker(), Some(worker));
    assert!(fixture.engine_is_running());
    let events = fixture.events();
    assert!(!events.iter().any(|event| troubled(event)), "{events:?}");
}

/// No external worker, application, or downloaded dictionary is needed.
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
                .env("KANADE_MOZC_WORKER", dir.path().join("absent"))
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
    assert!(!data.join("mozc").exists());
}
