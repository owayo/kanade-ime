// SPDX-License-Identifier: MIT
//! What the inference worker needs of the processor.
//!
//! The inference runtime is compiled for one kind of processor and does not
//! look at the one it runs on. Its first instruction that the processor does
//! not have ends the process: before the greeting where AVX is missing, and
//! while the model is loaded where only the later extensions are. Nothing
//! else of Kanade has such a requirement.
//!
//! The worker therefore looks before it touches the runtime, and leaves with
//! [`EXIT_UNSUPPORTED`]. The engine looks as well. It then knows without
//! starting a worker that none can run, and keeps no record that would have
//! to be given up when the processor or the worker is another one.

/// The exit code of a worker on a processor it cannot run on: `ENOEXEC`.
pub const EXIT_UNSUPPORTED: i32 = 8;

/// How the end of a process is reported that the system ended for an
/// instruction the processor does not have.
#[cfg(windows)]
const ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
#[cfg(unix)]
const ILLEGAL_INSTRUCTION: u32 = 128 + libc::SIGILL as u32;

/// Whether a worker that ended with this code cannot run on this processor.
/// It found that out itself, or it used an instruction that it had not
/// looked for. `code` is what `diagnostics::exit_code` makes of the status.
pub fn ended_unsupported(code: u32) -> bool {
    code == EXIT_UNSUPPORTED as u32 || code == ILLEGAL_INSTRUCTION
}

/// Whether this processor has all that the runtime is compiled for, and the
/// system lets programs use it.
pub fn supported() -> bool {
    features().iter().all(|(_, present)| *present)
}

/// The extensions that the runtime is compiled for, and whether each is
/// there. Its build turns on AVX, AVX2, FMA, F16C and BMI2. On Windows that
/// is `/arch:AVX2`, which clang-cl takes for a Haswell, and the compiler
/// then uses BMI1 and LZCNT as well.
#[cfg(target_arch = "x86_64")]
pub fn features() -> [(&'static str, bool); 7] {
    macro_rules! look {
        ($($name:tt)*) => { [$(($name, std::arch::is_x86_feature_detected!($name))),*] };
    }
    look!("avx" "avx2" "fma" "f16c" "bmi1" "bmi2" "lzcnt")
}
/// Elsewhere the runtime is compiled for what every processor of the target
/// has, as on Apple silicon.
#[cfg(not(target_arch = "x86_64"))]
pub fn features() -> [(&'static str, bool); 0] {
    []
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_two_endings_of_an_unsupported_worker_are_taken_for_one() {
        assert!(ended_unsupported(8));
        let illegal = if cfg!(windows) { 0xC000_001D } else { 132 };
        assert!(ended_unsupported(illegal));
        // A panic, an abort, want of memory, an access violation and a kill.
        for code in [0, 1, 3, 12, 101, 134, 137, 139, 0xC000_0005, 0xC000_0409] {
            assert!(!ended_unsupported(code), "{code:#x}");
        }
        assert_ne!(EXIT_UNSUPPORTED, crate::memory::EXIT_OUT_OF_MEMORY);
    }

    #[test]
    fn only_x86_64_has_something_to_look_for() {
        let names: Vec<_> = features().iter().map(|(name, _)| *name).collect();
        if cfg!(target_arch = "x86_64") {
            assert_eq!(
                names,
                ["avx", "avx2", "fma", "f16c", "bmi1", "bmi2", "lzcnt"]
            );
        } else {
            assert!(names.is_empty() && supported());
        }
    }
}
