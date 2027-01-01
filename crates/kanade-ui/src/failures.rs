// SPDX-License-Identifier: MIT
//! What the settings program leaves behind when it fails. It keeps no other
//! record on Windows, and a run without a failure creates no file and no
//! folder.
use kanade_engine::config;
use kanade_ipc::diagnostics::{self, Component};
use std::{panic::PanicHookInfo, path::PathBuf};

/// The folder of the engine's log, also of an engine with its own data.
fn folder() -> Option<PathBuf> {
    Some(config::log_directory(&config::data_directory().ok()?))
}

/// For the panic hook. The message can quote a word or a file that was being
/// shown, so only the thread and the source position are kept.
pub fn panicked(info: &PanicHookInfo<'_>) {
    if let Some(folder) = folder() {
        diagnostics::record_panic_now(Component::Settings, &folder, info);
    }
}

/// On macOS the log of the window's lifecycle has this event already.
#[cfg(all(feature = "native", windows))]
pub(crate) fn window_failed() {
    if let Some(folder) = folder() {
        diagnostics::record_now(
            Component::Settings,
            &folder,
            diagnostics::Event::WindowFailed,
        );
    }
}
