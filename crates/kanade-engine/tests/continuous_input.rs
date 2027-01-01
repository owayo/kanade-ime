//! Black-box continuity of one connection to the engine process.
#![cfg(unix)]

use kanade_ipc::{frontend::*, unix::DeadlineStream, *};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct EngineProcess(Child);
impl Drop for EngineProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct Ledger {
    allow_commit: bool,
    commits: usize,
    replies: usize,
    connection: Option<u64>,
    value: String,
}
impl Document for Ledger {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        let connection = reply.revision.as_ref().unwrap().connection;
        if let Some(previous) = self.connection {
            assert_eq!(connection, previous, "a healthy connection was replaced");
        }
        self.connection = Some(connection);
        self.replies += 1;
        if let Some(commit) = &reply.commit {
            assert!(self.allow_commit, "composition committed without Enter");
            self.commits += 1;
            self.value.push_str(&commit.value);
        }
        true
    }
    fn finish_reading(&mut self, _: &str) -> bool {
        panic!("a healthy engine must not trigger fallback insertion");
    }
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn repeated_compositions_keep_the_connection_and_the_engine_process() {
    let repetitions = 4;
    let temporary = tempfile::Builder::new()
        .prefix("kanade-continuity-")
        .tempdir_in("/tmp")
        .unwrap();
    let mut server = EngineProcess(
        Command::new(env!("CARGO_BIN_EXE_kanade-engine"))
            .env("TMPDIR", temporary.path())
            .env("KANADE_DATA_DIR", temporary.path().join("data"))
            .env("KANADE_ALLOW_UNSIGNED", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let socket = temporary.path().join("kanade-ime/engine.sock");
    let deadline = Instant::now() + Duration::from_secs(30);
    // As in the other socket fixtures, use the private socket of the debug
    // engine we just spawned. Keep this connection for the whole test.
    let connection = loop {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "engine exited during startup"
        );
        if let Ok(stream) = std::os::unix::net::UnixStream::connect(&socket) {
            break stream;
        }
        assert!(Instant::now() < deadline, "engine did not open its socket");
        std::thread::sleep(Duration::from_millis(10));
    };
    let stream = DeadlineStream::new(connection, KEY_TIMEOUT).unwrap();
    let mut client = Client::connect(stream).expect("session must open");
    let mut ledger = Ledger::default();
    for _ in 0..repetitions {
        for text in ["k", "a", "n", "a", "d", "e"] {
            assert!(
                client.key(
                    Key {
                        text: text.into(),
                        ..Default::default()
                    },
                    Context {
                        privacy: Privacy::Private as i32,
                        ..Default::default()
                    },
                    false,
                    &mut ledger,
                ),
                "authored input must stay in the IME"
            );
        }
        assert!(client.is_connected());
        // Leave marked text untouched between frames. The server must not
        // mistake inactivity for a partial request or a dead peer.
        std::thread::sleep(Duration::from_millis(150));
        ledger.allow_commit = true;
        assert!(client.key(
            Key {
                special: SpecialKey::Enter as i32,
                ..Default::default()
            },
            Context {
                privacy: Privacy::Private as i32,
                ..Default::default()
            },
            false,
            &mut ledger,
        ));
        ledger.allow_commit = false;
    }
    assert!(server.0.try_wait().unwrap().is_none());
    assert!(client.is_connected());
    assert_eq!(ledger.commits, repetitions);
    assert_eq!(ledger.replies, repetitions * 7);
    assert_eq!(ledger.value, "かなで".repeat(repetitions));
}
