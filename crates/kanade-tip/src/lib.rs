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
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
#[cfg(windows)]
mod native;
#[cfg(windows)]
#[doc(hidden)]
pub use native::BRAND_ICON_INDEX;
