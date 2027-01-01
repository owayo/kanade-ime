//! Keep the previous application and LaunchAgent recoverable until the new
//! engine answers. Input-source registration is a separate, later operation.
use anyhow::{Context, Result, ensure};
use std::{fs, io::Write, path::Path, process::Output};

pub(super) trait Agent {
    fn loaded(&self) -> Result<bool>;
    fn stop(&self) -> Result<()>;
    fn start(&self, path: &Path) -> Result<()>;
}

fn write_plist(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("missing agent directory")?)?;
    file.write_all(bytes)?;
    file.persist(path)?;
    Ok(())
}

pub(super) fn replace(
    agent: &impl Agent,
    path: &Path,
    plist: &[u8],
    swap: impl FnOnce() -> Result<()>,
    inspect: impl FnOnce() -> Result<()>,
    rollback: impl FnOnce() -> Result<()>,
    verify: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let previous = match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(meta.is_file(), "the LaunchAgent is not a regular file");
            Some(fs::read(path)?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let loaded = agent.loaded()?;
    ensure!(
        !loaded || previous.is_some(),
        "cannot restore a loaded LaunchAgent without its plist"
    );
    swap()?;
    let mut changed = false;
    let mut stopped = false;
    let mut started = false;
    let result = (|| {
        inspect()?;
        write_plist(path, plist)?;
        changed = true;
        if loaded {
            agent.stop()?;
            stopped = true;
        }
        agent.start(path)?;
        started = true;
        verify()
    })();
    let Err(error) = result else { return Ok(()) };

    let mut failures = Vec::new();
    if started && let Err(err) = agent.stop() {
        failures.push(format!("stop replacement: {err:#}"));
    }
    if let Err(err) = rollback() {
        failures.push(format!("restore application: {err:#}"));
    }
    if changed {
        let restore = match previous {
            Some(old) => write_plist(path, &old),
            None => fs::remove_file(path).map_err(Into::into),
        };
        if let Err(err) = restore {
            failures.push(format!("restore LaunchAgent plist: {err:#}"));
        }
    }
    // Never load a mix of the old and new installation.
    if stopped
        && failures.is_empty()
        && let Err(err) = agent.start(path)
    {
        failures.push(format!("restore LaunchAgent service: {err:#}"));
    }
    if failures.is_empty() {
        Err(error)
    } else {
        Err(error.context(format!("rollback failed ({})", failures.join(", "))))
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Registration {
    Complete,
    SignIn(i32),
}

/// Only the signed helper's explicit registration result can be deferred.
/// A crash, a failed launch or an invalid reply is an installation error.
pub(super) fn registration(output: Result<Output>, allow_sign_in: bool) -> Result<Registration> {
    let output = output.context("could not run the input-source helper")?;
    if allow_sign_in && output.status.code() == Some(75) {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Deferred {
            registration_error: i32,
        }
        let deferred: Deferred = serde_json::from_slice(&output.stdout)
            .context("invalid deferred input-source registration response")?;
        ensure!(
            deferred.registration_error != 0,
            "invalid registration error"
        );
        return Ok(Registration::SignIn(deferred.registration_error));
    }
    ensure!(
        output.status.success(),
        "input-source helper failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let status: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("invalid input-source helper response")?;
    ensure!(
        status["installed"].is_u64()
            && status["enabled"].is_u64()
            && status["current"].as_str().is_some_and(|id| !id.is_empty())
            && ["enabled_modes", "icon_files"].iter().all(|key| {
                status[*key]
                    .as_array()
                    .is_some_and(|items| items.iter().all(serde_json::Value::is_string))
            }),
        "incomplete input-source helper response"
    );
    Ok(Registration::Complete)
}
