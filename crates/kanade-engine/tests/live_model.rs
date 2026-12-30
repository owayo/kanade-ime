// SPDX-License-Identifier: MIT
//! Real workers, a private Mozc profile and a document that never confirms input.
use kanade_engine::{Engine, config::Config};
use kanade_ipc::{frontend::*, *};
use kanade_learn::service::LearningService;
use kanade_llm::{Service, profile::CATALOG, qualify, service::ProcessSpawner, store};
use kanade_mozc::Mozc;
use std::{io, path::PathBuf, thread::sleep, time::Duration};

struct Local {
    engine: Engine<Mozc>,
    id: u64,
}

impl Transport for Local {
    fn exchange(&mut self, request: &Request) -> io::Result<Response> {
        if let Some(request::Body::Hello(hello)) = &request.body {
            let welcome = self.engine.open(hello).unwrap();
            self.id = welcome.connection;
            return Ok(Response {
                body: Some(response::Body::Welcome(welcome)),
            });
        }
        Ok(self
            .engine
            .handle(self.id, request.clone())
            .unwrap()
            .unwrap())
    }

    fn notify(&mut self, request: &Request) -> io::Result<()> {
        assert!(
            self.engine
                .handle(self.id, request.clone())
                .unwrap()
                .is_none()
        );
        Ok(())
    }
}

#[derive(Default)]
struct Editor {
    page: CandidatePage,
    value: String,
}
impl Document for Editor {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        assert!(reply.commit.is_none());
        self.value = surface(reply.preedit.as_ref().unwrap());
        self.page = reply.candidates.clone().unwrap_or_default();
        true
    }

    fn finish_reading(&mut self, _: &str) -> bool {
        panic!("unexpected recovery")
    }
}

#[test]
#[ignore = "needs the pinned Mozc worker, KANADE_LLM_MODEL and KANADE_LLM_WORKER"]
fn live_conversion_uses_the_model_before_space() {
    let worker = PathBuf::from(std::env::var_os("KANADE_LLM_WORKER").unwrap());
    let path = PathBuf::from(std::env::var_os("KANADE_LLM_MODEL").unwrap());
    let model = &CATALOG[0];
    assert_eq!(store::sha256_file(&path).unwrap(), model.sha256);
    let measurement = qualify::run(&worker, &path, model, |_| {}).unwrap();
    assert_eq!(measurement.verdict(model.profile), store::Reason::None);
    let digest = store::sha256_file(&worker).unwrap();
    let service = Service::new(ProcessSpawner { worker });
    service.activate_qualified(path, model, &digest, |_| panic!("worker changed"));
    let start = std::time::Instant::now();
    while service.health() != kanade_llm::service::Health::Running {
        assert!(start.elapsed() < Duration::from_secs(10));
        sleep(Duration::from_millis(10));
    }
    for (letters, expected) in [
        ("kurumaninorimasu", "車に乗ります"),
        ("zasshininorimasu", "雑誌に載ります"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let learning = LearningService::start(
            temp.path().join("learning.json"),
            temp.path().join("absent.hsd"),
        )
        .unwrap();
        let mozc = Mozc::start(&kanade_mozc::default_worker(), &temp.path().join("mozc")).unwrap();
        let mut engine = Engine::new(mozc, Some(learning));
        engine.configure(Config {
            learning: true,
            llm: true,
            live_conversion: true,
            ..Config::default()
        });
        engine.set_reranker(Some(Box::new(service.clone())));
        let mut client = Client::connect(Local { engine, id: 0 }).unwrap();
        let context = Context {
            app: "kanade.integration.test".into(),
            privacy: Privacy::Normal as i32,
            surrounding_available: true,
            preceding_text: String::new(),
        };
        let mut editor = Editor::default();
        for letter in letters.chars() {
            assert!(client.key(
                Key {
                    text: letter.into(),
                    ..Default::default()
                },
                context.clone(),
                false,
                &mut editor
            ));
        }
        let timer = editor.page.clone();
        assert_ne!(timer.live_delay_ms, 0);
        sleep(Duration::from_millis(u64::from(timer.live_delay_ms) + 10));
        let before = service.scored();
        assert!(matches!(
            client.poll_with_preview(&timer, &mut editor).unwrap(),
            PreviewPoll::Applied
        ));
        assert!(editor.page.refinement_pending);
        assert!(editor.page.items.is_empty());
        let mut replaced = false;
        for _ in 0..CandidatePage::REFINEMENT_POLLS {
            if !editor.page.refinement_pending {
                break;
            }
            sleep(Duration::from_millis(30));
            let page = editor.page.clone();
            match client.poll_with_preview(&page, &mut editor).unwrap() {
                PreviewPoll::Applied => replaced = true,
                PreviewPoll::Candidates(next) => editor.page = next,
                PreviewPoll::Pending => (),
                PreviewPoll::Ignored => panic!("unexpected stale preview"),
            }
        }
        assert!(editor.page.items.is_empty());
        assert!(!editor.page.refinement_pending);
        assert!(service.scored() > before);
        assert!(replaced || editor.page.refinement_outcome() == RefinementOutcome::Evaluated);
        assert!(editor.value == expected);
    }
}
