mod candidates;
mod context;
mod input;
mod refinement;

use anyhow::{Context as _, Result, ensure};
use input::{CandidateDocument, Input};
use kanade_ipc::settings_log::{
    Component as LogComponent, Event as LogEvent, record as settings_log,
};
use kanade_ipc::{
    self as ipc,
    diagnostics::{Event as Incident, record as incident},
    frontend::{Client, Document},
    unix::DeadlineStream,
    *,
};
use objc2::{
    AnyThread, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class,
    msg_send,
    rc::{Allocated, Retained, autoreleasepool},
    runtime::{AnyObject, NSObjectProtocol, Sel},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSButton,
    NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventMask, NSEventModifierFlags,
    NSEventType, NSImage, NSImageNameStatusAvailable, NSMarkedClauseSegmentAttributeName, NSMenu,
    NSMenuItem, NSPanel, NSScreen, NSUnderlineStyle, NSUnderlineStyleAttributeName,
    NSWindowStyleMask, NSWorkspace, NSWorkspaceOpenConfiguration,
};
use objc2_foundation::{
    NSAttributedString, NSBundle, NSMutableAttributedString, NSNotFound, NSNumber, NSObject,
    NSPoint, NSRange, NSRect, NSSize, NSString,
};
use objc2_input_method_kit::{IMKInputController, IMKServer};
use std::{
    cell::{Cell, OnceCell, RefCell},
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
    time::{Duration, Instant},
};

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> bool;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *const std::ffi::c_void;
    fn TISSelectInputSource(source: *const std::ffi::c_void) -> i32;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: *const std::ffi::c_void);
}
type EngineClient = Client<DeadlineStream>;
struct SettingsMenu {
    menu: Retained<NSMenu>,
    status_items: [Retained<NSMenuItem>; 2],
}
fn retained_settings_menu(
    cache: &OnceCell<SettingsMenu>,
    mtm: MainThreadMarker,
    target: &AnyObject,
    status: RuntimeStatus,
) -> Retained<NSMenu> {
    let cached = cache.get_or_init(|| {
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Kanade"));
        menu.setAutoenablesItems(false);
        menu.setShowsStateColumn(true);
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str("Kanade の設定…"),
                Some(sel!(showPreferences:)),
                &NSString::from_str(""),
            )
        };
        // Use InputMethodKit's preferences action. The active controller
        // receives it directly or through its command callback.
        unsafe {
            item.setTarget(Some(target));
        }
        item.setTag(1001);
        item.setEnabled(true);
        menu.addItem(&item);
        // Use the state column so the dot is independent of menu icon visibility.
        let dot = NSImage::imageNamed(unsafe { NSImageNameStatusAvailable });
        let status_items = std::array::from_fn(|_| {
            let item = NSMenuItem::new(mtm);
            if let Some(dot) = &dot {
                unsafe {
                    item.setOnStateImage(Some(dot));
                }
            }
            item.setEnabled(false);
            menu.addItem(&item);
            item
        });
        SettingsMenu { menu, status_items }
    });
    for (item, (label, running)) in cached.status_items.iter().zip(status.menu_rows()) {
        item.setTitle(&NSString::from_str(label));
        item.setState(if running {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
    }
    cached.menu.clone()
}
struct CandidatePanel {
    panel: Retained<NSPanel>,
    content: Option<candidates::Content>,
}

#[derive(Default)]
struct State {
    // The host can reactivate this same controller and sender during a callback.
    context_epoch: Cell<u64>,
    refinement: refinement::Polling,
    settings_menu: OnceCell<SettingsMenu>,
    selecting_source: Cell<bool>,
    /// No connection attempt before this time, after one failed.
    connect_after: Cell<Option<Instant>>,
    mark: RefCell<Option<Rc<DisplayedMark>>>,
    engine: RefCell<Option<EngineClient>>,
    panel: RefCell<Option<CandidatePanel>>,
    sender: RefCell<Option<Retained<AnyObject>>>,
    page: RefCell<Option<CandidatePage>>,
    caret: RefCell<NSRect>,
}
define_class!(
    #[unsafe(super(IMKInputController))]
    #[thread_kind = MainThreadOnly]
    #[ivars = State]
    #[name = "KanadeInputController"]
    struct Controller;
    unsafe impl NSObjectProtocol for Controller {}
    impl Controller {
        #[unsafe(method_id(initWithServer:delegate:client:))]
        fn init(this: Allocated<Self>, server: Option<&IMKServer>, delegate: Option<&AnyObject>, client: Option<&AnyObject>) -> Option<Retained<Self>> {
            let this = this.set_ivars(State::default());
            unsafe { msg_send![super(this), initWithServer:server, delegate:delegate, client:client] }
        }
        #[unsafe(method_id(menu))]
        fn command_menu(&self) -> Option<Retained<NSMenu>> {
            guarded(|| {
                let status = ipc::unix::socket_path()
                    .and_then(|path| DeadlineStream::connect(&path, MENU_STATUS_TIMEOUT))
                    .and_then(|mut stream| RuntimeStatus::query(&mut stream))
                    .unwrap_or_default();
                Some(retained_settings_menu(&self.ivars().settings_menu, self.mtm(), self, status))
            })
        }
        #[unsafe(method(kanadeOpenSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            // A menu cached before an update may still carry the old action.
            self.launch_settings();
        }
        #[unsafe(method(showPreferences:))]
        fn show_preferences(&self, _sender: Option<&AnyObject>) {
            self.launch_settings();
        }
        #[unsafe(method(doCommandBySelector:commandDictionary:))]
        fn command(&self, selector: Sel, command: Option<&AnyObject>) {
            settings_log(LogComponent::InputMethod, LogEvent::CommandReceived);
            guarded(|| {
                if selector == sel!(kanadeOpenSettings:) || selector == sel!(showPreferences:) {
                    self.launch_settings();
                } else {
                    settings_log(LogComponent::InputMethod, LogEvent::UnrecognizedCommand);
                    unsafe { let _: () = msg_send![super(self), doCommandBySelector:selector, commandDictionary:command]; }
                }
            });
        }
        #[unsafe(method(recognizedEvents:))]
        fn events(&self, _sender: Option<&AnyObject>) -> usize {
            NSEventMask::KeyDown.0 as usize
        }
        #[unsafe(method(activateServer:))]
        fn activate(&self, sender: Option<&AnyObject>) {
            guarded(|| {
                if self.composing() {
                    incident(Incident::ActivatedWhileComposing);
                    let epoch = self.ivars().context_epoch.get();
                    if sender.is_some_and(|s| self.repeated_activation(s))
                        || self.ivars().context_epoch.get() != epoch
                    {
                        return;
                    }
                }
                self.clear_context();
                if unsafe { IsSecureEventInputEnabled() } {
                    return;
                }
                if let Some(sender) = sender && let Ok(mut stored) = self.ivars().sender.try_borrow_mut() {
                    *stored = Some(sender.retain());
                }
                self.connect();
            });
        }
        #[unsafe(method(deactivateServer:))]
        fn deactivate(&self, sender: Option<&AnyObject>) {
            guarded(|| {
                if self.composing() {
                    incident(if unsafe { IsSecureEventInputEnabled() } {
                        Incident::SecureInputWhileComposing
                    } else {
                        Incident::DeactivatedWhileComposing
                    });
                }
                if unsafe { IsSecureEventInputEnabled() } { self.clear_context(); return; }
                let epoch = self.ivars().context_epoch.get();
                if let Some(sender) = sender {
                    self.finish_input(sender);
                }
                if self.ivars().context_epoch.get() == epoch {
                    self.clear_context();
                }
            });
        }
        #[unsafe(method(handleEvent:client:))]
        fn handle_event(&self, event: Option<&NSEvent>, sender: Option<&AnyObject>) -> bool {
            guarded(|| {
                let (Some(event), Some(sender)) = (event, sender) else { return false; };
                if event.r#type() != NSEventType::KeyDown { return false; }
                if unsafe { IsSecureEventInputEnabled() } { self.clear_context(); return false; }
                // JIS Kana is a mode key; its characters can contain a space.
                if event.keyCode() == 0x68 { return true; }
                if self.ivars().selecting_source.get() { return false; }
                if event.keyCode() == 0x66 {
                    self.switch_to_ascii(sender);
                    return true;
                }
                let Some(key) = translate(event) else { return false; };
                self.connect();
                let client = self.ivars().engine.try_borrow_mut().ok().and_then(|mut c| c.take());
                let Some(mut client) = client else { return false; };
                let mut document = self.document(sender);
                let context = self.context(sender, &client);
                if !document.is_current() { return true; }
                self.stop_refinement();
                let consumed = document.dispatch(&mut client, Input::Key(key, context));
                document.return_client(&self.ivars().engine, client);
                consumed
            })
        }
        #[unsafe(method(chooseCandidate:))]
        fn choose(&self, button: &NSButton) {
            guarded(|| {
                if unsafe { IsSecureEventInputEnabled() } { self.clear_context(); return; }
                // A replaced page may still have an action queued for one of its buttons.
                if button.window().is_none() { return; }
                let choice = self.ivars().page.try_borrow().ok()
                    .and_then(|p| {
                        let page = p.as_ref()?;
                        let panel = self.ivars().panel.try_borrow().ok()?;
                        let content = panel.as_ref()?.content.as_ref()?;
                        Some((content.choice(page, button)?, page.suggestion))
                    });
                let sender = self.ivars().sender.try_borrow().ok().and_then(|s| s.clone());
                let (Some((handle, suggestion)), Some(sender)) = (choice, sender) else { return; };
                self.stop_refinement();
                let client = self.ivars().engine.try_borrow_mut().ok().and_then(|mut c| c.take());
                if let Some(mut client) = client {
                    let mut document = self.document(&sender);
                    let privacy = client.privacy_for_app(&Self::app_id(&sender));
                    if !document.is_current() { return; }
                    if !client.may_select(suggestion, privacy) {
                        self.hide();
                    } else {
                        document.dispatch(&mut client, Input::Select(handle, privacy));
                    }
                    document.return_client(&self.ivars().engine, client);
                }
            });
        }
        #[unsafe(method(commitComposition:))]
        fn commit_composition(&self, sender: Option<&AnyObject>) {
            guarded(|| {
                if self.composing() {
                    incident(Incident::CommitRequestedWhileComposing);
                }
                if unsafe { IsSecureEventInputEnabled() } { self.clear_context(); return; }
                let Some(sender) = sender else { return; };
                if self.finish_input(sender) {
                    self.hide();
                }
            });
        }
    }
);

fn open_settings_application() {
    settings_log(LogComponent::InputMethod, LogEvent::Requested);
    let opened = guarded(|| {
        let Some(url) = NSBundle::mainBundle()
            .bundleURL()
            .URLByAppendingPathComponent(&NSString::from_str("Contents/Helpers/Settings.app"))
        else {
            return false;
        };
        let configuration = NSWorkspaceOpenConfiguration::configuration();
        configuration.setActivates(true);
        configuration.setCreatesNewApplicationInstance(false);
        let completion = block2::RcBlock::new(
            |application: *mut objc2_app_kit::NSRunningApplication,
             error: *mut objc2_foundation::NSError| {
                let event = if application.is_null() || !error.is_null() {
                    LogEvent::LaunchFailed
                } else if unsafe { &*application }.isActive() {
                    LogEvent::LaunchedActive
                } else {
                    LogEvent::LaunchedBackground
                };
                settings_log(LogComponent::InputMethod, event);
            },
        );
        NSWorkspace::sharedWorkspace().openApplicationAtURL_configuration_completionHandler(
            &url,
            &configuration,
            Some(&completion),
        );
        true
    });
    #[allow(clippy::print_stderr, reason = "fixed settings launch failure message")]
    if !opened {
        settings_log(LogComponent::InputMethod, LogEvent::LaunchFailed);
        eprintln!("kanade-imk: settings could not open");
    }
}
fn guarded<R: Default>(f: impl FnOnce() -> R) -> R {
    catch_unwind(AssertUnwindSafe(|| {
        objc2::exception::catch(AssertUnwindSafe(f)).unwrap_or_default()
    }))
    .unwrap_or_default()
}
impl Controller {
    fn document<'a>(&'a self, sender: &'a AnyObject) -> NativeDocument<'a> {
        NativeDocument {
            controller: self,
            sender,
            epoch: self.ivars().context_epoch.get(),
        }
    }
    fn finish_input(&self, sender: &AnyObject) -> bool {
        let Ok(mut slot) = self.ivars().engine.try_borrow_mut() else {
            return false;
        };
        let client = slot.take();
        drop(slot);
        if let Some(mut client) = client {
            let mut document = self.document(sender);
            let context = self.context(sender, &client);
            if !document.is_current() {
                return false;
            }
            let finished = client.commit_for_source_change(context, &mut document);
            return document.return_client(&self.ivars().engine, client) && finished;
        }
        self.ivars()
            .mark
            .try_borrow()
            .is_ok_and(|mark| mark.is_none())
    }
    fn switch_to_ascii(&self, sender: &AnyObject) {
        if !self.finish_input(sender) {
            return;
        }
        // Drop all controller borrows before TIS reenters deactivateServer:.
        self.clear_context();
        let source = unsafe { TISCopyCurrentASCIICapableKeyboardLayoutInputSource() };
        if source.is_null() {
            return;
        }
        // Limit the reentrancy guard to the synchronous selection call. IMK may
        // reuse this controller without a new activateServer: notification.
        self.ivars().selecting_source.set(true);
        let selected = guarded(|| unsafe { TISSelectInputSource(source) == 0 });
        self.ivars().selecting_source.set(false);
        unsafe { CFRelease(source) };
        #[allow(clippy::print_stderr, reason = "fixed input source failure message")]
        if !selected {
            eprintln!("kanade-imk: ASCII input source could not be selected");
        }
    }
    fn launch_settings(&self) {
        settings_log(LogComponent::InputMethod, LogEvent::ControllerDispatched);
        open_settings_application();
    }
    fn clear_context(&self) {
        let epoch = &self.ivars().context_epoch;
        epoch.set(epoch.get().wrapping_add(1));
        if let Ok(mut engine) = self.ivars().engine.try_borrow_mut() {
            engine.take();
        }
        self.ivars().mark.take();
        if let Ok(mut sender) = self.ivars().sender.try_borrow_mut() {
            sender.take();
        }
        self.hide();
    }
    fn app_id(sender: &AnyObject) -> String {
        guarded(|| unsafe {
            let id: Option<Retained<NSString>> = msg_send![sender, bundleIdentifier];
            id.map(|s| s.to_string()).unwrap_or_default()
        })
    }
    fn context(&self, sender: &AnyObject, client: &EngineClient) -> ipc::Context {
        context::input_context(
            unsafe { IsSecureEventInputEnabled() },
            || Self::app_id(sender),
            |app| client.privacy_for_app(app),
            || self.preceding_text(sender),
        )
    }
    fn preceding_text(&self, sender: &AnyObject) -> Option<String> {
        guarded(|| unsafe {
            let selected: NSRange = msg_send![sender, selectedRange];
            if selected.location == NSNotFound as usize || selected.length != 0 {
                return None;
            }
            let mark = self.ivars().mark.borrow().clone();
            let mut end = selected.location;
            if let Some(mark) = mark {
                if !std::ptr::eq(&*mark.sender, sender) {
                    return None;
                }
                end = end.checked_sub(mark.cursor)?;
                let actual: Option<Retained<NSAttributedString>> = msg_send![sender,attributedSubstringFromRange:NSRange::new(end,ipc::utf16_len(&mark.text) as usize)];
                if actual?.string().to_string() != mark.text {
                    return None;
                }
            }
            let start = end.saturating_sub(512);
            let text: Option<Retained<NSAttributedString>> =
                msg_send![sender,attributedSubstringFromRange:NSRange::new(start,end-start)];
            Some(text?.string().to_string())
        })
    }
    fn composing(&self) -> bool {
        self.ivars()
            .mark
            .try_borrow()
            .is_ok_and(|mark| mark.is_some())
    }
    // An app may activate twice without ending the marked text. Resetting
    // here would cause the next keystroke to replace that entire mark.
    fn repeated_activation(&self, sender: &AnyObject) -> bool {
        let Some(mark) = self.ivars().mark.borrow().clone() else {
            return false;
        };
        let mut document = self.document(sender);
        if !std::ptr::eq(&*mark.sender, sender) || !document.active() {
            return false;
        }
        // Never reuse a session in the middle of a callback. Taking the
        // client also protects against reentry during the checks below.
        let slot = &self.ivars().engine;
        let Some(client) = slot.try_borrow_mut().ok().and_then(|mut c| c.take()) else {
            return false;
        };
        same_composition(
            mark.observed,
            &mark.text,
            mark.cursor,
            document.mark_range(),
            || document.selection(),
            |r| document.read_mark(r),
        ) && document.active()
            && document.return_client(slot, client)
    }
    /// Gives the client a connection when it has none. An existing client is
    /// kept: it may hold a composition that the new session will restore.
    fn connect(&self) {
        let Ok(mut slot) = self.ivars().engine.try_borrow_mut() else {
            return;
        };
        if slot.as_mut().is_some_and(|c| !c.needs_transport()) {
            return;
        }
        // Each attempt verifies the engine's signature on this thread. While
        // the engine is away, do not repeat that for every key.
        let ivars = self.ivars();
        if ivars
            .connect_after
            .get()
            .is_some_and(|at| Instant::now() < at)
        {
            return;
        }
        let stream = ipc::unix::socket_path()
            .ok()
            .and_then(|path| DeadlineStream::connect(&path, KEY_TIMEOUT).ok());
        let connected = match (slot.as_mut(), stream) {
            (Some(client), Some(io)) => client.reattach(io).is_ok(),
            (None, Some(io)) => {
                *slot = Client::connect(io).ok();
                slot.is_some()
            }
            (_, None) => false,
        };
        if connected {
            ivars.connect_after.set(None);
        } else {
            incident(Incident::ConnectFailed);
            ivars
                .connect_after
                .set(Some(Instant::now() + Duration::from_millis(500)));
        }
    }
    fn hide(&self) {
        self.stop_refinement();
        if let Ok(mut page) = self.ivars().page.try_borrow_mut() {
            page.take();
        }
        if let Ok(mut slot) = self.ivars().panel.try_borrow_mut()
            && let Some(display) = slot.as_mut()
            && display.content.is_some()
        {
            candidates::hide(&mut display.content, &display.panel);
        }
    }
    fn show(&self, page: &CandidatePage, sender: &AnyObject) {
        let epoch = self.ivars().context_epoch.get();
        if page.items.is_empty() {
            self.hide();
            if page.poll_interval_ms().is_some() && self.ivars().context_epoch.get() == epoch {
                self.track_page(page, sender);
            }
            return;
        }
        // Host calls may transfer focus, even to a document using the same client.
        // Keep the panel available for hide() while the host is running.
        let mut caret = self
            .ivars()
            .caret
            .try_borrow()
            .map(|c| *c)
            .unwrap_or_default();
        guarded(|| unsafe {
            let _: Option<Retained<AnyObject>> =
                msg_send![sender,attributesForCharacterIndex:0usize,lineHeightRectangle:&mut caret];
        });
        if self.ivars().context_epoch.get() != epoch {
            return;
        }
        let level = guarded(|| unsafe {
            let level: isize = msg_send![sender, windowLevel];
            level
        });
        if self.ivars().context_epoch.get() != epoch {
            return;
        }
        if let Ok(mut last) = self.ivars().caret.try_borrow_mut() {
            *last = caret;
        }
        let mtm = self.mtm();
        let Ok(mut panel_slot) = self.ivars().panel.try_borrow_mut() else {
            return;
        };
        if panel_slot.is_none() {
            let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
                NSPanel::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(400.0, 100.0)),
                NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
                NSBackingStoreType::Buffered,
                false,
            );
            panel.setFloatingPanel(true);
            panel.setBecomesKeyOnlyIfNeeded(true);
            panel.setHidesOnDeactivate(false);
            panel.setWorksWhenModal(true);
            unsafe {
                panel.setReleasedWhenClosed(false);
            }
            *panel_slot = Some(CandidatePanel {
                panel,
                content: None,
            });
        }
        let Some(display) = panel_slot.as_mut() else {
            return;
        };
        let panel = &display.panel;
        let same_sender = self.ivars().sender.try_borrow().is_ok_and(|stored| {
            stored
                .as_deref()
                .is_some_and(|old| std::ptr::eq(old, sender))
        });
        let previous = self
            .ivars()
            .page
            .try_borrow_mut()
            .ok()
            .and_then(|mut slot| slot.take());
        let size = candidates::present(
            &mut display.content,
            panel,
            previous.as_ref().filter(|_| same_sender),
            page,
            Some(self),
            mtm,
        );
        let NSSize { width, height } = size;
        panel.setLevel(level.saturating_add(1));
        let mut origin = NSPoint::new(caret.origin.x, caret.origin.y - height - 4.0);
        if let Some(screen) = NSScreen::mainScreen(mtm) {
            let frame = screen.visibleFrame();
            origin.x = origin
                .x
                .max(frame.origin.x)
                .min((frame.origin.x + frame.size.width - width).max(frame.origin.x));
            if origin.y < frame.origin.y {
                origin.y = caret.origin.y + caret.size.height + 4.0;
            }
            origin.y = origin
                .y
                .min((frame.origin.y + frame.size.height - height).max(frame.origin.y));
        }
        if self.ivars().context_epoch.get() == epoch {
            panel.setFrame_display(NSRect::new(origin, size), true);
            panel.orderFrontRegardless();
        }
        if self.ivars().context_epoch.get() != epoch {
            candidates::hide(&mut display.content, panel);
            return;
        }
        drop(panel_slot);
        self.track_page(page, sender);
    }
    fn track_page(&self, page: &CandidatePage, sender: &AnyObject) {
        if let Ok(mut stored) = self.ivars().page.try_borrow_mut() {
            *stored = Some(page.clone());
        }
        if let Ok(mut stored) = self.ivars().sender.try_borrow_mut() {
            *stored = Some(sender.retain());
        }
        self.schedule_refinement(page);
    }
}
struct NativeDocument<'a> {
    controller: &'a Controller,
    sender: &'a AnyObject,
    epoch: u64,
}

// Keep the client, surface and optional observation together. Cloning the Rc
// releases the state borrow before any reentrant host calls.
struct DisplayedMark {
    sender: Retained<AnyObject>,
    text: String,
    cursor: usize,
    observed: Option<MarkObservation>,
}

#[derive(Clone, Copy)]
enum MarkObservation {
    Exact(NSRange),
    Stale(MarkEcho),
}

// A reused client alone cannot identify a field. An unavailable or stale
// readback is never evidence that a new activation belongs to the old field.
fn same_composition(
    observed: Option<MarkObservation>,
    expected: &str,
    cursor: usize,
    current: Option<NSRange>,
    selection: impl FnOnce() -> Option<NSRange>,
    read: impl FnOnce(NSRange) -> Option<String>,
) -> bool {
    let Some(MarkObservation::Exact(range)) = observed else {
        return false;
    };
    current == Some(range)
        && valid_mark(range, expected)
        && cursor <= range.length
        && selection() == Some(NSRange::new(range.location + cursor, 0))
        && read(range).as_deref() == Some(expected)
}

// Chromium can report the underlying document (including its old selection)
// instead of the composition. Keep only a process-local comparison value.
#[derive(Clone, Copy, PartialEq, Eq)]
struct MarkEcho {
    range: NSRange,
    selection: NSRange,
    fingerprint: u64,
}

fn valid_range(range: NSRange) -> bool {
    range
        .location
        .checked_add(range.length)
        .is_some_and(|end| end < NSNotFound as usize)
}

impl MarkEcho {
    fn new(range: NSRange, actual: &str, selection: NSRange) -> Option<Self> {
        use std::{
            hash::{BuildHasher, RandomState},
            sync::LazyLock,
        };
        static HASHER: LazyLock<RandomState> = LazyLock::new(RandomState::new);
        if !valid_range(selection) || ipc::utf16_len(actual) as usize > range.length {
            return None;
        }
        Some(Self {
            range,
            selection,
            fingerprint: HASHER.hash_one(actual),
        })
    }
}

fn valid_mark(range: NSRange, expected: &str) -> bool {
    range.length != 0 && range.length == ipc::utf16_len(expected) as usize && valid_range(range)
}

fn mark_matches(
    expected: &str,
    cursor: usize,
    range: Option<NSRange>,
    prior: Option<MarkEcho>,
    read: impl FnOnce(NSRange) -> Option<String>,
    selection: impl FnOnce() -> Option<NSRange>,
) -> bool {
    let Some(range) = range else {
        return true;
    };
    if !valid_mark(range, expected) || cursor > range.length {
        return false;
    }
    let Some(actual) = read(range) else {
        return true;
    };
    if actual == expected {
        return true;
    }
    if !actual.is_empty() && prior.is_none() {
        return false;
    }
    let Some(selected) = selection() else {
        return false;
    };
    if actual.is_empty() && selected == NSRange::new(range.location + cursor, 0) {
        return true;
    }
    prior.is_some_and(|echo| MarkEcho::new(range, &actual, selected) == Some(echo))
}

impl NativeDocument<'_> {
    fn active(&self) -> bool {
        self.is_current() && !unsafe { IsSecureEventInputEnabled() }
    }
    fn mark_range(&self) -> Option<NSRange> {
        guarded(|| unsafe { Some(msg_send![self.sender, markedRange]) })
    }
    fn read_mark(&self, range: NSRange) -> Option<String> {
        if !self.active() {
            return None;
        }
        guarded(|| unsafe {
            let text: Option<Retained<NSAttributedString>> =
                msg_send![self.sender, attributedSubstringFromRange:range];
            Some(text?.string().to_string())
        })
    }
    fn selection(&self) -> Option<NSRange> {
        if !self.active() {
            return None;
        }
        guarded(|| unsafe { Some(msg_send![self.sender, selectedRange]) })
    }
    fn observe_mark(&self, expected: &str) -> Option<MarkObservation> {
        if !self.active() {
            return None;
        }
        let range = self.mark_range()?;
        if !valid_mark(range, expected) {
            return None;
        }
        let actual = self.read_mark(range)?;
        if actual == expected {
            return Some(MarkObservation::Exact(range));
        }
        MarkEcho::new(range, &actual, self.selection()?).map(MarkObservation::Stale)
    }
    // The mark verified for this edit, or NSNotFound for a client without
    // a readable mark. None means the edit must not be applied.
    fn checked_mark(&self) -> Option<NSRange> {
        if !self.active() {
            return None;
        }
        let Some(mark) = self.controller.ivars().mark.borrow().clone() else {
            return Some(NSRange::new(NSNotFound as usize, 0));
        };
        if !std::ptr::eq(&*mark.sender, self.sender) {
            return None;
        }
        let range = self.mark_range();
        let matches = mark_matches(
            &mark.text,
            mark.cursor,
            range,
            match mark.observed {
                Some(MarkObservation::Stale(echo)) => Some(echo),
                _ => None,
            },
            |range| self.read_mark(range),
            || self.selection(),
        );
        (matches && self.active()).then(|| range.unwrap_or(NSRange::new(NSNotFound as usize, 0)))
    }
}

impl CandidateDocument for NativeDocument<'_> {
    fn is_current(&self) -> bool {
        self.controller.ivars().context_epoch.get() == self.epoch
    }
    fn discard_mark(&mut self) {
        self.controller.ivars().mark.take();
    }
    fn hide_candidates(&mut self) {
        self.controller.hide();
    }
}

fn marked_text(preedit: &Preedit, surface: &str) -> Retained<NSAttributedString> {
    let text = NSString::from_str(surface);
    // Build the attributes before calling the client. If AppKit rejects one,
    // fall back to the plain reading style without repeating a document edit.
    if preedit.segments.iter().any(|segment| segment.focused)
        && let Some(marked) = guarded(|| {
            let marked = NSMutableAttributedString::initWithString(
                NSMutableAttributedString::alloc(),
                &text,
            );
            let mut start = 0;
            for (index, segment) in preedit.segments.iter().enumerate() {
                let length = ipc::utf16_len(&segment.value) as usize;
                if length == 0 {
                    continue;
                }
                let range = NSRange::new(start, length);
                let style = if segment.focused {
                    NSUnderlineStyle::Thick
                } else {
                    NSUnderlineStyle::Single
                };
                // Both AppKit attributes take NSNumber values. Each range is
                // measured in the same UTF-16 string given to the client.
                unsafe {
                    marked.addAttribute_value_range(
                        NSMarkedClauseSegmentAttributeName,
                        &NSNumber::new_usize(index),
                        range,
                    );
                    marked.addAttribute_value_range(
                        NSUnderlineStyleAttributeName,
                        &NSNumber::new_isize(style.bits()),
                        range,
                    );
                }
                start += length;
            }
            Some(marked.into_super())
        })
    {
        return marked;
    }
    NSAttributedString::initWithString(NSAttributedString::alloc(), &text)
}

// Some hosts select the inserted text (or the whole line). Replacing the
// selection with the new mark would erase the committed prefix. Only append
// at a verified boundary, without reading any text outside our own commit.
fn continuation_range(
    previous: NSRange,
    committed: &str,
    selected: Option<NSRange>,
    verify: impl FnOnce(NSRange) -> bool,
) -> Option<NSRange> {
    let Some(selection) = selected.filter(|s| s.length != 0) else {
        return Some(NSRange::new(NSNotFound as usize, 0));
    };
    let written = NSRange::new(previous.location, ipc::utf16_len(committed) as usize);
    if !valid_range(written)
        || written.length == 0
        || !valid_range(selection)
        || selection.location > written.location
        || selection.location + selection.length != written.location + written.length
        || !verify(written)
    {
        return None;
    }
    Some(NSRange::new(written.location + written.length, 0))
}

// insertText ends the previous mark. A second, empty setMarkedText can
// delete text the application selected as part of accepting the commit.
fn mark_to_apply(reply: &KeyReply, composing: bool) -> Option<&Preedit> {
    reply
        .preedit
        .as_ref()
        .filter(|preedit| !preedit.segments.is_empty() || (composing && reply.commit.is_none()))
}

impl Document for NativeDocument<'_> {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        let Some(previous) = self.checked_mark() else {
            return false;
        };
        let update = mark_to_apply(reply, self.controller.composing());
        if update.is_none() && reply.commit.is_none() && !self.controller.composing() {
            return true;
        }
        let surface = update.map(ipc::surface);
        let result = catch_unwind(AssertUnwindSafe(|| {
            objc2::exception::catch(AssertUnwindSafe(|| unsafe {
                if let Some(commit) = &reply.commit {
                    let text = NSString::from_str(&commit.value);
                    let _: () = msg_send![self.sender,insertText:&*text,replacementRange:NSRange::new(NSNotFound as usize,0)];
                }
                if let (Some(preedit), Some(text)) = (update, &surface) {
                    if !self.active() {
                        return false;
                    }
                    let mut replacement = NSRange::new(NSNotFound as usize, 0);
                    if let Some(commit) = &reply.commit {
                        let selected = self.selection();
                        let Some(range) =
                            continuation_range(previous, &commit.value, selected, |written| {
                                self.active()
                                    && self.mark_range().is_some_and(|r| r.length == 0)
                                    && self.read_mark(written).as_deref()
                                        == Some(commit.value.as_str())
                                    && self.selection() == selected
                            })
                        else {
                            return false;
                        };
                        replacement = range;
                    }
                    if !self.active() {
                        return false;
                    }
                    let attributed = marked_text(preedit, text);
                    let _: () = msg_send![self.sender,setMarkedText:&*attributed,selectionRange:NSRange::new(preedit.cursor_utf16 as usize,0),replacementRange:replacement];
                }
                true
            }))
        }));
        if !matches!(result, Ok(Ok(true))) {
            return false;
        }
        let mark = update.zip(surface).and_then(|(preedit, text)| {
            if text.is_empty() || !self.active() {
                return None;
            }
            Some(Rc::new(DisplayedMark {
                sender: self.sender.retain(),
                observed: self.observe_mark(&text),
                text,
                cursor: preedit.cursor_utf16 as usize,
            }))
        });
        // The old document accepted the edit, but its page must stay closed.
        if !self.is_current() {
            return true;
        }
        if unsafe { IsSecureEventInputEnabled() } {
            self.controller.clear_context();
            return true;
        }
        self.controller.ivars().mark.replace(mark);
        guarded(|| {
            if let Some(page) = &reply.candidates {
                self.controller.show(page, self.sender);
            } else {
                self.controller.hide();
            }
        });
        true
    }
    fn finish_reading(&mut self, reading: &str) -> bool {
        if self.checked_mark().is_none() {
            return false;
        }
        let result = catch_unwind(AssertUnwindSafe(|| {
            objc2::exception::catch(AssertUnwindSafe(|| unsafe {
                let text = NSString::from_str(reading);
                let _: () = msg_send![self.sender,insertText:&*text,replacementRange:NSRange::new(NSNotFound as usize,0)];
            }))
        }));
        if self.is_current() {
            self.discard_mark();
            guarded(|| self.controller.hide());
        }
        matches!(result, Ok(Ok(())))
    }
}
fn translate(event: &NSEvent) -> Option<Key> {
    let special = match event.keyCode() {
        36 | 76 => SpecialKey::Enter,
        49 => SpecialKey::Space,
        51 => SpecialKey::Backspace,
        53 => SpecialKey::Escape,
        123 => SpecialKey::Left,
        124 => SpecialKey::Right,
        125 => SpecialKey::Down,
        126 => SpecialKey::Up,
        48 => SpecialKey::Tab,
        117 => SpecialKey::Delete,
        115 => SpecialKey::Home,
        119 => SpecialKey::End,
        _ => SpecialKey::None,
    };
    let mut modifiers = 0;
    let flags = event.modifierFlags();
    for (flag, mask) in [
        (NSEventModifierFlags::Shift, MOD_SHIFT),
        (NSEventModifierFlags::Control, MOD_CONTROL),
        (NSEventModifierFlags::Option, MOD_ALT),
        (NSEventModifierFlags::Command, MOD_META),
    ] {
        if flags.contains(flag) {
            modifiers |= mask;
        }
    }
    if let Some(number) = match event.keyCode() {
        0x61 => Some(6),
        0x62 => Some(7),
        0x64 => Some(8),
        0x65 => Some(9),
        0x6d => Some(10),
        _ => None,
    } {
        return ipc::frontend::function_key(number, modifiers);
    }
    if special == SpecialKey::None && flags.contains(NSEventModifierFlags::Function) {
        return None;
    }
    if special == SpecialKey::None && modifiers == MOD_CONTROL {
        let key = Key {
            text: event
                .charactersIgnoringModifiers()?
                .to_string()
                .to_ascii_lowercase(),
            modifiers,
            ..Default::default()
        };
        return ipc::frontend::is_conversion_control(&key).then_some(key);
    }
    let text = if special == SpecialKey::None {
        let mut text = event.characters()?.to_string();
        if flags.contains(NSEventModifierFlags::CapsLock) {
            ipc::frontend::ignore_caps_lock(&mut text, modifiers);
        }
        text
    } else {
        String::new()
    };
    if special == SpecialKey::None && text.is_empty() {
        // A dead key produces no characters yet. The engine rejects an empty
        // key as invalid, which would end the session and its composition.
        return None;
    }
    if text
        .chars()
        .any(|c| c.is_control() || ('\u{f704}'..='\u{f726}').contains(&c))
        && special == SpecialKey::None
    {
        return None;
    }
    // NumericPad is also set on navigation keys. Identify only the Carbon
    // keypad digit, decimal, JIS comma and arithmetic key codes, retaining
    // the layout's decimal character. Keypad Enter remains an ordinary Enter.
    let keypad = match event.keyCode() {
        0x41 | 0x43 | 0x45 | 0x4b | 0x4e | 0x51..=0x59 | 0x5b | 0x5c | 0x5f => {
            KeypadFallback::AsText
        }
        _ => KeypadFallback::Standard,
    };
    let key = Key {
        text,
        special: special as i32,
        modifiers,
        keypad: keypad as i32,
    };
    (keypad == KeypadFallback::Standard || ipc::frontend::is_keypad_character(&key)).then_some(key)
}

fn input_method_connection() -> Result<(Retained<NSString>, Retained<NSString>)> {
    let bundle = NSBundle::mainBundle();
    let id = bundle
        .bundleIdentifier()
        .context("input method bundle identifier unavailable")?;
    let name = bundle
        .objectForInfoDictionaryKey(&NSString::from_str("InputMethodConnectionName"))
        .and_then(|value| value.downcast::<NSString>().ok())
        .context("input method bundle connection name unavailable")?;
    // Modern clients resolve this bundle-scoped Mach service name. A separate
    // legacy name can work in some hosts while other hosts reject the endpoint.
    ensure!(
        name.to_string() == format!("{id}.Connection"),
        "input method connection name does not match its bundle identifier"
    );
    Ok((id, name))
}

pub fn run() -> Result<()> {
    autoreleasepool(|_| {
        let mtm = MainThreadMarker::new().context("input method requires the main thread")?;
        let (id, name) = input_method_connection()?;
        let _ = Controller::class();
        if std::env::args().any(|s| s == "--check") {
            let empty = NSString::new();
            for (code, modifiers, special) in [
                (48, 0, SpecialKey::Tab),
                (48, MOD_SHIFT, SpecialKey::Tab),
                (125, 0, SpecialKey::Down),
                (126, 0, SpecialKey::Up),
                (36, 0, SpecialKey::Enter),
                (53, 0, SpecialKey::Escape),
                (49, 0, SpecialKey::Space),
            ] {
                let flags = if modifiers == MOD_SHIFT {
                    NSEventModifierFlags::Shift
                } else {
                    NSEventModifierFlags::empty()
                };
                let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                    NSEventType::KeyDown, NSPoint::ZERO, flags, 0.0, 0, None, &empty, &empty, false, code,
                ).context("could not create candidate keyboard event")?;
                let key = translate(&event).context("candidate key was not translated")?;
                assert_eq!((key.special(), key.modifiers), (special, modifiers));
            }
            candidates::check(mtm);
            for selector in [
                sel!(menu),
                sel!(showPreferences:),
                sel!(kanadeOpenSettings:),
                sel!(doCommandBySelector:commandDictionary:),
                sel!(chooseCandidate:),
            ] {
                let responds: bool =
                    unsafe { msg_send![Controller::class(), instancesRespondToSelector:selector] };
                assert!(responds);
            }
            let cache = OnceCell::new();
            let target = NSObject::new();
            let menu = retained_settings_menu(&cache, mtm, &target, RuntimeStatus::default());
            let item = menu.itemAtIndex(0).unwrap();
            let dot = NSImage::imageNamed(unsafe { NSImageNameStatusAvailable })
                .context("missing status indicator")?;
            for ai in [AiState::Running, AiState::Idle, AiState::Off] {
                let status = RuntimeStatus {
                    engine_running: Some(true),
                    ai: ai as i32,
                };
                let repeated = retained_settings_menu(&cache, mtm, &target, status);
                assert!(std::ptr::eq(&*menu, &*repeated));
                assert!(std::ptr::eq(&*item, &*repeated.itemAtIndex(0).unwrap()));
                assert_eq!(repeated.numberOfItems(), 3);
                for (index, (label, running)) in (1..).zip(status.menu_rows()) {
                    let line = repeated.itemAtIndex(index).unwrap();
                    assert_eq!(line.title().to_string(), label);
                    assert_eq!(line.state() == NSControlStateValueOn, running);
                    assert_eq!(line.onStateImage().as_deref(), Some(&*dot));
                    assert!(!line.isEnabled());
                    assert_eq!(line.action(), None);
                }
            }
            assert_eq!(item.tag(), 1001);
            assert_eq!(item.action(), Some(sel!(showPreferences:)));
            assert!(item.isEnabled());
            #[allow(clippy::print_stdout, reason = "fixed installer self-test result")]
            {
                println!(
                    "KanadeInputController commands, retained menu and bundle connection verified"
                );
            }
            return Ok(());
        }
        ipc::diagnostics::start(ipc::diagnostics::Component::InputMethod, None);
        ipc::diagnostics::record_panics();
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
        let server = unsafe {
            IMKServer::initWithName_bundleIdentifier(IMKServer::alloc(), Some(&name), Some(&id))
        }
        .context("input method server could not start")?;
        app.run();
        drop(server);
        Ok(())
    })
}

#[cfg(test)]
#[test]
fn repeated_activation_requires_the_original_mark_text_range_and_caret() {
    let range = NSRange::new(7, 4);
    let caret = NSRange::new(10, 0);
    let exact = Some(MarkObservation::Exact(range));
    let matches = |prior, current, selected, text: Option<&str>| {
        same_composition(
            prior,
            "あ😀い",
            3,
            current,
            || selected,
            |r| {
                assert_eq!(r, range);
                text.map(str::to_owned)
            },
        )
    };
    assert!(matches(exact, Some(range), Some(caret), Some("あ😀い")));
    for changed in [None, Some("あ😀う"), Some("")] {
        assert!(!matches(exact, Some(range), Some(caret), changed));
    }
    let stale = MarkEcho::new(range, "古い", caret).map(MarkObservation::Stale);
    for (prior, current, selected) in [
        (None, Some(range), Some(caret)),
        (stale, Some(range), Some(caret)),
        (exact, None, Some(caret)),
        (exact, Some(NSRange::new(8, 4)), Some(caret)),
        (exact, Some(range), None),
        (exact, Some(range), Some(NSRange::new(11, 0))),
        (exact, Some(range), Some(NSRange::new(10, 1))),
    ] {
        assert!(!same_composition(
            prior,
            "あ😀い",
            3,
            current,
            || selected,
            |_| unreachable!()
        ));
    }
}

#[cfg(test)]
#[test]
fn selected_commits_get_a_verified_empty_insertion_range() {
    let prior = NSRange::new(6, 4);
    let unspecified = NSRange::new(NSNotFound as usize, 0);
    for selection in [NSRange::new(0, 9), NSRange::new(6, 3)] {
        assert_eq!(
            continuation_range(prior, "あ😀", Some(selection), |r| r
                == NSRange::new(6, 3)),
            Some(NSRange::new(9, 0))
        );
        assert_eq!(
            continuation_range(prior, "あ😀", Some(selection), |_| false),
            None
        );
        assert_eq!(
            continuation_range(unspecified, "あ😀", Some(selection), |_| unreachable!()),
            None
        );
    }
    for selection in [
        NSRange::new(0, 6),
        NSRange::new(7, 2),
        NSRange::new(6, 4),
        NSRange::new(6, usize::MAX),
    ] {
        assert_eq!(
            continuation_range(prior, "あ😀", Some(selection), |_| unreachable!()),
            None
        );
    }
    for selection in [None, Some(NSRange::new(9, 0))] {
        assert_eq!(
            continuation_range(prior, "あ😀", selection, |_| unreachable!()),
            Some(unspecified)
        );
    }
}

#[cfg(test)]
#[test]
fn only_cancel_clears_a_mark_and_partial_commits_keep_the_suffix() {
    let mut reply = KeyReply {
        consumed: true,
        preedit: Some(Preedit::default()),
        ..Default::default()
    };
    assert!(mark_to_apply(&reply, false).is_none());
    assert!(mark_to_apply(&reply, true).is_some());
    reply.commit = Some(Commit {
        value: "前半".into(),
        ..Default::default()
    });
    assert!(mark_to_apply(&reply, true).is_none());
    assert!(mark_to_apply(&reply, false).is_none());
    reply.preedit.as_mut().unwrap().segments.push(Segment {
        value: "後半".into(),
        ..Default::default()
    });
    assert!(mark_to_apply(&reply, true).is_some());
}

#[cfg(test)]
#[test]
fn marked_text_tracks_segment_focus_in_utf16() {
    autoreleasepool(|_| {
        for focus in [None, Some(0), Some(1)] {
            let preedit = Preedit {
                segments: ["今日は🌸", "晴れです"]
                    .into_iter()
                    .enumerate()
                    .map(|(index, value)| Segment {
                        value: value.into(),
                        focused: Some(index) == focus,
                        ..Default::default()
                    })
                    .collect(),
                cursor_utf16: 9,
            };
            let marked = marked_text(&preedit, &ipc::surface(&preedit));
            assert_eq!(marked.string().to_string(), ipc::surface(&preedit));
            for (index, span) in [NSRange::new(0, 5), NSRange::new(5, 4)]
                .into_iter()
                .enumerate()
            {
                let mut range = NSRange::default();
                let underline = unsafe {
                    marked.attribute_atIndex_effectiveRange(
                        NSUnderlineStyleAttributeName,
                        span.location,
                        &mut range,
                    )
                };
                if let Some(focus) = focus {
                    let style = if index == focus {
                        NSUnderlineStyle::Thick
                    } else {
                        NSUnderlineStyle::Single
                    };
                    assert_eq!(range, span);
                    assert_eq!(
                        underline
                            .unwrap()
                            .downcast_ref::<NSNumber>()
                            .unwrap()
                            .integerValue(),
                        style.bits()
                    );
                } else {
                    assert!(underline.is_none());
                }
            }
        }
    });
}

#[cfg(test)]
mod translation_tests {
    use super::*;

    fn event_key(code: u16, text: &str, flags: NSEventModifierFlags) -> Option<Key> {
        let chars = NSString::from_str(text);
        let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            NSEventType::KeyDown, NSPoint::default(), flags, 0.0, 0, None, &chars, &chars, false, code,
        )?;
        translate(&event)
    }

    #[test]
    fn caps_lock_does_not_change_romaji_with_or_without_shift() {
        let caps = NSEventModifierFlags::CapsLock;
        let shift = NSEventModifierFlags::Shift;
        for (flags, characters, expected, modifiers) in [
            (NSEventModifierFlags::empty(), "a", "a", 0),
            (shift, "A", "A", MOD_SHIFT),
            (caps, "A", "a", 0),
            (caps | shift, "a", "A", MOD_SHIFT),
            (caps | shift, "A", "A", MOD_SHIFT),
        ] {
            let key = event_key(0, characters, flags).unwrap();
            assert_eq!((key.text.as_str(), key.modifiers), (expected, modifiers));
        }
    }

    #[test]
    fn physical_keypad_codes_distinguish_identical_characters_and_navigation() {
        let pad = NSEventModifierFlags::NumericPad;
        for (code, text) in [
            (0x52, "0"),
            (0x53, "1"),
            (0x54, "2"),
            (0x55, "3"),
            (0x56, "4"),
            (0x57, "5"),
            (0x58, "6"),
            (0x59, "7"),
            (0x5b, "8"),
            (0x5c, "9"),
            (0x41, "."),
            (0x41, ","),
            (0x43, "*"),
            (0x45, "+"),
            (0x4b, "/"),
            (0x4e, "-"),
            (0x51, "="),
            (0x5f, ","),
        ] {
            let key = event_key(code, text, pad).unwrap();
            assert_eq!(key.keypad(), KeypadFallback::AsText);
            assert_eq!(key.text, text);
        }
        assert_eq!(
            event_key(0x12, "1", pad).unwrap().keypad(),
            KeypadFallback::Standard
        );
        assert_eq!(
            event_key(0x4c, "\r", pad).unwrap().special(),
            SpecialKey::Enter
        );
        assert_eq!(
            event_key(0x7b, "\u{f702}", pad).unwrap().special(),
            SpecialKey::Left
        );
        assert!(event_key(0x53, "\u{f702}", pad).is_none());
        let modified = event_key(0x53, "1", pad | NSEventModifierFlags::Command).unwrap();
        assert_eq!(modified.modifiers, MOD_META);
        assert_eq!(modified.keypad(), KeypadFallback::AsText);
    }
}
