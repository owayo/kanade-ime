// SPDX-License-Identifier: MIT
//! How an engine shows its supervisor that it runs: an event without a name.
//! The supervisor creates one for every engine it starts, and the engine
//! inherits it. The thread that looks after the engine's own sets it, so a
//! long turn of the engine is no silence.
//!
//! The pipe could not tell. Whoever asks there meets a full table or a busy
//! engine, and cannot tell either from a process that does nothing any more.
//! Setting an event waits for nobody, whatever the other side does.
use std::{
    ffi::c_void,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    process::{Child, Command},
    time::Duration,
};

/// Holds the number of the inherited handle. An engine from before the
/// heartbeat ignores it, while it would refuse to start with an argument that
/// it does not know.
const HANDLE: &str = "KANADE_HEARTBEAT";
const HANDLE_FLAG_INHERIT: u32 = 1;

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit: i32,
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(
        security: *const SecurityAttributes,
        manual: i32,
        initial: i32,
        name: *const u16,
    ) -> RawHandle;
    fn SetEvent(event: RawHandle) -> i32;
    fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    fn WaitForMultipleObjects(
        count: u32,
        handles: *const RawHandle,
        all: i32,
        milliseconds: u32,
    ) -> u32;
}

/// The supervisor's side, for one engine.
pub struct Receiver(OwnedHandle);
/// How a wait for the next beat ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Waited {
    /// The engine has ended, or nothing can be heard of it any more.
    Ended,
    Beat,
    Silence,
}
impl Receiver {
    pub fn new() -> io::Result<Self> {
        let inheritable = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: std::ptr::null_mut(),
            inherit: 1,
        };
        // Each beat ends one wait: the event resets itself.
        let event = unsafe { CreateEventW(&inheritable, 0, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle was just created and has no other owner.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(event) }))
    }
    /// Lets the engine that `command` starts find its end.
    pub fn offer(&self, command: &mut Command) {
        command.env(HANDLE, (self.0.as_raw_handle() as usize).to_string());
    }
    /// Waits for the next beat or for the end of `engine`.
    pub fn wait(&self, engine: &Child, limit: Duration) -> Waited {
        let handles = [engine.as_raw_handle(), self.0.as_raw_handle()];
        // SAFETY: both handles are open for as long as this borrows them.
        match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, limit.as_millis() as u32) } {
            1 => Waited::Beat,
            // WAIT_TIMEOUT
            258 => Waited::Silence,
            _ => Waited::Ended,
        }
    }
    /// Beats in place of an engine.
    #[cfg(test)]
    pub(crate) fn beat(&self) {
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }
}

/// The engine's side.
pub struct Sender(OwnedHandle);
impl Sender {
    /// Takes what the supervisor left for this process, if one started it. To
    /// be called before this process starts a thread or another program: what
    /// the engine starts must not get the event, because a program that
    /// outlives the engine would hold it, and could beat in its place.
    pub fn take() -> Option<Self> {
        let number = std::env::var_os(HANDLE)?;
        // SAFETY: always sound on Windows, where this module is used.
        unsafe { std::env::remove_var(HANDLE) };
        let handle = number.to_str()?.parse::<usize>().ok()? as RawHandle;
        // This fails for a number that names no handle of this process.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return None;
        }
        // SAFETY: the handle came by inheritance for this purpose only.
        Some(Self(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }
    pub fn beat(&self) {
        // SAFETY: the handle is open for as long as this owns it.
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This test starts its own program again, as the engine, and that one
    /// starts it as a program of the engine.
    const ROLE: &str = "KANADE_TEST_HEARTBEAT_ROLE";
    const NUMBER: &str = "KANADE_TEST_HEARTBEAT_NUMBER";
    fn again(role: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "heartbeat::tests::no_program_of_the_engine_can_beat_for_it",
            ])
            .env(ROLE, role)
            .stdout(std::process::Stdio::null());
        command
    }
    fn beaten(receiver: &Receiver) -> bool {
        let event = receiver.0.as_raw_handle();
        unsafe { WaitForMultipleObjects(1, &event, 0, 0) == 0 }
    }
    #[test]
    fn no_program_of_the_engine_can_beat_for_it() {
        let role = std::env::var(ROLE);
        match role.as_deref() {
            Ok("engine" | "older engine") => {
                let number = std::env::var(HANDLE).unwrap();
                // One from before the heartbeat leaves everything as it is.
                let sender = (role.as_deref() == Ok("engine")).then(|| {
                    let sender = Sender::take().expect("the handle was inherited");
                    assert!(std::env::var_os(HANDLE).is_none());
                    sender
                });
                let status = again("program").env(NUMBER, number).status().unwrap();
                assert!(status.success());
                drop(sender);
            }
            Ok("program") => {
                // It even knows the number. Without the handle that names
                // nothing here, or something else.
                let number: usize = std::env::var(NUMBER).unwrap().parse().unwrap();
                unsafe { SetEvent(number as RawHandle) };
            }
            _ => {
                for (role, heard) in [("older engine", true), ("engine", false)] {
                    let receiver = Receiver::new().unwrap();
                    let mut engine = again(role);
                    receiver.offer(&mut engine);
                    let mut engine = engine.spawn().unwrap();
                    assert!(engine.wait().unwrap().success(), "{role}");
                    // The control shows that what is inherited is heard.
                    assert_eq!(beaten(&receiver), heard, "{role}");
                }
            }
        }
    }
    #[test]
    fn a_number_that_names_no_handle_is_no_heartbeat() {
        // SAFETY: always sound on Windows.
        let leave = |number: &str| unsafe { std::env::set_var(HANDLE, number) };
        for number in ["", "-1", "0", "event", "2147483640"] {
            leave(number);
            assert!(Sender::take().is_none(), "{number:?}");
            assert!(std::env::var_os(HANDLE).is_none());
        }
        assert!(Sender::take().is_none());
    }
}
