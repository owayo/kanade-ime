//! The macOS side of the input-source handoff: the Text Input Sources calls,
//! the short-lived helper processes that make them, and the backend that
//! starts those helpers. `handoff` decides what their answers mean.

use super::{
    handoff::{self, Backend, Lease, Operation, Request, Restoration, Selection, Skip, Source},
    subprocess::Running,
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::c_void,
    process::{Command, Output},
    ptr,
    time::{Duration, Instant},
};

/// Includes the two seconds that selection and restoration spend settling.
const HELPER_LIMIT: Duration = Duration::from_secs(10);

// Short-lived helpers avoid TIS's process-local source-list cache across registration.
fn command(request: &Request) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args([
        "install-macos",
        "--input-source-helper",
        &serde_json::to_string(request)?,
    ]);
    Ok(command)
}
fn response<T: serde::de::DeserializeOwned>(result: Output) -> Result<T> {
    ensure!(
        result.status.success(),
        "input-source operation failed: {}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    serde_json::from_slice(&result.stdout).context("invalid input-source helper response")
}
fn invoke<T: serde::de::DeserializeOwned>(request: Request) -> Result<T> {
    response(Running::start(&mut command(&request)?)?.wait(HELPER_LIMIT)?)
}
struct Native {
    began: Instant,
    /// The running helper that selects the temporary layout.
    selecting: Option<Running>,
}
impl Backend for Native {
    fn prepare(&mut self) -> Result<Option<Lease>> {
        invoke(Request::Prepare)
    }
    fn current(&mut self) -> Result<Source> {
        invoke(Request::Current)
    }
    fn begin_selection(&mut self, lease: &Lease) -> Result<()> {
        let mut command = command(&Request::SelectTemporary(lease.clone()))?;
        self.selecting = Some(Running::start(&mut command)?);
        Ok(())
    }
    fn selection(&mut self) -> Option<Result<Selection>> {
        let Some(helper) = &mut self.selecting else {
            return Some(Err(anyhow::anyhow!("the selecting helper was not started")));
        };
        // A helper that is ended for outrunning its limit gives no report,
        // so nobody knows whether it selected the layout.
        let output = helper.finished(HELPER_LIMIT)?;
        self.selecting = None;
        Some(output.and_then(response))
    }
    fn restore(&mut self, lease: &Lease) -> Result<Restoration> {
        invoke(Request::Restore(lease.clone()))
    }
    fn elapsed(&mut self) -> Duration {
        self.began.elapsed()
    }
    fn pause(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
    fn notify(&mut self, line: &str) {
        use std::io::Write;
        let _ = writeln!(std::io::stdout().lock(), "{line}");
    }
}
/// Runs `update`, which begins by stopping the previous input method, once
/// an input source other than Kanade is confirmed to be selected.
pub(super) fn during<T>(operation: Operation, update: impl FnOnce() -> Result<T>) -> Result<T> {
    let mut backend = Native {
        began: Instant::now(),
        selecting: None,
    };
    handoff::transaction(&mut backend, operation, update)
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn TISCopyCurrentKeyboardInputSource() -> *const c_void;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *const c_void;
    fn TISCreateInputSourceList(properties: *const c_void, all: u8) -> *const c_void;
    fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
    fn TISSelectInputSource(source: *const c_void) -> i32;
    fn TISEnableInputSource(source: *const c_void) -> i32;
    static kTISPropertyInputSourceID: *const c_void;
    static kTISPropertyBundleID: *const c_void;
    static kTISPropertyInputModeID: *const c_void;
    static kTISPropertyInputSourceIsSelectCapable: *const c_void;
    static kTISPropertyInputSourceIsEnabled: *const c_void;
    static kTISPropertyInputSourceIsASCIICapable: *const c_void;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: *const c_void);
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
    fn CFBooleanGetValue(value: *const c_void) -> u8;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFStringGetCString(value: *const c_void, buffer: *mut u8, size: isize, encoding: u32) -> u8;
}
struct Owned(*const c_void);
impl Owned {
    fn new(value: *const c_void) -> Result<Self> {
        ensure!(!value.is_null(), "input source unavailable");
        Ok(Self(value))
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}
fn describe(source: *const c_void) -> Result<Source> {
    let string = |key| -> Option<String> {
        let value = unsafe { TISGetInputSourceProperty(source, key) };
        let mut bytes = [0u8; 1024];
        if value.is_null()
            || unsafe {
                CFStringGetCString(value, bytes.as_mut_ptr(), bytes.len() as isize, 0x08000100)
            } == 0
        {
            return None;
        }
        let end = bytes.iter().position(|b| *b == 0)?;
        String::from_utf8(bytes[..end].to_vec()).ok()
    };
    let boolean = |key| {
        let value = unsafe { TISGetInputSourceProperty(source, key) };
        !value.is_null() && unsafe { CFBooleanGetValue(value) } != 0
    };
    Ok(unsafe {
        Source {
            id: string(kTISPropertyInputSourceID).context("input source has no identifier")?,
            bundle: string(kTISPropertyBundleID),
            mode: string(kTISPropertyInputModeID),
            selectable: boolean(kTISPropertyInputSourceIsSelectCapable),
            enabled: boolean(kTISPropertyInputSourceIsEnabled),
            ascii: boolean(kTISPropertyInputSourceIsASCIICapable),
        }
    })
}
fn current() -> Result<Source> {
    // Initialize the TIS observer, then deliver queued distributed notifications
    // before reading its process-local selection cache.
    let initial = Owned::new(unsafe { TISCopyCurrentKeyboardInputSource() })?;
    objc2_foundation::NSRunLoop::currentRunLoop()
        .runUntilDate(&objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(0.1));
    drop(initial);
    describe(Owned::new(unsafe { TISCopyCurrentKeyboardInputSource() })?.0)
}
struct Sources {
    _array: Owned,
    pointers: Vec<*const c_void>,
    metadata: Vec<Source>,
}
fn sources(bundle: &str) -> Result<Sources> {
    let id = objc2_foundation::NSString::from_str(bundle);
    let keys = [unsafe { kTISPropertyBundleID }];
    let values = [(&*id as *const objc2_foundation::NSString).cast::<c_void>()];
    let filter = Owned::new(unsafe {
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        )
    })?;
    // Enabled-only enumeration can omit a mode even when its enabled property is true.
    let array = Owned::new(unsafe { TISCreateInputSourceList(filter.0, 1) })?;
    let pointers: Vec<_> = (0..unsafe { CFArrayGetCount(array.0) })
        .map(|index| unsafe { CFArrayGetValueAtIndex(array.0, index) })
        .collect();
    let metadata = pointers
        .iter()
        .map(|source| describe(*source))
        .collect::<Result<Vec<_>>>()?;
    Ok(Sources {
        _array: array,
        pointers,
        metadata,
    })
}
fn select(source: *const c_void) -> Result<()> {
    let metadata = describe(source)?;
    ensure!(
        metadata.enabled && metadata.selectable,
        "input source is not enabled and selectable"
    );
    ensure!(
        unsafe { TISSelectInputSource(source) } == 0,
        "input-source selection failed"
    );
    settle();
    Ok(())
}
fn settle() {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        objc2_foundation::NSRunLoop::currentRunLoop()
            .runUntilDate(&objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(0.1));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
/// Selects the temporary layout unless the selection or the offered layout
/// changed since the lease was prepared. Everything before the call is
/// reported as skipped, so the installer knows that it selected nothing.
fn select_temporary(lease: &Lease) -> Selection {
    let read = || -> Result<(Source, Owned, Source)> {
        let selected = current()?;
        let layout = Owned::new(unsafe { TISCopyCurrentASCIICapableKeyboardLayoutInputSource() })?;
        let offered = describe(layout.0)?;
        Ok((selected, layout, offered))
    };
    let (selected, layout, offered) = match read() {
        Ok(readings) => readings,
        Err(error) => return Selection::Skipped(Skip::Unreadable(format!("{error:#}"))),
    };
    if let Err(skip) = lease.permits_selection(&selected, &offered) {
        return Selection::Skipped(skip);
    }
    let status = unsafe { TISSelectInputSource(layout.0) };
    if status != 0 {
        return Selection::Refused(status);
    }
    settle();
    Selection::Accepted
}
pub(super) fn helper() -> Result<bool> {
    let args: Vec<_> = std::env::args().collect();
    if args.get(2).map(String::as_str) != Some("--input-source-helper") {
        return Ok(false);
    }
    let request: Request =
        serde_json::from_str(args.get(3).context("input-source request missing")?)?;
    let value = match request {
        Request::Current => serde_json::to_value(current()?)?,
        Request::Prepare => {
            let original = current()?;
            let lease = if original.kanade() {
                let layout =
                    Owned::new(unsafe { TISCopyCurrentASCIICapableKeyboardLayoutInputSource() })?;
                let temporary = describe(layout.0)?;
                ensure!(
                    temporary.enabled
                        && temporary.selectable
                        && temporary.ascii
                        && !temporary.kanade(),
                    "no enabled ASCII keyboard layout is available"
                );
                Some(Lease {
                    original,
                    temporary,
                })
            } else {
                None
            };
            serde_json::to_value(lease)?
        }
        Request::SelectTemporary(lease) => {
            ensure!(lease.valid(), "invalid temporary input-source request");
            serde_json::to_value(select_temporary(&lease))?
        }
        Request::Restore(lease) => {
            ensure!(lease.valid(), "invalid input-source restoration request");
            // The last reading before the call: another selection is kept.
            let selected = current()?;
            let result = if !selected.same_selection(&lease.temporary) {
                Restoration::Kept(selected)
            } else {
                let sources = sources(
                    lease
                        .original
                        .bundle
                        .as_deref()
                        .context("input-source bundle missing")?,
                )?;
                let index = handoff::restore_index(&sources.metadata, &lease.original)?;
                if let Some(parent) = sources.metadata.iter().position(|source| {
                    source.id == lease.original.id && source.enabled && !source.selectable
                }) {
                    ensure!(
                        unsafe { TISEnableInputSource(sources.pointers[parent]) } == 0,
                        "enabled Kanade input method could not be refreshed"
                    );
                }
                // Enumerating modes and refreshing the parent may take time.
                // Honor a change since the helper's first reading as well.
                let selected = current()?;
                if selected.same_selection(&lease.temporary) {
                    select(sources.pointers[index])
                        .context("could not restore the Kanade input mode")?;
                    Restoration::Restored(sources.metadata[index].clone())
                } else {
                    Restoration::Kept(selected)
                }
            };
            serde_json::to_value(result)?
        }
    };
    println!("{}", serde_json::to_string(&value)?);
    Ok(true)
}
