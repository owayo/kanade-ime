//! Offline export of the clauses and candidates the engine's converter returns.
//!
//! Requests and responses are JSON Lines. A response is the only place where
//! supplied text may appear; diagnostics name a row and a fixed reason.
use crate::{key, romaji, special};
use anyhow::{Context, Result, bail};
use kanade_converter::Dictionary;
use kanade_engine::rust_backend::RustBackend;
use kanade_ipc::{MAX_CONTEXT, Preedit, Privacy, SpecialKey};
use kanade_session::{ConversionEngine, FocusCandidate, SessionId, Snapshot};
use serde::Serialize;
use std::{
    collections::HashSet,
    io::{BufRead, Write},
    time::{Duration, Instant},
};

const SCHEMA: &str = "kanade-candidates/v2";
const MAX_REQUEST: usize = 64 * 1024;
const USAGE: &str = "usage: kanade-eval candidates [--limit N] [--max-reading N] [--deadline-ms N]";

/// The clauses of one conversion and its whole surface.
type Conversion = (Vec<Segment>, String);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// Candidates kept for each clause.
    limit: usize,
    /// Longest accepted reading, in characters.
    max_reading: usize,
    /// How long one row may take. The converter runs in this process and
    /// looks at the time before each step, not during one: a row that has
    /// used its time fails at its next step, and the next row starts with a
    /// full allowance.
    deadline_ms: usize,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            limit: 50,
            max_reading: 64,
            deadline_ms: 10_000,
        }
    }
}
impl Options {
    pub fn parse(arguments: &[String]) -> Result<Self> {
        let mut options = Self::default();
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            let (name, inline) = match argument.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (argument.as_str(), None),
            };
            let setting = match name {
                "--limit" => &mut options.limit,
                "--max-reading" => &mut options.max_reading,
                "--deadline-ms" => &mut options.deadline_ms,
                _ => bail!(USAGE),
            };
            let value = match inline {
                Some(value) => value,
                None => arguments.next().context(USAGE)?,
            };
            *setting = match value.parse() {
                Ok(number) if number > 0 => number,
                _ => bail!("{name} takes a positive integer"),
            };
        }
        Ok(options)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Fault {
    BadRequest,
    UnsupportedReading,
    ReadingMismatch,
    EarlyCommit,
    NoConversion,
    Focus,
    Engine,
}

/// A row either fails by its own content or because the engine failed.
enum Failure {
    Row(Fault),
    Engine(kanade_session::Error),
}
impl From<Fault> for Failure {
    fn from(fault: Fault) -> Self {
        Self::Row(fault)
    }
}
impl From<kanade_session::Error> for Failure {
    fn from(error: kanade_session::Error) -> Self {
        Self::Engine(error)
    }
}

#[derive(Serialize)]
struct Header {
    schema: &'static str,
    engine: &'static str,
    dictionary: Vocabulary,
    kanade_commit: Option<&'static str>,
    limit: usize,
    privacy: &'static str,
}
/// What the header says of the dictionary the converter read.
#[derive(Clone, Copy, Serialize)]
struct Vocabulary {
    entries: usize,
}

#[derive(Debug, PartialEq, Serialize)]
struct Candidate {
    value: String,
    transliteration: bool,
}
#[derive(Debug, PartialEq, Serialize)]
struct Segment {
    reading: String,
    candidates: Vec<Candidate>,
    total: usize,
}
#[derive(Debug, PartialEq, Serialize)]
#[serde(untagged)]
enum Response {
    Converted {
        id: String,
        ok: bool,
        reading: String,
        segments: Vec<Segment>,
        top1: String,
    },
    Failed {
        id: Option<String>,
        ok: bool,
        error: Fault,
    },
}
impl Response {
    fn failed(id: Option<String>, error: Fault) -> Self {
        Self::Failed {
            id,
            ok: false,
            error,
        }
    }
}

struct Request {
    id: String,
    reading: String,
    preceding: String,
}
/// A rejected line still reports its identifier when that much is readable.
fn parse(line: &[u8]) -> Result<Request, Option<String>> {
    let Ok(serde_json::Value::Object(mut fields)) = serde_json::from_slice(line) else {
        return Err(None);
    };
    let Some(serde_json::Value::String(id)) = fields.remove("id") else {
        return Err(None);
    };
    let reading = fields.remove("reading");
    // The engine refuses a longer context, so the converter never receives one.
    let preceding = match fields.remove("preceding") {
        None => Some(String::new()),
        Some(serde_json::Value::String(text)) if text.len() <= MAX_CONTEXT => Some(text),
        Some(_) => None,
    };
    match (reading, preceding) {
        // An unknown field is more likely a misspelt one than extra data.
        (Some(serde_json::Value::String(reading)), Some(preceding)) if fields.is_empty() => {
            Ok(Request {
                id,
                reading,
                preceding,
            })
        }
        _ => Err(Some(id)),
    }
}

/// The order the engine displays: converter order, first of each surface only.
fn displayed(candidates: &[FocusCandidate], limit: usize) -> (Vec<Candidate>, usize) {
    let mut surfaces = HashSet::new();
    let mut shown = Vec::new();
    for candidate in candidates {
        if surfaces.insert(candidate.value.as_str()) && shown.len() < limit {
            shown.push(Candidate {
                value: candidate.value.clone(),
                transliteration: candidate.transliteration,
            });
        }
    }
    (shown, surfaces.len())
}

/// The focus is on `index` and every clause is still as first divided.
fn focused_on(snapshot: &Snapshot, divided: &Preedit, index: usize) -> bool {
    snapshot.consumed
        && snapshot.commit.is_none()
        && snapshot.converting
        && snapshot.focused_segment == index
        && snapshot.preedit.segments.len() == divided.segments.len()
        && snapshot
            .preedit
            .segments
            .iter()
            .zip(&divided.segments)
            .all(|(now, first)| now.reading == first.reading && now.value == first.value)
}

/// Type the reading and convert once. The engine shows a new conversion as a
/// single segment. The first move of the focus divides it into clauses
/// without changing what is displayed and lands on the second clause; each
/// further move lists one more clause, and the last one returns to the first.
/// Moving the focus selects nothing, so the first conversion stays.
fn walk(
    engine: &mut impl ConversionEngine,
    session: SessionId,
    reading: &str,
    keys: &str,
    preceding: &str,
    limit: usize,
) -> Result<Conversion, Failure> {
    let mut typed = Snapshot::default();
    for c in keys.chars() {
        typed = engine.key(session, &key(c), preceding)?;
        if typed.commit.is_some() || !typed.consumed {
            return Err(Fault::EarlyCommit.into());
        }
    }
    if kanade_ipc::reading(&typed.preedit) != reading {
        return Err(Fault::ReadingMismatch.into());
    }
    let converted = engine.key(session, &special(SpecialKey::Space), preceding)?;
    if converted.commit.is_some() || !converted.consumed {
        return Err(Fault::EarlyCommit.into());
    }
    if !converted.converting {
        return Err(Fault::NoConversion.into());
    }
    if kanade_ipc::reading(&converted.preedit) != reading {
        return Err(Fault::ReadingMismatch.into());
    }
    let top1 = kanade_ipc::surface(&converted.preedit);
    let mut moved = engine.key(session, &special(SpecialKey::Right), preceding)?;
    let divided = moved.preedit.clone();
    // Clause readings are returned to the caller as parts of the request.
    if kanade_ipc::reading(&divided) != reading {
        return Err(Fault::ReadingMismatch.into());
    }
    let count = divided.segments.len();
    if count == 0 || kanade_ipc::surface(&divided) != top1 {
        return Err(Fault::Focus.into());
    }
    let mut segments: Vec<Option<Segment>> = divided.segments.iter().map(|_| None).collect();
    for step in 1..=count {
        if step > 1 {
            moved = engine.key(session, &special(SpecialKey::Right), preceding)?;
        }
        let index = step % count;
        let clause = &divided.segments[index];
        if !focused_on(&moved, &divided, index) {
            return Err(Fault::Focus.into());
        }
        let (candidates, total) = displayed(&moved.candidates, limit);
        if candidates.first().map(|top| top.value.as_str()) != Some(clause.value.as_str()) {
            return Err(Fault::Focus.into());
        }
        segments[index] = Some(Segment {
            reading: clause.reading.clone(),
            candidates,
            total,
        });
    }
    let segments: Option<Vec<_>> = segments.into_iter().collect();
    Ok((segments.ok_or(Fault::Focus)?, top1))
}

/// One request in its own session, which is ended whatever the walk found.
/// The engine stays in this process for the next row, so a session is ended
/// after a failure too, and that is not counted in the row's time.
fn in_session(
    engine: &mut impl ConversionEngine,
    reading: &str,
    keys: &str,
    preceding: &str,
    limit: usize,
    allowed: Duration,
) -> Result<Conversion, Failure> {
    let session = engine.create_session()?;
    engine.set_deadline(Instant::now().checked_add(allowed));
    let walked = walk(engine, session, reading, keys, preceding, limit);
    engine.set_deadline(None);
    let reset = engine.reset(session);
    let ended = reset.and(engine.delete_session(session));
    match walked {
        Err(Failure::Engine(error)) => Err(Failure::Engine(error)),
        // Ending the session is part of the request: nothing is reported
        // from an engine that could not be left clean.
        walked => ended.map_err(Failure::Engine).and(walked),
    }
}

/// The converter every engine runs, on the dictionary every engine reads, and
/// what the header says of that dictionary. It has no profile and learns
/// nothing, so a row cannot leave anything for the next one.
fn open() -> Result<(RustBackend, Vocabulary)> {
    let dictionary = Dictionary::open_default()?;
    let vocabulary = Vocabulary {
        entries: dictionary.len(),
    };
    let mut engine = RustBackend::new(dictionary);
    engine.set_privacy(Privacy::Private)?;
    Ok((engine, vocabulary))
}

struct Exporter<'a, E> {
    engine: &'a mut E,
    dictionary: Vocabulary,
    options: Options,
}
impl<E: ConversionEngine> Exporter<'_, E> {
    fn header(&self) -> Header {
        Header {
            schema: SCHEMA,
            engine: "rust",
            dictionary: self.dictionary,
            kanade_commit: option_env!("KANADE_COMMIT").filter(|commit| !commit.is_empty()),
            limit: self.options.limit,
            privacy: "private",
        }
    }
    fn convert(
        &mut self,
        row: u64,
        reading: &str,
        keys: &str,
        preceding: &str,
    ) -> Result<Conversion, Fault> {
        let allowed = Duration::from_millis(self.options.deadline_ms as u64);
        let limit = self.options.limit;
        match in_session(self.engine, reading, keys, preceding, limit, allowed) {
            Ok(conversion) => Ok(conversion),
            Err(Failure::Row(fault)) => Err(fault),
            Err(Failure::Engine(error)) => {
                // Best effort: a closed standard error must not cost a row.
                let _ = writeln!(
                    std::io::stderr(),
                    "kanade-eval candidates: row {row}: {error}"
                );
                Err(Fault::Engine)
            }
        }
    }
    fn respond(&mut self, row: u64, line: &[u8]) -> Response {
        let request = match parse(line) {
            Ok(request) => request,
            Err(id) => return Response::failed(id, Fault::BadRequest),
        };
        let reading = romaji::hiragana(&request.reading);
        let keys = (1..=self.options.max_reading)
            .contains(&reading.chars().count())
            .then(|| romaji::keys(&reading))
            .flatten();
        let converted = match keys {
            Some(keys) => self.convert(row, &reading, &keys, &request.preceding),
            None => Err(Fault::UnsupportedReading),
        };
        match converted {
            Ok((segments, top1)) => Response::Converted {
                id: request.id,
                ok: true,
                reading,
                segments,
                top1,
            },
            Err(fault) => Response::failed(Some(request.id), fault),
        }
    }
}

fn emit(output: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    output.write_all(&line)?;
    // A caller may wait for each response before sending the next request.
    output.flush()?;
    Ok(())
}

/// Answer every input line, in order, with exactly one output line. Only a
/// failure to read the requests or to write a response ends the run early.
fn serve<E: ConversionEngine>(
    exporter: &mut Exporter<'_, E>,
    mut input: impl BufRead,
    mut output: impl Write,
) -> Result<()> {
    emit(&mut output, &exporter.header())?;
    let mut line = Vec::new();
    let mut row = 0;
    loop {
        line.clear();
        if std::io::Read::take(&mut input, (MAX_REQUEST + 1) as u64).read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        row += 1;
        if line.len() > MAX_REQUEST {
            // Drain this row without growing the buffer, then resume at the next.
            if !line.ends_with(b"\n") {
                loop {
                    let bytes = input.fill_buf()?;
                    if bytes.is_empty() {
                        break;
                    }
                    let end = bytes.iter().position(|byte| *byte == b'\n');
                    let count = end.map_or(bytes.len(), |index| index + 1);
                    input.consume(count);
                    if end.is_some() {
                        break;
                    }
                }
            }
            emit(&mut output, &Response::failed(None, Fault::BadRequest))?;
            continue;
        }
        emit(&mut output, &exporter.respond(row, &line))?;
    }
}

pub fn run(options: Options, input: impl BufRead, output: impl Write) -> Result<()> {
    // The header names the dictionary, so nothing is written before it is read.
    let (mut engine, dictionary) = open().context("the default dictionary could not be opened")?;
    let mut exporter = Exporter {
        engine: &mut engine,
        dictionary,
        options,
    };
    serve(&mut exporter, input, output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

    fn request(id: &str, reading: &str, preceding: &str) -> String {
        json!({"id": id, "reading": reading, "preceding": preceding}).to_string()
    }
    fn options(arguments: &[&str]) -> Result<Options> {
        let arguments: Vec<_> = arguments.iter().map(|a| (*a).to_owned()).collect();
        Options::parse(&arguments)
    }
    /// The header followed by one parsed response per output line.
    fn lines(output: &[u8]) -> (Value, Vec<Value>) {
        let mut lines = std::str::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap());
        (lines.next().unwrap(), lines.collect())
    }
    /// Opening the dictionary is most of a run, so the tests that need the
    /// real converter take turns with one. Every request ends its session.
    fn converter() -> MutexGuard<'static, (RustBackend, Vocabulary)> {
        static SHARED: OnceLock<Mutex<(RustBackend, Vocabulary)>> = OnceLock::new();
        SHARED
            .get_or_init(|| Mutex::new(open().unwrap()))
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
    fn export(arguments: &[&str], input: impl AsRef<[u8]>) -> (Value, Vec<Value>) {
        let mut shared = converter();
        let (engine, dictionary) = &mut *shared;
        let mut exporter = Exporter {
            engine,
            dictionary: *dictionary,
            options: options(arguments).unwrap(),
        };
        let mut output = Vec::new();
        serve(&mut exporter, input.as_ref(), &mut output).unwrap();
        lines(&output)
    }
    fn values(segment: &Value) -> Vec<&str> {
        segment["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|candidate| candidate["value"].as_str().unwrap())
            .collect()
    }

    fn candidate(value: &str, transliteration: bool) -> FocusCandidate {
        FocusCandidate {
            value: value.to_owned(),
            reading: String::new(),
            annotation: String::new(),
            transliteration,
            history_deletable: false,
        }
    }
    fn part(reading: &str, value: &str, focused: bool) -> kanade_ipc::Segment {
        kanade_ipc::Segment {
            reading: reading.to_owned(),
            value: value.to_owned(),
            focused,
            value_utf16: kanade_ipc::utf16_len(value),
        }
    }
    fn composing(text: &str) -> Snapshot {
        Snapshot {
            consumed: true,
            preedit: Preedit {
                segments: vec![part(text, text, false)],
                ..Default::default()
            },
            ..Default::default()
        }
    }
    /// A conversion with the focus on one segment and that segment's candidates.
    fn converting(parts: &[(&str, &str)], focused: usize, candidates: &[&str]) -> Snapshot {
        Snapshot {
            consumed: true,
            converting: true,
            focused_segment: focused,
            preedit: Preedit {
                segments: parts
                    .iter()
                    .enumerate()
                    .map(|(index, (reading, value))| part(reading, value, index == focused))
                    .collect(),
                ..Default::default()
            },
            candidates: candidates
                .iter()
                .map(|value| candidate(value, false))
                .collect(),
            ..Default::default()
        }
    }
    /// Replays prepared replies, one for each key, and records what was sent.
    #[derive(Default)]
    struct Scripted {
        replies: std::collections::VecDeque<kanade_session::Result<Snapshot>>,
        sent: Vec<(kanade_ipc::Key, String)>,
        /// Session calls and changes of the time limit in order; keys are in `sent`.
        calls: Vec<&'static str>,
        /// A session call that fails.
        broken: Option<&'static str>,
    }
    impl Scripted {
        fn call(&mut self, name: &'static str) -> kanade_session::Result<()> {
            self.calls.push(name);
            if self.broken == Some(name) {
                return Err(kanade_session::Error::Protocol);
            }
            Ok(())
        }
    }
    impl ConversionEngine for Scripted {
        fn add_history(&mut self, _: &str, _: &str) -> kanade_session::Result<()> {
            Ok(())
        }
        fn create_session(&mut self) -> kanade_session::Result<SessionId> {
            self.call("create")?;
            Ok(SessionId::scripted(1))
        }
        fn delete_session(&mut self, _: SessionId) -> kanade_session::Result<()> {
            self.call("delete")
        }
        fn set_privacy(&mut self, _: Privacy) -> kanade_session::Result<()> {
            Ok(())
        }
        fn set_deadline(&mut self, deadline: Option<Instant>) {
            self.calls.push(if deadline.is_some() {
                "limit"
            } else {
                "no limit"
            });
        }
        fn key(
            &mut self,
            _: SessionId,
            key: &kanade_ipc::Key,
            preceding: &str,
        ) -> kanade_session::Result<Snapshot> {
            self.sent.push((key.clone(), preceding.to_owned()));
            self.replies
                .pop_front()
                .unwrap_or(Err(kanade_session::Error::Protocol))
        }
        fn select(&mut self, _: SessionId, _: &str) -> kanade_session::Result<Snapshot> {
            Err(kanade_session::Error::StaleCandidate)
        }
        fn delete_candidate_history(
            &mut self,
            _: SessionId,
            _: &str,
        ) -> kanade_session::Result<Snapshot> {
            Err(kanade_session::Error::StaleCandidate)
        }
        fn submit(&mut self, _: SessionId) -> kanade_session::Result<Snapshot> {
            Err(kanade_session::Error::Protocol)
        }
        fn reset(&mut self, _: SessionId) -> kanade_session::Result<()> {
            self.call("reset")
        }
        fn undo_learning(&mut self, _: SessionId) -> kanade_session::Result<()> {
            Ok(())
        }
        fn sync(&mut self) -> kanade_session::Result<()> {
            Ok(())
        }
    }
    const WHOLE: [(&str, &str); 1] = [("かき", "蚊木")];
    const PARTS: [(&str, &str); 2] = [("か", "蚊"), ("き", "木")];
    /// The replies of an engine that converts "かき" and divides it in two.
    fn script() -> Vec<kanade_session::Result<Snapshot>> {
        vec![
            Ok(composing("k")),
            Ok(composing("か")),
            Ok(composing("かk")),
            Ok(composing("かき")),
            Ok(converting(&WHOLE, 0, &["蚊木", "柿", "かき"])),
            Ok(converting(&PARTS, 1, &["木", "気", "機"])),
            Ok(converting(&PARTS, 0, &["蚊", "か", "蚊", "課"])),
        ]
    }
    /// `None` stands for an engine failure, which has no fixed word of its own.
    fn reason(failure: Failure) -> Option<Fault> {
        match failure {
            Failure::Row(fault) => Some(fault),
            Failure::Engine(_) => None,
        }
    }
    fn walked(
        replies: Vec<kanade_session::Result<Snapshot>>,
        reading: &str,
    ) -> (Result<Conversion, Option<Fault>>, Scripted) {
        let mut engine = Scripted {
            replies: replies.into(),
            ..Default::default()
        };
        let keys = romaji::keys(reading).unwrap();
        let walked = walk(&mut engine, SessionId::scripted(1), reading, &keys, "前", 2);
        (walked.map_err(reason), engine)
    }
    /// The outcome of one request and the calls it made besides its keys.
    fn session(
        replies: Vec<kanade_session::Result<Snapshot>>,
        broken: Option<&'static str>,
    ) -> (Result<(), Option<Fault>>, Vec<&'static str>) {
        let mut engine = Scripted {
            replies: replies.into(),
            broken,
            ..Default::default()
        };
        let allowed = Duration::from_secs(10);
        let outcome = in_session(&mut engine, "かき", "kaki", "前", 2, allowed);
        (outcome.map(drop).map_err(reason), engine.calls)
    }
    fn fault(position: usize, reply: kanade_session::Result<Snapshot>) -> Option<Fault> {
        let mut replies = script();
        replies[position] = reply;
        walked(replies, "かき").0.unwrap_err()
    }
    fn shown(values: &[&str]) -> Vec<Candidate> {
        values
            .iter()
            .map(|value| Candidate {
                value: (*value).to_owned(),
                transliteration: false,
            })
            .collect()
    }

    #[test]
    fn oversized_rows_are_bounded_and_do_not_consume_the_next_request() {
        let mut engine = Scripted::default();
        let mut exporter = Exporter {
            engine: &mut engine,
            dictionary: Vocabulary { entries: 1 },
            options: Options::default(),
        };
        let input = format!(
            "{}\n{}\n{}",
            "x".repeat(MAX_REQUEST * 5),
            request("next", "漢字", ""),
            "x".repeat(MAX_REQUEST + 1)
        );
        let mut output = vec![];
        serve(&mut exporter, input.as_bytes(), &mut output).unwrap();
        let (_, rows) = lines(&output);
        assert_eq!(
            rows,
            vec![
                json!({"id":null,"ok":false,"error":"bad_request"}),
                json!({"id":"next","ok":false,"error":"unsupported_reading"}),
                json!({"id":null,"ok":false,"error":"bad_request"})
            ]
        );
        // None of these rows reached the converter.
        assert!(engine.calls.is_empty() && engine.sent.is_empty());
    }
    #[test]
    fn requests_are_validated_before_any_conversion() {
        let parsed = parse(request("a", "かな", "前").as_bytes()).unwrap();
        assert_eq!(
            (parsed.id, parsed.reading, parsed.preceding),
            ("a".to_owned(), "かな".to_owned(), "前".to_owned())
        );
        // A missing context is an empty one; line endings are not content.
        let parsed = parse(b"{\"id\":\"\",\"reading\":\"\"}\r\n").unwrap();
        assert_eq!(
            (parsed.id, parsed.preceding),
            (String::new(), String::new())
        );
        // The context is bounded in bytes, like the engine's.
        let context = "a".repeat(MAX_CONTEXT);
        assert!(parse(request("a", "かな", &context).as_bytes()).is_ok());

        for line in [
            &b""[..],
            b"\n",
            b"not json",
            b"[1,2]",
            b"\"text\"",
            br#"{"reading":"a"}"#,
            br#"{"id":1,"reading":"a"}"#,
            br#"{"id":null,"reading":"a"}"#,
            b"{\"id\":\"a\",\"reading\":\"\xff\"}",
            br#"{"id":"a","reading":"a"} {"id":"b","reading":"b"}"#,
        ] {
            assert_eq!(parse(line).err(), Some(None));
        }
        let long = request("a", "かな", &format!("{context}a"));
        let wide = request("a", "かな", &"あ".repeat(MAX_CONTEXT / 3 + 1));
        for line in [
            r#"{"id":"a"}"#,
            r#"{"id":"a","reading":1}"#,
            r#"{"id":"a","reading":null,"preceding":""}"#,
            r#"{"id":"a","reading":"a","preceding":null}"#,
            r#"{"id":"a","reading":"a","preceding":["x"]}"#,
            r#"{"id":"a","reading":"a","preceeding":"x"}"#,
            long.as_str(),
            wide.as_str(),
        ] {
            assert_eq!(parse(line.as_bytes()).err(), Some(Some("a".to_owned())));
        }
    }

    #[test]
    fn options_have_defaults_and_reject_anything_else() {
        let parsed = |arguments: &[&str]| {
            let options = options(arguments).unwrap();
            (options.limit, options.max_reading, options.deadline_ms)
        };
        assert_eq!(parsed(&[]), (50, 64, 10_000));
        assert_eq!(parsed(&["--limit", "12"]), (12, 64, 10_000));
        assert_eq!(parsed(&["--limit=7"]), (7, 64, 10_000));
        assert_eq!(parsed(&["--max-reading", "200"]), (50, 200, 10_000));
        assert_eq!(parsed(&["--deadline-ms", "30000"]), (50, 64, 30_000));
        assert_eq!(
            parsed(&["--max-reading=1", "--deadline-ms=5", "--limit", "3"]),
            (3, 1, 5)
        );
        assert_eq!(parsed(&["--limit", "3", "--limit", "4"]), (4, 64, 10_000));
        for rejected in [
            // The converter offers no suggestions in a private field, so
            // there is nothing for a request for them to change.
            &["--suggest"][..],
            &["--deadline-ms"],
            &["--deadline-ms", "0"],
            &["--deadline-ms", "1.5"],
            &["--limit"],
            &["--limit", "0"],
            &["--limit", "-1"],
            &["--limit", "many"],
            &["--limit="],
            &["--limit", "3", "4"],
            &["--max-reading"],
            &["--max-reading", "0"],
            &["--max-reading=64", "--limit"],
            &["12"],
            &["--other", "12"],
        ] {
            assert!(options(rejected).is_err());
        }
    }

    #[test]
    fn walk_divides_the_sentence_and_reads_each_clause() {
        let (walked, engine) = walked(script(), "かき");
        assert_eq!(
            walked,
            Ok((
                vec![
                    Segment {
                        reading: "か".into(),
                        candidates: shown(&["蚊", "か"]),
                        total: 3,
                    },
                    Segment {
                        reading: "き".into(),
                        candidates: shown(&["木", "気"]),
                        total: 3,
                    },
                ],
                "蚊木".to_owned()
            ))
        );
        // Every key carries the context. The first move lands on the second
        // clause and the last one returns to the first; nothing follows it.
        let sent: Vec<_> = engine
            .sent
            .iter()
            .map(|(key, preceding)| (key.text.as_str(), key.special, preceding.as_str()))
            .collect();
        let none = SpecialKey::None as i32;
        assert_eq!(
            sent,
            [
                ("k", none, "前"),
                ("a", none, "前"),
                ("k", none, "前"),
                ("i", none, "前"),
                ("", SpecialKey::Space as i32, "前"),
                ("", SpecialKey::Right as i32, "前"),
                ("", SpecialKey::Right as i32, "前"),
            ]
        );
    }

    #[test]
    fn a_sentence_that_stays_whole_is_one_clause() {
        let single = [("か", "蚊")];
        let replies = vec![
            Ok(composing("k")),
            Ok(composing("か")),
            Ok(converting(&single, 0, &["蚊", "課", "か"])),
            Ok(converting(&single, 0, &["蚊", "課", "か"])),
        ];
        let (walked, engine) = walked(replies, "か");
        assert_eq!(
            walked,
            Ok((
                vec![Segment {
                    reading: "か".into(),
                    candidates: shown(&["蚊", "課"]),
                    total: 3,
                }],
                "蚊".to_owned()
            ))
        );
        assert_eq!(engine.sent.len(), 4);
    }

    #[test]
    fn walk_names_what_went_wrong() {
        let committed = |mut snapshot: Snapshot| {
            snapshot.commit = Some(kanade_ipc::Commit::default());
            Ok(snapshot)
        };
        let passed_through = |mut snapshot: Snapshot| {
            snapshot.consumed = false;
            Ok(snapshot)
        };
        let whole = || converting(&WHOLE, 0, &["蚊木"]);
        let early = Some(Fault::EarlyCommit);
        assert_eq!(fault(1, committed(composing("か"))), early);
        assert_eq!(fault(2, passed_through(composing("かk"))), early);
        assert_eq!(fault(4, committed(whole())), early);
        assert_eq!(fault(4, passed_through(whole())), early);

        let mismatch = Some(Fault::ReadingMismatch);
        assert_eq!(fault(3, Ok(composing("かk"))), mismatch);
        assert_eq!(fault(3, Ok(composing("かぎ"))), mismatch);
        let other = [("かぎ", "蚊木")];
        assert_eq!(fault(4, Ok(converting(&other, 0, &["蚊木"]))), mismatch);
        // The clauses no longer add up to the reading that was asked for.
        let parts = [("か", "蚊"), ("ぎ", "木")];
        assert_eq!(fault(5, Ok(converting(&parts, 1, &["木"]))), mismatch);
        assert_eq!(fault(5, Ok(Snapshot::default())), mismatch);

        assert_eq!(fault(4, Ok(composing("かき"))), Some(Fault::NoConversion));

        let focus = Some(Fault::Focus);
        // Dividing changed what was displayed.
        let changed = [("か", "課"), ("き", "木")];
        assert_eq!(fault(5, Ok(converting(&changed, 1, &["木"]))), focus);
        assert_eq!(fault(5, Ok(composing("かき"))), focus);
        // The first move is not on the second clause, or its list is not its own.
        assert_eq!(fault(5, Ok(converting(&PARTS, 0, &["蚊"]))), focus);
        assert_eq!(fault(5, Ok(converting(&PARTS, 1, &["気", "木"]))), focus);
        assert_eq!(fault(5, Ok(converting(&PARTS, 1, &[]))), focus);
        assert_eq!(fault(5, committed(converting(&PARTS, 1, &["木"]))), focus);
        assert_eq!(
            fault(5, passed_through(converting(&PARTS, 1, &["木"]))),
            focus
        );
        // The focus did not return to the first clause, or moving it changed
        // the conversion.
        assert_eq!(fault(6, Ok(converting(&PARTS, 1, &["木"]))), focus);
        assert_eq!(fault(6, Ok(converting(&changed, 0, &["課"]))), focus);
        assert_eq!(fault(6, Ok(converting(&WHOLE, 0, &["蚊木"]))), focus);
        assert_eq!(fault(6, Ok(composing("かき"))), focus);
        assert_eq!(fault(6, committed(converting(&PARTS, 0, &["蚊"]))), focus);
        assert_eq!(fault(6, Ok(converting(&PARTS, 0, &["か", "蚊"]))), focus);

        // An engine failure is not a property of the row.
        for position in 0..script().len() {
            assert_eq!(fault(position, Err(kanade_session::Error::Timeout)), None);
        }
        let mut short = script();
        short.pop();
        assert_eq!(walked(short, "かき").0, Err(None));
    }

    #[test]
    fn a_session_is_ended_whatever_the_row_found() {
        // The time limit covers the walk and is lifted before the session ends.
        let ended = vec!["create", "limit", "no limit", "reset", "delete"];
        assert_eq!(session(script(), None), (Ok(()), ended.clone()));
        // A row that fails by its own content leaves no session behind.
        let mut mismatched = script();
        mismatched[3] = Ok(composing("かぎ"));
        assert_eq!(
            session(mismatched, None),
            (Err(Some(Fault::ReadingMismatch)), ended.clone())
        );
        // Neither does a row the engine failed on: the engine stays for the
        // next row.
        let mut failed = script();
        failed[4] = Err(kanade_session::Error::Timeout);
        assert_eq!(session(failed, None), (Err(None), ended.clone()));
        assert_eq!(
            session(script(), Some("create")),
            (Err(None), vec!["create"])
        );
        // Ending the session is part of the request: nothing is reported from
        // an engine that could not be left clean. Both steps are still tried.
        assert_eq!(session(script(), Some("reset")), (Err(None), ended.clone()));
        assert_eq!(session(script(), Some("delete")), (Err(None), ended));
    }

    #[test]
    fn an_engine_that_fails_still_answers_every_line() {
        let mut engine = Scripted {
            broken: Some("create"),
            ..Default::default()
        };
        let mut exporter = Exporter {
            engine: &mut engine,
            dictionary: Vocabulary { entries: 4 },
            options: options(&["--limit", "7"]).unwrap(),
        };
        let input = [
            request("a", "かな", ""),
            "not json".to_owned(),
            request("b", "漢字", ""),
            request("c", "かな", ""),
        ]
        .join("\n");
        let mut output = Vec::new();
        serve(&mut exporter, input.as_bytes(), &mut output).unwrap();

        // The header keeps the documented fields in the documented order.
        let text = std::str::from_utf8(&output).unwrap();
        let commit = serde_json::to_string(
            &option_env!("KANADE_COMMIT").filter(|commit| !commit.is_empty()),
        )
        .unwrap();
        assert_eq!(
            text.lines().next().unwrap(),
            format!(
                r#"{{"schema":"kanade-candidates/v2","engine":"rust","dictionary":{{"entries":4}},"kanade_commit":{commit},"limit":7,"privacy":"private"}}"#
            )
        );
        // A failure costs its own row and no other.
        let (_, rows) = lines(&output);
        assert_eq!(
            rows,
            [
                json!({"id": "a", "ok": false, "error": "engine"}),
                json!({"id": null, "ok": false, "error": "bad_request"}),
                json!({"id": "b", "ok": false, "error": "unsupported_reading"}),
                json!({"id": "c", "ok": false, "error": "engine"}),
            ]
        );
        assert_eq!(engine.calls, ["create", "create"]);
    }

    #[test]
    fn repeated_surfaces_are_removed_before_the_limit() {
        let list = [
            candidate("日本", false),
            candidate("にほん", false),
            candidate("日本", false),
            candidate("ニホン", false),
            candidate("にほん", true),
            candidate("nihon", true),
        ];
        let shown = |limit| {
            let (shown, total) = displayed(&list, limit);
            let shown: Vec<_> = shown
                .into_iter()
                .map(|c| (c.value, c.transliteration))
                .collect();
            (shown, total)
        };
        let all = vec![
            ("日本".to_owned(), false),
            ("にほん".to_owned(), false),
            ("ニホン".to_owned(), false),
            ("nihon".to_owned(), true),
        ];
        assert_eq!(shown(50), (all.clone(), 4));
        assert_eq!(shown(4), (all.clone(), 4));
        assert_eq!(shown(3), (all[..3].to_vec(), 4));
        assert_eq!(shown(1), (all[..1].to_vec(), 4));
        assert_eq!(displayed(&[], 50), (vec![], 0));
    }

    #[test]
    fn responses_keep_the_documented_shape() {
        let converted = Response::Converted {
            id: "1".into(),
            ok: true,
            reading: "にほん".into(),
            segments: vec![Segment {
                reading: "にほん".into(),
                candidates: vec![Candidate {
                    value: "日本".into(),
                    transliteration: false,
                }],
                total: 3,
            }],
            top1: "日本".into(),
        };
        assert_eq!(
            serde_json::to_string(&converted).unwrap(),
            r#"{"id":"1","ok":true,"reading":"にほん","segments":[{"reading":"にほん","candidates":[{"value":"日本","transliteration":false}],"total":3}],"top1":"日本"}"#
        );
        assert_eq!(
            serde_json::to_string(&Response::failed(None, Fault::BadRequest)).unwrap(),
            r#"{"id":null,"ok":false,"error":"bad_request"}"#
        );
        let words = [
            (Fault::BadRequest, "bad_request"),
            (Fault::UnsupportedReading, "unsupported_reading"),
            (Fault::ReadingMismatch, "reading_mismatch"),
            (Fault::EarlyCommit, "early_commit"),
            (Fault::NoConversion, "no_conversion"),
            (Fault::Focus, "focus"),
            (Fault::Engine, "engine"),
        ];
        for (fault, word) in words {
            assert_eq!(
                serde_json::to_value(Response::failed(Some("x".into()), fault)).unwrap(),
                json!({"id": "x", "ok": false, "error": word})
            );
        }
    }

    fn line(id: &str, reading: &str, preceding: &str) -> String {
        format!("{}\n", request(id, reading, preceding))
    }
    fn segments(row: &Value) -> &[Value] {
        assert_eq!(row["ok"], true);
        row["segments"].as_array().unwrap()
    }
    /// What every converted row promises about its own parts.
    fn assert_consistent(row: &Value, limit: usize) {
        let mut reading = String::new();
        let mut top1 = String::new();
        for segment in segments(row) {
            let shown = values(segment);
            assert!(!shown.is_empty() && shown.len() <= limit);
            assert!(segment["total"].as_u64().unwrap() >= shown.len() as u64);
            assert_eq!(shown.iter().collect::<HashSet<_>>().len(), shown.len());
            reading.push_str(segment["reading"].as_str().unwrap());
            top1.push_str(shown[0]);
        }
        assert_eq!(row["reading"], reading);
        assert_eq!(row["top1"], top1);
    }

    #[test]
    #[ignore = "requires the default dictionary; make contract"]
    fn every_clause_is_exported_with_its_own_candidates() {
        let reading = "わたしはがっこうへいきます";
        let input = line("1", reading, "") + &line("2", "ワタシハガッコウヘイキマス", "");
        let (header, rows) = export(&["--limit", "12"], &input);
        assert_eq!(header["schema"], SCHEMA);
        assert_eq!(header["engine"], "rust");
        assert!(header["dictionary"]["entries"].as_u64().unwrap() > 0);
        assert_eq!(header["limit"], 12);
        assert_eq!(header["privacy"], "private");
        assert!(header["kanade_commit"].is_string() || header["kanade_commit"].is_null());

        assert_eq!(rows[0]["id"], "1");
        assert_eq!(rows[0]["reading"], reading);
        assert_consistent(&rows[0], 12);
        let exported = segments(&rows[0]);
        assert!(exported.len() >= 2);
        // Each clause lists spellings of its own reading, and always the
        // reading itself in hiragana and in katakana.
        for clause in exported {
            let kana = clause["reading"].as_str().unwrap();
            let offered = values(clause);
            assert!(offered.contains(&kana));
            assert!(offered.contains(&kanade_llm::katakana(kana).as_str()));
        }
        assert!(
            exported
                .iter()
                .flat_map(|segment| segment["candidates"].as_array().unwrap())
                .any(|candidate| candidate["transliteration"] == true)
        );
        // Katakana is the same request once it is hiragana.
        assert_eq!(rows[1]["reading"], reading);
        assert_eq!(rows[1]["segments"], rows[0]["segments"]);

        // The limit cuts the list after duplicates are removed, not the count.
        let (_, cut) = export(&["--limit", "2"], &input);
        assert_consistent(&cut[0], 2);
        for (short, long) in segments(&cut[0]).iter().zip(exported) {
            assert_eq!(short["total"], long["total"]);
            assert_eq!(values(short), values(long)[..2]);
        }
    }

    #[test]
    #[ignore = "requires the default dictionary; make contract"]
    fn punctuation_stays_in_the_reading() {
        let reading = "でんしゃにのって、こうこくにのっているないようをよむ。";
        let (_, rows) = export(&[], line("1", reading, ""));
        assert_eq!(rows[0]["reading"], reading);
        assert_consistent(&rows[0], 50);
        // A mark closes the clause it follows and never starts one.
        let exported = segments(&rows[0]);
        for mark in ['、', '。'] {
            let closed = |segment: &&Value| segment["reading"].as_str().unwrap().ends_with(mark);
            assert_eq!(exported.iter().filter(closed).count(), 1);
            assert!(
                exported
                    .iter()
                    .all(|segment| !segment["reading"].as_str().unwrap().starts_with(mark))
            );
        }
        // Other punctuation is not typed for the caller.
        let (_, rows) = export(&[], line("2", "でんしゃにのって，よむ．", ""));
        assert_eq!(rows[0]["error"], "unsupported_reading");
    }

    #[test]
    #[ignore = "requires the default dictionary; make contract"]
    fn longer_readings_need_max_reading() {
        let reading = "でんしゃにのって、こうこくにのっているないようをよむ。".repeat(3);
        let input = line("1", &reading, "");
        let (_, rows) = export(&[], &input);
        assert_eq!(rows[0]["error"], "unsupported_reading");
        let (_, rows) = export(&["--max-reading", "400"], &input);
        assert_eq!(rows[0]["reading"], reading.as_str());
        assert_consistent(&rows[0], 50);
        // A composition holds a fixed number of keys. The key after the last
        // one commits what was typed; that is reported, never cut short.
        let beyond = line("2", &"あ".repeat(300), "");
        let (_, rows) = export(&["--max-reading", "400"], &beyond);
        assert_eq!(rows[0]["error"], "early_commit");
    }

    #[test]
    #[ignore = "requires the default dictionary; make contract"]
    fn responses_do_not_depend_on_order_or_neighbors() {
        let requests = [
            ("わたしはがっこうへいきます", ""),
            ("かれがてがみをかきました", ""),
            ("こ", "りんごを10"),
            ("こ", ""),
            ("にわにはにわにわとりがいる", ""),
            ("ふぁいるをほぞんする", "あたらしい"),
            ("こうえんでいぬとあそぶ", ""),
            ("しんかんせんでおおさかへ、いく。", ""),
            ("らーめんをたべたい", ""),
            ("こ", "りんごを10"),
            ("わたしはがっこうへいきます", ""),
            ("ぷろぐらむをかく", ""),
        ];
        let lines: Vec<_> = requests
            .iter()
            .enumerate()
            .map(|(index, (reading, preceding))| line(&format!("r{index}"), reading, preceding))
            .collect();
        let run_in = |order: &[usize]| {
            let input: String = order.iter().map(|index| lines[*index].as_str()).collect();
            let (_, rows) = export(&[], &input);
            assert_eq!(rows.len(), order.len());
            let mut by_id = vec![Value::Null; lines.len()];
            for (index, row) in order.iter().zip(rows) {
                assert_eq!(row["id"], format!("r{index}"));
                assert_consistent(&row, 50);
                by_id[*index] = row;
            }
            by_id
        };
        let forward: Vec<_> = (0..lines.len()).collect();
        let reverse: Vec<_> = forward.iter().rev().copied().collect();
        let shuffled: Vec<_> = (0..lines.len())
            .map(|i| (i * 5 + 3) % lines.len())
            .collect();
        let first = run_in(&forward);
        assert_eq!(run_in(&reverse), first);
        assert_eq!(run_in(&shuffled), first);
        // The same request has one answer wherever it appears in a run.
        for (earlier, later) in [(2, 9), (0, 10)] {
            assert_eq!(first[earlier]["segments"], first[later]["segments"]);
            assert_eq!(first[earlier]["top1"], first[later]["top1"]);
        }
    }

    #[test]
    #[ignore = "requires the default dictionary; make contract"]
    fn every_line_is_answered_in_place() {
        let longest = "あ".repeat(64);
        let lines = [
            request("a", "がっこうへいく", "").into_bytes(),
            b"not json".to_vec(),
            request("b", "漢字", "").into_bytes(),
            request("c", "", "").into_bytes(),
            Vec::new(),
            r#"{"id":"d","reading":"カタカナ"}"#.as_bytes().to_vec(),
            r#"{"id":"e","reading":12,"preceding":""}"#.as_bytes().to_vec(),
            r#"{"id":13,"reading":"あ","preceding":""}"#.as_bytes().to_vec(),
            r#"{"id":"f","reading":"あ","preceding":"","extra":1}"#
                .as_bytes()
                .to_vec(),
            request("g", &format!("{longest}あ"), "").into_bytes(),
            request("h", &longest, "").into_bytes(),
            request("i", "あ　い", "").into_bytes(),
            // Not text at all, then a line that ends with a carriage return.
            b"{\"id\":\"k\",\"reading\":\"\xff\"}".to_vec(),
            (request("l", "あ", "") + "\r").into_bytes(),
            // The last line has no line ending.
            request("j", "やっぱりいく", "").into_bytes(),
        ];
        let (_, rows) = export(&[], lines.join(&b'\n'));
        let outcomes: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row["id"].as_str(),
                    row["ok"].as_bool(),
                    row["error"].as_str(),
                )
            })
            .collect();
        let ok = |id| (Some(id), Some(true), None);
        let failed = |id, error| (id, Some(false), Some(error));
        assert_eq!(
            outcomes,
            [
                ok("a"),
                failed(None, "bad_request"),
                failed(Some("b"), "unsupported_reading"),
                failed(Some("c"), "unsupported_reading"),
                failed(None, "bad_request"),
                ok("d"),
                failed(Some("e"), "bad_request"),
                failed(None, "bad_request"),
                failed(Some("f"), "bad_request"),
                failed(Some("g"), "unsupported_reading"),
                ok("h"),
                failed(Some("i"), "unsupported_reading"),
                failed(None, "bad_request"),
                ok("l"),
                ok("j"),
            ]
        );
        // A failed row has no other fields to mistake for a result.
        assert_eq!(
            rows[1],
            json!({"id": null, "ok": false, "error": "bad_request"})
        );
    }

    #[test]
    #[ignore = "requires the default dictionary; make contract"]
    fn a_row_out_of_time_is_reported_and_the_next_one_answered() {
        let mut shared = converter();
        let (engine, dictionary) = &mut *shared;
        let mut exporter = Exporter {
            engine,
            dictionary: *dictionary,
            options: Options::default(),
        };
        let request = request("1", "わたしはがっこうへいきます", "");
        let first = exporter.respond(1, request.as_bytes());
        assert!(matches!(first, Response::Converted { .. }));
        // With no time at all the first key is already late.
        exporter.options.deadline_ms = 0;
        assert_eq!(
            exporter.respond(2, request.as_bytes()),
            Response::failed(Some("1".into()), Fault::Engine)
        );
        // The row left no session and no limit behind: the same request gets
        // the same answer again.
        exporter.options.deadline_ms = Options::default().deadline_ms;
        assert_eq!(exporter.respond(3, request.as_bytes()), first);
    }

    #[test]
    #[ignore = "requires the default dictionary; make contract"]
    fn table_spells_what_the_engine_composes() {
        let mut shared = converter();
        let engine = &mut shared.0;
        let session = engine.create_session().unwrap();
        let mut compose = |reading: &str| {
            let mut typed = Snapshot::default();
            for c in romaji::keys(reading).unwrap().chars() {
                typed = engine.key(session, &key(c), "").unwrap();
                assert!(typed.consumed && typed.commit.is_none());
            }
            engine.reset(session).unwrap();
            assert_eq!(kanade_ipc::reading(&typed.preedit), reading);
        };
        let mut units = 0;
        for (kana, _) in romaji::syllables() {
            units += 1;
            // Alone, after and before the sounds whose keys depend on a neighbor.
            for reading in [
                kana.to_owned(),
                format!("っ{kana}"),
                format!("っっ{kana}"),
                format!("ん{kana}"),
                format!("{kana}ん"),
                format!("{kana}っ"),
                format!("{kana}ー{kana}"),
                format!("あ{kana}{kana}を"),
            ] {
                compose(&reading);
            }
        }
        assert!(units > 200);
        compose("っ");
        compose("んっんー");
        engine.delete_session(session).unwrap();
    }
}
