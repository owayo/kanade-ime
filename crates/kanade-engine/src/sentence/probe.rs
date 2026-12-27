// SPDX-License-Identifier: MIT
//! Explore candidate boundaries without borrowing the live input process or its profile.
use super::{Pending, Proposal, Scan, Scoring, alternatives};
use kanade_ipc::{Preedit, Privacy, RefinementOutcome, WORKER_KEY_TIMEOUT, diagnostics};
use kanade_llm::{Rerank, limits, profile::Preview};
use kanade_mozc::{ConversionEngine, Mozc};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

// Match the inference service's ten-minute grace period between bursts of input.
const IDLE: Duration = Duration::from_secs(600);
const RETRY_DELAY: Duration = Duration::from_secs(1);

type Answer = Result<Option<Vec<Proposal>>, RefinementOutcome>;

struct Input {
    preedit: Preedit,
    context: String,
    years: bool,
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
    // Dropping a pending preview cancels work that hasn't started.
    _input: Arc<Input>,
    // Disconnecting wakes a score wait, including when a session goes away.
    _cancel: SyncSender<()>,
    result: Receiver<Scan>,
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
    fn ready(&self) -> Option<Arc<Input>> {
        let input = self.input.upgrade()?;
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

    fn execute(self, search: impl FnOnce(&Input, Instant) -> Answer) {
        let Some(input) = self.ready() else {
            return;
        };
        let deadline = self.expires.min(Instant::now() + WORKER_KEY_TIMEOUT);
        let result = match search(&input, deadline) {
            Err(outcome) => Scan::Finished(None, outcome),
            Ok(items) => {
                match items.and_then(|items| {
                    Scoring::new(items, input.started, &input.context, input.years)
                }) {
                    Some(scoring) => self.score(scoring, input.llm.as_ref()),
                    None => Scan::Finished(None, RefinementOutcome::Unspecified),
                }
            }
        };
        let _ = self.reply.try_send(result);
    }

    // Rerank exposes only a nonblocking take. Back off while that one job
    // is pending and wake immediately on cancellation. Idle workers sleep
    // on the request channel with no timer.
    fn score(&self, mut scoring: Scoring, llm: &(dyn Rerank + Sync)) -> Scan {
        let cancelled = || matches!(self.cancelled.try_recv(), Err(TryRecvError::Disconnected));
        let mut delay = Duration::from_millis(1);
        loop {
            let previous = scoring.work.as_ref().map(|(id, _)| *id);
            match scoring.advance(llm, cancelled) {
                Scan::Waiting => {
                    if previous != scoring.work.as_ref().map(|(id, _)| *id) {
                        delay = Duration::from_millis(1);
                    }
                    let wait =
                        delay.min(scoring.deadline().saturating_duration_since(Instant::now()));
                    if self.cancelled.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
                        scoring.cancel(llm);
                        return Scan::Finished(None, RefinementOutcome::Unspecified);
                    }
                    delay = (delay * 2).min(Duration::from_millis(8));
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
    jobs: Option<Arc<SyncSender<Request>>>,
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

    pub(super) fn submit(
        &mut self,
        preedit: &Preedit,
        pending: &Pending,
        policy: Preview,
        llm: Arc<dyn Rerank + Sync>,
    ) -> Option<Ticket> {
        if self.jobs.is_none() {
            // A previous probe may still be starting up after a settings
            // change. Do not join it or start a second thread beside it.
            if self
                .thread
                .as_ref()
                .is_some_and(|thread| !thread.is_finished())
            {
                return None;
            }
            let (tx, requests) = Requests::channel();
            let binary = self.binary.clone();
            let scratch = self.scratch.clone();
            let thread = std::thread::Builder::new()
                .name(diagnostics::Thread::SENTENCE_SEARCH.into())
                .spawn(move || run(&binary, scratch.as_deref(), requests, IDLE))
                .ok()?;
            self.thread = Some(thread);
            self.jobs = Some(tx);
        }
        let input = Arc::new(Input {
            preedit: preedit.clone(),
            context: pending.context.clone(),
            years: pending.year.is_some(),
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
                _input: input,
                _cancel: cancel,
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

struct Requests {
    jobs: Receiver<Request>,
    // A disconnected channel still yields queued requests. Do not restart
    // the process for one of them after the owner has disabled searches.
    owner: Weak<SyncSender<Request>>,
}

impl Requests {
    fn channel() -> (Arc<SyncSender<Request>>, Self) {
        let (tx, jobs) = mpsc::sync_channel(1);
        let tx = Arc::new(tx);
        let owner = Arc::downgrade(&tx);
        (tx, Self { jobs, owner })
    }

    fn stopped(&self) -> bool {
        self.owner.strong_count() == 0
    }

    fn next<T>(&self, process: &mut Option<T>, idle: Duration) -> Option<Request> {
        // Start the clock only after the previous search. Discarded jobs
        // must not keep a process alive. Once cold, sleep without a timer.
        let since = Instant::now();
        loop {
            let request = if process.is_some() {
                match self.jobs.recv_timeout(idle.saturating_sub(since.elapsed())) {
                    Ok(request) => request,
                    Err(RecvTimeoutError::Timeout) => {
                        // Drop Mozc before its profile. Keep the receiver so
                        // a request arriving during cleanup is not lost.
                        *process = None;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return None,
                }
            } else {
                self.jobs.recv().ok()?
            };
            if self.stopped() {
                return None;
            }
            if request.ready().is_some() {
                return Some(request);
            }
        }
    }
}

fn run(binary: &Path, scratch: Option<&Path>, requests: Requests, idle: Duration) {
    let mut process = None;
    let mut retry_at = Instant::now();
    while let Some(request) = requests.next(&mut process, idle) {
        if process.is_none() && Instant::now() >= retry_at {
            process = open(binary, scratch).ok();
            if process.is_none() {
                diagnostics::record(diagnostics::Event::ProbeCallFailed);
                retry_at = Instant::now() + RETRY_DELAY;
            }
        }
        let Some((backend, _profile)) = &mut process else {
            let _ = request
                .reply
                .try_send(Scan::Finished(None, RefinementOutcome::Unavailable));
            continue;
        };
        if requests.stopped() {
            break;
        }
        request.execute(|input, deadline| {
            backend.set_deadline(Some(deadline));
            let proposal = backend.set_privacy(Privacy::Normal).map(|()| {
                alternatives(
                    backend,
                    &input.preedit,
                    &input.context,
                    input.years,
                    &input.policy,
                )
            });
            if Instant::now() >= deadline {
                Err(RefinementOutcome::TimedOut)
            } else if !backend.healthy() {
                Err(RefinementOutcome::Unavailable)
            } else {
                proposal.map_err(|_| RefinementOutcome::Unavailable)
            }
        });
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
    use super::*;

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
            context: String::new(),
            year: None,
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
        let search = |worker: &mut Worker| {
            let ticket = submit(worker, Instant::now() + WAIT);
            assert!(
                matches!(ticket.result.recv_timeout(WAIT).unwrap(), Scan::Finished(_, outcome) if !matches!(outcome, RefinementOutcome::TimedOut | RefinementOutcome::Unavailable))
            );
            std::fs::read_dir(&scratch)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path()
        };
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
