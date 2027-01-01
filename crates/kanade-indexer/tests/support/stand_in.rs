// SPDX-License-Identifier: MIT
//! A program that stands in for the analyzer, for the tests of this package.
//! It reads one request as the analyzer does and answers with what the test
//! prepared, so a failure can be arranged without the pinned analyzer.
use std::path::{Path, PathBuf};

/// A script and the files it works with, in a folder of their own.
pub struct StandIn {
    folder: PathBuf,
}
impl StandIn {
    /// Creates the program. A scan finds nothing until `answer` says more.
    pub fn new(parent: &Path) -> Self {
        let folder = parent.join("stand-in");
        std::fs::create_dir(&folder).unwrap();
        let stand_in = Self { folder };
        stand_in.answer(r#"{"complete":true,"diagnostics":[],"files":[],"removed":[]}"#);
        std::fs::write(stand_in.folder.join("parts"), r#"{"parts":[]}"#).unwrap();
        stand_in.create();
        stand_in
    }
    pub fn program(&self) -> PathBuf {
        self.folder.join(if cfg!(windows) {
            "analyzer.cmd"
        } else {
            "analyzer"
        })
    }
    /// What a scan is answered with from now on.
    pub fn answer(&self, report: &str) {
        std::fs::write(self.folder.join("report"), report).unwrap();
    }
    /// Keeps every later request unanswered until `release`. A held program
    /// also ends once its folder is removed.
    pub fn hold(&self) {
        std::fs::write(self.folder.join("held"), "").unwrap();
    }
    pub fn release(&self) {
        std::fs::remove_file(self.folder.join("held")).unwrap();
    }
    /// The arguments of the last call, once there was one.
    pub fn arguments(&self) -> Option<String> {
        let text = std::fs::read_to_string(self.folder.join("arguments")).ok()?;
        text.ends_with('\n').then(|| text.trim().to_owned())
    }
    /// The processor seconds the last call was allowed, as its shell says.
    #[cfg(unix)]
    pub fn processor_limit(&self) -> String {
        let text = std::fs::read_to_string(self.folder.join("limit")).unwrap();
        text.trim().to_owned()
    }

    #[cfg(windows)]
    fn create(&self) {
        // No program is started while it is held, so ending it ends it all.
        let script = "@echo off\r\n\
            >\"%~dp0arguments\" echo %*\r\n\
            :held\r\n\
            if exist \"%~dp0held\" goto held\r\n\
            findstr split_identifier >nul && (type \"%~dp0parts\") || (type \"%~dp0report\")\r\n";
        std::fs::write(self.program(), script).unwrap();
    }
    #[cfg(unix)]
    fn create(&self) {
        let script = "#!/bin/sh\n\
            folder=${0%/*}\n\
            echo \"$*\" >\"$folder/arguments\"\n\
            ulimit -t >\"$folder/limit\"\n\
            while [ -e \"$folder/held\" ]; do sleep 0.02; done\n\
            if grep split_identifier >/dev/null; then cat \"$folder/parts\"; else cat \"$folder/report\"; fi\n";
        // Another test may start a process at this moment. Had this process
        // written the program itself, that child could still hold it open for
        // writing, and the system would refuse to run it.
        let created = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "printf %s \"$1\" >\"$2\" && chmod 700 \"$2\"",
                "create",
                script,
            ])
            .arg(self.program())
            .status()
            .unwrap();
        assert!(created.success());
    }
}
