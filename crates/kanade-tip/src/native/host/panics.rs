//! Panics in the text service while a real TSF manager and a test document
//! call it. The process is that of the test, which goes on.
use super::*;

/// A panic that nothing catches ends the process, and every other test of
/// this program with it. So these tests run in a process of their own.
#[test]
fn no_panic_ends_the_process() -> Result<()> {
    let output = std::process::Command::new(std::env::current_exe().map_err(|_| failure())?)
        .args(["--ignored", "native::host::panics::"])
        .output()
        .map_err(|_| failure())?;
    let report = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{:#x?}\n{report}\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    // The filter found them.
    assert!(!report.contains("running 0 tests"), "{report}");
    Ok(())
}

/// What a user or the application does to a text service.
struct Scene {
    /// The peer's replies. The last one answers the action, if it asks.
    steps: &'static [Reply],
    /// Every text that the document may show afterwards: what it showed before
    /// and what the action makes of it. Nothing may be lost or doubled.
    texts: &'static [&'static str],
    prepare: fn(&Host) -> Result<()>,
    /// Some(true) for a key that was taken, Some(false) for one that passed.
    action: fn(&Host) -> Result<Option<bool>>,
}

/// Where a panic is made. Each counts from the start of the action.
#[derive(Clone, Copy, Debug)]
enum Panics {
    /// In a call from outside, before or after its body runs. It can be
    /// inside others, which run on.
    InCall { after: bool },
    /// In the middle of the work, as a request to the engine goes out or as
    /// its answer is back. Everything around it is unwound.
    AtRequest { answered: bool },
}

impl Panics {
    const ALL: [Self; 4] = [
        Self::InCall { after: false },
        Self::InCall { after: true },
        Self::AtRequest { answered: false },
        Self::AtRequest { answered: true },
    ];
    fn arm(self, skipped: u32) {
        match self {
            Self::InCall { after } => entry::probe::panic_in(skipped, after),
            Self::AtRequest { answered } => PANIC_AT_REQUEST.set(Some((skipped, answered))),
        }
    }
    /// True if there was no such call or request any more.
    fn disarm(self) -> bool {
        match self {
            Self::InCall { .. } => entry::probe::disarm(),
            Self::AtRequest { .. } => PANIC_AT_REQUEST.take().is_some(),
        }
    }
}

/// Runs the action of a scene with a panic in the first of the places that it
/// passes, then in the second, until it runs through. Wherever it is and
/// however deep, the process goes on and the text service is given up in the
/// same way. Returns how many places there were.
fn panic_everywhere(scene: &Scene) -> Result<usize> {
    let places = Cell::new(0);
    with_hint_host(|_| unsafe {
        let manager: ITfThreadMgr =
            CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER)?;
        let mut id = 0;
        manager
            .cast::<ITfThreadMgrEx>()?
            .ActivateEx(&mut id, TF_TMAE_NOACTIVATETIP)?;
        for panics in Panics::ALL {
            for skipped in 0.. {
                // A text service, a document and a session of its own.
                let (documents, host) = test_document(&manager, id, test_tip(&manager)?)?;
                manager.SetFocus(&documents)?;
                host.tip.shared.manager.replace(Some(manager.clone()));
                host.tip.shared.attribute.set(1);
                let server = serve(scene.steps)?;
                let endpoint = ENDPOINT.with_borrow(Clone::clone).ok_or_else(failure)?;
                (scene.prepare)(&host)?;
                let ends = host.store.ends.get();

                SENT.with_borrow_mut(Vec::clear);
                STRUCK.set(None);
                REPORTED.with_borrow_mut(Vec::clear);
                panics.arm(skipped);
                let taken = (scene.action)(&host)?;
                let through = panics.disarm();
                let place = format!("{panics:?} after {skipped} others");
                if !through {
                    check_given_up(&host, scene, taken, ends, &place)?;
                }
                host.tip.shared.client.borrow_mut().take();
                // The peer of a text service that never connected still waits.
                while !server.is_finished() {
                    let pipe = std::fs::File::options()
                        .read(true)
                        .write(true)
                        .open(&endpoint);
                    drop(pipe);
                    std::thread::sleep(Duration::from_millis(1));
                }
                let served = server.join().map_err(|_| failure())?;
                host.tip.shared.manager.take();
                drop(host);
                documents.Pop(TF_POPF_ALL)?;
                if through {
                    // Without a panic the whole scene is played to its end.
                    assert!(served.is_ok(), "{served:?}");
                    break;
                }
                places.set(places.get() + 1);
            }
        }
        manager.Deactivate()
    })?;
    Ok(places.get())
}

/// What holds after a panic, wherever it was.
fn check_given_up(
    host: &Host,
    scene: &Scene,
    taken: Option<bool>,
    ends: u32,
    place: &str,
) -> Result<()> {
    let shared = &host.tip.shared;
    let sent = SENT.with_borrow(Clone::clone);
    let (before, opens) = STRUCK.get().ok_or_else(failure)?;
    // Nothing leaves after the panic, least of all an acknowledgement, and
    // nothing connects again.
    assert_eq!(sent.len(), before, "{place}: {sent:?}");
    assert_eq!(OPENS.get(), opens, "{place}");
    // A key that was on its way to the engine is used up. Any other key is the
    // application's.
    if let Some(taken) = taken {
        assert_eq!(taken, sent.contains(&Sent::Key), "{place}: {sent:?}");
    }
    assert_eq!(REPORTED.with_borrow(Vec::len), 1, "{place}");

    assert!(shared.stopped.get(), "{place}");
    assert!(!shared.busy(), "{place}");
    assert!(shared.client.borrow().is_none(), "{place}");
    assert!(shared.departing.borrow().is_none(), "{place}");
    assert!(shared.pending.borrow().is_empty(), "{place}");
    assert!(shared.tested.get().is_none(), "{place}");
    assert!(shared.composition.borrow().is_none(), "{place}");
    assert!(shared.context.borrow().is_none(), "{place}");
    assert!(shared.page.borrow().items.is_empty(), "{place}");
    let popup = shared.window.borrow().as_ref().map(CandidateWindow::handle);
    assert!(
        !popup.is_some_and(|popup| unsafe { IsWindowVisible(popup) }.as_bool()),
        "{place}"
    );

    // The mark has ended, or does so when the document grants the request.
    dispatch_pending();
    assert_eq!(host.store.compositions.get(), 0, "{place}");
    assert!(host.store.ends.get() <= ends + 1, "{place}");
    let text = String::from_utf16_lossy(&host.store.text.borrow());
    assert!(scene.texts.contains(&text.as_str()), "{place}: {text}");
    host.check_display_attribute(VT_EMPTY)?;

    // Every later key passes: letters, Enter, Backspace and the mode key.
    for vk in [starter()?, 0x0d, 8, 0xf3] {
        assert!(!host.test(vk)? && !host.down(vk)?, "{place}: {vk:#x}");
        host.check_up(vk, false)?;
    }
    let keys: ITfKeyEventSink = host.tip.to_interface();
    unsafe {
        keys.OnSetFocus(false)?;
        keys.OnSetFocus(true)?;
    }
    assert!(!host.test(starter()?)?, "{place}");
    assert_eq!(OPENS.get(), opens, "{place}");
    assert_eq!(SENT.with_borrow(Vec::len), before, "{place}");
    assert_eq!(String::from_utf16_lossy(&host.store.text.borrow()), text);
    Ok(())
}

fn press_first(host: &Host) -> Result<()> {
    press(&host.tip, &host.context, starter()?)
}

/// A press as TSF delivers it: Down only comes if Test took the key.
fn press_any(host: &Host, vk: usize) -> Result<Option<bool>> {
    let tested = host.test(vk)?;
    assert!(
        !tested || !host.tip.shared.stopped.get(),
        "a text service that was given up claimed a key"
    );
    let taken = tested && host.down(vk)?;
    set_held(vk, false)?;
    Ok(Some(taken))
}

#[test]
#[ignore = "run in a process of its own by no_panic_ends_the_process"]
fn a_panic_anywhere_in_a_key_gives_the_text_service_up_and_not_the_application() -> Result<()> {
    for (scene, least) in [
        (
            // The first letter connects, composes and shows the mark.
            Scene {
                steps: &[Reply::Compose],
                texts: &["AB", "ABじ"],
                prepare: |_| Ok(()),
                action: |host| press_any(host, starter()?),
            },
            4,
        ),
        (
            // Enter commits. The text stays whether or not it was confirmed.
            Scene {
                steps: &[Reply::Converted, Reply::CommitConverted],
                texts: &["AB漢字"],
                prepare: press_first,
                action: |host| press_any(host, 0x0d),
            },
            4,
        ),
        (
            // The reply opens the list of candidates.
            Scene {
                steps: &[Reply::Compose, Reply::Candidates],
                texts: &["ABじ"],
                prepare: press_first,
                action: |host| press_any(host, usize::from(VK_SPACE.0)),
            },
            10,
        ),
        (
            // Enter arrives while the document is being edited for a letter,
            // and waits until that is done.
            Scene {
                steps: &[Reply::Compose, Reply::Commit],
                texts: &["AB", "ABじ", "AB字"],
                prepare: |host| {
                    let (keys, context) = (host.tip.to_interface(), host.context.clone());
                    host.store.callback.set(Some((
                        DuringEdit::SetText,
                        Box::new(move || deliver(&keys, &context, 0x0d).map(drop)),
                    )));
                    Ok(())
                },
                action: |host| press_any(host, starter()?),
            },
            10,
        ),
    ] {
        let places = panic_everywhere(&scene)?;
        assert!(places >= 2 * least, "{places} places for {:?}", scene.texts);
    }
    Ok(())
}

#[test]
#[ignore = "run in a process of its own by no_panic_ends_the_process"]
fn a_panic_anywhere_outside_of_a_key_gives_the_text_service_up_as_well() -> Result<()> {
    for (scene, least) in [
        (
            // A click on the first candidate.
            Scene {
                steps: &[Reply::Candidates, Reply::Select],
                texts: &["ABじ", "AB字"],
                prepare: press_first,
                action: |host| {
                    let popup = host.tip.shared.window.borrow();
                    let popup = popup.as_ref().ok_or_else(failure)?.handle();
                    unsafe {
                        SendMessageW(popup, WM_LBUTTONDOWN, Some(WPARAM(1)), None);
                        SendMessageW(popup, WM_LBUTTONUP, None, None);
                    }
                    Ok(None)
                },
            },
            4,
        ),
        (
            // The host chooses it for a list that it draws itself.
            Scene {
                steps: &[Reply::Candidates, Reply::Select],
                texts: &["ABじ", "AB字"],
                prepare: press_first,
                action: |host| {
                    let list: ITfCandidateListUIElementBehavior =
                        uiless::Element::new(&host.tip.shared).into();
                    let _ = unsafe { list.SetSelection(0).and_then(|()| list.Finalize()) };
                    Ok(None)
                },
            },
            4,
        ),
        (
            // The timer of the live conversion.
            Scene {
                steps: &[Reply::LiveTimer, Reply::LivePreview],
                texts: &["ABかんじ", "AB漢字"],
                prepare: press_first,
                action: |host| {
                    let pending = || host.tip.shared.page.borrow().live_delay_ms != 0;
                    dispatch_timers_while(pending);
                    Ok(None)
                },
            },
            3,
        ),
        (
            // The keyboard goes elsewhere, which commits the conversion.
            Scene {
                steps: &[Reply::Converted, Reply::CommitConverted],
                texts: &["AB漢字"],
                prepare: press_first,
                action: |host| {
                    let keys: ITfKeyEventSink = host.tip.to_interface();
                    unsafe { keys.OnSetFocus(false)? };
                    Ok(None)
                },
            },
            3,
        ),
        (
            // The same for a reading, which is left as it is.
            Scene {
                steps: &[Reply::Compose],
                texts: &["ABじ"],
                prepare: press_first,
                action: |host| {
                    let keys: ITfKeyEventSink = host.tip.to_interface();
                    unsafe { keys.OnSetFocus(false)? };
                    Ok(None)
                },
            },
            3,
        ),
    ] {
        let places = panic_everywhere(&scene)?;
        assert!(places >= 2 * least, "{places} places for {:?}", scene.texts);
    }
    Ok(())
}

/// The application can call another method while it answers the test of a key.
/// The test goes on after that one panicked, and has read the field already.
#[test]
#[ignore = "run in a process of its own by no_panic_ends_the_process"]
fn a_key_is_not_claimed_after_a_panic_in_a_call_inside_its_test() -> Result<()> {
    for panics in [false, true] {
        with_host(|host| {
            let attributes: ITfDisplayAttributeProvider = host.tip.to_interface();
            host.store.callback.set(Some((
                DuringEdit::AfterReadLock,
                Box::new(move || {
                    if panics {
                        entry::probe::panic_in(0, false);
                    }
                    let answer = unsafe { attributes.EnumDisplayAttributeInfo() };
                    assert_eq!(answer.is_err(), panics);
                    Ok(())
                }),
            )));
            // The first letter of a conversion looks for the engine, and is
            // claimed while none answers.
            assert_eq!(host.test(starter()?)?, !panics);
            assert_eq!(host.tip.shared.stopped.get(), panics);
            assert_eq!(OPENS.get(), usize::from(!panics));
            Ok(())
        })?;
    }
    Ok(())
}

/// The same during the press. It goes on without its session, and the key is the
/// application's unless it had already left for the engine.
#[test]
#[ignore = "run in a process of its own by no_panic_ends_the_process"]
fn a_press_keeps_its_key_after_a_panic_inside_it_only_if_the_key_was_sent() -> Result<()> {
    for (answers, at, sent) in [
        // The field is read before the key is sent, with an engine and without.
        (true, DuringEdit::AfterReadLock, false),
        (false, DuringEdit::AfterReadLock, false),
        // The reply to the key is being written.
        (true, DuringEdit::SetText, true),
    ] {
        with_hint_host(|host| {
            let server = answers.then(|| serve(&[Reply::Compose])).transpose()?;
            let vk = starter()?;
            assert!(host.test(vk)?);
            SENT.with_borrow_mut(Vec::clear);
            let attributes: ITfDisplayAttributeProvider = host.tip.to_interface();
            host.store.callback.set(Some((
                at,
                Box::new(move || {
                    entry::probe::panic_in(0, false);
                    assert!(unsafe { attributes.EnumDisplayAttributeInfo() }.is_err());
                    Ok(())
                }),
            )));
            assert_eq!(host.down(vk)?, sent, "engine: {answers}");
            assert_eq!(SENT.with_borrow(|all| all.contains(&Sent::Key)), sent);
            assert!(host.tip.shared.stopped.get());
            host.check_up(vk, false)?;
            if let Some(server) = server {
                let _ = server.join().map_err(|_| failure())?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// The sweeps above make their panics. Here and in the next test the code runs
/// into one: a slot that it borrows is in use.
#[test]
#[ignore = "run in a process of its own by no_panic_ends_the_process"]
fn a_key_whose_record_is_in_use_passes_to_the_application() -> Result<()> {
    with_host(|host| {
        let keys: ITfKeyEventSink = host.tip.to_interface();
        REPORTED.with_borrow_mut(Vec::clear);
        // The method borrows this slot mutably.
        let held = host.tip.presses.borrow();
        let tested = unsafe { keys.OnTestKeyDown(&host.context, WPARAM(0x41), LPARAM(1)) };
        drop(held);
        assert!(!tested?.as_bool());
        assert!(host.tip.shared.stopped.get());
        assert_eq!(REPORTED.with_borrow(Vec::len), 1);
        assert_eq!((OPENS.get(), host.store.end()), (0, 2));
        Ok(())
    })
}

#[test]
#[ignore = "run in a process of its own by no_panic_ends_the_process"]
fn a_timer_that_panics_while_it_edits_does_not_swallow_the_keys_after_it() -> Result<()> {
    with_host(|host| unsafe {
        let manager: ITfThreadMgr =
            CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER)?;
        manager.SetFocus(&host.context.GetDocumentMgr()?)?;
        let shared = &host.tip.shared;
        shared.manager.replace(Some(manager));
        let server = serve(&[Reply::LiveTimer])?;
        press_first(host)?;
        // The timer takes the session and says that an edit is under way.
        // Then it replaces this slot.
        let held = shared.context.borrow();
        dispatch_timers_while(|| !shared.stopped.get());
        drop(held);
        assert!(shared.stopped.get() && !shared.busy());
        assert_eq!(host.store.compositions.get(), 0);
        assert_eq!(host.store.ends.get(), 1);
        assert_eq!(
            String::from_utf16_lossy(&host.store.text.borrow()),
            "ABかんじ"
        );
        for vk in [starter()?, 0x0d, 8, 0xf3] {
            assert!(!host.test(vk)? && !host.down(vk)?);
            host.check_up(vk, false)?;
        }
        assert!(shared.pending.borrow().is_empty());
        finish(server)
    })
}

#[test]
#[ignore = "run in a process of its own by no_panic_ends_the_process"]
fn a_text_service_that_was_given_up_converts_once_it_is_activated_again() -> Result<()> {
    with_host(|host| unsafe {
        let manager: ITfThreadMgr =
            CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER)?;
        let server = serve(&[Reply::Compose])?;
        press_first(host)?;
        entry::probe::panic_in(0, false);
        assert!(!host.test(0x0d)?);
        assert!(host.tip.shared.stopped.get());
        finish(server)?;
        assert!(!host.test(starter()?)?);

        let service = host.tip.to_interface::<ITfTextInputProcessorEx>();
        service.Deactivate()?;
        assert!(host.tip.shared.stopped.get());
        // This client is no text service that TSF knows, so TSF refuses its
        // key sink. The text service works again before it asks for that.
        manager.SetFocus(&host.context.GetDocumentMgr()?)?;
        let _ = service.ActivateEx(&manager, host.tip.shared.tid.get(), 0);
        assert!(!host.tip.shared.stopped.get());
        host.tip.shared.japanese.set(true);
        check_connected_commit(&host.tip, &host.context)?;
        assert_eq!(
            String::from_utf16_lossy(&host.store.text.borrow()),
            "ABじ字"
        );
        service.Deactivate()
    })
}

/// A call can last, as one that shows a menu does. What was given up inside it
/// is out of the way at once. Only the mark waits, since the document may be in
/// the middle of an edit.
#[test]
#[ignore = "run in a process of its own by no_panic_ends_the_process"]
fn an_inner_panic_takes_the_candidates_away_before_the_outer_call_ends() -> Result<()> {
    with_hint_host(|host| {
        let shared = &host.tip.shared;
        let server = serve(&[Reply::Candidates])?;
        press_first(host)?;
        shared.stop_refinement();
        let popup = shared.window.borrow().as_ref().map(CandidateWindow::handle);
        let popup = popup.ok_or_else(failure)?;
        let visible = || unsafe { IsWindowVisible(popup) }.as_bool();
        assert!(visible());
        REPORTED.with_borrow_mut(Vec::clear);
        let vk = starter()?;
        guarded(|| {
            entry::probe::panic_in(0, false);
            assert!(!host.test(vk)?);
            assert!(shared.stopped.get() && !visible());
            assert!(shared.client.borrow().is_none());
            assert_eq!(host.store.compositions.get(), 1);
            assert_eq!(REPORTED.with_borrow(Vec::len), 0);
            Ok(())
        })?;
        assert_eq!(host.store.compositions.get(), 0);
        assert_eq!(REPORTED.with_borrow(Vec::len), 1);
        finish(server)
    })
}

/// The call around a panic runs on. It may still want to put the reading in
/// place of the conversion that is shown, as it does when a session is lost.
#[test]
#[ignore = "run in a process of its own by no_panic_ends_the_process"]
fn a_call_that_runs_on_leaves_the_text_as_it_is_shown() -> Result<()> {
    for stopped in [false, true] {
        with_host(|host| {
            let shared = &host.tip.shared;
            let server = serve(&[Reply::Converted])?;
            press_first(host)?;
            shared.with_client(&host.context, |_, document| {
                shared.stopped.set(stopped);
                document.finish_reading("かんじ");
            });
            assert_eq!(
                String::from_utf16_lossy(&host.store.text.borrow()),
                if stopped { "AB漢字" } else { "ABかんじ" }
            );
            assert_eq!(host.store.compositions.get(), 0);
            shared.client.borrow_mut().take();
            finish(server)
        })?;
    }
    Ok(())
}

/// Deactivation takes every step, whichever of them panics.
#[test]
#[ignore = "run in a process of its own by no_panic_ends_the_process"]
fn a_panic_in_deactivation_does_not_keep_the_rest_of_it_from_happening() -> Result<()> {
    for skipped in 0.. {
        let through = Cell::new(false);
        with_host(|host| unsafe {
            let manager: ITfThreadMgr =
                CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER)?;
            let tid = host.tip.shared.tid.get();
            let mode = input_mode::Mode::attach(&manager, tid, &host.tip.to_interface())?;
            mode.switch().apply(tid, input_mode::Command::On)?;
            host.tip.mode.replace(Some(mode));
            manager.SetFocus(&host.context.GetDocumentMgr()?)?;
            host.tip.shared.manager.replace(Some(manager));
            let server = serve(&[Reply::Compose])?;
            press_first(host)?;
            // The first call is the deactivation itself.
            entry::probe::panic_in(skipped + 1, false);
            let service = host.tip.to_interface::<ITfTextInputProcessorEx>();
            service.Deactivate()?;
            through.set(entry::probe::disarm());
            dispatch_pending();
            // Only the step whose own guard panicked first is left out.
            assert!(host.tip.mode.borrow().is_none() || skipped == 1);
            assert!(host.tip.shared.manager.borrow().is_none());
            assert_eq!(host.store.compositions.get(), 0);
            assert_eq!(String::from_utf16_lossy(&host.store.text.borrow()), "ABじ");
            finish(server)
        })?;
        if through.get() {
            assert!(skipped >= 3, "{skipped}");
            break;
        }
    }
    Ok(())
}

/// What belongs to a text service without being called for a key.
#[test]
#[ignore = "run in a process of its own by no_panic_ends_the_process"]
fn a_panic_in_a_window_or_the_taskbar_button_gives_the_text_service_up() -> Result<()> {
    #[derive(Clone, Copy, Debug)]
    enum Part {
        Paint,
        Notice,
        Button,
        Attribute,
    }
    for part in [Part::Paint, Part::Notice, Part::Button, Part::Attribute] {
        with_hint_host(|host| unsafe {
            let shared = &host.tip.shared;
            let server = serve(&[Reply::Candidates])?;
            press_first(host)?;
            shared.stop_refinement();
            let popup = shared.window.borrow().as_ref().map(CandidateWindow::handle);
            let popup = popup.ok_or_else(failure)?;
            assert!(IsWindowVisible(popup).as_bool());
            REPORTED.with_borrow_mut(Vec::clear);
            match part {
                Part::Paint => {
                    entry::probe::panic_in(0, false);
                    SendMessageW(popup, WM_PAINT, None, None);
                    // A request to paint that stays would come back for ever.
                    let mut rest = RECT::default();
                    assert!(
                        !windows::Win32::Graphics::Gdi::GetUpdateRect(
                            popup,
                            Some(&mut rest),
                            false
                        )
                        .as_bool()
                    );
                }
                Part::Notice => {
                    let _notice = mode_hint::Hint::for_discard(mode_hint::input_rect())?;
                    entry::probe::panic_in(0, false);
                    SendMessageW(LAST_HINT.get(), WM_MOUSEMOVE, None, None);
                }
                Part::Button => {
                    let manager: ITfThreadMgr =
                        CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER)?;
                    let tid = shared.tid.get();
                    let mode = input_mode::Mode::attach(&manager, tid, &host.tip.to_interface())?;
                    let item = language_bar::Item::add(
                        &manager,
                        tid,
                        mode.switch(),
                        language_bar::MenuHost {
                            available: Box::new(|| false),
                            open: Box::new(|| Err(failure())),
                            status: Box::new(ipc::RuntimeStatus::default),
                        },
                    )?;
                    let button = item.button().to_interface::<ITfLangBarItemButton>();
                    entry::probe::panic_in(0, false);
                    assert!(button.GetIcon().is_err());
                    // The button itself goes on.
                    assert!(button.GetText().is_ok());
                }
                Part::Attribute => {
                    let attributes: ITfDisplayAttributeProvider = host.tip.to_interface();
                    let info = attributes.GetDisplayAttributeInfo(&attributes::INPUT)?;
                    entry::probe::panic_in(0, true);
                    assert!(info.GetGUID().is_err());
                }
            }
            assert!(!entry::probe::disarm(), "{part:?}");
            assert!(shared.stopped.get(), "{part:?}");
            assert_eq!(REPORTED.with_borrow(Vec::len), 1, "{part:?}");
            assert!(!IsWindowVisible(popup).as_bool(), "{part:?}");
            dispatch_pending();
            assert_eq!(host.store.compositions.get(), 0, "{part:?}");
            assert!(!host.test(starter()?)?, "{part:?}");
            finish(server)
        })?;
    }
    Ok(())
}
