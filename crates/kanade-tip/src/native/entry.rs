//! The calls that reach this DLL from outside, and what a panic in one of
//! them leads to.
//!
//! The host, TSF and Windows call `extern "system"` functions: the methods of
//! COM objects, window procedures, thread pool callbacks and exports. Rust
//! ends the process when a panic reaches the edge of such a function, and the
//! process is an application with somebody's documents in it. So every one of
//! them runs its body in `guarded` or one of its variants. A test below reads
//! the sources and finds any that does not.
//!
//! A panic leaves half done whatever was being done, so the text service of
//! the thread is given up with it. Its session ends without an
//! acknowledgement, its queue is dropped, its mark ends with the text that is
//! shown, and every later key is the application's until the text service is
//! activated again. Then the engine is told where it happened, once.
//!
//! Calls can be inside each other, since a document calls back while it is
//! edited. The calls further out run on after an inner one was given up. They
//! find the text service stopped, and the mark is ended when the outermost of
//! them is done and nothing is being edited any more.
//!
//! The destructors of COM objects run in `Release`, which the `windows` crate
//! generates and nothing here can guard. None of them borrows a slot that a
//! call further out may hold; the same test sees to that.
use super::*;
use kanade_ipc::frontend_panic::Place;
use std::panic::{AssertUnwindSafe, catch_unwind};

thread_local! {
    /// How many guarded calls are running, one inside the other.
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    /// The first panic that was caught since the outermost of them began.
    static CAUGHT: Cell<Option<Caught>> = const { Cell::new(None) };
    /// Where the latest panic started. The panic hook sets it.
    static PLACE: Cell<Option<Place>> = const { Cell::new(None) };
    static SERVICES: RefCell<Vec<Weak<Shared>>> = const { RefCell::new(Vec::new()) };
}

/// A panic that ended in this DLL. The place is known if the hook runs, and
/// if the panic started in a file of this DLL.
#[derive(Clone, Copy)]
pub(super) struct Caught(pub(super) Option<Place>);

/// Notes where a panic starts. The hook is given its message as well, which
/// can quote the text that was being handled: that is not looked at.
pub(super) fn note(location: Option<&std::panic::Location<'_>>) {
    PLACE.set(location.and_then(Place::of));
}

/// What the caller is told about a call that was not carried out.
pub(super) trait Refused {
    fn refused() -> Self;
}
impl Refused for () {
    fn refused() {}
}
impl<T> Refused for Result<T> {
    fn refused() -> Self {
        Err(failure())
    }
}

/// Runs the body of a call from outside.
pub(super) fn guarded<R: Refused>(body: impl FnOnce() -> R) -> R {
    guarded_or(R::refused, body)
}

/// The same, with an answer of its own for a call that was not carried out.
pub(super) fn guarded_or<R>(refused: impl FnOnce() -> R, body: impl FnOnce() -> R) -> R {
    let outer = DEPTH.get();
    DEPTH.set(outer + 1);
    let result = contain(|| {
        #[cfg(any(test, kanade_tip_panic_probe))]
        let call = probe::enter();
        let result = body();
        #[cfg(any(test, kanade_tip_panic_probe))]
        call.leave();
        result
    });
    if let Err(caught) = &result {
        CAUGHT.set(CAUGHT.get().or(Some(*caught)));
        for service in services() {
            let _ = contain(|| service.stop());
        }
    }
    if outer == 0 && CAUGHT.get().is_some() {
        // Ending a mark calls the host, which can call back. Those calls are
        // inside this one: another panic among them ends here as well.
        for service in services() {
            let _ = contain(|| service.give_up());
        }
        if let Some(caught) = CAUGHT.take() {
            report(caught);
        }
    }
    DEPTH.set(outer);
    result.unwrap_or_else(|_| refused())
}

/// Runs `body` and catches its panic, whatever the payload of that panic does
/// when it is dropped.
pub(super) fn contain<R>(body: impl FnOnce() -> R) -> std::result::Result<R, Caught> {
    catch_unwind(AssertUnwindSafe(body)).map_err(|payload| {
        let caught = Caught(PLACE.take());
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
            std::mem::forget(payload);
            PLACE.set(None);
        }
        caught
    })
}

/// The unit tests look at their own thread. Everything else tells the engine.
fn report(caught: Caught) {
    #[cfg(test)]
    host::REPORTED.with_borrow_mut(|all| all.push(caught));
    #[cfg(not(test))]
    programs::report_panic(caught);
}

/// Every text service that this thread has now. A host has one; others exist
/// for a moment to be asked what they can do.
fn services() -> Vec<Rc<Shared>> {
    SERVICES
        .try_with(|all| {
            let all = all.try_borrow().ok()?;
            Some(all.iter().filter_map(Weak::upgrade).collect())
        })
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Keeps a new text service among those of its thread.
pub(super) fn enrol(service: &Rc<Shared>) {
    let _ = SERVICES.try_with(|all| {
        if let Ok(mut all) = all.try_borrow_mut() {
            all.push(Rc::downgrade(service));
        }
    });
}

/// Forgets the text services that are gone.
pub(super) fn strike_off() {
    let _ = SERVICES.try_with(|all| {
        if let Ok(mut all) = all.try_borrow_mut() {
            all.retain(|service| service.strong_count() > 0);
        }
    });
}

/// Takes what a slot holds, unless a call further out is using it.
pub(super) fn vacate<T: Default>(slot: &RefCell<T>) -> T {
    slot.try_borrow_mut()
        .map(|mut slot| std::mem::take(&mut *slot))
        .unwrap_or_default()
}

impl Shared {
    /// A call into this text service. One that was given up takes none.
    pub(super) fn guarded<R: Refused>(&self, body: impl FnOnce() -> R) -> R {
        self.guarded_or(R::refused, body)
    }

    pub(super) fn guarded_or<R>(&self, refused: impl FnOnce() -> R, body: impl FnOnce() -> R) -> R {
        if self.stopped.get() {
            refused()
        } else {
            guarded_or(refused, body)
        }
    }

    /// The press of a key. A press that is given up is the application's,
    /// unless its key was already on the way to the engine. Then nobody knows
    /// what came of it, and it is used up like a key whose reply was lost.
    pub(super) fn guarded_press(&self, body: impl FnOnce() -> Result<BOOL>) -> Result<BOOL> {
        let before = self.sent.get();
        let sent = || self.sent.get() != before;
        let taken = self.guarded_or(|| Ok(sent().into()), body)?.as_bool();
        // A call inside the press can be the one that panicked. The press then
        // went on without its session, as if no engine had answered, and may
        // have claimed a key that nobody has received.
        Ok((taken && (sent() || !self.stopped.get())).into())
    }

    /// Stops this text service and drops what it was doing, except for the
    /// mark in the document. The engine hears nothing more, not even that an
    /// edit was applied: what was not acknowledged is not learned. A call
    /// further out can still hold one of these slots or the session. Nothing
    /// it does with them gets out any more, and `give_up` comes after it.
    fn stop(&self) {
        self.stopped.set(true);
        self.tested.set(None);
        self.mode_queued.set(false);
        self.dispatching.set(false);
        drop(vacate(&self.client));
        drop(vacate(&self.pending));
        drop(vacate(&self.dispatching_starter));
        drop(vacate(&self.editing));
        drop(vacate(&self.departing));
        self.hide();
    }

    /// Drops all of it, and ends the mark with the text that is shown.
    fn give_up(&self) {
        // Of all this the user sees the mark most. It ends in any case.
        let _ = contain(|| self.stop());
        let mark = self.forget_mark();
        self.clear_document();
        if let Some(mark) = mark {
            self.end_forgotten(mark);
        }
    }
}

/// Panics on demand. No shipped build has this.
#[cfg(any(test, kanade_tip_panic_probe))]
pub(super) mod probe {
    use super::*;

    thread_local! {
        static CALLS: Cell<u32> = const { Cell::new(0) };
        static TARGET: Cell<Option<(u32, bool)>> = const { Cell::new(None) };
    }

    /// The guarded call that begins after `skipped` others panics, either
    /// before or after its body runs.
    pub(in super::super) fn panic_in(skipped: u32, after: bool) {
        TARGET.set(Some((CALLS.get().wrapping_add(skipped), after)));
    }

    /// True if no call has panicked since. None will any more.
    #[cfg(test)]
    pub(in super::super) fn disarm() -> bool {
        TARGET.take().is_some()
    }

    pub(super) struct Call(u32);

    pub(super) fn enter() -> Call {
        let call = Call(CALLS.replace(CALLS.get().wrapping_add(1)));
        call.strike(false);
        call
    }

    impl Call {
        pub(super) fn leave(self) {
            self.strike(true);
        }
        fn strike(&self, after: bool) {
            if TARGET.get() == Some((self.0, after)) {
                TARGET.set(None);
                synthetic();
            }
        }
    }

    #[allow(clippy::panic, reason = "the panic that the tests are about")]
    pub(in super::super) fn synthetic() -> ! {
        #[cfg(test)]
        host::struck();
        std::panic::panic_any("synthetic TIP panic")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn source(file: &Path) -> Result<String> {
        let text = std::fs::read_to_string(file).map_err(|_| failure())?;
        Ok(text.replace("\r\n", "\n"))
    }

    /// The sources of this crate that are shipped, without their unit tests.
    fn shipped() -> Result<Vec<(String, String)>> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        for folder in [root.clone(), root.join("native")] {
            for entry in std::fs::read_dir(folder).map_err(|_| failure())? {
                let path = entry.map_err(|_| failure())?.path();
                let name = path
                    .strip_prefix(&root)
                    .ok()
                    .and_then(Path::to_str)
                    .ok_or_else(failure)?
                    .replace('\\', "/");
                // The test host is a module of the unit tests only.
                if path.is_file() && name != "native/host.rs" {
                    let text = source(&path)?;
                    // A module of unit tests ends its file. The declaration of
                    // the test host, `mod host;`, ends nothing.
                    let tests = text.match_indices("\n#[cfg(test)]\nmod ").find(|(at, _)| {
                        let declared = text.get(at + 1..).and_then(|rest| rest.lines().nth(1));
                        declared.is_some_and(|line| line.ends_with('{'))
                    });
                    let end = tests.map_or(text.len(), |(at, _)| at);
                    files.push((name, text.get(..end).ok_or_else(failure)?.to_owned()));
                }
            }
        }
        files.sort();
        Ok(files)
    }

    /// The bodies of the functions whose first line is `starts`, with the
    /// line and the name of each. rustfmt closes a function at its indentation.
    fn functions(text: &str, starts: impl Fn(&str) -> bool) -> Vec<(usize, &str, String)> {
        let lines: Vec<&str> = text.lines().collect();
        let mut found = Vec::new();
        for (number, line) in lines.iter().enumerate() {
            let code = line.trim_start();
            if !starts(code) || code.ends_with(';') {
                continue;
            }
            let end = format!("{}}}", " ".repeat(line.len() - code.len()));
            let rest: Vec<&str> = lines
                .iter()
                .skip(number)
                .take_while(|line| ***line != *end)
                .copied()
                .collect();
            let whole = rest.join("\n");
            let name = code.split("fn ").nth(1).unwrap_or_default();
            let name = name.split(['(', '<']).next().unwrap_or_default();
            // The body begins after the first line that ends in a brace. It
            // keeps its indentation: the functions of a block are found by it.
            let body = whole.split_once("{\n").map(|(_, body)| body.to_owned());
            found.push((number + 1, name, body.unwrap_or_default()));
        }
        found
    }

    /// An answer that runs nothing: `Ok(())`, `Err(E_NOTIMPL.into())`.
    fn constant(body: &str) -> bool {
        let value = ["Ok(", "Err("]
            .iter()
            .find_map(|start| body.strip_prefix(start)?.strip_suffix(')'));
        value.is_some_and(|value| {
            let value = value.strip_suffix(".into()").unwrap_or(value);
            value == "()" || value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    }

    /// Whether the parenthesis that `code` begins with closes at its end.
    fn is_one_group(code: &str) -> bool {
        let (mut depth, mut quoted, mut escaped) = (0, false, false);
        for (at, c) in code.char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                '(' if !quoted => depth += 1,
                ')' if !quoted => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return at + c.len_utf8() == code.len() && c == ')';
            }
        }
        false
    }

    /// Whether one guard makes up the whole body, or nothing runs in it.
    fn is_guarded(body: &str) -> bool {
        let code: Vec<&str> = body
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with("//"))
            .collect();
        let code = code.join("\n");
        let code = code.trim();
        // rustfmt can put a receiver on a line of its own.
        let call = code.strip_prefix("self.shared").map(str::trim_start);
        let call = call.and_then(|call| call.strip_prefix('.')).unwrap_or(code);
        let arguments = ["guarded_or", "guarded_press", "guarded"]
            .iter()
            .find_map(|guard| call.strip_prefix(guard));
        constant(code) || arguments.is_some_and(is_one_group)
    }

    #[test]
    fn every_call_from_outside_is_guarded() -> Result<()> {
        let mut calls = Vec::new();
        for (file, text) in shipped()? {
            // The methods of COM objects.
            let blocks = functions(&text, |line| {
                line.starts_with("impl ") && line.contains("_Impl for ")
            });
            for (line, _, block) in blocks {
                for (within, name, body) in functions(&block, |line| line.starts_with("fn ")) {
                    calls.push((format!("{file}:{} {name}", line + within), body));
                }
            }
            // Window procedures, callbacks and exports. A declaration of a
            // function of Windows ends in a semicolon.
            let others = functions(&text, |line| {
                line.contains("extern \"system\" fn ") && !line.starts_with("//")
            });
            for (line, name, body) in others {
                calls.push((format!("{file}:{line} {name}"), body));
            }
        }
        let open: Vec<&str> = calls
            .iter()
            .filter(|(_, body)| !is_guarded(body))
            .map(|(place, _)| place.as_str())
            .collect();
        assert!(open.is_empty(), "a panic can reach the host from {open:#?}");

        // The search itself: it has found what is known to be there.
        for known in [
            "OnKeyDown",
            "ActivateEx",
            "DoEditSession",
            "OnLayoutChange",
            "GetAttributeInfo",
            "OnClick",
            "Finalize",
            "DrawGlyphRun",
            "CreateInstance",
            "window_proc",
            "tooltip_proc",
            "DllMain",
            "DllGetClassObject",
        ] {
            assert!(
                calls.iter().any(|(place, _)| place.ends_with(known)),
                "{known} was not found"
            );
        }
        assert!(calls.len() > 70, "{}", calls.len());
        Ok(())
    }

    #[test]
    fn the_search_tells_a_guarded_body_from_an_open_one() {
        for guarded in [
            "guarded(|| self.write(cookie))",
            "self.shared\n    .guarded_or(\n        || Ok(()),\n        || Ok(()),\n    )",
            "guarded(|| self.name(\") \\\" (\"))",
            "// A comment.\nself.shared.guarded_press(|| self.press(w, l))",
            "Ok(())",
            "Ok(0x3f)",
            "Err(E_NOTIMPL.into())",
        ] {
            assert!(is_guarded(guarded), "{guarded}");
        }
        for open in [
            "self.sync_mode();\nOk(())",
            "let x = self.slot.borrow();\nguarded(|| x.run())",
            "guarded(|| self.run());\nself.more()",
            "guarded(|| self.run()).and(self.more())",
            "self.shared.choose(guarded(|| 1))",
            "Ok(self.slot.borrow().len())",
            "Ok(self.guid)",
            "",
        ] {
            assert!(!is_guarded(open), "{open}");
        }
    }

    #[test]
    fn no_destructor_borrows_a_slot() -> Result<()> {
        let mut found = 0;
        for (file, text) in shipped()? {
            for (line, _, body) in functions(&text, |line| {
                line.starts_with("impl") && line.contains("Drop for ")
            }) {
                found += 1;
                for borrow in [".borrow()", ".borrow_mut()", ".replace("] {
                    assert!(!body.contains(borrow), "{file}:{line} uses {borrow}");
                }
            }
        }
        assert!(found > 8, "{found}");
        Ok(())
    }

    #[test]
    fn the_engine_knows_every_source_file_of_this_dll() -> Result<()> {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .ok_or_else(failure)?;
        let mut files = Vec::new();
        let mut folders = ["kanade-tip/src", "kanade-ipc/src"]
            .map(str::to_owned)
            .to_vec();
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(crates.join(&folder)).map_err(|_| failure())? {
                let entry = entry.map_err(|_| failure())?;
                let name = format!("{folder}/{}", entry.file_name().to_string_lossy());
                if entry.path().is_dir() {
                    folders.push(name);
                } else {
                    files.push(name);
                }
            }
        }
        // Not part of the DLL: the test host, and what only macOS has.
        files.retain(|name| {
            ![
                "kanade-tip/src/native/host",
                "kanade-ipc/src/settings_log.rs",
                "kanade-ipc/src/unix",
            ]
            .iter()
            .any(|start| name.starts_with(start))
        });
        files.sort();
        let mut listed: Vec<_> = kanade_ipc::frontend_panic::FILES.to_vec();
        listed.sort_unstable();
        assert_eq!(files, listed);
        for name in files {
            let lines = source(&crates.join(&name))?.lines().count();
            assert!(
                lines <= kanade_ipc::frontend_panic::MAX_LINE as usize,
                "{name} has {lines} lines"
            );
        }
        Ok(())
    }

    #[test]
    #[allow(clippy::panic, reason = "panics with a payload of its own")]
    fn a_payload_that_panics_when_it_is_dropped_ends_here() {
        struct Bomb;
        impl Drop for Bomb {
            fn drop(&mut self) {
                std::panic::panic_any("a payload that panics again");
            }
        }
        assert!(contain(|| std::panic::panic_any(Bomb)).is_err());
        let answer = guarded_or(|| 1, || std::panic::panic_any(Bomb));
        assert_eq!(answer, 1);
        // The thread goes on as before.
        assert_eq!(guarded_or(|| 1, || 2), 2);
        assert_eq!(DEPTH.get(), 0);
    }

    #[test]
    fn nested_calls_are_settled_once_by_the_outermost() {
        let before = host::REPORTED.with_borrow(Vec::len);
        let count = || host::REPORTED.with_borrow(Vec::len) - before;
        let answer = guarded_or(
            || "refused",
            || {
                let inner = guarded_or(
                    || "refused",
                    || {
                        probe::panic_in(0, true);
                        guarded(|| ());
                        "inner"
                    },
                );
                // The call between goes on, and nobody has been told yet.
                assert_eq!((inner, count()), ("inner", 0));
                "outer"
            },
        );
        assert_eq!((answer, count()), ("outer", 1));
    }
}
