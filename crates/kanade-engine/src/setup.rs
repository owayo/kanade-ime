// SPDX-License-Identifier: MIT
//! Three steps of the Windows setup, each a short run of the installed engine:
//! `--enable-profile`, `--stop-previous` and `--await-engine`. The scripts
//! installed beside the engine start them as the signed-in user.
//!
//! A script cannot take these steps alone. Windows PowerShell would need C#
//! for them and compiles it in TEMP, which fails when that path has a
//! character outside the system's ANSI code page. A 32-bit shell is also told
//! no image path of a 64-bit process, and would find no engine to compare.
//!
//! No step serves input, takes a lock of the engine, or needs more rights than
//! the user has. The exit code says whether the step succeeded.
use crate::exit;
use kanade_ipc::{
    ENGINE_STARTUP_TIMEOUT, KEY_TIMEOUT, RuntimeStatus, wait_for_engine,
    windows::{Pipe, Program, same_file_name},
};
use std::{
    ffi::{CStr, c_char, c_void},
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::null_mut,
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
    fn LoadLibraryExA(name: *const c_char, file: Handle, flags: u32) -> Handle;
    fn GetProcAddress(library: Handle, name: *const c_char) -> *const c_void;
    fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> Handle;
    fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
    fn ProcessIdToSessionId(process: u32, session: *mut u32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, process: u32) -> Handle;
    fn GetProcessTimes(
        process: Handle,
        created: *mut u64,
        exited: *mut u64,
        kernel: *mut u64,
        user: *mut u64,
    ) -> i32;
    fn QueryFullProcessImageNameW(
        process: Handle,
        flags: u32,
        name: *mut u16,
        len: *mut u32,
    ) -> i32;
    fn TerminateProcess(process: Handle, code: u32) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
}

fn code(done: io::Result<bool>) -> u8 {
    if matches!(done, Ok(true)) {
        exit::STOPPED
    } else {
        exit::FAILED
    }
}

/// Waits until the engine of this installation handles keys, and returns the
/// process exit code: success once it does, and a failure if it does not in
/// the time that it may take to start.
///
/// The pipe has to be served by the installed file. An engine of another folder
/// can hold it, and frontends of this installation refuse that one. An engine
/// that still runs the image of a previous version is not the installed one
/// either.
pub fn await_engine() -> u8 {
    let started = Instant::now();
    let limit = ENGINE_STARTUP_TIMEOUT;
    #[cfg(feature = "fault-injection")]
    let limit = crate::server::fault::await_limit().unwrap_or(limit);
    let passed = || ENGINE_STARTUP_TIMEOUT.saturating_sub(limit) + started.elapsed();
    let served = |left: Duration| {
        let until = Instant::now() + left;
        let installed = Program::Win32(std::env::current_exe()?);
        let mut pipe = Pipe::connect_to(&crate::config::endpoint()?, &installed)?;
        let left = until.saturating_duration_since(Instant::now());
        pipe.begin(left.min(KEY_TIMEOUT));
        // A connection is served by a thread of its own. Only this tells that
        // the thread gets on which handles every key.
        match RuntimeStatus::query(&mut pipe)?.engine_running {
            Some(true) => Ok(true),
            _ => Err(io::ErrorKind::WouldBlock.into()),
        }
    };
    code(wait_for_engine(passed, std::thread::sleep, served))
}

/// The Japanese input profile of the text service, as `input.dll` names it:
/// the language, the class and the profile that the input DLL registers.
const PROFILE: &str =
    "0x0411:{6DAFA84E-C56A-42BE-983E-0D18F3DC5B21}{A1C81465-D31B-41D4-B7C4-35641955F560}";

type InstallLayoutOrTip = unsafe extern "system" fn(profile: *const u16, flags: u32) -> i32;
type CoInitializeEx = unsafe extern "system" fn(reserved: *const c_void, mode: u32) -> i32;

/// Adds the input profile to the input methods of the signed-in user and
/// returns the process exit code.
pub fn enable_profile() -> u8 {
    code(input_library().map(|(initialize, install)| {
        let profile: Vec<u16> = PROFILE.encode_utf16().chain(Some(0)).collect();
        unsafe {
            // input.dll creates COM objects and leaves COM to its caller.
            // COINIT_APARTMENTTHREADED, for the rest of this short process.
            initialize(null_mut(), 2);
            install(profile.as_ptr(), 0) != 0
        }
    }))
}

/// The functions that enable a profile. The engine serves without either
/// library, so they are loaded here and are not in its import table. Windows
/// has no import library for the second one.
fn input_library() -> io::Result<(CoInitializeEx, InstallLayoutOrTip)> {
    let initialize = system_function(c"ole32.dll", c"CoInitializeEx")?;
    let install = system_function(c"input.dll", c"InstallLayoutOrTip")?;
    // SAFETY: the signatures are the documented ones, and the libraries stay
    // loaded until the process ends.
    Ok(unsafe {
        (
            std::mem::transmute::<*const c_void, CoInitializeEx>(initialize),
            std::mem::transmute::<*const c_void, InstallLayoutOrTip>(install),
        )
    })
}

/// A function of a library in the system folder, and of no other one.
fn system_function(library: &CStr, name: &CStr) -> io::Result<*const c_void> {
    // LOAD_LIBRARY_SEARCH_SYSTEM32
    let library = unsafe { LoadLibraryExA(library.as_ptr(), null_mut(), 0x800) };
    if library.is_null() {
        return Err(io::Error::last_os_error());
    }
    let function = unsafe { GetProcAddress(library, name.as_ptr()) };
    if function.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(function)
}

/// Stops the engines of this installation that run a previous image of it,
/// and returns the process exit code: success when none of them is left.
///
/// Windows Installer moves a file in use out of the way and puts the new one
/// in its place. A supervisor or an engine that runs the moved file keeps the
/// endpoint, and a new supervisor stands down. An engine of another session
/// or folder is none of this installation's business, and one that runs the
/// installed file is left alone.
pub fn stop_previous() -> u8 {
    code(Installed::this().and_then(|installed| {
        let session = session(std::process::id())?;
        Ok(stop_each(
            engines(&installed, session)?,
            |engine| engine.process.started,
            |engine| installed.image_of(&engine.process),
            Engine::stop,
        ))
    }))
}

/// Stops each engine of a previous image, the oldest first: a supervisor is
/// older than the engine it started, so nothing starts that one again. An
/// image that cannot be compared is not guessed at. Its engine keeps running,
/// and so does one that refuses to end, but the others are still stopped: an
/// old supervisor starts the installed engine once its own has ended.
fn stop_each<E>(
    mut engines: Vec<E>,
    started: impl Fn(&E) -> u64,
    image: impl Fn(&E) -> Image,
    stop: impl Fn(&E) -> bool,
) -> bool {
    engines.sort_by_key(started);
    let mut done = true;
    for engine in &engines {
        done &= match image(engine) {
            Image::Elsewhere | Image::Installed => true,
            Image::Previous => stop(engine),
            Image::Unknown => false,
        };
    }
    done
}

/// What the image of a process is to the installed engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Image {
    /// It was started from another folder, or has ended.
    Elsewhere,
    Installed,
    /// It was started from the installed path, and its file has been moved.
    Previous,
    /// Windows does not tell.
    Unknown,
}

/// The engine that runs this, by the two names Windows has for the image of a
/// process.
struct Installed {
    /// The native path that the process was started from. Moving the file
    /// does not change it.
    launched: String,
    /// The path where the file is now.
    current: String,
}
impl Installed {
    fn this() -> io::Result<Self> {
        let this = Process::open(std::process::id())?.ok_or(io::ErrorKind::NotFound)?;
        Ok(Self {
            launched: this.image_name(NATIVE_NAME)?,
            current: this.image_name(WIN32_NAME)?,
        })
    }
    fn compare(
        &self,
        launched: io::Result<String>,
        current: impl FnOnce() -> io::Result<String>,
    ) -> Image {
        match launched {
            Ok(path) if !same_file_name(&path, &self.launched) => return Image::Elsewhere,
            Ok(_) => {}
            Err(_) => return Image::Unknown,
        }
        match current() {
            Ok(path) if same_file_name(&path, &self.current) => Image::Installed,
            Ok(_) => Image::Previous,
            Err(_) => Image::Unknown,
        }
    }
    fn image_of(&self, process: &Process) -> Image {
        let image = self.compare(process.image_name(NATIVE_NAME), || {
            process.image_name(WIN32_NAME)
        });
        // A process that has ended no longer tells where its file is.
        if image == Image::Unknown && process.ended(Duration::ZERO) {
            return Image::Elsewhere;
        }
        image
    }
}

/// A process with the file name of the engine, and the workers that it has
/// started from its own folder.
struct Engine {
    process: Process,
    workers: Vec<Process>,
}
impl Engine {
    fn stop(&self) -> bool {
        let mut done = self.process.end();
        if done {
            // Their pipes are closed now, and workers end by themselves then.
            // So does the conversion worker of versions up to 26.12.109.
            let deadline = Instant::now() + Duration::from_secs(3);
            for worker in &self.workers {
                let rest = deadline.saturating_duration_since(Instant::now());
                done &= worker.ended(rest) || worker.end();
            }
        }
        done
    }
}

fn engines(installed: &Installed, session: u32) -> io::Result<Vec<Engine>> {
    let (folder, name) = installed
        .launched
        .rsplit_once('\\')
        .ok_or(io::ErrorKind::InvalidData)?;
    let listed = processes()?;
    let mut engines = Vec::new();
    for entry in &listed {
        if !same_file_name(&entry.name, name) {
            continue;
        }
        let Some(process) = Process::open(entry.id)? else {
            continue;
        };
        if self::session(entry.id)? != session {
            continue;
        }
        let mut workers = Vec::new();
        for child in &listed {
            // A supervisor's engine is an entry of its own.
            if child.parent == entry.id
                && !same_file_name(&child.name, name)
                && let Some(worker) = Process::open(child.id)?
                // Otherwise an earlier process had the identifier of this one.
                && worker.started >= process.started
                && worker.launched_from(folder)
            {
                workers.push(worker);
            }
        }
        engines.push(Engine { process, workers });
    }
    Ok(engines)
}

struct Process {
    id: u32,
    /// Keeps the identifier from passing to another process.
    handle: OwnedHandle,
    started: u64,
}
impl Process {
    /// None for a process that has ended, and for one that this user may not
    /// look at: that is someone else's, who has another endpoint.
    fn open(id: u32) -> io::Result<Option<Self>> {
        match open(id, QUERY_LIMITED_INFORMATION | SYNCHRONIZE) {
            Ok(handle) => Ok(Some(Self {
                id,
                started: started(&handle),
                handle,
            })),
            // ERROR_INVALID_PARAMETER, ERROR_ACCESS_DENIED
            Err(error) if matches!(error.raw_os_error(), Some(87 | 5)) => Ok(None),
            Err(error) => Err(error),
        }
    }
    fn image_name(&self, form: u32) -> io::Result<String> {
        let mut buffer = vec![0u16; 32768];
        let mut len = buffer.len() as u32;
        let handle = self.handle.as_raw_handle();
        if unsafe { QueryFullProcessImageNameW(handle, form, buffer.as_mut_ptr(), &mut len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        String::from_utf16(&buffer[..len as usize]).map_err(|_| io::ErrorKind::InvalidData.into())
    }
    fn launched_from(&self, folder: &str) -> bool {
        self.image_name(NATIVE_NAME).is_ok_and(|path| {
            path.rsplit_once('\\')
                .is_some_and(|(parent, _)| same_file_name(parent, folder))
        })
    }
    fn ended(&self, limit: Duration) -> bool {
        let limit = limit.as_millis() as u32;
        unsafe { WaitForSingleObject(self.handle.as_raw_handle(), limit) == 0 }
    }
    /// Ends the process and waits for that. What it holds, such as the name
    /// of the pipe, is free only then.
    fn end(&self) -> bool {
        // No exit code of the engine itself, like any other end from outside.
        let terminated = open(self.id, TERMINATE).is_ok_and(|process| unsafe {
            TerminateProcess(process.as_raw_handle(), u32::MAX) != 0
        });
        // A process that is ending already refuses to be ended.
        self.ended(Duration::from_millis(if terminated { 6000 } else { 500 }))
    }
}

/// An entry of the list of processes. It keeps the file name that the process
/// was started under, also when the file is moved.
struct Listed {
    id: u32,
    parent: u32,
    name: String,
}
fn processes() -> io::Result<Vec<Listed>> {
    // TH32CS_SNAPPROCESS
    let snapshot = unsafe { CreateToolhelp32Snapshot(2, 0) };
    if snapshot as isize == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle is valid and has no other owner.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    // SAFETY: every field is a number.
    let mut entry: ProcessEntry = unsafe { std::mem::zeroed() };
    entry.size = std::mem::size_of::<ProcessEntry>() as u32;
    let mut listed = Vec::new();
    let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while more != 0 {
        let length = entry.name.iter().position(|&unit| unit == 0);
        listed.push(Listed {
            id: entry.process,
            parent: entry.parent,
            name: String::from_utf16_lossy(&entry.name[..length.unwrap_or(entry.name.len())]),
        });
        more = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    Ok(listed)
}

const TERMINATE: u32 = 0x0001;
const QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WIN32_NAME: u32 = 0;
/// `PROCESS_NAME_NATIVE`
const NATIVE_NAME: u32 = 1;

fn open(process: u32, access: u32) -> io::Result<OwnedHandle> {
    let handle = unsafe { OpenProcess(access, 0, process) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle is valid and has no other owner.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}
fn session(process: u32) -> io::Result<u32> {
    let mut session = 0;
    if unsafe { ProcessIdToSessionId(process, &mut session) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(session)
}
fn started(process: &OwnedHandle) -> u64 {
    let (mut created, mut exited, mut kernel, mut user) = (0, 0, 0, 0);
    unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        );
    }
    created
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn installed() -> Installed {
        Installed {
            launched: r"\Device\HarddiskVolume3\Program Files\Kanade\kanade-engine.exe".into(),
            current: r"C:\Program Files\Kanade\kanade-engine.exe".into(),
        }
    }
    fn denied() -> io::Result<String> {
        Err(io::ErrorKind::PermissionDenied.into())
    }

    #[test]
    fn an_engine_is_previous_only_if_it_was_started_here_and_its_file_has_moved() {
        let installed = installed();
        let here = || Ok(installed.launched.clone());
        let file = |path: &str| Ok(path.to_owned());
        for (launched, current, expected) in [
            (here(), file(&installed.current), Image::Installed),
            // File names do not differ by case.
            (
                here().map(|path| path.to_uppercase()),
                file(&installed.current.to_lowercase()),
                Image::Installed,
            ),
            // Where Windows Installer keeps a file in use, and a name given
            // to it by hand.
            (here(), file(r"C:\Config.Msi\1a2b3c.rbf"), Image::Previous),
            (
                here(),
                file(r"C:\Program Files\Kanade\kanade-engine.exe.old"),
                Image::Previous,
            ),
            // Another installation or a build, whether or not it has moved.
            (
                file(r"\Device\HarddiskVolume3\build\kanade-engine.exe"),
                file(r"C:\build\kanade-engine.exe"),
                Image::Elsewhere,
            ),
            (
                file(r"\Device\HarddiskVolume4\Program Files\Kanade\kanade-engine.exe"),
                denied(),
                Image::Elsewhere,
            ),
            // Nothing is guessed from one name alone.
            (here(), denied(), Image::Unknown),
            (denied(), file(r"C:\Config.Msi\1a2b3c.rbf"), Image::Unknown),
        ] {
            let shown = format!("{launched:?} {current:?}");
            assert_eq!(installed.compare(launched, || current), expected, "{shown}");
        }
    }

    /// Runs the loop over engines given by when they started, what their
    /// image is and whether they end. Returns the result and the order in
    /// which engines were told to end.
    fn run(engines: &[(u64, Image, bool)]) -> (bool, Vec<u64>) {
        let told = RefCell::new(Vec::new());
        let done = stop_each(
            engines.to_vec(),
            |engine| engine.0,
            |engine| engine.1,
            |engine| {
                told.borrow_mut().push(engine.0);
                engine.2
            },
        );
        (done, told.into_inner())
    }

    #[test]
    fn previous_engines_end_oldest_first_and_every_other_one_is_left_alone() {
        use Image::*;
        assert_eq!(run(&[]), (true, vec![]));
        assert_eq!(
            run(&[(2, Installed, true), (1, Elsewhere, true)]),
            (true, vec![])
        );
        // The engine is listed before its supervisor, which would start it
        // again if it ended first.
        assert_eq!(
            run(&[
                (30, Previous, true),
                (40, Installed, true),
                (10, Previous, true),
                (20, Elsewhere, true),
            ]),
            (true, vec![10, 30])
        );
    }

    #[test]
    fn an_engine_that_cannot_be_compared_or_ended_is_reported_and_holds_up_no_other() {
        use Image::*;
        assert_eq!(run(&[(1, Unknown, true)]), (false, vec![]));
        assert_eq!(
            run(&[(1, Unknown, true), (2, Previous, true)]),
            (false, vec![2])
        );
        assert_eq!(
            run(&[(1, Previous, false), (2, Previous, true)]),
            (false, vec![1, 2])
        );
    }

    #[test]
    fn this_process_runs_the_installed_image_and_its_engines_are_its_own() {
        // The test program stands in for the engine: it is listed under its
        // own file name, in its session, with the image it runs.
        let installed = super::Installed::this().unwrap();
        let session = session(std::process::id()).unwrap();
        let listed = engines(&installed, session).unwrap();
        let this = listed
            .iter()
            .map(|engine| &engine.process)
            .find(|process| process.id == std::process::id())
            .expect("this process is listed");
        assert_eq!(installed.image_of(this), Image::Installed);
        assert!(this.started > 0);
        let (folder, _) = installed.launched.rsplit_once('\\').unwrap();
        assert!(this.launched_from(folder));
        assert!(!this.launched_from(folder.rsplit_once('\\').unwrap().0));
        // To an engine of another session none of these is there.
        assert!(engines(&installed, session + 1).unwrap().is_empty());
    }

    #[test]
    fn the_functions_that_enable_a_profile_come_from_the_system_folder() {
        // Looked up only: calling the second one would change the input
        // methods of whoever runs this test.
        assert!(input_library().is_ok());
        assert!(system_function(c"input.dll", c"KanadeNoSuchFunction").is_err());
        assert!(system_function(c"kanade-no-such-library.dll", c"Any").is_err());
    }

    #[test]
    fn the_enabled_profile_is_the_registered_one() {
        // The input DLL checks this script against what it registers.
        let registered = include_str!("../../../.github/scripts/test-windows-registration.ps1");
        let (class, profile) = PROFILE
            .strip_prefix("0x0411:")
            .and_then(|ids| ids.split_at_checked(38))
            .unwrap();
        assert!(registered.contains(&format!("$class = '{class}'")));
        assert!(registered.contains(&format!(r"LanguageProfile\0x00000411\{profile}")));
    }

    #[test]
    fn the_model_script_waits_as_long_as_the_engine_may_take_to_start() {
        let script = include_str!("../../../packaging/windows/enable-tsumugi.ps1");
        let limit = kanade_ipc::ENGINE_STARTUP_TIMEOUT.as_secs();
        assert!(script.contains(&format!("[int]$StartupSeconds = {limit}")));
    }
}
