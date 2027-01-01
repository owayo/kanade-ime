//! Exercise the packaged engine with the native frontend's transport and ACKs.
//! Its socket and its data directory are made for this run and removed after it.
use super::{Baseline, baseline_path, fixtures, percentiles};
use crate::{key, special};
use anyhow::{Context as _, Result, ensure};
use kanade_ipc::{
    Context, KEY_TIMEOUT, Key, KeyReply, Privacy, SpecialKey,
    frontend::{Client, Document, Transport},
    surface,
    unix::DeadlineStream,
};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// Short words with several spellings, always typed in this order.
const WORDS: [&str; 10] = [
    "hashi", "kami", "ame", "hana", "ishi", "yama", "sora", "mizu", "mori", "kawa",
];
/// The first selections warm the engine up. Their times are not reported.
const WARMUP: usize = 100;
const SELECTIONS: usize = 10_000;

struct EngineProcess(Child);
impl Drop for EngineProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct Field {
    reply: Option<KeyReply>,
    normal: bool,
}

impl Document for Field {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        self.reply = Some(reply.clone());
        true
    }
    fn finish_reading(&mut self, _: &str) -> bool {
        false
    }
}

impl Field {
    #[track_caller]
    fn send(&mut self, client: &mut Client<impl Transport>, key: Key) -> Result<Duration> {
        self.reply = None;
        let context = Context {
            privacy: if self.normal {
                Privacy::Normal
            } else {
                Privacy::Private
            } as i32,
            app: "com.example.Editor".into(),
            ..Default::default()
        };
        let start = Instant::now();
        let result = client.key_result(key, context, false, self);
        let elapsed = start.elapsed();
        ensure!(
            result == Some(true) && self.reply.is_some(),
            "missing edit at check {}, held={}, connected={}, elapsed_us={}",
            std::panic::Location::caller().line(),
            client.is_held(),
            client.is_connected(),
            elapsed.as_micros()
        );
        Ok(elapsed)
    }
    /// Commits a candidate of the page on display, counted from zero, with the
    /// handle that page gave it. The time runs from the request until the ACK
    /// of the document edit has been sent.
    fn choose(&mut self, client: &mut Client<impl Transport>, index: usize) -> Result<Duration> {
        let page = self.last()?.candidates.as_ref().context("missing page")?;
        ensure!(
            !page.suggestion && page.start == 0,
            "expected the first page of a conversion"
        );
        let item = page.items.get(index).context("missing candidate")?;
        let handle = item.handle.context("missing handle")?;
        let expected = item.value.clone();
        self.reply = None;
        let start = Instant::now();
        let used = client.select(handle, Privacy::Private, self);
        let elapsed = start.elapsed();
        // A choice is used up as well when its engine is lost.
        ensure!(
            used && client.is_connected() && !client.is_held(),
            "selection lost the connection"
        );
        let submitted = self.last()?;
        ensure!(
            submitted
                .commit
                .as_ref()
                .is_some_and(|c| c.value == expected)
                && submitted
                    .preedit
                    .as_ref()
                    .is_none_or(|p| p.segments.is_empty()),
            "selected candidate did not commit"
        );
        Ok(elapsed)
    }
    fn last(&self) -> Result<&KeyReply> {
        self.reply.as_ref().context("missing reply")
    }
}

fn measure(client: &mut Client<DeadlineStream>, dataset: &str, bench: bool) -> Result<()> {
    let (cases, _) = fixtures::read(dataset)?;
    ensure!(!cases.is_empty(), "empty dataset");
    let rounds = if bench {
        10000usize.div_ceil(cases.len())
    } else {
        1
    };
    let mut field = Field::default();
    let mut actual = Baseline {
        cases: cases.len(),
        fixture_sha256: fixtures::fingerprint(&cases),
        ..Default::default()
    };
    let (mut typing, mut space, mut enter) = (Vec::new(), Vec::new(), Vec::new());
    let (mut first, mut nine) = (0, 0);
    for _ in 0..rounds {
        for (i, case) in cases.iter().enumerate() {
            for ch in case.romaji.chars() {
                typing.push(
                    field
                        .send(client, key(ch))
                        .with_context(|| format!("typing row {}", i + 1))?,
                );
                ensure!(
                    field.last()?.commit.is_none(),
                    "unexpected early commit at row {}",
                    i + 1
                );
            }
            space.push(field.send(client, special(SpecialKey::Space))?);
            let converted = field.last()?;
            let preedit = converted.preedit.as_ref().context("missing preedit")?;
            let shown = surface(preedit);
            ensure!(
                !shown.is_empty() && converted.commit.is_none(),
                "conversion failed at row {}",
                i + 1
            );
            let page = converted.candidates.as_ref().context("missing page")?;
            ensure!(
                !page.suggestion && !page.items.is_empty(),
                "missing conversion choices"
            );
            if case.accepted.contains(&shown) {
                first += 1;
            } else {
                actual.missed_first.insert(i + 1);
            }
            // A candidate can replace just one clause. Compare the surface
            // the user would get after selecting it, not a fragment.
            if page.items.iter().take(9).any(|c| {
                let value: String = preedit
                    .segments
                    .iter()
                    .map(|s| {
                        if s.focused {
                            c.value.as_str()
                        } else {
                            s.value.as_str()
                        }
                    })
                    .collect();
                case.accepted.contains(&value)
            }) {
                nine += 1;
            } else {
                actual.missed_whole_nine.insert(i + 1);
            }
            enter.push(field.send(client, special(SpecialKey::Enter))?);
            let submitted = field.last()?;
            ensure!(
                submitted.commit.as_ref().is_some_and(|c| c.value == shown)
                    && submitted
                        .preedit
                        .as_ref()
                        .is_none_or(|p| p.segments.is_empty()),
                "display/commit mismatch at row {}",
                i + 1
            );
        }
    }
    println!(
        "{}",
        serde_json::json!({
            "dataset":dataset, "conversions":space.len(), "display_correct":first, "page_correct":nine,
            "typing_ns":percentiles(&mut typing), "space_ns":percentiles(&mut space),
            "enter_ns":percentiles(&mut enter)
        })
    );
    if !bench {
        Baseline::read(baseline_path(dataset))?.check(&actual)?;
    }
    Ok(())
}

/// Chooses the second candidate for ten words, then the third for the next ten.
/// Versions may rank the spellings differently, so each commit is compared with
/// the page it was chosen from.
fn measure_selection(client: &mut Client<impl Transport>) -> Result<serde_json::Value> {
    let mut field = Field::default();
    let mut select = Vec::with_capacity(SELECTIONS);
    for i in 0..WARMUP + SELECTIONS {
        let row = || format!("selection {}", i + 1);
        for ch in WORDS[i % WORDS.len()].chars() {
            field.send(client, key(ch)).with_context(row)?;
        }
        field
            .send(client, special(SpecialKey::Space))
            .with_context(row)?;
        let index = 1 + i / WORDS.len() % 2;
        let elapsed = field.choose(client, index).with_context(row)?;
        if i >= WARMUP {
            select.push(elapsed);
        }
    }
    // The engine answers another key only if it accepted the last ACK.
    field.send(client, key('a')).context("after the last ACK")?;
    Ok(serde_json::json!({
        "selections":select.len(), "select_ns":percentiles(&mut select)
    }))
}

fn continuous_composition(client: &mut Client<DeadlineStream>) -> Result<()> {
    let mut field = Field::default();
    for (ch, expected) in [
        ('s', "s"),
        ('a', "さ"),
        ('i', "さい"),
        ('k', "さいk"),
        ('i', "さいき"),
        ('d', "さいきd"),
        ('o', "さいきど"),
        ('u', "さいきどう"),
    ] {
        field.send(client, key(ch))?;
        let reply = field.last()?;
        let mark = reply.preedit.as_ref().context("missing composition")?;
        ensure!(
            reply.commit.is_none() && surface(mark) == expected,
            "interrupted composition"
        );
    }
    field.send(client, special(SpecialKey::Space))?;
    let mark = field
        .last()?
        .preedit
        .as_ref()
        .context("missing conversion")?;
    ensure!(surface(mark) == "再起動", "unexpected conversion");
    field.send(client, special(SpecialKey::Enter))?;
    let commit = field.last()?.commit.as_ref().context("missing commit")?;
    ensure!(commit.value == "再起動", "conversion changed on commit");
    Ok(())
}

fn edit_and_select(client: &mut Client<impl Transport>) -> Result<()> {
    let mut field = Field::default();
    for ch in "nihongo".chars() {
        field.send(client, key(ch))?;
    }
    field.send(client, special(SpecialKey::Left))?;
    field.send(client, special(SpecialKey::Delete))?;
    for ch in "go".chars() {
        field.send(client, key(ch))?;
    }
    field.send(client, special(SpecialKey::Space))?;
    let current = field
        .last()?
        .preedit
        .as_ref()
        .context("missing conversion")?;
    ensure!(surface(current) == "日本語", "mid-reading change failed");
    let mut resize = special(SpecialKey::Left);
    resize.modifiers = kanade_ipc::MOD_SHIFT;
    field.send(client, resize)?;
    let split = field.last()?.preedit.as_ref().context("missing split")?;
    ensure!(
        split.segments.len() > 1 && kanade_ipc::reading(split) == "にほんご",
        "split changed reading"
    );
    field.send(client, special(SpecialKey::Right))?;
    field.send(client, special(SpecialKey::Escape))?;
    field.send(client, special(SpecialKey::Escape))?;
    for ch in "hashi".chars() {
        field.send(client, key(ch))?;
    }
    field.send(client, special(SpecialKey::Space))?;
    let page = field
        .last()?
        .candidates
        .as_ref()
        .context("missing selection page")?;
    let item = page
        .items
        .iter()
        .skip(1)
        .find(|c| matches!(c.value.as_str(), "橋" | "箸" | "端"))
        .context("missing homophone")?;
    let expected = item.value.clone();
    let handle = item.handle.context("missing handle")?;
    ensure!(
        client.select(handle, Privacy::Private, &mut field),
        "selection failed"
    );
    ensure!(
        field
            .last()?
            .commit
            .as_ref()
            .is_some_and(|c| c.value == expected),
        "selected candidate did not commit"
    );
    Ok(())
}

fn prediction(client: &mut Client<DeadlineStream>) -> Result<()> {
    let mut field = Field {
        normal: true,
        ..Default::default()
    };
    for ch in "nihongo".chars() {
        field.send(client, key(ch))?;
    }
    let page = field.last()?.candidates.as_ref().context("no prediction")?;
    ensure!(page.suggestion, "expected a prediction before conversion");
    let value = page
        .items
        .first()
        .context("empty prediction")?
        .value
        .clone();
    field.send(client, special(SpecialKey::Tab))?;
    field.send(client, special(SpecialKey::Enter))?;
    ensure!(
        field
            .last()?
            .commit
            .as_ref()
            .is_some_and(|c| c.value == value),
        "prediction did not commit"
    );
    Ok(())
}

fn start_engine(temp: &tempfile::TempDir) -> Result<(EngineProcess, DeadlineStream)> {
    let engine = std::env::current_exe()?.with_file_name("kanade-engine");
    let start = Instant::now();
    let mut process = EngineProcess(
        Command::new(engine)
            .env("TMPDIR", temp.path())
            .env("KANADE_DATA_DIR", temp.path().join("data"))
            // Neither an unsigned peer nor another dictionary may stand in
            // for the packaged ones.
            .env_remove("KANADE_ALLOW_UNSIGNED")
            .env_remove("KANADE_RUST_DICTIONARY")
            .stdin(Stdio::null())
            .spawn()?,
    );
    let socket = temp.path().join("kanade-ime/engine.sock");
    loop {
        // After a crash the old socket can still exist until bind.
        match std::os::unix::net::UnixStream::connect(&socket) {
            Ok(stream) => return Ok((process, DeadlineStream::new(stream, KEY_TIMEOUT)?)),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) => {}
            Err(e) => return Err(e.into()),
        }
        ensure!(
            process.0.try_wait()?.is_none(),
            "engine exited during startup"
        );
        ensure!(
            start.elapsed() < Duration::from_secs(15),
            "engine startup timed out"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn recovery(
    temp: &tempfile::TempDir,
    mut process: EngineProcess,
    client: &mut Client<DeadlineStream>,
) -> Result<()> {
    let mut field = Field::default();
    for ch in "kana".chars() {
        field.send(client, key(ch))?;
    }
    field.send(client, special(SpecialKey::Left))?;
    process.0.kill()?;
    process.0.wait()?;
    field.reply = None;
    let context = Context {
        privacy: Privacy::Private as i32,
        app: "com.example.Editor".into(),
        ..Default::default()
    };
    // The key that discovered the loss is uncertain. It must never be replayed.
    client.key(key('u'), context, false, &mut field);
    ensure!(
        client.is_held() && field.reply.is_none(),
        "edit on disconnect"
    );
    let (_replacement, stream) = start_engine(temp)?;
    client.reattach(stream)?;
    field.send(client, key('i'))?;
    let restored = field
        .last()?
        .preedit
        .as_ref()
        .context("no restored reading")?;
    ensure!(
        surface(restored) == "かいな" && restored.cursor_utf16 == 2,
        "lost or repeated input after restart"
    );
    field.send(client, special(SpecialKey::Enter))?;
    ensure!(
        field
            .last()?
            .commit
            .as_ref()
            .is_some_and(|c| c.value == "かいな"),
        "commit after recovery failed"
    );
    Ok(())
}

/// Compare the already committed prefix plus the active mark, regardless
/// of where an engine chooses to split a long composition.
fn long_input(client: &mut Client<impl Transport>) -> Result<serde_json::Value> {
    let mut field = Field::default();
    let mut checked = 0;
    let mut mismatches = 0;
    let mut failed_lines = 0;
    let mut first_mismatch = None;
    let mut keystrokes = 0;
    // Vary the alignment of each syllable relative to the key limit.
    for padding in 0..6 {
        let mut expected = String::new();
        let mut committed = String::new();
        let before = mismatches;
        for (keys, kana) in std::iter::repeat_n(("a", "あ"), padding)
            .chain(std::iter::repeat_n(("saikai", "さいかい"), 200))
        {
            for ch in keys.chars() {
                field.send(client, key(ch))?;
                keystrokes += 1;
                if let Some(c) = &field.last()?.commit {
                    committed.push_str(&c.value);
                }
            }
            expected.push_str(kana);
            let mark = field
                .last()?
                .preedit
                .as_ref()
                .map(surface)
                .unwrap_or_default();
            checked += 1;
            if expected.strip_prefix(&committed) != Some(mark.as_str()) {
                first_mismatch.get_or_insert(keystrokes);
                mismatches += 1;
            }
        }
        field.send(client, special(SpecialKey::Enter))?;
        let reply = field.last()?;
        if let Some(c) = &reply.commit {
            committed.push_str(&c.value);
        }
        checked += 1;
        if committed != expected
            || reply
                .preedit
                .as_ref()
                .is_some_and(|p| !p.segments.is_empty())
        {
            first_mismatch.get_or_insert(keystrokes);
            mismatches += 1;
        }
        failed_lines += usize::from(mismatches != before);
    }
    Ok(serde_json::json!({
        "lines":6, "keystrokes":keystrokes, "checks":checked,
        "mismatches":mismatches,"first_mismatch_at":first_mismatch,"failed_lines":failed_lines
    }))
}

mod load;

pub(crate) fn run(args: &[String]) -> Result<()> {
    if let [flag, options @ ..] = args
        && flag == "--soak"
    {
        return load::soak(options);
    }
    if let [flag, clients, length] = args
        && flag == "--bench-load"
    {
        return load::run(clients, length);
    }
    let long = args == ["--long-input"];
    let selection = args == ["--bench-selection"];
    ensure!(
        args.is_empty() || args == ["--bench"] || selection || long,
        "usage: core-session [--long-input | --bench | --bench-selection | --bench-load 1|8|32 short|long | --soak SECONDS [1|8|32]]"
    );
    let temp = tempfile::Builder::new()
        .prefix("kanade-")
        .tempdir_in("/tmp")?;
    let start = Instant::now();
    let (process, stream) = start_engine(&temp)?;
    let mut client = Client::connect(stream)?;
    let connected_ms = start.elapsed().as_millis();
    if long {
        let report = long_input(&mut client)?;
        println!("{report}");
        ensure!(report["failed_lines"] == 0, "long input mismatch");
        return Ok(());
    }
    if selection {
        // The engine beside this client may be of another version, and does
        // not say what converts in it.
        println!("{}", serde_json::json!({"connected_ms":connected_ms}));
        println!("{}", measure_selection(&mut client)?);
        return Ok(());
    }
    println!(
        "{}",
        serde_json::json!({"connected_ms":connected_ms, "backend":"rust"})
    );
    measure(&mut client, fixtures::BASE, !args.is_empty())?;
    if args.is_empty() {
        measure(&mut client, fixtures::CHALLENGE, false)?;
        measure(&mut client, fixtures::UPSTREAM, false)?;
        continuous_composition(&mut client).context("continuous composition")?;
        edit_and_select(&mut client).context("editing and selection")?;
        let stream =
            std::os::unix::net::UnixStream::connect(temp.path().join("kanade-ime/engine.sock"))?;
        let mut normal = Client::connect(DeadlineStream::new(stream, KEY_TIMEOUT)?)?;
        prediction(&mut normal).context("prediction")?;
        drop(normal);
        recovery(&temp, process, &mut client).context("recovery")?;
        println!(r#"{{"editing":"passed","prediction":"passed","recovery":"passed"}}"#);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_converter::Dictionary;
    use kanade_engine::{Engine, rust_backend::RustBackend};
    use kanade_ipc::{Failure, Request, Response, request, response};
    use std::{cell::RefCell, io};

    const READINGS: [&str; 10] = [
        "はし", "かみ", "あめ", "はな", "いし", "やま", "そら", "みず", "もり", "かわ",
    ];

    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        /// The reply commits the first spelling in place of the chosen one.
        OtherCommit,
        /// The edit is applied, but its ACK cannot be sent.
        BrokenAck,
        /// The ACK is sent, but the engine never receives it.
        LostAck,
    }

    /// The engine itself, in this process, with three made-up spellings of
    /// each word. `fault` strikes the selection of that number.
    struct Local<'a> {
        engine: Engine<RustBackend>,
        connection: u64,
        commits: &'a RefCell<Vec<String>>,
        fault: Option<(usize, Fault)>,
    }

    impl Local<'_> {
        fn fails(&self, fault: Fault) -> bool {
            self.fault == Some((self.commits.borrow().len(), fault))
        }
    }

    impl Transport for Local<'_> {
        fn exchange(&mut self, request: &Request) -> io::Result<Response> {
            let body = match &request.body {
                Some(request::Body::Hello(hello)) => {
                    let welcome = self.engine.open(hello).unwrap();
                    self.connection = welcome.connection;
                    response::Body::Welcome(welcome)
                }
                _ => match self.engine.handle(self.connection, request.clone()) {
                    Ok(reply) => reply.unwrap().body.unwrap(),
                    Err(code) => response::Body::Failure(Failure { code: code as i32 }),
                },
            };
            let response::Body::Key(mut reply) = body else {
                return Ok(Response { body: Some(body) });
            };
            if let Some(commit) = &mut reply.commit {
                self.commits.borrow_mut().push(commit.value.clone());
                if self.fails(Fault::OtherCommit) {
                    commit.value = commit.value.replace(['乙', '丙'], "甲");
                }
            }
            Ok(Response {
                body: Some(response::Body::Key(reply)),
            })
        }
        fn notify(&mut self, request: &Request) -> io::Result<()> {
            if self.fails(Fault::BrokenAck) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if !self.fails(Fault::LostAck) {
                self.engine
                    .handle(self.connection, request.clone())
                    .unwrap();
            }
            Ok(())
        }
    }

    fn select(fault: Option<(usize, Fault)>) -> (Result<serde_json::Value>, Vec<String>) {
        let words: String = READINGS
            .iter()
            .flat_map(|r| {
                ["甲", "乙", "丙"]
                    .iter()
                    .zip([10, 20, 30])
                    .map(move |m| (r, m))
            })
            .map(|(r, (mark, cost))| format!("{r}\t1\t1\t{cost}\t{r}{mark}\n"))
            .collect();
        let dictionary = Dictionary::parse("2\n0\n0\n0\n0\n", &[&words]).unwrap();
        let commits = RefCell::default();
        let mut client = Client::connect(Local {
            engine: Engine::new(RustBackend::new(dictionary), None),
            connection: 0,
            commits: &commits,
            fault,
        })
        .unwrap();
        let report = measure_selection(&mut client);
        drop(client);
        (report, commits.into_inner())
    }

    #[test]
    fn second_and_third_choices_alternate_every_ten_words() {
        let (report, commits) = select(None);
        let report = report.unwrap();
        assert_eq!(report["selections"], 10_000);
        let times = &report["select_ns"];
        assert_eq!(times["count"], 10_000);
        let [p50, p95, p99] = ["p50", "p95", "p99"].map(|p| times[p].as_u64().unwrap());
        assert!(0 < p50 && p50 <= p95 && p95 <= p99);
        // The first hundred are made, in the same order, and not counted.
        assert_eq!(commits.len(), 10_100);
        for (i, commit) in commits.iter().enumerate() {
            let mark = ["乙", "丙"][i / 10 % 2];
            assert!(*commit == format!("{}{mark}", READINGS[i % 10]));
        }
    }

    #[test]
    fn a_wrong_commit_or_a_lost_connection_fails_without_naming_the_input() {
        for (number, fault, expected) in [
            (1, Fault::OtherCommit, "selected candidate did not commit"),
            (12, Fault::BrokenAck, "selection lost the connection"),
            (25, Fault::LostAck, "missing edit"),
            (10_100, Fault::LostAck, "missing edit"),
        ] {
            let (report, commits) = select(Some((number, fault)));
            let error = format!("{:#}", report.unwrap_err());
            assert_eq!(commits.len(), number);
            assert!(error.contains(expected), "{error}");
            assert!(error.is_ascii() && !WORDS.iter().any(|word| error.contains(word)));
        }
    }

    #[test]
    fn measurements_are_not_combined() {
        let args = ["--bench", "--bench-selection"].map(String::from);
        for args in [&args[..], &["--selection".into()]] {
            let error = run(args).unwrap_err().to_string();
            assert!(error.starts_with("usage: core-session"), "{error}");
        }
    }
}
