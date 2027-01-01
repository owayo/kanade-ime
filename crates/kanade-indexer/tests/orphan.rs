// SPDX-License-Identifier: MIT
//! What becomes of an analyzer whose engine is ended from outside. The engine
//! is played by this program itself, started a second time.
#![cfg(windows)]
#[path = "support/stand_in.rs"]
#[allow(dead_code)]
mod stand_in;

use kanade_indexer::{
    Registry,
    management::ScopeQuery,
    workflow::{ApprovalRequest, Request, Service, approve_project},
};
use std::{
    ffi::c_void,
    io::{BufRead, BufReader},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

#[repr(C)]
struct ProcessEntry {
    size: u32,
    usage: u32,
    process: u32,
    heap: usize,
    module: u32,
    threads: u32,
    parent: u32,
    priority: i32,
    flags: u32,
    name: [u16; 260],
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> *mut c_void;
    fn Process32FirstW(snapshot: RawHandle, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snapshot: RawHandle, entry: *mut ProcessEntry) -> i32;
    fn OpenProcess(access: u32, inherit: i32, process: u32) -> *mut c_void;
    fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
    fn GetPriorityClass(process: RawHandle) -> u32;
    fn TerminateProcess(process: RawHandle, code: u32) -> i32;
}

/// A process that is known by its ID, and stays known after it ended.
struct Process(OwnedHandle);
impl Process {
    fn open(id: u32) -> Self {
        // TERMINATE, QUERY_LIMITED_INFORMATION and SYNCHRONIZE
        let handle = unsafe { OpenProcess(0x0010_1001, 0, id) };
        assert!(!handle.is_null(), "cannot open process {id}");
        Self(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
    fn ends_within(&self, limit: Duration) -> bool {
        let limit = limit.as_millis().try_into().unwrap();
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), limit) == 0 }
    }
    fn priority(&self) -> u32 {
        unsafe { GetPriorityClass(self.0.as_raw_handle()) }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        // Nothing a failed test started is left behind.
        unsafe { TerminateProcess(self.0.as_raw_handle(), 1) };
    }
}
fn child_named(parent: u32, name: &str) -> Option<u32> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(2, 0) };
    assert!(snapshot as isize != -1);
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry: ProcessEntry = unsafe { std::mem::zeroed() };
    entry.size = size_of::<ProcessEntry>() as u32;
    let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while more != 0 {
        let length = entry.name.iter().position(|&unit| unit == 0).unwrap_or(260);
        if entry.parent == parent
            && String::from_utf16_lossy(&entry.name[..length]).eq_ignore_ascii_case(name)
        {
            return Some(entry.process);
        }
        more = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    None
}

const DATA: &str = "KANADE_TEST_ORPHAN_DATA";
const ANALYZER: &str = "KANADE_TEST_ORPHAN_ANALYZER";

/// The part of the engine: a process with another child, as the engine has
/// its workers, that is in the middle of a job. Not a test of its own.
#[test]
#[allow(
    clippy::zombie_processes,
    reason = "the worker has to outlive this process"
)]
fn an_engine_in_the_middle_of_a_job() {
    let (Some(data), Some(analyzer)) = (std::env::var_os(DATA), std::env::var_os(ANALYZER)) else {
        return;
    };
    let (data, analyzer) = (PathBuf::from(data), PathBuf::from(analyzer));
    // It lives for two minutes, whoever started it.
    let worker = Command::new("ping")
        .args(["-n", "120", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let service = Service::start(data.clone(), analyzer, || true).unwrap();
    let registry = Registry::load(&data).unwrap();
    let query = ScopeQuery {
        revision: registry.revision,
        id: "sample".into(),
        approval: registry.projects[0].approval,
    };
    service.submit(Request::Index { query }).unwrap();
    println!("\nworker={}", worker.id());
    std::thread::sleep(Duration::from_secs(120));
}

struct Engine(Child);
impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn an_analyzer_ends_with_the_process_that_started_it_and_a_worker_does_not() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let root = temp.path().join("source");
    std::fs::create_dir(&root).unwrap();
    let request = ApprovalRequest {
        revision: 0,
        id: "sample".into(),
        root,
        apps: vec!["editor".into()],
    };
    approve_project(&data, request).unwrap();
    let analyzer = stand_in::StandIn::new(temp.path());
    analyzer.hold();
    let mut engine = Engine(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "an_engine_in_the_middle_of_a_job",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(DATA, &data)
            .env(ANALYZER, analyzer.program())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let worker = BufReader::new(engine.0.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find_map(|line| line.strip_prefix("worker=")?.parse().ok())
        .expect("the engine did not start");
    let worker = Process::open(worker);
    let priority = worker.priority();
    // The analyzer has read its request once it has written its arguments.
    let deadline = Instant::now() + Duration::from_secs(60);
    while analyzer.arguments().is_none() {
        assert!(Instant::now() < deadline, "the analyzer did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let running = child_named(engine.0.id(), "cmd.exe").expect("analyzer process");
    let running = Process::open(running);
    assert!(!running.ends_within(Duration::ZERO));
    engine.0.kill().unwrap();
    engine.0.wait().unwrap();
    assert!(
        running.ends_within(Duration::from_secs(20)),
        "the analyzer goes on without anybody to stop it"
    );
    assert!(!worker.ends_within(Duration::ZERO));
    assert_eq!(worker.priority(), priority);
}
