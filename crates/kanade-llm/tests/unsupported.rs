// SPDX-License-Identifier: MIT
//! A worker that cannot run on the processor of this machine, as the engine
//! meets it: the process ends before it greets, with the exit code of its
//! own check or because the system ended it for an instruction.
//!
//! The program is its own worker. The manager starts a worker by its path,
//! with no arguments and no environment, so a copy of this program learns
//! from its file name how it is to end. No model and no inference runtime
//! take part, and the processor of the machine that runs the test is fine.
use kanade_llm::{
    Manager, Rerank, cpu,
    manager::{Activation, ImportRequest, JobPhase, Lifecycle, StartResult},
    memory,
    process::{Failure, Worker},
    profile::{self, CATALOG},
    store::{Install, Stamp},
};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::exit,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

/// The system ends it for an instruction that the processor does not have.
const ILLEGAL: &str = "illegal-instruction";
/// It looked at the processor itself and left.
const LEFT: &str = "unsupported";
/// It could not get memory.
const EXHAUSTED: &str = "exhausted";
/// It ends for a reason of its own.
const ENDED: &str = "ended";

fn play(part: &str) -> ! {
    match part {
        ILLEGAL => illegal(),
        LEFT => exit(cpu::EXIT_UNSUPPORTED),
        EXHAUSTED => exit(memory::EXIT_OUT_OF_MEMORY),
        _ => exit(3),
    }
}
/// Windows gives such a program this exit code. Nothing faults here: a fault
/// could be reported, which `docs/adr/0021-crash-records.md` rules out.
#[cfg(windows)]
fn illegal() -> ! {
    exit(0xC000_001D_u32 as i32)
}
#[cfg(unix)]
fn illegal() -> ! {
    // SAFETY: plain calls that concern this process only. It leaves no core.
    unsafe {
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        libc::setrlimit(libc::RLIMIT_CORE, &none);
        libc::raise(libc::SIGILL);
    }
    exit(4)
}

/// One copy of this program for each way to end, in a directory of its own.
/// All are made before anything starts a process: a file that is still open
/// for writing in a process being created cannot be run on Unix.
struct Workers(tempfile::TempDir);
impl Workers {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let program = std::env::current_exe().unwrap();
        for part in [ILLEGAL, LEFT, EXHAUSTED, ENDED] {
            std::fs::create_dir(directory.path().join(part)).unwrap();
            std::fs::copy(&program, worker_in(directory.path(), part)).unwrap();
        }
        Self(directory)
    }
    fn path(&self, part: &str) -> PathBuf {
        worker_in(self.0.path(), part)
    }
    /// How often the worker of this part was started.
    fn starts(&self, part: &str) -> usize {
        // Everything in its directory but the program is a mark it left.
        std::fs::read_dir(self.0.path().join(part)).unwrap().count() - 1
    }
}
fn worker_in(directory: &Path, part: &str) -> PathBuf {
    let name = format!("{part}{}", std::env::consts::EXE_SUFFIX);
    directory.join(part).join(name)
}

/// The records and the file that an import of the registered model leaves.
/// The file only has to look untouched: no worker gets to read it.
fn install(directory: &Path) {
    let model = &CATALOG[0];
    std::fs::create_dir_all(directory).unwrap();
    let file = directory.join("model.gguf");
    std::fs::write(&file, b"stands in for the model").unwrap();
    let install = Install {
        schema: 1,
        model: model.id.into(),
        sha256: model.sha256.into(),
        size: model.size,
        license: model.license.into(),
        terms_sha256: profile::terms_sha256(model),
        accepted_at: 1_700_000_000,
        stamp: Stamp::of(&file).unwrap(),
    };
    let record = serde_json::to_vec(&install).unwrap();
    std::fs::write(directory.join("install.json"), record).unwrap();
}
/// Names and contents of everything in the model's directory.
fn files(directory: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, std::fs::read(entry.path()).unwrap())
        })
        .collect();
    files.sort();
    files
}
/// The status once the records were read and no job is under way.
fn settled(manager: &Manager) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let status = manager.status();
        let busy = status
            .job
            .is_some_and(|job| !matches!(job.phase, JobPhase::Done | JobPhase::Failed));
        if status.state != Lifecycle::Loading && !busy {
            return serde_json::to_value(status).unwrap();
        }
        assert!(Instant::now() < deadline, "the manager did not settle");
        std::thread::sleep(Duration::from_millis(5));
    }
}
/// What the engine hands over to save the setting as on, counting how often
/// that was asked for.
fn switch_on(manager: &Manager, asked: &Arc<AtomicU32>) -> Option<Activation> {
    let (manager, asked) = (manager.clone(), asked.clone());
    Some(Box::new(move || {
        asked.fetch_add(1, Ordering::SeqCst);
        manager.set_enabled(true);
        Ok(())
    }))
}

fn a_start_tells_such_a_worker_from_one_that_ended_otherwise(workers: &Workers) {
    for (part, failure) in [
        (ILLEGAL, Failure::Unsupported),
        (LEFT, Failure::Unsupported),
        (EXHAUSTED, Failure::OutOfMemory),
        (ENDED, Failure::Closed),
    ] {
        let ended = Worker::spawn(&workers.path(part)).err();
        assert_eq!(ended, Some(failure), "{part}");
    }
}

/// The state after a job that found out. The setting stays off, and no
/// conversion asks for the settings.
fn refused(manager: &Manager, asked: &AtomicU32, part: &str) -> serde_json::Value {
    let status = settled(manager);
    assert_eq!(status["job"]["error"], "runtime_unsupported", "{part}");
    assert_eq!(status["enabled"], false, "{part}");
    assert_eq!(asked.load(Ordering::SeqCst), 0, "{part}");
    assert_eq!(status["runtime"], "unsupported", "{part}");
    assert!(!manager.service().setup_required(), "{part}");
    status
}

fn an_import_copies_and_saves_nothing_for_it(workers: &Workers) {
    for part in [ILLEGAL, LEFT] {
        let data = tempfile::tempdir().unwrap();
        let directory = data.path().join("llm");
        let asked = Arc::new(AtomicU32::new(0));
        // The source is not the registered model, and nobody gets to find
        // that out.
        let source = data.path().join("source.gguf");
        std::fs::write(&source, b"not the model").unwrap();
        let manager = Manager::open(directory.clone(), workers.path(part), false);
        settled(&manager);
        let model = &CATALOG[0];
        let request = ImportRequest {
            path: source,
            model: model.id.into(),
            license: model.license.into(),
            terms_sha256: profile::terms_sha256(model),
            accept_license: true,
            accept_local_processing: true,
        };
        let started = manager.import_with_activation(request, switch_on(&manager, &asked));
        assert_eq!(started.result, StartResult::Started);
        let status = refused(&manager, &asked, part);
        assert_eq!(status["state"], "not_installed", "{part}");
        assert!(!directory.exists(), "{part}");
    }
}

fn an_installed_model_is_not_switched_on_for_it(workers: &Workers) {
    for part in [ILLEGAL, LEFT] {
        let data = tempfile::tempdir().unwrap();
        install(data.path());
        let before = files(data.path());
        let asked = Arc::new(AtomicU32::new(0));
        let manager = Manager::open(data.path().to_owned(), workers.path(part), false);
        settled(&manager);
        let started = manager.qualify_with_activation(switch_on(&manager, &asked));
        assert_eq!(started.result, StartResult::Started);
        refused(&manager, &asked, part);
        assert!(files(data.path()) == before, "{part}");
    }
}

/// What a version before this one left behind: the setting was saved as on,
/// the model is installed, and no measurement was ever made.
fn a_setting_left_on_names_the_reason_and_asks_for_nothing(workers: &Workers) {
    for part in [ILLEGAL, LEFT] {
        let data = tempfile::tempdir().unwrap();
        install(data.path());
        let before = workers.starts(part);
        let manager = Manager::open(data.path().to_owned(), workers.path(part), true);
        let status = settled(&manager);
        // The engine measured by itself and found out.
        assert_eq!(status["job"]["kind"], "qualify", "{part}");
        assert_eq!(status["job"]["error"], "runtime_unsupported", "{part}");
        assert_eq!(status["runtime"], "unsupported", "{part}");
        assert_eq!(
            (&status["enabled"], &status["ready"]),
            (&true.into(), &false.into())
        );
        let service = manager.service();
        assert!(service.unsupported() && !service.setup_required(), "{part}");
        assert_eq!(workers.starts(part), before + 1, "{part}");
        // Nothing but a request of the user starts another worker.
        manager.set_enabled(false);
        assert!(!service.unsupported(), "{part}");
        manager.set_enabled(true);
        assert_eq!(settled(&manager)["job"], status["job"], "{part}");
        assert!(service.unsupported() && !service.setup_required(), "{part}");
        assert_eq!(workers.starts(part), before + 1, "{part}");
    }
}

fn a_worker_that_ends_otherwise_is_handled_as_before(workers: &Workers) {
    for (part, failure) in [(EXHAUSTED, "out_of_memory"), (ENDED, "closed")] {
        let data = tempfile::tempdir().unwrap();
        install(data.path());
        let manager = Manager::open(data.path().to_owned(), workers.path(part), false);
        settled(&manager);
        let asked = Arc::new(AtomicU32::new(0));
        let started = manager.qualify_with_activation(switch_on(&manager, &asked));
        assert_eq!(started.result, StartResult::Started);
        let status = settled(&manager);
        // The next start may succeed. The setting is saved, so the engine
        // measures again then, and the user is sent to the settings.
        assert_eq!(asked.load(Ordering::SeqCst), 1, "{part}");
        assert_eq!(status["enabled"], true, "{part}");
        assert_eq!(status["job"]["error"], "worker_failed", "{part}");
        let refusal = &status["job"]["qualification_failure"]["refusal"];
        assert_eq!(refusal["worker"], failure, "{part}");
        assert_eq!(status["runtime"], "available", "{part}");
        let service = manager.service();
        assert!(service.setup_required() && !service.unsupported(), "{part}");
    }
}

fn main() {
    let program = std::env::current_exe().expect("this program has a path");
    let part = program.file_stem().and_then(|name| name.to_str());
    if let Some(part) = part.filter(|name| [ILLEGAL, LEFT, EXHAUSTED, ENDED].contains(name)) {
        // The mark of this start, beside the program.
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let mark = format!("{}-{}", std::process::id(), now.unwrap().as_nanos());
        std::fs::write(program.with_file_name(mark), b"").unwrap();
        play(part);
    }
    let workers = Workers::new();
    type Test = fn(&Workers);
    let tests: [(&str, Test); 5] = [
        (
            "a start tells such a worker from one that ended otherwise",
            a_start_tells_such_a_worker_from_one_that_ended_otherwise,
        ),
        (
            "an import copies and saves nothing for it",
            an_import_copies_and_saves_nothing_for_it,
        ),
        (
            "an installed model is not switched on for it",
            an_installed_model_is_not_switched_on_for_it,
        ),
        (
            "a setting left on names the reason and asks for nothing",
            a_setting_left_on_names_the_reason_and_asks_for_nothing,
        ),
        (
            "a worker that ends otherwise is handled as before",
            a_worker_that_ends_otherwise_is_handled_as_before,
        ),
    ];
    let mut failed = 0;
    for (name, test) in tests {
        let passed = catch_unwind(AssertUnwindSafe(|| test(&workers))).is_ok();
        println!("test {name} ... {}", if passed { "ok" } else { "FAILED" });
        failed += usize::from(!passed);
    }
    println!(
        "\ntest result: {}. {} passed; {failed} failed",
        if failed == 0 { "ok" } else { "FAILED" },
        tests.len() - failed
    );
    // Leaving runs no destructor, and the copies are to be removed.
    drop(workers);
    exit(i32::from(failed != 0));
}
