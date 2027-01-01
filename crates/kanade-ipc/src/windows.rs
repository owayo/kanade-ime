//! Local named pipes with overlapped deadlines. This module creates no threads.
use std::{
    ffi::c_void,
    io::{self, Read, Write},
    os::windows::io::{AsRawHandle, BorrowedHandle, OwnedHandle},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
type Handle = *mut c_void;
#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: Handle,
}
#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit: i32,
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateDirectoryW(path: *const u16, security: *const SecurityAttributes) -> i32;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *const SecurityAttributes,
        creation: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    fn CreateNamedPipeW(
        name: *const u16,
        open: u32,
        mode: u32,
        instances: u32,
        out_size: u32,
        in_size: u32,
        timeout: u32,
        security: *const SecurityAttributes,
    ) -> Handle;
    fn ConnectNamedPipe(pipe: Handle, overlap: *mut Overlapped) -> i32;
    fn DisconnectNamedPipe(pipe: Handle) -> i32;
    fn WaitNamedPipeW(name: *const u16, timeout: u32) -> i32;
    fn GetNamedPipeServerProcessId(pipe: Handle, pid: *mut u32) -> i32;
    fn GetNamedPipeClientProcessId(pipe: Handle, pid: *mut u32) -> i32;
    fn PeekNamedPipe(
        pipe: Handle,
        buffer: *mut u8,
        size: u32,
        read: *mut u32,
        available: *mut u32,
        left: *mut u32,
    ) -> i32;
    fn ReadFile(
        file: Handle,
        buffer: *mut u8,
        len: u32,
        read: *mut u32,
        overlap: *mut Overlapped,
    ) -> i32;
    fn WriteFile(
        file: Handle,
        buffer: *const u8,
        len: u32,
        written: *mut u32,
        overlap: *mut Overlapped,
    ) -> i32;
    fn GetOverlappedResult(
        file: Handle,
        overlap: *mut Overlapped,
        transferred: *mut u32,
        wait: i32,
    ) -> i32;
    fn CancelIoEx(file: Handle, overlap: *const Overlapped) -> i32;
    fn CreateEventW(
        security: *const SecurityAttributes,
        manual: i32,
        initial: i32,
        name: *const u16,
    ) -> Handle;
    fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> Handle;
    fn SetEvent(event: Handle) -> i32;
    fn ResetEvent(event: Handle) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
    fn GetErrorMode() -> u32;
    fn SetErrorMode(mode: u32) -> u32;
    fn GetCurrentProcess() -> Handle;
    fn GetCurrentProcessId() -> u32;
    fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn QueryFullProcessImageNameW(
        process: Handle,
        flags: u32,
        name: *mut u16,
        len: *mut u32,
    ) -> i32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn GetLongPathNameW(path: *const u16, long: *mut u16, len: u32) -> u32;
    fn K32GetMappedFileNameW(
        process: Handle,
        address: *const c_void,
        name: *mut u16,
        size: u32,
    ) -> u32;
    fn CompareStringOrdinal(
        first: *const u16,
        first_len: i32,
        second: *const u16,
        second_len: i32,
        ignore_case: i32,
    ) -> i32;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}
#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: u32,
        information: *mut c_void,
        len: u32,
        required: *mut u32,
    ) -> i32;
    fn GetSidSubAuthorityCount(sid: *const c_void) -> *const u8;
    fn GetSidSubAuthority(sid: *const c_void, index: u32) -> *const u32;
    fn ConvertSidToStringSidW(sid: *const c_void, string: *mut *mut u16) -> i32;
    fn ConvertStringSidToSidW(string: *const u16, sid: *mut *mut c_void) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string: *const u16,
        revision: u32,
        descriptor: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn GetSecurityInfo(
        object: Handle,
        kind: i32,
        information: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn SetSecurityInfo(
        object: Handle,
        kind: i32,
        information: u32,
        owner: *const c_void,
        group: *const c_void,
        dacl: *const c_void,
        sacl: *const c_void,
    ) -> u32;
    fn GetAce(list: *const c_void, index: u32, entry: *mut *mut c_void) -> i32;
    fn SetEntriesInAclW(
        count: u32,
        entries: *const ExplicitAccess,
        old: *const c_void,
        new: *mut *mut c_void,
    ) -> u32;
}
#[repr(C)]
struct Trustee {
    multiple: *mut c_void,
    operation: i32,
    form: i32,
    kind: i32,
    name: *mut c_void,
}
#[repr(C)]
struct ExplicitAccess {
    permissions: u32,
    mode: i32,
    inheritance: u32,
    trustee: Trustee,
}
struct Owned(Handle);
unsafe impl Send for Owned {}
impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
fn owned(handle: Handle) -> io::Result<Owned> {
    if handle.is_null() || handle as isize == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(Owned(handle))
    }
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Keeps Windows from recording this process when it ends abnormally.
///
/// A record holds the stacks of the process, and with them the reading that is
/// being typed. Windows keeps such records in the user's folder and may send
/// them on. Every program of ours that handles input or stored learning calls
/// this before anything else. Programs started from here inherit the mode,
/// which is how the conversion worker gets it. The input method does not call
/// it: the process it is loaded into belongs to an application.
pub fn leave_no_crash_record() {
    // SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX. This also holds for an
    // end that no exception handler sees, such as `std::process::abort`.
    unsafe { SetErrorMode(GetErrorMode() | 0x0001 | 0x0002) };
}

// A manual-reset event broadcasts the applied setting to idle TSF clients.
// Its random name is sent on the verified engine connection. An engine never
// adopts an existing event. All handles disappear when their owners exit.
fn space_event_name(id: u64) -> Vec<u16> {
    wide(&format!("Local\\Kanade.IdleSpace.{id:016x}"))
}
const SYNCHRONIZE: u32 = 0x0010_0000;

pub struct SpacePublisher {
    pub id: u64,
    event: Owned,
}
impl SpacePublisher {
    pub fn create(fullwidth: bool) -> io::Result<Self> {
        use std::hash::{BuildHasher, RandomState};
        let id = RandomState::new().hash_one(std::process::id()).max(1);
        let name = space_event_name(id);
        let handle = unsafe { CreateEventW(null(), 1, fullwidth.into(), name.as_ptr()) };
        let status = io::Error::last_os_error();
        let event = owned(handle)?;
        if status.raw_os_error() == Some(183) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        // AppContainers have their own namespace. Those clients learn the
        // width on the authenticated input pipe using the normal Test/Down path.
        Ok(Self { id, event })
    }
    pub fn publish(&self, fullwidth: bool) {
        // The engine owns the handle for the publisher's lifetime.
        unsafe {
            if fullwidth {
                SetEvent(self.event.0);
            } else {
                ResetEvent(self.event.0);
            }
        }
    }
}

pub struct SpaceReader {
    event: Owned,
}
impl SpaceReader {
    pub fn open(id: u64) -> Option<Self> {
        if id == 0 {
            return None;
        }
        let name = space_event_name(id);
        owned(unsafe { OpenEventW(SYNCHRONIZE, 0, name.as_ptr()) })
            .ok()
            .map(|event| Self { event })
    }
    pub fn fullwidth(&self) -> Option<bool> {
        match unsafe { WaitForSingleObject(self.event.0, 0) } {
            0 => Some(true),
            258 => Some(false),
            _ => None,
        }
    }
}
fn session(pid: u32) -> io::Result<u32> {
    let mut id = 0;
    if unsafe { ProcessIdToSessionId(pid, &mut id) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(id)
}
/// The token of `process`, to be read only.
fn token(process: Handle) -> io::Result<Owned> {
    let mut token = null_mut();
    // TOKEN_QUERY.
    if unsafe { OpenProcessToken(process, 8, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    owned(token)
}
/// `SECURITY_MANDATORY_MEDIUM_RID`: no ordinary desktop process has less.
const MEDIUM_INTEGRITY: u32 = 0x2000;

/// Whether `process` runs in a sandbox: in an AppContainer, or with less
/// integrity than a desktop process. A program started inside a sandbox keeps
/// its user, its logon session and the path of its image, so none of those
/// tells it from the same program on the desktop.
fn sandboxed(process: Handle) -> io::Result<bool> {
    confined(&token(process)?)
}
fn confined(token: &Owned) -> io::Result<bool> {
    let mut len = 0;
    let mut container = 0u32;
    // TokenIsAppContainer.
    if unsafe { GetTokenInformation(token.0, 29, (&raw mut container).cast(), 4, &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // TokenIntegrityLevel: a pointer to a SID, which follows in the buffer.
    // Units of eight bytes keep both aligned.
    let mut label = [0u64; 16];
    let size = std::mem::size_of_val(&label) as u32;
    if unsafe { GetTokenInformation(token.0, 25, label.as_mut_ptr().cast(), size, &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let integrity = unsafe {
        let sid = *label.as_ptr().cast::<*const c_void>();
        // The last part of the SID is the level.
        match (*GetSidSubAuthorityCount(sid)).checked_sub(1) {
            Some(last) => *GetSidSubAuthority(sid, last.into()),
            None => return Err(io::ErrorKind::InvalidData.into()),
        }
    };
    Ok(container != 0 || integrity < MEDIUM_INTEGRITY)
}
fn sid(process: Handle) -> io::Result<String> {
    let token = token(process)?;
    let mut len = 0;
    unsafe {
        GetTokenInformation(token.0, 1, null_mut(), 0, &mut len);
    }
    if len == 0 || len > 65536 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut buffer = vec![0u8; len as usize];
    if unsafe { GetTokenInformation(token.0, 1, buffer.as_mut_ptr().cast(), len, &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let ptr = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast::<*mut c_void>()) };
    sid_text(ptr)
}
/// A SID that the system handed out, in its text form.
fn sid_text(sid: *const c_void) -> io::Result<String> {
    let mut string = null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut string) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut size = 0;
    while size < 256 && unsafe { *string.add(size) } != 0 {
        size += 1;
    }
    let result = String::from_utf16(unsafe { std::slice::from_raw_parts(string, size) })
        .map_err(|_| io::ErrorKind::InvalidData.into());
    unsafe {
        LocalFree(string.cast());
    }
    result
}

/// The program expected at the other end of a pipe, and how its path is
/// written.
///
/// A drive letter is resolved in the caller's view of the system. A sandboxed
/// process may not see the drive letter of every volume: the system then
/// reports another process's image by its native path, and a Win32 path never
/// matches it. A native path needs no drive letter, so a caller that may run
/// in a sandbox names the program by its native path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Program {
    /// A path with a drive letter, such as
    /// `C:\Program Files\Kanade\kanade-engine.exe`.
    Win32(PathBuf),
    /// A path in the object manager's namespace, such as
    /// `\Device\HarddiskVolume3\Program Files\Kanade\kanade-engine.exe`.
    Native(PathBuf),
}

/// `PROCESS_NAME_NATIVE`. The system keeps this name from the start of the
/// process. The Win32 path that it gives without the flag follows the file: an
/// update that moves the image of a running program changes that one only.
const NATIVE_NAME: u32 = 1;

fn image_name(process: Handle, flags: u32) -> io::Result<String> {
    let mut buffer = vec![0u16; 32768];
    let mut len = buffer.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process, flags, buffer.as_mut_ptr(), &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    String::from_utf16(&buffer[..len as usize]).map_err(|_| io::ErrorKind::InvalidData.into())
}

/// The native path of this process's executable, as it was started.
pub fn native_executable() -> io::Result<PathBuf> {
    image_name(unsafe { GetCurrentProcess() }, NATIVE_NAME).map(PathBuf::from)
}

/// The native path of the file mapped at `address` in this process, such as
/// the base address of a loaded module. Reading it needs no drive letter. The
/// address is only looked up, never read. The path is that of the file now:
/// once an update has moved the file, it leads to where the file was moved.
pub fn native_path_of(address: usize) -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    let len = unsafe {
        K32GetMappedFileNameW(
            GetCurrentProcess(),
            address as *const c_void,
            buffer.as_mut_ptr(),
            buffer.len() as u32,
        )
    } as usize;
    if len == 0 || len >= buffer.len() {
        return Err(io::Error::last_os_error());
    }
    String::from_utf16(&buffer[..len])
        .map(PathBuf::from)
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

/// The program of `process` by the path that the system has for it, with
/// short names written out. A process names itself by the path it was started
/// with, and that may go through a link or a short name: the same program then
/// has another name. Empty where the system does not tell: such a program may
/// be any.
fn program_of(process: Handle) -> String {
    let Ok(path) = image_name(process, 0) else {
        return String::new();
    };
    // Writing out a short name reads the folders on the way, and this can run
    // on the thread that takes the keys. Every short name has this character.
    if !path.contains('~') {
        return path;
    }
    let mut long = vec![0u16; 32768];
    let len =
        unsafe { GetLongPathNameW(wide(&path).as_ptr(), long.as_mut_ptr(), long.len() as u32) }
            as usize;
    match long.get(..len) {
        Some(long) if len != 0 => String::from_utf16(long).unwrap_or_default(),
        _ => String::new(),
    }
}
/// The program that a full path leads to through a link or a short name, by
/// the path that the system has for a process of it. None for a path that
/// leads nowhere else, and for one that is not on a fixed drive: a share that
/// does not answer would hold up the caller for long.
pub fn linked_program(path: &str) -> Option<String> {
    const FIXED: u32 = 3;
    let path = path.trim_matches('"');
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let (drive, rest) = path.split_once(':')?;
    let full = drive.len() == 1 && rest.starts_with(['\\', '/']);
    if !full || unsafe { GetDriveTypeW(wide(&format!(r"{drive}:\")).as_ptr()) } != FIXED {
        return None;
    }
    // An update may have removed the program, and an entry may leave out its
    // extension. The link is then further up in the path.
    let path = path.replace('/', r"\");
    let mut known = Path::new(&path);
    let mut gone = vec![];
    let program = loop {
        if let Ok(real) = std::fs::canonicalize(known) {
            break gone.iter().rev().fold(real, |path, name| path.join(name));
        }
        gone.push(known.file_name()?);
        known = known.parent()?;
    };
    let program = program.to_str()?;
    let program = program.strip_prefix(r"\\?\").unwrap_or(program);
    (!same_file_name(program, &path)).then(|| program.to_owned())
}
/// The program of this process, as `Pipe::peer_program` tells it of a peer.
pub(crate) fn own_program() -> &'static str {
    static OWN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    OWN.get_or_init(|| program_of(unsafe { GetCurrentProcess() }))
}

/// Whether two paths name the same file as Windows compares file names:
/// ordinally, ignoring case. A leading `\\?\` is not part of the name.
pub fn same_file_name(first: &str, second: &str) -> bool {
    let first: Vec<u16> = first.trim_start_matches("\\\\?\\").encode_utf16().collect();
    let second: Vec<u16> = second
        .trim_start_matches("\\\\?\\")
        .encode_utf16()
        .collect();
    let (Ok(first_len), Ok(second_len)) = (i32::try_from(first.len()), i32::try_from(second.len()))
    else {
        return false;
    };
    // CSTR_EQUAL.
    unsafe { CompareStringOrdinal(first.as_ptr(), first_len, second.as_ptr(), second_len, 1) == 2 }
}
/// The installed engine's endpoint for this user and logon session.
pub fn endpoint() -> io::Result<String> {
    named("kanade-ime")
}
/// The endpoint of an isolated engine. A test or development instance passes
/// its own label, so it never takes or reaches the installed engine's pipe.
/// The user and session stay part of the name.
pub fn instance_endpoint(label: &str) -> io::Result<String> {
    if label.is_empty()
        || label.len() > 64
        || !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    named(&format!("kanade-ime.{label}"))
}
fn named(prefix: &str) -> io::Result<String> {
    let identity = sid(unsafe { GetCurrentProcess() })?;
    let hash = crate::fingerprint(identity.as_bytes());
    Ok(format!(
        "\\\\.\\pipe\\{prefix}.{hash:016x}.{}.engine",
        session(unsafe { GetCurrentProcessId() })?
    ))
}
/// Creates an object with the access list that `sddl` describes.
fn with_access<T>(sddl: &str, create: impl FnOnce(&SecurityAttributes) -> T) -> io::Result<T> {
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(sddl).as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let created = create(&SecurityAttributes {
        length: std::mem::size_of::<SecurityAttributes>() as u32,
        descriptor,
        inherit: 0,
    });
    unsafe {
        LocalFree(descriptor);
    }
    Ok(created)
}

/// The system and the administrators, who can use any file of this user.
const SYSTEM: &str = "S-1-5-18";
const ADMINISTRATORS: &str = "S-1-5-32-544";

/// Creates a folder that only this user, the system and the administrators can
/// use, or checks that the one there is such a folder. Refused are a folder
/// that another user made or may use, a link, and any other folder that the
/// system looks up elsewhere.
pub(crate) fn private_directory(path: &Path) -> io::Result<()> {
    use std::os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    };
    let user = sid(unsafe { GetCurrentProcess() })?;
    // What is made in the folder inherits the list.
    let sddl =
        format!("D:P(A;OICI;FA;;;{user})(A;OICI;FA;;;{SYSTEM})(A;OICI;FA;;;{ADMINISTRATORS})");
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let created = with_access(&sddl, |attributes| {
        match unsafe { CreateDirectoryW(name.as_ptr(), attributes) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    })?;
    match created {
        // ERROR_ALREADY_EXISTS
        Err(error) if error.raw_os_error() == Some(183) => {}
        created => return created,
    }
    // READ_CONTROL and FILE_READ_ATTRIBUTES. FILE_FLAG_BACKUP_SEMANTICS opens
    // a folder and FILE_FLAG_OPEN_REPARSE_POINT a link, not what it leads to.
    let folder = std::fs::File::options()
        .access_mode(0x0002_0000 | 0x0080)
        .custom_flags(0x0200_0000 | 0x0020_0000)
        .open(path)?;
    // FILE_ATTRIBUTE_DIRECTORY without FILE_ATTRIBUTE_REPARSE_POINT
    if folder.metadata()?.file_attributes() & (0x0010 | 0x0400) != 0x0010
        || !private_to(folder.as_raw_handle(), &user)?
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}
/// Whether nobody owns a file or folder, or is given access to it, but `user`,
/// the system and the administrators.
fn private_to(object: Handle, user: &str) -> io::Result<bool> {
    let (mut owner, mut list, mut descriptor) = (null_mut(), null_mut(), null_mut());
    // SE_FILE_OBJECT; OWNER_SECURITY_INFORMATION and DACL_SECURITY_INFORMATION.
    let code = unsafe {
        GetSecurityInfo(
            object,
            1,
            1 | 4,
            &mut owner,
            null_mut(),
            &mut list,
            null_mut(),
            &mut descriptor,
        )
    };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    let trusted = |sid: *const c_void| {
        sid_text(sid).map(|sid| sid == user || sid == SYSTEM || sid == ADMINISTRATORS)
    };
    let result = (|| {
        // Without a list everyone may do everything.
        if list.is_null() || !trusted(owner)? {
            return Ok(false);
        }
        // ACL: the number of entries follows the revision and the size.
        let entries = unsafe { *list.cast::<u16>().add(2) };
        for index in 0..u32::from(entries) {
            let mut entry = null_mut();
            if unsafe { GetAce(list, index, &mut entry) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // An entry of type 0 allows and one of type 1 denies. In both the
            // SID follows a header and a mask of four bytes each.
            let private = match unsafe { *entry.cast::<u8>() } {
                0 => trusted(unsafe { entry.cast::<u8>().add(8) }.cast())?,
                kind => kind == 1,
            };
            if !private {
                return Ok(false);
            }
        }
        Ok(true)
    })();
    unsafe {
        LocalFree(descriptor);
    }
    result
}

/// The two groups every packaged application belongs to: the ordinary ones
/// and those with fewer privileges. The pipe admits the same two.
const PACKAGES: [&str; 2] = ["S-1-15-2-1", "S-1-15-2-2"];

/// Adds `access` for every packaged application to the access list of a
/// kernel object. `object` must allow reading and writing that list.
fn grant_to_packages(object: Handle, access: u32) -> io::Result<()> {
    // SE_KERNEL_OBJECT and DACL_SECURITY_INFORMATION.
    const KERNEL_OBJECT: i32 = 6;
    const ACCESS_LIST: u32 = 4;
    // These three report their error as their result.
    let done = |code: u32| match code {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    };
    let mut current = null_mut();
    let mut descriptor = null_mut();
    done(unsafe {
        GetSecurityInfo(
            object,
            KERNEL_OBJECT,
            ACCESS_LIST,
            null_mut(),
            null_mut(),
            &mut current,
            null_mut(),
            &mut descriptor,
        )
    })?;
    let mut groups = [null_mut(); PACKAGES.len()];
    let result = (|| {
        // An object without a list is open to everyone already. A list made
        // of these entries alone would close it to everyone else.
        if current.is_null() {
            return Ok(());
        }
        for (group, name) in groups.iter_mut().zip(PACKAGES) {
            if unsafe { ConvertStringSidToSidW(wide(name).as_ptr(), group) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let entries = groups.map(|group| ExplicitAccess {
            permissions: access,
            // GRANT_ACCESS: merged with what the group already has.
            mode: 1,
            inheritance: 0,
            trustee: Trustee {
                multiple: null_mut(),
                operation: 0,
                // TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP.
                form: 0,
                kind: 5,
                name: group,
            },
        });
        let mut extended = null_mut();
        done(unsafe {
            SetEntriesInAclW(
                entries.len() as u32,
                entries.as_ptr(),
                current,
                &mut extended,
            )
        })?;
        let set = done(unsafe {
            SetSecurityInfo(
                object,
                KERNEL_OBJECT,
                ACCESS_LIST,
                null(),
                null(),
                extended,
                null(),
            )
        });
        unsafe {
            LocalFree(extended);
        }
        set
    })();
    unsafe {
        for group in groups {
            LocalFree(group);
        }
        LocalFree(descriptor);
    }
    result
}

/// Lets the sandboxed peers that the pipe admits identify this process.
///
/// A frontend checks which program serves the pipe, and as which user,
/// before it sends a key. For that it opens the serving process and its
/// token, which a packaged application may not do by default: such a host
/// could open the pipe and still never connect. This grants every package
/// the two rights that check needs and nothing more: the limited query
/// right on the process, and the right to read its token. The first shows
/// the image name, the command line, the exit status and the process's time
/// and I/O counters; the second the user, groups and privileges. Neither
/// allows reading memory, waiting for, or changing the process. The
/// counters move with every request, so a package that polls them can tell
/// when the user types, though not what; a password field never reaches
/// this process. Call it once in a process that serves an endpoint.
pub fn identify_to_packages() -> io::Result<()> {
    // PROCESS_QUERY_LIMITED_INFORMATION. The pseudo-handle has every right.
    grant_to_packages(unsafe { GetCurrentProcess() }, 0x1000)?;
    let mut token = null_mut();
    // READ_CONTROL and WRITE_DAC, to read and write the token's access list.
    if unsafe { OpenProcessToken(GetCurrentProcess(), 0x0006_0000, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = owned(token)?;
    // TOKEN_QUERY.
    grant_to_packages(token.0, 0x0008)
}

/// Whether connecting was refused because the program that serves the pipe is
/// not the expected one. Trying again does not change that. A failure of the
/// system, such as a missing pipe or a denied access, carries its own code.
pub fn served_by_another_program(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied && error.raw_os_error().is_none()
}

/// Checks the process at the other end of `pipe` and returns a handle to it,
/// so that whatever else is asked is asked of that very process.
fn verify(pipe: Handle, server: bool, expected: Option<&Program>) -> io::Result<Owned> {
    let mut pid = 0;
    let ok = unsafe {
        if server {
            GetNamedPipeServerProcessId(pipe, &mut pid)
        } else {
            GetNamedPipeClientProcessId(pipe, &mut pid)
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let process = owned(unsafe { OpenProcess(0x1000, 0, pid) })?;
    if sid(process.0)? != sid(unsafe { GetCurrentProcess() })?
        || session(pid)? != session(unsafe { GetCurrentProcessId() })?
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if let Some(expected) = expected {
        // The peer's image is read in the form the expected path is written
        // in, so that the two are comparable.
        let (flags, path) = match expected {
            Program::Win32(path) => (0, path),
            Program::Native(path) => (NATIVE_NAME, path),
        };
        if !same_file_name(&image_name(process.0, flags)?, &path.to_string_lossy()) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(process)
}
// Each pipe end acquires its own manual-reset event on first I/O. The
// listener's ConnectNamedPipe event belongs to the accept call alone.
#[derive(Default)]
struct Completion {
    event: Option<Owned>,
    #[cfg(test)]
    created: usize,
    #[cfg(test)]
    per_operation: bool,
}

impl Completion {
    fn prepare(&mut self) -> io::Result<Handle> {
        if let Some(event) = &self.event {
            if unsafe { ResetEvent(event.0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(event.0);
        }
        let event = owned(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        #[cfg(test)]
        {
            self.created += 1;
        }
        Ok(self.event.insert(event).0)
    }
}

/// Lets the engine end one server connection while its owner waits for input.
/// The owner keeps sole access to its OVERLAPPED, buffer and completion event.
pub struct PipeDisconnect(OwnedHandle);

impl PipeDisconnect {
    pub fn disconnect(&self) -> io::Result<()> {
        // Cancelling only outstanding I/O would miss a thread between reads.
        // Disconnect the instance itself so the client also sees the loss.
        if unsafe { DisconnectNamedPipe(self.0.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// How long opening a pipe waits while every instance is taken.
const BUSY_LIMIT: Duration = Duration::from_millis(50);

pub struct Pipe {
    handle: Owned,
    completion: Completion,
    deadline: Option<Instant>,
    /// The process at the other end, as the listener verified it. Absent on a
    /// frontend's end.
    client: Option<Owned>,
}
impl Pipe {
    /// Duplicate the accepted handle so a concurrent close cannot cause a
    /// later disconnect to target a reused handle in another connection.
    pub fn disconnect_handle(&self) -> io::Result<PipeDisconnect> {
        // SAFETY: this pipe owns the handle for the duration of the borrow.
        let handle = unsafe { BorrowedHandle::borrow_raw(self.handle.0) };
        handle.try_clone_to_owned().map(PipeDisconnect)
    }

    /// Whether the client of this connection runs in a sandbox. One whose
    /// token cannot be read is not taken for more than that; it still converts.
    pub fn peer_is_sandboxed(&self) -> bool {
        self.client
            .as_ref()
            .is_some_and(|client| sandboxed(client.0).unwrap_or(true))
    }
    /// The program of the client by the path that the system has for it. What
    /// the client calls itself may be another path of the same program. Empty
    /// where the system does not tell.
    pub fn peer_program(&self) -> Option<String> {
        Some(program_of(self.client.as_ref()?.0))
    }

    /// Management is restricted to the installed settings executable, which is
    /// `name` beside this program. Input hosts retain conversion access without
    /// gaining access to stored learning records.
    ///
    /// Both programs are named by the path they were started from. An update
    /// moves the files of running programs, and a settings window that stays
    /// open is still the program that was installed. To be started from that
    /// path a program has to be written there first, and who may write there
    /// can replace the settings program itself. A program that was started
    /// elsewhere is refused even if its file has been moved there since.
    ///
    /// A sandboxed program can start that executable as well, and it then runs
    /// inside the same sandbox: it is refused there, as the program that
    /// started it would be.
    pub fn verify_management_peer(&self, name: &str) -> io::Result<()> {
        let expected = Program::Native(native_executable()?.with_file_name(name));
        let peer = verify(self.handle.0, false, Some(&expected))?;
        if sandboxed(peer.0)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    /// Connects to the installed engine after checking that `expected_server`
    /// serves it, as this user in this logon session.
    pub fn connect(expected_server: &Program) -> io::Result<Self> {
        Self::connect_or_start(expected_server, || {})
    }

    /// Calls the supervisor hook only when opening the installed pipe itself
    /// returns ERROR_FILE_NOT_FOUND. Peer verification never triggers it.
    pub fn connect_or_start(expected_server: &Program, absent: impl FnOnce()) -> io::Result<Self> {
        Self::open_verified(&endpoint()?, expected_server, absent)
    }
    /// Connects to a named endpoint, for an isolated instance.
    pub fn connect_to(endpoint: &str, expected_server: &Program) -> io::Result<Self> {
        Self::open_verified(endpoint, expected_server, || {})
    }
    fn open_verified(
        endpoint: &str,
        expected_server: &Program,
        absent: impl FnOnce(),
    ) -> io::Result<Self> {
        let name = wide(endpoint);
        // The listener offers one instance at a time. Opening reports
        // ERROR_PIPE_BUSY until it offers the next one, and also to a peer
        // that loses the same instance to another. The wait says only that
        // an instance was free, so open again after each wait, for no longer
        // than the limit. A missing pipe is reported at once.
        let started = Instant::now();
        let handle = loop {
            let error = match owned(unsafe {
                CreateFileW(
                    name.as_ptr(),
                    0xc0000000,
                    0,
                    null(),
                    3,
                    0x40000000,
                    null_mut(),
                )
            }) {
                Ok(handle) => break handle,
                Err(error) => error,
            };
            let code = error.raw_os_error();
            let left = BUSY_LIMIT.saturating_sub(started.elapsed());
            if code != Some(231) || left.is_zero() {
                if code == Some(2) {
                    absent();
                }
                return Err(error);
            }
            // Rounded up: zero would stand for the pipe's own default.
            unsafe { WaitNamedPipeW(name.as_ptr(), left.as_millis() as u32 + 1) };
        };
        verify(handle.0, true, Some(expected_server))?;
        Ok(Self {
            handle,
            completion: Completion::default(),
            deadline: Some(Instant::now() + crate::KEY_TIMEOUT),
            client: None,
        })
    }
    pub fn begin(&mut self, timeout: Duration) {
        self.deadline = Some(Instant::now() + timeout);
    }
    /// Whether the peer still holds its end. Reads nothing and never blocks.
    /// Unread bytes outside an exchange are not a reply to anything, so they
    /// count as a broken connection too.
    pub fn peer_open(&self) -> bool {
        let mut available = 0;
        unsafe {
            PeekNamedPipe(
                self.handle.0,
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            ) != 0
                && available == 0
        }
    }
    /// Server side of a long-lived connection: waits without limit for a
    /// frame to begin, then requires the whole frame within `limit`.
    pub fn read_idle_frame(&mut self, limit: Duration) -> io::Result<Option<Vec<u8>>> {
        self.deadline = None;
        crate::read_idle_frame(self, |pipe| {
            pipe.begin(limit);
            Ok(())
        })
    }
    fn complete(&self, overlap: &mut Overlapped, pending: bool) -> io::Result<usize> {
        let timeout = self
            .deadline
            .map(|d| {
                d.saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(0xfffffffe) as u32
            })
            .unwrap_or(u32::MAX);
        if pending && unsafe { WaitForSingleObject(overlap.event, timeout) } != 0 {
            unsafe {
                // Cancellation can race successful completion. Drain either
                // result before releasing the buffer or reusing the event.
                CancelIoEx(self.handle.0, overlap);
                let mut ignored = 0;
                GetOverlappedResult(self.handle.0, overlap, &mut ignored, 1);
            }
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut transferred = 0;
        if unsafe { GetOverlappedResult(self.handle.0, overlap, &mut transferred, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(transferred as usize)
    }
    // Both directions require exclusive access through completion, including
    // cancellation. Only the event survives, never the OVERLAPPED or buffer.
    fn operation(&mut self, read: Option<&mut [u8]>, write: Option<&[u8]>) -> io::Result<usize> {
        let mut overlap = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            event: self.completion.prepare()?,
        };
        // For the comparison only, keep the event on the stack until return,
        // exactly as before reuse was introduced.
        #[cfg(test)]
        let _temporary = self
            .completion
            .event
            .take_if(|_| self.completion.per_operation);
        let ok = unsafe {
            if let Some(buffer) = read {
                ReadFile(
                    self.handle.0,
                    buffer.as_mut_ptr(),
                    buffer.len().min(u32::MAX as usize) as u32,
                    null_mut(),
                    &mut overlap,
                )
            } else if let Some(buffer) = write {
                WriteFile(
                    self.handle.0,
                    buffer.as_ptr(),
                    buffer.len().min(u32::MAX as usize) as u32,
                    null_mut(),
                    &mut overlap,
                )
            } else {
                return Ok(0);
            }
        };
        if ok == 0 && io::Error::last_os_error().raw_os_error() != Some(997) {
            return Err(io::Error::last_os_error());
        }
        self.complete(&mut overlap, ok == 0)
    }
}
impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.operation(Some(buf), None)
    }
}
impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.operation(None, Some(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl crate::frontend::Transport for Pipe {
    fn exchange(&mut self, request: &crate::Request) -> io::Result<crate::Response> {
        self.begin(crate::KEY_TIMEOUT);
        crate::send(self, request)?;
        crate::receive(self)
    }
    fn notify(&mut self, request: &crate::Request) -> io::Result<()> {
        self.begin(crate::KEY_TIMEOUT);
        crate::send(self, request)
    }
    fn is_open(&mut self) -> bool {
        self.peer_open()
    }
}
/// Why `Listener::accept` returned no connection.
#[derive(Debug)]
pub enum Refusal {
    /// This peer only: it left before it was accepted, or it is not this
    /// user's process in this session. The listener is unaffected.
    Peer(io::Error),
    /// No pipe instance could be offered. Nobody can connect until a later
    /// call succeeds.
    Listener(io::Error),
}
pub struct Listener {
    /// The instance offered to the next peer. Absent after one could not be
    /// created; `accept` creates it again.
    next: Option<Owned>,
    name: Vec<u16>,
}
impl Listener {
    pub fn bind() -> io::Result<Self> {
        Self::bind_to(&endpoint()?)
    }
    /// Listens on a named endpoint, for an isolated instance.
    pub fn bind_to(endpoint: &str) -> io::Result<Self> {
        let name = wide(endpoint);
        Ok(Self {
            next: Some(instance(&name, true)?),
            name,
        })
    }
    /// Waits for the next peer. A refusal never ends the listener: call again.
    pub fn accept(&mut self) -> Result<Pipe, Refusal> {
        let offered = match &self.next {
            Some(offered) => offered.0,
            None => {
                self.next
                    .insert(instance(&self.name, false).map_err(Refusal::Listener)?)
                    .0
            }
        };
        // Without an event nothing can be waited for; that is no peer's fault.
        let event =
            owned(unsafe { CreateEventW(null(), 1, 0, null()) }).map_err(Refusal::Listener)?;
        if let Err(error) = connect(offered, &event) {
            // A peer that opened the pipe and left before this call leaves the
            // instance unusable. Offer a new one in its place.
            self.next = instance(&self.name, false).ok();
            return Err(Refusal::Peer(error));
        }
        // Offer the next instance before checking this peer, so that another
        // one is not turned away meanwhile. If none can be created this peer
        // is still served, and the next call reports the listener's failure.
        let connected = match instance(&self.name, false) {
            Ok(fresh) => self.next.replace(fresh),
            Err(_) => self.next.take(),
        }
        .ok_or_else(|| Refusal::Listener(io::ErrorKind::NotFound.into()))?;
        let peer = verify(connected.0, false, None).map_err(Refusal::Peer)?;
        Ok(Pipe {
            handle: connected,
            completion: Completion::default(),
            deadline: None,
            client: Some(peer),
        })
    }
}
/// Completes one peer's connection to an offered instance.
fn connect(pipe: Handle, event: &Owned) -> io::Result<()> {
    let mut overlap = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: event.0,
    };
    let ok = unsafe { ConnectNamedPipe(pipe, &mut overlap) };
    let error = io::Error::last_os_error();
    match (ok, error.raw_os_error()) {
        // ERROR_IO_PENDING: no peer yet.
        (0, Some(997)) => {
            if unsafe { WaitForSingleObject(event.0, u32::MAX) } != 0 {
                let error = io::Error::last_os_error();
                unsafe {
                    CancelIoEx(pipe, &overlap);
                    let mut ignored = 0;
                    GetOverlappedResult(pipe, &mut overlap, &mut ignored, 1);
                }
                return Err(error);
            }
            let mut count = 0;
            if unsafe { GetOverlappedResult(pipe, &mut overlap, &mut count, 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        // ERROR_PIPE_CONNECTED: the peer arrived before this call.
        (0, Some(535)) => Ok(()),
        (0, _) => Err(error),
        _ => Ok(()),
    }
}
fn instance(name: &[u16], first: bool) -> io::Result<Owned> {
    let user = sid(unsafe { GetCurrentProcess() })?;
    let sddl = format!(
        "D:(A;;GA;;;{user})(A;;0x0012019b;;;S-1-15-2-1)(A;;0x0012019b;;;S-1-15-2-2)S:(ML;;NW;;;LW)"
    );
    let handle = with_access(&sddl, |attributes| unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            3 | 0x40000000 | if first { 0x00080000 } else { 0 },
            8,
            255,
            65536,
            65536,
            50,
            attributes,
        )
    })?;
    owned(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn private_endpoint() -> String {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        instance_endpoint(&format!(
            "unit-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
        .unwrap()
    }
    /// Opens the pipe as any process of this user can, without a handshake.
    fn open(endpoint: &str) -> std::fs::File {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(endpoint)
            .unwrap()
    }
    fn this_process() -> Program {
        Program::Win32(std::env::current_exe().unwrap())
    }

    fn pipe_pair() -> (Pipe, Pipe) {
        let name = private_endpoint();
        let mut listener = Listener::bind_to(&name).unwrap();
        let client = Pipe::connect_to(&name, &this_process()).unwrap();
        (client, listener.accept().unwrap())
    }

    #[test]
    fn immediate_and_partial_transfers_share_one_event_per_pipe_end() {
        let (mut client, mut server) = pipe_pair();
        let mut buffer = [0; 4];
        for byte in 1..=8 {
            // The bytes are already queued, but the read can return fewer
            // than requested. Alternate directions on the same two handles.
            client.write_all(&[byte; 2]).unwrap();
            assert_eq!(server.read(&mut buffer).unwrap(), 2);
            assert_eq!(&buffer[..2], &[byte; 2]);
            server.write_all(&[byte]).unwrap();
            client.read_exact(&mut buffer[..1]).unwrap();
            assert_eq!(buffer[0], byte);
        }
        assert_eq!(client.completion.created, 1);
        assert_eq!(server.completion.created, 1);
        assert_ne!(
            client.completion.event.as_ref().unwrap().0,
            server.completion.event.as_ref().unwrap().0
        );
    }

    #[test]
    fn a_previous_signal_is_cleared_before_submitting_the_next_io() {
        let mut completion = Completion::default();
        let event = completion.prepare().unwrap();
        assert_ne!(unsafe { SetEvent(event) }, 0);
        assert_eq!(unsafe { WaitForSingleObject(event, 0) }, 0);
        assert_eq!(completion.prepare().unwrap(), event);
        assert_eq!(unsafe { WaitForSingleObject(event, 0) }, 258);
    }

    #[test]
    fn cancelled_reads_are_drained_before_a_quiet_pipe_resumes() {
        let (mut client, mut server) = pipe_pair();
        // A stalled body leaves a pending read after several immediate ones.
        client.write_all(&[2, 0, 0, 0, 1]).unwrap();
        assert_eq!(
            server
                .read_idle_frame(Duration::from_millis(20))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        let event = server.completion.event.as_ref().unwrap().0;
        for _ in 0..3 {
            server.begin(Duration::ZERO);
            assert_eq!(
                server.read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
            // Cancellation has finished even though the deadline expired.
            assert_eq!(unsafe { WaitForSingleObject(event, 0) }, 0);
        }

        // The expired deadline must not apply to the next wait for a first
        // byte. A cancelled read must not consume that byte either.
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            crate::write_frame(&mut client, &[3, 4]).unwrap();
            client
        });
        let frame = server
            .read_idle_frame(crate::FRAME_TIMEOUT)
            .unwrap()
            .unwrap();
        assert_eq!(frame, [3, 4]);
        assert_eq!(server.completion.created, 1);
        drop(writer.join().unwrap());
        assert!(!server.peer_open());
        assert!(server.read(&mut [0]).is_err());
    }

    // cargo test --locked --release -p kanade-ipc --lib compare_pipe_completion_events
    //     -- --ignored --nocapture --test-threads=1
    // Counts exclude the listener event. Each sample ends at the one-way ACK
    // write, with no additional reply to synchronize the measurement.
    #[test]
    #[ignore = "isolated Windows pipe latency and process handle measurement"]
    fn compare_pipe_completion_events() {
        use crate::{Request, Response, frontend::Transport, request, response};

        fn handles() -> u32 {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetProcessHandleCount(process: Handle, count: *mut u32) -> i32;
            }
            let mut count = 0;
            assert_ne!(
                unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) },
                0
            );
            count
        }

        fn receive(pipe: &mut Pipe) -> request::Body {
            let frame = pipe.read_idle_frame(crate::FRAME_TIMEOUT).unwrap().unwrap();
            crate::decode::<Request>(&frame).unwrap().body.unwrap()
        }

        fn batch(
            client: &mut Pipe,
            mut server: Pipe,
            first: u64,
            count: u64,
        ) -> (Pipe, Vec<Duration>) {
            let revision = Some(crate::Revision {
                connection: 1,
                context: 1,
                composition: 1,
            });
            let peer = std::thread::spawn(move || {
                for seq in first..first + count {
                    assert!(
                        matches!(receive(&mut server), request::Body::Key(k) if k.event_seq == seq)
                    );
                    crate::send(
                        &mut server,
                        &Response {
                            body: Some(response::Body::Key(crate::KeyReply {
                                revision,
                                event_seq: seq,
                                consumed: true,
                                ..Default::default()
                            })),
                        },
                    )
                    .unwrap();
                    assert!(
                        matches!(receive(&mut server), request::Body::Ack(a) if a.applied && a.event_seq == seq)
                    );
                }
                server
            });
            let mut samples = Vec::with_capacity(count as usize);
            for event_seq in first..first + count {
                let key = Request {
                    body: Some(request::Body::Key(crate::KeyRequest {
                        revision,
                        event_seq,
                        key: Some(crate::Key {
                            special: crate::SpecialKey::Space as i32,
                            ..Default::default()
                        }),
                        ..Default::default()
                    })),
                };
                let ack = Request {
                    body: Some(request::Body::Ack(crate::Ack {
                        revision,
                        event_seq,
                        applied: true,
                    })),
                };
                let start = Instant::now();
                let reply = client.exchange(&key).unwrap();
                client.notify(&ack).unwrap();
                samples.push(start.elapsed());
                assert!(
                    matches!(reply.body, Some(response::Body::Key(k)) if k.event_seq == event_seq)
                );
            }
            (peer.join().unwrap(), samples)
        }

        const WARMUP: u64 = 500;
        const N: u64 = 10_000;
        for per_operation in [true, false] {
            let before = handles();
            let (mut client, mut server) = pipe_pair();
            client.completion.per_operation = per_operation;
            server.completion.per_operation = per_operation;
            let (server, _) = batch(&mut client, server, 1, WARMUP);
            let warm = handles();
            let initial = client.completion.created + server.completion.created;
            let (server, mut samples) = batch(&mut client, server, WARMUP + 1, N);
            let active = handles();
            let total = client.completion.created + server.completion.created;
            drop((client, server));
            let closed = handles();
            samples.sort_unstable();
            let ns = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1].as_nanos();
            let mode = if per_operation {
                "per-operation"
            } else {
                "reused"
            };
            println!(
                "{mode} warmup={WARMUP} n={N} events_warmup={initial} events_measured={} handles_before={before} handles_warm={warm} handles_active={active} handles_closed={closed} p50_ns={} p95_ns={} p99_ns={}",
                total - initial,
                ns(50),
                ns(95),
                ns(99)
            );
            if per_operation {
                // Each of the three frames needs two writes and at least two reads.
                assert!(total - initial >= 12 * N as usize);
            } else {
                assert_eq!(initial, 2);
                assert_eq!(total, initial);
            }
        }
    }

    #[test]
    fn an_isolated_endpoint_is_never_the_installed_one() {
        let installed = endpoint().unwrap();
        let isolated = instance_endpoint("test-1_a").unwrap();
        assert!(installed.starts_with(r"\\.\pipe\kanade-ime."));
        assert!(isolated.starts_with(r"\\.\pipe\kanade-ime.test-1_a."));
        assert_ne!(installed, isolated);
        // Both keep the user and the session, so they end alike.
        let tail = |name: &str| name.rsplitn(4, '.').take(3).collect::<Vec<_>>().join(".");
        assert_eq!(tail(&installed), tail(&isolated));
        // A label cannot leave the name it was given.
        for label in ["", "a.b", r"a\b", "a/b", "a b", "名前", &"x".repeat(65)] {
            assert!(instance_endpoint(label).is_err(), "{label}");
        }
    }
    #[test]
    fn a_peer_that_left_before_it_was_accepted_does_not_end_the_listener() {
        let name = private_endpoint();
        let mut listener = Listener::bind_to(&name).unwrap();
        for _ in 0..50 {
            // Its process ended, or its handshake gave up, right after opening.
            drop(open(&name));
            assert!(matches!(listener.accept(), Err(Refusal::Peer(_))));
        }
        // The next peer is served as if nothing had happened.
        let mut client = Pipe::connect_to(&name, &this_process()).unwrap();
        let mut server = listener.accept().unwrap();
        server.begin(Duration::from_secs(2));
        crate::write_frame(&mut client, b"ping").unwrap();
        assert_eq!(crate::read_frame(&mut server).unwrap(), b"ping");
    }
    #[test]
    fn peers_that_leave_at_any_point_leave_the_listener_serving() {
        let name = private_endpoint();
        let mut listener = Listener::bind_to(&name).unwrap();
        let peers = {
            let name = name.clone();
            std::thread::spawn(move || {
                let mut opened = 0;
                while opened < 200 {
                    // No instance is free while the last peer is being replaced.
                    let Ok(mut pipe) = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&name)
                    else {
                        std::thread::yield_now();
                        continue;
                    };
                    opened += 1;
                    if opened % 2 == 0 {
                        let _ = pipe.write_all(&[3, 0, 0]);
                    }
                }
            })
        };
        let mut accepted = 0;
        let mut refused = 0;
        while accepted + refused < 200 {
            match listener.accept() {
                Ok(_) => accepted += 1,
                Err(Refusal::Peer(_)) => refused += 1,
                Err(Refusal::Listener(error)) => panic!("the listener failed: {error}"),
            }
        }
        peers.join().unwrap();
        let _client = Pipe::connect_to(&name, &this_process()).unwrap();
        assert!(listener.accept().is_ok());
    }
    #[test]
    fn letting_packages_identify_this_process_keeps_every_other_access() {
        // Whether a sandboxed peer can then identify the process is tested
        // with a real one, against the engine. Here: the grants are
        // additions, can be repeated, and leave this user's access as it was.
        identify_to_packages().unwrap();
        identify_to_packages().unwrap();
        let name = private_endpoint();
        let mut listener = Listener::bind_to(&name).unwrap();
        let _client = Pipe::connect_to(&name, &this_process()).unwrap();
        assert!(listener.accept().is_ok());
    }
    #[test]
    fn a_closed_peer_is_noticed_without_sending() {
        let name = private_endpoint();
        let mut listener = Listener::bind_to(&name).unwrap();
        let mut client = Pipe::connect_to(&name, &this_process()).unwrap();
        let mut server = listener.accept().unwrap();
        assert!(client.peer_open());
        assert!(client.peer_open());
        // A reply nobody asked for is not a healthy connection either.
        server.begin(Duration::from_secs(2));
        server.write_all(b"x").unwrap();
        assert!(!client.peer_open());
        client.begin(Duration::from_secs(2));
        client.read_exact(&mut [0]).unwrap();
        assert!(client.peer_open());
        drop(server);
        assert!(!client.peer_open());
        assert!(!crate::frontend::Transport::is_open(&mut client));
    }
    #[test]
    fn an_endpoint_has_one_listener() {
        let name = private_endpoint();
        let listener = Listener::bind_to(&name).unwrap();
        // ERROR_ACCESS_DENIED: the name already has its first instance.
        let second = Listener::bind_to(&name).err().unwrap();
        assert_eq!(second.raw_os_error(), Some(5));
        drop(listener);
        assert!(Listener::bind_to(&name).is_ok());
    }
    #[test]
    fn only_a_missing_pipe_requests_a_supervisor() {
        let name = private_endpoint();
        let starts = std::cell::Cell::new(0);
        let connect = |program: &Program| {
            Pipe::open_verified(&name, program, || starts.set(starts.get() + 1))
        };
        let missing = connect(&this_process()).err().unwrap();
        assert_eq!(missing.raw_os_error(), Some(2));
        assert!(!served_by_another_program(&missing));
        // ERROR_ACCESS_DENIED is the system's refusal and tells no program.
        assert!(!served_by_another_program(&io::Error::from_raw_os_error(5)));
        let mut listener = Listener::bind_to(&name).unwrap();
        let wrong = Program::Win32(std::env::current_exe().unwrap().with_file_name("other.exe"));
        assert_eq!(
            connect(&wrong).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(matches!(listener.accept(), Err(Refusal::Peer(_))));
        let _client = connect(&this_process()).unwrap();
        // The only offered instance is already open and accept has not
        // created the next one yet (ERROR_PIPE_BUSY).
        assert_eq!(
            connect(&this_process()).err().unwrap().raw_os_error(),
            Some(231)
        );
        assert_eq!(starts.get(), 1);
    }
    #[test]
    fn peers_that_open_the_pipe_at_the_same_moment_are_all_connected() {
        use std::sync::{Arc, Barrier, Mutex};
        const PEERS: usize = 4;
        const ROUNDS: usize = 50;
        let name = private_endpoint();
        let mut listener = Listener::bind_to(&name).unwrap();
        // Offers one instance at a time, as the engine does, and keeps what
        // it accepted until the peers have checked it.
        let accepted = Arc::new(Mutex::new(Vec::new()));
        let kept = accepted.clone();
        std::thread::spawn(move || {
            loop {
                if let Ok(pipe) = listener.accept() {
                    kept.lock().unwrap().push(pipe);
                }
            }
        });
        // A loaded machine can leave the listener without a processor for
        // the whole limit. Only then may a peer be refused and ask again.
        let connect = |name: &str| {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let started = Instant::now();
                match Pipe::connect_to(name, &this_process()) {
                    Ok(pipe) => break Ok(pipe),
                    Err(error)
                        if error.raw_os_error() == Some(231)
                            && started.elapsed() >= BUSY_LIMIT
                            && Instant::now() < deadline => {}
                    Err(error) => break Err((error.raw_os_error(), started.elapsed())),
                }
            }
        };
        let mut refused = Vec::new();
        for _ in 0..ROUNDS {
            let barrier = Barrier::new(PEERS);
            let opened: Vec<_> = std::thread::scope(|scope| {
                let peers: Vec<_> = (0..PEERS)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            connect(&name)
                        })
                    })
                    .collect();
                peers.into_iter().map(|peer| peer.join().unwrap()).collect()
            });
            refused.extend(
                opened
                    .iter()
                    .filter_map(|pipe| pipe.as_ref().err().copied()),
            );
            drop(opened);
            accepted.lock().unwrap().clear();
        }
        assert!(refused.is_empty(), "{} refused: {refused:?}", refused.len());
    }
    #[test]
    fn a_pipe_that_stays_busy_is_given_up_after_the_same_limit_as_before() {
        let name = private_endpoint();
        let _listener = Listener::bind_to(&name).unwrap();
        // The listener never accepts this peer, so it offers no instance.
        let _first = Pipe::connect_to(&name, &this_process()).unwrap();
        let started = Instant::now();
        let busy = Pipe::connect_to(&name, &this_process()).err().unwrap();
        let waited = started.elapsed();
        assert_eq!(busy.raw_os_error(), Some(231));
        // A key waits for this. The upper bound leaves room for a loaded
        // machine and is far below the frontend's limit.
        assert!(
            (BUSY_LIMIT..crate::KEY_TIMEOUT / 2).contains(&waited),
            "{waited:?}"
        );
    }

    #[test]
    fn a_peer_is_checked_against_the_expected_server_image() {
        let name = private_endpoint();
        let mut listener = Listener::bind_to(&name).unwrap();
        let other = Program::Win32(
            std::env::current_exe()
                .unwrap()
                .with_file_name("another-engine.exe"),
        );
        let refused = Pipe::connect_to(&name, &other).err().unwrap();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        assert!(served_by_another_program(&refused));
        // The frontend closed its end; the listener carries on.
        assert!(matches!(listener.accept(), Err(Refusal::Peer(_))));
        let _client = Pipe::connect_to(&name, &this_process()).unwrap();
        assert!(listener.accept().is_ok());
    }
    #[test]
    fn a_link_leads_to_the_program_that_the_system_knows() {
        let folder = std::env::temp_dir().join(format!("kanade-link-{}", std::process::id()));
        let installed = folder.join("1.2.3");
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(installed.join("tool.exe"), "").unwrap();
        let link = folder.join("current");
        let linked = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .args([&link, &installed])
            .stdout(std::process::Stdio::null())
            .status();
        let text = |path: PathBuf| {
            path.to_str()
                .unwrap()
                .trim_start_matches(r"\\?\")
                .to_owned()
        };
        // A temporary folder may have a short name in its own path.
        let program = text(std::fs::canonicalize(installed.join("tool.exe")).unwrap());
        let through = linked_program(&text(link.join("tool.exe")));
        let quoted = linked_program(&format!("\"{}\"", text(link.join("tool.exe"))));
        let plain = linked_program(&program);
        let slashes = linked_program(&program.replace('\\', "/"));
        // Neither is there, and both would be where the link leads to.
        let gone = linked_program(&text(link.join("1.0").join("tool.exe")));
        let short = linked_program(&text(link.join("tool")));
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(linked.unwrap().success());
        assert_eq!(through.as_ref(), Some(&program));
        assert_eq!(quoted.as_ref(), Some(&program));
        assert_eq!((plain, slashes), (None, None));
        let real = program.strip_suffix(r"\tool.exe").unwrap();
        assert_eq!(gone, Some(format!(r"{real}\1.0\tool.exe")));
        assert_eq!(short, Some(format!(r"{real}\tool")));
        for elsewhere in [
            "tool.exe",
            r"\\server\share\tool.exe",
            "",
            "C:",
            r"C:\",
            "道具",
        ] {
            assert_eq!(linked_program(elsewhere), None, "{elsewhere}");
        }
        // This process, as the system tells it, without any short name.
        let own = text(std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap());
        assert!(same_file_name(own_program(), &own), "{}", own_program());
    }
    #[test]
    fn a_private_folder_is_this_users_own_and_no_link() {
        let folder = std::env::temp_dir().join(format!("kanade-private-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let run = |program: &str, arguments: &[&std::ffi::OsStr]| {
            let status = std::process::Command::new(program)
                .args(arguments)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            assert!(status.unwrap().success(), "{program}");
        };
        let refused = |path: &Path| {
            let error = private_directory(path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{path:?}");
        };
        let own = folder.join("own");
        private_directory(&own).unwrap();
        // The one made before is taken again, and so is a file in it.
        private_directory(&own).unwrap();
        let file = own.join("file");
        std::fs::write(&file, "x").unwrap();
        let user = sid(unsafe { GetCurrentProcess() }).unwrap();
        let handle = std::fs::File::open(&file).unwrap();
        assert!(private_to(handle.as_raw_handle(), &user).unwrap());
        drop(handle);
        // Everyone may read it: another user is given access.
        let everyone = "*S-1-1-0:(RX)".as_ref();
        run("icacls", &[own.as_ref(), "/grant".as_ref(), everyone]);
        refused(&own);
        // A link to a folder that is private itself.
        let target = folder.join("target");
        private_directory(&target).unwrap();
        let link = folder.join("link");
        let arguments = ["/d", "/c", "mklink", "/J"].map(std::ffi::OsStr::new);
        run(
            "cmd",
            &[&arguments[..], &[link.as_ref(), target.as_ref()]].concat(),
        );
        refused(&link);
        // A file, and a folder of somebody else.
        refused(&file);
        refused(Path::new(&std::env::var_os("SystemRoot").unwrap()));
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
    }
    #[test]
    fn less_integrity_than_that_of_the_desktop_counts_as_a_sandbox() {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn DuplicateTokenEx(
                token: Handle,
                access: u32,
                attributes: *const c_void,
                level: i32,
                kind: i32,
                duplicate: *mut Handle,
            ) -> i32;
            fn SetTokenInformation(
                token: Handle,
                class: u32,
                information: *const c_void,
                len: u32,
            ) -> i32;
        }
        /// `TOKEN_MANDATORY_LABEL`
        #[repr(C)]
        struct MandatoryLabel {
            sid: *mut c_void,
            attributes: u32,
        }
        assert!(!sandboxed(unsafe { GetCurrentProcess() }).unwrap());
        // A copy of this process's token is lowered; the process keeps its own.
        let (mut own, mut copy) = (null_mut(), null_mut());
        // TOKEN_DUPLICATE, then TOKEN_QUERY | TOKEN_ADJUST_DEFAULT on an
        // impersonation token.
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), 0x02, &mut own) };
        assert_ne!(opened, 0);
        let own = owned(own).unwrap();
        let copied = unsafe { DuplicateTokenEx(own.0, 0x88, null(), 2, 2, &mut copy) };
        assert_ne!(copied, 0);
        let copy = owned(copy).unwrap();
        for (level, expected) in [("S-1-16-8192", false), ("S-1-16-4096", true)] {
            let mut sid = null_mut();
            assert_ne!(
                unsafe { ConvertStringSidToSidW(wide(level).as_ptr(), &mut sid) },
                0
            );
            // SE_GROUP_INTEGRITY
            let label = MandatoryLabel {
                sid,
                attributes: 0x20,
            };
            let size = std::mem::size_of_val(&label) as u32;
            let set = unsafe { SetTokenInformation(copy.0, 25, (&raw const label).cast(), size) };
            assert_ne!(set, 0, "{}", io::Error::last_os_error());
            unsafe { LocalFree(sid) };
            assert_eq!(confined(&copy).unwrap(), expected, "{level}");
        }
    }
    #[test]
    fn a_peer_is_checked_by_its_native_image_name() {
        let native = native_executable().unwrap();
        // No drive letter: the volume is named by its device.
        assert!(
            native.to_string_lossy().starts_with(r"\Device\"),
            "{native:?}"
        );
        let name = private_endpoint();
        let mut listener = Listener::bind_to(&name).unwrap();
        // The whole path is compared: a program of the same name in another
        // folder is not the expected one.
        let elsewhere = native
            .parent()
            .unwrap()
            .join("other")
            .join(native.file_name().unwrap());
        let refused = Pipe::connect_to(&name, &Program::Native(elsewhere))
            .err()
            .unwrap();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        assert!(matches!(listener.accept(), Err(Refusal::Peer(_))));
        // File names do not differ by case.
        let upper = PathBuf::from(native.to_string_lossy().to_uppercase());
        let _client = Pipe::connect_to(&name, &Program::Native(upper)).unwrap();
        assert!(listener.accept().is_ok());
    }
    #[test]
    fn only_the_named_program_beside_this_one_manages() {
        let (_client, server) = pipe_pair();
        let own = native_executable().unwrap();
        let name = own.file_name().unwrap().to_str().unwrap();
        server.verify_management_peer(name).unwrap();
        for other in ["kanade-ui.exe", &format!(r"other\{name}")] {
            let refused = server.verify_management_peer(other).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        }
    }
    #[test]
    fn a_mapped_address_names_its_file_natively() {
        // A static lives in this executable's image, so its address names
        // the executable.
        static MARK: u8 = 0;
        let mapped = native_path_of(&raw const MARK as usize).unwrap();
        assert!(same_file_name(
            &mapped.to_string_lossy(),
            &native_executable().unwrap().to_string_lossy()
        ));
        assert!(native_path_of(0).is_err());
    }
    #[test]
    fn file_names_compare_ordinally_ignoring_case() {
        assert!(same_file_name(
            r"\\?\C:\Program Files\Kanade\kanade-engine.exe",
            r"c:\program files\kanade\KANADE-ENGINE.EXE"
        ));
        assert!(same_file_name("Ä", "ä"));
        assert!(!same_file_name(
            r"C:\Program Files\Kanade\kanade-engine.exe",
            r"C:\Program Files\Kanade\kanade-engine.exe.bak"
        ));
        assert!(!same_file_name(r"C:\a", r"C:\a\"));
    }
}
