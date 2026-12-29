// SPDX-License-Identifier: MIT
#![cfg_attr(
    not(test),
    deny(
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_types
    )
)]
#[cfg(target_os = "macos")]
pub mod native;
#[cfg(target_os = "macos")]
pub mod registration;
