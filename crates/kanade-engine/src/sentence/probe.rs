// SPDX-License-Identifier: MIT
//! Explore candidate boundaries without borrowing the live input process or its profile.
use super::{Alternatives, Fixed, Pending, Scan, Scoring, alternatives};
use kanade_ipc::{Preedit, Privacy, RefinementOutcome, WORKER_KEY_TIMEOUT, diagnostics};
use kanade_llm::{Rerank, limits, profile::Preview};
use kanade_mozc::{ConversionEngine, Mozc};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

// Match the inference service's ten-minute grace period between bursts of input.
const IDLE: Duration = Duration::from_secs(600);
const RETRY_DELAY: Duration = Duration::from_secs(1);
const CLEANUP_TIMEOUT: Duration = Duration::from_millis(100);

type Answer = Result<Option<Alternatives>, RefinementOutcome>;

struct Input {
    preedit: Preedit,
    segment: Option<u64>,
    context: String,
    fixed: Fixed,
    policy: Preview,
    started: Instant,
    llm: Arc<dyn Rerank + Sync>,
}

struct Request {
    input: Weak<Input>,
    expires: Instant,
    reply: SyncSender<Scan>,
    cancelled: Receiver<()>,
}

pub(super) struct Ticket {
    // Only the ticket and a running search hold this input.
    input: Arc<Input>,
    cancel: Option<SyncSender<()>>,
    result: Receiver<Scan>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        // Disconnect first so the service sees cancellation even when the
        // ticket disappears between a pending take and the start of a wait.
        drop(self.cancel.take());
        self.input.llm.wake_waiters();
    }
}

impl Ticket {
    pub(super) fn poll(&self) -> Scan {
        match self.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => Scan::Waiting,
            Err(TryRecvError::Disconnected) => Scan::Finished(None, RefinementOutcome::Unavailable),
        }
    }
}

impl Request {
    fn cancelled(&self) -> bool {
        matches!(self.cancelled.try_recv(), Err(TryRecvError::Disconnected))
    }

    fn ready(&self) -> Option<Arc<Input>> {
        let input = self.input.upgrade()?;
        if self.cancelled() {
            return None;
        }
        let outcome = if Instant::now() >= self.expires {
            RefinementOutcome::TimedOut
        } else if input.llm.setup_required() || input.llm.paused() {
            crate::refine::unscored(Some(input.llm.as_ref()))
        } else {
            return Some(input);
        };
        let _ = self.reply.try_send(Scan::Finished(None, outcome));
        None
    }

    fn execute(&self, search: impl FnOnce(&Input, Instant) -> Answer) {
        let Some(input) = self.ready() else {
            return;
        };
        let deadline = self.expires.min(Instant::now() + WORKER_KEY_TIMEOUT);
        let result = match search(&input, deadline) {
            Err(outcome) => Scan::Finished(None, outcome),
            Ok(items) => {
                match items.and_then(|items| {
                    Scoring::new(items, input.started, &input.context, input.fixed.years)
                }) {
                    Some(scoring) => self.score(scoring, input.llm.as_ref()),
                    None => Scan::Finished(None, RefinementOutcome::Unspecified),
                }
            }
        };
        // Start only the computation. A focused frontend still has to poll
        // the current revision before either result can affect the document.
        if let Some(id) = input.segment
            && !self.cancelled()
            && Instant::now() < self.expires
            && let Scan::Finished(text, _) = &result
            && match text {
                Some(text) => *text == kanade_ipc::surface(&input.preedit),
                None => !input.fixed.years,
            }
        {
            input.llm.start_reserved(id);
        }
        let _ = self.reply.try_send(result);
    }

    fn score(&self, mut scoring: Scoring, llm: &(dyn Rerank + Sync)) -> Scan {
        loop {
            match scoring.advance(llm, || self.cancelled()) {
                Scan::Waiting => {
                    let (id, _) = scoring
                        .work
                        .as_ref()
                        .expect("waiting for a submitted score");
                    llm.wait_for_score(*id, scoring.deadline(), &self.cancelled);
                }
                finished => return finished,
            }
        }
    }
}

pub(crate) struct Worker {
    binary: PathBuf,
    /// Where the profile of a search is created; the system's directory for
    /// temporary files when none is named.
    scratch: Option<PathBuf>,
    jobs: Option<Arc<Queue>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn new(binary: &Path) -> Self {
        Self {
            binary: binary.to_owned(),
            scratch: None,
            jobs: None,
            thread: None,
        }
    }

    /// Creates the profiles of later searches under `directory`.
    pub(crate) fn keep_profiles_in(&mut self, directory: PathBuf) {
        self.stop();
        self.scratch = Some(directory);
    }

    pub(crate) fn stop(&mut self) {
        self.jobs.take();
    }

    // Set up the receiver when settings change. No process or profile is
    // created here, and the first key never has to create a thread.
    pub(crate) fn listen(&mut self) {
        // Replacing a waiting request does not send another wakeup, so it
        // cannot detect a receiver lost while the slot was occupied.
        if self.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            self.jobs = None;
            self.thread = None;
        }
        if self.jobs.is_none() {
            // A previous probe may still be starting up after a settings
            // change. Do not join it or start a second thread beside it.
            if self.thread.is_some() {
                return;
            }
            let (tx, requests) = Requests::channel();
            let binary = self.binary.clone();
            let scratch = self.scratch.clone();
            let Ok(thread) = std::thread::Builder::new()
                .name(diagnostics::Thread::SENTENCE_SEARCH.into())
                .spawn(move || run(&binary, scratch.as_deref(), requests, IDLE))
            else {
                return;
            };
            self.thread = Some(thread);
            self.jobs = Some(tx);
        }
    }

    pub(crate) fn note_input(&self) {
        if let Some(jobs) = &self.jobs
            && let Ok(mut last) = jobs.last_input.try_lock()
            && last.replace(Instant::now()).is_none()
        {
            // One outstanding signal suffices even when a search is queued.
            let _ = jobs.ready.try_send(());
        }
    }

    pub(super) fn submit(
        &mut self,
        preedit: &Preedit,
        pending: &Pending,
        policy: Preview,
        llm: Arc<dyn Rerank + Sync>,
    ) -> Option<Ticket> {
        self.listen();
        let input = Arc::new(Input {
            preedit: preedit.clone(),
            segment: pending.segment,
            context: pending.context.clone(),
            fixed: pending.fixed(),
            policy,
            started: pending.started,
            llm,
        });
        let (reply, result) = mpsc::sync_channel(1);
        let (cancel, cancelled) = mpsc::sync_channel(0);
        let request = Request {
            input: Arc::downgrade(&input),
            expires: pending.started + Duration::from_millis(limits::RESULT_TTL_MS),
            reply,
            cancelled,
        };
        match self.jobs.as_ref()?.try_send(request) {
            Ok(()) => Some(Ticket {
                input,
                cancel: Some(cancel),
                result,
            }),
            Err(TrySendError::Full(_)) => None,
            Err(TrySendError::Disconnected(_)) => {
                self.stop();
                None
            }
        }
    }
}

/// Starts a search worker on a profile of its own, which is removed when
/// the worker is let go. A process that is ended from outside removes
/// nothing, so the profile is created where its owner looks for leftovers.
fn open(binary: &Path, scratch: Option<&Path>) -> kanade_mozc::Result<(Mozc, tempfile::TempDir)> {
    let profile = match scratch {
        Some(directory) => {
            std::fs::create_dir_all(directory)?;
            tempfile::tempdir_in(directory)?
        }
        None => tempfile::tempdir()?,
    };
    let mozc = Mozc::start_probe(binary, profile.path())?;
    Ok((mozc, profile))
}

// A single wakeup covers both activity and work. A preparation signal never
// occupies the request slot or replaces an acknowledged conversion.
struct Queue {
    ready: SyncSender<()>,
    pending: Mutex<Option<Request>>,
    last_input: Mutex<Option<Instant>>,
}

impl Queue {
    fn try_send(&self, request: Request) -> Result<(), TrySendError<()>> {
        let mut slot = self
            .pending
            .lock()
            .map_err(|_| TrySendError::Disconnected(()))?;
        if let Some(old) = slot.as_ref() {
            if old.input.strong_count() != 0 {
                if Instant::now() < old.expires {
                    return Err(TrySendError::Full(()));
                }
                let _ = old
                    .reply
                    .try_send(Scan::Finished(None, RefinementOutcome::TimedOut));
            }
        } else if let Err(error @ TrySendError::Disconnected(_)) = self.ready.try_send(()) {
            return Err(error);
        }
        *slot = Some(request);
        Ok(())
    }
}

struct Requests {
    jobs: Receiver<()>,
    // A disconnected channel still yields queued signals. Do not restart
    // the process for one of them after the owner has disabled searches.
    owner: Weak<Queue>,
}

impl Requests {
    fn channel() -> (Arc<Queue>, Self) {
        let (ready, jobs) = mpsc::sync_channel(1);
        let tx = Arc::new(Queue {
            ready,
            pending: Mutex::new(None),
            last_input: Mutex::new(None),
        });
        let owner = Arc::downgrade(&tx);
        (tx, Self { jobs, owner })
    }

    fn stopped(&self) -> bool {
        self.owner.strong_count() == 0
    }

    #[cfg(test)]
    fn next<T>(&self, process: &mut Option<T>, idle: Duration) -> Option<Request> {
        self.next_with_start(process, idle, || None)
    }

    fn next_with_start<T>(
        &self,
        process: &mut Option<T>,
        idle: Duration,
        mut start: impl FnMut() -> Option<T>,
    ) -> Option<Request> {
        // Count only completed searches, warm starts and eligible input.
        // Discarded requests cannot extend the idle period.
        let mut since = Instant::now();
        loop {
            if process.is_some() {
                match self.jobs.recv_timeout(idle.saturating_sub(since.elapsed())) {
                    Ok(()) => {}
                    Err(RecvTimeoutError::Timeout) => {
                        // Drop Mozc before its profile. Keep the receiver so
                        // a request arriving during cleanup is not lost.
                        *process = None;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return None,
                }
            } else {
                self.jobs.recv().ok()?;
            }
            let request = self.owner.upgrade()?.pending.lock().ok()?.take();
            let activity = self.owner.upgrade()?.last_input.lock().ok()?.take();
            if self.stopped() {
                return None;
            }
            let request = request.filter(|request| request.ready().is_some());
            if let Some(at) = activity {
                since = since.max(at);
            }
            if process.is_none()
                && (request.is_some() || activity.is_some_and(|at| at.elapsed() < idle))
            {
                *process = start();
                since = Instant::now();
            }
            if request.is_some() {
                return request;
            }
        }
    }

    fn explore(&self, request: &Request, backend: &mut impl ConversionEngine) {
        request.execute(|input, deadline| {
            backend.set_deadline(Some(deadline));
            let proposal = backend.set_privacy(Privacy::Normal).map(|()| {
                alternatives(
                    backend,
                    &input.preedit,
                    &input.context,
                    input.fixed,
                    &input.policy,
                    Some(CLEANUP_TIMEOUT),
                    || {
                        (Instant::now() < deadline && !self.stopped() && !request.cancelled())
                            .then_some(())
                    },
                )
            });
            backend.set_deadline(None);
            if Instant::now() >= deadline {
                Err(RefinementOutcome::TimedOut)
            } else if !backend.healthy() || self.stopped() {
                Err(RefinementOutcome::Unavailable)
            } else {
                proposal.map_err(|_| RefinementOutcome::Unavailable)
            }
        });
    }
}

fn run(binary: &Path, scratch: Option<&Path>, requests: Requests, idle: Duration) {
    let mut process = None;
    let mut retry_at = Instant::now();
    while let Some(request) = requests.next_with_start(&mut process, idle, || {
        if Instant::now() < retry_at {
            return None;
        }
        let process = open(binary, scratch).ok();
        if process.is_none() {
            diagnostics::record(diagnostics::Event::ProbeCallFailed);
            retry_at = Instant::now() + RETRY_DELAY;
        }
        process
    }) {
        let Some((backend, _profile)) = &mut process else {
            let _ = request
                .reply
                .try_send(Scan::Finished(None, RefinementOutcome::Unavailable));
            continue;
        };
        if requests.stopped() {
            break;
        }
        requests.explore(&request, backend);
        if !backend.healthy() {
            process = None;
            retry_at = Instant::now() + RETRY_DELAY;
        }
    }
}

#[cfg(test)]
mod pipeline;

#[cfg(test)]
mod tests {
    use super::super::{TEST_POLICY, search};
    use super::*;
    use kanade_ipc::{self as ipc, Key, Segment, SpecialKey};
    use kanade_mozc::{FocusCandidate, Result, SessionId, Snapshot};

    fn entries(directory: &Path) -> usize {
        std::fs::read_dir(directory).map_or(0, Iterator::count)
    }
    #[test]
    fn a_profile_is_created_where_it_is_told_and_removed_with_its_worker() {
        let temp = tempfile::tempdir().unwrap();
        let scratch = temp.path().join("probe");
        // A worker that cannot be started leaves nothing behind.
        let absent = temp.path().join("absent-worker");
        assert!(open(&absent, Some(&scratch)).is_err());
        assert!(scratch.is_dir());
        assert_eq!(entries(&scratch), 0);
    }
    #[test]
    #[ignore = "requires the locked Mozc worker"]
    fn the_profile_of_a_search_is_kept_under_the_named_directory() {
        let temp = tempfile::tempdir().unwrap();
        let scratch = temp.path().join("probe");
        let (mozc, profile) = open(&kanade_mozc::default_worker(), Some(&scratch)).unwrap();
        assert!(profile.path().starts_with(&scratch));
        assert_eq!(entries(&scratch), 1);
        // Let go in this order, as the search thread does: the worker
        // first, then the profile it held open.
        drop(mozc);
        drop(profile);
        assert_eq!(entries(&scratch), 0);
    }

    const WAIT: Duration = Duration::from_secs(10);

    fn pending(expires: Instant) -> Pending {
        Pending {
            revision: Default::default(),
            candidate_revision: 0,
            started: expires - Duration::from_millis(limits::RESULT_TTL_MS),
            segment: None,
            context: String::new(),
            year: None,
            learned: None,
            search: None,
            inline: None,
        }
    }

    fn model() -> Arc<dyn Rerank + Sync> {
        Arc::new(pipeline::Model::default())
    }

    fn submit(worker: &mut Worker, expires: Instant) -> Ticket {
        let preedit = Preedit {
            segments: vec![kanade_ipc::Segment {
                reading: "かな".into(),
                value: "仮名".into(),
                focused: true,
                value_utf16: 2,
            }],
            cursor_utf16: 2,
        };
        worker
            .submit(
                &preedit,
                &pending(expires),
                super::super::TEST_POLICY,
                model(),
            )
            .unwrap()
    }

    #[test]
    fn a_preparation_signal_uses_no_request_slot_or_conversion_deadline() {
        let (tx, requests) = Requests::channel();
        let mut worker = Worker::new(Path::new("unused"));
        worker.jobs = Some(tx);
        worker.note_input();
        worker.note_input();
        let mut process = None;
        let mut ticket = None;
        let request = requests
            .next_with_start(&mut process, IDLE, || {
                // A real request while the background start is in progress.
                worker.note_input();
                ticket = Some(submit(&mut worker, Instant::now() + WAIT));
                Some(())
            })
            .unwrap();
        assert!(process.is_some());
        assert!(request.ready().is_some());
        assert!(matches!(ticket.unwrap().poll(), Scan::Waiting));
    }

    #[test]
    fn a_preparation_signal_survives_a_full_queue_without_replacing_the_search() {
        let (tx, requests) = Requests::channel();
        let mut worker = Worker::new(Path::new("unused"));
        worker.jobs = Some(tx);
        for before in [true, false] {
            if before {
                worker.note_input();
            }
            let ticket = submit(&mut worker, Instant::now() + WAIT);
            worker.note_input();
            let request = requests.next(&mut Some(()), IDLE).unwrap();
            assert!(request.ready().is_some());
            assert!(matches!(ticket.poll(), Scan::Waiting));
        }
        worker.note_input();
        worker.stop();
        assert!(
            requests
                .next_with_start(&mut None::<()>, IDLE, || panic!("stopped"))
                .is_none()
        );
    }

    #[test]
    fn a_live_request_keeps_its_slot_but_an_expired_one_can_be_replaced() {
        let (tx, requests) = Requests::channel();
        let mut worker = Worker::new(Path::new("unused"));
        worker.jobs = Some(tx);
        let expired = submit(&mut worker, Instant::now());
        let latest = submit(&mut worker, Instant::now() + WAIT);
        assert!(matches!(
            expired.poll(),
            Scan::Finished(None, RefinementOutcome::TimedOut)
        ));
        assert!(
            worker
                .submit(
                    &Preedit::default(),
                    &pending(Instant::now() + WAIT),
                    TEST_POLICY,
                    model()
                )
                .is_none()
        );
        let request = requests.next(&mut None::<()>, IDLE).unwrap();
        assert!(
            request
                .reply
                .send(Scan::Finished(None, RefinementOutcome::Unspecified))
                .is_ok()
        );
        assert!(matches!(
            latest.poll(),
            Scan::Finished(None, RefinementOutcome::Unspecified)
        ));
    }

    fn lose_receiver(worker: &mut Worker) -> Ticket {
        let (tx, requests) = Requests::channel();
        worker.jobs = Some(tx);
        let queued = submit(worker, Instant::now() + WAIT);
        let thread = std::thread::spawn(move || drop(requests));
        let until = Instant::now() + WAIT;
        while !thread.is_finished() {
            assert!(Instant::now() < until);
            std::thread::yield_now();
        }
        worker.thread = Some(thread);
        queued
    }

    #[test]
    fn losing_the_receiver_with_a_request_waiting_does_not_strand_the_next_search() {
        let temp = tempfile::tempdir().unwrap();
        let scratch = temp.path().join("probe");
        let mut worker = Worker::new(&temp.path().join("absent-worker"));
        worker.keep_profiles_in(scratch.clone());
        // The waiting conversion has been abandoned, so replacing the slot
        // alone would succeed even though nobody will take it.
        drop(lose_receiver(&mut worker));
        let next = submit(&mut worker, Instant::now() + WAIT);
        assert!(matches!(
            next.result.recv_timeout(WAIT),
            Ok(Scan::Finished(None, RefinementOutcome::Unavailable))
        ));
        // The replacement thread tried to start its worker.
        assert!(scratch.is_dir());
        worker.stop();
        worker.thread.take().unwrap().join().unwrap();
    }

    #[test]
    #[ignore = "requires the locked Mozc worker"]
    fn a_replacement_answers_even_when_the_lost_receiver_had_a_live_request() {
        let scratch = tempfile::tempdir().unwrap();
        let mut worker = Worker::new(&kanade_mozc::default_worker());
        worker.keep_profiles_in(scratch.path().to_owned());
        let queued = lose_receiver(&mut worker);
        let next = submit(&mut worker, Instant::now() + WAIT);
        assert!(matches!(
            queued.poll(),
            Scan::Finished(None, RefinementOutcome::Unavailable)
        ));
        assert!(matches!(
            next.result.recv_timeout(WAIT),
            Ok(Scan::Finished(
                _,
                RefinementOutcome::Unspecified | RefinementOutcome::Evaluated
            ))
        ));
        worker.stop();
        worker.thread.take().unwrap().join().unwrap();
        assert_eq!(entries(scratch.path()), 0);
    }

    #[derive(Default)]
    struct Script {
        deadline: Option<Instant>,
        cleanup_deadline: Option<Instant>,
        calls: usize,
        deletes: usize,
        pause_at: usize,
        pause: Option<Box<dyn FnOnce()>>,
        focused: usize,
        fragment: bool,
    }

    impl Script {
        fn call(&mut self) {
            self.calls += 1;
            if self.calls == self.pause_at {
                self.pause.take().unwrap()();
            }
        }

        fn snapshot(&self) -> Snapshot {
            let count = if self.fragment { 1 } else { 3 };
            let reading = if self.fragment { "あい" } else { "かな" };
            Snapshot {
                consumed: true,
                converting: true,
                focused_segment: self.focused,
                preedit: Preedit {
                    segments: (0..count)
                        .map(|i| Segment {
                            reading: reading.into(),
                            value: "仮名".into(),
                            focused: i == self.focused,
                            value_utf16: 2,
                        })
                        .collect(),
                    cursor_utf16: 2 * count as u32,
                },
                candidates: ["仮名", "かな"]
                    .map(|value| FocusCandidate {
                        reading: reading.into(),
                        value: value.into(),
                        annotation: String::new(),
                        transliteration: false,
                        history_deletable: false,
                    })
                    .into(),
                ..Default::default()
            }
        }
    }

    impl ConversionEngine for Script {
        fn set_deadline(&mut self, deadline: Option<Instant>) {
            self.deadline = deadline;
        }
        fn create_session(&mut self) -> Result<SessionId> {
            Ok(SessionId::scripted(1))
        }
        fn delete_session(&mut self, _: SessionId) -> Result<()> {
            self.cleanup_deadline = self.deadline;
            self.deletes += 1;
            Ok(())
        }
        fn set_privacy(&mut self, _: Privacy) -> Result<()> {
            Ok(())
        }
        fn restore(&mut self, _: SessionId, reading: &str) -> Result<Snapshot> {
            self.call();
            self.focused = 0;
            self.fragment = reading == "あい";
            Ok(Snapshot::default())
        }
        fn key(&mut self, _: SessionId, key: &Key, _: &str) -> Result<Snapshot> {
            self.call();
            self.focused += usize::from(key.special == SpecialKey::Right as i32);
            Ok(self.snapshot())
        }
        fn reset(&mut self, _: SessionId) -> Result<()> {
            self.call();
            Ok(())
        }
        fn select(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
            Ok(self.snapshot())
        }
        fn add_history(&mut self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn delete_candidate_history(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
            unreachable!()
        }
        fn submit(&mut self, _: SessionId) -> Result<Snapshot> {
            // The live session submits its conversion before handling a
            // printable key while the previous search is still blocked.
            let segments = self.snapshot().preedit.segments;
            Ok(Snapshot {
                consumed: true,
                commit: Some(ipc::Commit {
                    reading: segments.iter().map(|s| s.reading.as_str()).collect(),
                    value: segments.iter().map(|s| s.value.as_str()).collect(),
                    ..Default::default()
                }),
                ..Default::default()
            })
        }
        fn undo_learning(&mut self, _: SessionId) -> Result<()> {
            unreachable!()
        }
        fn sync(&mut self) -> Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn a_reply_at_the_search_deadline_leaves_time_only_to_delete_the_session() {
        let (tx, requests) = Requests::channel();
        let mut worker = Worker::new(Path::new("unused"));
        worker.jobs = Some(tx);
        let ticket = submit(&mut worker, Instant::now() + WAIT);
        let mut request = requests.next(&mut Some(()), IDLE).unwrap();
        let expires = Instant::now() + Duration::from_millis(100);
        request.expires = expires;
        // Restore answered, but by the next cancellation check the search
        // deadline has passed. No conversion should be sent after it.
        let mut backend = Script {
            pause_at: 1,
            pause: Some(Box::new(move || {
                std::thread::sleep(expires.saturating_duration_since(Instant::now()));
            })),
            ..Default::default()
        };
        requests.explore(&request, &mut backend);
        assert!(matches!(
            ticket.poll(),
            Scan::Finished(None, RefinementOutcome::TimedOut)
        ));
        assert_eq!((backend.calls, backend.deletes), (1, 1));
        let cleanup = backend.cleanup_deadline.unwrap();
        assert!(
            cleanup >= expires + CLEANUP_TIMEOUT && cleanup <= Instant::now() + CLEANUP_TIMEOUT
        );
        assert_eq!(backend.deadline, None);
        let next = submit(&mut worker, Instant::now() + WAIT);
        let request = requests.next(&mut Some(()), IDLE).unwrap();
        requests.explore(&request, &mut backend);
        assert_eq!((backend.calls, backend.deletes), (3, 2));
        assert!(matches!(
            next.poll(),
            Scan::Finished(None, RefinementOutcome::Unspecified)
        ));
    }

    #[test]
    fn a_key_repeated_conversion_or_focus_change_leaves_only_cleanup_before_the_latest_search() {
        let typing = Key {
            text: "あ".into(),
            ..Default::default()
        };
        let space = super::super::key(SpecialKey::Space);
        // Hold restore, conversion and the first segment move in turn.
        for (pause_at, key) in [(1, None), (2, Some(typing)), (3, Some(space))] {
            let (tx, requests) = Requests::channel();
            let mut worker = Worker::new(Path::new("unused"));
            worker.jobs = Some(tx);
            let mut live = crate::Engine::new(Script::default(), None);
            let id = live.open(&ipc::Hello::for_input()).unwrap().connection;
            let mut session = live.sessions.remove(&id).unwrap();
            let shown = live.backend.snapshot();
            live.refresh_choices(&mut session, &shown);
            session.snapshot = shown;
            let revision = session.revision;
            let preedit = &session.snapshot.preedit;
            let mut pending = Pending::prepare(&session, "今日は".into(), false).unwrap();
            pending.search = worker.submit(preedit, &pending, TEST_POLICY, model());
            assert!(pending.search.is_some());
            session.sentence = Some(pending);
            live.sessions.insert(id, session);

            let (ready, started) = mpsc::sync_channel(1);
            let (resume, gate) = mpsc::sync_channel(1);
            let thread = std::thread::spawn(move || {
                let mut backend = Script {
                    pause_at,
                    pause: Some(Box::new(move || {
                        ready.send(()).unwrap();
                        gate.recv_timeout(WAIT).unwrap();
                    })),
                    ..Default::default()
                };
                let old = requests.next(&mut Some(()), IDLE).unwrap();
                requests.explore(&old, &mut backend);
                assert_eq!((backend.calls, backend.deletes), (pause_at, 1));
                let latest = requests.next(&mut Some(()), IDLE).unwrap();
                requests.explore(&latest, &mut backend);
                // A complete search uses restore, conversion and two moves.
                assert_eq!((backend.calls, backend.deletes), (pause_at + 4, 2));
            });
            started.recv_timeout(WAIT).unwrap();
            let body = match key {
                Some(key) => ipc::request::Body::Key(ipc::KeyRequest {
                    revision: Some(revision),
                    event_seq: 1,
                    key: Some(key),
                    context: Some(ipc::Context {
                        privacy: Privacy::Normal as i32,
                        ..Default::default()
                    }),
                    passed_through: false,
                }),
                None => ipc::request::Body::Reset(ipc::Reset { context: 2 }),
            };
            live.handle(id, ipc::Request { body: Some(body) }).unwrap();
            assert!(live.sessions[&id].sentence.is_none());
            assert_eq!(live.backend.deletes, 0);
            for _ in 0..8 {
                drop(submit(&mut worker, Instant::now() + WAIT));
            }
            let latest = worker
                .submit(
                    &live.backend.snapshot().preedit,
                    &Pending {
                        context: "今日は".into(),
                        ..self::pending(Instant::now() + WAIT)
                    },
                    TEST_POLICY,
                    model(),
                )
                .unwrap();
            resume.send(()).unwrap();
            assert!(matches!(
                latest.result.recv_timeout(WAIT),
                Ok(Scan::Finished(Some(_), _))
            ));
            thread.join().unwrap();
        }
    }

    #[test]
    fn dropping_a_ticket_during_a_fragment_skips_the_remaining_calls_and_the_other_half() {
        let (tx, requests) = Requests::channel();
        let mut worker = Worker::new(Path::new("unused"));
        worker.jobs = Some(tx);
        let mut probe = Script::default();
        let displayed = probe.snapshot().preedit;
        let _initial = worker
            .submit(
                &displayed,
                &Pending {
                    context: "今日は".into(),
                    ..self::pending(Instant::now() + WAIT)
                },
                TEST_POLICY,
                model(),
            )
            .unwrap();
        let initial = requests.next(&mut Some(()), IDLE).unwrap();
        let input = initial.ready().unwrap();
        let mut proposals = alternatives(
            &mut probe,
            &input.preedit,
            &input.context,
            input.fixed,
            &input.policy,
            None,
            || Some(()),
        )
        .unwrap();
        let proposal = &mut proposals.windows[0];
        let mut lattice = proposal.lattice.take().unwrap();
        lattice.parts = vec![Segment {
            reading: "あいあい".into(),
            value: "仮名".into(),
            ..Default::default()
        }];
        lattice.lists.truncate(1);
        // There is a cut between the two pairs. Cancel during reset,
        // restore or conversion of the first pair, without a wall-clock race.
        for pause_at in 1..=3 {
            let ticket = submit(&mut worker, Instant::now() + WAIT);
            let request = requests.next(&mut Some(()), IDLE).unwrap();
            let mut backend = Script {
                pause_at,
                pause: Some(Box::new(move || drop(ticket))),
                ..Default::default()
            };
            let splits = search::resegment(
                &mut backend,
                SessionId::scripted(1),
                &lattice,
                proposal,
                Instant::now() + WAIT,
                &|| (request.input.strong_count() > 0).then_some(()),
            );
            assert!(splits.is_empty());
            assert_eq!(backend.calls, pause_at);
        }
    }

    #[test]
    fn a_request_arriving_during_idle_cleanup_survives_on_the_same_channel() {
        struct Child(SyncSender<()>, Receiver<()>);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.send(());
                let _ = self.1.recv_timeout(WAIT);
            }
        }
        let (tx, requests) = Requests::channel();
        let mut worker = Worker::new(Path::new("unused"));
        worker.jobs = Some(tx);
        let (closing, started) = mpsc::sync_channel(1);
        let (resume, gate) = mpsc::sync_channel(1);
        let scratch = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir_in(scratch.path()).unwrap();
        let mut process = Some((Child(closing, gate), profile));
        // A queued request can reuse the existing process. Its execution
        // does not run an idle timer on another thread.
        let _active = submit(&mut worker, Instant::now() + WAIT);
        assert!(requests.next(&mut process, IDLE).is_some());
        assert!(process.is_some());
        let thread = std::thread::spawn(move || {
            let next = requests.next(&mut process, Duration::ZERO).unwrap();
            assert!(process.is_none());
            let _ = next
                .reply
                .send(Scan::Finished(None, RefinementOutcome::Unspecified));
        });
        started.recv_timeout(WAIT).unwrap();
        assert_eq!(entries(scratch.path()), 1);
        let ticket = submit(&mut worker, Instant::now() + WAIT);
        resume.send(()).unwrap();
        assert!(matches!(
            ticket.result.recv_timeout(WAIT),
            Ok(Scan::Finished(None, RefinementOutcome::Unspecified))
        ));
        thread.join().unwrap();
        assert_eq!(entries(scratch.path()), 0);
    }

    #[test]
    fn stopping_with_a_queued_request_does_not_start_a_probe() {
        let (tx, requests) = Requests::channel();
        let mut worker = Worker::new(Path::new("unused"));
        worker.jobs = Some(tx);
        let queued = submit(&mut worker, Instant::now() + WAIT);
        worker.stop();
        assert!(requests.next(&mut None::<()>, IDLE).is_none());
        assert!(matches!(
            queued.poll(),
            Scan::Finished(None, RefinementOutcome::Unavailable)
        ));
    }

    #[test]
    fn an_expired_request_does_not_start_a_probe_and_a_failed_start_leaves_no_profile() {
        let temp = tempfile::tempdir().unwrap();
        let scratch = temp.path().join("probe");
        let mut worker = Worker::new(&temp.path().join("absent-worker"));
        worker.keep_profiles_in(scratch.clone());
        let expired = submit(&mut worker, Instant::now());
        assert!(matches!(
            expired.result.recv_timeout(WAIT),
            Ok(Scan::Finished(None, RefinementOutcome::TimedOut))
        ));
        assert!(!scratch.exists());
        let next = submit(&mut worker, Instant::now() + WAIT);
        assert!(matches!(
            next.result.recv_timeout(WAIT),
            Ok(Scan::Finished(None, RefinementOutcome::Unavailable))
        ));
        assert!(scratch.is_dir());
        assert_eq!(entries(&scratch), 0);
        worker.stop();
    }

    #[test]
    #[ignore = "requires the locked Mozc worker"]
    fn idle_and_disabling_ai_release_only_the_search_worker() {
        let temp = tempfile::tempdir().unwrap();
        let scratch = temp.path().join("probe");
        let live = tempfile::tempdir_in(temp.path()).unwrap();
        let binary = kanade_mozc::default_worker();
        let mut engine = crate::Engine::new(Mozc::start(&binary, live.path()).unwrap(), None);
        engine.configure(crate::config::Config {
            llm: true,
            ..Default::default()
        });
        let worker = engine.probe.as_mut().unwrap();
        let (tx, requests) = Requests::channel();
        worker.jobs = Some(tx);
        let root = scratch.clone();
        let thread = std::thread::spawn(move || {
            run(&binary, Some(&root), requests, Duration::from_secs(1));
        });
        // A single segment needs preceding text to be eligible for scoring.
        let preedit = Preedit {
            segments: vec![Segment {
                reading: "こうえん".into(),
                value: "公園".into(),
                focused: true,
                value_utf16: 2,
            }],
            cursor_utf16: 2,
        };
        let search = |worker: &mut Worker| {
            let request = Pending {
                context: "明日は市民ホールで".into(),
                ..pending(Instant::now() + WAIT)
            };
            let ticket = worker
                .submit(&preedit, &request, TEST_POLICY, model())
                .unwrap();
            assert!(matches!(
                ticket.result.recv_timeout(WAIT),
                Ok(Scan::Finished(Some(_), RefinementOutcome::Evaluated))
            ));
            std::fs::read_dir(&scratch)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path()
        };
        // Typing alone, without any search, must release the temporary profile too.
        worker.note_input();
        let limit = Instant::now() + WAIT;
        while entries(&scratch) == 0 && Instant::now() < limit {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(entries(&scratch), 1);
        while entries(&scratch) != 0 && Instant::now() < limit {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(entries(&scratch), 0);
        assert!(engine.backend.running().unwrap());
        let first = search(worker);
        assert!(search(worker) == first);
        let limit = Instant::now() + WAIT;
        while first.exists() && Instant::now() < limit {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(entries(&scratch), 0);
        assert!(engine.backend.running().unwrap());

        // An unusable scratch directory blocks a restart; it must not
        // redirect the search to another profile or end the live process.
        std::fs::remove_dir(&scratch).unwrap();
        std::fs::write(&scratch, []).unwrap();
        let failed = submit(worker, Instant::now() + WAIT);
        assert!(matches!(
            failed.result.recv_timeout(WAIT),
            Ok(Scan::Finished(None, RefinementOutcome::Unavailable))
        ));
        assert!(engine.backend.running().unwrap());
        std::fs::remove_file(&scratch).unwrap();
        std::thread::sleep(RETRY_DELAY);
        assert!(search(worker) != first);

        engine.configure(crate::config::Config {
            llm: false,
            ..Default::default()
        });
        thread.join().unwrap();
        assert_eq!(entries(&scratch), 0);
        assert!(engine.backend.running().unwrap());
    }
}
