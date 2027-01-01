// SPDX-License-Identifier: MIT
//! The settings program shows the words that the user registered and taught.
//! A crash record of it would hold them.
#![cfg(windows)]
use std::{
    ffi::c_void,
    os::windows::{io::AsRawHandle, process::CommandExt},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationProcess(
        process: *mut c_void,
        class: u32,
        information: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

#[test]
fn the_settings_program_leaves_no_crash_record() {
    // CREATE_NO_WINDOW and CREATE_DEFAULT_ERROR_MODE, which a program gets
    // from the Start menu. The shell that runs this test may hand down
    // another mode.
    let mut program = Command::new(env!("CARGO_BIN_EXE_kanade-ui"))
        .arg("assist-json")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000 | 0x0400_0000)
        .spawn()
        .unwrap();
    // It reads its input to the end, so it runs until that is closed.
    let input = program.stdin.take().unwrap();
    let mode = || {
        let mut mode = 0u32;
        // ProcessDefaultHardErrorMode
        let status = unsafe {
            NtQueryInformationProcess(
                program.as_raw_handle(),
                12,
                (&raw mut mode).cast(),
                4,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(status, 0);
        mode
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    // SEM_NOGPFAULTERRORBOX
    while mode() & 0x0002 == 0 {
        assert!(Instant::now() < deadline, "a crash would be recorded");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(input);
    program.wait().unwrap();
}
