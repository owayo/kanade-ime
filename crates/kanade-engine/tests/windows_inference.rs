// SPDX-License-Identifier: MIT
//! The inference worker of the local model when no memory is left for it, on
//! Windows: the engine with its converter, the real inference worker and the
//! registered model. A limit on what a process may commit stands for
//! a machine that has no memory to spare. The test starts its own engine on
//! a private endpoint with a temporary data directory, so an installed
//! engine and its model are never reached.
#![cfg(windows)]
mod engine_events;
mod windows_support;

use engine_events::troubled;
use kanade_ipc::{
    frontend::{Client, Document},
    windows::Pipe,
    *,
};
use kanade_llm::{
    profile::{self, CATALOG},
    qualify::{self, Measurement},
    store::{self, Evidence, Install, Stamp},
};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows_support::{Engine, MemoryLimit, children, leaves_crash_records, terminate, wait_until};

const INFERENCE: &str = "kanade-llm-worker.exe";
/// More than the runtime takes to load the model, and less than the worker
/// takes with the tables that it reads after that. The worker therefore
/// fails in an allocation of its own.
const TOO_LITTLE_MB: usize = 80;

/// Puts the registered model into a data directory as an import and a
/// measurement leave it: the file, the consent to its current terms and a
/// passing measurement by this worker. The engine then serves the model from
/// its start, and nothing here depends on how fast this machine scores.
fn installed(data: &Path, source: &Path, worker: &Path) {
    let model = &CATALOG[0];
    let directory = data.join("kanade/llm");
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("model.gguf");
    std::fs::copy(source, &file).unwrap();
    let install = Install {
        schema: 1,
        model: model.id.into(),
        sha256: model.sha256.into(),
        size: model.size,
        license: model.license.into(),
        terms_sha256: profile::terms_sha256(model),
        accepted_at: store::now(),
        stamp: Stamp::of(&file).unwrap(),
    };
    let write = |name: &str, record: String| std::fs::write(directory.join(name), record).unwrap();
    write("install.json", serde_json::to_string(&install).unwrap());
    let count = qualify::ranking_count(model.profile);
    let measurement = Measurement {
        tokenizer_cases: qualify::parity_count(model.profile),
        tokenizer_mismatches: 0,
        ranking_cases: count,
        ranking_top1: count,
        ranking_unscored: 0,
        unstable: 0,
        bound_failures: 0,
        p50_ms: 20,
        p95_ms: 40,
        max_ms: 60,
    };
    let evidence = Evidence::new(model, store::sha256_file(worker).unwrap(), measurement);
    write(
        "qualification.json",
        serde_json::to_string(&evidence.seal()).unwrap(),
    );
    std::fs::write(data.join("kanade/settings.toml"), "llm = true\n").unwrap();
}

#[derive(Default)]
struct Editor {
    page: CandidatePage,
    commits: usize,
    /// How many conversions were begun.
    rounds: u32,
}
impl Document for Editor {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        self.page = reply.candidates.clone().unwrap_or_default();
        self.commits += usize::from(reply.commit.is_some());
        true
    }
    fn finish_reading(&mut self, _: &str) -> bool {
        panic!("the engine disconnected");
    }
}
/// The text before the phrase, another one for every conversion. The
/// service keeps its answers to the requests it has seen, and a request
/// that it knows does not reach the worker.
fn preceding(round: u32) -> String {
    const DIGITS: [char; 10] = ['〇', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    let number: String = round
        .to_string()
        .chars()
        .filter_map(|digit| digit.to_digit(10))
        .map(|digit| DIGITS[digit as usize])
        .collect();
    format!("第{number}回の集まりは市民ホールで有名な作家の")
}
/// Converts one phrase after other text and commits it. Returns how the
/// comparison of its candidates ended; the conversion itself must succeed.
fn convert(client: &mut Client<Pipe>, editor: &mut Editor) -> RefinementOutcome {
    editor.rounds += 1;
    let before = preceding(editor.rounds);
    let context = || Context {
        app: "kanade.integration.test".into(),
        privacy: Privacy::Normal as i32,
        surrounding_available: true,
        preceding_text: before.clone(),
    };
    let special = |key: SpecialKey| Key {
        special: key as i32,
        ..Default::default()
    };
    for letter in "kouenwokiku".chars() {
        let key = Key {
            text: letter.into(),
            ..Default::default()
        };
        assert!(client.key(key, context(), false, editor));
    }
    assert!(client.key(special(SpecialKey::Space), context(), false, editor));
    assert!(!editor.page.items.is_empty(), "no candidates");
    let mut page = editor.page.clone();
    let until = Instant::now() + Duration::from_millis(900);
    while page.refinement_pending && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(40));
        if let Some(refined) = client.poll_candidates(&page).unwrap() {
            page = refined;
        }
    }
    let outcome = if page.refinement_pending {
        RefinementOutcome::TimedOut
    } else {
        page.refinement_outcome()
    };
    let commits = editor.commits;
    assert!(client.key(special(SpecialKey::Enter), context(), false, editor));
    assert_eq!(editor.commits, commits + 1);
    outcome
}
/// A limit under which the runtime cannot load the model at all: what
/// fails is an allocation of the runtime, not one of the worker.
const TOO_LITTLE_FOR_THE_RUNTIME_MB: [usize; 2] = [40, 20];

fn required(name: &str) -> PathBuf {
    let value = std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set"));
    PathBuf::from(value)
}

#[test]
#[ignore = "requires the pinned dictionary, a debug engine, the inference worker (KANADE_LLM_WORKER) and the model (KANADE_LLM_MODEL)"]
fn an_inference_worker_without_memory_is_recorded_and_waited_for_and_conversion_goes_on() {
    let worker = required("KANADE_LLM_WORKER");
    let model = required("KANADE_LLM_MODEL");
    let engine = Engine::start_prepared(
        "no-memory",
        |data| installed(data, &model, &worker),
        |command| {
            use std::os::windows::process::CommandExt;
            // CREATE_DEFAULT_ERROR_MODE, which a program gets at sign-in.
            command
                .env("KANADE_LLM_WORKER", &worker)
                .creation_flags(0x0400_0000);
        },
    );
    let inference = || -> Vec<String> {
        let events = engine.events();
        let of_inference = |event: &&String| event.starts_with("inference-");
        events.iter().filter(of_inference).cloned().collect()
    };
    let count = |name: &str| {
        inference()
            .iter()
            .filter(|event| event.split(' ').next() == Some(name))
            .count()
    };
    // The model is served from the start of the engine.
    assert!(
        wait_until(Duration::from_secs(60), || {
            count("inference-worker-started") == 1
        }),
        "{:?}",
        engine.events()
    );
    let mut client = engine.client().unwrap();
    let mut editor = Editor::default();
    let evaluated = |client: &mut Client<Pipe>, editor: &mut Editor| {
        wait_until(Duration::from_secs(30), || {
            convert(client, editor) == RefinementOutcome::Evaluated
        })
    };
    assert!(evaluated(&mut client, &mut editor), "{:?}", engine.events());

    // From here on a process that the engine creates gets too little memory
    // for the model. The worker that serves ends, as one does that a system
    // out of memory ended.
    let limit = MemoryLimit::on(engine.id(), TOO_LITTLE_MB);
    let [served] = children(engine.id(), INFERENCE)[..] else {
        panic!("expected one inference worker");
    };
    // A crash record would hold the text it is given to score.
    assert!(!leaves_crash_records(served));
    assert!(children(served, "conhost.exe").is_empty());
    assert_eq!(windows_support::console_windows(&[served]), 0);
    terminate(served);
    // Conversions go on, one after the other. The first meets the worker
    // that is gone; a second after that the next one starts another, which
    // cannot get its memory.
    let mut outcomes = vec![];
    let mut convert_until = |done: &dyn Fn() -> bool, client: &mut Client<Pipe>| {
        let deadline = Instant::now() + Duration::from_secs(40);
        while !done() {
            assert!(Instant::now() < deadline, "{:?}", engine.events());
            outcomes.push(convert(client, &mut editor));
            std::thread::sleep(Duration::from_millis(150));
        }
    };
    // The record of the exit is the last thing written for a worker that
    // failed: the process has ended by then.
    convert_until(&|| count("inference-worker-exited") == 2, &mut client);
    let gone = wait_until(Duration::from_secs(5), || {
        children(engine.id(), INFERENCE).is_empty()
    });
    assert!(gone, "{:?}", inference());
    // Memory is to be had again. Nothing is started for that: the service
    // waits ten seconds after its second failure in a row, and then for a
    // conversion that asks.
    limit.set(None);
    convert_until(&|| count("inference-worker-started") == 2, &mut client);
    // The model is served again, without anything the user did.
    assert!(evaluated(&mut client, &mut editor), "{:?}", engine.events());

    // The wait, as the log tells it: from the exit of the worker that had
    // no memory to the moment the next start began, which is the time of
    // its record less the time the start took. A record carries the second
    // it was made in, so each of the two can be a second off.
    let log = engine.log();
    let second_of = |part: &str| -> u64 {
        let line = log.lines().find(|line| line.contains(part));
        let line = line.unwrap_or_else(|| panic!("no record of {part}: {log}"));
        line.split(' ').next().unwrap().parse().unwrap()
    };
    let left_at = second_of("inference-worker-exited code=12");
    let ready_at = second_of(" attempt=3");
    let took: u64 = inference()
        .last()
        .and_then(|event| {
            event
                .split(' ')
                .nth(1)?
                .strip_prefix("elapsed_ms=")?
                .parse()
                .ok()
        })
        .expect("the start says how long it took");
    let waited = (ready_at - left_at) * 1000 - took.min((ready_at - left_at) * 1000);
    assert!(waited >= 9_000, "{waited} ms: {:?}", inference());

    let events = inference();
    let [started, gone, ended, refused, left, again] = &events[..] else {
        panic!("{events:?}");
    };
    assert!(started.starts_with("inference-worker-started elapsed_ms="));
    assert!(!started.contains("attempt="), "{started}");
    // The call that met the worker which was ended from outside, and the
    // exit code that it was given. A conversion has its candidates scored or
    // the whole text searched, whichever comes first.
    let met = ["score", "search"].iter().any(|call| {
        ["write-io", "read-eof"].iter().any(|how| {
            gone.starts_with(&format!("inference-call-failed call={call} result={how} "))
        })
    });
    assert!(met, "{gone}");
    assert_eq!(ended, "inference-worker-exited code=1");
    // The worker that could not get its memory closed its pipe while it
    // loaded the model, and left with the exit code kept for that.
    assert!(
        refused.starts_with("inference-call-failed call=load result=read-eof "),
        "{refused}"
    );
    assert_eq!(left, "inference-worker-exited code=12");
    // The start that worked was the third attempt in a row.
    assert!(
        again.starts_with("inference-worker-started elapsed_ms=") && again.ends_with(" attempt=3"),
        "{again}"
    );
    // While the service waited, conversions were told that nothing was
    // compared. None of them asked the user for the settings.
    assert!(
        outcomes.contains(&RefinementOutcome::Unavailable),
        "{outcomes:?}"
    );
    assert!(
        !outcomes.contains(&RefinementOutcome::SetupRequired),
        "{outcomes:?}"
    );
    // The engine must survive the inference failure.
    assert!(engine.running());
    let events = engine.events();
    assert!(!events.iter().any(|event| troubled(event)), "{events:?}");
    let engines = |event: &&String| *event == "engine-started";
    assert_eq!(events.iter().filter(engines).count(), 1, "{events:?}");
}

/// The engine hands its own mode down to the worker. The worker does not rely
/// on that: whoever starts it, it leaves no record of what it scores.
#[test]
#[ignore = "requires the inference worker (KANADE_LLM_WORKER)"]
fn an_inference_worker_on_its_own_leaves_no_crash_record() {
    use std::{
        io::Read,
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };
    let mut worker = Command::new(required("KANADE_LLM_WORKER"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // CREATE_NO_WINDOW and CREATE_DEFAULT_ERROR_MODE.
        .creation_flags(0x0800_0000 | 0x0400_0000)
        .spawn()
        .unwrap();
    // It has greeted, and now waits for a request.
    let mut greeting = [0; 1];
    let output = worker.stdout.as_mut().unwrap();
    output.read_exact(&mut greeting).unwrap();
    let recorded = leaves_crash_records(worker.id());
    worker.kill().unwrap();
    worker.wait().unwrap();
    assert!(!recorded);
}

/// The runtime takes its memory through the C library and checks little of
/// it. Under these limits it used to end in an abort or in a write through
/// a null pointer, which error reporting held on to for 14 to 20 seconds.
/// The worker makes such a request end the process as its own do.
#[test]
#[ignore = "requires the inference worker (KANADE_LLM_WORKER) and the model (KANADE_LLM_MODEL)"]
fn a_runtime_without_memory_ends_the_worker_as_the_workers_own_requests_do() {
    use kanade_llm::{
        limits,
        process::{Failure, Worker},
    };
    let worker = required("KANADE_LLM_WORKER");
    let model = required("KANADE_LLM_MODEL");
    for megabytes in TOO_LITTLE_FOR_THE_RUNTIME_MB {
        // This process is small enough to live under the limit. The worker
        // is created under it and stays there.
        let limit = MemoryLimit::on(std::process::id(), megabytes);
        let mut process = Worker::spawn(&worker).expect("the worker greets");
        let began = Instant::now();
        let loaded = process.load(&model, &CATALOG[0], limits::THREADS);
        let took = began.elapsed();
        drop(limit);
        assert_eq!(
            loaded.err(),
            Some(Failure::OutOfMemory),
            "under {megabytes} MB"
        );
        assert!(!process.alive());
        // It left at once: nothing held on to it.
        assert!(
            took < Duration::from_secs(5),
            "{took:?} under {megabytes} MB"
        );
    }
}
