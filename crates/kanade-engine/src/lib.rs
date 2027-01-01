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
use kanade_ipc::*;
use kanade_learn::{Detector, Evidence, service::LearningService};
use kanade_mozc::{ConversionEngine, SessionId, Snapshot};
use std::{
    collections::{HashMap, VecDeque},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
mod candidates;
pub mod config;
pub mod dates;
mod english;
mod key;
mod live;
mod refine;
pub mod rust_backend;
mod sentence;
#[cfg(any(unix, windows))]
pub mod server;
mod suggestions;
#[cfg(windows)]
pub mod supervisor;

/// Exit codes of the engine process. Its supervisor records them, so each
/// has one meaning. A panic that ends the process leaves the runtime's 101;
/// anything else was imposed from outside.
pub mod exit {
    pub const STOPPED: u8 = 0;
    /// The reason is in the event log as a `fatal-` record.
    pub const FAILED: u8 = 1;
    /// Another engine serves this endpoint or uses this data directory.
    pub const ALREADY_RUNNING: u8 = 2;
    pub const USAGE: u8 = 64;
}

/// How far the saved input settings (the width of an idle space, punctuation
/// and symbols) have reached the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputChange {
    /// The worker types as the settings say: it did already, or was told now.
    Applied,
    /// A composition is displayed or a document edit awaits its
    /// acknowledgement. Telling the worker ends what its sessions can undo,
    /// which a rejected edit still needs, so it is told once neither is left.
    Deferred,
    /// The worker did not take them and may type either way. It must be
    /// replaced before it is given input.
    Failed,
}

type Code = failure::Code;

/// Lifecycle operations performed by the server outside of key handling.
/// Backends without a Mozc profile cannot take its management operations.
pub trait ManagedBackend: ConversionEngine {
    fn mozc_worker(&mut self) -> Option<&mut kanade_mozc::Mozc>;
    fn restart_backend(
        &mut self,
        input: kanade_mozc::InputSettings,
    ) -> Result<kanade_mozc::OwnWork, kanade_mozc::StartError>;
}

impl ManagedBackend for kanade_mozc::Mozc {
    fn mozc_worker(&mut self) -> Option<&mut kanade_mozc::Mozc> {
        Some(self)
    }
    fn restart_backend(
        &mut self,
        input: kanade_mozc::InputSettings,
    ) -> Result<kanade_mozc::OwnWork, kanade_mozc::StartError> {
        self.restart_with(input)?;
        Ok(self.own_work())
    }
}

impl<C: ManagedBackend> Engine<C> {
    pub fn clear_mozc_learning(&mut self, kind: kanade_mozc::LearningKind) -> Result<(), Code> {
        if self.composing() {
            return Err(Code::Sequence);
        }
        self.with_worker_deadline(Instant::now() + WORKER_TIMEOUT, |engine| {
            engine
                .backend
                .mozc_worker()
                .ok_or(Code::Unavailable)?
                .clear_learning(kind)
                .map_err(|_| Code::Unavailable)
        })?;
        for session in self.sessions.values_mut() {
            // Do not reinsert a synthetic commit from before the clear operation.
            session.visible = None;
            session.detector = Detector::default();
        }
        Ok(())
    }
    /// Drops every session and replaces the worker. A failure names the step
    /// at which the new worker did not become ready. The replacement starts
    /// with the input settings saved by now: no session is left to wait for.
    /// Returns what the start took of the engine's own time.
    pub fn recover_worker(&mut self) -> Result<kanade_mozc::OwnWork, kanade_mozc::StartError> {
        for session in self.sessions.values_mut() {
            refine::cancel(self.llm.as_deref(), session);
        }
        self.sessions.clear();
        self.unsent_deletes.clear();
        let input = self.settings.input();
        let own = self.backend.restart_backend(input)?;
        self.applied_input(input);
        Ok(own)
    }
}
struct Pending {
    undo_mozc_commit: bool,
    focused_segment: usize,
    seq: u64,
    revision: Revision,
    commit: Option<Commit>,
    privacy: Privacy,
    preceding: String,
    automatic: bool,
    selections: Vec<Word>,
}
struct VisibleCommit {
    receipt: u64,
    value: String,
    anchor: String,
    remaining: u32,
    deleting: bool,
    history_word: Option<Word>,
}
impl VisibleCommit {
    fn remaining_in(&self, preceding: &str) -> Option<u32> {
        // TSF and IMK return the last 512 UTF-16 units before the marked text.
        const WINDOW_UTF16: u32 = 512;
        let units = utf16_len(preceding);
        if !(WINDOW_UTF16 - 1..=WINDOW_UTF16).contains(&units) {
            return preceding
                .strip_prefix(&self.anchor)
                .filter(|tail| self.value.starts_with(tail))
                .map(utf16_len);
        }

        // The commit may have displaced the start of the anchor. At 511 units
        // a shift is possible only if the window cut a surrogate pair and the
        // client discarded its low surrogate. Require some anchor and exactly
        // one possible split, including an unchanged commit in case of repeats.
        let matches_anchor = |retained: &str| {
            self.anchor.strip_suffix(retained).is_some_and(|omitted| {
                omitted.is_empty()
                    || units == WINDOW_UTF16
                    || omitted.ends_with(|c: char| c.len_utf16() == 2)
            })
        };
        let mut splits = preceding
            .char_indices()
            .map(|(index, _)| index)
            .chain(std::iter::once(preceding.len()))
            .filter(|&index| {
                self.value.starts_with(&preceding[index..]) && matches_anchor(&preceding[..index])
            });
        let split = splits.next()?;
        (split != 0 && splits.next().is_none()).then(|| utf16_len(&preceding[split..]))
    }
}
struct CachedEvent {
    request: Request,
    reply: KeyReply,
}

struct Session {
    /// Protocol version negotiated for this connection.
    version: u32,
    live: live::State,
    preview_base: Option<Snapshot>,
    literal_spelling: Option<String>,
    date_candidates: Option<(String, dates::Date)>,
    id: SessionId,
    revision: Revision,
    last_event: Option<CachedEvent>,
    pending: Option<Pending>,
    snapshot: Snapshot,
    candidate_revision: u64,
    origin: Origin,
    /// Numbered slots in this revision, including unused ones on the last page.
    /// A refinement reorders the same page. Only the next key reply resizes it.
    displayed_page_size: usize,
    detector: Detector,
    visible: Option<VisibleCommit>,
    privacy: Privacy,
    choices: Vec<candidates::Choice>,
    app: String,
    selected_choice: usize,
    /// The composing user explicitly highlighted a suggestion with a key or click.
    suggestion_selected: bool,
    preceding: String,
    automatic: bool,
    /// The user picked a candidate in this conversion; its order is final.
    manual: bool,
    refinement: Option<refine::Refinement>,
    sentence: Option<sentence::Pending>,
    applied: Option<refine::Applied>,
    frozen: Option<refine::Frozen>,
    selection_intents: Vec<Word>,
}
/// Where a connection comes from. The server learns this from the system; a
/// frontend has no say in it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Origin {
    /// An application of the desktop, or the macOS input method, which serves
    /// every application.
    Desktop {
        /// The program of the connecting application by the path that the
        /// system has for it, which need not be the one it calls itself by.
        /// Empty if the system does not tell it. Only on Windows, where a
        /// frontend runs inside the application, is there one to ask for.
        program: Option<String>,
    },
    /// A process in a sandbox. It converts, and gets nothing that the user
    /// typed or registered elsewhere: such a process is kept from reading the
    /// user's files, and is not to learn of them from here.
    Sandbox,
}
impl Default for Origin {
    fn default() -> Self {
        Self::Desktop { program: None }
    }
}
impl Origin {
    /// Whether the settings let Kanade learn from `app`, as this connection
    /// calls its application.
    fn may_learn(&self, app: &str, settings: &config::Config) -> bool {
        settings.learning_allowed(app) && self.learns(settings)
    }
    /// The same whatever the connection calls its application.
    fn learns(&self, settings: &config::Config) -> bool {
        settings.learning
            && match self {
                Self::Desktop { program } => program
                    .as_deref()
                    .is_none_or(|program| !settings.learning_excluded(program)),
                Self::Sandbox => false,
            }
    }
}
pub struct Engine<C> {
    spellings: &'static english::Spellings,
    emoji: &'static kanade_emoji::Catalog,
    projects: std::sync::Arc<kanade_indexer::Catalog>,
    settings: config::Config,
    /// How the worker types a space, punctuation and symbols now. It differs
    /// from `settings` while a change waits for input to end. Frontends are
    /// told of this one, and what counts as punctuation follows it.
    input: kanade_mozc::InputSettings,
    #[cfg(windows)]
    space_event: Option<kanade_ipc::windows::SpacePublisher>,
    backend: C,
    probe: Option<sentence::probe::Worker>,
    sessions: HashMap<u64, Session>,
    /// A delete whose deadline expired before it reached the worker still
    /// occupies one of its 32 slots. Reclaim one per open, never on a key.
    unsent_deletes: VecDeque<SessionId>,
    next_epoch: u64,
    next_receipt: u64,
    started: Instant,
    last_activity: Instant,
    learning: Option<LearningService>,
    date: Option<dates::Calendar>,
    llm: Option<std::sync::Arc<dyn kanade_llm::Rerank + Sync>>,
    /// Score leads that change a displayed conversion, registered with the model.
    preview: kanade_llm::profile::Preview,
}
impl<C: ConversionEngine> Engine<C> {
    /// Every exchange in one operation, including cleanup, draws from the
    /// same deadline. Restore the ordinary limit even on an error reply.
    fn with_worker_deadline<T>(&mut self, until: Instant, run: impl FnOnce(&mut Self) -> T) -> T {
        self.backend.set_deadline(Some(until));
        let result = run(self);
        self.backend.set_deadline(None);
        result
    }

    /// Uses the thresholds of another model file. A new engine starts with
    /// those of the registered model.
    pub fn set_preview(&mut self, preview: kanade_llm::profile::Preview) {
        for session in self.sessions.values_mut() {
            if session.sentence.is_some() {
                refine::cancel(self.llm.as_deref(), session);
            }
        }
        self.preview = preview;
    }

    /// Installs the background reranker. It is used only while `llm` is enabled.
    pub fn set_reranker(&mut self, llm: Option<Box<dyn kanade_llm::Rerank + Sync>>) {
        for session in self.sessions.values_mut() {
            refine::cancel(self.llm.as_deref(), session);
        }
        self.llm = llm.map(std::sync::Arc::from);
        self.update_probe_listener();
    }
    fn update_probe_listener(&mut self) {
        if let Some(probe) = &mut self.probe {
            if self.settings.llm && self.llm.is_some() {
                probe.listen();
            } else {
                probe.stop();
            }
        }
    }
    /// Keeps the disposable profile of the sentence search under `directory`
    /// instead of the system's directory for temporary files. The profile is
    /// removed with its worker, but not by an engine that is ended from
    /// outside. Whoever names the directory removes what is left in it.
    pub fn keep_search_profiles_in(&mut self, directory: std::path::PathBuf) {
        if let Some(probe) = &mut self.probe {
            probe.keep_profiles_in(directory);
        }
        self.update_probe_listener();
    }
    pub fn set_date(&mut self, date: Option<dates::Date>) {
        self.date = date.map(dates::Calendar::fixed);
    }
    pub(crate) fn set_calendar(&mut self, date: Option<dates::Calendar>) {
        self.date = date;
    }
    pub fn set_projects(&mut self, projects: std::sync::Arc<kanade_indexer::Catalog>) {
        self.projects = projects;
    }
    /// Takes the saved settings into force. Everything but the input
    /// settings holds from the next key on; see `settle_input` for those.
    pub fn configure(&mut self, settings: config::Config) -> InputChange {
        for session in self.sessions.values_mut() {
            // A displayed preview still needs to be unwound on the next edit.
            session.live.cancel_timer();
            if (!settings.live_conversion && session.live == live::State::Showing)
                || (!settings.calculated_dates
                    && session.sentence.as_ref().is_some_and(|p| !p.needs_model()))
            {
                refine::cancel(self.llm.as_deref(), session);
            }
            if session.snapshot.suggesting
                && (settings.input().suggestions != self.input.suggestions
                    || !session.origin.may_learn(&session.app, &settings))
            {
                session.choices.clear();
                session.suggestion_selected = false;
            }
            if !settings.use_history_suggest
                && let Some(visible) = &mut session.visible
            {
                visible.history_word = None;
            }
            if !session.origin.may_learn(&session.app, &settings) {
                session.selection_intents.clear();
                session.frozen = None;
                session.detector.cancel();
                session.visible = None;
                session.preceding.clear();
                refine::cancel(self.llm.as_deref(), session);
            }
        }
        if !settings.llm {
            for session in self.sessions.values_mut() {
                refine::cancel(self.llm.as_deref(), session);
            }
        }
        self.settings = settings;
        self.update_probe_listener();
        self.settle_input()
    }
    /// Tells the worker the saved input settings if it does not type that way
    /// yet. Nothing is sent for settings it holds, so a change of anything
    /// else costs no worker call. While a composition is displayed or a
    /// document edit awaits its acknowledgement the change waits: call this
    /// again once a request or a closed connection may have ended that. It is
    /// never called for a key, whose time limit a configuration would use up.
    pub fn settle_input(&mut self) -> InputChange {
        self.settle_input_by(Instant::now() + WORKER_TIMEOUT)
    }
    fn settle_input_by(&mut self, until: Instant) -> InputChange {
        let wanted = self.settings.input();
        if wanted == self.input {
            return InputChange::Applied;
        }
        if self.composing() {
            return InputChange::Deferred;
        }
        match self.with_worker_deadline(until, |engine| engine.backend.set_input(wanted)) {
            Ok(()) => {
                self.applied_input(wanted);
                InputChange::Applied
            }
            Err(_) => InputChange::Failed,
        }
    }
    fn applied_input(&mut self, input: kanade_mozc::InputSettings) {
        #[cfg(windows)]
        if self.input.fullwidth_idle_space() != input.fullwidth_idle_space()
            && let Some(event) = &self.space_event
        {
            event.publish(input.fullwidth_idle_space());
        }
        self.input = input;
    }
    /// What a frontend may decide without asking, for a session in this state.
    fn key_policy(&self, composing: bool, can_undo_learning: bool) -> KeyPolicySummary {
        use kanade_mozc::NumpadCharacterForm as Form;
        KeyPolicySummary {
            composing,
            enabled: true,
            can_undo_learning,
            idle_space: self.input.fullwidth_idle_space(),
            keypad_policy: match self.input.numpad {
                Form::PlatformDefault => KeypadPolicy::PlatformDefault,
                Form::DirectInput => KeypadPolicy::Direct,
                Form::InputMode | Form::FullWidth | Form::HalfWidth => KeypadPolicy::Compose,
            } as i32,
        }
    }
    fn configured_keypad(&self, input: &Key) -> bool {
        self.input.numpad != kanade_mozc::NumpadCharacterForm::PlatformDefault
            && frontend::is_keypad_character(input)
    }
    pub fn new(backend: C, learning: Option<LearningService>) -> Self {
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        Self {
            spellings: english::Spellings::bundled(),
            emoji: kanade_emoji::Catalog::bundled(),
            projects: Default::default(),
            settings: config::Config::default(),
            // The backend was started with the saved input settings, or with
            // the defaults, which are those of `settings` here.
            input: backend.input(),
            #[cfg(windows)]
            space_event: None,
            probe: backend.probe_binary().map(sentence::probe::Worker::new),
            backend,
            sessions: HashMap::new(),
            unsent_deletes: VecDeque::new(),
            next_epoch: epoch.max(1),
            next_receipt: 0,
            started: Instant::now(),
            last_activity: Instant::now(),
            learning,
            date: None,
            llm: None,
            preview: kanade_llm::profile::CATALOG[0].preview,
        }
    }
    pub fn open(&mut self, hello: &Hello) -> Result<Welcome, Code> {
        self.open_from(hello, Origin::default())
    }
    /// Opens a session for a connection from `origin`.
    pub fn open_from(&mut self, hello: &Hello, origin: Origin) -> Result<Welcome, Code> {
        let version = negotiate(hello).ok_or(Code::Invalid)?;
        if self.sessions.len() >= 32 {
            return Err(Code::Unavailable);
        }
        let connection = self.next_epoch.checked_add(1).ok_or(Code::Unavailable)?;
        self.next_epoch = connection;
        let id = self
            .with_worker_deadline(Instant::now() + WORKER_TIMEOUT, |engine| {
                engine.backend.set_privacy(Privacy::Unknown)?;
                if let Some(id) = engine.unsent_deletes.pop_front() {
                    engine.discard_session(id)?;
                }
                engine.backend.create_session()
            })
            .map_err(|_| Code::Unavailable)?;
        self.sessions.insert(
            connection,
            Session {
                version,
                live: live::State::Idle,
                preview_base: None,
                literal_spelling: None,
                date_candidates: None,
                id,
                revision: Revision {
                    connection,
                    context: 1,
                    composition: 0,
                },
                last_event: None,
                pending: None,
                snapshot: Snapshot::default(),
                candidate_revision: 0,
                origin: origin.clone(),
                displayed_page_size: 0,
                detector: Detector::default(),
                visible: None,
                privacy: Privacy::Unknown,
                choices: vec![],
                app: String::new(),
                selected_choice: 0,
                suggestion_selected: false,
                preceding: String::new(),
                automatic: false,
                manual: false,
                refinement: None,
                sentence: None,
                applied: None,
                frozen: None,
                selection_intents: vec![],
            },
        );
        Ok(Welcome {
            version,
            connection,
            learning_apps: vec![],
            learning_policy: Some(LearningPolicy {
                // An older frontend compares whole paths. It would not find
                // itself among the exclusions, and is told outright.
                enabled: origin.learns(&self.settings),
                // Which applications the user has and excludes is not for a
                // sandbox either.
                excluded_apps: match origin {
                    Origin::Desktop { .. } => self.settings.exclusions().cloned().collect(),
                    Origin::Sandbox => vec![],
                },
            }),
            // Before the first key: who owns a Space with nothing composed.
            key_policy: Some(self.key_policy(false, false)),
            #[cfg(windows)]
            space_event: self.space_event.as_ref().map_or(0, |event| event.id),
            #[cfg(not(windows))]
            space_event: 0,
        })
    }
    pub fn close(&mut self, connection: u64) {
        self.close_by(connection, Instant::now() + WORKER_TIMEOUT);
    }
    fn close_by(&mut self, connection: u64, until: Instant) {
        if let Some(mut session) = self.sessions.remove(&connection) {
            refine::cancel(self.llm.as_deref(), &mut session);
            self.with_worker_deadline(until, |engine| {
                let _ = engine.revert_pending_commit(&session);
                if engine.backend.healthy() {
                    let _ = engine.discard_session(session.id);
                }
            });
        }
    }
    fn discard_session(&mut self, id: SessionId) -> kanade_mozc::Result<()> {
        // A timeout after sending stops the worker and ends all its
        // sessions. Only an unsent delete can still be needed.
        let result = self.backend.delete_session(id);
        if matches!(result, Err(kanade_mozc::Error::Timeout)) && self.backend.healthy() {
            self.unsent_deletes.push_back(id);
        }
        result
    }
    /// Roll back only the commit whose document acknowledgement is missing.
    /// A context reset or session deletion destroys the worker's undo state.
    fn revert_pending_commit(&mut self, session: &Session) -> Result<(), Code> {
        if session
            .pending
            .as_ref()
            .is_some_and(|pending| pending.undo_mozc_commit)
        {
            self.backend
                .undo_learning(session.id)
                .map_err(|_| Code::Unavailable)?;
        }
        Ok(())
    }
    /// False once the worker process must be replaced. Other failures end one
    /// session and leave the worker, and every other composition, running.
    pub fn worker_healthy(&self) -> bool {
        self.backend.healthy()
    }
    /// A composition is displayed or a document edit awaits acknowledgement.
    pub fn composing(&self) -> bool {
        self.sessions.values().any(|session| {
            session.pending.is_some() || !session.snapshot.preedit.segments.is_empty()
        })
    }
    pub fn sync(&mut self) -> Result<(), Code> {
        self.backend.sync().map_err(|_| Code::Unavailable)
    }
    pub fn flush_learning(&self) -> std::io::Result<()> {
        if let Some(learning) = &self.learning {
            learning.flush()?;
        }
        Ok(())
    }
    pub fn handle(&mut self, connection: u64, request: Request) -> Result<Option<Response>, Code> {
        let mut session = self.sessions.remove(&connection).ok_or(Code::Stale)?;
        let started = Instant::now();
        let result = self.with_worker_deadline(started + WORKER_KEY_TIMEOUT, |engine| {
            engine.process(&mut session, request)
        });
        // The conversion state of this session is uncertain. End this
        // connection; a healthy worker keeps serving the others.
        if result == Err(Code::Unavailable) {
            refine::cancel(self.llm.as_deref(), &mut session);
            if self.backend.healthy() {
                let _ = self.with_worker_deadline(started + WORKER_TIMEOUT, |engine| {
                    engine.discard_session(session.id)
                });
            }
        } else {
            self.sessions.insert(connection, session);
        }
        result
    }
    fn dispatch_key(
        &mut self,
        session: &Session,
        key: &Key,
        preceding: &str,
    ) -> Result<Snapshot, Code> {
        let suggest = self.suggestions_enabled(session)
            && suggestions::request_for_key(&session.snapshot, key);
        self.backend
            .key_with_suggestions(session.id, key, preceding, suggest)
            .map_err(|_| Code::Unavailable)
    }

    /// Only a KeyReply advances the event sequence and requires an ACK. Cache
    /// the complete reply, including timers and refinement state.
    fn process(
        &mut self,
        session: &mut Session,
        request: Request,
    ) -> Result<Option<Response>, Code> {
        use request::Body;
        if let Some(last) = &session.last_event
            && last.request == request
        {
            return Ok(Some(Response {
                body: Some(response::Body::Key(last.reply.clone())),
            }));
        }

        let body = match request.body.as_ref().ok_or(Code::Invalid)? {
            Body::Key(key) => response::Body::Key(self.process_key(session, key)?),
            Body::Select(select) => response::Body::Key(self.select_candidate(session, select)?),
            Body::Restore(restore) => response::Body::Key(self.restore_reading(session, restore)?),
            Body::Poll(poll) => self.poll_candidates(session, poll)?,
            Body::Ack(ack) => {
                self.acknowledge(session, ack)?;
                return Ok(None);
            }
            Body::Reset(reset) => {
                self.reset_context(session, reset.context)?;
                response::Body::Ack(true)
            }
            _ => return Err(Code::Invalid),
        };
        if let response::Body::Key(reply) = &body {
            session.last_event = Some(CachedEvent {
                request,
                reply: reply.clone(),
            });
        }
        Ok(Some(Response { body: Some(body) }))
    }

    /// Switch the worker's global privacy mode before sending a key or
    /// restoring a reading. Only the same app and scope may keep a preview.
    fn begin_input(&mut self, session: &mut Session, context: &Context) -> Result<bool, Code> {
        let mut privacy = Privacy::try_from(context.privacy).map_err(|_| Code::Privacy)?;
        // A sandboxed process can call itself any application. It is taken
        // for none, which makes its fields unknown ones and keeps the terms
        // of every project from it.
        let app = match session.origin {
            Origin::Desktop { .. } => context.app.as_str(),
            Origin::Sandbox => "",
        };
        if privacy == Privacy::Normal && !session.origin.may_learn(app, &self.settings) {
            privacy = Privacy::Unknown;
        }
        if privacy == Privacy::Password {
            session.choices.clear();
            session.suggestion_selected = false;
            session.literal_spelling = None;
            session.detector.cancel();
            session.visible = None;
            session.frozen = None;
            return Err(Code::Privacy);
        }
        self.last_activity = Instant::now();
        self.backend
            .set_privacy(privacy)
            .map_err(|_| Code::Unavailable)?;
        // Only the qualified service may also wake the probe. Neither gets
        // text here. The search and its deadline still belong to a conversion.
        if privacy == Privacy::Normal
            && self.settings.llm
            && let Some(llm) = &self.llm
            && llm.note_input()
            && let Some(probe) = &self.probe
        {
            probe.note_input();
        }
        let same_context = session.privacy == privacy && session.app == app;
        if privacy != Privacy::Normal || !same_context {
            session.selection_intents.clear();
            session.frozen = None;
        }
        if !same_context {
            session.literal_spelling = None;
            if session.snapshot.suggesting {
                session.choices.clear();
                session.suggestion_selected = false;
            }
        }
        session.privacy = privacy;
        app.clone_into(&mut session.app);
        session.preceding = if privacy == Privacy::Normal {
            context.preceding_text.clone()
        } else {
            String::new()
        };
        Ok(same_context)
    }

    /// A choice is learned only if both the last key and the choice itself
    /// were made in an ordinary field. The field can have turned private in
    /// between, or its application can have been excluded.
    fn narrow_for_choice(&self, session: &mut Session, select: &SelectRequest) -> Result<(), Code> {
        let mut privacy = Privacy::try_from(select.privacy).map_err(|_| Code::Privacy)?;
        if privacy == Privacy::Password {
            return Err(Code::Privacy);
        }
        // An older frontend says nothing of the field, which reads as unknown.
        // Before it accepts a suggestion it has looked at the field itself.
        if privacy == Privacy::Unknown
            && session.version < SELECT_PRIVACY_VERSION
            && session.snapshot.suggesting
        {
            privacy = session.privacy;
        }
        if !session.origin.may_learn(&session.app, &self.settings) {
            privacy = privacy.stricter(Privacy::Unknown);
        }
        session.privacy = session.privacy.stricter(privacy);
        if session.privacy != Privacy::Normal {
            session.selection_intents.clear();
            session.frozen = None;
            session.preceding.clear();
        }
        Ok(())
    }

    fn select_candidate(
        &mut self,
        session: &mut Session,
        select: &SelectRequest,
    ) -> Result<KeyReply, Code> {
        session.check_edit(select.revision, select.event_seq)?;
        refine::cancel(self.llm.as_deref(), session);
        let handle = select.handle.ok_or(Code::Invalid)?;
        if handle.session_epoch != session.revision.connection
            || handle.candidate_revision != session.candidate_revision
        {
            return Err(Code::Stale);
        }
        let slot = handle.slot as usize;
        if slot >= session.choices.len() {
            return Err(Code::Stale);
        }
        session.live.cancel_timer();
        self.last_activity = Instant::now();
        self.narrow_for_choice(session, select)?;
        self.backend
            .set_privacy(session.privacy)
            .map_err(|_| Code::Unavailable)?;
        let snapshot = if session.snapshot.suggesting {
            let action = if select.submit {
                suggestions::Action::Submit(slot)
            } else {
                suggestions::Action::Highlight(slot)
            };
            self.apply_suggestion(session, action)?
        } else {
            self.select_slot(session, slot, select.submit)?
        };
        session.automatic = false;
        session.manual = snapshot.converting;
        // A click can also change Mozc's list. Keep the next key's
        // comparison anchored to the choices of this very snapshot.
        if snapshot.converting
            && !snapshot.synthetic_preview
            && !self.can_reuse_choices(session, &snapshot)
        {
            let _ = self.refresh_choices(session, &snapshot);
        }
        self.reply(session, select.event_seq, snapshot, false)
    }

    fn restore_reading(
        &mut self,
        session: &mut Session,
        restore: &RestoreRequest,
    ) -> Result<KeyReply, Code> {
        if session.version < RESTORE_VERSION
            || (session.version < RESTORE_CURSOR_VERSION && restore.cursor_utf16.is_some())
        {
            return Err(Code::Invalid);
        }
        session.check_edit(restore.revision, restore.event_seq)?;
        // Only the first event of a connection may adopt a reading:
        // the session has no composition, edit or history to disturb.
        if session.last_event.is_some() || !session.snapshot.preedit.segments.is_empty() {
            return Err(Code::Sequence);
        }
        let context = restore.context.as_ref().ok_or(Code::Invalid)?;
        if restore.reading.is_empty()
            || restore.reading.len() > MAX_PREEDIT
            || restore.reading.chars().any(char::is_control)
            || restore
                .cursor_utf16
                .is_some_and(|cursor| utf16_to_scalar(&restore.reading, cursor).is_none())
            || context.preceding_text.len() > MAX_CONTEXT
            || context.app.len() > MAX_APP_BYTES
        {
            return Err(Code::Invalid);
        }
        self.begin_input(session, context)?;
        session.literal_spelling = None;
        let cursor = restore
            .cursor_utf16
            .unwrap_or_else(|| utf16_len(&restore.reading));
        let mut snapshot = match self
            .backend
            .restore_at(session.id, &restore.reading, cursor)
        {
            Ok(snapshot) => snapshot,
            // The session is empty again; only this request failed.
            Err(kanade_mozc::Error::Unrestorable) => return Err(Code::Invalid),
            Err(_) => return Err(Code::Unavailable),
        };
        if snapshot.commit.is_some()
            || snapshot.converting
            || !snapshot.preedit.matches_reading(&restore.reading, cursor)
        {
            self.backend
                .reset(session.id)
                .map_err(|_| Code::Unavailable)?;
            return Err(Code::Invalid);
        }
        // Restore only the acknowledged reading. Mozc may suggest words
        // for the replayed kana, but the next key gets fresh suggestions.
        snapshot.suggesting = false;
        snapshot.candidates.clear();
        let _ = self.refresh_choices(session, &snapshot);
        self.reply(session, restore.event_seq, snapshot, false)
    }

    fn acknowledge(&mut self, session: &mut Session, ack: &Ack) -> Result<(), Code> {
        if ack.event_seq == session.last_seq() && session.pending.is_none() {
            return if ack.revision == Some(session.revision) {
                Ok(())
            } else {
                Err(Code::Stale)
            };
        }
        let pending = session.pending.as_ref().ok_or(Code::Sequence)?;
        if pending.seq != ack.event_seq || ack.revision != Some(pending.revision) {
            return Err(Code::Stale);
        }
        if !ack.applied {
            session.detector.cancel();
            session.visible = None;
            self.revert_pending_commit(session)?;
            self.backend
                .reset(session.id)
                .map_err(|_| Code::Unavailable)?;
            return Err(Code::Unavailable);
        }
        let pending = session.pending.take().ok_or(Code::Sequence)?;
        if let Some(commit) = pending.commit {
            self.next_receipt = self.next_receipt.checked_add(1).ok_or(Code::Unavailable)?;
            let receipt = self.next_receipt;
            let now = self.started.elapsed().as_millis() as u64;
            let allowed = self.settings.learning
                && pending.privacy == Privacy::Normal
                && session.origin.may_learn(&session.app, &self.settings);
            let corrections = session.detector.confirmed(
                receipt,
                session.revision.context,
                commit.clone(),
                if allowed {
                    Privacy::Normal
                } else {
                    Privacy::Unknown
                },
                now,
            );
            let corrections = if pending.automatic {
                vec![]
            } else {
                corrections
            };
            if allowed
                && (!corrections.is_empty() || !pending.selections.is_empty())
                && let Some(learning) = &self.learning
            {
                learning.learned(receipt, corrections, pending.selections, now);
            }
            session.visible = if allowed && !commit.transient {
                // 文書の照合には確定全体を使う。履歴には選んだ文節だけを登録し、
                // 同じキーで確定した句読点や他の文節を含めない。全文候補は一語になる。
                let history_word = if commit.synthetic
                    && self.input.suggestions.history
                    && self.settings.use_history_suggest
                {
                    let index = if commit.words.len() == 1 {
                        0
                    } else {
                        pending.focused_segment
                    };
                    commit.words.into_iter().nth(index)
                } else {
                    None
                };
                Some(VisibleCommit {
                    receipt,
                    anchor: pending.preceding,
                    remaining: utf16_len(&commit.value),
                    value: commit.value,
                    deleting: false,
                    history_word,
                })
            } else {
                None
            };
        }
        self.start_sentence(session);
        Ok(())
    }

    fn reset_context(&mut self, session: &mut Session, context: u64) -> Result<(), Code> {
        if context <= session.revision.context {
            return Err(Code::Stale);
        }
        self.revert_pending_commit(session)?;
        refine::cancel(self.llm.as_deref(), session);
        session.manual = false;
        session.frozen = None;
        session.selection_intents.clear();
        self.backend
            .reset(session.id)
            .map_err(|_| Code::Unavailable)?;
        session.revision.context = context;
        session.revision.composition = 0;
        session.last_event = None;
        session.displayed_page_size = 0;
        session.pending = None;
        session.detector.cancel();
        session.visible = None;
        session.snapshot = Snapshot::default();
        session.live = live::State::Idle;
        session.preview_base = None;
        session.preceding.clear();
        session.choices.clear();
        session.suggestion_selected = false;
        session.date_candidates = None;
        session.literal_spelling = None;
        session.automatic = false;
        Ok(())
    }

    fn reply(
        &self,
        session: &mut Session,
        seq: u64,
        snapshot: Snapshot,
        automatic: bool,
    ) -> Result<KeyReply, Code> {
        // Only explicitly chosen terms present in the actual commit are eligible.
        // Navigating, cancelling or editing a composition is not evidence.
        let selections = snapshot
            .commit
            .as_ref()
            .filter(|c| !c.transient)
            .map(|commit| {
                session
                    .selection_intents
                    .iter()
                    .filter(|word| candidates::contains_selection(&commit.words, word))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        session.selection_intents.retain(|word| {
            snapshot
                .preedit
                .segments
                .iter()
                .any(|s| s.reading == word.reading && s.value == word.value)
        });
        session.revision.composition = session
            .revision
            .composition
            .checked_add(1)
            .ok_or(Code::Unavailable)?;
        session.candidate_revision = session
            .candidate_revision
            .checked_add(1)
            .ok_or(Code::Unavailable)?;
        let composing = !snapshot.preedit.segments.is_empty();
        if !composing {
            session.literal_spelling = None;
        }
        session.displayed_page_size = if snapshot.converting && !session.choices.is_empty() {
            (self.settings.page_size as usize).clamp(1, PAGE_SIZE)
        } else {
            0
        };
        let page = self.page(session, &snapshot, self.settings.font_size);
        let reply = KeyReply {
            revision: Some(session.revision),
            event_seq: seq,
            state_revision: session.revision.composition,
            consumed: snapshot.consumed,
            preedit: Some(snapshot.preedit.clone()),
            commit: snapshot.commit.clone(),
            candidates: page,
            key_policy: Some(self.key_policy(composing, snapshot.commit.is_some())),
        };
        session.pending = Some(Pending {
            undo_mozc_commit: snapshot.undo_mozc_commit,
            focused_segment: session.snapshot.focused_segment,
            seq,
            revision: session.revision,
            preceding: if snapshot.commit.is_some() {
                session.preceding.clone()
            } else {
                String::new()
            },
            commit: snapshot.commit,
            privacy: session.privacy,
            automatic,
            selections,
        });
        // Commits belong to this reply/pending ACK, never to the steady state used
        // by later synthetic previews or no-op commands. The retry cache keeps it.
        if !snapshot.synthetic_preview {
            session.preview_base = None;
        } else if session.preview_base.is_none() {
            // 全文候補の順序と ACK 用の文節位置を読み終えてから元の応答を移す。
            session.preview_base = Some(std::mem::take(&mut session.snapshot));
        }
        session.snapshot = Snapshot {
            commit: None,
            undo_mozc_commit: false,
            ..snapshot
        };
        Ok(reply)
    }
}
impl<C> Engine<C> {
    /// The displayed page for the session's current choices and selection.
    fn page(
        &self,
        session: &Session,
        snapshot: &Snapshot,
        font_size: f32,
    ) -> Option<CandidatePage> {
        let suggestion = snapshot.suggesting && !snapshot.converting;
        if (!snapshot.converting && !suggestion) || session.choices.is_empty() {
            return None;
        }
        let page_size = if suggestion {
            session.choices.len()
        } else {
            session.displayed_page_size
        };
        let start = (session.selected_choice / page_size) * page_size;
        Some(CandidatePage {
            candidate_revision: session.candidate_revision,
            total: session.choices.len() as u32,
            start: start as u32,
            selected: session.selected_choice as u32,
            items: session
                .choices
                .iter()
                .enumerate()
                .skip(start)
                .take(page_size)
                .map(|(slot, c)| CandidateItem {
                    handle: Some(CandidateHandle {
                        session_epoch: session.revision.connection,
                        candidate_revision: session.candidate_revision,
                        slot: slot as u32,
                    }),
                    value: c.value.clone(),
                    reading: c.reading.clone(),
                    annotation: c.annotation.clone(),
                    source: c.source as i32,
                    ai_recommended: c.source == CandidateSource::Llm
                        || (c.source == CandidateSource::Mozc
                            && session.frozen.as_ref().and_then(|f| f.hint.as_ref())
                                == Some(&c.value)),
                    number: if suggestion {
                        0
                    } else {
                        (slot - start + 1) as u32
                    },
                })
                .collect(),
            footer: reading(&snapshot.preedit),
            font_size,
            suggestion,
            suggestion_selected: suggestion && session.suggestion_selected,
            live_delay_ms: 0,
            refinement_pending: false,
            refinement_outcome: if self.settings.llm
                && session.privacy == Privacy::Normal
                && session.frozen.as_ref().is_some_and(|order| order.evaluated)
            {
                RefinementOutcome::Evaluated as i32
            } else {
                RefinementOutcome::Unspecified as i32
            },
        })
    }
}

impl Session {
    fn last_seq(&self) -> u64 {
        self.last_event
            .as_ref()
            .map_or(0, |last| last.reply.event_seq)
    }

    /// Exact retries have already returned. Reusing the last sequence for
    /// another edit is a conflict, even if it carries the old revision.
    fn check_edit(&self, revision: Option<Revision>, seq: u64) -> Result<(), Code> {
        if seq == self.last_seq() {
            return Err(Code::Sequence);
        }
        self.check_revision(revision, seq)?;
        if self.pending.is_some() {
            return Err(Code::Sequence);
        }
        Ok(())
    }

    fn check_revision(&self, revision: Option<Revision>, seq: u64) -> Result<(), Code> {
        if revision != Some(self.revision) {
            return Err(Code::Stale);
        }
        if seq != self.last_seq().checked_add(1).ok_or(Code::Sequence)? {
            return Err(Code::Sequence);
        }
        Ok(())
    }
}
