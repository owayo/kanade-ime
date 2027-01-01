#![allow(non_snake_case)]
use kanade_ipc::{
    self as ipc, Key, KeyReply, Preedit, Privacy, SpecialKey,
    frontend::{Client, Document, PreviewPoll, Transport},
    windows::{Pipe, served_by_another_program},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    ffi::c_void,
    io,
    path::PathBuf,
    rc::{Rc, Weak},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{
            Com::*,
            LibraryLoader::GetModuleFileNameW,
            Variant::{VARIANT, VT_BOOL, VT_EMPTY},
        },
        UI::{Input::KeyboardAndMouse::*, TextServices::*},
    },
    core::{BOOL, Error, GUID, HRESULT, IUnknown, Interface, Ref, Result, implement},
};
use windows_core::IUnknownImpl;
mod attributes;
mod candidates;
mod entry;
#[cfg(test)]
mod host;
mod input_mode;
mod language_bar;
mod mode_hint;
mod mode_icon;
mod programs;
mod registration;
mod uiless;
use candidates::CandidateWindow;
use entry::{guarded, guarded_or, vacate};
pub use registration::BRAND_ICON_INDEX;
const CLSID: GUID = GUID::from_u128(0x6dafa84e_c56a_42be_983e_0d18f3dc5b21);
const PROFILE: GUID = GUID::from_u128(0xa1c81465_d31b_41d4_b7c4_35641955f560);
static MODULE: AtomicUsize = AtomicUsize::new(0);
static OBJECTS: AtomicUsize = AtomicUsize::new(0);
static LOCKS: AtomicUsize = AtomicUsize::new(0);
struct ModuleGuard;
impl ModuleGuard {
    fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for ModuleGuard {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}
fn failure() -> Error {
    E_FAIL.into()
}
/// The path this DLL was loaded from. An update can have moved its file since.
fn module_path() -> Result<PathBuf> {
    path_of(MODULE.load(Ordering::Acquire))
}
fn path_of(module: usize) -> Result<PathBuf> {
    let mut buffer = [0u16; 32768];
    let len =
        unsafe { GetModuleFileNameW(Some(HMODULE(module as *mut c_void)), &mut buffer) } as usize;
    let value = buffer
        .get(..len)
        .filter(|_| len > 0 && len < 32768)
        .ok_or_else(failure)?;
    Ok(PathBuf::from(
        String::from_utf16(value).map_err(|_| failure())?,
    ))
}
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PhysicalKey {
    vk: u8,
    // Bits 16..=24 include the scan code and the extended-key bit.
    scan: u16,
}

impl PhysicalKey {
    fn new(w: WPARAM, l: LPARAM) -> Option<Self> {
        Some(Self {
            vk: w.0.try_into().ok()?,
            scan: ((l.0 >> 16) & 0x1ff) as u16,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DownRoute {
    NoDown,
    Tip,
    Application,
}

#[derive(Default)]
struct Presses(BTreeMap<PhysicalKey, Rc<Cell<DownRoute>>>);

fn key_down(key: VIRTUAL_KEY) -> bool {
    #[cfg(test)]
    if let Some(keys) = host::HOST_KEYBOARD.get() {
        return keys
            .get(usize::from(key.0))
            .is_some_and(|state| state & 0x80 != 0);
    }
    unsafe { GetKeyState(i32::from(key.0)) < 0 }
}

fn keyboard_state() -> Result<[u8; 256]> {
    #[cfg(test)]
    if let Some(keys) = host::HOST_KEYBOARD.get() {
        return Ok(keys);
    }
    let mut keys = [0; 256];
    unsafe { GetKeyboardState(&mut keys)? };
    Ok(keys)
}

impl Presses {
    // A callback may release or replace this press before Down returns. Its
    // result belongs to this cell even if the map now holds a newer press.
    fn begin(&mut self, w: WPARAM, l: LPARAM) -> Option<Rc<Cell<DownRoute>>> {
        let key = PhysicalKey::new(w, l)?;
        let repeat = l.0 & (1 << 30) != 0;
        self.0.retain(|id, _| {
            // WPF omits the scan code and repeat bit for character keys.
            let fresh = *id == key && key.scan != 0 && !repeat;
            !fresh && key_down(VIRTUAL_KEY(u16::from(id.vk)))
        });
        let press = self.0.entry(key).or_insert_with(|| {
            // A repeat can be the first Down seen by a newly attached sink.
            Rc::new(Cell::new(if repeat {
                DownRoute::Application
            } else {
                DownRoute::NoDown
            }))
        });
        Some(press.clone())
    }

    fn up(&mut self, w: WPARAM, l: LPARAM, delivered: bool) -> bool {
        let Some(key) = PhysicalKey::new(w, l) else {
            return false;
        };
        let taken = self.0.get(&key).is_some_and(|p| p.get() == DownRoute::Tip);
        // TSF may omit KeyUp when TestKeyUp passes it to the application.
        if delivered || !taken {
            self.0.remove(&key);
        }
        taken
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct KeyMessage {
    time: i32,
    vk: usize,
    flags: isize,
    context: usize,
}

impl KeyMessage {
    fn current(context: &ITfContext, w: WPARAM, l: LPARAM) -> Self {
        Self {
            time: unsafe { windows::Win32::UI::WindowsAndMessaging::GetMessageTime() },
            vk: w.0,
            flags: l.0,
            context: context.as_raw() as usize,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyTest {
    Passed,
    Engine,
    ConnectedStarter,
    OfflineStarter { handshake_failed: bool },
}

#[derive(Clone, Copy)]
struct TestedKey {
    message: KeyMessage,
    decision: KeyTest,
    field: FieldScope,
}

#[derive(PartialEq, Eq)]
enum Connection {
    Unchanged,
    Attached,
    Unavailable,
    HandshakeFailed,
}

// Observe actual pipe timeouts, including those on an established session.
// A prompt disconnect, a refused edit or a missing pipe must not delay recovery.
struct SessionPipe {
    #[cfg(test)]
    pipe: host::TestPipe,
    #[cfg(not(test))]
    pipe: Pipe,
    retry_after: Rc<Cell<Option<Instant>>>,
    // A call further out can still hold the session of a text service that
    // was given up, and go on to acknowledge an edit.
    stopped: Rc<Cell<bool>>,
}

impl SessionPipe {
    fn check(&self) -> io::Result<()> {
        if self.stopped.get() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(())
    }
    fn on_error(&self, error: &io::Error) {
        if error.kind() == io::ErrorKind::TimedOut {
            self.retry_after
                .set(Some(Instant::now() + Duration::from_secs(5)));
        }
    }
}

impl Transport for SessionPipe {
    fn is_open(&mut self) -> bool {
        !self.stopped.get() && self.pipe.is_open()
    }
    fn exchange(&mut self, request: &ipc::Request) -> io::Result<ipc::Response> {
        self.check()?;
        self.pipe
            .exchange(request)
            .inspect_err(|e| self.on_error(e))
    }
    fn notify(&mut self, request: &ipc::Request) -> io::Result<()> {
        self.check()?;
        self.pipe.notify(request).inspect_err(|e| self.on_error(e))
    }
}

// One synchronous client operation, including the TSF callbacks and the ACK.
struct Editing {
    context: ITfContext,
    destination: RefCell<Option<ITfDocumentMgr>>,
    manager: RefCell<Option<ITfDocumentMgr>>,
    policy: Cell<ipc::KeyPolicySummary>,
    field: FieldScope,
    app_privacy: Privacy,
    focus_epoch: u64,
    leaving: Cell<bool>,
    terminated: Cell<bool>,
}

impl Editing {
    fn active(&self) -> bool {
        !self.leaving.get() && !self.terminated.get()
    }
    fn owns(&self, pending: &Pending) -> bool {
        pending.focus_epoch == self.focus_epoch
            && pending.action.context().is_none_or(|c| c == &self.context)
    }
}

// A claimed key has not been sent to the engine yet. Its field and focus
// lifetime travel with it, even when the current client has to be replaced.
struct Pending {
    focus_epoch: u64,
    input_rect: RECT,
    action: Action,
}

enum Delivery {
    Passed,
    Down,
    Starter,
    Queued,
}

enum Action {
    Key {
        context: ITfContext,
        key: Key,
        starter: bool,
        field: FieldScope,
    },
    Mode {
        context: Option<ITfContext>,
        tip: windows_core::ComObject<Tip>,
        command: input_mode::Command,
    },
    Choose {
        context: ITfContext,
        handle: ipc::CandidateHandle,
    },
    DismissSuggestion {
        context: ITfContext,
        revision: u64,
    },
    Poll {
        context: ITfContext,
        revision: u64,
        expired: bool,
    },
}

impl Action {
    fn context(&self) -> Option<&ITfContext> {
        match self {
            Self::Key { context, .. }
            | Self::Choose { context, .. }
            | Self::DismissSuggestion { context, .. }
            | Self::Poll { context, .. } => Some(context),
            Self::Mode { context, .. } => context.as_ref(),
        }
    }
}

struct Shared {
    /// A panic has given this text service up. Until it is activated again
    /// every key is the application's.
    stopped: Rc<Cell<bool>>,
    /// Counts the keys that were handed to the engine.
    sent: Cell<u32>,
    open_pipe: Cell<fn(bool) -> io::Result<Pipe>>,
    retry_after: Rc<Cell<Option<Instant>>>,
    /// Since when every attempt to connect has met another program than the
    /// engine that this text service was installed with.
    refused_since: Cell<Option<Instant>>,
    observed: RefCell<ipc::Context>,
    attribute: Cell<u32>,
    target_attribute: Cell<u32>,
    ui_manager: RefCell<Option<ITfUIElementMgr>>,
    ui_element: RefCell<Option<(u32, ITfUIElement)>>,
    page: RefCell<ipc::CandidatePage>,
    ui_native: Cell<bool>,
    ui_selection: Cell<Option<u32>>,
    tested: Cell<Option<TestedKey>>,
    client: RefCell<Option<Client<SessionPipe>>>,
    editing: RefCell<Option<Rc<Editing>>>,
    departing: RefCell<Option<Rc<Editing>>>,
    pending: RefCell<VecDeque<Pending>>,
    // Scope and focus queries while delivering a starter can reenter before
    // its reply supplies the new key policy.
    dispatching_starter: RefCell<Option<(u64, ITfContext)>>,
    dispatching: Cell<bool>,
    mode_queued: Cell<bool>,
    japanese: Cell<bool>,
    focus_epoch: Cell<u64>,
    show_mode_hint: Cell<bool>,
    composition: RefCell<Option<ITfComposition>>,
    composition_generation: Cell<u64>,
    starting_composition: Cell<bool>,
    context: RefCell<Option<ITfContext>>,
    manager: RefCell<Option<ITfThreadMgr>>,
    tid: Cell<u32>,
    field: Cell<FieldScope>,
    secure: Cell<bool>,
    preedit: RefCell<Preedit>,
    window: RefCell<Option<CandidateWindow>>,
    mode_hint: RefCell<Option<mode_hint::Hint>>,
    anchor: Cell<CandidateAnchor>,
    owner: Cell<HWND>,
    layout: RefCell<Option<LayoutSubscription>>,
}
impl Shared {
    fn new() -> Rc<Self> {
        let service = Rc::new(Self {
            stopped: Rc::default(),
            sent: Cell::default(),
            open_pipe: Cell::new(programs::engine),
            retry_after: Rc::default(),
            refused_since: Cell::default(),
            observed: RefCell::new(ipc::Context::default()),
            attribute: Cell::new(0),
            target_attribute: Cell::new(0),
            ui_manager: RefCell::new(None),
            ui_element: RefCell::new(None),
            page: RefCell::new(ipc::CandidatePage::default()),
            ui_native: Cell::new(true),
            ui_selection: Cell::new(None),
            tested: Cell::new(None),
            client: RefCell::new(None),
            editing: RefCell::new(None),
            departing: RefCell::new(None),
            pending: RefCell::new(VecDeque::new()),
            dispatching_starter: RefCell::new(None),
            dispatching: Cell::new(false),
            mode_queued: Cell::new(false),
            japanese: Cell::new(false),
            focus_epoch: Cell::new(0),
            show_mode_hint: Cell::new(true),
            composition: RefCell::new(None),
            composition_generation: Cell::new(0),
            starting_composition: Cell::new(false),
            context: RefCell::new(None),
            manager: RefCell::new(None),
            tid: Cell::new(0),
            field: Cell::new(FieldScope::Bypass),
            secure: Cell::new(false),
            preedit: RefCell::new(Preedit::default()),
            window: RefCell::new(None),
            mode_hint: RefCell::new(None),
            anchor: Cell::default(),
            owner: Cell::new(HWND::default()),
            layout: RefCell::new(None),
        });
        entry::enrol(&service);
        service
    }
    fn session_pipe(&self, pipe: Pipe) -> SessionPipe {
        SessionPipe {
            #[cfg(test)]
            pipe: host::TestPipe::new(pipe),
            #[cfg(not(test))]
            pipe,
            retry_after: self.retry_after.clone(),
            stopped: self.stopped.clone(),
        }
    }
    fn try_open_pipe(&self, allow_start: bool) -> Option<Pipe> {
        if self.stopped.get() || self.retry_after.get().is_some_and(|t| Instant::now() < t) {
            return None;
        }
        let opened = self.open_pipe.get()(allow_start);
        match &opened {
            Err(error) if served_by_another_program(error) => {
                let since = self.refused_since.get().unwrap_or_else(Instant::now);
                self.refused_since.set(Some(since));
            }
            // A busy pipe does not tell who serves it. A missing one does:
            // that program is gone, and the next may be the engine.
            Err(error) if error.kind() != io::ErrorKind::NotFound => {}
            _ => self.refused_since.set(None),
        }
        opened.ok()
    }
    fn connect_for_key(&self, key: &Key, starter: bool, allow_start: bool) -> Connection {
        // Only a possible first edit needs a fresh idle session. An existing
        // session still observes keys the host owns, including Backspace.
        self.connect_if(allow_start && starter && self.outage_scope(), |client| {
            starter
                || ipc::frontend::is_plain_space(key)
                || (key.modifiers == 0 && ipc::frontend::is_keypad_character(key))
                || client.is_some_and(|c| c.is_held() && c.would_consume(key, Privacy::Unknown))
        })
    }
    /// Check for a closed connection before deciding whether to reopen it.
    /// An existing client may hold a composition that the new session will restore.
    fn connect_if(
        &self,
        allow_start: bool,
        eligible: impl FnOnce(Option<&Client<SessionPipe>>) -> bool,
    ) -> Connection {
        if self.editing.borrow().is_some() {
            return Connection::Unchanged;
        }
        let Ok(mut slot) = self.client.try_borrow_mut() else {
            return Connection::Unavailable;
        };
        if slot.as_mut().is_some_and(|c| !c.needs_transport()) {
            return Connection::Unchanged;
        }
        if !eligible(slot.as_ref()) {
            return Connection::Unavailable;
        }
        let allow_start = allow_start && slot.as_ref().is_none_or(Client::can_start_offline);
        let Some(pipe) = self.try_open_pipe(allow_start) else {
            return Connection::Unavailable;
        };
        let pipe = self.session_pipe(pipe);
        let result = match slot.as_mut() {
            Some(client) => client.reattach(pipe),
            None => Client::connect(pipe).map(|client| *slot = Some(client)),
        };
        if result.is_ok() {
            self.retry_after.set(None);
            Connection::Attached
        } else {
            Connection::HandshakeFailed
        }
    }
    fn with_client<R>(
        self: &Rc<Self>,
        context: &ITfContext,
        operation: impl FnOnce(&mut Client<SessionPipe>, &mut NativeDocument<'_>) -> R,
    ) -> Option<R> {
        self.with_session(context, |mut client, doc| {
            let result = operation(&mut client, doc);
            Some((client, result))
        })
    }
    // A synchronous TSF callback must own the client for the duration of a
    // preview. Keep the same reentry guard until the host releases the lock.
    fn with_session<R>(
        self: &Rc<Self>,
        context: &ITfContext,
        operation: impl FnOnce(
            Client<SessionPipe>,
            &mut NativeDocument<'_>,
        ) -> Option<(Client<SessionPipe>, R)>,
    ) -> Option<R> {
        if self.editing.borrow().is_some() {
            return None;
        }
        let client = self.client.try_borrow_mut().ok()?.take()?;
        let departure = self.departing.borrow().clone();
        let editing = Rc::new(Editing {
            context: context.clone(),
            destination: RefCell::new(
                departure
                    .as_ref()
                    .and_then(|e| e.destination.borrow().clone()),
            ),
            manager: RefCell::new(None),
            policy: Cell::new(client.key_policy()),
            field: self.field.get(),
            app_privacy: client.privacy_for_app(&self.observed.borrow().app),
            focus_epoch: departure
                .as_ref()
                .map_or(self.focus_epoch.get(), |e| e.focus_epoch),
            leaving: Cell::new(departure.is_some()),
            terminated: Cell::new(false),
        });
        *self.editing.borrow_mut() = Some(editing.clone());
        self.context.replace(Some(context.clone()));
        let manager = match departure {
            Some(e) => e.manager.borrow().clone(),
            None => unsafe { context.GetDocumentMgr().ok() },
        };
        editing.manager.replace(manager);
        let mut doc = NativeDocument {
            purpose: EditPurpose::Key,
            editing: &editing,
            shared: self.clone(),
        };
        let (client, result) = operation(client, &mut doc).unzip();
        // A client that is gone or whose edit was refused is dropped below,
        // and with it whoever could finish the mark. End the mark here; its
        // text stays as the document shows it.
        if client.as_ref().is_none_or(Client::edit_rejected) {
            doc.end_owned(None);
        }
        if !editing.leaving.get() && !self.pending.borrow().is_empty() && !self.focused(context) {
            editing.leaving.set(true);
        }
        if editing.terminated.get() || client.as_ref().is_none_or(Client::edit_rejected) {
            drop(client);
            self.clear_composition();
        } else {
            self.client.replace(client);
        }
        if !self.japanese.get() {
            self.finish_document(&editing);
        }
        if editing.leaving.get() {
            self.departing.replace(Some(editing.clone()));
        }
        self.editing.borrow_mut().take();
        if !self.dispatching.get() {
            self.drain();
        }
        result
    }

    fn finish_document(self: &Rc<Self>, editing: &Rc<Editing>) {
        self.editing.replace(Some(editing.clone()));
        let client = self.client.borrow_mut().take();
        if let Some(mut client) = client
            && !editing.terminated.get()
            && editing.attached()
        {
            let mut doc = NativeDocument {
                purpose: EditPurpose::Finish,
                editing,
                shared: self.clone(),
            };
            // A preview can have no candidate page. A suggestion, on the
            // other hand, must not turn an unconverted reading into a choice.
            let commit_conversion = self.preedit.borrow().reading_cursor().is_none()
                && !client.is_held()
                && !client.needs_transport();
            let read = if commit_conversion {
                ScopeRead::Conversion
            } else {
                ScopeRead::Field
            };
            let field = refresh_scope(self, &editing.context, editing.field, read);
            if editing.attached() && !editing.terminated.get() {
                if commit_conversion && field != FieldScope::Bypass {
                    let context = self.observed.borrow().clone();
                    client.commit_for_source_change(context, &mut doc);
                } else {
                    client.finish(&mut doc);
                }
            }
        }
        // The session was gone, or it left the mark as it was. Nothing
        // would end the mark once its reference is dropped below.
        if !editing.terminated.get()
            && let Some(mark) = self.forget_mark()
        {
            self.end_forgotten(mark);
        }
        self.clear_document();
        self.editing.take();
    }

    /// Takes the mark out of its slot for `end_forgotten`. A mark that the
    /// host ended is not there: outside an edit its slot was emptied then,
    /// and during an edit `terminated` says so.
    fn forget_mark(&self) -> Option<ITfComposition> {
        self.composition
            .try_borrow_mut()
            .ok()
            .and_then(|mut mark| mark.take())
    }

    /// Ends a mark that no session is left to finish, in its own context.
    /// The text stays as the document shows it. If the host refuses the
    /// write now, the end of this mark is requested for later. The host can
    /// call back during this, so the caller has put its state in order.
    fn end_forgotten(&self, mark: ITfComposition) {
        let context = unsafe { mark.GetRange().and_then(|range| range.GetContext()) };
        if let Ok(context) = context {
            EndEdit::request(&context, self.tid.get(), mark, None);
        }
    }

    fn active_edit(&self) -> Option<Rc<Editing>> {
        self.editing
            .borrow()
            .clone()
            .or_else(|| self.departing.borrow().clone())
    }

    fn busy(&self) -> bool {
        self.dispatching.get() || self.editing.borrow().is_some()
    }

    fn queue_epoch(&self, context: Option<&ITfContext>) -> u64 {
        self.active_edit()
            .filter(|e| {
                e.leaving.get()
                    && Some(&e.context) == context
                    && (e.destination.borrow().is_none()
                        || *e.destination.borrow() != *e.manager.borrow())
            })
            .map_or(self.focus_epoch.get(), |e| e.focus_epoch)
    }

    fn has_queued_starter(&self, context: &ITfContext) -> bool {
        let epoch = self.queue_epoch(Some(context));
        self.dispatching_starter.borrow().as_ref()
            .is_some_and(|(e, c)| *e == epoch && c == context)
            || self.pending.borrow().iter().any(|p| {
                p.focus_epoch == epoch
                    && matches!(&p.action, Action::Key { context: c, starter: true, .. } if c == context)
            })
    }

    fn enqueue(&self, action: Action) {
        if matches!(action, Action::Mode { .. }) {
            self.mode_queued.set(true);
        }
        let epoch = self.queue_epoch(action.context());
        let input_rect = mode_hint::input_rect();
        self.pending.borrow_mut().push_back(Pending {
            focus_epoch: epoch,
            input_rect,
            action,
        });
    }

    fn focused(&self, context: &ITfContext) -> bool {
        let manager = self.manager.borrow().clone();
        unsafe {
            context.GetDocumentMgr().is_ok_and(|document| {
                document.GetTop().as_ref() == Ok(context)
                    && manager.is_none_or(|m| m.GetFocus().as_ref() == Ok(&document))
            })
        }
    }

    fn deliverable(&self, context: Option<&ITfContext>, epoch: u64) -> bool {
        let departure = self.departing.borrow().clone();
        match departure {
            Some(e) => {
                e.focus_epoch == epoch && context.is_none_or(|c| c == &e.context) && e.attached()
            }
            None => self.focus_current(context, epoch),
        }
    }

    fn focus_current(&self, context: Option<&ITfContext>, epoch: u64) -> bool {
        // Checking the document manager can itself reenter the focus sink.
        self.focus_epoch.get() == epoch
            && context.is_none_or(|c| self.focused(c) && self.focus_epoch.get() == epoch)
    }

    fn drain(self: &Rc<Self>) {
        self.dispatching.set(true);
        let mut discard_location = None;
        loop {
            self.dispatching_starter.take();
            let departure = self.departing.borrow().clone();
            let next = if let Some(e) = &departure {
                // Keep the departing session until its last queued action has
                // been acknowledged. New focus epochs wait for their own client.
                let mut queue = self.pending.borrow_mut();
                let next = queue
                    .iter()
                    .position(|p| e.owns(p))
                    .and_then(|i| queue.remove(i));
                drop(queue);
                if next.is_none() {
                    self.finish_document(e);
                    if !self.pending.borrow().iter().any(|p| e.owns(p)) {
                        self.departing.take();
                    }
                    continue;
                }
                next
            } else {
                self.pending.borrow_mut().pop_front()
            };
            let Some(pending) = next else {
                self.mode_queued.set(false);
                if let Some(input_rect) = discard_location.take() {
                    // Showing the hint can itself call back into the key sink.
                    self.report_discard(input_rect);
                    continue;
                }
                break;
            };
            let context = pending.action.context();
            if let Action::Key {
                context,
                starter: true,
                ..
            } = &pending.action
            {
                self.dispatching_starter
                    .replace(Some((pending.focus_epoch, context.clone())));
            }
            if !self.deliverable(context, pending.focus_epoch) {
                if !matches!(pending.action, Action::Poll { .. }) {
                    discard_location.get_or_insert(pending.input_rect);
                }
                continue;
            }
            if let Action::Key { context, .. } = &pending.action
                && self.context.borrow().as_ref().is_some_and(|c| c != context)
            {
                self.pending.borrow_mut().push_front(pending);
                self.end_session();
                continue;
            }
            let applied = match pending.action {
                Action::Mode {
                    tip,
                    command,
                    context,
                } => tip.apply_input_mode(command, context.as_ref()).is_ok(),
                Action::Key {
                    context,
                    key,
                    starter,
                    field,
                } => {
                    self.japanese.get()
                        && self.queued_key(&context, pending.focus_epoch, key, starter, field)
                }
                Action::Choose { context, handle } => {
                    self.context.borrow().as_ref() == Some(&context)
                        && self
                            .page
                            .borrow()
                            .items
                            .iter()
                            .any(|c| c.handle == Some(handle))
                        && self.choose_now(handle)
                }
                Action::DismissSuggestion { context, revision } => {
                    let current = self.page.borrow();
                    let matches = current.suggestion && current.candidate_revision == revision;
                    drop(current);
                    // An earlier response may already have replaced or hidden this page.
                    !matches
                        || self.queued_key(
                            &context,
                            pending.focus_epoch,
                            Key {
                                special: SpecialKey::Escape as i32,
                                ..Default::default()
                            },
                            false,
                            self.field.get(),
                        )
                }
                Action::Poll {
                    context,
                    revision,
                    expired,
                } => {
                    if departure.is_none()
                        && self.context.borrow().as_ref() == Some(&context)
                        && self.page.borrow().candidate_revision == revision
                    {
                        self.poll_now(expired);
                    }
                    true
                }
            };
            if !applied {
                discard_location.get_or_insert(pending.input_rect);
            }
        }
        self.dispatching.set(false);
    }

    fn queued_key(
        self: &Rc<Self>,
        context: &ITfContext,
        epoch: u64,
        key: Key,
        starter: bool,
        limit: FieldScope,
    ) -> bool {
        // A refused read lock must not tear down an acknowledged mark. Check
        // scope before connecting, then use the current Welcome to read context.
        let previous = self.field.get();
        let Some(field) = try_refresh_scope(self, context, limit, ScopeRead::Field) else {
            self.field.set(previous);
            return false;
        };
        if !self.deliverable(Some(context), epoch) {
            return false;
        }
        if field == FieldScope::Bypass {
            self.suspend_secure();
            return false;
        }
        self.connect_for_key(&key, starter, true);
        if self.can_start_offline() {
            if !self.outage_scope() || self.departing.borrow().is_some() {
                return false;
            }
            self.report_outage(context);
            return true;
        }
        let Some(field) = try_refresh_scope(self, context, field, ScopeRead::Surrounding) else {
            self.field.set(field);
            return false;
        };
        if !self.deliverable(Some(context), epoch) {
            return false;
        }
        if field == FieldScope::Bypass {
            self.suspend_secure();
            return false;
        }
        self.send_key(context, key, Delivery::Queued) == Some(true)
    }

    fn report_discard(&self, input_rect: RECT) {
        if self.show_mode_hint.get()
            && self.ui_native.get()
            && let Ok(hint) = mode_hint::Hint::for_discard(input_rect)
        {
            self.mode_hint.replace(Some(hint));
        }
    }

    fn composition_terminated(
        &self,
        cookie: u32,
        composition: Ref<ITfComposition>,
        generation: Option<u64>,
    ) {
        let Some(ended) = composition.as_ref() else {
            return;
        };
        if generation.is_some_and(|g| g != self.composition_generation.get())
            || (self.composition.borrow().as_ref() != Some(ended)
                && !(generation.is_some() && self.starting_composition.get()))
        {
            return;
        }
        // The host already decided what stays in the document. Its edit
        // cookie still lets us remove the underline from this mark.
        if let Ok(range) = unsafe { ended.GetRange() } {
            clear_display_attribute(&range, cookie);
        }
        if let Some(editing) = self.editing.borrow().as_ref() {
            editing.terminated.set(true);
            return;
        }
        self.client.borrow_mut().take();
        self.clear_composition();
    }
    fn composition_was_terminated(&self) -> bool {
        self.editing
            .borrow()
            .as_ref()
            .is_some_and(|editing| editing.terminated.get())
    }
    fn clear_composition(&self) {
        self.composition.borrow_mut().take();
        *self.preedit.borrow_mut() = Preedit::default();
        self.hide();
    }
    fn outage_scope(&self) -> bool {
        self.field.get() != FieldScope::Bypass && !self.secure.get()
    }
    /// Whether the connected engine owns the translated key, by the policy
    /// this thread last heard. Asks nobody.
    fn engine_owns(&self, key: &Key) -> bool {
        self.client.try_borrow().is_ok_and(|client| {
            client
                .as_ref()
                .is_some_and(|client| client.would_consume(key, Privacy::Unknown))
        })
    }
    /// A key received during a document callback must use the policy of the
    /// reply being applied, even when the connection is borrowed.
    fn routing_policy(&self) -> Option<ipc::KeyPolicySummary> {
        self.active_edit()
            .map(|edit| edit.policy.get())
            .or_else(|| {
                let client = self.client.try_borrow().ok()?;
                client.as_ref().map(Client::key_policy)
            })
    }
    /// Only an idle, disconnected session can drop a starter.
    fn can_start_offline(&self) -> bool {
        self.editing.borrow().is_none()
            && self
                .client
                .try_borrow()
                .is_ok_and(|slot| slot.as_ref().is_none_or(Client::can_start_offline))
    }
    fn hide(&self) {
        drop(vacate(&self.layout));
        self.anchor.take();
        drop(vacate(&self.page));
        self.ui_selection.set(None);
        self.stop_refinement();
        let element = self
            .ui_element
            .try_borrow_mut()
            .ok()
            .and_then(|mut e| e.take());
        if let Some((id, _)) = element
            && let Ok(manager) = self.ui_manager.try_borrow()
            && let Some(manager) = manager.as_ref()
        {
            let _ = unsafe { manager.EndUIElement(id) };
        }
        if let Ok(window) = self.window.try_borrow()
            && let Some(window) = window.as_ref()
        {
            window.hide();
        }
    }
    fn reset(self: &Rc<Self>) {
        self.focus_epoch.set(self.focus_epoch.get().wrapping_add(1));
        if let Some(edit) = self.active_edit() {
            edit.destination.take();
        }
        self.end_session();
    }

    fn end_session(self: &Rc<Self>) {
        if let Some(editing) = self.active_edit() {
            editing.leaving.set(true);
            return;
        }
        let context = self.context.borrow().clone();
        if let Some(context) = context
            && self
                .with_client(&context, |_, doc| doc.editing.leaving.set(true))
                .is_some()
        {
            return;
        }
        // Nobody can finish a mark from here: there is no client, or no
        // context to finish it in.
        let mark = self.forget_mark();
        if let Ok(mut client) = self.client.try_borrow_mut() {
            client.take();
        }
        self.clear_document();
        if let Some(mark) = mark {
            self.end_forgotten(mark);
        }
    }
    fn clear_document(&self) {
        if let Ok(mut hint) = self.mode_hint.try_borrow_mut() {
            hint.take();
        }
        self.hide();
        if let Ok(mut c) = self.composition.try_borrow_mut() {
            c.take();
        }
        if let Ok(mut p) = self.preedit.try_borrow_mut() {
            *p = Preedit::default();
        }
        self.tested.set(None);
        if let Ok(mut context) = self.context.try_borrow_mut() {
            context.take();
        }
        if let Ok(mut observed) = self.observed.try_borrow_mut() {
            *observed = ipc::Context::default();
        }
    }
    fn suspend_secure(&self) {
        self.tested.set(None);
        // A callback can arrive while either slot is borrowed. Leave a borrowed
        // slot to its holder, as before, rather than panic inside the host.
        let composition = self
            .composition
            .try_borrow_mut()
            .ok()
            .and_then(|mut c| c.take());
        let context = self
            .context
            .try_borrow_mut()
            .ok()
            .and_then(|mut c| c.take());
        if let Ok(mut client) = self.client.try_borrow_mut() {
            client.take();
        }
        if let Ok(mut preedit) = self.preedit.try_borrow_mut() {
            *preedit = Preedit::default();
        }
        if let Ok(mut observed) = self.observed.try_borrow_mut() {
            *observed = ipc::Context::default();
        }
        self.hide();
        if let (Some(context), Some(composition)) = (context, composition) {
            EndEdit::request(&context, self.tid.get(), composition, None);
        }
    }
    fn show(self: &Rc<Self>, page: &ipc::CandidatePage) {
        if page.items.is_empty() {
            // Empty pages can arm the live preview or poll its sentence score.
            // Do not present an empty candidate list to a UILess host.
            self.hide();
            if page.poll_interval_ms().is_none() {
                return;
            }
        }
        if let Ok(mut current) = self.page.try_borrow_mut() {
            *current = page.clone();
        }
        self.ui_selection.set(page.highlighted_row());
        if !page.items.is_empty()
            && let Ok(manager) = self.ui_manager.try_borrow()
            && let Some(manager) = manager.as_ref()
        {
            let current = self
                .ui_element
                .try_borrow()
                .ok()
                .and_then(|e| e.as_ref().map(|e| e.0));
            if let Some(id) = current {
                let _ = unsafe { manager.UpdateUIElement(id) };
            } else {
                let candidate: ITfCandidateListUIElementBehavior =
                    uiless::Element::new(self).into();
                let element: ITfUIElement = candidate.into();
                let mut native = BOOL::from(true);
                let mut id = 0;
                if unsafe { manager.BeginUIElement(&element, &mut native, &mut id) }.is_ok() {
                    self.ui_native.set(native.as_bool());
                    if let Ok(mut stored) = self.ui_element.try_borrow_mut() {
                        *stored = Some((id, element));
                    }
                }
            }
        }
        if !self.ui_native.get() {
            self.layout.take();
        }
        if !self.ui_native.get() && page.poll_interval_ms().is_none() {
            if let Ok(window) = self.window.try_borrow()
                && let Some(window) = window.as_ref()
            {
                window.stop_refinement();
                window.hide();
            }
            return;
        }
        if let Ok(mut window) = self.window.try_borrow_mut() {
            if window
                .as_ref()
                .is_none_or(|w| !w.owned_by(self.owner.get()))
            {
                let weak = Rc::downgrade(self);
                let polling = weak.clone();
                *window = CandidateWindow::new(
                    self.owner.get(),
                    window.take(),
                    move |handle| {
                        if let Some(s) = weak.upgrade() {
                            s.guarded(|| s.choose(handle));
                        }
                    },
                    move |expired| {
                        if let Some(s) = polling.upgrade() {
                            s.guarded(|| s.poll_refinement(expired));
                        }
                    },
                )
                .ok();
            }
            if let Some(window) = window.as_mut() {
                if self.ui_native.get() && !page.items.is_empty() {
                    let _ = window.show(page, self.anchor.get().position());
                } else {
                    window.hide();
                }
                window.schedule_refinement(page);
            }
        }
    }
    fn stop_refinement(&self) {
        if let Ok(window) = self.window.try_borrow()
            && let Some(window) = window.as_ref()
        {
            window.stop_refinement();
        }
    }
    fn poll_refinement(self: &Rc<Self>, expired: bool) {
        if self.busy() {
            let revision = self.page.borrow().candidate_revision;
            if let Some(context) = self.context.borrow().clone() {
                self.enqueue(Action::Poll {
                    context,
                    revision,
                    expired,
                });
            }
        } else {
            self.poll_now(expired);
        }
    }

    fn poll_now(self: &Rc<Self>, expired: bool) {
        let context = self.context.try_borrow().ok().and_then(|c| c.clone());
        let epoch = self.focus_epoch.get();
        let generation = self.composition_generation.get();
        let page = self.page.try_borrow().ok().map(|p| p.clone());
        let Some(page) = page.filter(|p| p.poll_interval_ms().is_some()) else {
            self.stop_refinement();
            return;
        };
        // Both focus and scope queries can reenter and replace the pending page.
        let current = || {
            self.focus_epoch.get() == epoch
                && self.composition_generation.get() == generation
                && self.context.try_borrow().is_ok_and(|c| *c == context)
                && self.page.try_borrow().is_ok_and(|p| *p == page)
        };
        let focused = self
            .manager
            .try_borrow()
            .ok()
            .and_then(|m| m.clone())
            .and_then(|m| unsafe { m.GetFocus().ok() })
            .and_then(|d| unsafe { d.GetTop().ok() });
        if !current() {
            return;
        }
        let Some(context) = focused.filter(|c| Some(c) == context.as_ref()) else {
            self.hide();
            return;
        };
        // Query input scope only: candidate polling never reads surrounding text.
        let field = query_scope(
            Some(self),
            self.tid.get(),
            &context,
            FieldScope::Ordinary,
            ScopeRead::Field,
        );
        if !current() {
            return;
        }
        let Some(field) = field else {
            self.skip_poll(&page, expired);
            return;
        };
        self.field.set(field);
        if field == FieldScope::Bypass {
            self.suspend_secure();
            return;
        }
        if !self
            .observed
            .try_borrow()
            .is_ok_and(|c| c.privacy == Privacy::Normal as i32)
        {
            self.hide();
            return;
        }
        if self
            .with_session(&context, |client, doc| {
                if !current() || !doc.editing.active() {
                    return Some((client, ()));
                }
                let (mut client, outcome) =
                    doc.request_preview(client, &page, generation, expired)?;
                if client.edit_rejected() {
                    // A host can report a replacement only after releasing
                    // the write lock. Recheck the mark in a fresh read session.
                    if current()
                        && doc.editing.active()
                        && query_scope(
                            Some(self),
                            self.tid.get(),
                            &context,
                            FieldScope::Ordinary,
                            ScopeRead::Conversion,
                        ) == Some(FieldScope::Ordinary)
                        && current()
                        && doc.editing.active()
                    {
                        client.hold_rejected_preview(ipc::surface(&self.preedit.borrow()));
                    }
                    if client.edit_rejected() {
                        doc.end_owned(None);
                    }
                }
                if self.field.get() == FieldScope::Bypass {
                    doc.editing.terminated.set(true);
                    self.suspend_secure();
                } else if self.field.get() == FieldScope::Private
                    || matches!(outcome, PreviewOutcome::Hide)
                {
                    self.hide();
                } else if doc.editing.leaving.get() {
                    // A queued selection on the departing field must still
                    // match the page that the engine acknowledged.
                    if let PreviewOutcome::Show(update) = outcome {
                        self.page.replace(update);
                    }
                } else if current() && doc.editing.active() {
                    match outcome {
                        PreviewOutcome::Skipped => self.skip_poll(&page, expired),
                        PreviewOutcome::Show(update) => self.show(&update),
                        _ => {}
                    }
                }
                Some((client, ()))
            })
            .is_none()
            && current()
        {
            self.skip_poll(&page, expired);
        }
    }
    fn skip_poll(self: &Rc<Self>, page: &ipc::CandidatePage, expired: bool) {
        // The window has already stopped a live or final refinement timer.
        if page.live_delay_ms != 0 {
            let mut page = page.clone();
            page.live_delay_ms = 0;
            self.show(&page);
        } else if expired && page.refinement_pending {
            let mut page = page.clone();
            page.mark_refinement_timeout();
            self.show(&page);
        }
    }
    fn choose(self: &Rc<Self>, handle: ipc::CandidateHandle) {
        if self.busy() {
            let context = self.context.borrow().clone();
            if let Some(context) = context {
                self.enqueue(Action::Choose { context, handle });
            } else {
                self.report_discard(mode_hint::input_rect());
            }
        } else if !self.choose_now(handle) {
            self.report_discard(mode_hint::input_rect());
        }
    }

    fn choose_now(self: &Rc<Self>, handle: ipc::CandidateHandle) -> bool {
        let context = self.context.try_borrow().ok().and_then(|c| c.clone());
        let Some(context) = context else {
            self.suspend_secure();
            return false;
        };
        let epoch = self
            .departing
            .borrow()
            .as_ref()
            .map_or(self.focus_epoch.get(), |e| e.focus_epoch);
        let previous = self.field.get();
        let Some(field) = try_refresh_scope(self, &context, FieldScope::Ordinary, ScopeRead::Field)
        else {
            self.field.set(previous);
            return false;
        };
        if !self.deliverable(Some(&context), epoch) {
            return false;
        }
        if field == FieldScope::Bypass {
            self.suspend_secure();
            return false;
        }
        // The scope read above has renewed what is known of the field, which
        // may have turned private since the last key.
        let known = match (self.page.try_borrow(), self.observed.try_borrow()) {
            (Ok(page), Ok(observed)) => Some((page.suggestion, observed.privacy())),
            _ => None,
        };
        let Some((suggestion, privacy)) = known else {
            self.hide();
            return false;
        };
        // A refused scope read keeps the page and its original scoring deadline.
        self.stop_refinement();
        self.with_client(&context, |client, doc| {
            if !client.is_connected() || client.is_held() {
                return false;
            }
            if !client.may_select(suggestion, privacy) {
                self.hide();
                return false;
            }
            let selected = client.select(handle, privacy, doc);
            if client.is_held() {
                self.hide();
                return false;
            }
            selected && !client.edit_rejected()
        }) == Some(true)
    }
}
impl Drop for Shared {
    fn drop(&mut self) {
        entry::strike_off();
    }
}
#[implement(
    ITfTextInputProcessorEx,
    ITfKeyEventSink,
    ITfCompartmentEventSink,
    ITfThreadMgrEventSink,
    ITfCompositionSink,
    ITfDisplayAttributeProvider
)]
struct Tip {
    shared: Rc<Shared>,
    presses: RefCell<Presses>,
    sink_cookie: Cell<Option<u32>>,
    mode: RefCell<Option<input_mode::Mode>>,
    button: RefCell<Option<language_bar::Item>>,
    _guard: ModuleGuard,
}
impl Tip {
    fn new() -> Self {
        Self {
            shared: Shared::new(),
            presses: RefCell::default(),
            sink_cookie: Cell::new(None),
            mode: RefCell::new(None),
            button: RefCell::new(None),
            _guard: ModuleGuard::new(),
        }
    }
    // Compartment calls and document edits can both reenter Deactivate.
    // Keep only the compartment handles across those calls.
    fn mode_switch(&self) -> Option<input_mode::Switch> {
        self.mode
            .try_borrow()
            .ok()
            .and_then(|mode| mode.as_ref().map(input_mode::Mode::switch))
    }
    fn sync_mode(&self) {
        if let Some(switch) = self.mode_switch() {
            let japanese = switch.japanese();
            if self.shared.japanese.replace(japanese)
                && !japanese
                && self.shared.editing.borrow().is_none()
            {
                // Finish at the OFF command, even if an ON follows in the same queue.
                let context = self.shared.context.borrow().clone();
                if let Some(context) = context {
                    self.shared.with_client(&context, |_, _| ());
                }
            }
        }
        self.sync_button();
    }
    fn apply_input_mode(
        &self,
        command: input_mode::Command,
        context: Option<&ITfContext>,
    ) -> Result<()> {
        if let Some(switch) = self.mode_switch() {
            switch.apply(self.shared.tid.get(), command)?;
        }
        self.sync_mode();
        if self.shared.show_mode_hint.get()
            && let Some(context) = context
        {
            let hint = mode_hint::Hint::at_selection(
                context,
                self.shared.tid.get(),
                self.shared.japanese.get(),
            );
            if let Ok(mut previous) = self.shared.mode_hint.try_borrow_mut() {
                *previous = hint.ok();
            }
        }
        Ok(())
    }
    /// The taskbar button, when this thread has one. The indicator calls
    /// back into the button, so the caller holds no borrow of the slot.
    fn taskbar_button(&self) -> Option<windows_core::ComObject<language_bar::ModeButton>> {
        self.button
            .try_borrow()
            .ok()
            .and_then(|button| button.as_ref().map(language_bar::Item::button))
    }
    /// Lets the taskbar button show the current mode and taskbar colours.
    fn sync_button(&self) {
        if let Some(button) = self.taskbar_button() {
            button.sync();
        }
    }
    /// Lets the button notice a taskbar theme that changed while this thread
    /// kept the focus. Called for every key, so the button paces itself.
    fn refresh_button(&self) {
        if let Some(button) = self.taskbar_button() {
            button.refresh();
        }
    }
}
impl ITfTextInputProcessor_Impl for Tip_Impl {
    fn Activate(&self, manager: Ref<ITfThreadMgr>, tid: u32) -> Result<()> {
        guarded(|| self.activate(manager, tid, 0))
    }
    // A text service that was given up is deactivated like any other.
    fn Deactivate(&self) -> Result<()> {
        guarded(|| self.deactivate())
    }
}
impl ITfTextInputProcessorEx_Impl for Tip_Impl {
    fn ActivateEx(&self, manager: Ref<ITfThreadMgr>, tid: u32, flags: u32) -> Result<()> {
        guarded(|| self.activate(manager, tid, flags))
    }
}
impl Tip_Impl {
    /// Each step is taken even if one before it panics: TSF goes on calling
    /// whatever is not removed.
    fn deactivate(&self) -> Result<()> {
        // A mode key can still be waiting to show its hint.
        self.shared.show_mode_hint.set(false);
        guarded(|| drop(vacate(&self.button)));
        guarded(|| drop(vacate(&self.mode)));
        guarded(|| self.shared.reset());
        if let Some(manager) = self
            .shared
            .manager
            .try_borrow_mut()
            .ok()
            .and_then(|mut m| m.take())
        {
            if let Ok(keys) = manager.cast::<ITfKeystrokeMgr>() {
                let _ = unsafe { keys.UnadviseKeyEventSink(self.shared.tid.get()) };
            }
            if let (Ok(source), Some(cookie)) =
                (manager.cast::<ITfSource>(), self.sink_cookie.take())
            {
                let _ = unsafe { source.UnadviseSink(cookie) };
            }
        }
        if let Ok(mut c) = self.shared.client.try_borrow_mut() {
            c.take();
        }
        // A field that is left during a key keeps its mark until that key
        // has been drained, and the client that would finish it is gone
        // now. TSF forgets this text service once it is deactivated, so the
        // mark is ended before that. An edit that is still running has its
        // client and ends the mark itself.
        let editing = self
            .shared
            .editing
            .try_borrow()
            .map_or(true, |edit| edit.is_some());
        if !editing && let Some(mark) = self.shared.forget_mark() {
            self.shared.end_forgotten(mark);
        }
        drop(vacate(&self.presses));
        Ok(())
    }
    fn activate(&self, manager: Ref<ITfThreadMgr>, tid: u32, flags: u32) -> Result<()> {
        let manager = manager.ok()?;
        // Nothing is left of a text service that was given up before.
        self.shared.stopped.set(false);
        self.shared.secure.set(flags & TF_TMAE_SECUREMODE != 0);
        self.shared
            .show_mode_hint
            .set(flags & (TF_TMAE_UIELEMENTENABLEDONLY | TF_TMAE_SECUREMODE) == 0);
        if let Ok(mut ui) = self.shared.ui_manager.try_borrow_mut() {
            *ui = manager.cast::<ITfUIElementMgr>().ok();
        }
        if let Ok(categories) = unsafe {
            CoCreateInstance::<_, ITfCategoryMgr>(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)
        } {
            let register =
                |guid: &GUID| unsafe { categories.RegisterGUID(guid) }.unwrap_or_default();
            self.shared.attribute.set(register(&attributes::INPUT));
            self.shared
                .target_attribute
                .set(register(&attributes::TARGET));
        }
        self.shared.tid.set(tid);
        if let Ok(mut slot) = self.shared.manager.try_borrow_mut() {
            *slot = Some(manager.clone());
        }
        let mode = input_mode::Mode::attach(manager, tid, &self.to_interface())?;
        // Input works without the taskbar button, so a host that refuses the
        // button still activates the text service.
        let button = language_bar::Item::add(
            manager,
            tid,
            mode.switch(),
            language_bar::MenuHost::of_host(flags & TF_TMAE_SECUREMODE != 0),
        )
        .ok();
        let keys = manager.cast::<ITfKeystrokeMgr>()?;
        let sink: ITfKeyEventSink = self.to_interface();
        unsafe {
            keys.AdviseKeyEventSink(tid, &sink, true)?;
        }
        let source = manager.cast::<ITfSource>()?;
        let sink: ITfThreadMgrEventSink = self.to_interface();
        let cookie =
            unsafe { source.AdviseSink(&ITfThreadMgrEventSink::IID, &sink) }.inspect_err(|_| {
                let _ = unsafe { keys.UnadviseKeyEventSink(tid) };
                self.presses.take();
            })?;
        self.sink_cookie.set(Some(cookie));
        self.shared.japanese.set(mode.japanese());
        *self.mode.borrow_mut() = Some(mode);
        if let Ok(mut slot) = self.button.try_borrow_mut() {
            *slot = button;
        }
        Ok(())
    }
}
impl ITfCompartmentEventSink_Impl for Tip_Impl {
    fn OnChange(&self, _: *const GUID) -> Result<()> {
        self.shared.guarded_or(
            || Ok(()),
            || {
                self.sync_mode();
                Ok(())
            },
        )
    }
}
// A text service that was given up takes no key, whether TSF tests it or not.
impl ITfKeyEventSink_Impl for Tip_Impl {
    fn OnSetFocus(&self, foreground: BOOL) -> Result<()> {
        self.shared
            .guarded_or(|| Ok(()), || self.keyboard_focus(foreground.as_bool()))
    }
    fn OnTestKeyDown(&self, context: Ref<ITfContext>, w: WPARAM, l: LPARAM) -> Result<BOOL> {
        self.shared
            .guarded_or(|| Ok(false.into()), || self.on_test_down(context, w, l))
    }
    fn OnKeyDown(&self, context: Ref<ITfContext>, w: WPARAM, l: LPARAM) -> Result<BOOL> {
        self.shared.guarded_press(|| self.on_down(context, w, l))
    }
    fn OnTestKeyUp(&self, _: Ref<ITfContext>, w: WPARAM, l: LPARAM) -> Result<BOOL> {
        self.shared
            .guarded_or(|| Ok(false.into()), || self.on_up(w, l, false))
    }
    fn OnKeyUp(&self, _: Ref<ITfContext>, w: WPARAM, l: LPARAM) -> Result<BOOL> {
        self.shared
            .guarded_or(|| Ok(false.into()), || self.on_up(w, l, true))
    }
    fn OnPreservedKey(&self, context: Ref<ITfContext>, guid: *const GUID) -> Result<BOOL> {
        self.shared.guarded_or(
            || Ok(false.into()),
            || {
                if let Some(command) = unsafe { guid.as_ref() }.and_then(input_mode::preserved) {
                    self.set_input_mode(command, context.as_ref())?;
                    return Ok(true.into());
                }
                Ok(false.into())
            },
        )
    }
}
impl Tip_Impl {
    fn keyboard_focus(&self, foreground: bool) -> Result<()> {
        if foreground {
            if let Some(edit) = self.shared.active_edit().filter(|e| e.leaving.get()) {
                let manager = self.shared.manager.borrow().clone();
                edit.destination
                    .replace(manager.and_then(|m| unsafe { m.GetFocus().ok() }));
            }
            // The taskbar theme can change while another thread has the focus.
            self.sync_button();
        } else {
            self.shared.reset();
        }
        Ok(())
    }
    fn on_test_down(&self, context: Ref<ITfContext>, w: WPARAM, l: LPARAM) -> Result<BOOL> {
        let press = self.presses.borrow_mut().begin(w, l);
        let tested = self.test_down(context, w, l);
        // An edit within the test can have given the text service up. Nothing
        // has been done with the key so far, so it is the application's.
        let tested = tested.map(|taken| taken && !self.shared.stopped.get());
        if !matches!(tested, Ok(true))
            && let Some(press) = press
        {
            press.set(DownRoute::Application);
        }
        tested.map(BOOL::from)
    }
    fn on_down(&self, context: Ref<ITfContext>, w: WPARAM, l: LPARAM) -> Result<BOOL> {
        let press = self.presses.borrow_mut().begin(w, l);
        let consumed = self.key_down(context, w, l);
        if let Some(press) = press {
            if !matches!(consumed, Ok(true)) {
                press.set(DownRoute::Application);
            } else if press.get() == DownRoute::NoDown {
                press.set(DownRoute::Tip);
            }
        }
        consumed.map(BOOL::from)
    }
    fn on_up(&self, w: WPARAM, l: LPARAM, delivered: bool) -> Result<BOOL> {
        self.shared.tested.set(None);
        Ok(self.presses.borrow_mut().up(w, l, delivered).into())
    }
    fn test_down(&self, context: Ref<ITfContext>, w: WPARAM, l: LPARAM) -> Result<bool> {
        let previous = self.shared.tested.take();
        if !self.shared.busy() {
            self.refresh_button();
        }
        if input_mode::physical(w.0).is_some() {
            return Ok(true);
        }
        if !self.shared.japanese.get() && !self.shared.mode_queued.get() {
            return Ok(false);
        }
        let context = context.ok()?;
        let message = KeyMessage::current(context, w, l);
        if self.shared.busy() {
            let key = translate(w, l);
            let (owns, field) = key.as_ref().map_or((false, FieldScope::Bypass), |k| {
                self.nested_key(context, w, k)
            });
            self.shared.tested.set(Some(TestedKey {
                message,
                decision: if owns {
                    KeyTest::Engine
                } else {
                    KeyTest::Passed
                },
                field,
            }));
            return Ok(owns);
        }
        if let Some(tested) = previous.filter(|prior| prior.message == message) {
            self.shared.tested.set(Some(tested));
            return Ok(tested.decision != KeyTest::Passed);
        }
        let field = refresh_scope(
            &self.shared,
            context,
            FieldScope::Ordinary,
            ScopeRead::Field,
        );
        if field == FieldScope::Bypass {
            self.shared.suspend_secure();
            self.shared.tested.set(Some(TestedKey {
                message,
                decision: KeyTest::Passed,
                field,
            }));
            return Ok(false);
        }
        let key = translate(w, l);
        let starter = key.as_ref().is_some_and(|key| is_starter(w, key));
        let connection = key
            .as_ref()
            .map(|key| self.shared.connect_for_key(key, starter, false));
        let engine_owns = key.as_ref().is_some_and(|k| {
            (starter_virtual_key(w.0 as u32)
                || k.special != SpecialKey::None as i32
                || ipc::frontend::is_keypad(k)
                || ipc::frontend::is_conversion_control(k))
                && self.shared.engine_owns(k)
        });
        let outage_starter = self.shared.outage_scope() && starter;
        let test = if engine_owns {
            if outage_starter {
                KeyTest::ConnectedStarter
            } else {
                KeyTest::Engine
            }
        } else if outage_starter && self.shared.can_start_offline() {
            KeyTest::OfflineStarter {
                handshake_failed: connection == Some(Connection::HandshakeFailed),
            }
        } else {
            // An unconsumed key may never reach Down. Observe it once using
            // the connection and learning policy already checked here.
            let mut claimed = false;
            if let Some(key) = key
                && !self.shared.can_start_offline()
            {
                if refresh_scope(&self.shared, context, field, ScopeRead::Surrounding)
                    == FieldScope::Bypass
                {
                    self.shared.suspend_secure();
                } else {
                    let configurable = (ipc::frontend::is_plain_space(&key)
                        || ipc::frontend::is_keypad(&key))
                    .then(|| key.clone());
                    self.shared.send_key(context, key, Delivery::Passed);
                    // The observation edited nothing. If the setting changed,
                    // Down can deliver this same press once under the new policy.
                    claimed = configurable.is_some_and(|key| self.shared.engine_owns(&key));
                }
            }
            if claimed {
                KeyTest::Engine
            } else {
                KeyTest::Passed
            }
        };
        self.shared.tested.set(Some(TestedKey {
            message,
            decision: test,
            field,
        }));
        Ok(test != KeyTest::Passed)
    }
    fn key_down(&self, context: Ref<ITfContext>, w: WPARAM, l: LPARAM) -> Result<bool> {
        let previous = self.shared.tested.take();
        if !self.shared.busy() {
            self.refresh_button();
        }
        if let Some(command) = input_mode::physical(w.0) {
            if l.0 & (1 << 30) == 0 {
                self.set_input_mode(command, context.as_ref())?;
            }
            return Ok(true);
        }
        if !self.shared.japanese.get() && !self.shared.mode_queued.get() {
            return Ok(false);
        }
        let context = context.ok()?;
        let message = KeyMessage::current(context, w, l);
        let test = previous.filter(|prior| prior.message == message);
        if test.is_some_and(|key| key.decision == KeyTest::Passed) {
            return Ok(false);
        }
        let consumed = if self.shared.busy() {
            translate(w, l).is_some_and(|key| {
                let (owns, field) = self.nested_key(context, w, &key);
                if field == FieldScope::Bypass || (!owns && test.is_none()) {
                    return false;
                }
                self.shared.enqueue(Action::Key {
                    context: context.clone(),
                    starter: is_starter(w, &key),
                    key,
                    field: test.map_or(field, |t| t.field.min(field)),
                });
                true
            })
        } else {
            // The first scope read can pump another key before we have an
            // Editing or a reply policy. Drain on every exit, including refusal.
            self.shared.dispatching.set(true);
            let consumed = self.process_key(context, w, l, test);
            self.shared.drain();
            consumed
        };
        Ok(consumed)
    }
    fn nested_key(&self, context: &ITfContext, w: WPARAM, key: &Key) -> (bool, FieldScope) {
        let same = self.shared.context.borrow().as_ref() == Some(context);
        let editing = self.shared.active_edit().filter(|e| e.context == *context);
        let field = if let Some(edit) = &editing {
            edit.field
        } else {
            // A different store may already grant reads. If it is still locked,
            // require a successful scope read at delivery.
            query_scope(
                None,
                self.shared.tid.get(),
                context,
                FieldScope::Ordinary,
                ScopeRead::Field,
            )
            .unwrap_or(FieldScope::Private)
        };
        let owns = if field == FieldScope::Bypass {
            false
        } else if self.shared.mode_queued.get() {
            true
        } else if self.shared.has_queued_starter(context) {
            ipc::KeyPolicySummary {
                enabled: true,
                composing: true,
                ..self.shared.routing_policy().unwrap_or_default()
            }
            .would_consume(key)
        } else {
            match editing {
                Some(e) if e.active() => e.policy.get().would_consume(key),
                None if same => self
                    .shared
                    .client
                    .try_borrow()
                    .ok()
                    .and_then(|slot| {
                        slot.as_ref()
                            .map(|client| client.would_consume(key, Privacy::Unknown))
                    })
                    .unwrap_or_else(|| is_starter(w, key)),
                // A different document starts idle. Use the known settings
                // but never inherit another document's composition.
                _ => {
                    is_starter(w, key)
                        || ((ipc::frontend::is_plain_space(key) || ipc::frontend::is_keypad(key))
                            && self.shared.routing_policy().is_some_and(|policy| {
                                ipc::KeyPolicySummary {
                                    composing: false,
                                    ..policy
                                }
                                .would_consume(key)
                            }))
                }
            }
        };
        (owns, field)
    }

    fn set_input_mode(
        &self,
        command: input_mode::Command,
        context: Option<&ITfContext>,
    ) -> Result<()> {
        if self.shared.busy() {
            self.shared.enqueue(Action::Mode {
                context: context.cloned(),
                tip: self.to_object(),
                command,
            });
            Ok(())
        } else {
            self.apply_input_mode(command, context)
        }
    }

    fn process_key(
        &self,
        context: &ITfContext,
        w: WPARAM,
        l: LPARAM,
        tested: Option<TestedKey>,
    ) -> bool {
        let test = tested.map(|key| key.decision);
        let offline_claim = matches!(test, Some(KeyTest::OfflineStarter { .. }));
        let claimed = offline_claim || test == Some(KeyTest::ConnectedStarter);
        let epoch = self.shared.focus_epoch.get();
        let key = translate(w, l);
        let starter = key.as_ref().is_some_and(|key| is_starter(w, key));
        if starter {
            self.shared
                .dispatching_starter
                .replace(Some((epoch, context.clone())));
        }
        let refresh = |limit| {
            let field = try_refresh_scope(&self.shared, context, limit, ScopeRead::Surrounding);
            if !self.shared.focus_current(Some(context), epoch) {
                return Err(false);
            }
            match field {
                Some(field) if field != FieldScope::Bypass => Ok(field),
                blocked => {
                    self.shared.suspend_secure();
                    // A confirmed bypass also releases a starter claimed during an outage.
                    Err(blocked.is_none() && offline_claim)
                }
            }
        };
        let field = match refresh(tested.map_or(FieldScope::Ordinary, |key| key.field)) {
            Ok(field) => field,
            Err(consumed) => return consumed,
        };
        if offline_claim && !self.shared.outage_scope() {
            return true;
        }
        let Some(key) = key else {
            return offline_claim;
        };
        if test
            == Some(KeyTest::OfflineStarter {
                handshake_failed: true,
            })
            && self.shared.can_start_offline()
        {
            // Test already waited for Hello. Check only for a missing pipe.
            drop(self.shared.try_open_pipe(true));
            self.shared.report_outage(context);
            return true;
        }
        let connection = self.shared.connect_for_key(&key, starter, true);
        if connection == Connection::Attached {
            // The welcome supplied the app learning policy for this first key.
            if let Err(consumed) = refresh(field) {
                return consumed;
            }
            if offline_claim && !self.shared.outage_scope() {
                return true;
            }
        }
        let eligible = starter && self.shared.outage_scope();
        if self.shared.can_start_offline() {
            if eligible {
                self.shared.report_outage(context);
            }
            return claimed || eligible;
        }
        let delivery = if eligible {
            Delivery::Starter
        } else {
            Delivery::Down
        };
        let consumed = self
            .shared
            .send_key(context, key, delivery)
            .unwrap_or(claimed);
        consumed || offline_claim || (claimed && connection == Connection::Attached)
    }
}
impl Shared {
    fn send_key(
        self: &Rc<Self>,
        context: &ITfContext,
        key: Key,
        delivery: Delivery,
    ) -> Option<bool> {
        let observed = self.observed.try_borrow().ok()?.clone();
        self.with_client(context, |client, doc| {
            self.stop_refinement();
            let connected = client.is_connected();
            let claimed_in_queue = matches!(delivery, Delivery::Queued) && self.outage_scope();
            let drop_on_loss = claimed_in_queue
                || (matches!(delivery, Delivery::Starter)
                    && client.would_consume(&key, Privacy::Unknown));
            if matches!(delivery, Delivery::Queued) && is_enter(&key) {
                doc.purpose = EditPurpose::QueuedEnter;
            }
            if matches!(delivery, Delivery::Down | Delivery::Starter) {
                self.sent.set(self.sent.get().wrapping_add(1));
            }
            let result = if matches!(delivery, Delivery::Down)
                && (key.special == SpecialKey::Space as i32 || ipc::frontend::is_keypad(&key))
            {
                // A host can deliver Down without Test. Preserve the same
                // pass-through rule for modifiers and older engines.
                client.deliver_result(key, observed, doc)
            } else {
                client.key_result(key, observed, matches!(delivery, Delivery::Passed), doc)
            };
            // Candidates of a lost session cannot be chosen any more.
            let held = client.is_held();
            if held {
                self.hide();
            }
            // KeyDown already returned TRUE for a queued key. A decline or
            // rejected document edit must reach the queue's discard notice.
            if matches!(delivery, Delivery::Queued)
                && (result == Some(false) || client.edit_rejected())
            {
                return Some(false);
            }
            if connected && client.is_connected() && result.is_some() && !held {
                // A handshake alone cannot tell whether the engine can process keys.
                if let Ok(mut hint) = self.mode_hint.try_borrow_mut() {
                    hint.take_if(|h| h.outage_shown_at.is_some());
                }
            } else if drop_on_loss && (result.is_none() && !held || claimed_in_queue && held) {
                // A missing pipe may need the supervisor. Leave the next Hello
                // for the next key, even if the stalled peer still accepts opens.
                drop(self.try_open_pipe(true));
                if claimed_in_queue && doc.editing.leaving.get() {
                    return Some(false);
                }
                self.report_outage(context);
                return Some(true);
            }
            result.or(held.then_some(true))
        })?
    }
    fn report_outage(&self, context: &ITfContext) {
        const REPEAT_AFTER: Duration = Duration::from_secs(10);
        if !self.show_mode_hint.get()
            || self
                .mode_hint
                .try_borrow()
                .ok()
                .and_then(|hint| hint.as_ref()?.outage_shown_at)
                .is_some_and(|shown| shown.elapsed() < REPEAT_AFTER)
        {
            return;
        }
        // An engine that is starting is soon there. Another program in its
        // place stays: this host keeps the text service that it has loaded,
        // and only a host that is opened again loads the one installed now.
        let reopen = self
            .refused_since
            .get()
            .is_some_and(|since| since.elapsed() >= REPEAT_AFTER);
        let hint = mode_hint::Hint::for_outage(context, self.tid.get(), reopen);
        if let Ok(hint) = hint
            && let Ok(mut previous) = self.mode_hint.try_borrow_mut()
        {
            *previous = Some(hint);
        }
    }
}
impl ITfThreadMgrEventSink_Impl for Tip_Impl {
    fn OnInitDocumentMgr(&self, _: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }
    fn OnUninitDocumentMgr(&self, document: Ref<ITfDocumentMgr>) -> Result<()> {
        self.shared.guarded_or(
            || Ok(()),
            || {
                self.reset_document(document.as_ref());
                Ok(())
            },
        )
    }
    fn OnSetFocus(
        &self,
        focused: Ref<ITfDocumentMgr>,
        previous: Ref<ITfDocumentMgr>,
    ) -> Result<()> {
        self.shared
            .guarded_or(|| Ok(()), || self.document_focus(focused, previous))
    }
    fn OnPushContext(&self, context: Ref<ITfContext>) -> Result<()> {
        self.shared
            .guarded_or(|| Ok(()), || self.context_pushed(context))
    }
    fn OnPopContext(&self, context: Ref<ITfContext>) -> Result<()> {
        self.shared
            .guarded_or(|| Ok(()), || self.context_popped(context))
    }
}
impl Tip_Impl {
    fn document_focus(
        &self,
        focused: Ref<ITfDocumentMgr>,
        previous: Ref<ITfDocumentMgr>,
    ) -> Result<()> {
        if let Some(edit) = self.shared.active_edit() {
            let current = if edit.leaving.get() {
                edit.destination.borrow().clone()
            } else {
                edit.manager.borrow().clone()
            };
            if focused.as_ref() != current.as_ref()
                && (previous.is_none()
                    || previous.as_ref() == current.as_ref()
                    || current.is_none())
            {
                self.shared.reset();
                edit.destination.replace(focused.cloned());
            }
        } else if previous.is_none()
            && let Some(focused) = focused.as_ref()
        {
            if self.shared.document_manager().as_ref() != Some(focused) {
                self.shared.reset();
            }
        } else if previous.as_ref() != focused.as_ref() {
            self.reset_document(previous.as_ref());
        }
        Ok(())
    }
    fn context_pushed(&self, context: Ref<ITfContext>) -> Result<()> {
        let manager = context
            .as_ref()
            .and_then(|c| unsafe { c.GetDocumentMgr().ok() });
        self.reset_document(manager.as_ref());
        Ok(())
    }
    fn context_popped(&self, context: Ref<ITfContext>) -> Result<()> {
        let leaving = self.shared.active_edit().filter(|e| e.leaving.get());
        if let Some(edit) = leaving {
            let manager = context
                .as_ref()
                .and_then(|c| unsafe { c.GetDocumentMgr().ok() });
            if manager.is_some() && manager == *edit.destination.borrow() {
                self.shared.reset();
            }
        } else if self
            .shared
            .context
            .borrow()
            .as_ref()
            .is_none_or(|c| Some(c) == context.as_ref())
        {
            self.shared.reset();
        }
        Ok(())
    }
    fn reset_document(&self, previous: Option<&ITfDocumentMgr>) {
        let leaving = self.shared.active_edit().filter(|e| e.leaving.get());
        if let Some(edit) = leaving {
            if previous.is_some() && edit.destination.borrow().as_ref() == previous {
                self.shared.reset();
            }
        } else if self.shared.context.borrow().is_none()
            || self.shared.document_manager().as_ref() == previous
        {
            self.shared.reset();
        }
    }
}
impl Shared {
    fn document_manager(&self) -> Option<ITfDocumentMgr> {
        let editing = self
            .editing
            .borrow()
            .as_ref()
            .and_then(|e| e.manager.borrow().clone());
        let context = self.context.borrow().clone();
        editing.or_else(|| context.and_then(|c| unsafe { c.GetDocumentMgr().ok() }))
    }
}
impl ITfCompositionSink_Impl for Tip_Impl {
    fn OnCompositionTerminated(&self, cookie: u32, composition: Ref<ITfComposition>) -> Result<()> {
        self.shared.guarded_or(
            || Ok(()),
            || {
                self.shared
                    .composition_terminated(cookie, composition, None);
                Ok(())
            },
        )
    }
}
impl ITfDisplayAttributeProvider_Impl for Tip_Impl {
    fn EnumDisplayAttributeInfo(&self) -> Result<IEnumTfDisplayAttributeInfo> {
        guarded(|| Ok(attributes::Enumerator::new().into()))
    }
    fn GetDisplayAttributeInfo(&self, guid: *const GUID) -> Result<ITfDisplayAttributeInfo> {
        guarded(|| {
            let guid = unsafe { guid.as_ref() }.ok_or(E_INVALIDARG)?;
            attributes::Attribute::lookup(*guid)
        })
    }
}
#[implement(ITfCompositionSink)]
struct CompositionObserver {
    shared: Weak<Shared>,
    generation: u64,
    _guard: ModuleGuard,
}
impl ITfCompositionSink_Impl for CompositionObserver_Impl {
    fn OnCompositionTerminated(&self, cookie: u32, composition: Ref<ITfComposition>) -> Result<()> {
        guarded_or(
            || Ok(()),
            || {
                if let Some(shared) = self.shared.upgrade() {
                    shared.composition_terminated(cookie, composition, Some(self.generation));
                }
                Ok(())
            },
        )
    }
}

struct LayoutSubscription {
    source: ITfSource,
    cookie: u32,
    observer: windows_core::ComObject<LayoutObserver>,
}

impl Drop for LayoutSubscription {
    fn drop(&mut self) {
        // A read session already queued by TSF can outlive UnadviseSink.
        self.observer.active.set(false);
        let result = unsafe { self.source.UnadviseSink(self.cookie) };
        #[cfg(test)]
        if result.is_ok() {
            host::LAYOUT_UNADVISES.set(host::LAYOUT_UNADVISES.get() + 1);
        }
        let _ = result;
    }
}

impl Shared {
    fn watch_layout(self: &Rc<Self>, context: &ITfContext) -> Result<()> {
        let generation = self.composition_generation.get();
        if self
            .layout
            .borrow()
            .as_ref()
            .is_some_and(|s| s.observer.generation == generation)
        {
            return Ok(());
        }
        self.layout.take();
        let source: ITfSource = context.cast()?;
        let observer = windows_core::ComObject::new(LayoutObserver {
            shared: Rc::downgrade(self),
            generation,
            active: Cell::new(true),
            reading: Cell::new(false),
            _guard: ModuleGuard::new(),
        });
        let sink: ITfTextLayoutSink = observer.to_interface();
        let cookie = unsafe { source.AdviseSink(&ITfTextLayoutSink::IID, &sink)? };
        #[cfg(test)]
        host::LAYOUT_ADVISES.set(host::LAYOUT_ADVISES.get() + 1);
        self.layout.replace(Some(LayoutSubscription {
            source,
            cookie,
            observer,
        }));
        Ok(())
    }
}

/// The window of this thread that has the input focus.
fn focused_window() -> HWND {
    #[cfg(test)]
    if let Some(window) = host::FOCUSED.get() {
        return window;
    }
    unsafe { GetFocus() }
}

#[derive(Clone, Copy, Default)]
enum CandidateAnchor {
    Text(RECT),
    View(RECT),
    #[default]
    Pending,
}

impl CandidateAnchor {
    fn read(view: Option<&ITfContextView>, cookie: u32, range: &ITfRange) -> Self {
        let Some(view) = view else {
            return Self::Pending;
        };
        let mut rect = RECT::default();
        let mut clipped = BOOL::default();
        if unsafe { view.GetTextExt(cookie, range, &mut rect, &mut clipped) }.is_ok()
            && rect.bottom > rect.top
        {
            return Self::Text(rect);
        }
        // TSF can have a focused document without a Win32 focus window.
        if focused_window().is_invalid()
            && let Ok(bounds) = unsafe { view.GetScreenExt() }
            && bounds.bottom > bounds.top
            && bounds.right > bounds.left
        {
            let x = bounds.left.midpoint(bounds.right);
            let y = bounds.top.midpoint(bounds.bottom);
            return Self::View(RECT {
                left: x,
                top: y,
                right: x,
                bottom: y,
            });
        }
        Self::Pending
    }

    fn position(self) -> RECT {
        match self {
            Self::Text(rect) | Self::View(rect) => rect,
            Self::Pending => mode_hint::input_rect(),
        }
    }
}

#[implement(ITfTextLayoutSink, ITfEditSession)]
struct LayoutObserver {
    shared: Weak<Shared>,
    generation: u64,
    active: Cell<bool>,
    reading: Cell<bool>,
    _guard: ModuleGuard,
}

impl ITfTextLayoutSink_Impl for LayoutObserver_Impl {
    fn OnLayoutChange(
        &self,
        context: Ref<ITfContext>,
        code: TfLayoutCode,
        _: Ref<ITfContextView>,
    ) -> Result<()> {
        guarded_or(
            || Ok(()),
            || {
                if code != TF_LC_DESTROY {
                    self.request_position(context.as_ref());
                }
                Ok(())
            },
        )
    }
}

impl ITfEditSession_Impl for LayoutObserver_Impl {
    fn DoEditSession(&self, cookie: u32) -> Result<()> {
        guarded(|| {
            if !self.active.get() || self.reading.replace(true) {
                return Ok(());
            }
            self.update_position(cookie);
            self.reading.set(false);
            Ok(())
        })
    }
}

impl LayoutObserver_Impl {
    fn request_position(&self, context: Option<&ITfContext>) {
        if self.active.get()
            && !self.reading.get()
            && let Some(shared) = self.shared.upgrade()
            && let Some(context) = context
            && shared
                .context
                .try_borrow()
                .is_ok_and(|c| c.as_ref() == Some(context))
        {
            let edit: ITfEditSession = self.to_interface();
            let _ = unsafe {
                context.RequestEditSession(shared.tid.get(), &edit, TF_ES_READ | TF_ES_ASYNC)
            };
        }
    }
}

impl LayoutObserver {
    fn update_position(&self, cookie: u32) -> Option<()> {
        let shared = self.shared.upgrade()?;
        let context = shared.context.try_borrow().ok()?.clone()?;
        let composition = shared.composition.try_borrow().ok()?.clone()?;
        let current = || {
            self.active.get()
                && shared.composition_generation.get() == self.generation
                && shared.active_edit().is_none_or(|e| e.active())
        };
        if !shared.focused(&context) || !current() {
            return None;
        }
        let range = unsafe { composition.GetRange() }.ok()?;
        let view = unsafe { context.GetActiveView() }.ok();
        let anchor = CandidateAnchor::read(view.as_ref(), cookie, &range);
        if !current() {
            return None;
        }
        if let (CandidateAnchor::Text(before), CandidateAnchor::Text(after)) =
            (shared.anchor.replace(anchor), anchor)
            && before == after
        {
            return Some(());
        }
        // Only move the popup. Re-publishing the page would notify UILess
        // hosts and restart the timer for live conversion or refinement.
        if shared.ui_native.get() && !shared.busy() {
            let page = shared.page.try_borrow().ok()?.clone();
            if !page.items.is_empty() {
                let mut window = shared.window.try_borrow_mut().ok()?;
                let _ = window.as_mut()?.show(&page, anchor.position());
            }
        }
        Some(())
    }
}

fn is_enter(key: &Key) -> bool {
    key.special == SpecialKey::Enter as i32 && key.modifiers == 0 && key.text.is_empty()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditPurpose {
    Key,
    QueuedEnter,
    Preview,
    Finish,
}

struct NativeDocument<'a> {
    purpose: EditPurpose,
    editing: &'a Editing,
    shared: Rc<Shared>,
}
impl Editing {
    fn attached(&self) -> bool {
        let Some(document) = self.manager.borrow().clone() else {
            return false;
        };
        // A pushed context can cover ours. Finish the original mark if its
        // context is still on that stack, even though it no longer has focus.
        unsafe {
            if document.GetTop().as_ref() == Ok(&self.context) {
                return true;
            }
            let Ok(contexts) = document.EnumContexts() else {
                return false;
            };
            let mut slot = [None];
            let mut fetched = 0;
            while contexts.Next(&mut slot, &mut fetched).is_ok() && fetched == 1 {
                if slot[0].take().as_ref() == Some(&self.context) {
                    return true;
                }
            }
            false
        }
    }
}

impl NativeDocument<'_> {
    fn request_preview(
        &self,
        client: Client<SessionPipe>,
        page: &ipc::CandidatePage,
        generation: u64,
        expired: bool,
    ) -> Option<(Client<SessionPipe>, PreviewOutcome)> {
        // A preview advances the engine revision. Don't request it until
        // the store has granted the very lock used to apply it.
        let edit = windows_core::ComObject::new(PreviewEdit {
            shared: self.shared.clone(),
            page: page.clone(),
            generation,
            expired,
            client: RefCell::new(Some(client)),
            outcome: RefCell::default(),
            _guard: ModuleGuard::new(),
        });
        // The host can reenter and even return an error after the callback
        // completed. Only the callback knows whether a poll was sent.
        let _ = unsafe {
            self.editing.context.RequestEditSession(
                self.shared.tid.get(),
                &edit.to_interface::<ITfEditSession>(),
                TF_ES_SYNC | TF_ES_READWRITE,
            )
        };
        Some((edit.client.take()?, edit.outcome.take()))
    }
    fn end_owned(&self, reading: Option<&str>) -> bool {
        if self.editing.terminated.get() {
            return true;
        }
        let Some(composition) = self.shared.composition.borrow_mut().take() else {
            return true;
        };
        // A text service that was given up leaves the text as it is shown.
        let finish = reading
            .filter(|_| !self.shared.stopped.get())
            .map(|r| (ipc::surface(&self.shared.preedit.borrow()), r.to_owned()));
        EndEdit::request(
            &self.editing.context,
            self.shared.tid.get(),
            composition,
            finish,
        )
    }
}
impl Document for NativeDocument<'_> {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        if self.editing.terminated.get()
            || (self.editing.leaving.get()
                && ((self.purpose != EditPurpose::Finish
                    && self.shared.departing.borrow().is_none())
                    || !self.editing.attached()))
            || self.shared.field.get() == FieldScope::Bypass
        {
            return false;
        }
        // TSF can call TestKeyDown from StartComposition, before apply returns.
        self.shared.dispatching_starter.take();
        self.editing
            .policy
            .set(reply.key_policy.unwrap_or_default());
        if self.purpose == EditPurpose::Finish
            && reply.commit.as_ref().is_none_or(|c| c.value.is_empty())
        {
            // An empty Enter reply must not delete the mark. Reject this
            // reply and finish only the previously acknowledged reading.
            let reading = ipc::reading(&self.shared.preedit.borrow());
            self.finish_reading(&reading);
            return false;
        }
        if reply.commit.is_none()
            && reply.preedit.as_ref().is_none_or(|p| p.segments.is_empty())
            && self
                .shared
                .composition
                .try_borrow()
                .is_ok_and(|c| c.is_none())
        {
            if let Some(page) = &reply.candidates {
                self.shared.show(page);
            } else {
                self.shared.hide();
            }
            return true;
        }
        let edit: ITfEditSession = ApplyEdit {
            shared: self.shared.clone(),
            context: self.editing.context.clone(),
            purpose: self.purpose,
            reply: reply.clone(),
            _guard: ModuleGuard::new(),
        }
        .into();
        let success = unsafe {
            self.editing.context.RequestEditSession(
                self.shared.tid.get(),
                &edit,
                TF_ES_SYNC | TF_ES_READWRITE,
            )
        }
        .is_ok_and(|hr| hr == S_OK);
        if self.editing.terminated.get() {
            return success;
        }
        if self.editing.leaving.get() && success {
            // A queued click on the departing field still needs the acknowledged page.
            self.shared
                .page
                .replace(reply.candidates.clone().unwrap_or_default());
        } else if success {
            if let Some(page) = &reply.candidates {
                self.shared.show(page);
            } else {
                self.shared.hide();
            }
        } else {
            self.end_owned(None);
            *self.shared.preedit.borrow_mut() = Preedit::default();
            self.shared.hide();
        }
        success
    }
    fn finish_reading(&mut self, reading: &str) -> bool {
        let writable = self.shared.field.get() != FieldScope::Bypass;
        let surface;
        let text = if self.purpose == EditPurpose::QueuedEnter {
            surface = ipc::surface(&self.shared.preedit.borrow());
            &surface
        } else {
            reading
        };
        self.end_owned(writable.then_some(text)) && writable
    }
}
#[implement(ITfEditSession)]
struct EndEdit {
    composition: ITfComposition,
    finish: Option<(String, String)>,
    _guard: ModuleGuard,
}
impl EndEdit {
    fn request(
        context: &ITfContext,
        tid: u32,
        composition: ITfComposition,
        finish: Option<(String, String)>,
    ) -> bool {
        let end = |mode, finish| {
            let edit: ITfEditSession = Self {
                composition: composition.clone(),
                finish,
                _guard: ModuleGuard::new(),
            }
            .into();
            unsafe { context.RequestEditSession(tid, &edit, mode | TF_ES_READWRITE) }
        };
        let success = end(TF_ES_SYNC, finish).is_ok_and(|hr| hr == S_OK);
        if !success {
            // Only end the original mark on a deferred grant. A later key may
            // already own another mark, and the host may have changed the text.
            let _ = end(TF_ES_ASYNC, None);
        }
        success
    }
}
impl ITfEditSession_Impl for EndEdit_Impl {
    // Runs for a text service that was given up as well: this ends its mark.
    fn DoEditSession(&self, cookie: u32) -> Result<()> {
        guarded(|| self.end(cookie))
    }
}
impl EndEdit {
    fn end(&self, cookie: u32) -> Result<()> {
        if let Ok(range) = unsafe { self.composition.GetRange() } {
            // The store may change its scope after releasing the read lock,
            // including while the frontend is waiting for a commit.
            if let Some((surface, reading)) = &self.finish
                && unsafe { range.GetContext() }
                    .and_then(|context| classify_field(&context, cookie, &range))
                    .is_ok_and(|field| field != FieldScope::Bypass)
                && range_matches(&range, cookie, surface)
            {
                if surface != reading {
                    unsafe {
                        range.SetText(cookie, 0, &reading.encode_utf16().collect::<Vec<_>>())?
                    };
                }
                return end_at_caret(&self.composition, &range, cookie);
            }
            clear_display_attribute(&range, cookie);
        }
        unsafe { self.composition.EndComposition(cookie) }
    }
}
fn range_matches(range: &ITfRange, cookie: u32, surface: &str) -> bool {
    // An extra unit distinguishes an exact match from a matching prefix.
    let expected: Vec<_> = surface.encode_utf16().collect();
    let mut actual = vec![0; expected.len() + 1];
    let mut count = 0;
    unsafe { range.GetText(cookie, 0, &mut actual, &mut count) }.is_ok()
        && actual.get(..count as usize) == Some(expected.as_slice())
}
#[derive(Default)]
enum PreviewOutcome {
    #[default]
    Skipped,
    Unchanged,
    Show(ipc::CandidatePage),
    Hide,
}

#[implement(ITfEditSession)]
struct PreviewEdit {
    shared: Rc<Shared>,
    page: ipc::CandidatePage,
    generation: u64,
    expired: bool,
    client: RefCell<Option<Client<SessionPipe>>>,
    outcome: RefCell<PreviewOutcome>,
    _guard: ModuleGuard,
}

impl ITfEditSession_Impl for PreviewEdit_Impl {
    fn DoEditSession(&self, cookie: u32) -> Result<()> {
        self.shared.guarded(|| self.poll(cookie))
    }
}
impl PreviewEdit {
    fn poll(&self, cookie: u32) -> Result<()> {
        let mut outcome = self.outcome.try_borrow_mut().map_err(|_| failure())?;
        let mut slot = self.client.try_borrow_mut().map_err(|_| failure())?;
        let client = slot.as_mut().ok_or_else(failure)?;
        let editing = self.shared.editing.borrow().clone().ok_or_else(failure)?;
        if !matches!(*outcome, PreviewOutcome::Skipped) || !editing.active() {
            return Err(failure());
        }
        let mark = self
            .shared
            .composition
            .borrow()
            .clone()
            .ok_or_else(failure)?;
        let range = unsafe { mark.GetRange()? };
        let field = classify_field(&editing.context, cookie, &range)?;
        if !editing.active()
            || self.shared.composition_generation.get() != self.generation
            || *self.shared.page.borrow() != self.page
        {
            return Err(failure());
        }
        if field != FieldScope::Ordinary {
            self.shared.field.set(field);
            return Err(failure());
        }
        let mut doc = PreviewDocument {
            shared: &self.shared,
            editing: &editing,
            cookie,
            page: None,
        };
        *outcome = match client.poll_with_preview(&self.page, &mut doc) {
            Ok(PreviewPoll::Applied) => PreviewOutcome::Show(doc.page.unwrap_or_default()),
            Ok(other) => other
                .page_to_show(&self.page, self.expired)
                .map_or(PreviewOutcome::Unchanged, PreviewOutcome::Show),
            Err(_) => PreviewOutcome::Hide,
        };
        Ok(())
    }
}

struct PreviewDocument<'a> {
    shared: &'a Rc<Shared>,
    editing: &'a Editing,
    cookie: u32,
    page: Option<ipc::CandidatePage>,
}
impl Document for PreviewDocument<'_> {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        if !self.editing.active() {
            return false;
        }
        self.editing
            .policy
            .set(reply.key_policy.unwrap_or_default());
        let edit = ApplyEdit {
            shared: self.shared.clone(),
            context: self.editing.context.clone(),
            purpose: EditPurpose::Preview,
            reply: reply.clone(),
            _guard: ModuleGuard::new(),
        };
        if edit.write(self.cookie).is_err() {
            return false;
        }
        self.page.clone_from(&reply.candidates);
        true
    }
    fn finish_reading(&mut self, _: &str) -> bool {
        false
    }
}

#[implement(ITfEditSession)]
struct ApplyEdit {
    shared: Rc<Shared>,
    context: ITfContext,
    purpose: EditPurpose,
    reply: KeyReply,
    _guard: ModuleGuard,
}
impl ITfEditSession_Impl for ApplyEdit_Impl {
    fn DoEditSession(&self, cookie: u32) -> Result<()> {
        self.shared.guarded(|| self.write(cookie))
    }
}
impl ApplyEdit {
    fn write(&self, cookie: u32) -> Result<()> {
        // The host can edit a mark without ending it, even during a disconnect.
        // Check the last displayed spelling under the write lock, before any
        // replacement or deletion. A new mark after a commit has no prior text.
        let mark = self.shared.composition.borrow().clone();
        if let Some(mark) = mark {
            let range = unsafe { mark.GetRange()? };
            if self.purpose == EditPurpose::Finish
                && classify_field(&self.context, cookie, &range)? < self.shared.field.get()
            {
                return Err(TF_E_COMPOSITION_REJECTED.into());
            }
            let surface = ipc::surface(&self.shared.preedit.borrow());
            if !range_matches(&range, cookie, &surface) {
                return Err(TF_E_COMPOSITION_REJECTED.into());
            }
        } else if matches!(self.purpose, EditPurpose::Preview | EditPurpose::Finish) {
            return Err(TF_E_COMPOSITION_REJECTED.into());
        }
        if let Some(commit) = &self.reply.commit {
            write_composition(&self.shared, &self.context, cookie, &commit.value, true)?;
        }
        let preedit = self.reply.preedit.clone().unwrap_or_default();
        let text = ipc::surface(&preedit);
        if !text.is_empty() {
            let range = write_composition(&self.shared, &self.context, cookie, &text, false)?;
            // Styling is best effort once SetText succeeds.
            let _ = attributes::apply(&self.shared, &self.context, cookie, &range, &preedit);
            if self.shared.composition_was_terminated() {
                return Ok(());
            }
            // SetText succeeded. Layout and selection are best effort.
            let _ = set_preedit_caret(&self.context, &range, cookie, preedit.cursor_utf16);
            // The store may announce layout before RequestEditSession returns.
            if self
                .reply
                .candidates
                .as_ref()
                .is_some_and(|p| !p.items.is_empty())
            {
                let _ = self.shared.watch_layout(&self.context);
            }
            let view = unsafe { self.context.GetActiveView() }.ok();
            self.shared
                .anchor
                .set(CandidateAnchor::read(view.as_ref(), cookie, &range));
            self.shared.owner.set(
                view.and_then(|v| unsafe { v.GetWnd() }.ok())
                    .unwrap_or_default(),
            );
        } else if self.reply.commit.is_none() {
            let composition = self.shared.composition.borrow().clone();
            if let Some(composition) = composition {
                unsafe {
                    let range = composition.GetRange()?;
                    range.SetText(cookie, 0, &[])?;
                    if !self.shared.composition_was_terminated() {
                        clear_display_attribute(&range, cookie);
                        composition.EndComposition(cookie)?;
                    }
                }
                self.shared.composition.borrow_mut().take();
            }
        }
        if let Ok(mut current) = self.shared.preedit.try_borrow_mut() {
            *current = preedit;
        }
        Ok(())
    }
}
fn set_preedit_caret(
    context: &ITfContext,
    range: &ITfRange,
    cookie: u32,
    cursor: u32,
) -> Result<()> {
    unsafe {
        let caret = range.Clone()?;
        caret.Collapse(cookie, TF_ANCHOR_START)?;
        let mut shifted = 0;
        caret.ShiftStart(cookie, cursor as i32, &mut shifted, std::ptr::null())?;
        caret.Collapse(cookie, TF_ANCHOR_START)?;
        set_caret(context, cookie, caret)
    }
}

// EndComposition can leave the display property on unchanged text. A host
// that refuses the property edit must still get the composition end.
fn clear_display_attribute(range: &ITfRange, cookie: u32) {
    if let Ok(context) = unsafe { range.GetContext() }
        && let Ok(property) = unsafe { context.GetProperty(&GUID_PROP_ATTRIBUTE) }
    {
        let _ = unsafe { property.Clear(cookie, range) };
    }
}

fn end_at_caret(composition: &ITfComposition, range: &ITfRange, cookie: u32) -> Result<()> {
    unsafe {
        // SetText can move the selection back to the start. Keep the endpoint
        // across EndComposition even when the host refuses to move the caret.
        let caret = range.Clone().and_then(|r| {
            r.Collapse(cookie, TF_ANCHOR_END)?;
            Ok(r)
        });
        clear_display_attribute(range, cookie);
        composition.EndComposition(cookie)?;
        if let Ok(caret) = caret
            && let Ok(context) = range.GetContext()
        {
            let _ = set_caret(&context, cookie, caret);
        }
        Ok(())
    }
}

fn set_caret(context: &ITfContext, cookie: u32, caret: ITfRange) -> Result<()> {
    let mut selection = TF_SELECTION {
        range: std::mem::ManuallyDrop::new(Some(caret)),
        style: TF_SELECTIONSTYLE {
            ase: TF_AE_NONE,
            fInterimChar: false.into(),
        },
    };
    unsafe {
        let result = context.SetSelection(cookie, std::slice::from_ref(&selection));
        std::mem::ManuallyDrop::drop(&mut selection.range);
        result
    }
}
fn write_composition(
    shared: &Rc<Shared>,
    context: &ITfContext,
    cookie: u32,
    text: &str,
    commit: bool,
) -> Result<ITfRange> {
    if shared.composition_was_terminated() {
        return Err(TF_E_COMPOSITION_REJECTED.into());
    }
    let existing = shared.composition.try_borrow().ok().and_then(|c| c.clone());
    let composition = if let Some(c) = existing {
        c
    } else {
        let insert = context.cast::<ITfInsertAtSelection>()?;
        let range = unsafe { insert.InsertTextAtSelection(cookie, TF_IAS_QUERYONLY, &[])? };
        let owner = context.cast::<ITfContextComposition>()?;
        let generation = shared.composition_generation.get().wrapping_add(1);
        shared.composition_generation.set(generation);
        let observer: ITfCompositionSink = CompositionObserver {
            shared: Rc::downgrade(shared),
            generation,
            _guard: ModuleGuard::new(),
        }
        .into();
        // A veto returns S_OK with a null interface. windows-rs represents
        // that as an Error with a success code, which cannot cross a COM sink.
        shared.starting_composition.set(true);
        let started = unsafe { owner.StartComposition(cookie, &range, &observer) };
        shared.starting_composition.set(false);
        let c = started.map_err(|e| {
            if e.code().is_ok() {
                TF_E_COMPOSITION_REJECTED.into()
            } else {
                e
            }
        })?;
        if shared.composition_was_terminated() {
            return Err(TF_E_COMPOSITION_REJECTED.into());
        }
        if let Ok(mut slot) = shared.composition.try_borrow_mut() {
            *slot = Some(c.clone());
        }
        c
    };
    let range = unsafe { composition.GetRange()? };
    let utf16: Vec<_> = text.encode_utf16().collect();
    unsafe {
        range.SetText(cookie, 0, &utf16)?;
    }
    if shared.composition_was_terminated() {
        return Ok(range);
    }
    if commit {
        end_at_caret(&composition, &range, cookie)?;
        shared.composition.borrow_mut().take();
    }
    Ok(range)
}
#[derive(PartialEq, Eq)]
enum ScopeRead {
    Field,
    Surrounding,
    Conversion,
}

#[implement(ITfEditSession)]
struct ScopeEdit {
    shared: Option<Rc<Shared>>,
    field: Cell<FieldScope>,
    context: ITfContext,
    limit: FieldScope,
    read: ScopeRead,
    _guard: ModuleGuard,
}
impl ITfEditSession_Impl for ScopeEdit_Impl {
    fn DoEditSession(&self, cookie: u32) -> Result<()> {
        guarded(|| self.read(cookie))
    }
}
impl ScopeEdit {
    fn read(&self, cookie: u32) -> Result<()> {
        if self.shared.as_ref().is_some_and(|s| s.stopped.get()) {
            return Err(failure());
        }
        let mut selections = [TF_SELECTION::default()];
        let mut count = 0;
        unsafe {
            self.context
                .GetSelection(cookie, TF_DEFAULT_SELECTION, &mut selections, &mut count)?;
        }
        let range = selections
            .first_mut()
            .and_then(|s| unsafe { std::mem::ManuallyDrop::take(&mut s.range) })
            .ok_or_else(failure)?;
        if count != 1 {
            return Err(failure());
        }
        let mut field = classify_field(&self.context, cookie, &range)?.min(self.limit);
        if self.read == ScopeRead::Conversion && field != FieldScope::Bypass {
            // Check the departing mark before sending Enter. ApplyEdit checks
            // it again under the write lock in case the host changed it.
            let shared = self.shared.as_ref().ok_or_else(failure)?;
            let mark = shared.composition.borrow().clone().ok_or_else(failure)?;
            let range = unsafe { mark.GetRange()? };
            field = field.min(classify_field(&self.context, cookie, &range)?);
            if field != FieldScope::Bypass {
                let surface = ipc::surface(&shared.preedit.borrow());
                if !range_matches(&range, cookie, &surface) {
                    return Err(TF_E_COMPOSITION_REJECTED.into());
                }
            }
        }
        self.field.set(field);
        let Some(shared) = self.shared.as_ref() else {
            return Ok(());
        };
        if field == FieldScope::Bypass {
            return Ok(());
        }
        // A fitting UTF-8 identity uses at most as many UTF-16 units. Leave
        // room for the terminator so a full buffer always means truncation.
        let mut app_buffer = [0u16; ipc::MAX_APP_BYTES + 1];
        let len = unsafe { GetModuleFileNameW(None, &mut app_buffer) } as usize;
        let mut observed = application_context(&app_buffer, len, field, |app| {
            if let Some(editing) = shared.editing.borrow().as_ref() {
                return editing.app_privacy;
            }
            shared
                .client
                .try_borrow()
                .ok()
                .and_then(|c| c.as_ref().map(|c| c.privacy_for_app(app)))
                .unwrap_or(Privacy::Unknown)
        });
        if self.read == ScopeRead::Surrounding && observed.privacy() == Privacy::Normal {
            let before = if let Some(composition) =
                shared.composition.try_borrow().ok().and_then(|c| c.clone())
            {
                unsafe { composition.GetRange()? }
            } else {
                range
            };
            unsafe {
                before.Collapse(cookie, TF_ANCHOR_START)?;
            }
            let mut buffer = [0u16; 512];
            let mut moved = 0;
            unsafe {
                before.ShiftStart(cookie, -(buffer.len() as i32), &mut moved, std::ptr::null())?;
            }
            if let Some(text) = read_preceding_text(&before, cookie, &mut buffer)
                .filter(|s| s.len() <= ipc::MAX_CONTEXT)
            {
                observed.preceding_text = text;
                observed.surrounding_available = true;
            }
        }
        *shared.observed.try_borrow_mut().map_err(|_| failure())? = observed;
        Ok(())
    }
}

fn read_preceding_text(range: &ITfRange, cookie: u32, buffer: &mut [u16]) -> Option<String> {
    #[cfg(test)]
    host::PRECEDING_REQUESTS.set(host::PRECEDING_REQUESTS.get() + 1);
    let mut len = 0;
    unsafe { range.GetText(cookie, 0, buffer, &mut len) }.ok()?;
    let mut units = buffer.get(..len as usize)?;
    if units.len() == buffer.len()
        && let [0xdc00..=0xdfff, tail @ ..] = units
    {
        // Only skip a low surrogate if its high surrogate is just outside the window.
        let mut moved = 0;
        unsafe { range.ShiftStart(cookie, -1, &mut moved, std::ptr::null()) }.ok()?;
        if moved != -1 {
            return None;
        }
        let mut previous = [0u16; 1];
        unsafe { range.GetText(cookie, 0, &mut previous, &mut len) }.ok()?;
        if len != 1 || !matches!(previous[0], 0xd800..=0xdbff) {
            return None;
        }
        units = tail;
    }
    String::from_utf16(units).ok()
}

fn application_context(
    buffer: &[u16],
    len: usize,
    field: FieldScope,
    privacy_for_app: impl FnOnce(&str) -> Privacy,
) -> ipc::Context {
    let app = buffer
        .get(..len)
        .filter(|_| len < buffer.len())
        .and_then(|path| String::from_utf16(path).ok())
        .filter(|app| app.len() <= ipc::MAX_APP_BYTES)
        .unwrap_or_default();
    let privacy = if field == FieldScope::Private {
        Privacy::Private
    } else if app.is_empty() {
        Privacy::Unknown
    } else {
        privacy_for_app(&app)
    };
    ipc::Context {
        privacy: privacy as i32,
        app,
        ..Default::default()
    }
}

// A later check for the same key can only make its field policy stricter.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FieldScope {
    Bypass,
    Private,
    Ordinary,
}

fn keyboard_enabled(context: &ITfContext) -> bool {
    use windows::Win32::System::Variant::VT_I4;
    let value = context.cast::<ITfCompartmentMgr>().and_then(|mgr| unsafe {
        mgr.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_DISABLED)?
            .GetValue()
    });
    value.is_ok_and(|value| unsafe {
        let inner = &value.Anonymous.Anonymous;
        inner.vt == VT_EMPTY || (inner.vt == VT_I4 && inner.Anonymous.lVal == 0)
    })
}

fn range_attribute(
    context: &ITfContext,
    cookie: u32,
    range: &ITfRange,
    id: &GUID,
) -> Result<Option<VARIANT>> {
    unsafe {
        let Ok(prop) = context.GetAppProperty(id) else {
            return Ok(None);
        };
        if !range.IsEmpty(cookie)?.as_bool() {
            // GetValue can describe only the start of a mixed selection. Stores
            // without FindNextAttrTransition can still supply a usable value.
            let mut ranges = None;
            if prop.EnumRanges(cookie, &mut ranges, range).is_ok()
                && let Some(ranges) = ranges
            {
                let mut spans = [None, None];
                let mut count = 0;
                if ranges.Next(&mut spans, &mut count).is_ok() && count == 2 {
                    return Err(failure());
                }
            }
        }
        Ok(prop
            .GetValue(cookie, range)
            .ok()
            .filter(|value| value.Anonymous.Anonymous.vt != VT_EMPTY))
    }
}

fn classify_field(context: &ITfContext, cookie: u32, range: &ITfRange) -> Result<FieldScope> {
    if unsafe { context.GetStatus()? }.dwDynamicFlags & TS_SD_READONLY != 0
        || !keyboard_enabled(context)
    {
        return Ok(FieldScope::Bypass);
    }
    if let Some(value) = range_attribute(context, cookie, range, &TSATTRID_Text_ReadOnly)? {
        let inner = unsafe { &value.Anonymous.Anonymous };
        if inner.vt == VT_BOOL && unsafe { inner.Anonymous.boolVal } != VARIANT_FALSE {
            return Ok(FieldScope::Bypass);
        }
    }
    let Some(value) = range_attribute(context, cookie, range, &GUID_PROP_INPUTSCOPE)? else {
        return Ok(FieldScope::Ordinary);
    };
    let scope: ITfInputScope = IUnknown::try_from(&value)?.cast()?;
    unsafe {
        let mut scopes = std::ptr::null_mut();
        let mut len = 0;
        scope.GetInputScopes(&mut scopes, &mut len)?;
        let field = if len == 0 {
            FieldScope::Ordinary
        } else if scopes.is_null() {
            FieldScope::Bypass
        } else {
            let scopes = std::slice::from_raw_parts(scopes, len.min(256) as usize);
            if scopes.iter().any(|s| {
                matches!(
                    *s,
                    IS_PASSWORD
                        | IS_NUMERIC_PASSWORD
                        | IS_NUMERIC_PIN
                        | IS_ALPHANUMERIC_PIN
                        | IS_ALPHANUMERIC_PIN_SET
                )
            }) {
                FieldScope::Bypass
            } else if scopes.contains(&IS_PRIVATE) {
                FieldScope::Private
            } else {
                FieldScope::Ordinary
            }
        };
        CoTaskMemFree(Some(scopes.cast()));
        Ok(field)
    }
}

fn refresh_scope(
    shared: &Rc<Shared>,
    context: &ITfContext,
    limit: FieldScope,
    read: ScopeRead,
) -> FieldScope {
    try_refresh_scope(shared, context, limit, read).unwrap_or(FieldScope::Bypass)
}

fn try_refresh_scope(
    shared: &Rc<Shared>,
    context: &ITfContext,
    limit: FieldScope,
    read: ScopeRead,
) -> Option<FieldScope> {
    let field = query_scope(Some(shared), shared.tid.get(), context, limit, read);
    shared.field.set(field.unwrap_or(FieldScope::Bypass));
    field
}

fn query_scope(
    shared: Option<&Rc<Shared>>,
    tid: u32,
    context: &ITfContext,
    limit: FieldScope,
    read: ScopeRead,
) -> Option<FieldScope> {
    let edit = windows_core::ComObject::new(ScopeEdit {
        shared: shared.cloned(),
        field: Cell::new(FieldScope::Bypass),
        context: context.clone(),
        limit,
        read,
        _guard: ModuleGuard::new(),
    });
    let result = unsafe {
        context.RequestEditSession(
            tid,
            &edit.to_interface::<ITfEditSession>(),
            TF_ES_SYNC | TF_ES_READ,
        )
    };
    result
        .is_ok_and(|status| status == S_OK)
        .then(|| edit.field.get())
}
fn starter_virtual_key(vk: u32) -> bool {
    (0x30..=0x5a).contains(&vk) || (0xba..=0xe2).contains(&vk)
}
fn is_starter(w: WPARAM, key: &Key) -> bool {
    starter_virtual_key(w.0 as u32) && ipc::frontend::starts_composition(key)
}
fn translate(w: WPARAM, l: LPARAM) -> Option<Key> {
    let vk = w.0 as u32;
    let special = match vk {
        0x20 => SpecialKey::Space,
        0x0d => SpecialKey::Enter,
        8 => SpecialKey::Backspace,
        0x1b => SpecialKey::Escape,
        0x25 => SpecialKey::Left,
        0x27 => SpecialKey::Right,
        0x26 => SpecialKey::Up,
        0x28 => SpecialKey::Down,
        9 => SpecialKey::Tab,
        0x2e => SpecialKey::Delete,
        0x24 => SpecialKey::Home,
        0x23 => SpecialKey::End,
        0x21 => SpecialKey::PageUp,
        0x22 => SpecialKey::PageDown,
        0x1c => SpecialKey::Henkan,
        0x1d => SpecialKey::Muhenkan,
        _ => SpecialKey::None,
    };
    let mut modifiers = 0;
    for (key, mask) in [
        (VK_SHIFT, ipc::MOD_SHIFT),
        (VK_CONTROL, ipc::MOD_CONTROL),
        (VK_MENU, ipc::MOD_ALT),
    ] {
        if key_down(key) {
            modifiers |= mask;
        }
    }
    if input_mode::held_windows_keys().is_some() {
        modifiers |= ipc::MOD_META;
    }
    // Keep application and system shortcuts such as Ctrl+PageUp intact.
    if special.is_conversion_key() && modifiers & !ipc::MOD_SHIFT != 0 {
        return None;
    }
    if (0x75..=0x79).contains(&vk) {
        return ipc::frontend::function_key(vk - 0x6f, modifiers);
    }
    // Windows supplies navigation VKs when Num Lock is off. Only these
    // printable VKs are keypad input, including in hosts that omit scan codes.
    // Ask the layout for the decimal/separator character below.
    let keypad_text = match vk {
        0x60..=0x69 => char::from_digit(vk - 0x60, 10),
        0x6a => Some('*'),
        0x6b => Some('+'),
        0x6d => Some('-'),
        0x6f => Some('/'),
        _ => None,
    };
    let text = if special != SpecialKey::None {
        String::new()
    } else if let Some(c) = keypad_text {
        c.to_string()
    } else if modifiers == ipc::MOD_CONTROL && matches!(vk, 0x55 | 0x49 | 0x4f | 0x50 | 0x54) {
        char::from_u32(vk)?.to_ascii_lowercase().to_string()
    } else {
        let keys = keyboard_state().ok()?;
        let mut chars = [0u16; 8];
        let len = unsafe {
            ToUnicodeEx(
                vk,
                ((l.0 >> 16) & 0xff) as u32,
                &keys,
                &mut chars,
                4,
                Some(GetKeyboardLayout(0)),
            )
        };
        if len <= 0 {
            return None;
        }
        let mut text = String::from_utf16(chars.get(..len as usize)?).ok()?;
        if keys.get(usize::from(VK_CAPITAL.0))? & 1 != 0 {
            ipc::frontend::ignore_caps_lock(&mut text, modifiers);
        }
        text
    };
    let keypad = match vk {
        0x6c | 0x6e if !matches!(text.as_str(), "." | ",") => return None,
        0x60..=0x6f => ipc::KeypadFallback::ToApplication,
        _ => ipc::KeypadFallback::Standard,
    };
    Some(Key {
        keypad: keypad as i32,
        text,
        special: special as i32,
        modifiers,
    })
}
#[implement(IClassFactory)]
struct Factory {
    _guard: ModuleGuard,
}
impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        guarded(|| {
            if outer.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            if iid.is_null() || out.is_null() {
                return Err(E_POINTER.into());
            }
            let object: ITfTextInputProcessorEx = Tip::new().into();
            unsafe { object.query(iid, out).ok() }
        })
    }
    fn LockServer(&self, lock: BOOL) -> Result<()> {
        guarded(|| {
            if lock.as_bool() {
                LOCKS.fetch_add(1, Ordering::AcqRel);
            } else {
                let _ = LOCKS.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
            }
            Ok(())
        })
    }
}
#[unsafe(no_mangle)]
pub extern "system" fn DllMain(module: HMODULE, reason: u32, _: *mut c_void) -> BOOL {
    guarded_or(
        || true.into(),
        || {
            if reason == 1 {
                MODULE.store(module.0 as usize, Ordering::Release);
            }
            true.into()
        },
    )
}

// Initialize outside DllMain's loader lock. The shipped cdylib links its own
// Rust runtime. Never replace a hook in the host or in a shared runtime: it
// could run after Windows has unloaded this DLL. The hook keeps the place of a
// panic for the call that catches it. A shipped build prints nothing: the
// message can quote the text that was being handled.
fn note_dll_panics() {
    use windows::{
        Win32::System::LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            GetModuleHandleExW,
        },
        core::PCWSTR,
    };
    // The unit tests are a program of their own, with its own hook.
    if cfg!(test) {
        return;
    }
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let flags =
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        let address = PCWSTR(std::panic::set_hook as *const () as *const u16);
        let mut runtime = HMODULE::default();
        if unsafe { GetModuleHandleExW(flags, address, &mut runtime) }.is_ok()
            && runtime.0 as usize == MODULE.load(Ordering::Acquire)
        {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |panic| {
                entry::note(panic.location());
                if cfg!(debug_assertions) {
                    previous(panic);
                }
            }));
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    guarded_or(
        || E_UNEXPECTED,
        || {
            if class.is_null() || iid.is_null() || out.is_null() {
                return E_POINTER;
            }
            unsafe {
                *out = std::ptr::null_mut();
                if *class != CLSID {
                    return CLASS_E_CLASSNOTAVAILABLE;
                }
            }
            note_dll_panics();
            programs::remember_installation();
            let factory: IClassFactory = Factory {
                _guard: ModuleGuard::new(),
            }
            .into();
            unsafe { factory.query(iid, out) }
        },
    )
}
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    guarded_or(
        || S_FALSE,
        || {
            if OBJECTS.load(Ordering::Acquire) == 0 && LOCKS.load(Ordering::Acquire) == 0 {
                S_OK
            } else {
                S_FALSE
            }
        },
    )
}
#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    guarded_or(
        || E_UNEXPECTED,
        || {
            note_dll_panics();
            registration::register().into()
        },
    )
}
#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    guarded_or(
        || E_UNEXPECTED,
        || {
            note_dll_panics();
            registration::unregister().into()
        },
    )
}

// Only the DLL built by tests/windows_panic.rs exports these probes.
/// The guarded call of this thread that begins after `skipped` others panics.
#[cfg(kanade_tip_panic_probe)]
#[unsafe(no_mangle)]
pub extern "system" fn KanadeTestPanicIn(skipped: u32) {
    guarded(|| entry::probe::panic_in(skipped, false))
}
/// The place that was reported to the engine: the file in the upper half and
/// the line in the lower one. Zero if none arrives in time.
#[cfg(kanade_tip_panic_probe)]
#[unsafe(no_mangle)]
pub extern "system" fn KanadeTestReported() -> u64 {
    guarded_or(|| 0, programs::reported)
}

#[cfg(test)]
mod translation_tests {
    use super::*;

    fn keyboard(caps_lock: bool, shift: bool) -> Result<[u8; 256]> {
        let mut keys = [0; 256];
        *keys
            .get_mut(usize::from(VK_CAPITAL.0))
            .ok_or_else(failure)? = u8::from(caps_lock);
        *keys.get_mut(usize::from(VK_SHIFT.0)).ok_or_else(failure)? = if shift { 0x80 } else { 0 };
        Ok(keys)
    }

    #[test]
    fn caps_lock_does_not_change_romaji_with_or_without_shift() -> Result<()> {
        // Some layouts have no ASCII letters on the unmodified keys.
        let vk = unsafe { VkKeyScanW(u16::from(b'a')) };
        if !(0..=255).contains(&vk) {
            return Ok(());
        }
        for caps_lock in [false, true] {
            for (shift, text, modifiers) in [(false, "a", 0), (true, "A", ipc::MOD_SHIFT)] {
                let previous = host::HOST_KEYBOARD.replace(Some(keyboard(caps_lock, shift)?));
                let key = translate(WPARAM(vk as usize), LPARAM(1));
                host::HOST_KEYBOARD.set(previous);
                let key = key.ok_or_else(failure)?;
                assert_eq!((key.text.as_str(), key.modifiers), (text, modifiers));
            }
        }
        Ok(())
    }

    #[test]
    fn direct_input_leaves_caps_lock_to_the_application() -> Result<()> {
        let tip = Tip::new();
        tip.shared.japanese.set(false);
        let sink: ITfKeyEventSink = tip.into();
        let w = WPARAM(usize::from(VK_A.0));
        let keys = keyboard(true, false)?;
        let previous = host::HOST_KEYBOARD.replace(Some(keys));
        let tested = unsafe { sink.OnTestKeyDown(None, w, LPARAM(1)) };
        let taken = unsafe { sink.OnKeyDown(None, w, LPARAM(1)) };
        assert_eq!(host::HOST_KEYBOARD.replace(previous), Some(keys));
        assert!(!tested?.as_bool());
        assert!(!taken?.as_bool());
        Ok(())
    }
}
