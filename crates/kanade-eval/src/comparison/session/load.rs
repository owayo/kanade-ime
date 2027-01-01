// SPDX-License-Identifier: MIT
//! A closed-loop load test with separate clients and one private test engine.
use super::*;
use kanade_ipc::{Request, Response, failure, response};
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::{OnceLock, mpsc};

const CASES: usize = 16;
const CONVERSIONS: usize = 10_240;

#[derive(Default)]
struct Samples {
    typing: Vec<Duration>,
    space: Vec<Duration>,
    enter: Vec<Duration>,
    first: usize,
}

fn cycle(
    client: &mut Client<impl Transport>,
    cases: &[crate::Case],
    start: usize,
    n: usize,
) -> Result<Samples> {
    let mut field = Field::default();
    let mut samples = Samples::default();
    for seq in 0..n {
        let case = &cases[(start + seq) % cases.len()];
        for ch in case.romaji.chars() {
            samples.typing.push(field.send(client, key(ch))?);
            ensure!(field.last()?.commit.is_none(), "unexpected early commit");
        }
        samples
            .space
            .push(field.send(client, special(SpecialKey::Space))?);
        let reply = field.last()?;
        let shown = surface(reply.preedit.as_ref().context("missing preedit")?);
        ensure!(
            reply.commit.is_none() && !shown.is_empty(),
            "empty conversion"
        );
        ensure!(
            reply
                .candidates
                .as_ref()
                .is_some_and(|page| !page.suggestion && !page.items.is_empty()),
            "missing choices"
        );
        samples.first += usize::from(case.accepted.contains(&shown));
        samples
            .enter
            .push(field.send(client, special(SpecialKey::Enter))?);
        let submitted = field.last()?;
        ensure!(
            submitted
                .commit
                .as_ref()
                .is_some_and(|commit| commit.value == shown)
                && submitted
                    .preedit
                    .as_ref()
                    .is_none_or(|p| p.segments.is_empty()),
            "display/commit mismatch"
        );
    }
    Ok(samples)
}

fn cases(length: &str) -> Result<Vec<crate::Case>> {
    let bounds = match length {
        "short" => 4..=9,
        "long" => 20..=40,
        _ => anyhow::bail!("expected short or long"),
    };
    #[cfg(test)]
    let base = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../eval/input-regression.jsonl"
    );
    #[cfg(not(test))]
    let base = fixtures::BASE;
    let rows: Vec<_> = fixtures::read(base)?
        .0
        .into_iter()
        .filter(|c| bounds.contains(&c.romaji.chars().count()))
        .take(CASES)
        .collect();
    ensure!(rows.len() == CASES, "not enough rows for length group");
    Ok(rows)
}

type Pool<T> = (tempfile::TempDir, EngineProcess, Vec<Client<T>>);

fn start_clients<T: Transport>(
    clients: usize,
    wrap: impl Fn(usize, DeadlineStream) -> T,
) -> Result<Pool<T>> {
    let temp = tempfile::Builder::new()
        .prefix("kanade-")
        .tempdir_in("/tmp")?;
    let (engine, stream) = start_engine(&temp)?;
    let mut connected = vec![Client::connect(wrap(0, stream))?];
    for id in 1..clients {
        let socket =
            std::os::unix::net::UnixStream::connect(temp.path().join("kanade-ime/engine.sock"))?;
        connected.push(Client::connect(wrap(
            id,
            DeadlineStream::new(socket, KEY_TIMEOUT)?,
        ))?);
    }
    Ok((temp, engine, connected))
}

fn client_count(connections: &str) -> Result<usize> {
    let clients: usize = connections.parse()?;
    ensure!(matches!(clients, 1 | 8 | 32), "expected 1, 8 or 32 clients");
    Ok(clients)
}

pub(super) fn run(connections: &str, length: &str) -> Result<()> {
    let clients = client_count(connections)?;
    let cases = cases(length)?;
    let (_temp, _engine, connected) = start_clients(clients, |_, stream| stream)?;
    let mut all = Samples::default();
    let cases = cases.as_slice();
    std::thread::scope(|scope| -> Result<()> {
        // No fixed-size barrier: if a warmup exits early or a thread fails
        // to start, dropping the channels releases all waiting clients.
        let (ready, warmups) = mpsc::channel();
        let mut workers = Vec::new();
        for (index, mut client) in connected.into_iter().enumerate() {
            let ready = ready.clone();
            workers.push(scope.spawn(move || {
                cycle(&mut client, cases, index, CASES)?;
                let (start, signal) = mpsc::channel();
                ready.send(start)?;
                drop(ready);
                signal.recv()?;
                cycle(&mut client, cases, index, CONVERSIONS / clients)
            }));
        }
        drop(ready);
        let starts: Vec<_> = warmups.into_iter().collect();
        ensure!(starts.len() == clients, "not all clients completed warmup");
        for start in starts {
            start.send(())?;
        }
        for worker in workers {
            let samples = worker
                .join()
                .map_err(|_| anyhow::anyhow!("load client failed"))??;
            all.typing.extend(samples.typing);
            all.space.extend(samples.space);
            all.enter.extend(samples.enter);
            all.first += samples.first;
        }
        Ok(())
    })?;
    ensure!(
        all.enter.len() == CONVERSIONS && all.space.len() == CONVERSIONS,
        "incomplete test"
    );
    println!(
        "{}",
        serde_json::json!({
            "clients":clients, "length":length, "cases":fixtures::fingerprint(cases),
            "conversions":CONVERSIONS, "display_correct":all.first,
            "typing_ns":percentiles(&mut all.typing), "space_ns":percentiles(&mut all.space),
            "enter_ns":percentiles(&mut all.enter)
        })
    );
    Ok(())
}

fn soak_options(args: &[String]) -> Result<(Duration, usize)> {
    let (seconds, clients) = match args {
        [seconds] => (seconds, 8),
        [seconds, clients] => (seconds, client_count(clients)?),
        _ => anyhow::bail!("expected --soak SECONDS [1|8|32]"),
    };
    let seconds: u64 = seconds.parse()?;
    ensure!(
        (1..=86_400).contains(&seconds),
        "expected 1 to 86400 seconds"
    );
    Ok((Duration::from_secs(seconds), clients))
}

// Transport errors normally leave the frontend holding the composition.
// Keep only the first failure across clients, never a payload or an OS message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fault {
    client: usize,
    phase: &'static str,
    reason: &'static str,
    elapsed: Duration,
}

struct Observed<'a, T> {
    inner: T,
    client: usize,
    first: &'a OnceLock<Fault>,
}

fn reason(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind::*;
    match kind {
        TimedOut => "timeout",
        UnexpectedEof => "eof",
        ConnectionReset => "reset",
        BrokenPipe => "broken-pipe",
        InvalidData => "invalid-data",
        WouldBlock => "would-block",
        NotConnected => "disconnected",
        _ => "io",
    }
}

impl<T> Observed<'_, T> {
    fn failed(&self, phase: &'static str, reason: &'static str, start: Instant) {
        let _ = self.first.set(Fault {
            client: self.client,
            phase,
            reason,
            elapsed: start.elapsed(),
        });
    }
}

impl<T: Transport> Transport for Observed<'_, T> {
    fn exchange(&mut self, request: &Request) -> std::io::Result<Response> {
        // Stop starting requests after a peer fails. An edit already applied
        // still needs its ACK, so notify remains independent of this check.
        if self.first.get().is_some() {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        let start = Instant::now();
        let result = self.inner.exchange(request);
        match &result {
            Err(e) => self.failed("exchange", reason(e.kind()), start),
            Ok(Response {
                body: Some(response::Body::Failure(f)),
                ..
            }) => {
                let code = match failure::Code::try_from(f.code) {
                    Ok(failure::Code::Stale) => "stale",
                    Ok(failure::Code::Unavailable) => "unavailable",
                    _ => "rejected",
                };
                self.failed("response", code, start);
            }
            Ok(_) => {}
        }
        result
    }

    fn notify(&mut self, request: &Request) -> std::io::Result<()> {
        let start = Instant::now();
        self.inner
            .notify(request)
            .inspect_err(|e| self.failed("notify", reason(e.kind()), start))
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }
}

// Snapshot just the private engine's current log before its profile disappears.
// The writer is asynchronous and folds repeats. These are saved lines, not
// event totals, and cannot be attributed to an individual client.
fn engine_log_lines(temp: &tempfile::TempDir, pid: u32) -> Option<BTreeMap<&'static str, usize>> {
    use kanade_ipc::diagnostics::Event;
    const LIMIT: u64 = 64 * 1024;
    let path =
        kanade_engine::config::log_directory(&temp.path().join("data")).join("engine-events.log");
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut log = String::new();
    let bytes = std::fs::File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_string(&mut log)
        .ok()?;
    if bytes as u64 > LIMIT {
        return None;
    }
    let mut counts = BTreeMap::from(
        [
            Event::RequestExpiredInQueue,
            Event::RequestAbandonedByConnection,
            Event::RequestRejected,
            Event::FatalEngineStalled,
            Event::RecoveredFromPanic,
        ]
        .map(|event| (event.code(), 0)),
    );
    let process = format!("pid={pid}");
    let mut seen = false;
    for line in log
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
    {
        let mut fields = line.split_ascii_whitespace();
        if fields.next().and_then(|s| s.parse::<u64>().ok()).is_none()
            || fields.next() != Some(process.as_str())
        {
            continue;
        }
        if let Some(event) = fields.next() {
            seen = true;
            if let Some(count) = counts.get_mut(event) {
                *count += 1;
            }
        }
    }
    seen.then_some(counts)
}

// Long-running check on the release engine, with a separate profile and no
// persistent learning. Bound the total lifetime and avoid a busy loop.
pub(super) fn soak(args: &[String]) -> Result<()> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let (target, count) = soak_options(args)?;
    let first = OnceLock::new();
    let (temp, mut engine, clients) = start_clients(count, |client, inner| Observed {
        inner,
        client,
        first: &first,
    })?;
    let pid = engine.0.id();
    let short = cases("short")?;
    let long = cases("long")?;
    let short = short.as_slice();
    let long = long.as_slice();
    let started = Instant::now();
    let failure = &AtomicBool::new(false);
    let completed = (0..count).map(|_| AtomicUsize::new(0)).collect::<Vec<_>>();
    let report = |state: &str| {
        let rounds: Vec<_> = completed
            .iter()
            .map(|n| n.load(Ordering::Relaxed))
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "state":state, "clients":count, "engine_pid":pid,
                "checked_rounds":rounds.iter().sum::<usize>(), "rounds_per_client":rounds,
                "elapsed_s":started.elapsed().as_secs(), "target_s":target.as_secs()
            })
        );
    };
    report("start");
    let result = std::thread::scope(|scope| -> Result<()> {
        let mut threads = Vec::new();
        for (id, mut client) in clients.into_iter().enumerate() {
            let report = &report;
            let rounds = &completed[id];
            threads.push(scope.spawn(move || -> Result<()> {
                struct Stop<'a>(Option<&'a AtomicBool>);
                impl Drop for Stop<'_> {
                    fn drop(&mut self) {
                        if let Some(failed) = self.0 {
                            failed.store(true, Ordering::Relaxed);
                        }
                    }
                }
                let mut stop = Stop(Some(failure));
                let mut next = Duration::from_secs(5);
                let mut i = id;
                while started.elapsed() < target && !failure.load(Ordering::Relaxed) {
                    cycle(&mut client, short, i, 1).context("short conversion")?;
                    cycle(&mut client, long, i, 1).context("long conversion")?;
                    edit_and_select(&mut client).context("editing and selection")?;
                    let mut field = Field::default();
                    for ch in WORDS[i % WORDS.len()].chars() {
                        field.send(&mut client, key(ch))?;
                    }
                    field.send(&mut client, special(SpecialKey::Space))?;
                    field.choose(&mut client, 1 + (i / WORDS.len()) % 2)?;
                    rounds.fetch_add(1, Ordering::Relaxed);
                    i += 1;
                    if id == 0 && started.elapsed() >= next {
                        report("checking");
                        next = started.elapsed() + Duration::from_secs(300);
                    }
                    std::thread::sleep(
                        Duration::from_secs(2).min(target.saturating_sub(started.elapsed())),
                    );
                }
                if !failure.load(Ordering::Relaxed) {
                    Field::default()
                        .send(&mut client, key('a'))
                        .context("final acknowledgement")?;
                }
                stop.0 = None;
                Ok(())
            }));
        }
        for worker in threads {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("soak client failed"))??;
        }
        Ok(())
    });
    let alive = engine.0.try_wait()?.is_none();
    if result.is_err() || !alive || first.get().is_some() {
        report("failed");
        let failure = first.get().map(|f| serde_json::json!({
            "client":f.client, "phase":f.phase, "reason":f.reason, "elapsed_us":f.elapsed.as_micros(),
        }));
        eprintln!(
            "{}",
            serde_json::json!({
                "engine_alive":alive, "first_failure":failure,
                "engine_log_lines":engine_log_lines(&temp, pid),
            })
        );
        // Join order is not failure order. Don't append another client's
        // elapsed time or the error caused by stopping that client.
        ensure!(failure.is_none(), "soak transport failed");
        result?;
        anyhow::bail!("engine exited or transport failed");
    }
    ensure!(started.elapsed() >= target, "early stop");
    ensure!(
        completed.iter().all(|n| n.load(Ordering::Relaxed) > 0),
        "not all clients completed a round"
    );
    report("passed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Broken;
    impl Transport for Broken {
        fn exchange(&mut self, _: &Request) -> std::io::Result<Response> {
            Ok(Response {
                body: Some(response::Body::Failure(kanade_ipc::Failure {
                    code: failure::Code::Unavailable as i32,
                })),
            })
        }
        fn notify(&mut self, _: &Request) -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "discard this detail",
            ))
        }
        fn is_open(&mut self) -> bool {
            false
        }
    }

    #[test]
    fn engine_evidence_counts_only_complete_lines_from_the_test_process() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("data/logs");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("engine-events.log");
        assert!(engine_log_lines(&temp, 12).is_none());
        std::fs::write(
            &path,
            concat!(
                "1 pid=123 request-rejected\n",
                "\nbad pid=12 request-rejected\n",
                "2 pid=12 request-expired-in-queue repeated=19\n",
                "3 pid=12 request-expired-in-queue\n",
                "4 pid=12 request-rejected private-detail\n",
                "5 pid=12 private-event request-abandoned-by-connection\n",
                "6 pid=12 request-abandoned-by-connection",
            ),
        )
        .unwrap();
        let counts = engine_log_lines(&temp, 12).unwrap();
        assert_eq!(counts["request-expired-in-queue"], 2);
        assert_eq!(counts["request-rejected"], 1);
        assert_eq!(counts["request-abandoned-by-connection"], 0);
        assert!(!serde_json::to_string(&counts).unwrap().contains("private"));
        assert!(engine_log_lines(&temp, 1).is_none());
        std::fs::write(&path, "1 pid=12 rust-core-started\n").unwrap();
        assert!(
            engine_log_lines(&temp, 12)
                .unwrap()
                .values()
                .all(|&n| n == 0)
        );
        std::fs::write(&path, [0xff]).unwrap();
        assert!(engine_log_lines(&temp, 12).is_none());
        std::fs::write(
            &path,
            format!("1 pid=12 request-rejected\n{}", " ".repeat(65_536)),
        )
        .unwrap();
        assert!(engine_log_lines(&temp, 12).is_none());
    }

    #[test]
    fn the_first_failure_survives_other_clients_and_omits_error_text() {
        let first = OnceLock::new();
        let mut stream = Observed {
            inner: Broken,
            client: 4,
            first: &first,
        };
        assert!(!stream.is_open());
        let request = Request::default();
        assert!(stream.notify(&request).is_err());
        stream.client = 6;
        assert_eq!(
            stream.exchange(&request).unwrap_err().kind(),
            std::io::ErrorKind::ConnectionAborted
        );
        let f = first.get().unwrap();
        assert_eq!((f.client, f.phase, f.reason), (4, "notify", "broken-pipe"));
        assert!(!format!("{f:?}").contains("discard this detail"));

        let first = OnceLock::new();
        let mut stream = Observed {
            inner: Broken,
            client: 7,
            first: &first,
        };
        let reply = stream.exchange(&request).unwrap();
        assert!(matches!(reply.body, Some(response::Body::Failure(_))));
        assert_eq!(
            stream.notify(&request).unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        let f = first.get().unwrap();
        assert_eq!(
            (f.client, f.phase, f.reason),
            (7, "response", "unavailable")
        );
    }

    #[test]
    fn soak_defaults_to_eight_and_checks_bounds_before_starting_an_engine() {
        let options =
            |args: &[&str]| soak_options(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(options(&["1"]).unwrap(), (Duration::from_secs(1), 8));
        for clients in [1, 8, 32] {
            assert_eq!(
                options(&["86400", &clients.to_string()]).unwrap(),
                (Duration::from_secs(86400), clients)
            );
        }
        for args in ["", "0", "86401", "bad", "1 0", "1 2", "1 33", "1 8 32"] {
            assert!(options(&args.split_whitespace().collect::<Vec<_>>()).is_err());
        }
    }

    #[test]
    fn groups_are_disjoint_and_balanced_at_all_loads() {
        let short = cases("short").unwrap();
        let long = cases("long").unwrap();
        assert!(cases("invalid").is_err());
        assert_eq!(short.len(), CASES);
        assert_eq!(long.len(), CASES);
        assert!(
            short
                .iter()
                .all(|s| long.iter().all(|l| s.romaji != l.romaji))
        );
        for n in [1, 8, 32] {
            assert_eq!(CONVERSIONS % (n * CASES), 0);
        }
    }
}
