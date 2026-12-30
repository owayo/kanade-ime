// SPDX-License-Identifier: MIT
//! Exercise the same ACK, background queue and preview poll as a native client.
use super::{Input, Request as Search, Requests, Worker, alternatives};
use crate::{Engine, config::Config, sentence::TEST_POLICY};
use kanade_ipc::*;
use kanade_llm::{Job, Poll, Rerank, limits};
use kanade_mozc::{ConversionEngine, FocusCandidate, Result, SessionId, Snapshot};
use std::{
    sync::{
        Arc, Mutex,
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

impl Requests {
    fn take(&self) -> Option<Search> {
        self.owner.upgrade()?.pending.lock().ok()?.take()
    }
    fn try_recv(&self) -> Option<Search> {
        self.jobs.try_recv().ok()?;
        self.take()
    }
    fn recv_timeout(&self, timeout: Duration) -> Option<Search> {
        self.jobs.recv_timeout(timeout).ok()?;
        self.take()
    }
}

struct Conversion;

impl ConversionEngine for Conversion {
    fn create_session(&mut self) -> Result<SessionId> {
        Ok(SessionId::scripted(1))
    }
    fn delete_session(&mut self, _: SessionId) -> Result<()> {
        Ok(())
    }
    fn set_privacy(&mut self, _: Privacy) -> Result<()> {
        Ok(())
    }
    fn restore(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
        Ok(Snapshot::default())
    }
    fn key(&mut self, _: SessionId, key: &Key, _: &str) -> Result<Snapshot> {
        let second = key.special == SpecialKey::Right as i32;
        let mut snapshot = Snapshot {
            converting: true,
            consumed: true,
            focused_segment: usize::from(second),
            ..Default::default()
        };
        for (reading, value) in [("かいは、", "会は、"), ("あめ。", "雨。")] {
            snapshot.preedit.segments.push(Segment {
                reading: reading.into(),
                value: value.into(),
                focused: snapshot.preedit.segments.len() == snapshot.focused_segment,
                value_utf16: utf16_len(value),
            });
        }
        let choices = if second {
            ["雨。", "飴。"]
        } else {
            ["会は、", "回は、"]
        };
        for value in choices {
            snapshot.candidates.push(FocusCandidate {
                value: value.into(),
                reading: snapshot.preedit.segments[snapshot.focused_segment]
                    .reading
                    .clone(),
                annotation: String::new(),
                transliteration: false,
                history_deletable: false,
            });
        }
        Ok(snapshot)
    }
    fn select(&mut self, id: SessionId, _: &str) -> Result<Snapshot> {
        self.key(id, &Key::default(), "")
    }
    fn add_history(&mut self, _: &str, _: &str) -> Result<()> {
        unreachable!()
    }
    fn delete_candidate_history(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
        unreachable!()
    }
    fn submit(&mut self, _: SessionId) -> Result<Snapshot> {
        unreachable!()
    }
    fn reset(&mut self, _: SessionId) -> Result<()> {
        Ok(())
    }
    fn undo_learning(&mut self, _: SessionId) -> Result<()> {
        unreachable!()
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Trace {
    search: Option<Instant>,
    found: Option<Instant>,
    started: Vec<Instant>,
    counts: Vec<usize>,
    finished: Vec<Instant>,
    takes: usize,
    cancelled: usize,
    promoted: Vec<u64>,
}

#[derive(Clone, Default)]
pub(super) struct Model {
    trace: Arc<Mutex<Trace>>,
    delay: Duration,
    keep_original: bool,
    pending: Option<SyncSender<()>>,
}

impl Model {
    fn search(&self, input: &Input, _: Instant) -> super::Answer {
        self.trace.lock().unwrap().search = Some(Instant::now());
        thread::sleep(self.delay.min(Duration::from_millis(20)));
        let proposals = alternatives(
            &mut Conversion,
            &input.preedit,
            &input.context,
            input.fixed,
            &input.policy,
            None,
            || Some(()),
        );
        self.trace.lock().unwrap().found = Some(Instant::now());
        Ok(proposals)
    }
}

impl Rerank for Model {
    fn start_reserved(&self, id: u64) {
        self.trace.lock().unwrap().promoted.push(id);
    }
    fn submit(&self, job: Job) -> Option<u64> {
        let mut trace = self.trace.lock().unwrap();
        trace.started.push(Instant::now());
        trace.counts.push(job.candidates.len());
        Some(trace.started.len() as u64)
    }
    fn take(&self, id: u64) -> Poll {
        let mut trace = self.trace.lock().unwrap();
        trace.takes += 1;
        if trace.started[id as usize - 1].elapsed() < self.delay {
            if let Some(pending) = &self.pending {
                let _ = pending.try_send(());
            }
            return Poll::Pending;
        }
        // The synthetic score is ready at its deadline, even if the consumer
        // only asks for it later. Include that wait in time to display.
        let ready = trace.started[id as usize - 1] + self.delay;
        trace.finished.push(ready);
        let mut scores = vec![Some(-40.0); trace.counts[id as usize - 1]];
        if let Some(best) = scores.get_mut(usize::from(!self.keep_original)) {
            *best = Some(0.0);
        }
        Poll::Ready(scores)
    }
    fn cancel(&self, _: u64) {
        self.trace.lock().unwrap().cancelled += 1;
    }
}

struct Fixture {
    engine: Engine<Conversion>,
    connection: u64,
    ack: request::Body,
    poll: request::Body,
    interval: Duration,
}

impl Fixture {
    fn add_segment_reservation(&mut self) {
        // The two-window fixture contains punctuation, so its reading is
        // eligible for sentence scoring only. Supply a segment ticket here.
        let session = self.engine.sessions.get_mut(&self.connection).unwrap();
        session.sentence.as_mut().unwrap().segment = Some(100);
    }

    fn new(model: Model) -> (Self, Requests) {
        let mut engine = Engine::new(Conversion, None);
        engine.set_preview(TEST_POLICY);
        engine.set_reranker(Some(Box::new(model)));
        engine.configure(Config {
            learning: true,
            llm: true,
            ..Config::default()
        });
        let (tx, rx) = Requests::channel();
        let mut worker = Worker::new(std::path::Path::new("synthetic"));
        worker.jobs = Some(tx);
        engine.probe = Some(worker);
        let connection = engine.open(&Hello::for_input()).unwrap().connection;
        let request = request::Body::Key(KeyRequest {
            revision: Some(engine.sessions[&connection].revision),
            event_seq: 1,
            key: Some(Key {
                text: "あ".into(),
                ..Default::default()
            }),
            context: Some(Context {
                privacy: Privacy::Normal as i32,
                app: "org.example.Editor".into(),
                preceding_text: "今日は".into(),
                surrounding_available: true,
            }),
            passed_through: false,
        });
        let response = engine
            .handle(
                connection,
                Request {
                    body: Some(request),
                },
            )
            .unwrap()
            .unwrap();
        let Some(response::Body::Key(reply)) = response.body else {
            panic!("expected a conversion");
        };
        let page = reply.candidates.unwrap();
        assert!(page.refinement_pending);
        let ack = request::Body::Ack(Ack {
            revision: reply.revision,
            event_seq: reply.event_seq,
            applied: true,
        });
        let poll = request::Body::Poll(CandidatePoll {
            revision: reply.revision,
            candidate_revision: page.candidate_revision,
            preview_event_seq: Some(reply.event_seq + 1),
        });
        let interval = Duration::from_millis(u64::from(page.poll_interval_ms().unwrap()));
        (
            Self {
                engine,
                connection,
                ack,
                poll,
                interval,
            },
            rx,
        )
    }

    fn send(&mut self, body: request::Body) -> Option<response::Body> {
        self.engine
            .handle(self.connection, Request { body: Some(body) })
            .unwrap()
            .and_then(|r| r.body)
    }

    fn age(&mut self, ms: u64) {
        let session = self.engine.sessions.get_mut(&self.connection).unwrap();
        session.sentence.as_mut().unwrap().started = Instant::now() - Duration::from_millis(ms);
    }

    fn navigate(&mut self) {
        let request = request::Body::Key(KeyRequest {
            revision: Some(self.engine.sessions[&self.connection].revision),
            event_seq: 2,
            key: Some(Key {
                special: SpecialKey::Down as i32,
                ..Default::default()
            }),
            context: Some(Context {
                privacy: Privacy::Normal as i32,
                app: "org.example.Editor".into(),
                ..Default::default()
            }),
            passed_through: false,
        });
        assert!(matches!(self.send(request), Some(response::Body::Key(_))));
        assert!(self.engine.sessions[&self.connection].manual);
    }
}

#[test]
fn only_a_successful_ack_starts_one_search_without_a_poll() {
    let (mut f, requests) = Fixture::new(Model::default());
    assert!(requests.try_recv().is_none());
    assert!(matches!(f.send(f.poll.clone()), Some(response::Body::Candidates(u)) if u.pending));
    assert!(requests.try_recv().is_none());
    assert!(f.send(f.ack.clone()).is_none());
    let _search = requests.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(f.send(f.ack.clone()).is_none());
    assert!(requests.try_recv().is_none());

    let (mut f, requests) = Fixture::new(Model::default());
    let request::Body::Ack(mut ack) = f.ack else {
        unreachable!()
    };
    ack.applied = false;
    let request = Request {
        body: Some(request::Body::Ack(ack)),
    };
    assert!(matches!(
        f.engine.handle(f.connection, request),
        Err(failure::Code::Unavailable)
    ));
    assert!(requests.try_recv().is_none());
}

#[test]
fn a_pending_sentence_rechecks_privacy_at_ack_and_poll() {
    for privacy in [Privacy::Private, Privacy::Unknown] {
        // Keep the page and its revisions valid to isolate the second privacy
        // check from the one that decides whether to prepare a sentence.
        let (mut f, requests) = Fixture::new(Model::default());
        f.engine.sessions.get_mut(&f.connection).unwrap().privacy = privacy;
        assert!(f.send(f.ack.clone()).is_none());
        assert!(requests.try_recv().is_none());

        let (mut f, requests) = Fixture::new(Model::default());
        assert!(f.send(f.ack.clone()).is_none());
        let queued = requests.try_recv().unwrap();
        f.engine.sessions.get_mut(&f.connection).unwrap().privacy = privacy;
        assert!(matches!(
            f.send(f.poll.clone()),
            Some(response::Body::Candidates(update)) if !update.pending && update.candidates.is_none()
        ));
        queued.execute(|_, _| panic!("the protected conversion must not reach the probe"));
    }
}

fn worker(requests: Requests, model: Model) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let request = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        request.execute(|input, deadline| model.search(input, deadline));
    })
}

#[test]
fn an_unchanged_sentence_starts_the_reserved_segment_before_a_poll() {
    for scored in [false, true] {
        let model = Model {
            keep_original: true,
            ..Default::default()
        };
        let (mut f, requests) = Fixture::new(model.clone());
        f.add_segment_reservation();
        f.send(f.ack.clone());
        let queued = requests.try_recv().unwrap();
        queued.execute(|input, deadline| {
            if scored {
                model.search(input, deadline)
            } else {
                Ok(None)
            }
        });
        assert_eq!(model.trace.lock().unwrap().promoted, [100]);
        let session = &f.engine.sessions[&f.connection];
        assert_eq!(session.last_seq(), 1);
        assert!(session.pending.is_none() && !session.snapshot.synthetic_preview);
    }
}

#[test]
fn immediate_and_delayed_scores_finish_both_windows_before_the_first_poll() {
    for delay in [Duration::ZERO, Duration::from_millis(20)] {
        let model = Model {
            delay,
            ..Model::default()
        };
        let (mut f, requests) = Fixture::new(model.clone());
        f.add_segment_reservation();
        let background = worker(requests, model.clone());
        assert!(f.send(f.ack.clone()).is_none());
        background.join().unwrap();
        {
            let trace = model.trace.lock().unwrap();
            assert_eq!(trace.finished.len(), 2);
            assert!(trace.promoted.is_empty());
            assert_eq!(trace.started.len(), 2);
            assert!(trace.started[1] >= trace.finished[0]);
            if delay.is_zero() {
                assert_eq!(trace.takes, 2);
            } else {
                assert!((3..100).contains(&trace.takes));
            }
        }
        let session = &f.engine.sessions[&f.connection];
        assert_eq!(session.last_seq(), 1);
        assert!(session.pending.is_none() && !session.snapshot.synthetic_preview);
        let Some(response::Body::Key(reply)) = f.send(f.poll.clone()) else {
            panic!("the first poll must carry the completed preview");
        };
        assert!(surface(reply.preedit.as_ref().unwrap()) == "回は、飴。");
        assert!(f.engine.sessions[&f.connection].pending.is_some());
        assert!(
            matches!(f.send(f.poll.clone()), Some(response::Body::Key(retry)) if retry == reply)
        );
        let ack = request::Body::Ack(Ack {
            revision: reply.revision,
            event_seq: reply.event_seq,
            applied: true,
        });
        assert!(f.send(ack).is_none());
        assert!(f.engine.sessions[&f.connection].pending.is_none());
    }
}

#[test]
fn a_late_ack_keeps_the_original_deadlines_and_expired_answers_are_discarded() {
    let model = Model::default();
    let (mut f, requests) = Fixture::new(model.clone());
    f.age(crate::sentence::SCAN_START_MS + 1);
    f.send(f.ack.clone());
    let request = requests.try_recv().unwrap();
    request.execute(|input, deadline| model.search(input, deadline));
    assert_eq!(model.trace.lock().unwrap().finished.len(), 1);
    f.age(limits::RESULT_TTL_MS + 1);
    assert!(
        matches!(f.send(f.poll.clone()), Some(response::Body::Candidates(u))
        if !u.pending && u.refinement_outcome() == RefinementOutcome::TimedOut)
    );
    assert!(!f.engine.sessions[&f.connection].snapshot.synthetic_preview);

    let (mut f, requests) = Fixture::new(Model::default());
    f.age(limits::RESULT_TTL_MS + 1);
    f.send(f.ack.clone());
    assert!(requests.try_recv().is_none());
}

#[test]
fn navigation_and_exclusion_cancel_an_active_score_without_another_poll() {
    for manual in [true, false] {
        let (tx, rx) = mpsc::sync_channel(1);
        let model = Model {
            delay: Duration::MAX,
            pending: Some(tx),
            ..Model::default()
        };
        let (mut f, requests) = Fixture::new(model.clone());
        let background = worker(requests, model.clone());
        f.send(f.ack.clone());
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        if manual {
            f.navigate();
        } else {
            let mut config = f.engine.settings.clone();
            config
                .learning_excluded_apps
                .push("org.example.Editor".into());
            f.engine.configure(config);
        }
        background.join().unwrap();
        let trace = model.trace.lock().unwrap();
        assert_eq!(trace.cancelled, 1);
        assert_eq!(trace.started.len(), 1);
        drop(trace);
        assert!(
            matches!(f.send(f.poll.clone()), Some(response::Body::Candidates(u))
            if !u.pending && u.candidates.is_none())
        );
    }
}

#[test]
fn a_completed_result_cannot_override_manual_navigation() {
    let model = Model::default();
    let (mut f, requests) = Fixture::new(model.clone());
    f.send(f.ack.clone());
    requests
        .try_recv()
        .unwrap()
        .execute(|input, deadline| model.search(input, deadline));
    assert_eq!(model.trace.lock().unwrap().finished.len(), 2);
    f.navigate();
    assert!(matches!(f.send(f.poll.clone()), Some(response::Body::Candidates(u)) if !u.pending));
    assert!(!f.engine.sessions[&f.connection].snapshot.synthetic_preview);
}

/// Use the native polling interval and treat receipt of the preview as
/// display by the synthetic frontend. Report durations and counts only.
#[test]
#[ignore = "synthetic timing comparison, run with --ignored --nocapture"]
fn benchmark_sentence_pipeline() {
    // 240 ms lets the first score finish before the 350 ms cutoff only
    // when the two earlier stages do not each wait for the next poll.
    // The final case must expire, even with a dedicated runner.
    for delay_ms in [0, 85, 240, 360, limits::RESULT_TTL_MS + 1] {
        let model = Model {
            delay: Duration::from_millis(delay_ms),
            ..Model::default()
        };
        let (mut f, requests) = Fixture::new(model.clone());
        let background = worker(requests, model.clone());
        let started = f.engine.sessions[&f.connection]
            .sentence
            .as_ref()
            .unwrap()
            .started;
        let ack = Instant::now();
        f.send(f.ack.clone());
        let mut polls = 0;
        let display = loop {
            thread::sleep(f.interval);
            polls += 1;
            match f.send(f.poll.clone()) {
                Some(response::Body::Candidates(u)) if u.pending => continue,
                Some(response::Body::Key(_)) => break Some(Instant::now()),
                Some(response::Body::Candidates(u))
                    if u.refinement_outcome() == RefinementOutcome::TimedOut =>
                {
                    assert!(started.elapsed() >= Duration::from_millis(limits::RESULT_TTL_MS));
                    break None;
                }
                _ => panic!("expected a preview or expiry"),
            }
        };
        background.join().unwrap();
        let trace = model.trace.lock().unwrap();
        // A busy runner can miss the last poll. Report expiry separately
        // instead of inventing a display time for an unseen preview.
        let Some(display) = display else {
            eprintln!(
                "delay_ms={delay_ms} expired=true polls={polls} takes={} windows={}",
                trace.takes,
                trace.finished.len()
            );
            continue;
        };
        assert!(
            delay_ms < limits::RESULT_TTL_MS,
            "expired preview displayed"
        );
        let total = display.duration_since(ack);
        let ack_search = trace.search.unwrap().duration_since(ack);
        let search_score = trace.started[0].duration_since(trace.found.unwrap());
        let score_display = display.duration_since(*trace.finished.last().unwrap());
        eprintln!(
            "delay_ms={delay_ms} ack_to_search={ack_search:?} search_to_score={search_score:?} score_to_display={score_display:?} ack_to_display={total:?} polls={polls} takes={} windows={}",
            trace.takes,
            trace.finished.len()
        );
    }
}

#[test]
fn stale_polls_leave_the_search_alone_but_reset_and_segment_polls_retire_it() {
    for reset in [false, true] {
        let (mut f, requests) = Fixture::new(Model::default());
        f.send(f.ack.clone());
        let queued = requests.try_recv().unwrap();
        let request::Body::Poll(mut poll) = f.poll.clone() else {
            unreachable!()
        };
        poll.preview_event_seq = None;
        let mut stale = poll;
        stale.candidate_revision += 1;
        f.send(request::Body::Poll(stale));
        assert!(f.engine.sessions[&f.connection].sentence.is_some());
        if reset {
            let context = poll.revision.unwrap().context + 1;
            f.send(request::Body::Reset(Reset { context }));
        } else {
            f.send(request::Body::Poll(poll));
        }
        assert!(f.engine.sessions[&f.connection].sentence.is_none());
        queued.execute(|_, _| panic!("a retired request must not open the probe"));
    }
}
