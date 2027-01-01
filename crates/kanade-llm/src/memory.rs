// SPDX-License-Identifier: MIT
//! What the inference worker does when it cannot get memory.
//!
//! Every allocation of the worker has a fixed bound: a frame, the tables of
//! the registered model, the tokens of one request. One that fails therefore
//! means that the machine or the limits put on the process have no memory
//! left for it, and nothing the worker could do next would fare better. The
//! default reaction of the runtime is to abort, and an abort is reported by
//! the system's error reporting: on Windows that kept a worker in memory for
//! 8 to 19 more seconds while another process collected the report, on a
//! machine that had none to spare, and the parent saw a pipe that stayed
//! open, or a process without an exit code to explain it.
//!
//! [`LeaveWhenExhausted`] ends the process at once instead, with
//! [`EXIT_OUT_OF_MEMORY`]. The parent reads the closed pipe and the exit
//! code, records both and waits before it starts another worker.
//!
//! The inference runtime is C and C++ and takes its memory elsewhere. Most
//! of what it takes is unchecked: under a limit that was too low for it to
//! load the model it ended in an abort or wrote through a null pointer, and
//! was reported for 14 to 20 seconds. On Windows
//! [`leave_when_the_runtime_is_exhausted`] gives its allocations the same
//! end as this program's.
//!
//! Only the worker installs either. The engine reads files whose size it does
//! not choose, and treats one that is too large to hold as unreadable; an
//! allocator that ended the process there would end the engine instead.
use std::alloc::{GlobalAlloc, Layout, System};

/// The exit code of a worker that could not get memory: `ENOMEM`.
pub const EXIT_OUT_OF_MEMORY: i32 = 12;

/// The system allocator, except that a request it cannot satisfy ends the
/// process with [`EXIT_OUT_OF_MEMORY`]. This also holds for a request made
/// through a fallible interface such as `try_reserve`: it never sees the
/// failure.
pub struct LeaveWhenExhausted;

// SAFETY: every call is passed on to the system allocator unchanged, and a
// null result never reaches the caller.
unsafe impl GlobalAlloc for LeaveWhenExhausted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract is the system allocator's.
        granted(unsafe { System.alloc(layout) })
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as above.
        granted(unsafe { System.alloc_zeroed(layout) })
    }
    unsafe fn realloc(&self, block: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: as above.
        granted(unsafe { System.realloc(block, layout, size) })
    }
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        // SAFETY: as above.
        unsafe { System.dealloc(block, layout) }
    }
}

/// Makes an allocation of the C and C++ runtime library that cannot be
/// satisfied end the process with [`EXIT_OUT_OF_MEMORY`], as one of this
/// program does. The inference runtime allocates through that library.
///
/// On Windows the library calls a handler when `operator new` fails, and in
/// its "new mode" also when `malloc`, `calloc` or `realloc` do. Elsewhere
/// this changes nothing: there is no such handler to set from here, and
/// those systems seldom refuse memory to a process that asks for it.
pub fn leave_when_the_runtime_is_exhausted() {
    #[cfg(windows)]
    {
        use std::ffi::c_int;
        type Handler = unsafe extern "C" fn(usize) -> c_int;
        unsafe extern "C" {
            fn _set_new_handler(handler: Option<Handler>) -> Option<Handler>;
            fn _set_new_mode(mode: c_int) -> c_int;
        }
        unsafe extern "C" fn exhausted(_: usize) -> c_int {
            leave()
        }
        // SAFETY: both calls only store a value in the runtime library, and
        // the handler never returns into it.
        unsafe {
            _set_new_handler(Some(exhausted));
            _set_new_mode(1);
        }
    }
}

fn granted(block: *mut u8) -> *mut u8 {
    if block.is_null() {
        leave();
    }
    block
}

/// Ends the process now with [`EXIT_OUT_OF_MEMORY`].
pub fn leave() -> ! {
    leave_with(EXIT_OUT_OF_MEMORY)
}
/// Ends the process now. It takes no memory, no lock and no formatting to
/// get there, and runs nothing registered for an exit: this is called from
/// inside the allocator, and before the inference runtime may be touched.
pub fn leave_with(code: i32) -> ! {
    end(code);
    // Ending oneself does not return. Should it ever, the runtime's own way
    // out is left.
    std::process::abort()
}
#[cfg(windows)]
fn end(code: i32) {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn TerminateProcess(process: *mut c_void, code: u32) -> i32;
    }
    // SAFETY: the pseudo-handle names this process, which may always end
    // itself.
    unsafe { TerminateProcess(GetCurrentProcess(), code as u32) };
}
#[cfg(unix)]
fn end(code: i32) {
    // SAFETY: `_exit` only ends the process.
    unsafe { libc::_exit(code) }
}
