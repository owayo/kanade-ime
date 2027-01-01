//! Exercise the packaged engine with the native frontend's transport and ACKs.
//! Use a private profile and an unavailable worker to rule out silent fallback.
use super::{Baseline, fixtures, percentiles};
use crate::{key, special};
use anyhow::{Context as _, Result, ensure};
use kanade_ipc::{
    Context, KEY_TIMEOUT, Key, KeyReply, Privacy, SpecialKey,
    frontend::{Client, Document},
    surface,
    unix::DeadlineStream,
};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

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
    fn send(&mut self, client: &mut Client<DeadlineStream>, key: Key) -> Result<Duration> {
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
            "missing edit at check {}, held={}, connected={}",
            std::panic::Location::caller().line(),
            client.is_held(),
            client.is_connected()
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
            // A worker candidate can replace just one clause. Compare the
            // surface the user would get after selecting it, not a fragment.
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
        let path = match dataset {
            fixtures::BASE => "eval/core-baseline.json",
            fixtures::CHALLENGE => "eval/core-challenge-baseline.json",
            fixtures::UPSTREAM => "eval/core-upstream-baseline.json",
            _ => anyhow::bail!("unknown session fixture"),
        };
        let expected: Baseline = serde_json::from_slice(&std::fs::read(path)?)?;
        expected.check(&actual)?;
    }
    Ok(())
}

fn edit_and_select(client: &mut Client<DeadlineStream>) -> Result<()> {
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

fn start_engine(temp: &tempfile::TempDir, mozc: bool) -> Result<(EngineProcess, DeadlineStream)> {
    let engine = std::env::current_exe()?.with_file_name("kanade-engine");
    let worker = if mozc {
        engine.with_file_name("kanade-mozc-worker")
    } else {
        temp.path().join("missing-worker")
    };
    let start = Instant::now();
    let mut process = EngineProcess(
        Command::new(engine)
            .env("TMPDIR", temp.path())
            .env("KANADE_DATA_DIR", temp.path().join("data"))
            .env("KANADE_MOZC_WORKER", worker)
            .env("KANADE_USE_MOZC", if mozc { "1" } else { "0" })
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
    let (_replacement, stream) = start_engine(temp, false)?;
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

pub(crate) fn run(args: &[String]) -> Result<()> {
    ensure!(
        args.is_empty() || args == ["--bench"] || args == ["--bench", "--mozc"],
        "usage: core-session [--bench [--mozc]]"
    );
    let temp = tempfile::Builder::new()
        .prefix("kanade-")
        .tempdir_in("/tmp")?;
    let mozc = args.iter().any(|arg| arg == "--mozc");
    let start = Instant::now();
    let (process, stream) = start_engine(&temp, mozc)?;
    let mut client = Client::connect(stream)?;
    println!(
        "{}",
        serde_json::json!({"connected_ms":start.elapsed().as_millis(), "backend":if mozc {"mozc"} else {"rust"}})
    );
    measure(&mut client, fixtures::BASE, !args.is_empty())?;
    if args.is_empty() {
        measure(&mut client, fixtures::CHALLENGE, false)?;
        measure(&mut client, fixtures::UPSTREAM, false)?;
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
