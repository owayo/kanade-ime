// SPDX-License-Identifier: MIT
//! Stands in for a frontend in a process of its own, in the tests of this
//! package. Built only with the `fault-injection` feature; no shipped build
//! has it.
//!
//! A test process cannot be every host a text service runs in. With
//! `type <endpoint> <engine>` this program connects to that engine as a
//! frontend does, types a word and exits with what came of it. `<engine>` is
//! the expected engine relative to this program's folder. Like the text
//! service beside the installed engine, this program names it by the native
//! path next to its own, which needs no drive letter.
//! `space <endpoint> <engine>` exercises successive changes to the width of
//! an idle Space. Its test server supplies its full native executable path.
//! `manage <endpoint> <engine>` asks for the settings, as the settings program
//! does; a test copies this program to the name and place of that one.
//! `manage-after <file> <endpoint> <engine>` does so once the file is there, as
//! a settings window that was opened before.
//! `look <endpoint> <engine> <value>` looks for a value that was chosen in
//! another application.
//! `report <endpoint> <engine> <build> <file> <line>` claims a panic in the
//! input method, in these numbers.

/// A command line this program does not know.
const USAGE: i32 = 64;

#[cfg(windows)]
mod frontend {
    use kanade_ipc::{
        Ack, Context, FrontendPanic, Hello, Key, KeyReply, KeyRequest, Manage, Privacy, Request,
        Response, Revision, SpecialKey,
        frontend::{Client, Document},
        manage, request, response,
        windows::{Pipe, Program, native_executable},
    };
    use std::{ffi::OsStr, path::Path};

    /// Connects as a text service does. No connection is reported as the
    /// system's error code, kept apart from every other result.
    fn connect(endpoint: &OsStr, engine: &OsStr) -> Result<Pipe, i32> {
        let endpoint = endpoint.to_str().ok_or(super::USAGE)?;
        let failed = |error: std::io::Error| 1000 + error.raw_os_error().unwrap_or(0);
        let program = native_executable().map_err(failed)?;
        let mut folder = program.parent();
        let mut engine = Path::new(engine);
        // The native name is compared as it is written.
        while let Ok(rest) = engine.strip_prefix("..") {
            (folder, engine) = (folder.and_then(Path::parent), rest);
        }
        let expected = Program::Native(folder.ok_or(super::USAGE)?.join(engine));
        Pipe::connect_to(endpoint, &expected).map_err(failed)
    }
    struct Editor(String);
    impl Document for Editor {
        fn apply(&mut self, reply: &KeyReply) -> bool {
            if let Some(commit) = &reply.commit {
                self.0.push_str(&commit.value);
            }
            true
        }
        fn finish_reading(&mut self, reading: &str) -> bool {
            self.0.push_str(reading);
            true
        }
    }
    /// 0 when a word typed in romaji was committed as kana.
    pub fn type_word(endpoint: &OsStr, engine: &OsStr) -> i32 {
        let pipe = match connect(endpoint, engine) {
            Ok(pipe) => pipe,
            Err(code) => return code,
        };
        let Ok(mut client) = Client::connect(pipe) else {
            return 3;
        };
        let mut editor = Editor(String::new());
        let context = || Context {
            privacy: Privacy::Private as i32,
            ..Default::default()
        };
        let letters = "kana".chars().map(|letter| Key {
            text: letter.into(),
            ..Default::default()
        });
        let enter = Key {
            special: SpecialKey::Enter as i32,
            ..Default::default()
        };
        let consumed = letters
            .chain(Some(enter))
            .all(|key| client.key(key, context(), false, &mut editor));
        if consumed && editor.0 == "かな" {
            0
        } else {
            1
        }
    }

    /// One exchange without the checks of a frontend.
    fn ask(pipe: &mut Pipe, body: request::Body) -> Option<response::Body> {
        pipe.begin(kanade_ipc::REQUEST_TIMEOUT);
        kanade_ipc::send(pipe, &Request { body: Some(body) }).ok()?;
        kanade_ipc::receive::<Response, _>(pipe).ok()?.body
    }
    /// 0 when the engine answered a management request and 2 when it did not.
    /// The request changes nothing, and nothing of the answer is kept.
    pub fn manage(endpoint: &OsStr, engine: &OsStr) -> i32 {
        let mut pipe = match connect(endpoint, engine) {
            Ok(pipe) => pipe,
            Err(code) => return code,
        };
        let hello = Hello {
            min_version: 2,
            max_version: 2,
            management_only: true,
        };
        if !matches!(
            ask(&mut pipe, request::Body::Hello(hello)),
            Some(response::Body::Welcome(_))
        ) {
            return 3;
        }
        let settings = Manage {
            action: manage::Action::GetSettings as i32,
            ..Default::default()
        };
        match ask(&mut pipe, request::Body::Manage(settings)) {
            Some(response::Body::Management(_)) => 0,
            _ => 2,
        }
    }
    /// The same, once `file` is there. 6 when it never was.
    pub fn manage_after(file: &OsStr, endpoint: &OsStr, engine: &OsStr) -> i32 {
        for _ in 0..3000 {
            if Path::new(file).exists() {
                return manage(endpoint, engine);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        6
    }
    /// Types a word and claims an ordinary field of an application that
    /// learns. Answers 100 times the place of `wanted` in the conversion, and
    /// adds 1 if it was suggested before, 2 if the engine said that the
    /// application learns and 4 if it told which ones are excluded.
    pub fn look(endpoint: &OsStr, engine: &OsStr, wanted: &OsStr) -> i32 {
        let mut pipe = match connect(endpoint, engine) {
            Ok(pipe) => pipe,
            Err(code) => return code,
        };
        let hello = request::Body::Hello(Hello::for_input());
        let Some(response::Body::Welcome(welcome)) = ask(&mut pipe, hello) else {
            return 3;
        };
        let policy = welcome.learning_policy.unwrap_or_default();
        let mut found = if policy.enabled { 2 } else { 0 };
        if !policy.excluded_apps.is_empty() {
            found |= 4;
        }
        let mut revision = Some(Revision {
            connection: welcome.connection,
            context: 1,
            composition: 0,
        });
        for (seq, letter) in (1..).zip("kami ".chars()) {
            let mut key = Key::default();
            if letter == ' ' {
                key.special = SpecialKey::Space as i32;
            } else {
                key.text = letter.into();
            }
            let request = request::Body::Key(KeyRequest {
                revision,
                event_seq: seq,
                key: Some(key),
                context: Some(Context {
                    privacy: Privacy::Normal as i32,
                    app: r"C:\apps\editor.exe".into(),
                    ..Default::default()
                }),
                passed_through: false,
            });
            let Some(response::Body::Key(reply)) = ask(&mut pipe, request) else {
                return 4;
            };
            revision = reply.revision;
            let page = reply.candidates.unwrap_or_default();
            let place = page
                .items
                .iter()
                .position(|item| wanted == item.value.as_str());
            match (place, page.suggestion) {
                (Some(_), true) => found |= 1,
                (Some(place), false) => found += 100 * (place as i32 + 1),
                (None, _) => {}
            }
            let ack = request::Body::Ack(Ack {
                revision,
                event_seq: seq,
                applied: true,
            });
            if kanade_ipc::send(&mut pipe, &Request { body: Some(ack) }).is_err() {
                return 5;
            }
        }
        found
    }

    /// 0 when the engine has taken the report.
    pub fn report(endpoint: &OsStr, engine: &OsStr, numbers: &[std::ffi::OsString]) -> i32 {
        let numbers: Vec<u32> = numbers
            .iter()
            .filter_map(|number| number.to_str()?.parse().ok())
            .collect();
        let &[build, file, line] = numbers.as_slice() else {
            return super::USAGE;
        };
        match connect(endpoint, engine) {
            Ok(mut pipe) => {
                pipe.begin(kanade_ipc::REQUEST_TIMEOUT);
                let report = FrontendPanic { build, file, line };
                i32::from(report.report(&mut pipe).is_err())
            }
            Err(code) => code,
        }
    }

    /// Two idle presses, using the TSF Test/Down decisions on a single connection.
    pub fn space_changes(endpoint: &OsStr, engine: &OsStr) -> i32 {
        let pipe = match connect(endpoint, engine) {
            Ok(pipe) => pipe,
            Err(code) => return code,
        };
        let Ok(mut client) = Client::connect(pipe) else {
            return 3;
        };
        let space = Key {
            special: SpecialKey::Space as i32,
            ..Default::default()
        };
        let context = Context {
            privacy: Privacy::Private as i32,
            ..Default::default()
        };
        let mut editor = Editor(String::new());
        for expected in [true, false] {
            // As in OnTestKeyDown, a key that looks like the application's
            // is observed once, since the host may never deliver Down.
            if !client.would_consume(&space, Privacy::Private)
                && client.key(space.clone(), context.clone(), true, &mut editor)
            {
                return 4;
            }
            let consumed = client.would_consume(&space, Privacy::Private)
                && client.deliver(space.clone(), context.clone(), &mut editor);
            if consumed != expected {
                return 5;
            }
            if !consumed {
                editor.0.push(' ');
            }
        }
        if editor.0 == "\u{3000} " && client.is_connected() {
            0
        } else {
            1
        }
    }
}

fn main() {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let code = match arguments.as_slice() {
        #[cfg(windows)]
        [mode, endpoint, engine] if mode == "type" => frontend::type_word(endpoint, engine),
        #[cfg(windows)]
        [mode, endpoint, engine] if mode == "space" => frontend::space_changes(endpoint, engine),
        #[cfg(windows)]
        [mode, endpoint, engine] if mode == "manage" => frontend::manage(endpoint, engine),
        #[cfg(windows)]
        [mode, file, endpoint, engine] if mode == "manage-after" => {
            frontend::manage_after(file, endpoint, engine)
        }
        #[cfg(windows)]
        [mode, endpoint, engine, numbers @ ..] if mode == "report" => {
            frontend::report(endpoint, engine, numbers)
        }
        #[cfg(windows)]
        [mode, endpoint, engine, wanted] if mode == "look" => {
            frontend::look(endpoint, engine, wanted)
        }
        _ => USAGE,
    };
    std::process::exit(code);
}
