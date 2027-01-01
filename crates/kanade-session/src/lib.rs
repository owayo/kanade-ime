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
//! Shared input settings, conversion snapshots and personal dictionary storage.
pub mod dictionary;
mod input;
#[allow(dead_code, clippy::all)]
mod storage;
pub use input::{
    InputSettings, NumpadCharacterForm, PunctuationMethod, SpaceCharacterForm, SuggestionSettings,
    SymbolMethod,
};
use kanade_ipc::{self as ipc, Commit, Key, Preedit, Privacy};
use std::{io, time::Instant};
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("session I/O failed")]
    Io(#[from] io::Error),
    #[error("backend deadline exceeded")]
    Timeout,
    #[error("backend returned an invalid response")]
    Protocol,
    #[error("candidate is no longer valid")]
    StaleCandidate,
    #[error("backend declined the prediction history entry")]
    HistoryRejected,
    #[error("reading cannot be rebuilt as typed")]
    Unrestorable,
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(u64);
impl SessionId {
    /// Local session IDs are scoped to the backend that created them.
    pub const fn in_process(raw: u64) -> Self {
        Self(raw)
    }

    /// Identifier for a scripted backend in engine tests.
    pub const fn scripted(raw: u64) -> Self {
        Self(raw)
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct FocusCandidate {
    pub value: String,
    pub reading: String,
    pub annotation: String,
    pub transliteration: bool,
    pub history_deletable: bool,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub synthetic_preview: bool,
    pub undo_backend_commit: bool,
    pub consumed: bool,
    pub preedit: Preedit,
    pub commit: Option<Commit>,
    pub candidates: Vec<FocusCandidate>,
    pub selected: usize,
    pub focused_segment: usize,
    pub converting: bool,
    /// The current backend reply offers candidates for an unconverted composition.
    pub suggesting: bool,
}
pub trait ConversionEngine {
    /// Ask for clause boundaries when the background model can use them.
    fn use_sentence_search(&mut self, _enabled: bool) {}
    /// An optional immutable vocabulary for a second, isolated sentence search.
    fn search_dictionary(&self) -> Option<std::sync::Arc<kanade_converter::Dictionary>> {
        None
    }
    /// A rejected word leaves the session usable.
    fn add_history(&mut self, reading: &str, value: &str) -> Result<()>;
    fn create_session(&mut self) -> Result<SessionId>;
    fn delete_session(&mut self, session: SessionId) -> Result<()>;
    fn set_privacy(&mut self, privacy: Privacy) -> Result<()>;
    /// Change settings while the frontend has no pending edits.
    fn set_input(&mut self, input: InputSettings) -> Result<()> {
        if self.input() == input {
            Ok(())
        } else {
            Err(io::Error::from(io::ErrorKind::Unsupported).into())
        }
    }
    fn input(&self) -> InputSettings {
        InputSettings::default()
    }
    fn key(&mut self, session: SessionId, key: &Key, preceding: &str) -> Result<Snapshot>;
    /// A frontend that cannot show suggestions can skip them for this key.
    /// Backends without suggestions can use their ordinary key handling.
    fn key_with_suggestions(
        &mut self,
        session: SessionId,
        key: &Key,
        preceding: &str,
        _request_suggestion: bool,
    ) -> Result<Snapshot> {
        self.key(session, key, preceding)
    }
    fn select(&mut self, session: SessionId, value: &str) -> Result<Snapshot>;
    /// Accept an ordinary conversion with Enter. Only a backend that can
    /// verify the focused segment and candidate ID may omit the selection.
    fn submit_selected(
        &mut self,
        session: SessionId,
        _displayed: &Snapshot,
        value: &str,
    ) -> Result<Snapshot> {
        self.select(session, value)?;
        self.submit(session)
    }
    /// Commit the displayed suggestion using its ID from this composition.
    fn submit_suggestion(&mut self, _session: SessionId, _value: &str) -> Result<Snapshot> {
        Err(Error::StaleCandidate)
    }
    fn delete_candidate_history(&mut self, session: SessionId, value: &str) -> Result<Snapshot>;
    fn submit(&mut self, session: SessionId) -> Result<Snapshot>;
    fn reset(&mut self, session: SessionId) -> Result<()>;
    fn undo_learning(&mut self, session: SessionId) -> Result<()>;
    fn sync(&mut self) -> Result<()>;
    /// Bounds all calls made until the next change. `None` restores the
    /// per-call limit. An engine sets this once per request.
    fn set_deadline(&mut self, _deadline: Option<Instant>) {}
    fn healthy(&self) -> bool {
        true
    }
    /// Rebuilds an unconverted reading at its end. Nothing is committed or learned.
    /// `Error::Unrestorable` means the session is empty and usable.
    fn restore(&mut self, _session: SessionId, _reading: &str) -> Result<Snapshot> {
        Err(Error::Unrestorable)
    }
    /// Restore at an acknowledged UTF-16 boundary in the reading.
    fn restore_at(
        &mut self,
        session: SessionId,
        reading: &str,
        cursor_utf16: u32,
    ) -> Result<Snapshot> {
        if cursor_utf16 != ipc::utf16_len(reading) {
            return Err(Error::Unrestorable);
        }
        self.restore(session, reading)
    }
}
