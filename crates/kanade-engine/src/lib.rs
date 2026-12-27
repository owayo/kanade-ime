// SPDX-License-Identifier: MIT
use kanade_ipc::*;
use kanade_learn::{Detector, Evidence, service::LearningService};
use kanade_mozc::{ConversionEngine, SessionId, Snapshot};
use std::{
    collections::HashMap,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
mod candidates;
pub mod config;
pub mod dates;
mod english;
mod live;
mod refine;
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
impl Engine<kanade_mozc::Mozc> {
    pub fn clear_mozc_learning(&mut self, kind: kanade_mozc::LearningKind) -> Result<(), Code> {
        if self.sessions.values().any(|session| {
            session.pending.is_some() || !session.snapshot.preedit.segments.is_empty()
        }) {
            return Err(Code::Sequence);
        }
        self.backend
            .clear_learning(kind)
            .map_err(|_| Code::Unavailable)?;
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
        let input = self.settings.input();
        self.backend.restart_with(input)?;
        self.applied_input(input);
        Ok(self.backend.own_work())
    }
}
struct Pending {
    undo_mozc_commit: bool,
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
    history_reading: Option<String>,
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
struct Session {
    /// Protocol version negotiated for this connection.
    version: u32,
    live: live::State,
    preview_base: Option<Snapshot>,
    literal_spelling: Option<String>,
    date_candidates: Option<(String, dates::Date)>,
    id: SessionId,
    revision: Revision,
    last_seq: u64,
    last_request: Option<Request>,
    last_reply: Option<KeyReply>,
    pending: Option<Pending>,
    snapshot: Snapshot,
    candidate_revision: u64,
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
        if self.llm.is_none()
            && let Some(probe) = &mut self.probe
        {
            probe.stop();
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
            if !settings.calculated_dates
                && session.sentence.as_ref().is_some_and(|p| !p.needs_model())
            {
                refine::cancel(self.llm.as_deref(), session);
            }
            if session.snapshot.suggesting
                && (settings.input().suggestions != self.input.suggestions
                    || !settings.learning_allowed(&session.app))
            {
                session.choices.clear();
                session.suggestion_selected = false;
            }
            if !settings.use_history_suggest
                && let Some(visible) = &mut session.visible
            {
                visible.history_reading = None;
            }
            if !settings.learning_allowed(&session.app) {
                session.selection_intents.clear();
                session.frozen = None;
                session.detector.cancel();
                session.visible = None;
                session.preceding.clear();
                refine::cancel(self.llm.as_deref(), session);
            }
        }
        if !settings.llm {
            if let Some(probe) = &mut self.probe {
                probe.stop();
            }
            for session in self.sessions.values_mut() {
                refine::cancel(self.llm.as_deref(), session);
            }
        }
        self.settings = settings;
        self.settle_input()
    }
    /// Tells the worker the saved input settings if it does not type that way
    /// yet. Nothing is sent for settings it holds, so a change of anything
    /// else costs no worker call. While a composition is displayed or a
    /// document edit awaits its acknowledgement the change waits: call this
    /// again once a request or a closed connection may have ended that. It is
    /// never called for a key, whose time limit a configuration would use up.
    pub fn settle_input(&mut self) -> InputChange {
        let wanted = self.settings.input();
        if wanted == self.input {
            return InputChange::Applied;
        }
        if self.composing() {
            return InputChange::Deferred;
        }
        match self.backend.set_input(wanted) {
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
        let version = negotiate(hello).ok_or(Code::Invalid)?;
        if self.sessions.len() >= 32 {
            return Err(Code::Unavailable);
        }
        let connection = self.next_epoch.checked_add(1).ok_or(Code::Unavailable)?;
        self.next_epoch = connection;
        self.backend
            .set_privacy(Privacy::Unknown)
            .map_err(|_| Code::Unavailable)?;
        let id = self
            .backend
            .create_session()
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
                last_seq: 0,
                last_request: None,
                last_reply: None,
                pending: None,
                snapshot: Snapshot::default(),
                candidate_revision: 0,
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
                enabled: self.settings.learning,
                excluded_apps: self.settings.learning_excluded_apps.clone(),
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
        if let Some(mut session) = self.sessions.remove(&connection) {
            refine::cancel(self.llm.as_deref(), &mut session);
            let _ = self.revert_pending_commit(&session);
            let _ = self.backend.delete_session(session.id);
        }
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
        self.backend
            .set_deadline(Some(Instant::now() + WORKER_KEY_TIMEOUT));
        let result = self.process(&mut session, &request);
        self.backend.set_deadline(None);
        // The conversion state of this session is uncertain. End this
        // connection; a healthy worker keeps serving the others.
        if result == Err(Code::Unavailable) {
            refine::cancel(self.llm.as_deref(), &mut session);
            if self.backend.healthy() {
                let _ = self.backend.delete_session(session.id);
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
        let suggest = self.suggestions_enabled(session);
        self.backend
            .key_with_suggestions(session.id, key, preceding, suggest)
            .map_err(|_| Code::Unavailable)
    }
    fn process(
        &mut self,
        session: &mut Session,
        request: &Request,
    ) -> Result<Option<Response>, Code> {
        match request.body.as_ref().ok_or(Code::Invalid)? {
            request::Body::Key(key) => {
                validate_key(key)?;
                if let Some(reply) = duplicate(session, request, key.event_seq)? {
                    return Ok(Some(key_response(reply)));
                }
                check_revision(session, key.revision.as_ref(), key.event_seq)?;
                if session.pending.is_some() {
                    return Err(Code::Sequence);
                }
                // Any new event ends a background reordering of the old list.
                refine::cancel(self.llm.as_deref(), session);
                session.live.cancel_timer();
                let context = key.context.as_ref().ok_or(Code::Invalid)?;
                let mut privacy = Privacy::try_from(context.privacy).map_err(|_| Code::Privacy)?;
                if privacy == Privacy::Normal && !self.settings.learning_allowed(&context.app) {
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
                // A global setting is switched before each session can send input.
                self.backend
                    .set_privacy(privacy)
                    .map_err(|_| Code::Unavailable)?;
                if privacy != Privacy::Normal
                    || session.privacy != privacy
                    || session.app != context.app
                {
                    session.selection_intents.clear();
                    session.frozen = None;
                }
                let same_context = session.privacy == privacy && session.app == context.app;
                if !same_context {
                    session.literal_spelling = None;
                    if session.snapshot.suggesting {
                        session.choices.clear();
                        session.suggestion_selected = false;
                    }
                }
                session.privacy = privacy;
                session.app.clone_from(&context.app);
                let preceding = if privacy == Privacy::Normal {
                    context.preceding_text.as_str()
                } else {
                    ""
                };
                session.preceding = preceding.to_owned();
                let input = key.key.as_ref().ok_or(Code::Invalid)?;
                if privacy == Privacy::Normal
                    && self.input.suggestions.history
                    && self.settings.use_history_suggest
                    && context.surrounding_available
                    && !input.text.is_empty()
                    && session.snapshot.preedit.segments.is_empty()
                    && let Some(visible) = session.visible.as_mut()
                    && !visible.deleting
                    && let Some(reading) = visible.history_reading.as_deref()
                    && visible.remaining_in(preceding) == Some(visible.remaining)
                {
                    self.backend
                        .add_history(reading, &visible.value)
                        .map_err(|_| Code::Unavailable)?;
                    visible.history_reading = None;
                }
                if context.surrounding_available {
                    self.observe_deletion(session, input, preceding, privacy);
                } else {
                    self.observe_weak_deletion(session, input, privacy);
                }
                let was_composing = !session.snapshot.preedit.segments.is_empty();
                // A passed keypad event is only an observation, even during a
                // composition. Preserve the displayed selection and leave the
                // one physical keystroke to the application. Resolve stale
                // frontend ownership from the worker's applied settings.
                let pass_keypad = frontend::is_keypad(input)
                    && (key.passed_through
                        || !self.key_policy(was_composing, false).would_consume(input));
                let open_live = session.live == live::State::Showing
                    && same_context
                    && !key.passed_through
                    && frontend::is_plain_space(input);
                let handled = if open_live {
                    session.live = live::State::Idle;
                    None
                } else if session.live == live::State::Showing {
                    self.edit_live(
                        session,
                        input,
                        same_context,
                        key.passed_through || pass_keypad,
                    )?
                } else if pass_keypad
                    || (same_context && key.passed_through && session.snapshot.synthetic_preview)
                {
                    // Only Kanade knows the preview. Asking Mozc about a shortcut
                    // would restore the worker's underlying candidate instead.
                    Some((
                        Snapshot {
                            consumed: false,
                            ..session.snapshot.clone()
                        },
                        session.automatic,
                    ))
                } else if !key.passed_through
                    && let Some(action) = suggestions::action(session, input)
                {
                    Some((self.apply_suggestion(session, action)?, false))
                } else {
                    None
                };
                if let Some((snapshot, automatic)) = handled {
                    let reply = self.reply(
                        session,
                        key.event_seq,
                        snapshot,
                        preceding.to_owned(),
                        privacy,
                        automatic,
                    )?;
                    session.last_request = Some(request.clone());
                    session.last_reply = Some(reply.clone());
                    return Ok(Some(key_response(reply)));
                }
                let was_converting = session.snapshot.converting && !open_live;
                let history_delete = kanade_ipc::frontend::is_history_delete(input);
                let overlay = if history_delete {
                    Some(self.delete_selected_history(session, privacy, key.passed_through)?)
                } else if !key.passed_through {
                    self.candidate_key(session, input, preceding)?
                } else {
                    None
                };
                let navigating = overlay.is_some()
                    && same_context
                    && !history_delete
                    && matches!(
                        input.special(),
                        SpecialKey::Up | SpecialKey::Down | SpecialKey::Space
                    );
                // Candidate navigation, digits and Enter are manual choices.
                session.manual |= overlay.is_some() && !history_delete;
                let mut snapshot = match overlay {
                    Some(snapshot) => snapshot,
                    // The worker already holds this conversion. Open its first
                    // page without advancing the candidate or converting twice.
                    None if open_live => Snapshot {
                        consumed: true,
                        ..session.snapshot.clone()
                    },
                    // A native host delivering Space in one call lets the
                    // current setting decide. The application inserts its
                    // own halfwidth space. It needs no Mozc key dispatch.
                    None if !was_composing
                        && (key.passed_through
                            || (frontend::is_plain_space(input)
                                && !self.input.fullwidth_idle_space())) =>
                    {
                        Snapshot::default()
                    }
                    None => {
                        let snapshot = self.dispatch_key(session, input, preceding)?;
                        // Segment movement/resizing and cancellation operate on the
                        // backend composition, ending an earlier synthetic preview.
                        session.preview_base = None;
                        snapshot
                    }
                };
                if key.passed_through && (snapshot.consumed || snapshot.commit.is_some()) {
                    return Err(Code::Unavailable);
                }
                if self.settings.punctuation_commit
                    && !history_delete
                    && !self.configured_keypad(input)
                    && (snapshot.commit.is_none()
                        || snapshot.commit.as_ref().is_some_and(|c| c.synthetic))
                    && !snapshot.converting
                {
                    let value = snapshot
                        .preedit
                        .segments
                        .iter()
                        .map(|s| s.value.as_str())
                        .collect::<String>();
                    let mut chars = value.chars().rev();
                    // The marks the worker types now. After a change that
                    // still waits for input to end, these are the old ones.
                    let marks = self.input.punctuation.marks();
                    if chars
                        .next()
                        .is_some_and(|c| marks.contains(&c) || matches!(c, '？' | '！' | '?' | '!'))
                        && !chars.next().is_some_and(char::is_numeric)
                        && snapshot.preedit.cursor_utf16 == utf16_len(&value)
                    {
                        let prefix = snapshot.commit.take();
                        snapshot = self
                            .backend
                            .submit(session.id)
                            .map_err(|_| Code::Unavailable)?;
                        if let Some(prefix) = prefix {
                            snapshot.commit =
                                Some(candidates::append_commit(prefix, snapshot.commit.take()));
                        }
                    }
                }
                if !was_converting && snapshot.converting && !open_live {
                    session.automatic = false;
                }
                if was_converting
                    && (input.special != SpecialKey::Enter as i32 || !input.text.is_empty())
                {
                    session.automatic = false;
                }
                let prefer_initial = self.settings.learning
                    && privacy == Privacy::Normal
                    && !was_converting
                    && snapshot.converting
                    && !key.passed_through
                    && !history_delete
                    && !kanade_ipc::frontend::is_conversion_control(input)
                    && snapshot.commit.is_none();
                english::update_literal(
                    &mut session.literal_spelling,
                    &session.snapshot,
                    &snapshot,
                    input,
                );
                let reused = navigating && self.can_reuse_choices(session, &snapshot);
                if !snapshot.synthetic_preview && !reused {
                    self.prepare_choices(session, &mut snapshot, prefer_initial)?;
                }
                if !snapshot.converting {
                    session.manual = false;
                }
                let automatic = session.automatic;
                let refinable = context.surrounding_available
                    && !key.passed_through
                    && snapshot.converting
                    && !snapshot.synthetic_preview
                    && snapshot.commit.is_none();
                let mut reply = self.reply(
                    session,
                    key.event_seq,
                    snapshot,
                    preceding.to_owned(),
                    privacy,
                    automatic,
                )?;
                if !key.passed_through {
                    live::schedule(&self.settings, session, input, &mut reply);
                }
                if refinable && self.settings.llm && privacy == Privacy::Normal && !session.manual {
                    // Both jobs see the same checked suffix of the committed text.
                    let context = kanade_llm::context_window(preceding);
                    let pending = if !was_converting && self.llm.is_some() {
                        sentence::Pending::prepare(
                            session,
                            context.clone(),
                            self.settings.calculated_dates,
                        )
                    } else {
                        None
                    };
                    self.refine(session, &mut reply, privacy, &context, pending.is_some());
                    if let Some(pending) = pending
                        && let Some(llm) = self.llm.as_deref()
                        && let Some(page) = &mut reply.candidates
                    {
                        // What became of the focused segment's job. One that
                        // was refused says that nothing is scored now. The
                        // segment may also have had nothing to submit, as at
                        // the beginning of a field: ask here as well whether
                        // the model waits for the user, or the service for a
                        // worker that failed. Nothing is searched or scored
                        // for the text then, and the page says why. A
                        // calendar year needs no model and is shown all the
                        // same.
                        let refused = matches!(
                            page.refinement_outcome(),
                            RefinementOutcome::Unavailable | RefinementOutcome::SetupRequired
                        );
                        let unserved = if !pending.needs_model() {
                            None
                        } else if refused {
                            Some(page.refinement_outcome())
                        } else if page.refinement_pending {
                            None
                        } else if llm.setup_required() {
                            Some(RefinementOutcome::SetupRequired)
                        } else if llm.paused() {
                            Some(RefinementOutcome::Unavailable)
                        } else {
                            None
                        };
                        if let Some(outcome) = unserved {
                            page.refinement_outcome = outcome as i32;
                        } else {
                            session.sentence = Some(pending);
                            page.refinement_pending = true;
                        }
                    }
                }
                session.last_request = Some(request.clone());
                session.last_reply = Some(reply.clone());
                Ok(Some(key_response(reply)))
            }
            request::Body::Select(select) => {
                if let Some(reply) = duplicate(session, request, select.event_seq)? {
                    return Ok(Some(key_response(reply)));
                }
                check_revision(session, select.revision.as_ref(), select.event_seq)?;
                if session.pending.is_some() {
                    return Err(Code::Sequence);
                }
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
                if session.privacy == Privacy::Normal
                    && !self.settings.learning_allowed(&session.app)
                {
                    session.privacy = Privacy::Unknown;
                    session.selection_intents.clear();
                    session.frozen = None;
                }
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
                    let choice = session.choices[slot].clone();
                    let snapshot = self.choose(session, &choice, select.submit)?;
                    candidates::remember_selection(session, &choice);
                    session.selected_choice = slot;
                    snapshot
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
                let reply = self.reply(
                    session,
                    select.event_seq,
                    snapshot,
                    session.preceding.clone(),
                    session.privacy,
                    false,
                )?;
                session.last_request = Some(request.clone());
                session.last_reply = Some(reply.clone());
                Ok(Some(key_response(reply)))
            }
            request::Body::Ack(ack) => {
                if ack.event_seq == session.last_seq && session.pending.is_none() {
                    return if ack.revision == Some(session.revision) {
                        Ok(None)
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
                    self.next_receipt =
                        self.next_receipt.checked_add(1).ok_or(Code::Unavailable)?;
                    let receipt = self.next_receipt;
                    let now = self.started.elapsed().as_millis() as u64;
                    let allowed = self.settings.learning
                        && pending.privacy == Privacy::Normal
                        && self.settings.learning_allowed(&session.app);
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
                        Some(VisibleCommit {
                            receipt,
                            value: commit.value.clone(),
                            anchor: pending.preceding,
                            remaining: utf16_len(&commit.value),
                            deleting: false,
                            history_reading: (commit.synthetic
                                && self.input.suggestions.history
                                && self.settings.use_history_suggest)
                                .then_some(commit.reading.clone()),
                        })
                    } else {
                        None
                    };
                }
                self.start_sentence(session);
                Ok(None)
            }
            request::Body::Reset(reset) => {
                if reset.context <= session.revision.context {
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
                session.revision.context = reset.context;
                session.revision.composition = 0;
                session.last_seq = 0;
                session.last_request = None;
                session.last_reply = None;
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
                Ok(Some(Response {
                    body: Some(response::Body::Ack(true)),
                }))
            }
            request::Body::Restore(restore) => {
                if session.version < RESTORE_VERSION
                    || (session.version < RESTORE_CURSOR_VERSION && restore.cursor_utf16.is_some())
                {
                    return Err(Code::Invalid);
                }
                if let Some(reply) = duplicate(session, request, restore.event_seq)? {
                    return Ok(Some(key_response(reply)));
                }
                check_revision(session, restore.revision.as_ref(), restore.event_seq)?;
                // Only the first event of a connection may adopt a reading:
                // the session has no composition, edit or history to disturb.
                if session.last_seq != 0
                    || session.pending.is_some()
                    || !session.snapshot.preedit.segments.is_empty()
                {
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
                let mut privacy = Privacy::try_from(context.privacy).map_err(|_| Code::Privacy)?;
                if privacy == Privacy::Normal && !self.settings.learning_allowed(&context.app) {
                    privacy = Privacy::Unknown;
                }
                if privacy == Privacy::Password {
                    return Err(Code::Privacy);
                }
                self.last_activity = Instant::now();
                // As for a key: learning is switched off before any text of a
                // private or unknown context reaches the worker.
                self.backend
                    .set_privacy(privacy)
                    .map_err(|_| Code::Unavailable)?;
                session.privacy = privacy;
                session.app.clone_from(&context.app);
                let preceding = if privacy == Privacy::Normal {
                    context.preceding_text.as_str()
                } else {
                    ""
                };
                session.preceding = preceding.to_owned();
                session.literal_spelling = None;
                let cursor = restore
                    .cursor_utf16
                    .unwrap_or_else(|| utf16_len(&restore.reading));
                let mut snapshot =
                    match self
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
                let reply = self.reply(
                    session,
                    restore.event_seq,
                    snapshot,
                    preceding.to_owned(),
                    privacy,
                    false,
                )?;
                session.last_request = Some(request.clone());
                session.last_reply = Some(reply.clone());
                Ok(Some(key_response(reply)))
            }
            request::Body::Poll(poll) => {
                if let Some(seq) = poll.preview_event_seq
                    && session.last_request.as_ref() == Some(request)
                    && let Some(reply) = duplicate(session, request, seq)?
                {
                    return Ok(Some(key_response(reply)));
                }
                if let Some(seq) = poll.preview_event_seq
                    && poll.revision == Some(session.revision)
                    && poll.candidate_revision == session.candidate_revision
                    && session.pending.is_none()
                    && session.live.due(Instant::now())
                {
                    check_revision(session, poll.revision.as_ref(), seq)?;
                    return self.preview_live(session, request, seq);
                }
                if session.sentence.is_none() || poll.preview_event_seq.is_none() {
                    return self.poll(session, poll);
                }
                let result = self.poll_sentence(session, poll)?;
                // Modern clients also get the normal candidate ordering when the
                // whole-reading comparison has no confident correction.
                if session.refinement.is_some()
                    && session.sentence.is_none()
                    && matches!(
                        result.as_ref().and_then(|r| r.body.as_ref()),
                        Some(response::Body::Candidates(_))
                    )
                {
                    return self.poll(session, poll);
                }
                if let Some(response::Body::Candidates(update)) =
                    result.as_ref().and_then(|r| r.body.as_ref())
                    && !update.pending
                    && update.revision == poll.revision
                    && poll.revision == Some(session.revision)
                    && let Some(page) = session
                        .last_reply
                        .as_mut()
                        .and_then(|r| r.candidates.as_mut())
                    && page.candidate_revision == poll.candidate_revision
                {
                    page.refinement_pending = false;
                    page.refinement_outcome = update.refinement_outcome;
                }
                Ok(result)
            }
            _ => Err(Code::Invalid),
        }
    }
    fn observe_deletion(
        &self,
        session: &mut Session,
        key: &Key,
        preceding: &str,
        privacy: Privacy,
    ) {
        if privacy != Privacy::Normal {
            session.detector.cancel();
            session.visible = None;
            return;
        }
        let Some(visible) = session.visible.as_mut() else {
            return;
        };
        let backspace = key.special == SpecialKey::Backspace as i32;
        if visible.deleting || backspace {
            // The first Backspace must still be at the acknowledged commit.
            // Subsequent observations may keep or shorten it, never extend it.
            let Some(remaining) = visible
                .remaining_in(preceding)
                .filter(|&n| n == visible.remaining || (visible.deleting && n < visible.remaining))
            else {
                session.detector.cancel();
                session.visible = None;
                return;
            };
            if remaining < visible.remaining {
                session.detector.deletion(
                    session.revision.context,
                    remaining,
                    Evidence::Strong,
                    self.started.elapsed().as_millis() as u64,
                );
                visible.remaining = remaining;
                if let Some(learning) = &self.learning {
                    learning.undo(visible.receipt);
                }
            }
        }
        if backspace {
            visible.deleting = true;
        } else if (key.text.is_empty() && session.snapshot.preedit.segments.is_empty())
            || key.modifiers & (MOD_CONTROL | MOD_ALT | MOD_META) != 0
        {
            session.detector.cancel();
            session.visible = None;
        }
    }
    fn observe_weak_deletion(&self, session: &mut Session, key: &Key, privacy: Privacy) {
        let composing = !session.snapshot.preedit.segments.is_empty();
        if privacy != Privacy::Normal
            || key.modifiers != 0
            || (!composing && key.text.is_empty() && key.special != SpecialKey::Backspace as i32)
        {
            session.detector.cancel();
            session.visible = None;
            return;
        }
        let Some(visible) = session.visible.as_mut() else {
            return;
        };
        if key.special == SpecialKey::Backspace as i32 && !composing {
            if visible.remaining == 0
                || !visible
                    .value
                    .chars()
                    .all(|c| matches!(c,'ぁ'..='ゖ'|'ァ'..='ヶ'|'一'..='龯'))
            {
                session.detector.cancel();
                session.visible = None;
                return;
            }
            visible.remaining -= 1;
            visible.deleting = true;
            let receipt = session.detector.deletion(
                session.revision.context,
                visible.remaining,
                Evidence::Weak,
                self.started.elapsed().as_millis() as u64,
            );
            if let Some(receipt) = receipt
                && let Some(learning) = &self.learning
            {
                learning.undo(receipt);
            }
        }
    }
    fn reply(
        &self,
        session: &mut Session,
        seq: u64,
        snapshot: Snapshot,
        preceding: String,
        privacy: Privacy,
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
                    .filter(|word| commit.words.contains(word))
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
        session.last_seq = seq;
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
            seq,
            revision: session.revision,
            commit: snapshot.commit.clone(),
            privacy,
            preceding,
            automatic,
            selections,
        });
        // Commits belong to this reply/pending ACK, never to the steady state used
        // by later synthetic previews or no-op commands. The retry cache keeps it.
        if !snapshot.synthetic_preview {
            session.preview_base = None;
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
fn check_revision(session: &Session, revision: Option<&Revision>, seq: u64) -> Result<(), Code> {
    if revision != Some(&session.revision) {
        return Err(Code::Stale);
    }
    if seq != session.last_seq.checked_add(1).ok_or(Code::Sequence)? {
        return Err(Code::Sequence);
    }
    Ok(())
}
fn duplicate(session: &Session, request: &Request, seq: u64) -> Result<Option<KeyReply>, Code> {
    if seq != session.last_seq {
        return Ok(None);
    }
    if session.last_request.as_ref() != Some(request) {
        return Err(Code::Sequence);
    }
    Ok(session.last_reply.clone())
}
fn key_response(reply: KeyReply) -> Response {
    Response {
        body: Some(response::Body::Key(reply)),
    }
}
fn validate_key(request: &KeyRequest) -> Result<(), Code> {
    let key = request.key.as_ref().ok_or(Code::Invalid)?;
    let context = request.context.as_ref().ok_or(Code::Invalid)?;
    if key.text.len() > 32
        || key.text.contains('\0')
        || context.preceding_text.len() > MAX_CONTEXT
        || context.app.len() > MAX_APP_BYTES
        || key.modifiers > 15
        || SpecialKey::try_from(key.special).is_err()
        || (key.special != SpecialKey::None as i32 && !key.text.is_empty())
        || (key.special == SpecialKey::None as i32 && key.text.is_empty())
    {
        return Err(Code::Invalid);
    }
    Ok(())
}
