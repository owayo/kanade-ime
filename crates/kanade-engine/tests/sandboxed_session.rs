// SPDX-License-Identifier: MIT
//! A process in a sandbox converts, and gets nothing that the user typed or
//! registered elsewhere. The frontend here claims an ordinary field of an
//! application that learns, as such a process may.
use kanade_engine::{Engine, Origin, config::Config, rust_backend::RustBackend};
use kanade_ipc::*;
use kanade_learn::service::LearningService;
use std::{collections::BTreeMap, path::Path, sync::Arc};

/// How long a test waits for the learning thread when it is not about that
/// wait. Beside many other writers a synced write can outlast the five
/// seconds of a request.
const PATIENT: std::time::Duration = std::time::Duration::from_secs(60);

const APP: &str = "editor";

struct Frontend {
    policy: LearningPolicy,
    revision: Revision,
    seq: u64,
}
impl Frontend {
    fn open(engine: &mut Engine<RustBackend>, origin: Origin) -> Self {
        let welcome = engine.open_from(&Hello::for_input(), origin).unwrap();
        Self {
            policy: welcome.learning_policy.unwrap(),
            revision: Revision {
                connection: welcome.connection,
                context: 1,
                composition: 0,
            },
            seq: 0,
        }
    }
    /// Types letters, digits and, for a space, the Space key. Every edit is
    /// acknowledged. Returns the last reply.
    fn keys(&mut self, engine: &mut Engine<RustBackend>, keys: &str) -> KeyReply {
        let mut last = KeyReply::default();
        for letter in keys.chars() {
            let mut key = Key::default();
            if letter == ' ' {
                key.special = SpecialKey::Space as i32;
            } else {
                key.text = letter.into();
            }
            self.seq += 1;
            let request = request::Body::Key(KeyRequest {
                revision: Some(self.revision),
                event_seq: self.seq,
                key: Some(key),
                context: Some(Context {
                    privacy: Privacy::Normal as i32,
                    app: APP.into(),
                    ..Default::default()
                }),
                passed_through: false,
            });
            let connection = self.revision.connection;
            let mut send = |body| engine.handle(connection, Request { body: Some(body) });
            let Some(response::Body::Key(reply)) = send(request).unwrap().unwrap().body else {
                panic!("key reply required");
            };
            self.revision = reply.revision.unwrap();
            let ack = Ack {
                revision: reply.revision,
                event_seq: self.seq,
                applied: true,
            };
            assert_eq!(send(request::Body::Ack(ack)), Ok(None));
            last = reply;
        }
        last
    }
}
fn values(reply: &KeyReply) -> Vec<String> {
    let page = reply.candidates.iter();
    page.flat_map(|page| page.items.iter().map(|item| item.value.clone()))
        .collect()
}
/// One approved project whose term is for `APP`.
fn project(folder: &Path) -> Arc<kanade_indexer::Catalog> {
    use kanade_indexer::{Catalog, Generation, Project, Registry, Term, write_json};
    let project = Project {
        id: "sample".into(),
        approval: 0,
        root: folder.into(),
        apps: vec![APP.into()],
        enabled: true,
        monitoring: false,
        directory_binding: None,
        readings: Default::default(),
    };
    Registry {
        revision: 0,
        projects: vec![project],
    }
    .save(folder)
    .unwrap();
    let term = Term {
        reading: "かなで".into(),
        value: "奏IME".into(),
    };
    let generation = Generation {
        generation: 1,
        approval: 0,
        files: BTreeMap::from([("sample.rs".into(), vec![term])]),
    };
    write_json(&folder.join("sample/generation-1.json"), &generation).unwrap();
    write_json(&folder.join("sample/current.json"), &1u64).unwrap();
    Arc::new(Catalog::load(folder).unwrap())
}

/// Where the system does not tell the program of a connection, it may be any
/// that the user excluded.
#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn an_unknown_program_learns_only_where_nothing_is_excluded() {
    for (excluded, learned) in [(vec![], 1), (vec!["excluded".to_owned()], 0)] {
        let temp = tempfile::tempdir().unwrap();
        let learning = LearningService::start(
            temp.path().join("learning.json"),
            temp.path().join("absent.hsd"),
        )
        .unwrap();
        let backend = RustBackend::open_default().unwrap();
        let mut engine = Engine::new(backend, Some(learning.clone()));
        engine.configure(Config {
            learning_excluded_apps: excluded,
            ..Default::default()
        });
        let unknown = Origin::Desktop {
            program: Some(String::new()),
        };
        let mut frontend = Frontend::open(&mut engine, unknown);
        assert_eq!(frontend.policy.enabled, learned == 1);
        let offered = values(&frontend.keys(&mut engine, "kami "));
        let commit = frontend.keys(&mut engine, "3").commit.unwrap();
        assert_eq!(commit.value, offered[2]);
        learning.flush_with_timeout(PATIENT).unwrap();
        assert_eq!(
            learning.read(|store| store.records().count()),
            Some(learned)
        );
    }
}

#[test]
#[ignore = "requires the pinned dictionary; cargo xtask contract"]
fn a_sandboxed_session_neither_gets_nor_adds_what_the_user_typed_elsewhere() {
    let temp = tempfile::tempdir().unwrap();
    let learning = LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap();
    let recorded = || {
        learning.flush_with_timeout(PATIENT).unwrap();
        let records =
            learning.read(|store| serde_json::to_value(store.records().collect::<Vec<_>>()));
        records.unwrap().unwrap()
    };
    let backend = RustBackend::open_default().unwrap();
    let mut engine = Engine::new(backend, Some(learning.clone()));
    engine.configure(Config {
        learning_excluded_apps: vec!["excluded".into()],
        project_dictionary: true,
        ..Default::default()
    });
    engine.set_projects(project(&temp.path().join("projects")));

    let mut typing = Frontend::open(&mut engine, Origin::default());
    let offered = values(&typing.keys(&mut engine, "kami "));
    let (first, chosen) = (offered[0].clone(), offered[2].clone());
    let commit = typing.keys(&mut engine, "3").commit.unwrap();
    assert_eq!(commit.value, chosen);
    let learned = recorded();
    assert_eq!(learned.as_array().unwrap().len(), 1);

    // What a new session of the desktop is given shows what there is to get.
    let mut desktop = Frontend::open(&mut engine, Origin::default());
    assert_eq!(desktop.policy.excluded_apps, ["excluded"]);
    assert!(desktop.policy.enabled);
    let suggested = desktop.keys(&mut engine, "kami").candidates;
    assert!(suggested.is_some_and(|page| page.suggestion && !page.items.is_empty()));
    assert_eq!(values(&desktop.keys(&mut engine, " "))[0], chosen);
    desktop.keys(&mut engine, "1");
    assert!(values(&desktop.keys(&mut engine, "kanade ")).contains(&"奏IME".into()));
    let learned = recorded();

    let mut sandbox = Frontend::open(&mut engine, Origin::Sandbox);
    assert_eq!(sandbox.policy, LearningPolicy::default());
    assert_eq!(sandbox.keys(&mut engine, "kami").candidates, None);
    let offered = values(&sandbox.keys(&mut engine, " "));
    assert_eq!(offered[0], first);
    let commit = sandbox.keys(&mut engine, "2").commit.unwrap();
    assert_eq!(commit.value, offered[1]);
    assert!(!values(&sandbox.keys(&mut engine, "kanade ")).contains(&"奏IME".into()));
    assert_eq!(recorded(), learned);
    // Nor has the sandbox changed what the desktop is given.
    let mut desktop = Frontend::open(&mut engine, Origin::default());
    assert_eq!(values(&desktop.keys(&mut engine, "kami "))[0], chosen);
}
