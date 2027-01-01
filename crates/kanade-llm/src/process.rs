// SPDX-License-Identifier: MIT
//! Parent side of the worker process: private pipes, hard deadlines and kill.
//!
//! A call that gets no usable answer ends the process. The engine's event
//! log then names the call, how it ended, how long it was waited for and how
//! long it was allowed, and a process that had ended by itself is recorded
//! with its exit code. Nothing of a request, a path or a message is kept.
use crate::{
    Job, Lattice, Path as Found, cpu,
    frame::{self, Fault, Loaded, Reply, Request},
    limits,
    memory::EXIT_OUT_OF_MEMORY,
    profile::{self, Model, Profile},
};
use kanade_ipc::diagnostics::{self, Detail, Event, Outcome, Refusal, Step};
use std::{
    io::{self, BufReader, Read},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Fixed failure reasons; none carries request content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    /// The executable is missing or cannot start.
    Spawn,
    /// No answer before the hard deadline. The process has been killed.
    Timeout,
    /// The process exited or closed its pipe.
    Closed,
    /// A frame was malformed, out of bounds or carried a non-finite score.
    Malformed,
    /// A well-formed answer that does not belong to the request.
    Protocol,
    /// The worker runs a different protocol or runtime than this build pins.
    Runtime,
    /// The worker loaded the file, but what it reports is not the registered
    /// model and profile. The process has been killed.
    Identity,
    /// The process ended itself because it could not get memory.
    OutOfMemory,
    /// The worker cannot run on this processor: it looked and left, or the
    /// system ended it for an instruction. No later start ends otherwise.
    Unsupported,
    /// The worker answered, and refused the request.
    Refused(Fault),
    /// This side refused the request before any of it was written. The
    /// process is as usable as before, and nothing was learned about it.
    Unsent(Fault),
}
impl Failure {
    /// Whether the process can serve another request.
    pub fn recoverable(self) -> bool {
        self.answered() || matches!(self, Self::Unsent(_))
    }
    /// Whether the worker read the request and replied, with a refusal that
    /// leaves it usable. It is there and answers. A request that this side
    /// refused itself shows nothing of the kind.
    pub fn answered(self) -> bool {
        matches!(
            self,
            Self::Refused(
                Fault::TooLong
                    | Fault::Deadline
                    | Fault::Tokenizer
                    | Fault::Decode
                    | Fault::Reserved
            )
        )
    }
    /// The predefined name of the event log for this way of failing.
    fn outcome(self) -> Outcome {
        match self {
            Self::Spawn => Outcome::Io,
            Self::Timeout => Outcome::TimedOut,
            // Why a process ended is said by its exit code, in a record of
            // its own. What the call saw of it is a pipe that closed.
            Self::Closed | Self::OutOfMemory | Self::Unsupported => Outcome::ReadEof,
            Self::Malformed | Self::Protocol => Outcome::InvalidReply,
            Self::Runtime | Self::Identity => Outcome::Mismatch,
            Self::Refused(fault) | Self::Unsent(fault) => Outcome::Refused(match fault {
                Fault::Malformed => Refusal::Malformed,
                Fault::NotLoaded => Refusal::NotLoaded,
                Fault::ModelUnreadable => Refusal::ModelUnreadable,
                Fault::ModelRejected => Refusal::ModelRejected,
                Fault::TooLong => Refusal::TooLong,
                Fault::Deadline => Refusal::Deadline,
                Fault::Decode => Refusal::Decode,
                Fault::Tokenizer => Refusal::Tokenizer,
                Fault::Internal => Refusal::Internal,
                Fault::AlreadyLoaded => Refusal::AlreadyLoaded,
                Fault::ModelChanged => Refusal::ModelChanged,
                Fault::UnknownModel => Refusal::UnknownModel,
                Fault::ProfileMismatch => Refusal::ProfileMismatch,
                Fault::Reserved => Refusal::Reserved,
            }),
        }
    }
}

/// How the pipe ended instead of carrying a reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Broken {
    /// The request could not be written.
    Write,
    /// The pipe closed: the process has ended or is ending.
    Closed,
    /// Reading failed in another way.
    Read,
    /// A frame out of bounds, or one that is no reply.
    Malformed,
}
impl Broken {
    fn failure(self) -> (Failure, Outcome) {
        match self {
            Self::Write => (Failure::Closed, Outcome::WriteIo),
            Self::Closed => (Failure::Closed, Outcome::ReadEof),
            Self::Read => (Failure::Closed, Outcome::ReadIo),
            Self::Malformed => (Failure::Malformed, Outcome::InvalidReply),
        }
    }
}
fn read_reply(output: &mut impl Read) -> Result<Reply, Broken> {
    let body = frame::read(output).map_err(|error| match error.kind() {
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe => Broken::Closed,
        io::ErrorKind::InvalidData => Broken::Malformed,
        _ => Broken::Read,
    })?;
    Reply::decode(&body).ok_or(Broken::Malformed)
}
/// Carries one request at a time to the worker and its reply back. Both the
/// writing and the reading happen here, so the caller's wait bounds both: a
/// worker that stopped reading cannot hold the caller in a write.
///
/// After the first failure nothing more is carried, but the pipes stay open
/// until the owner lets its end of the queue go. Closing the worker's input
/// makes a worker that still runs leave by itself, and the owner first looks
/// whether the process had ended without that.
fn carry(
    mut input: ChildStdin,
    output: ChildStdout,
    requests: Receiver<Vec<u8>>,
    replies: SyncSender<Result<Reply, Broken>>,
) {
    let mut output = BufReader::new(output);
    // The greeting comes unasked.
    let mut answer = read_reply(&mut output);
    loop {
        let broken = answer.is_err();
        if replies.send(answer).is_err() {
            break;
        }
        if broken {
            while requests.recv().is_ok() {}
            break;
        }
        let Ok(request) = requests.recv() else {
            break;
        };
        answer = frame::write(&mut input, &request)
            .map_err(|_| Broken::Write)
            .and_then(|()| read_reply(&mut output));
    }
}

/// One call in progress: what is asked, since when, and how long the answer
/// may take.
#[derive(Clone, Copy)]
struct Call {
    step: Step,
    began: Instant,
    limit: Duration,
}
impl Call {
    fn new(step: Step, limit: Duration) -> Self {
        Self {
            step,
            began: Instant::now(),
            limit,
        }
    }
}

pub struct Worker {
    child: Child,
    requests: Option<SyncSender<Vec<u8>>>,
    replies: Receiver<Result<Reply, Broken>>,
    transport: Option<JoinHandle<()>>,
    next: u64,
    dead: bool,
    /// Profile of the model this process loaded and was verified against.
    profile: Option<&'static Profile>,
}

/// Compares what the worker loaded and applied with the registered model.
pub fn identity_matches(loaded: &Loaded, model: &Model) -> bool {
    let profile = model.profile;
    profile::hex(&loaded.model_sha256) == model.sha256
        && loaded.model_size == model.size
        && profile::hex(&loaded.vocab_sha256) == profile.vocab_sha256
        && loaded.vocab_size == profile.vocab_size
        && loaded.profile_sha256 == profile.digest()
        && loaded.start == profile.start
        && loaded.end == profile.end
        && loaded.context_tokens == limits::CONTEXT_TOKENS
        && (1..=limits::THREADS).contains(&loaded.threads)
}

impl Worker {
    pub const START_TIMEOUT: Duration = Duration::from_secs(3);
    pub const LOAD_TIMEOUT: Duration = Duration::from_secs(20);
    /// A process whose pipe closed is ending. It is given this long to do
    /// so, so that its exit code can be read, before it is killed.
    const LEAVING: Duration = Duration::from_millis(250);

    /// Starts the process and checks that it is the pinned runtime.
    pub fn spawn(program: &Path) -> Result<Self, Failure> {
        let began = Instant::now();
        // No process to end, and no limit that a wait could have exceeded.
        let unstarted = || {
            let detail = Detail::call(Step::Spawn, Outcome::Io, began.elapsed(), Duration::ZERO);
            diagnostics::record_with(Event::InferenceCallFailed, detail);
            Failure::Spawn
        };
        let mut command = Command::new(program);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear();
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // This worker uses pipes and starts no console helpers. Avoid
            // allocating even a hidden console and its host process.
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            command.creation_flags(DETACHED_PROCESS);
        }
        let mut child = command.spawn().map_err(|_| unstarted())?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(unstarted());
        };
        let (requests, asked) = mpsc::sync_channel(1);
        let (answered, replies) = mpsc::sync_channel(1);
        let transport = std::thread::Builder::new()
            .name("kanade-llm-transport".into())
            .spawn(move || carry(input, output, asked, answered));
        let mut worker = Self {
            child,
            requests: Some(requests),
            replies,
            transport: transport.ok(),
            next: 0,
            dead: false,
            profile: None,
        };
        if worker.transport.is_none() {
            worker.kill();
            return Err(unstarted());
        }
        let greeting = Call::new(Step::Greeting, Self::START_TIMEOUT);
        match worker.receive(greeting)? {
            Reply::Hello {
                protocol,
                runtime,
                accelerators: 0,
            } if protocol == frame::PROTOCOL && runtime == profile::RUNTIME => Ok(worker),
            Reply::Hello { .. } => Err(worker.fail(greeting, Failure::Runtime)),
            _ => Err(worker.fail(greeting, Failure::Protocol)),
        }
    }
    /// Loads `path` as the registered `model`. The worker selects the model's
    /// profile from its own registry; the answer is accepted only when file,
    /// vocabulary and applied profile are the ones this build registers.
    pub fn load(
        &mut self,
        path: &Path,
        model: &'static Model,
        threads: u8,
    ) -> Result<Loaded, Failure> {
        let path = path
            .to_str()
            .ok_or(Failure::Unsent(Fault::ModelUnreadable))?;
        let call = Call::new(Step::Load, Self::LOAD_TIMEOUT);
        let request = Request::Load {
            path: path.to_owned(),
            threads,
            model: model.id.to_owned(),
        };
        match self.exchange(call, &request)? {
            Reply::Loaded(loaded) if identity_matches(&loaded, model) => {
                self.profile = Some(model.profile);
                Ok(loaded)
            }
            Reply::Loaded(_) => Err(self.fail(call, Failure::Identity)),
            // A load has no number of its own; its refusal carries none.
            Reply::Error { id: 0, fault } => Err(self.fail(call, Failure::Refused(fault))),
            _ => Err(self.fail(call, Failure::Protocol)),
        }
    }
    /// One score per candidate, or a failure. Never waits beyond `timeout`.
    ///
    /// A job with a marker or reserved character of the loaded profile is
    /// refused here, before any of its text is written to the pipe.
    pub fn score(
        &mut self,
        job: &Job,
        budget_ms: u32,
        timeout: Duration,
    ) -> Result<Vec<Option<f32>>, Failure> {
        self.score_conversion(job, budget_ms, timeout, false)
    }
    /// Sentence comparisons can include the character probabilities in the registered GGUF.
    pub fn score_conversion(
        &mut self,
        job: &Job,
        budget_ms: u32,
        timeout: Duration,
        sentence: bool,
    ) -> Result<Vec<Option<f32>>, Failure> {
        if !job.valid_for(sentence) {
            return Err(Failure::Unsent(Fault::Malformed));
        }
        if self
            .profile
            .is_some_and(|profile| !profile.prompt.admits(job))
        {
            return Err(Failure::Unsent(Fault::Reserved));
        }
        self.score_unchecked(job, budget_ms, timeout, sentence)
    }
    /// Sends the job without the profile check, so that qualification can
    /// observe the worker's own refusal.
    pub(crate) fn score_unchecked(
        &mut self,
        job: &Job,
        budget_ms: u32,
        timeout: Duration,
        sentence: bool,
    ) -> Result<Vec<Option<f32>>, Failure> {
        if !job.valid_for(sentence) {
            return Err(Failure::Unsent(Fault::Malformed));
        }
        let id = self.id();
        let call = Call::new(Step::Score, timeout);
        let request = Request::Score {
            sentence,
            id,
            budget_ms,
            job: job.clone(),
        };
        match self.exchange(call, &request)? {
            Reply::Scores {
                id: answered,
                scores,
                ..
            } if answered == id && scores.len() == job.candidates.len() => Ok(scores),
            Reply::Error {
                id: answered,
                fault,
            } if answered == id => self.refused(call, fault),
            _ => Err(self.fail(call, Failure::Protocol)),
        }
    }
    /// The likeliest combinations of a window's spellings, the displayed
    /// one first. Never waits beyond `timeout`.
    ///
    /// A lattice with a marker or reserved character of the loaded profile
    /// is refused here, before any of its text is written to the pipe. An
    /// answer with anything but spellings of the lattice ends the worker.
    pub fn search(
        &mut self,
        lattice: &Lattice,
        budget_ms: u32,
        timeout: Duration,
    ) -> Result<Vec<Found>, Failure> {
        if !lattice.valid() {
            return Err(Failure::Unsent(Fault::Malformed));
        }
        if self
            .profile
            .is_some_and(|profile| !profile.prompt.admits_lattice(lattice))
        {
            return Err(Failure::Unsent(Fault::Reserved));
        }
        let id = self.id();
        let call = Call::new(Step::Search, timeout);
        let request = Request::Search {
            id,
            budget_ms,
            lattice: lattice.clone(),
        };
        match self.exchange(call, &request)? {
            Reply::Paths {
                id: answered,
                paths,
                ..
            } if answered == id && lattice.answered_by(&paths) => Ok(paths),
            Reply::Error {
                id: answered,
                fault,
            } if answered == id => self.refused(call, fault),
            _ => Err(self.fail(call, Failure::Protocol)),
        }
    }
    pub fn tokenize(
        &mut self,
        texts: &[String],
        timeout: Duration,
    ) -> Result<Vec<Option<Vec<u32>>>, Failure> {
        let id = self.id();
        let call = Call::new(Step::Tokenize, timeout);
        let request = Request::Tokenize {
            id,
            texts: texts.to_vec(),
        };
        match self.exchange(call, &request)? {
            Reply::Tokens { id: answered, ids } if answered == id && ids.len() == texts.len() => {
                Ok(ids)
            }
            Reply::Error {
                id: answered,
                fault,
            } if answered == id => Err(self.fail(call, Failure::Refused(fault))),
            _ => Err(self.fail(call, Failure::Protocol)),
        }
    }
    pub fn alive(&self) -> bool {
        !self.dead
    }
    /// Stops the process now. Safe to call repeatedly.
    pub fn kill(&mut self) {
        self.dead = true;
        self.stop();
    }
    /// Ends the process and what carried its requests. The order matters:
    /// the queue is let go first, so the transport stops waiting for a
    /// request; the process is ended next, which ends any reading or writing
    /// the transport is held in; then the transport has nothing left to
    /// wait for.
    fn stop(&mut self) {
        self.requests = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(transport) = self.transport.take() {
            let _ = transport.join();
        }
    }
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
    /// A request the worker answered with a refusal. One that leaves it
    /// usable is the caller's to handle; any other ends the worker.
    fn refused<T>(&mut self, call: Call, fault: Fault) -> Result<T, Failure> {
        let failure = Failure::Refused(fault);
        if failure.recoverable() {
            Err(failure)
        } else {
            Err(self.fail(call, failure))
        }
    }
    /// Hands one request to the worker and waits for its reply. The limit of
    /// the call covers the writing as well as the reading.
    fn exchange(&mut self, call: Call, request: &Request) -> Result<Reply, Failure> {
        if self.dead {
            return Err(Failure::Closed);
        }
        let body = request.encode();
        // What a frame cannot carry is refused here. Nothing was written,
        // and the worker is as usable as before.
        if body.len() > frame::MAX_FRAME {
            return Err(Failure::Unsent(Fault::TooLong));
        }
        let handed = self
            .requests
            .as_ref()
            .is_some_and(|requests| requests.try_send(body).is_ok());
        if !handed {
            // The transport is gone, or holds a request nobody waits for.
            return Err(self.end(call, Failure::Closed, Outcome::SubmitDisconnected));
        }
        self.receive(call)
    }
    fn receive(&mut self, call: Call) -> Result<Reply, Failure> {
        // The limit is of the whole call, from before its request was
        // prepared.
        let left = call.limit.saturating_sub(call.began.elapsed());
        let (failure, outcome) = match self.replies.recv_timeout(left) {
            Ok(Ok(reply)) => return Ok(reply),
            Ok(Err(broken)) => broken.failure(),
            Err(RecvTimeoutError::Timeout) => (Failure::Timeout, Outcome::TimedOut),
            Err(RecvTimeoutError::Disconnected) => (Failure::Closed, Outcome::ReplyDisconnected),
        };
        Err(self.end(call, failure, outcome))
    }
    /// Ends the process after a call that got no usable answer.
    fn fail(&mut self, call: Call, failure: Failure) -> Failure {
        self.end(call, failure, failure.outcome())
    }
    /// Ends the process and records the call that failed, as the call saw
    /// it, before anything waits for the process. A process that had ended
    /// by itself is then recorded with its exit code. One that left because
    /// it could not get memory, or that cannot run on this processor, turns
    /// the failure into that for the caller.
    fn end(&mut self, call: Call, failure: Failure, outcome: Outcome) -> Failure {
        let detail = Detail::call(call.step, outcome, call.began.elapsed(), call.limit);
        diagnostics::record_with(Event::InferenceCallFailed, detail);
        // A pipe that closed, or that could not be written, belongs to a
        // process that is gone or going. Any other failure leaves one that
        // has to be stopped.
        let leaving = matches!(outcome, Outcome::ReadEof | Outcome::WriteIo);
        match self.reap(leaving) {
            Some(code) if code == EXIT_OUT_OF_MEMORY as u32 => Failure::OutOfMemory,
            Some(code) if cpu::ended_unsupported(code) => Failure::Unsupported,
            _ => failure,
        }
    }
    /// Ends the process for good. If it had ended by itself, its exit code
    /// is recorded and returned; a process that this had to kill has no code
    /// of its own. The worker's input is still open while this looks: once
    /// it is closed, a worker that runs leaves, and that would not be an end
    /// of its own.
    fn reap(&mut self, leaving: bool) -> Option<u32> {
        self.dead = true;
        let until = Instant::now()
            + if leaving {
                Self::LEAVING
            } else {
                Duration::ZERO
            };
        let exited = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break Some(diagnostics::exit_code(status)),
                Ok(None) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                _ => break None,
            }
        };
        if let Some(code) = exited {
            diagnostics::record_with(Event::InferenceWorkerExited, Detail::ExitCode(code));
        }
        self.stop();
        exited
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        // A worker that is let go while it serves is ended here, and that
        // is no end of its own. One that had ended while nobody asked it
        // anything is recorded like any other.
        if !self.dead {
            self.reap(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{CATALOG, fixture};

    fn loaded(model: &Model) -> Loaded {
        let bytes = |hex: &str| -> [u8; 32] {
            std::array::from_fn(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
        };
        Loaded {
            model_sha256: bytes(model.sha256),
            model_size: model.size,
            vocab_sha256: bytes(model.profile.vocab_sha256),
            vocab_size: model.profile.vocab_size,
            profile_sha256: model.profile.digest(),
            start: model.profile.start,
            end: model.profile.end,
            context_tokens: limits::CONTEXT_TOKENS,
            threads: limits::THREADS,
        }
    }
    #[test]
    fn a_load_report_is_accepted_only_for_the_selected_model_and_profile() {
        let tsumugi = &CATALOG[0];
        let alt = fixture::alt();
        assert!(identity_matches(&loaded(tsumugi), tsumugi));
        assert!(identity_matches(&loaded(alt), alt));
        // Same file and vocabulary, but the worker applied another profile.
        assert!(!identity_matches(&loaded(alt), tsumugi));
        assert!(!identity_matches(&loaded(tsumugi), alt));
        assert!(!identity_matches(&loaded(tsumugi), fixture::other()));
        type Edit = fn(&mut Loaded);
        let edits: [Edit; 9] = [
            |l| l.model_sha256[0] ^= 1,
            |l| l.model_size += 1,
            |l| l.vocab_sha256[31] ^= 1,
            |l| l.vocab_size += 1,
            |l| l.profile_sha256[5] ^= 1,
            |l| l.start = Some(1),
            |l| l.end = 2,
            |l| l.context_tokens += 1,
            |l| l.threads = limits::THREADS + 1,
        ];
        for edit in edits {
            let mut report = loaded(tsumugi);
            edit(&mut report);
            assert!(!identity_matches(&report, tsumugi));
        }
    }
    #[test]
    fn every_failure_has_a_predefined_name_and_only_the_worker_gives_an_answer() {
        let refusals = [
            Fault::Malformed,
            Fault::NotLoaded,
            Fault::ModelUnreadable,
            Fault::ModelRejected,
            Fault::TooLong,
            Fault::Deadline,
            Fault::Decode,
            Fault::Tokenizer,
            Fault::Internal,
            Fault::AlreadyLoaded,
            Fault::ModelChanged,
            Fault::UnknownModel,
            Fault::ProfileMismatch,
            Fault::Reserved,
        ];
        // Each refusal of the protocol has a name of its own in the log.
        let mut names: Vec<_> = refusals
            .iter()
            .map(|fault| Failure::Refused(*fault).outcome().code())
            .collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), refusals.len());
        assert!(names.iter().all(|name| name.starts_with("refused-")));
        // What a call saw of a process that left for want of memory, or on
        // a processor it cannot run on, is a pipe that closed. Why is in the
        // record of its exit code.
        assert_eq!(Failure::OutOfMemory.outcome(), Failure::Closed.outcome());
        assert_eq!(Failure::Unsupported.outcome(), Failure::Closed.outcome());
        assert_eq!(Failure::Closed.outcome().code(), "read-eof");
        assert_eq!(Failure::Timeout.outcome().code(), "timed-out");
        // A refusal of the worker that leaves it usable is an answer: the
        // process is there. Any other refusal of the worker ends it.
        for fault in refusals {
            let failure = Failure::Refused(fault);
            let usable = matches!(
                fault,
                Fault::TooLong
                    | Fault::Deadline
                    | Fault::Tokenizer
                    | Fault::Decode
                    | Fault::Reserved
            );
            assert_eq!(failure.answered(), usable, "{fault:?}");
            assert_eq!(failure.recoverable(), usable, "{fault:?}");
            // What this side refused before it wrote anything leaves the
            // process as it was, and shows nothing about it.
            let unsent = Failure::Unsent(fault);
            assert!(unsent.recoverable() && !unsent.answered(), "{fault:?}");
            assert_eq!(unsent.outcome(), failure.outcome());
        }
        for failure in [
            Failure::Spawn,
            Failure::Timeout,
            Failure::Closed,
            Failure::Malformed,
            Failure::Protocol,
            Failure::Runtime,
            Failure::Identity,
            Failure::OutOfMemory,
            Failure::Unsupported,
        ] {
            assert!(!failure.answered() && !failure.recoverable(), "{failure:?}");
        }
    }
    #[test]
    fn a_pipe_that_ends_is_told_from_one_that_carries_no_reply() {
        let read = |bytes: &[u8]| read_reply(&mut &bytes[..]);
        // Nothing at all, and a frame cut short: the process is gone.
        assert_eq!(read(&[]), Err(Broken::Closed));
        assert_eq!(read(&[9, 0, 0, 0, 0x8f]), Err(Broken::Closed));
        // A length no frame may have, an empty frame and a frame that is no
        // reply: the process is there and does not speak the protocol.
        assert_eq!(read(b"y\ny\ny\ny\n"), Err(Broken::Malformed));
        assert_eq!(read(&[0, 0, 0, 0]), Err(Broken::Malformed));
        assert_eq!(read(&[1, 0, 0, 0, 0x7f]), Err(Broken::Malformed));
        let mut framed = Vec::new();
        let reply = Reply::Error {
            id: 7,
            fault: Fault::Deadline,
        };
        frame::write(&mut framed, &reply.encode()).unwrap();
        assert_eq!(read(&framed), Ok(reply));
        assert_eq!(
            Broken::Malformed.failure(),
            (Failure::Malformed, Outcome::InvalidReply)
        );
        for (broken, outcome) in [
            (Broken::Write, Outcome::WriteIo),
            (Broken::Closed, Outcome::ReadEof),
            (Broken::Read, Outcome::ReadIo),
        ] {
            assert_eq!(broken.failure(), (Failure::Closed, outcome));
        }
    }
    #[cfg(unix)]
    #[test]
    fn missing_silent_and_garbage_workers_are_refused() {
        assert_eq!(
            Worker::spawn(Path::new("/nonexistent/kanade-llm-worker")).err(),
            Some(Failure::Spawn)
        );
        // Exits at once without a greeting.
        assert_eq!(
            Worker::spawn(Path::new("/usr/bin/true")).err(),
            Some(Failure::Closed)
        );
        // Prints bytes that are not a bounded frame.
        assert_eq!(
            Worker::spawn(Path::new("/usr/bin/yes")).err(),
            Some(Failure::Malformed)
        );
    }
    /// A shell script in the place of the worker. It greets as the pinned
    /// runtime does and then runs `steps`.
    #[cfg(unix)]
    fn scripted(directory: &Path, steps: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let greeting = Reply::Hello {
            protocol: frame::PROTOCOL,
            runtime: profile::RUNTIME.into(),
            accelerators: 0,
        };
        let mut framed = Vec::new();
        frame::write(&mut framed, &greeting.encode()).unwrap();
        std::fs::write(directory.join("greeting"), framed).unwrap();
        let program = directory.join("worker");
        let script = format!("#!/bin/sh\ncat \"$(dirname \"$0\")/greeting\"\n{steps}\n");
        // A child writes the script: a file that this process had open for
        // writing could still be open in a process that another thread is
        // creating, and the system does not run such a file.
        let status = Command::new("sh")
            .args(["-c", "printf '%s' \"$1\" > \"$0\""])
            .arg(&program)
            .arg(&script)
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        program
    }
    #[cfg(unix)]
    fn job() -> Job {
        Job {
            context: "今日は".into(),
            reading: "コウエン".into(),
            prefix: String::new(),
            suffix: String::new(),
            candidates: vec!["公園".into(), "講演".into()],
        }
    }
    #[cfg(unix)]
    #[test]
    fn a_worker_that_left_for_want_of_memory_is_told_from_one_that_only_ended() {
        let temp = tempfile::tempdir().unwrap();
        let patient = Duration::from_secs(20);
        // It reads the request and leaves with the code kept for memory.
        let program = scripted(temp.path(), "head -c 1 > /dev/null; exit 12");
        let mut worker = Worker::spawn(&program).unwrap();
        assert_eq!(
            worker.score(&job(), 500, patient).err(),
            Some(Failure::OutOfMemory)
        );
        assert!(!worker.alive());
        // Any other end of the process is a closed pipe and nothing more.
        for steps in ["head -c 1 > /dev/null; exit 3", "exit 0", "kill -9 $$"] {
            let program = scripted(temp.path(), steps);
            let mut worker = Worker::spawn(&program).unwrap();
            assert_eq!(
                worker.score(&job(), 500, patient).err(),
                Some(Failure::Closed),
                "{steps}"
            );
            assert!(!worker.alive());
        }
    }
    #[cfg(unix)]
    #[test]
    fn the_limit_of_a_call_covers_a_worker_that_stopped_reading() {
        let temp = tempfile::tempdir().unwrap();
        // It greets and then neither reads nor answers.
        let program = scripted(temp.path(), "exec sleep 30");
        let mut worker = Worker::spawn(&program).unwrap();
        let began = Instant::now();
        let limit = Duration::from_millis(100);
        // The largest frame there is. With its length before it, it is four
        // bytes more than a pipe holds, so writing it never ends while
        // nobody reads.
        let texts = vec!["a".repeat(13_103); 5];
        let request = Request::Tokenize {
            id: 1,
            texts: texts.clone(),
        };
        assert_eq!(request.encode().len(), frame::MAX_FRAME);
        assert_eq!(worker.tokenize(&texts, limit).err(), Some(Failure::Timeout));
        assert!(began.elapsed() >= limit);
        assert!(began.elapsed() < Duration::from_secs(10));
        assert!(!worker.alive());
        // The stopped worker is not asked again.
        assert_eq!(
            worker.score(&job(), 500, limit).err(),
            Some(Failure::Closed)
        );
    }
    /// Sixty-four spellings of thirty-two characters for each of eight
    /// segments are within the bounds of a lattice. In characters of four
    /// bytes they are more than a frame holds.
    fn widest() -> Lattice {
        let wide = |tag: usize| -> String {
            let last = char::from_u32(0x2_0000 + tag as u32).unwrap();
            let mut text = "\u{2000b}".repeat(limits::CANDIDATE_CHARS - 1);
            text.push(last);
            text
        };
        let mut segments = vec![vec!["あ".to_owned()]; limits::SEARCH_SEGMENTS];
        for choices in &mut segments {
            choices.extend((1..limits::SEARCH_CHOICES).map(wide));
        }
        Lattice {
            context: String::new(),
            reading: "ア".repeat(limits::SEARCH_SEGMENTS),
            segments,
            spans: Vec::new(),
        }
    }
    #[test]
    fn a_lattice_within_its_bounds_can_be_more_than_a_frame_carries() {
        let lattice = widest();
        assert!(lattice.valid());
        let request = Request::Search {
            id: 1,
            budget_ms: 500,
            lattice,
        };
        assert!(request.encode().len() > frame::MAX_FRAME);
    }
    #[cfg(unix)]
    #[test]
    fn a_request_that_no_frame_can_carry_is_refused_and_costs_no_worker() {
        let temp = tempfile::tempdir().unwrap();
        let program = scripted(temp.path(), "exec sleep 30");
        let mut worker = Worker::spawn(&program).unwrap();
        // Refused before anything is written. Writing it used to fail, and
        // that failure was taken for a worker that had gone.
        let limit = Duration::from_secs(20);
        assert_eq!(
            worker.search(&widest(), 500, limit).err(),
            Some(Failure::Unsent(Fault::TooLong))
        );
        assert!(worker.alive());
    }
}
