#![cfg_attr(
    not(test),
    deny(
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_types
    )
)]
//! The engine process.
//!
//! On Windows it is built for the windowed subsystem and so never owns a
//! console. A console window can be closed, and closing it ends every process
//! attached to it at once, without a record: an engine started from a sign-in
//! entry used to disappear that way.
#![cfg_attr(windows, windows_subsystem = "windows")]
use kanade_engine::{
    exit,
    progress::{self, Progress},
};
use kanade_ipc::diagnostics::{self, Component, Event};
#[cfg(windows)]
use kanade_ipc::diagnostics::{Detail, Reason};
use std::{process::ExitCode, sync::Arc};

/// `alive` tells whoever started this process that it runs.
fn run(data: &std::path::Path, alive: impl Fn() + Send + 'static) -> anyhow::Result<()> {
    // From here on somebody notices if this thread does not get on.
    let progress = Arc::new(Progress::default());
    progress::watch(progress.clone(), alive)
        .inspect_err(|_| diagnostics::record(Event::FatalThread))?;
    #[cfg(unix)]
    {
        let path = kanade_ipc::unix::socket_path()?;
        kanade_engine::server::serve(&path, data, progress)
    }
    #[cfg(windows)]
    {
        let endpoint = kanade_engine::config::endpoint().inspect_err(|error| {
            let reason = Detail::Reason(Reason::of(error));
            diagnostics::record_with(Event::FatalConfiguration, reason);
        })?;
        kanade_engine::server::serve(std::path::Path::new(&endpoint), data, progress)
    }
}
fn serve(data: &std::path::Path, alive: impl Fn() + Send + 'static) -> u8 {
    match run(data, alive) {
        Ok(()) => {
            diagnostics::record(Event::EngineStopped);
            exit::STOPPED
        }
        // The reason for an exit is recorded where it is known.
        Err(error) => {
            if error.is::<kanade_engine::server::AlreadyRunning>() {
                exit::ALREADY_RUNNING
            } else {
                exit::FAILED
            }
        }
    }
}
fn main() -> ExitCode {
    #[cfg(windows)]
    kanade_ipc::windows::leave_no_crash_record();
    // No other thread runs yet, and no program was started from here.
    #[cfg(windows)]
    let heartbeat = kanade_engine::heartbeat::Sender::take();
    let Ok(data) = kanade_engine::config::data_directory() else {
        return ExitCode::from(exit::FAILED);
    };
    // An instance with its own data directory keeps its events there, away
    // from the installed engine's log.
    let logs = kanade_engine::config::log_directory(&data);
    diagnostics::start(Component::Engine, Some(logs.as_path()));
    diagnostics::record_panics();
    let code = match std::env::args_os().nth(1) {
        // The LaunchAgent looks only at how the engine ends.
        #[cfg(unix)]
        None => serve(&data, || {}),
        #[cfg(windows)]
        None => serve(&data, move || {
            if let Some(heartbeat) = &heartbeat {
                heartbeat.beat();
            }
        }),
        #[cfg(windows)]
        Some(mode) if mode == "--supervise" => kanade_engine::supervisor::run(),
        #[cfg(windows)]
        Some(mode) if mode == "--enable-profile" => kanade_engine::setup::enable_profile(),
        #[cfg(windows)]
        Some(mode) if mode == "--stop-previous" => kanade_engine::setup::stop_previous(),
        #[cfg(windows)]
        Some(mode) if mode == "--await-engine" => kanade_engine::setup::await_engine(),
        Some(_) => {
            #[allow(clippy::print_stderr, reason = "fixed CLI usage without arguments")]
            {
                eprintln!(
                    "usage: kanade-engine [--supervise|--enable-profile|--stop-previous|--await-engine]"
                );
            }
            exit::USAGE
        }
    };
    diagnostics::flush(std::time::Duration::from_secs(1));
    ExitCode::from(code)
}
