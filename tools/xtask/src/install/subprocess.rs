//! A helper process that runs while its parent keeps working: started with
//! its output captured, asked now and then whether it has finished, and ended
//! when it outruns its limit. Only the standard library is involved, so every
//! host compiles and tests it. The macOS installer runs the helper that
//! selects the temporary input source this way.

use anyhow::{Result, anyhow};
use std::{
    io::Read,
    process::{Child, Command, ExitStatus, Output, Stdio},
    time::{Duration, Instant},
};

pub(super) struct Running {
    child: Child,
    started: Instant,
}
impl Running {
    /// Starts `command` without input and with both outputs captured.
    /// Nothing reads them before the process has exited, so they have to
    /// stay smaller than a pipe buffer.
    pub(super) fn start(command: &mut Command) -> Result<Self> {
        Self::spawn(command.stdout(Stdio::piped()).stderr(Stdio::piped()))
    }

    /// A readiness check needs only the exit code, even for large settings.
    pub(super) fn silent(command: &mut Command) -> Result<Self> {
        Self::spawn(command.stdout(Stdio::null()).stderr(Stdio::null()))
    }

    fn spawn(command: &mut Command) -> Result<Self> {
        let child = command.stdin(Stdio::null()).spawn()?;
        Ok(Self {
            child,
            started: Instant::now(),
        })
    }

    /// `None` while the process runs within `limit`. Then its status and
    /// output, or an error for a process that outran the limit and was
    /// ended. Ask again only after `None`.
    pub(super) fn finished(&mut self, limit: Duration) -> Option<Result<Output>> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(self.output(status)),
            Ok(None) if self.started.elapsed() < limit => None,
            waiting => {
                // It outran its limit, or its state cannot be read.
                let _ = self.child.kill();
                let _ = self.child.wait();
                Some(Err(match waiting {
                    Err(error) => error.into(),
                    Ok(_) => anyhow!("the helper did not finish within {limit:?}"),
                }))
            }
        }
    }

    pub(super) fn wait(&mut self, limit: Duration) -> Result<Output> {
        loop {
            if let Some(output) = self.finished(limit) {
                return output;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The process has exited, so both pipes end after what it wrote.
    fn output(&mut self, status: ExitStatus) -> Result<Output> {
        let mut output = Output {
            status,
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        if let Some(mut pipe) = self.child.stdout.take() {
            pipe.read_to_end(&mut output.stdout)?;
        }
        if let Some(mut pipe) = self.child.stderr.take() {
            pipe.read_to_end(&mut output.stderr)?;
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLE: &str = "KANADE_TEST_HELPER_ROLE";

    /// Not a test of its own. The tests below start this executable again to
    /// run only this function as their helper process. Without a role it
    /// passes at once.
    #[test]
    fn helper_process() {
        match std::env::var(ROLE).as_deref() {
            Ok("report") => {
                println!("helper output");
                eprintln!("helper diagnostics");
            }
            Ok("fail") => {
                eprintln!("helper failure");
                std::process::exit(3);
            }
            Ok("stall") => std::thread::sleep(Duration::from_secs(120)),
            _ => {}
        }
    }

    fn helper(role: &str) -> Running {
        // The harness names a test without the crate.
        let (_, module) = module_path!().split_once("::").unwrap();
        Running::start(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("{module}::helper_process"),
                    "--nocapture",
                ])
                .env(ROLE, role),
        )
        .unwrap()
    }

    #[test]
    fn a_finished_helper_hands_over_its_status_and_both_outputs() {
        let output = helper("report").wait(Duration::from_secs(60)).unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("helper output\n"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("helper diagnostics\n"));

        // A failure is the helper's answer too, not an error of the wait.
        let output = helper("fail").wait(Duration::from_secs(60)).unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert!(String::from_utf8_lossy(&output.stderr).contains("helper failure\n"));
    }

    #[test]
    fn a_helper_that_outruns_its_limit_is_ended() {
        let limit = Duration::from_millis(400);
        let mut running = helper("stall");
        assert!(
            running.finished(Duration::from_secs(60)).is_none(),
            "it has only just started"
        );
        let error = running.wait(limit).unwrap_err();
        assert_eq!(error.to_string(), "the helper did not finish within 400ms");
        assert!(running.started.elapsed() >= limit);
        assert!(
            running.started.elapsed() < Duration::from_secs(60),
            "the helper stalls for two minutes when nobody ends it"
        );
        // Ended and reaped: its exit is known without waiting.
        assert!(matches!(running.child.try_wait(), Ok(Some(status)) if !status.success()));
    }
}
