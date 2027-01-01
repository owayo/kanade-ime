// SPDX-License-Identifier: MIT
//! `kanade-engine.exe --stop-previous` and `--await-engine`, which setup runs
//! after an update, with real processes. The image comparison test uses
//! supervisors in folders of the test. Each has an endpoint that the test
//! serves, so they start no engine. The access and worker tests use copies of
//! this test program.
//!
//! The programs of this test have a file name of their own. The engine looks
//! only at processes with its own file name, so a defect in what it compares
//! cannot end the engine of whoever runs the test.
//!
//! `--enable-profile` is not run here: it changes the input methods of the
//! user. The installer rehearsal runs it on a disposable machine.
#![cfg(windows)]
mod windows_support;

use kanade_ipc::{
    Context, Key, KeyReply, Privacy,
    frontend::{Client, Document},
    windows::{Listener, Pipe, Program, instance_endpoint},
};
use std::{
    ffi::c_void,
    io::{self, BufRead, BufReader},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_support::{Small, engine_binary, exit_code, label};

/// A scanner can hold a program for a moment after it was written.
fn patiently<T>(mut attempt: impl FnMut() -> io::Result<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match attempt() {
            Ok(value) => return value,
            Err(error) if Instant::now() >= deadline => panic!("{error}"),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// A folder with a copy of the engine, as setup leaves one.
struct Installation(PathBuf);
impl Installation {
    fn new(folder: PathBuf) -> Self {
        std::fs::create_dir_all(&folder).unwrap();
        let installation = Self(folder);
        patiently(|| std::fs::copy(engine_binary(), installation.image()));
        installation
    }
    fn image(&self) -> PathBuf {
        self.0
            .join(format!("engine-of-test-{}.exe", std::process::id()))
    }
    /// Moves the image away and puts a new file in its place, as Windows
    /// Installer does with a file in use.
    fn update(&self, moved: &str) {
        let [copy, new] =
            ["copy", "new"].map(|end| self.0.with_file_name(format!("{moved}.{end}")));
        patiently(|| std::fs::copy(engine_binary(), &copy));
        // Once a scanner lets it be moved, nothing holds up the next move. A
        // supervisor that finds no file in its place stops by itself.
        patiently(|| std::fs::rename(&copy, &new));
        let moved = self.0.with_file_name(moved);
        patiently(|| std::fs::rename(self.image(), &moved));
        patiently(|| std::fs::rename(&new, self.image()));
    }
    fn stop_previous(&self) -> Option<i32> {
        let data = tempfile::tempdir().unwrap();
        let mut command = command(&self.image(), "stop-previous", data.path());
        command.arg("--stop-previous");
        let status = patiently(|| command.status());
        // It is no engine, and the log of the installed one tells of engines.
        assert!(!data.path().join("logs/engine-events.log").exists());
        status.code()
    }
}
fn command(program: &Path, label: &str, data: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env("KANADE_INSTANCE", label)
        .env("KANADE_DATA_DIR", data)
        .env(
            "KANADE_RUST_DICTIONARY",
            r"C:\kanade-test\no-such-dictionary.knd",
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

struct StandIn {
    child: Ended,
    _endpoint: Listener,
    _data: tempfile::TempDir,
}
impl StandIn {
    fn start(installation: &Installation) -> Self {
        let label = label("setup");
        let endpoint = Listener::bind_to(&instance_endpoint(&label).unwrap()).unwrap();
        let data = tempfile::tempdir().unwrap();
        let mut command = command(&installation.image(), &label, data.path());
        command.arg("--supervise");
        Self {
            child: Ended(patiently(|| command.spawn())),
            _endpoint: endpoint,
            _data: data,
        }
    }
    fn running(&mut self) -> bool {
        self.child.0.try_wait().unwrap().is_none()
    }
}

#[test]
fn only_previous_images_of_this_installation_are_stopped() {
    let root = tempfile::tempdir().unwrap();
    // No ANSI code page has all of these characters.
    let installed = Installation::new(root.path().join("Zoë 한글 かな").join("Kanade"));
    let other = Installation::new(root.path().join("other").join("Kanade"));
    // Nothing runs yet, which is no failure.
    assert_eq!(installed.stop_previous(), Some(0));

    let mut oldest = StandIn::start(&installed);
    let mut elsewhere = StandIn::start(&other);
    // The file is the installed one until it is replaced.
    assert_eq!(installed.stop_previous(), Some(0));
    assert!(oldest.running() && elsewhere.running());

    installed.update("1a2b3c.rbf");
    let mut older = StandIn::start(&installed);
    installed.update("4d5e6f.rbf");
    other.update("7a8b9c.rbf");
    let mut current = StandIn::start(&installed);
    assert!(oldest.running() && older.running());

    // Images of two earlier updates end, by nothing the engine itself returns.
    assert_eq!(installed.stop_previous(), Some(0));
    for previous in [&mut oldest, &mut older] {
        let status = previous.child.0.try_wait().unwrap().expect("it has ended");
        assert_eq!(status.code(), Some(-1));
    }
    // The installed image stays, and so does a moved one of another folder.
    assert!(current.running() && elsewhere.running());
    assert_eq!(installed.stop_previous(), Some(0));
    assert!(current.running() && elsewhere.running());
    // That one belongs to the other installation.
    assert_eq!(other.stop_previous(), Some(0));
    assert!(current.running() && !elsewhere.running());
}

/// A document that takes every edit.
struct Taken;
impl Document for Taken {
    fn apply(&mut self, _: &KeyReply) -> bool {
        true
    }
    fn finish_reading(&mut self, _: &str) -> bool {
        true
    }
}

#[test]
fn only_an_engine_of_the_installed_file_that_handles_keys_ends_the_wait() {
    use kanade_engine::server::fault;
    let root = tempfile::tempdir().unwrap();
    let installed = Installation::new(root.path().join("Zoë 한글 かな").join("Kanade"));
    let other = Installation::new(root.path().join("other").join("Kanade"));
    let small = Small::new();
    let label = label("await");
    let endpoint = instance_endpoint(&label).unwrap();
    let start = |installation: &Installation, data: &Path, prepare: &dyn Fn(&mut Command)| {
        let mut command = command(&installation.image(), &label, data);
        small.given_to(&mut command);
        prepare(&mut command);
        Ended(patiently(|| command.spawn()))
    };
    // One that is to be found is waited for as long as in a release.
    let served = |installation: &Installation, expected: bool| {
        let data = tempfile::tempdir().unwrap();
        let mut waiting = start(installation, data.path(), &|command| {
            command.arg("--await-engine");
            if !expected {
                command.env(fault::AWAIT_LIMIT, "1500");
            }
        });
        let code = exit_code(&mut waiting.0, Duration::from_secs(120));
        // It is no engine, and the log of the installed one tells of engines.
        assert!(!data.path().join("logs/engine-events.log").exists());
        assert_eq!(code, Some(i32::from(!expected)));
    };
    // Nobody serves the pipe.
    served(&installed, false);

    // An engine that is slow to start is waited for.
    let data = tempfile::tempdir().unwrap();
    let mut waiting = start(&installed, data.path(), &|command| {
        command.arg("--await-engine");
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(waiting.0.try_wait().unwrap().is_none());
    let engine = start(&installed, data.path(), &|_| {});
    let code = exit_code(&mut waiting.0, Duration::from_secs(120));
    assert_eq!(code, Some(0));
    served(&installed, true);
    // It is none of another folder, and after an update it runs a file that
    // is not the installed one any more.
    served(&other, false);
    installed.update("1a2b3c.rbf");
    served(&installed, false);
    drop(engine);

    // An engine still accepts connections while the thread is stuck that
    // handles the keys.
    let data = tempfile::tempdir().unwrap();
    let _engine = start(&installed, data.path(), &|_| {});
    let image = Program::Win32(installed.image());
    let mut client = patiently(|| Client::connect(Pipe::connect_to(&endpoint, &image)?));
    let mut press = |text| {
        let key = Key {
            text,
            ..Default::default()
        };
        let context = Context {
            privacy: Privacy::Private as i32,
            ..Default::default()
        };
        client.key(key, context, false, &mut Taken)
    };
    assert!(press("n".into()));
    served(&installed, true);
    assert!(press(fault::slow_key("i", Duration::from_secs(3600))));
    served(&installed, false);
}

#[test]
fn an_engine_that_this_user_may_not_end_is_left_alone() {
    give_up_debugging();
    let root = tempfile::tempdir().unwrap();
    let installed = Installation::new(root.path().join("Kanade"));
    // A supervisor can exit on its own while update() has moved the old
    // image and has yet to install the next one. Here only setup should
    // decide which process exits. Wait for startup before restricting it.
    let start = || {
        let mut command = earlier_version(&installed.image(), "waiting");
        command.stdin(Stdio::null()).stdout(Stdio::piped());
        let mut child = Ended(patiently(|| command.spawn()));
        let ready = BufReader::new(child.0.stdout.take().unwrap())
            .lines()
            .any(|line| line.unwrap() == "ready");
        assert!(ready, "the previous engine failed to start");
        child
    };
    for (access, moved, result) in [
        // To look at it and to wait for it, but not to end it: a previous
        // engine is left, and setup has to say so.
        ("D:(A;;0x00101000;;;WD)", "1a2b3c.rbf", 1),
        // Not even to look at it, as with an engine of someone else.
        ("D:", "4d5e6f.rbf", 0),
    ] {
        patiently(|| std::fs::copy(std::env::current_exe().unwrap(), installed.image()));
        let mut closed = start();
        allow_only(&closed.0, access);
        let mut open = start();
        installed.update(moved);
        assert_eq!(closed.0.try_wait().unwrap(), None, "before setup: {access}");
        assert_eq!(open.0.try_wait().unwrap(), None, "before setup: {access}");
        assert_eq!(installed.stop_previous(), Some(result), "{access}");
        assert_eq!(closed.0.try_wait().unwrap(), None, "after setup: {access}");
        // It does not keep another one from being stopped.
        let status = open
            .0
            .try_wait()
            .unwrap()
            .expect("the previous engine ended");
        assert_eq!(status.code(), Some(-1), "{access}");
    }
}

const ROLE: &str = "KANADE_TEST_ROLE";
const ELSEWHERE: &str = "KANADE_TEST_ELSEWHERE";

/// Nothing to check by itself. Copies of this program stand in for an engine
/// of an earlier version, which converts in a worker of its own, and for the
/// workers.
#[test]
fn a_program_of_an_earlier_version() {
    let start = |program: PathBuf, role: &str| {
        let mut command = earlier_version(&program, role);
        command.stdin(Stdio::piped()).stdout(Stdio::null());
        patiently(|| command.spawn())
    };
    match std::env::var(ROLE).as_deref() {
        Ok("waiting") => {
            println!("\nready");
            std::thread::sleep(Duration::from_secs(600));
        }
        Ok("engine") => {
            let program = std::env::current_exe().unwrap();
            let workers = [
                start(program.with_file_name("kanade-past-worker.exe"), "worker"),
                start(program.with_file_name("kanade-llm-worker.exe"), "stuck"),
                start(std::env::var_os(ELSEWHERE).unwrap().into(), "stuck"),
            ];
            println!(
                "\nworkers {}",
                workers
                    .each_ref()
                    .map(|child| child.id().to_string())
                    .join(" ")
            );
            std::thread::sleep(Duration::from_secs(600));
        }
        // It notices that its engine is gone, and takes a moment to finish.
        Ok("worker") => {
            io::copy(&mut io::stdin(), &mut io::sink()).unwrap();
            std::thread::sleep(Duration::from_millis(500));
        }
        Ok("stuck") => std::thread::sleep(Duration::from_secs(600)),
        _ => {}
    }
}
fn earlier_version(program: &Path, role: &str) -> Command {
    let mut command = Command::new(program);
    command
        .args(["--exact", "a_program_of_an_earlier_version", "--nocapture"])
        .env(ROLE, role)
        .stderr(Stdio::null());
    command
}

#[test]
fn the_workers_of_a_previous_engine_end_with_it() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("Kanade");
    let installed = Installation::new(folder.clone());
    let elsewhere = root.path().join("tool.exe");
    for program in [
        installed.image(),
        folder.join("kanade-past-worker.exe"),
        folder.join("kanade-llm-worker.exe"),
        elsewhere.clone(),
    ] {
        patiently(|| std::fs::copy(std::env::current_exe().unwrap(), &program));
    }
    let mut engine = earlier_version(&installed.image(), "engine")
        .env(ELSEWHERE, &elsewhere)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map(Ended)
        .unwrap();
    let workers = BufReader::new(engine.0.stdout.take().unwrap())
        .lines()
        .find_map(|line| Some(line.unwrap().strip_prefix("workers ")?.to_owned()))
        .unwrap();
    let workers: Vec<_> = workers
        .split(' ')
        .map(|id| Worker::open(id.parse().unwrap()))
        .collect();
    installed.update("1a2b3c.rbf");
    assert!(workers.iter().all(|worker| worker.exit_code().is_none()));

    assert_eq!(installed.stop_previous(), Some(0));
    assert_eq!(engine.0.try_wait().unwrap().unwrap().code(), Some(-1));
    // The first had the time to finish, and the second was ended. The third
    // is no program of this installation.
    let ends: Vec<_> = workers.iter().map(Worker::exit_code).collect();
    assert_eq!(ends, [Some(0), Some(-1), None]);
}

/// A child that ends with the test.
struct Ended(Child);
impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
/// A process that a child of the test has started. It ends with the test too.
struct Worker(OwnedHandle);
impl Worker {
    fn open(id: u32) -> Self {
        // SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE
        let handle = unsafe { OpenProcess(0x0010_1001, 0, id) };
        assert!(!handle.is_null(), "{}", io::Error::last_os_error());
        Self(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
    fn exit_code(&self) -> Option<i32> {
        let handle = self.0.as_raw_handle();
        let mut code = 0;
        unsafe {
            if WaitForSingleObject(handle, 0) != 0 {
                return None;
            }
            assert_ne!(GetExitCodeProcess(handle, &mut code), 0);
        }
        Some(code as i32)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        unsafe {
            TerminateProcess(self.0.as_raw_handle(), 1);
            WaitForSingleObject(self.0.as_raw_handle(), 10_000);
        }
    }
}

type Handle = *mut c_void;
#[repr(C)]
struct Privilege {
    count: u32,
    luid: [u32; 2],
    attributes: u32,
}
#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn LookupPrivilegeValueW(system: *const u16, name: *const u16, luid: *mut [u32; 2]) -> i32;
    fn AdjustTokenPrivileges(
        token: Handle,
        disable_all: i32,
        new: *const Privilege,
        len: u32,
        old: *mut c_void,
        required: *mut u32,
    ) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string: *const u16,
        revision: u32,
        descriptor: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn SetKernelObjectSecurity(object: Handle, information: u32, descriptor: *const c_void) -> i32;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, process: u32) -> Handle;
    fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
    fn TerminateProcess(process: Handle, code: u32) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn GetCurrentProcess() -> Handle;
    fn CloseHandle(handle: Handle) -> i32;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
/// An elevated shell can hand down the privilege to open any process, and with
/// it no access list would hold.
fn give_up_debugging() {
    let mut privilege = Privilege {
        count: 1,
        luid: [0; 2],
        attributes: 0,
    };
    let mut token = null_mut();
    unsafe {
        let name = wide("SeDebugPrivilege");
        assert_ne!(
            LookupPrivilegeValueW(null(), name.as_ptr(), &mut privilege.luid),
            0
        );
        // TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY
        assert_ne!(OpenProcessToken(GetCurrentProcess(), 0x28, &mut token), 0);
        // An ordinary user has no such privilege, which is as good.
        assert_ne!(
            AdjustTokenPrivileges(token, 0, &privilege, 0, null_mut(), null_mut()),
            0
        );
        CloseHandle(token);
    }
}
/// Replaces the access list of a process. The handle that started it keeps
/// its rights, so the test can still end it.
fn allow_only(process: &Child, access: &str) {
    let mut descriptor = null_mut();
    unsafe {
        let access = wide(access);
        let parsed = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            access.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        );
        assert_ne!(parsed, 0, "{}", io::Error::last_os_error());
        // DACL_SECURITY_INFORMATION
        let set = SetKernelObjectSecurity(process.as_raw_handle(), 4, descriptor);
        assert_ne!(set, 0, "{}", io::Error::last_os_error());
        LocalFree(descriptor);
    }
}
