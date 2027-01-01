// SPDX-License-Identifier: MIT
//! Starts isolated engines and inspects their processes. Shared by the
//! Windows integration tests; nothing here touches an installed engine.
#![allow(dead_code)]
pub mod sandbox;
use kanade_ipc::{
    frontend::Client,
    windows::{Pipe, Program},
};
use std::{
    ffi::c_void,
    io,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

type Handle = *mut c_void;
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
    fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> Handle;
    fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
    fn OpenProcess(access: u32, inherit: i32, process: u32) -> Handle;
    fn TerminateProcess(process: Handle, code: u32) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
    fn CreateJobObjectW(security: *const c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(
        job: Handle,
        class: u32,
        information: *const c_void,
        length: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
}
#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(visit: unsafe extern "system" fn(Handle, isize) -> i32, context: isize) -> i32;
    fn GetWindowThreadProcessId(window: Handle, process: *mut u32) -> u32;
    fn GetClassNameW(window: Handle, name: *mut u16, length: i32) -> i32;
}
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSuspendProcess(process: Handle) -> i32;
    fn NtResumeProcess(process: Handle) -> i32;
    fn NtQueryInformationProcess(
        process: Handle,
        class: u32,
        information: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}
const QUERY_INFORMATION: u32 = 0x0400;
const SUSPEND_RESUME: u32 = 0x0800;
const TERMINATE: u32 = 0x0001;
const SET_QUOTA: u32 = 0x0100;
const SYNCHRONIZE: u32 = 0x0010_0000;

#[repr(C)]
#[derive(Default)]
struct BasicLimits {
    process_user_time: i64,
    job_user_time: i64,
    flags: u32,
    minimum_working_set: usize,
    maximum_working_set: usize,
    active_processes: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}
/// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
#[repr(C)]
#[derive(Default)]
struct ExtendedLimits {
    basic: BasicLimits,
    io: [u64; 6],
    process_memory: usize,
    job_memory: usize,
    peak_process_memory: usize,
    peak_job_memory: usize,
}
/// A limit on the memory that each process of a job may commit, as a
/// machine sets one for every process when it has no memory left. A process
/// put under it stays there, and so does every process it creates from then
/// on. Nothing is ended when the limit is let go.
pub struct MemoryLimit(Handle);
impl MemoryLimit {
    /// Puts `process` under a limit of `megabytes` for itself and for each
    /// process it creates from now on. Those it has already created are not
    /// under it.
    pub fn on(process: u32, megabytes: usize) -> Self {
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        assert!(!job.is_null(), "cannot create a job");
        let limit = Self(job);
        limit.set(Some(megabytes));
        let handle = open(process, SET_QUOTA | TERMINATE);
        let assigned = unsafe { AssignProcessToJobObject(job, handle) };
        unsafe { CloseHandle(handle) };
        assert_ne!(assigned, 0, "{}", io::Error::last_os_error());
        limit
    }
    /// Changes the limit; `None` lifts it.
    pub fn set(&self, megabytes: Option<usize>) {
        // JOB_OBJECT_LIMIT_PROCESS_MEMORY
        let mut limits = ExtendedLimits::default();
        if let Some(megabytes) = megabytes {
            limits.basic.flags = 0x100;
            limits.process_memory = megabytes << 20;
        }
        // JobObjectExtendedLimitInformation
        let set = unsafe {
            SetInformationJobObject(
                self.0,
                9,
                (&raw const limits).cast(),
                std::mem::size_of::<ExtendedLimits>() as u32,
            )
        };
        assert_ne!(set, 0, "{}", io::Error::last_os_error());
    }
}
impl Drop for MemoryLimit {
    fn drop(&mut self) {
        // The processes may live on; they are not to stay limited.
        self.set(None);
        unsafe { CloseHandle(self.0) };
    }
}

fn open(process: u32, access: u32) -> Handle {
    let handle = unsafe { OpenProcess(access, 0, process) };
    assert!(!handle.is_null(), "cannot open process {process}");
    handle
}

/// Processes named `name` whose parent is `parent`.
pub fn children(parent: u32, name: &str) -> Vec<u32> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(2, 0) };
    assert!(snapshot as isize != -1);
    let mut entry: ProcessEntry = unsafe { std::mem::zeroed() };
    entry.size = std::mem::size_of::<ProcessEntry>() as u32;
    let mut found = Vec::new();
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) };
    while more != 0 {
        let length = entry.name.iter().position(|&unit| unit == 0).unwrap_or(260);
        if entry.parent == parent
            && String::from_utf16_lossy(&entry.name[..length]).eq_ignore_ascii_case(name)
        {
            found.push(entry.process);
        }
        more = unsafe { Process32NextW(snapshot, &mut entry) };
    }
    unsafe { CloseHandle(snapshot) };
    found.sort_unstable();
    found
}
/// Console windows, shown or hidden, that belong to any of the processes. A
/// console window reports the process attached to it, or its console host.
pub fn console_windows(processes: &[u32]) -> usize {
    struct Search<'a> {
        processes: &'a [u32],
        found: usize,
    }
    unsafe extern "system" fn visit(window: Handle, context: isize) -> i32 {
        let search = unsafe { &mut *(context as *mut Search) };
        let mut process = 0;
        let mut class = [0u16; 64];
        let length = unsafe {
            GetWindowThreadProcessId(window, &mut process);
            GetClassNameW(window, class.as_mut_ptr(), class.len() as i32)
        };
        if search.processes.contains(&process)
            && String::from_utf16_lossy(&class[..length.max(0) as usize]) == "ConsoleWindowClass"
        {
            search.found += 1;
        }
        1
    }
    let mut search = Search {
        processes,
        found: 0,
    };
    unsafe { EnumWindows(visit, (&raw mut search) as isize) };
    search.found
}
/// Whether Windows records the process, its stacks included, when it ends
/// abnormally.
pub fn leaves_crash_records(process: u32) -> bool {
    let handle = open(process, QUERY_INFORMATION);
    let mut mode = 0u32;
    // ProcessDefaultHardErrorMode
    let status = unsafe {
        NtQueryInformationProcess(handle, 12, (&raw mut mode).cast(), 4, std::ptr::null_mut())
    };
    unsafe { CloseHandle(handle) };
    assert_eq!(status, 0);
    // SEM_NOGPFAULTERRORBOX
    mode & 0x0002 == 0
}
pub fn terminate(process: u32) {
    let handle = open(process, TERMINATE | SYNCHRONIZE);
    unsafe {
        assert_ne!(TerminateProcess(handle, 1), 0);
        WaitForSingleObject(handle, 10_000);
        CloseHandle(handle);
    }
}
/// Stops every thread of the given processes until dropped, as a machine
/// that sleeps does.
pub struct Frozen(Vec<Handle>);
impl Frozen {
    pub fn suspend(processes: &[u32]) -> Self {
        let handles: Vec<_> = processes
            .iter()
            .map(|&process| open(process, SUSPEND_RESUME))
            .collect();
        for &handle in &handles {
            assert_eq!(unsafe { NtSuspendProcess(handle) }, 0);
        }
        Self(handles)
    }
}
impl Drop for Frozen {
    fn drop(&mut self) {
        for &handle in &self.0 {
            unsafe {
                NtResumeProcess(handle);
                CloseHandle(handle);
            }
        }
    }
}
pub fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
/// The event log as written. Its writer locks the file for each line, so a
/// read that meets the lock is tried again. On a loaded disk a line takes
/// seconds. A log not written yet is empty.
pub fn log(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match std::fs::read_to_string(path) {
            Ok(text) => return text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return String::new(),
            Err(error) => assert!(Instant::now() < deadline, "cannot read the log: {error}"),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
/// Lines of an event log without their timestamp and process ID.
pub fn events(path: &Path) -> Vec<String> {
    log(path)
        .lines()
        .filter_map(|line| line.splitn(3, ' ').nth(2).map(str::to_owned))
        .collect()
}
/// Sets or clears the read-only attribute of a file.
pub fn set_read_only(path: &Path, value: bool) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(value);
    std::fs::set_permissions(path, permissions).unwrap();
}
/// Every file under a folder.
pub fn files(folder: &Path) -> Vec<PathBuf> {
    let mut found = vec![];
    let mut folders = vec![folder.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found.sort_unstable();
    found
}
/// A folder in which nobody can make a file or a folder, until this is dropped.
/// What it holds already can still be used.
pub struct Denied(PathBuf);
impl Denied {
    pub fn on(folder: &Path) -> Self {
        // FILE_ADD_FILE and FILE_ADD_SUBDIRECTORY, for everyone: the name of
        // the user is written differently from one machine to the next.
        Self::change(folder, "/deny", "*S-1-1-0:(WD,AD)");
        Self(folder.to_owned())
    }
    fn change(folder: &Path, operation: &str, entry: &str) {
        let status = Command::new("icacls")
            .arg(folder)
            .args([operation, entry])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        assert!(status.unwrap().success(), "icacls {operation}");
    }
}
impl Drop for Denied {
    fn drop(&mut self) {
        // An engine removes its data directory with itself.
        if self.0.exists() {
            Self::change(&self.0, "/remove:d", "*S-1-1-0");
        }
    }
}
/// A dictionary of three words, two of them for one reading. An engine that
/// uses it starts at once and needs no other file.
pub struct Small(tempfile::TempDir);
impl Small {
    pub fn new() -> Self {
        let words = "あい\t0\t0\t2\t愛\nあい\t0\t0\t9\t藍\nにほん\t0\t0\t2\t日本\n";
        let dictionary = kanade_converter::Dictionary::parse("1\n0\n", &[words]).unwrap();
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("small.knd"), dictionary.image().unwrap()).unwrap();
        Self(folder)
    }
    /// Lets an engine convert with it.
    pub fn given_to(&self, command: &mut Command) {
        command.env("KANADE_RUST_DICTIONARY", self.0.path().join("small.knd"));
    }
}
/// Registers one word in a data directory that has none, as the settings
/// application does.
pub fn register(data: &Path, reading: &str, value: &str) -> PathBuf {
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
/// The folders of the user that an engine turns to when its data directory
/// takes no records, in a place of the test's own.
pub struct Elsewhere(tempfile::TempDir);
impl Elsewhere {
    pub fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        for name in ["local", "temp"] {
            std::fs::create_dir(folder.path().join(name)).unwrap();
        }
        Self(folder)
    }
    /// Lets a program take them for the user's.
    pub fn given_to(&self, command: &mut Command) {
        let [local, temporary] = self.folders();
        command
            .env("LOCALAPPDATA", local)
            .env("TEMP", &temporary)
            .env("TMP", temporary);
    }
    /// The folder for programs' data and the one for temporary files.
    pub fn folders(&self) -> [PathBuf; 2] {
        ["local", "temp"].map(|name| self.0.path().join(name))
    }
    /// The logs in them, each by its path from the folder they share.
    pub fn logs(&self) -> Vec<PathBuf> {
        let root = self.0.path();
        let relative = |path: PathBuf| path.strip_prefix(root).unwrap().to_owned();
        files(root).into_iter().map(relative).collect()
    }
    /// The events of all logs in them.
    pub fn events(&self) -> Vec<String> {
        let logs = self.logs().into_iter();
        logs.flat_map(|log| events(&self.0.path().join(log)))
            .collect()
    }
}
/// How a process ended, once it has.
pub fn exit_code(child: &mut Child, limit: Duration) -> Option<i32> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
pub fn label(name: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "test-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
pub fn engine_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_kanade-engine"))
}
/// The program that stands in for a frontend in another process. See
/// `stand_in.rs`.
#[cfg(feature = "fault-injection")]
pub fn stand_in_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_kanade-stand-in"))
}
/// An engine command on a private endpoint with its own data directory.
pub fn engine_command(label: &str, data: &Path) -> Command {
    program_command(&engine_binary(), label, data)
}
fn program_command(program: &Path, label: &str, data: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env("KANADE_INSTANCE", label)
        .env("KANADE_DATA_DIR", data)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

pub struct Engine {
    child: Child,
    label: String,
    pub endpoint: String,
    data: tempfile::TempDir,
}
impl Engine {
    pub fn start(name: &str) -> Self {
        Self::start_with(name, |_| {})
    }
    /// Starts with no console to inherit, as the system does at sign-in. A
    /// console program then gets a console window of its own.
    pub fn start_as_at_sign_in(name: &str) -> Self {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_CONSOLE
        Self::start_with(name, |command| {
            command.creation_flags(0x10);
        })
    }
    /// Starts the supervisor, which starts the engine as its child.
    pub fn start_supervised(name: &str) -> Self {
        Self::start_supervised_with(name, |_| {})
    }
    /// The same with a command changed by `prepare`.
    pub fn start_supervised_with(name: &str, prepare: impl FnOnce(&mut Command)) -> Self {
        let mut supervisor = Self::spawn_with(&label(name), |command| {
            command.arg("--supervise");
            prepare(command);
        });
        supervisor.wait_for_start(1);
        supervisor
    }
    /// Starts with a command changed by `prepare`, and waits for it to serve.
    pub fn start_with(name: &str, prepare: impl FnOnce(&mut Command)) -> Self {
        let mut engine = Self::spawn_with(&label(name), prepare);
        engine.wait_for_start(1);
        engine
    }
    /// Starts a copy of the engine, whose neighbours are not those of the
    /// build, with these settings.
    pub fn start_copy(program: &Path, name: &str, settings: &str) -> Self {
        let (label, data) = (label(name), tempfile::tempdir().unwrap());
        std::fs::create_dir_all(data.path().join("kanade")).unwrap();
        std::fs::write(data.path().join("kanade/settings.toml"), settings).unwrap();
        let command = program_command(program, &label, data.path());
        let mut engine = Self::spawn(command, &label, data);
        engine.wait_for_start(1);
        engine
    }
    /// Starts with these files in its data directory: a path relative to the
    /// directory and the file's contents.
    pub fn start_with_files(name: &str, files: &[(&str, &str)]) -> Self {
        let data = tempfile::tempdir().unwrap();
        for (path, contents) in files {
            let path = data.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        let mut engine = Self::spawn_in(&label(name), data, |_| {});
        engine.wait_for_start(1);
        engine
    }
    /// Starts with a data directory that `populate` filled and a command
    /// changed by `prepare`, and waits for it to serve.
    pub fn start_prepared(
        name: &str,
        populate: impl FnOnce(&Path),
        prepare: impl FnOnce(&mut Command),
    ) -> Self {
        let mut engine = Self::spawn_prepared(&label(name), populate, prepare);
        engine.wait_for_start(1);
        engine
    }
    /// The same without waiting for an engine to serve.
    pub fn spawn_prepared(
        label: &str,
        populate: impl FnOnce(&Path),
        prepare: impl FnOnce(&mut Command),
    ) -> Self {
        let data = tempfile::tempdir().unwrap();
        populate(data.path());
        Self::spawn_in(label, data, prepare)
    }
    /// Starts the process without waiting for an engine to serve.
    pub fn spawn_with(label: &str, prepare: impl FnOnce(&mut Command)) -> Self {
        Self::spawn_in(label, tempfile::tempdir().unwrap(), prepare)
    }
    fn spawn_in(label: &str, data: tempfile::TempDir, prepare: impl FnOnce(&mut Command)) -> Self {
        let mut command = engine_command(label, data.path());
        prepare(&mut command);
        Self::spawn(command, label, data)
    }
    fn spawn(mut command: Command, label: &str, data: tempfile::TempDir) -> Self {
        Self {
            child: command.spawn().unwrap(),
            endpoint: kanade_ipc::windows::instance_endpoint(label).unwrap(),
            label: label.to_owned(),
            data,
        }
    }
    pub fn label(&self) -> &str {
        &self.label
    }
    pub fn data(&self) -> &Path {
        self.data.path()
    }
    /// Ends the engine, so it can write nothing more.
    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
    /// The engines a supervisor started and has not seen end.
    pub fn supervised(&self) -> Vec<u32> {
        children(self.child.id(), "kanade-engine.exe")
    }
    /// How this process ended, once it has.
    pub fn exit_code(&mut self, limit: Duration) -> Option<i32> {
        exit_code(&mut self.child, limit)
    }
    pub fn wait_for_start(&mut self, starts: usize) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self
            .events()
            .iter()
            .filter(|event| *event == "engine-started")
            .count()
            < starts
        {
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "the engine exited during startup: {:?}",
                self.events()
            );
            assert!(
                Instant::now() < deadline,
                "the engine did not start: {:?}",
                self.events()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    /// Ends this engine and starts another on the same endpoint and data.
    pub fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let starts = self
            .events()
            .iter()
            .filter(|event| *event == "engine-started")
            .count();
        self.child = engine_command(&self.label, self.data.path())
            .spawn()
            .unwrap();
        self.wait_for_start(starts + 1);
    }
    /// The same with folders of its own in place of the user's, where its
    /// records are to be found. They are taken from there, not from its data.
    pub fn restart_elsewhere(&mut self, elsewhere: &Elsewhere, small: &Small) {
        self.stop();
        let mut command = engine_command(&self.label, self.data.path());
        elsewhere.given_to(&mut command);
        small.given_to(&mut command);
        self.child = command.spawn().unwrap();
        let started = wait_until(Duration::from_secs(60), || {
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "the engine exited during startup: {:?}",
                elsewhere.events()
            );
            elsewhere.events().contains(&"engine-started".to_owned())
        });
        assert!(started, "the engine did not start");
    }
    pub fn id(&self) -> u32 {
        self.child.id()
    }
    pub fn running(&self) -> bool {
        let handle = open(self.child.id(), SYNCHRONIZE);
        let waiting = unsafe { WaitForSingleObject(handle, 0) } == 0x102;
        unsafe { CloseHandle(handle) };
        waiting
    }
    pub fn log(&self) -> String {
        log(&self.data.path().join("logs/engine-events.log"))
    }
    pub fn events(&self) -> Vec<String> {
        events(&self.data.path().join("logs/engine-events.log"))
    }
    pub fn pipe(&self) -> io::Result<Pipe> {
        Pipe::connect_to(&self.endpoint, &Program::Win32(engine_binary()))
    }
    pub fn client(&self) -> io::Result<Client<Pipe>> {
        Client::connect(self.pipe()?)
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        // A supervisor goes first, or it would start its engine again.
        let supervised = self.supervised();
        let _ = self.child.kill();
        let _ = self.child.wait();
        for engine in supervised {
            let handle = unsafe { OpenProcess(TERMINATE | SYNCHRONIZE, 0, engine) };
            if !handle.is_null() {
                unsafe {
                    TerminateProcess(handle, 1);
                    WaitForSingleObject(handle, 10_000);
                    CloseHandle(handle);
                }
            }
        }
    }
}
