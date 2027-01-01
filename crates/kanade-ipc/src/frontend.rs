use crate::{
    diagnostics::{Event, record},
    *,
};
use std::io;

/// Native code applies edits and reports whether the document accepted them.
pub trait Document {
    fn apply(&mut self, reply: &KeyReply) -> bool;
    fn finish_reading(&mut self, reading: &str) -> bool;
    /// Removes the displayed composition without inserting text.
    fn cancel(&mut self) -> bool {
        self.apply(&KeyReply {
            preedit: Some(Preedit::default()),
            ..Default::default()
        })
    }
}

/// Distinguishes a document edit from a page the native UI still needs to show.
#[derive(Debug, PartialEq)]
pub enum PreviewPoll {
    /// Document::apply already handled the page (or closed it for live conversion).
    Applied,
    Candidates(CandidatePage),
    Pending,
    /// The request was ineligible or its response belonged to another revision.
    Ignored,
}

impl PreviewPoll {
    /// A final timer tick may expire a pending evaluation, never an applied edit.
    pub fn page_to_show(self, current: &CandidatePage, expired: bool) -> Option<CandidatePage> {
        match self {
            Self::Candidates(page) => Some(page),
            Self::Pending if expired && current.refinement_pending => {
                let mut finished = current.clone();
                finished.mark_refinement_timeout();
                Some(finished)
            }
            Self::Applied | Self::Ignored | Self::Pending => None,
        }
    }
}

pub trait Transport {
    fn exchange(&mut self, request: &Request) -> io::Result<Response>;
    fn notify(&mut self, request: &Request) -> io::Result<()>;
    /// False once the peer is known to have closed. Sends nothing.
    fn is_open(&mut self) -> bool {
        true
    }
}

/// Call when the layout applied Caps Lock. Mozc treats an uppercase letter
/// as a request for Latin input, so only Shift should determine romaji case.
pub fn ignore_caps_lock(text: &mut str, modifiers: u32) {
    if text.len() == 1 {
        match modifiers {
            0 => text.make_ascii_lowercase(),
            MOD_SHIFT => text.make_ascii_uppercase(),
            _ => {}
        }
    }
}

/// Canonical commands for the pinned MS-IME keymap, shared by both frontends.
pub fn function_key(number: u32, modifiers: u32) -> Option<Key> {
    if modifiers != 0 {
        return None;
    }
    let text = match number {
        6 => "u",
        7 => "i",
        8 => "o",
        9 => "p",
        10 => "t",
        _ => return None,
    };
    Some(Key {
        text: text.into(),
        modifiers: MOD_CONTROL,
        ..Default::default()
    })
}

pub fn is_conversion_control(key: &Key) -> bool {
    key.modifiers == MOD_CONTROL
        && key.special == SpecialKey::None as i32
        && matches!(key.text.as_str(), "u" | "i" | "o" | "p" | "t")
}
/// A printable key that an idle conversion session can own.
pub fn starts_composition(key: &Key) -> bool {
    key.modifiers & (MOD_CONTROL | MOD_ALT | MOD_META) == 0
        && !key.text.is_empty()
        && key.text.bytes().all(|c| c.is_ascii_graphic())
}

/// The Space key without any modifier. With nothing composed its owner is a
/// setting: see `KeyPolicySummary::idle_space`.
pub fn is_plain_space(key: &Key) -> bool {
    key.special == SpecialKey::Space as i32 && key.modifiers == 0 && key.text.is_empty()
}

/// A physical keypad digit or operator, including a chord the host owns.
pub fn is_keypad(key: &Key) -> bool {
    matches!(
        key.keypad(),
        KeypadFallback::AsText | KeypadFallback::ToApplication
    )
}

/// The printable keys for which the pinned worker has a keypad key code.
pub fn is_keypad_character(key: &Key) -> bool {
    is_keypad(key)
        && key.special == SpecialKey::None as i32
        && matches!(
            key.text.as_bytes(),
            [b'0'..=b'9' | b'.' | b',' | b'+' | b'-' | b'*' | b'/' | b'=']
        )
}

/// Matches the pinned keymap's explicit history-removal command, not text deletion.
pub fn is_history_delete(key: &Key) -> bool {
    key.text.is_empty() && key.special == SpecialKey::Delete as i32 && key.modifiers == MOD_CONTROL
}
#[cfg(unix)]
impl Transport for crate::unix::DeadlineStream {
    fn exchange(&mut self, request: &Request) -> io::Result<Response> {
        self.begin(KEY_TIMEOUT);
        send(self, request)?;
        receive(self)
    }
    fn notify(&mut self, request: &Request) -> io::Result<()> {
        self.begin(KEY_TIMEOUT);
        send(self, request)
    }
    fn is_open(&mut self) -> bool {
        self.peer_open()
    }
}
/// Restore attempts that may fail in transport before the hold stops trying.
const RESTORE_ATTEMPTS: u8 = 3;

/// One frontend composition and its engine session.
///
/// When the session is lost while a composition is displayed, the client
/// *holds* it: the document keeps its marked text and the client keeps the
/// last reading the document acknowledged. A hold never ends by itself. No
/// timeout, retry limit or age inserts text. It ends when
/// - a new session accepts the reading again (`reattach`, then the next key),
/// - the user presses Enter, which inserts the reading,
/// - the user presses Escape, which removes the composition, or
/// - the native side reports the end of the focus, source or document
///   (`finish`), which inserts the reading.
///
/// For a refused preview, the host can verify the previous spelling and keep
/// it for Enter or focus loss. A restore still uses the acknowledged reading.
/// The key whose exchange failed is never sent again.
pub struct Client<T> {
    learning_apps: Vec<String>,
    learning_policy: Option<LearningPolicy>,
    transport: Option<T>,
    version: u32,
    revision: Revision,
    event_seq: u64,
    applied_seq: u64,
    last_reading: String,
    preview: PreviewRecovery,
    // Only a caret in unconverted text has an offset in the reading.
    last_cursor_utf16: Option<u32>,
    /// What the last key said of its field.
    last_privacy: Privacy,
    policy: KeyPolicySummary,
    // A peer advertising an initial key policy can resolve the current
    // idle-space setting itself when the host delivers a key in one call.
    resolves_idle_space: bool,
    #[cfg(windows)]
    space_event: Option<crate::windows::SpaceReader>,
    blocked: bool,
    held: bool,
    /// The hold cannot be restored; only an explicit action ends it.
    stranded: bool,
    restore_failures: u8,
}
enum PreviewRecovery {
    None,
    Rejected,
    Held(String),
}
enum Held {
    /// A new session has the reading; process the key normally.
    Restored,
    /// The key ended or kept the hold and must not reach the application.
    Used,
    /// A chord the composition does not own; the application handles it.
    Passed,
}
fn handshake<T: Transport>(transport: &mut T) -> io::Result<Welcome> {
    let response = transport.exchange(&Request {
        body: Some(request::Body::Hello(Hello::for_input())),
    })?;
    let Some(response::Body::Welcome(welcome)) = response.body else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    if !(OLDEST_VERSION..=CURRENT_VERSION).contains(&welcome.version) || welcome.connection == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(welcome)
}

/// What a welcome says about a Space typed while nothing is composed. An
/// engine from before the field says nothing, and the key then passes to the
/// application as it always did.
fn idle_space(welcome: &Welcome) -> bool {
    welcome.key_policy.is_some_and(|policy| policy.idle_space)
}

impl KeyPolicySummary {
    /// Whether the current conversion state owns the translated key.
    pub fn would_consume(&self, key: &Key) -> bool {
        if !self.enabled {
            return false;
        }
        if is_keypad(key) {
            return is_keypad_character(key)
                && match self.keypad_policy() {
                    KeypadPolicy::Unsupported | KeypadPolicy::PlatformDefault => {
                        // Older IMK frontends handled keypad text, including
                        // a printable character produced with Shift.
                        key.keypad() == KeypadFallback::AsText && starts_composition(key)
                    }
                    KeypadPolicy::Compose => key.modifiers == 0,
                    KeypadPolicy::Direct => key.modifiers == 0 && self.composing,
                };
        }
        // Command+Space and Win+Space switch input sources or open a system
        // search. The worker cannot be told of the modifier and would take
        // the key for a plain Space, so the chord is never the input method's.
        if key.special == SpecialKey::Space as i32 && key.modifiers & MOD_META != 0 {
            return false;
        }
        if key.modifiers & (MOD_CONTROL | MOD_ALT | MOD_META) != 0 {
            return self.composing
                && (key.special != SpecialKey::None as i32 || is_conversion_control(key));
        }
        // With nothing composed a plain Space is the input method's only
        // while the settings make it a fullwidth space. A halfwidth one, and
        // every modified one, is typed by the application. This is not a key
        // that starts a composition: while the engine is away it passes.
        self.composing || starts_composition(key) || (self.idle_space && is_plain_space(key))
    }
}

impl<T: Transport> Client<T> {
    pub fn connect(mut transport: T) -> io::Result<Self> {
        let welcome = handshake(&mut transport)?;
        let idle_space = idle_space(&welcome);
        let keypad_policy = welcome.key_policy.unwrap_or_default().keypad_policy;
        Ok(Self {
            resolves_idle_space: welcome.key_policy.is_some(),
            #[cfg(windows)]
            space_event: crate::windows::SpaceReader::open(welcome.space_event),
            learning_apps: welcome.learning_apps,
            learning_policy: welcome.learning_policy,
            transport: Some(transport),
            version: welcome.version,
            revision: Revision {
                connection: welcome.connection,
                context: 1,
                composition: 0,
            },
            event_seq: 0,
            applied_seq: 0,
            last_reading: String::new(),
            preview: PreviewRecovery::None,
            last_cursor_utf16: None,
            last_privacy: Privacy::Unknown,
            policy: KeyPolicySummary {
                enabled: true,
                idle_space,
                keypad_policy,
                ..Default::default()
            },
            blocked: false,
            held: false,
            stranded: false,
            restore_failures: 0,
        })
    }
    /// Whether the native side should open a connection and call `reattach`.
    /// Also notices a connection the engine closed while nothing was being
    /// sent, so the next key goes to a new session instead of failing.
    pub fn needs_transport(&mut self) -> bool {
        if self.transport.as_mut().is_some_and(|t| !t.is_open()) {
            record(Event::ConnectionClosedWhileIdle);
            self.detach();
        }
        !self.blocked && self.transport.is_none() && !(self.held && self.stranded)
    }
    /// Adopts a new connection in place of a lost one. Sequence numbers start
    /// again; a held composition stays held until the next key restores it.
    pub fn reattach(&mut self, mut transport: T) -> io::Result<()> {
        if self.blocked || self.transport.is_some() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let welcome = handshake(&mut transport)?;
        // The settings may have changed while this client was not connected.
        // A held composition keeps the rest of its policy until it is restored.
        self.policy.idle_space = idle_space(&welcome);
        self.policy.keypad_policy = welcome.key_policy.unwrap_or_default().keypad_policy;
        self.resolves_idle_space = welcome.key_policy.is_some();
        #[cfg(windows)]
        {
            self.space_event = crate::windows::SpaceReader::open(welcome.space_event);
        }
        self.learning_apps = welcome.learning_apps;
        self.learning_policy = welcome.learning_policy;
        self.transport = Some(transport);
        self.version = welcome.version;
        self.revision = Revision {
            connection: welcome.connection,
            context: 1,
            composition: 0,
        };
        self.event_seq = 0;
        self.applied_seq = 0;
        record(Event::Reconnected);
        Ok(())
    }
    /// TSF OnTestKeyDown must only consult this local summary.
    pub fn would_consume(&self, key: &Key, privacy: Privacy) -> bool {
        privacy != Privacy::Password && self.policy_for(is_plain_space(key)).would_consume(key)
    }
    /// Local ownership while a native callback has the client checked out.
    pub fn key_policy(&self) -> KeyPolicySummary {
        self.policy_for(true)
    }
    fn policy_for(&self, _refresh_space: bool) -> KeyPolicySummary {
        if self.blocked || (self.transport.is_none() && !self.held) {
            KeyPolicySummary::default()
        } else {
            #[cfg(windows)]
            if _refresh_space
                && !self.policy.composing
                && self.transport.is_some()
                && let Some(idle_space) = self
                    .space_event
                    .as_ref()
                    .and_then(|event| event.fullwidth())
            {
                return KeyPolicySummary {
                    idle_space,
                    ..self.policy
                };
            }
            self.policy
        }
    }
    /// What a field of `app` is to this engine, unless the field is stricter.
    /// On Windows a frontend runs inside the application, whose program can
    /// have another path besides the one it was started with. An exclusion of
    /// either holds.
    pub fn privacy_for_app(&self, app: &str) -> Privacy {
        let allowed = if let Some(policy) = &self.learning_policy {
            #[cfg(windows)]
            let excluded = !policy.excluded_apps.is_empty()
                && learning_app_excluded(crate::windows::own_program(), &policy.excluded_apps);
            #[cfg(not(windows))]
            let excluded = false;
            policy.enabled && !excluded && learning_app_allowed(app, &policy.excluded_apps)
        } else {
            // Older engines still publish an allowlist. An absent new policy
            // must never make their scope broader.
            learning_app_allowed(app, &[])
                && self.learning_apps.iter().any(|allowed| allowed == app)
        };
        if allowed {
            Privacy::Normal
        } else {
            Privacy::Unknown
        }
    }
    pub fn key(
        &mut self,
        key: Key,
        context: Context,
        passed_through: bool,
        document: &mut impl Document,
    ) -> bool {
        self.key_result(key, context, passed_through, document)
            .unwrap_or(self.held || self.blocked)
    }
    /// Decides who owns a key and delivers it, for a frontend whose host asks
    /// once per key whether the input method took it.
    ///
    /// The engine applies its current width to a plain Space in the same
    /// exchange. Its setting can have changed since the welcome or last
    /// reply. An older engine always observes an idle Space as passed.
    pub fn deliver(&mut self, key: Key, context: Context, document: &mut impl Document) -> bool {
        self.deliver_result(key, context, document)
            .unwrap_or(self.held || self.blocked)
    }
    /// Preserves the missing-reply result for native hosts that manage outages.
    pub fn deliver_result(
        &mut self,
        key: Key,
        context: Context,
        document: &mut impl Document,
    ) -> Option<bool> {
        let privacy = Privacy::try_from(context.privacy).unwrap_or(Privacy::Unknown);
        let route_space = self.resolves_idle_space && self.policy.enabled && is_plain_space(&key);
        // A supporting engine resolves the applied setting in the key exchange,
        // including the first key after settings change on an idle connection.
        let route_keypad = self.policy.enabled
            && self.policy.keypad_policy() != KeypadPolicy::Unsupported
            && (key.modifiers == 0
                || (key.keypad() == KeypadFallback::AsText && key.modifiers == MOD_SHIFT))
            && is_keypad_character(&key);
        let passed = !(route_space || route_keypad || self.would_consume(&key, privacy));
        self.key_result(key, context, passed, document)
    }
    /// None when the key did not get a valid reply. An applied reply still
    /// has its own result if the subsequent acknowledgement could not be sent.
    pub fn key_result(
        &mut self,
        key: Key,
        context: Context,
        passed_through: bool,
        document: &mut impl Document,
    ) -> Option<bool> {
        if context.privacy == Privacy::Password as i32 {
            self.transport = None;
            self.last_reading.clear();
            self.preview = PreviewRecovery::None;
            self.last_cursor_utf16 = None;
            self.policy = KeyPolicySummary::default();
            self.blocked = false;
            self.held = false;
            self.stranded = false;
            return Some(false);
        }
        if self.blocked {
            return Some(true);
        }
        // An old engine rejects unknown enum values, even as pass-through
        // observations. Keep a marked reading in place without using a
        // sequence number or restoring it on an unsupported key.
        if self.version < CONVERSION_KEYS_VERSION && key.special().is_conversion_key() {
            return Some(!passed_through && self.policy.composing);
        }
        // Restore and the key that follows it must use the same identity.
        // A path prefix could identify a different application.
        let context = if context.app.len() > MAX_APP_BYTES {
            Context::default()
        } else {
            context
        };
        self.last_privacy = context.privacy();
        if self.held {
            match self.resume(&key, &context, passed_through, document) {
                Held::Restored => {}
                Held::Used => return Some(true),
                Held::Passed => return Some(false),
            }
        }
        let Some(seq) = self.event_seq.checked_add(1) else {
            self.recover();
            return None;
        };
        self.event_seq = seq;
        let request = Request {
            body: Some(request::Body::Key(KeyRequest {
                revision: Some(self.revision),
                event_seq: seq,
                key: Some(key),
                context: Some(context),
                passed_through,
            })),
        };
        self.request(request, seq, document)
    }
    pub fn is_connected(&self) -> bool {
        self.transport.is_some()
    }
    /// The document rejected an edit. A frontend that has ended the native
    /// composition can drop this client and start the next key in a new session.
    pub fn edit_rejected(&self) -> bool {
        self.blocked
    }
    /// A composition is displayed without an engine session.
    pub fn is_held(&self) -> bool {
        self.held
    }
    /// Refresh candidate ordering only. This never applies a document edit,
    /// advances the key sequence, or acknowledges a commit.
    pub fn poll_candidates(
        &mut self,
        current: &CandidatePage,
    ) -> io::Result<Option<CandidatePage>> {
        self.poll(current, None)
            .map(|result| result.page_to_show(current, false))
    }
    /// A focused native editor may accept a revision-bound provisional spelling.
    pub fn poll_with_preview(
        &mut self,
        current: &CandidatePage,
        document: &mut impl Document,
    ) -> io::Result<PreviewPoll> {
        self.poll(current, Some(document))
    }
    fn poll(
        &mut self,
        current: &CandidatePage,
        document: Option<&mut dyn Document>,
    ) -> io::Result<PreviewPoll> {
        let live = current.live_delay_ms != 0;
        let allowed = if live {
            self.version >= LIVE_VERSION
                && document.is_some()
                && !current.suggestion_selected
                && !current.refinement_pending
        } else {
            !current.suggestion && current.refinement_pending
        };
        if !allowed || self.blocked || !self.policy.composing || self.transport.is_none() {
            return Ok(PreviewPoll::Ignored);
        }
        let preview_event_seq = document
            .as_ref()
            .and_then(|_| self.event_seq.checked_add(1));
        let request = Request {
            body: Some(request::Body::Poll(CandidatePoll {
                preview_event_seq,
                revision: Some(self.revision),
                candidate_revision: current.candidate_revision,
            })),
        };
        let result = self.transport.as_mut().unwrap().exchange(&request);
        let result = match result {
            Ok(Response {
                body: Some(response::Body::Key(reply)),
            }) if preview_event_seq == Some(reply.event_seq)
                && self.matches(&reply, reply.event_seq)
                && reply.commit.is_none()
                && reply
                    .preedit
                    .as_ref()
                    .is_some_and(|p| reading(p) == self.last_reading)
                && reply.revision.is_some_and(|r| {
                    Some(r.composition) == self.revision.composition.checked_add(1)
                })
                && valid_preview(&reply, current, self.version) =>
            {
                self.event_seq = reply.event_seq;
                if !document.is_some_and(|doc| self.accept(&reply, reply.event_seq, doc)) {
                    self.preview = PreviewRecovery::Rejected;
                    Err(io::ErrorKind::InvalidData.into())
                } else if !self.is_connected() || self.is_held() {
                    // The document may have shown the page before its ACK failed.
                    // Both frontends hide those handles on a polling error.
                    Err(io::ErrorKind::NotConnected.into())
                } else {
                    Ok(PreviewPoll::Applied)
                }
            }
            Ok(Response {
                body: Some(response::Body::Candidates(update)),
            }) => {
                if update.revision != Some(self.revision) {
                    return Ok(PreviewPoll::Ignored);
                }
                match update.candidates {
                    Some(page)
                        if !live
                            && !update.pending
                            && valid_refinement(&page, current, self.revision.connection) =>
                    {
                        Ok(PreviewPoll::Candidates(page))
                    }
                    Some(_) => Err(io::ErrorKind::InvalidData.into()),
                    None if update.pending => Ok(PreviewPoll::Pending),
                    None => {
                        let mut finished = current.clone();
                        finished.live_delay_ms = 0;
                        finished.refinement_pending = false;
                        finished.refinement_outcome = update.refinement_outcome;
                        Ok(PreviewPoll::Candidates(finished))
                    }
                }
            }
            Ok(_) => Err(io::ErrorKind::InvalidData.into()),
            Err(error) => Err(error),
        };
        if result.is_err() && !self.blocked {
            // A timeout can leave a partial frame. Never reuse an uncertain
            // transport; the displayed composition is held for the next key.
            self.detach();
        }
        result
    }
    /// Call only after verifying that the same mark still shows the previous
    /// spelling. The negative ACK has already retired the session and handles.
    pub fn hold_rejected_preview(&mut self, surface: String) {
        if self.blocked
            && matches!(self.preview, PreviewRecovery::Rejected)
            && !self.last_reading.is_empty()
            && !surface.is_empty()
            && surface.len() <= MAX_PREEDIT
        {
            self.preview = PreviewRecovery::Held(surface);
            self.blocked = false;
            self.detach();
        }
    }
    /// Commit visible composition before a native input-source change.
    /// An uncertain document edit must keep the current source and block retries.
    pub fn commit_for_source_change(
        &mut self,
        context: Context,
        document: &mut impl Document,
    ) -> bool {
        if context.privacy == Privacy::Password as i32 {
            self.key(Key::default(), context, true, document);
            return true;
        }
        if self.blocked {
            return false;
        }
        if self.last_reading.is_empty() && !self.policy.composing {
            return true;
        }
        self.key(
            Key {
                special: SpecialKey::Enter as i32,
                ..Default::default()
            },
            context,
            false,
            document,
        );
        // Enter can accept a prefix suggestion and leave a new marked suffix.
        // Finish only the acknowledged remainder, also covering a lost session.
        // A rejected edit is uncertain and must never be followed by another write.
        if !self.blocked && !self.last_reading.is_empty() {
            self.finish(document);
        }
        !self.blocked && self.last_reading.is_empty() && !self.policy.composing
    }
    /// Whether a displayed candidate may be chosen while the field has
    /// `privacy`, which may have changed since the last key. A suggestion is
    /// for an ordinary field only. An engine from before version 7 takes every
    /// choice for one made in the field of the last key, and would learn it.
    pub fn may_select(&self, suggestion: bool, privacy: Privacy) -> bool {
        match privacy {
            Privacy::Normal => true,
            Privacy::Unknown | Privacy::Private => {
                !suggestion
                    && (self.version >= SELECT_PRIVACY_VERSION
                        || self.last_privacy != Privacy::Normal)
            }
            Privacy::Password => false,
        }
    }
    /// Chooses a displayed candidate. `privacy` is that of the field now.
    pub fn select(
        &mut self,
        handle: CandidateHandle,
        privacy: Privacy,
        document: &mut impl Document,
    ) -> bool {
        if self.blocked || self.held {
            return true;
        }
        if !self.may_select(false, privacy) {
            return false;
        }
        let Some(seq) = self.event_seq.checked_add(1) else {
            return self.recover();
        };
        self.event_seq = seq;
        let request = Request {
            body: Some(request::Body::Select(SelectRequest {
                revision: Some(self.revision),
                event_seq: seq,
                handle: Some(handle),
                submit: true,
                privacy: privacy as i32,
            })),
        };
        self.request(request, seq, document)
            .unwrap_or(self.held || self.blocked)
    }
    fn matches(&self, reply: &KeyReply, seq: u64) -> bool {
        bounded_reply(reply)
            && reply.event_seq == seq
            && reply.revision.as_ref().is_some_and(|r| {
                r.connection == self.revision.connection
                    && r.context == self.revision.context
                    && r.composition >= self.revision.composition
            })
    }
    /// Applies a reply to the document and acknowledges the result.
    fn accept(
        &mut self,
        reply: &KeyReply,
        seq: u64,
        document: &mut (impl Document + ?Sized),
    ) -> bool {
        let applied = document.apply(reply);
        self.applied_seq = seq;
        if let Some(revision) = reply.revision {
            self.revision = revision;
        }
        let ack = Request {
            body: Some(request::Body::Ack(Ack {
                revision: Some(self.revision),
                event_seq: seq,
                applied,
            })),
        };
        if applied {
            self.last_reading = reply.preedit.as_ref().map(reading).unwrap_or_default();
            self.preview = PreviewRecovery::None;
            self.last_cursor_utf16 = reply.preedit.as_ref().and_then(Preedit::reading_cursor);
            self.policy = reply.key_policy.unwrap_or_default();
        }
        if self
            .transport
            .as_mut()
            .is_none_or(|t| t.notify(&ack).is_err())
            || !applied
        {
            if applied {
                // The edit is in the document but the engine never learned
                // so. Its session ends; what is displayed is held.
                self.detach();
            } else {
                self.transport = None;
                self.held = false;
                self.blocked = true;
                record(Event::DocumentRejectedEdit);
            }
        }
        applied
    }
    fn request(
        &mut self,
        request: Request,
        seq: u64,
        document: &mut impl Document,
    ) -> Option<bool> {
        let response = self
            .transport
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))
            .and_then(|t| t.exchange(&request));
        match response {
            Ok(Response {
                body: Some(response::Body::Key(reply)),
            }) if self.matches(&reply, seq) => {
                if seq <= self.applied_seq {
                    return Some(reply.consumed);
                }
                let applied = self.accept(&reply, seq, document);
                Some(reply.consumed || !applied)
            }
            other => {
                record(match &other {
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                        Event::ExchangeTimedOut
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotConnected => {
                        Event::ConnectFailed
                    }
                    Err(_) => Event::ExchangeFailed,
                    Ok(Response {
                        body: Some(response::Body::Failure(failure)),
                    }) => match failure::Code::try_from(failure.code) {
                        Ok(failure::Code::Stale) => Event::EngineReportedStale,
                        Ok(failure::Code::Unavailable) => Event::EngineReportedUnavailable,
                        _ => Event::EngineRejectedRequest,
                    },
                    Ok(_) => Event::UnexpectedReply,
                });
                self.recover();
                None
            }
        }
    }
    /// Kept for frontends that replace the client instead of reattaching.
    pub fn can_reconnect(&self) -> bool {
        !self.blocked && self.last_reading.is_empty() && self.transport.is_none()
    }
    /// Whether an idle, disconnected client still allows conversion starters.
    pub fn can_start_offline(&self) -> bool {
        self.can_reconnect() && self.policy.enabled && !self.held
    }
    /// The focus, input source or document is going away: end the composition
    /// by inserting the last acknowledged reading. Returns whether the
    /// document is blocked by a rejected edit.
    pub fn finish(&mut self, document: &mut impl Document) -> bool {
        if self.blocked {
            return true;
        }
        self.transport = None;
        if self.last_reading.is_empty() {
            self.held = false;
            self.stranded = false;
            return false;
        }
        let displayed = match &self.preview {
            PreviewRecovery::Held(surface) => surface,
            _ => &self.last_reading,
        };
        if document.finish_reading(displayed) {
            record(if self.held {
                Event::HeldReadingFinished
            } else {
                Event::ReadingFinishedByRequest
            });
            self.release();
            false
        } else {
            self.blocked = true;
            record(Event::DocumentRejectedEdit);
            true
        }
    }
    fn release(&mut self) {
        self.last_reading.clear();
        self.preview = PreviewRecovery::None;
        self.last_cursor_utf16 = None;
        self.policy.composing = false;
        self.held = false;
        self.stranded = false;
        self.restore_failures = 0;
    }
    /// Drops the session. A displayed composition becomes a hold.
    fn detach(&mut self) {
        self.transport = None;
        if !self.last_reading.is_empty() && !self.held {
            self.held = true;
            self.stranded = false;
            self.restore_failures = 0;
            record(Event::CompositionHeld);
        }
    }
    /// An exchange failed or returned something else than its reply. The key
    /// is not sent again. With a composition displayed it is used up and the
    /// composition is held; otherwise the application receives the key.
    fn recover(&mut self) -> bool {
        if self.blocked {
            return true;
        }
        self.detach();
        self.held
    }
    fn resume(
        &mut self,
        key: &Key,
        context: &Context,
        passed_through: bool,
        document: &mut impl Document,
    ) -> Held {
        if key.modifiers == 0 && key.text.is_empty() {
            if key.special == SpecialKey::Enter as i32 {
                self.finish(document);
                return Held::Used;
            }
            if key.special == SpecialKey::Escape as i32 {
                if document.cancel() {
                    self.release();
                } else {
                    self.transport = None;
                    self.blocked = true;
                    record(Event::DocumentRejectedEdit);
                }
                return Held::Used;
            }
        }
        if passed_through {
            return Held::Passed;
        }
        if self.stranded || self.transport.is_none() {
            return Held::Used;
        }
        let Some(seq) = self.event_seq.checked_add(1) else {
            self.strand();
            return Held::Used;
        };
        let end = utf16_len(&self.last_reading);
        let cursor = self.last_cursor_utf16.unwrap_or(end);
        if self.version < RESTORE_VERSION
            || (self.version < RESTORE_CURSOR_VERSION && cursor != end)
            || utf16_to_scalar(&self.last_reading, cursor).is_none()
        {
            // A legacy restore always puts the caret at the end. Never send
            // the next edit there if the document accepted another position.
            self.stranded = true;
            record(Event::RestoreFailed);
            return Held::Used;
        }
        let request = Request {
            body: Some(request::Body::Restore(RestoreRequest {
                revision: Some(self.revision),
                event_seq: seq,
                reading: self.last_reading.clone(),
                context: Some(context.clone()),
                cursor_utf16: if self.version >= RESTORE_CURSOR_VERSION {
                    self.last_cursor_utf16
                } else {
                    None
                },
            })),
        };
        self.event_seq = seq;
        let response = self.transport.as_mut().map(|t| t.exchange(&request));
        match response {
            Some(Ok(Response {
                body: Some(response::Body::Key(reply)),
            })) if self.matches(&reply, seq)
                && reply.commit.is_none()
                && reply.candidates.is_none()
                && reply
                    .preedit
                    .as_ref()
                    .is_some_and(|preedit| preedit.matches_reading(&self.last_reading, cursor)) =>
            {
                if !self.accept(&reply, seq, document) {
                    return Held::Used;
                }
                // A lost ACK is a failed attempt on the same hold.
                if !self.is_connected() {
                    return self.retry_later();
                }
                self.held = false;
                self.restore_failures = 0;
                record(Event::CompositionRestored);
                Held::Restored
            }
            // The exchange may only have been slow; a later key tries again.
            Some(Err(_)) => self.retry_later(),
            Some(Ok(Response {
                body: Some(response::Body::Failure(failure)),
            })) if [
                failure::Code::Stale as i32,
                failure::Code::Unavailable as i32,
            ]
            .contains(&failure.code) =>
            {
                self.retry_later()
            }
            // The engine refused this reading, or answered with another
            // composition. Asking again cannot help, and nothing is applied.
            _ => {
                self.strand();
                Held::Used
            }
        }
    }
    fn retry_later(&mut self) -> Held {
        self.transport = None;
        self.restore_failures += 1;
        if self.restore_failures >= RESTORE_ATTEMPTS {
            self.strand();
        } else {
            record(Event::RestoreFailed);
        }
        Held::Used
    }
    fn strand(&mut self) {
        self.transport = None;
        self.stranded = true;
        record(Event::RestoreFailed);
    }
}
impl<T> Drop for Client<T> {
    fn drop(&mut self) {
        self.last_reading.clear();
    }
}

fn bounded_reply(reply: &KeyReply) -> bool {
    if reply.preedit.as_ref().is_some_and(|p| {
        p.segments.len() > 256 || surface(p).len() > MAX_PREEDIT || reading(p).len() > MAX_PREEDIT
    }) || reply.commit.as_ref().is_some_and(|c| {
        c.value.len() > MAX_PREEDIT || c.reading.len() > MAX_PREEDIT || c.words.len() > 256
    }) {
        return false;
    }
    reply.candidates.as_ref().is_none_or(|page| {
        page.items.len() <= PAGE_SIZE
            && page.total <= 4096
            && page.items.iter().all(|c| {
                c.value.len() <= MAX_PREEDIT
                    && c.reading.len() <= MAX_PREEDIT
                    && c.annotation.len() <= 512
            })
    })
}

/// Both live edits retire suggestions and leave the caret at the end.
fn valid_preview(reply: &KeyReply, current: &CandidatePage, version: u32) -> bool {
    if current.live_delay_ms == 0 && !current.items.is_empty() {
        return reply.candidates.as_ref().is_some_and(|p| {
            !p.suggestion
                && p.poll_interval_ms().is_none()
                && p.candidate_revision > current.candidate_revision
        });
    }
    // Only the first live edit can arm another timer. It has no rows or handles.
    let valid_page = match &reply.candidates {
        None => current.live_delay_ms != 0 || version >= LIVE_REFINEMENT_VERSION,
        Some(next) => {
            version >= LIVE_REFINEMENT_VERSION
                && current.live_delay_ms != 0
                && next.candidate_revision > current.candidate_revision
                && next
                    == &CandidatePage {
                        candidate_revision: next.candidate_revision,
                        refinement_pending: true,
                        ..Default::default()
                    }
        }
    };
    valid_page
        && reply.consumed
        && reply.key_policy.is_some_and(|p| p.composing)
        && reply.preedit.as_ref().is_some_and(|p| {
            let value = surface(p);
            !value.is_empty() && p.cursor_utf16 == utf16_len(&value)
        })
}

fn valid_refinement(page: &CandidatePage, current: &CandidatePage, connection: u64) -> bool {
    if page.suggestion
        || page.poll_interval_ms().is_some()
        || page.candidate_revision <= current.candidate_revision
        || page.total != current.total
        || page.start != current.start
        || page.selected != current.selected
        || page.font_size != current.font_size
        || page.footer != current.footer
        || page.items.len() != current.items.len()
        || page.items.len() > PAGE_SIZE
        || page.total > 4096
    {
        return false;
    }
    let mut before = Vec::new();
    let mut after = Vec::new();
    for (offset, (old, new)) in current.items.iter().zip(&page.items).enumerate() {
        let Some(slot) = page.start.checked_add(offset as u32) else {
            return false;
        };
        if slot >= page.total
            || new.number != offset as u32 + 1
            || new.value.len() > MAX_PREEDIT
            || new.reading.len() > MAX_PREEDIT
            || new.annotation.len() > 512
            || new.handle.is_none_or(|h| {
                h.session_epoch != connection
                    || h.candidate_revision != page.candidate_revision
                    || h.slot != slot
            })
            || ((slot == page.selected || old.source != CandidateSource::Mozc as i32)
                && (old.value != new.value
                    || old.reading != new.reading
                    || old.source != new.source))
        {
            return false;
        }
        before.push((&old.value, &old.reading, old.source));
        after.push((&new.value, &new.reading, new.source));
    }
    before.sort_unstable();
    after.sort_unstable();
    before == after
}

#[test]
fn caps_lock_only_affects_the_case_of_single_romaji_letters() {
    for (input, modifiers, expected) in [
        ("K", 0, "k"),
        ("k", MOD_SHIFT, "K"),
        ("K", MOD_SHIFT, "K"),
        ("A", MOD_CONTROL, "A"),
        ("A", MOD_META, "A"),
        ("a", MOD_ALT | MOD_SHIFT, "a"),
        ("É", 0, "É"),
        ("ｶ", 0, "ｶ"),
        ("~", MOD_SHIFT, "~"),
        ("AB", 0, "AB"),
    ] {
        let mut text = input.to_owned();
        ignore_caps_lock(&mut text, modifiers);
        assert_eq!(text, expected);
    }
}
