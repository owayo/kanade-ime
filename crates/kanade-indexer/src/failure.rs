// SPDX-License-Identifier: MIT
//! Why a scan ended without a new dictionary.
//!
//! The status of a job and the diagnostics log tell a fixed name and, where
//! files are at fault, how many of them. Only the command that a user asked to
//! index names the files, and only on that user's terminal.
use std::fmt::{Display, Formatter, Result, Write};

/// What stood in the way. The kinds of an incomplete analysis are in the
/// order in which one is named for several: first those that may pass, then
/// those that only an edit of the files ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FailureKind {
    /// A limit cut the analysis short: its time, or the number of files or
    /// the size of the answer.
    AnalysisLimitExceeded,
    UnreadableEntries,
    /// The analyzer did not finish, for a reason that has no name here.
    AnalysisIncomplete,
    OversizedSources,
    SyntaxErrors,
    // The rest is never one of several.
    TooManyIdentifiers,
    AnalyzerUnavailable,
    /// The analyzer ended without an answer that can be read.
    AnalyzerFailed,
    AnalysisTimedOut,
    AnalysisRejected,
    /// The approved folder could not be looked at.
    DirectoryUnavailable,
    /// Another folder is where the approved one was.
    DirectoryChanged,
}
impl FailureKind {
    pub const ALL: [Self; 12] = [
        Self::AnalysisLimitExceeded,
        Self::UnreadableEntries,
        Self::AnalysisIncomplete,
        Self::OversizedSources,
        Self::SyntaxErrors,
        Self::TooManyIdentifiers,
        Self::AnalyzerUnavailable,
        Self::AnalyzerFailed,
        Self::AnalysisTimedOut,
        Self::AnalysisRejected,
        Self::DirectoryUnavailable,
        Self::DirectoryChanged,
    ];
    /// The name in the status of a job.
    pub fn code(self) -> &'static str {
        match self {
            Self::AnalysisLimitExceeded => "analysis_limit_exceeded",
            Self::UnreadableEntries => "unreadable_entries",
            Self::AnalysisIncomplete => "analysis_incomplete",
            Self::OversizedSources => "oversized_sources",
            Self::SyntaxErrors => "syntax_errors",
            Self::TooManyIdentifiers => "too_many_identifiers",
            Self::AnalyzerUnavailable => "analyzer_unavailable",
            Self::AnalyzerFailed => "analyzer_failed",
            Self::AnalysisTimedOut => "analysis_timed_out",
            Self::AnalysisRejected => "analysis_rejected",
            Self::DirectoryUnavailable => "directory_unavailable",
            Self::DirectoryChanged => "directory_changed",
        }
    }
    /// Whether the same files fail in the same way every time. Trying again
    /// is of no use before one of them changes.
    pub(crate) fn lasts_until_an_edit(self) -> bool {
        matches!(
            self,
            Self::OversizedSources | Self::SyntaxErrors | Self::TooManyIdentifiers
        )
    }
    /// Reads one line of what kept the analyzer from completing a scan. It
    /// begins with fixed words; what follows them names a file.
    fn of(diagnostic: &str) -> Self {
        let words = diagnostic.split(':').next().unwrap_or_default();
        match words {
            "inventory limit exceeded" | "analysis limit exceeded" => Self::AnalysisLimitExceeded,
            "unreadable project entry" => Self::UnreadableEntries,
            "oversized source" => Self::OversizedSources,
            "parse diagnostics" => Self::SyntaxErrors,
            _ => Self::AnalysisIncomplete,
        }
    }
}

/// A failure as an error. Its text names no file.
#[derive(Debug)]
pub struct Failure {
    kind: FailureKind,
    files: Option<usize>,
    /// The analyzer's own lines, which name files.
    lines: Vec<String>,
}
impl From<FailureKind> for Failure {
    fn from(kind: FailureKind) -> Self {
        Self {
            kind,
            files: None,
            lines: vec![],
        }
    }
}
impl Failure {
    /// What the analyzer said of a scan it did not complete.
    pub(crate) fn incomplete(diagnostics: &serde_json::Value) -> Self {
        let mut lines: Vec<_> = diagnostics
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|line| line.as_str().map(str::to_owned))
            .collect();
        // Stable: the files of one kind stay in the order of their paths.
        lines.sort_by_key(|line| FailureKind::of(line));
        let Some(kind) = lines.first().map(|line| FailureKind::of(line)) else {
            return FailureKind::AnalysisIncomplete.into();
        };
        let count = lines
            .iter()
            .filter(|line| FailureKind::of(line) == kind)
            .count();
        Self {
            kind,
            files: (kind != FailureKind::AnalysisLimitExceeded).then_some(count),
            lines,
        }
    }
    /// A request that the analyzer answered with an error.
    pub(crate) fn refused(error: &serde_json::Value) -> Self {
        let text = |name: &str| error[name].as_str().unwrap_or_default().to_owned();
        let kind = match text("code").as_str() {
            // A file that another program keeps to itself, or one that went
            // away on the way, ends the whole scan like this.
            "IO_ERROR" | "FILE_NOT_FOUND" => FailureKind::UnreadableEntries,
            _ => FailureKind::AnalysisRejected,
        };
        Self {
            kind,
            files: None,
            lines: vec![text("message")],
        }
    }
    pub fn kind(&self) -> FailureKind {
        self.kind
    }
    /// How many files are at fault, where the failure is one of files.
    pub fn files(&self) -> Option<usize> {
        self.files
    }
    /// What the analyzer named, a line each, for the terminal of the user who
    /// asked for the scan. Nothing else may show this or keep it.
    pub fn named(&self) -> String {
        const SHOWN: usize = 20;
        let mut text = String::new();
        for line in self.lines.iter().take(SHOWN) {
            text.push_str("\n  ");
            for c in line.chars() {
                // A file name can hold characters that control a terminal.
                if c.is_control() {
                    text.extend(c.escape_default());
                } else {
                    text.push(c);
                }
            }
        }
        if self.lines.len() > SHOWN {
            let _ = write!(text, "\n  and {} more", self.lines.len() - SHOWN);
        }
        text
    }
}
impl Display for Failure {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        f.write_str(match self.kind {
            FailureKind::AnalysisLimitExceeded => "the project exceeds a limit of the analysis",
            FailureKind::UnreadableEntries => "files or folders of the project cannot be read",
            FailureKind::AnalysisIncomplete => "the analysis was incomplete",
            FailureKind::OversizedSources => "source files are larger than the analyzer reads",
            FailureKind::SyntaxErrors => "source files have syntax errors",
            FailureKind::TooManyIdentifiers => "too many identifiers",
            FailureKind::AnalyzerUnavailable => "the project analyzer could not be started",
            FailureKind::AnalyzerFailed => "the project analyzer ended without a usable answer",
            FailureKind::AnalysisTimedOut => "analysis deadline exceeded",
            FailureKind::AnalysisRejected => "the project analyzer refused the request",
            FailureKind::DirectoryUnavailable => "the approved directory cannot be read",
            FailureKind::DirectoryChanged => "approved directory changed",
        })?;
        self.files.map_or(Ok(()), |files| write!(f, " ({files})"))
    }
}
impl std::error::Error for Failure {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_incomplete_scan_is_named_by_what_may_pass_before_what_needs_an_edit() {
        let limit = "analysis limit exceeded";
        let unreadable = "unreadable project entry";
        let other = "attributes unavailable: a.rs";
        let (large, syntax) = ("oversized source: b.rs", "parse diagnostics: c: d.rs");
        for (lines, kind, files) in [
            (json!([syntax, syntax]), FailureKind::SyntaxErrors, Some(2)),
            (
                json!([syntax, large]),
                FailureKind::OversizedSources,
                Some(1),
            ),
            (
                json!([large, other, syntax]),
                FailureKind::AnalysisIncomplete,
                Some(1),
            ),
            (
                json!([other, unreadable, unreadable]),
                FailureKind::UnreadableEntries,
                Some(2),
            ),
            // A cut is not a matter of single files.
            (
                json!([syntax, unreadable, limit]),
                FailureKind::AnalysisLimitExceeded,
                None,
            ),
            (
                json!(["inventory limit exceeded"]),
                FailureKind::AnalysisLimitExceeded,
                None,
            ),
            // An analyzer that gives no reason, or one in another form.
            (json!([]), FailureKind::AnalysisIncomplete, None),
            (json!(null), FailureKind::AnalysisIncomplete, None),
            (
                json!(["a later reason"]),
                FailureKind::AnalysisIncomplete,
                Some(1),
            ),
        ] {
            let failure = Failure::incomplete(&lines);
            assert_eq!((failure.kind(), failure.files()), (kind, files), "{lines}");
        }
    }

    #[test]
    fn only_the_lines_for_the_terminal_name_files_and_they_control_nothing() {
        let failure = Failure::incomplete(&json!([
            "parse diagnostics: 秘密/one.rs",
            "oversized source: two\u{1b}[2J\n.rs",
        ]));
        let error = anyhow::Error::from(failure);
        for text in [
            error.to_string(),
            format!("{error:?}"),
            format!("{error:#}"),
        ] {
            assert!(!text.contains("one.rs") && !text.contains("two"), "{text}");
        }
        let failure = error.downcast_ref::<Failure>().unwrap();
        assert_eq!(
            failure.named(),
            "\n  oversized source: two\\u{1b}[2J\\n.rs\n  parse diagnostics: 秘密/one.rs"
        );
        let many: Vec<_> = (0..25).map(|i| format!("parse diagnostics: {i}")).collect();
        let named = Failure::incomplete(&json!(many)).named();
        assert_eq!(named.lines().count(), 1 + 20 + 1);
        assert!(named.ends_with("\n  and 5 more"));
        assert!(Failure::from(FailureKind::SyntaxErrors).named().is_empty());
    }

    #[test]
    fn every_kind_has_its_own_fixed_name() {
        for (index, kind) in FailureKind::ALL.into_iter().enumerate() {
            let code = kind.code();
            assert!(
                code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{code}"
            );
            assert!(
                FailureKind::ALL[..index].iter().all(|k| k.code() != code),
                "{code}"
            );
        }
    }
}
