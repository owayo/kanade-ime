// SPDX-License-Identifier: MIT
//! Engine contracts for background candidate reordering, with a scripted
//! conversion backend and a scripted reranker. No worker or model is involved.
use kanade_engine::{Engine, config::Config, dates::Date};
use kanade_ipc::*;
use kanade_learn::service::LearningService;
use kanade_llm::{Job, Lattice, Path, Poll, Rerank, SPAN_STEP};
use kanade_session::{
    ConversionEngine, FocusCandidate, PunctuationMethod, Result, SessionId, Snapshot,
};
use std::sync::{Arc, Mutex};

/// How long a test waits for the learning thread when it is not about that
/// wait. Beside many other writers a synced write can outlast the five
/// seconds of a request.
const PATIENT: std::time::Duration = std::time::Duration::from_secs(60);

const APP: &str = "com.apple.TextEdit";
const CONTEXT: &str = "明日は市民ホールで";
const DIGIT_CONTEXT: &str = "昨日は2匹。";

#[derive(Default)]
struct Calls {
    keys: u32,
    selects: Vec<String>,
    submits: u32,
    /// Sessions opened beside a conversion to look for other spellings.
    searches: u32,
}
/// A minimal conversion backend: one composition, fixed candidates per segment.
#[derive(Default)]
struct Backend {
    probe: Option<Box<Backend>>,
    history_first: Option<&'static str>,
    /// Only the live converter knows this dictionary entry.
    registered_last: Option<&'static str>,
    calls: Arc<Mutex<Calls>>,
    reading: String,
    segments: Vec<(String, Vec<&'static str>, usize)>,
    focused: usize,
    converting: bool,
}
fn table(reading: &str) -> Vec<(String, Vec<&'static str>, usize)> {
    let one = |reading: &str, values: Vec<&'static str>| vec![(reading.to_owned(), values, 0)];
    match reading {
        "かめらでとります" => vec![
            ("かめらで".into(), vec!["カメラで"], 0),
            (
                "とります".into(),
                vec!["取ります", "とります", "撮ります"],
                0,
            ),
        ],
        "かめらでとります．" => vec![
            ("かめらで".into(), vec!["カメラで"], 0),
            ("とります.".into(), vec!["取ります．", "撮ります．"], 0),
        ],
        "こうえん" => one(reading, vec!["公園", "講演", "公演", "後援"]),
        "こうえん。" => one(reading, vec!["公園。", "講演。"]),
        "こうえん．" => one("こうえん.", vec!["公園．", "講演．"]),
        "きかん" => one(reading, vec!["期間", "機関"]),
        "きかん。" => vec![
            ("きかん".into(), vec!["期間", "機関"], 0),
            ("。".into(), vec!["。"], 0),
        ],
        "さて、きかん。" => one(reading, vec!["さて、期間。", "さて、機関。"]),
        "やく" => one(reading, vec!["薬", "約", "焼く", "役", "訳"]),
        "かいとう" => one(reading, vec!["回答", "解答", "カイトウ"]),
        "さんびき" => one(reading, vec!["３匹", "三匹"]),
        "こんげつまつ" => one(reading, vec!["今月末", "今月松", "根月末"]),
        "こうえんをきく" => vec![
            ("こうえんを".into(), vec!["公園を", "講演を", "公演を"], 0),
            ("きく".into(), vec!["聞く", "効く", "菊"], 0),
        ],
        "こうえんであそびます" => vec![
            ("こうえんで".into(), vec!["講演で", "公園で", "公演で"], 0),
            ("あそびます".into(), vec!["遊びます", "游びます"], 0),
        ],
        "こうえんをききました" => vec![
            ("こうえんを".into(), vec!["公園を", "講演を", "公演を"], 0),
            ("ききました".into(), vec!["聞きました", "聴きました"], 0),
        ],
        "くるまにのります" => vec![
            ("くるまに".into(), vec!["車に"], 0),
            ("のります".into(), vec!["載ります", "乗ります"], 0),
        ],
        "ざっしにのります" => vec![
            ("ざっしに".into(), vec!["雑誌に"], 0),
            ("のります".into(), vec!["乗ります", "載ります"], 0),
        ],
        // Mozc uses ASCII in the conversion key for a fullwidth comma or period.
        s if s.starts_with("かいは、") || s.starts_with("かいは，") => vec![
            if s.contains('，') {
                ("かいは,".into(), vec!["会は，", "回は，"], 0)
            } else {
                ("かいは、".into(), vec!["会は、", "回は、"], 0)
            },
            if s.ends_with('．') {
                ("あめ.".into(), vec!["雨．", "飴．"], 0)
            } else {
                ("あめ。".into(), vec!["雨。", "飴。"], 0)
            },
        ],
        "あめ." => one(reading, vec!["雨.", "飴."]),
        "こうえんのさんびき" => vec![
            ("こうえんの".into(), vec!["講演の", "公園の"], 0),
            ("さんびき".into(), vec!["さんびき"], 0),
        ],
        "にいだ" => one(reading, vec!["二位だ", "二医だ"]),
        // A number that the converter reads as two unrelated words.
        "はちいちせたい" => vec![
            ("はち".into(), vec!["八", "鉢"], 0),
            ("いち".into(), vec!["市", "一", "位置"], 0),
            ("せたい".into(), vec!["世帯", "世態"], 0),
        ],
        // A transliterated name without the dot between its parts.
        "じょんすみすのうた" => vec![
            ("じょんすみすの".into(), vec!["ジョンスミスの"], 0),
            ("うた".into(), vec!["歌", "唄", "詩"], 0),
        ],
        // A name, an honorific and a polite ending. Beside katakana, weights
        // that learned from encyclopedic text prefer the other spellings.
        "すみすさんです" => vec![
            ("すみす".into(), vec!["スミス", "すみす"], 0),
            (
                "さんです".into(),
                vec!["さんです", "三です", "サンです", "サンデス"],
                0,
            ),
        ],
        "あんなちゃんと" => one(
            reading,
            vec![
                "杏奈ちゃんと",
                "アンナちゃんと",
                "アンナチャンと",
                "安奈ちゃんと",
            ],
        ),
        // One word that only reads like twenty-two.
        "にじゅうに" => one(reading, vec!["二重に", "二十に"]),
        // A key event carries at most 32 bytes of text.
        "にせんいちねんのあめ" => vec![
            ("にせん".into(), vec!["二千"], 0),
            ("いちねんの".into(), vec!["一年の"], 0),
            ("あめ".into(), vec!["雨", "飴"], 0),
        ],
        // A year behind a segment that has choices to score.
        "あめはにせんいちねん" => vec![
            ("あめは".into(), vec!["雨は", "飴は"], 0),
            ("にせん".into(), vec!["二千"], 0),
            ("いちねん".into(), vec!["一年"], 0),
        ],
        other => one(other, vec!["候補一", "候補二"]),
    }
}
impl Backend {
    fn snapshot(&self) -> Snapshot {
        let segments: Vec<Segment> = if self.converting {
            self.segments
                .iter()
                .enumerate()
                .map(|(index, (reading, values, selected))| Segment {
                    reading: reading.clone(),
                    value: values[*selected].into(),
                    focused: index == self.focused,
                    value_utf16: utf16_len(values[*selected]),
                })
                .collect()
        } else if self.reading.is_empty() {
            vec![]
        } else {
            vec![Segment {
                reading: self.reading.clone(),
                value: self.reading.clone(),
                focused: true,
                value_utf16: utf16_len(&self.reading),
            }]
        };
        let candidates = if self.converting {
            let (reading, values, _) = &self.segments[self.focused];
            values
                .iter()
                .enumerate()
                .map(|(index, value)| FocusCandidate {
                    value: (*value).into(),
                    reading: reading.clone(),
                    annotation: match *value {
                        "カイトウ" => "カタカナ".into(),
                        _ => String::new(),
                    },
                    transliteration: false,
                    history_deletable: index == 0,
                })
                .collect()
        } else {
            vec![]
        };
        Snapshot {
            consumed: true,
            preedit: Preedit {
                cursor_utf16: segments.iter().map(|s| s.value_utf16).sum(),
                segments,
            },
            candidates,
            focused_segment: self.focused,
            converting: self.converting,
            ..Default::default()
        }
    }
    fn commit(&mut self) -> Snapshot {
        let words: Vec<Word> = self
            .snapshot()
            .preedit
            .segments
            .iter()
            .map(|s| Word {
                reading: s.reading.clone(),
                value: s.value.clone(),
            })
            .collect();
        let commit = Commit {
            reading: words.iter().map(|w| w.reading.as_str()).collect(),
            value: words.iter().map(|w| w.value.as_str()).collect(),
            words,
            synthetic: false,
            transient: false,
        };
        self.clear();
        Snapshot {
            consumed: true,
            commit: Some(commit),
            ..Default::default()
        }
    }
    fn clear(&mut self) {
        self.reading.clear();
        self.segments.clear();
        self.focused = 0;
        self.converting = false;
    }
}
impl ConversionEngine for Backend {
    fn add_history(&mut self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    fn create_session(&mut self) -> Result<SessionId> {
        if self.converting {
            self.calls.lock().unwrap().searches += 1;
            self.probe = Some(Box::default());
            Ok(SessionId::scripted(2))
        } else {
            Ok(SessionId::scripted(1))
        }
    }
    fn restore(&mut self, id: SessionId, reading: &str) -> Result<Snapshot> {
        assert_eq!(id, SessionId::scripted(2));
        let probe = self.probe.as_mut().unwrap();
        probe.reading = reading.into();
        Ok(probe.snapshot())
    }
    fn delete_session(&mut self, id: SessionId) -> Result<()> {
        if id == SessionId::scripted(2) {
            self.probe = None;
        }
        Ok(())
    }
    fn set_privacy(&mut self, _: Privacy) -> Result<()> {
        Ok(())
    }
    fn key(&mut self, id: SessionId, key: &Key, preceding: &str) -> Result<Snapshot> {
        if id == SessionId::scripted(2) {
            assert!(matches!(preceding, "" | CONTEXT | DIGIT_CONTEXT));
            return self
                .probe
                .as_mut()
                .unwrap()
                .key(SessionId::scripted(1), key, preceding);
        }
        self.calls.lock().unwrap().keys += 1;
        match SpecialKey::try_from(key.special).unwrap() {
            SpecialKey::None if !self.converting => self.reading.push_str(&key.text),
            SpecialKey::Space if !self.converting && !self.reading.is_empty() => {
                self.segments = table(&self.reading);
                if let Some(history) = self.history_first {
                    let list = &mut self.segments[0].1;
                    if let Some(index) = list.iter().position(|&value| value == history) {
                        list[..=index].rotate_right(1);
                    }
                }
                if let Some(entry) = self.registered_last {
                    self.segments.last_mut().unwrap().1.insert(0, entry);
                }
                self.converting = true;
            }
            SpecialKey::Right if self.converting => {
                self.focused = (self.focused + 1).min(self.segments.len() - 1)
            }
            SpecialKey::Tab if self.converting => {
                let (_, choices, selected) = &mut self.segments[self.focused];
                *selected = (*selected + 1) % choices.len();
            }
            SpecialKey::Left if self.converting => self.focused = self.focused.saturating_sub(1),
            SpecialKey::Enter => return Ok(self.commit()),
            SpecialKey::Escape => self.converting = false,
            _ => {}
        }
        Ok(self.snapshot())
    }
    fn select(&mut self, _: SessionId, value: &str) -> Result<Snapshot> {
        self.calls.lock().unwrap().selects.push(value.into());
        let (_, values, selected) = &mut self.segments[self.focused];
        *selected = values
            .iter()
            .position(|v| *v == value)
            .ok_or(kanade_session::Error::StaleCandidate)?;
        Ok(self.snapshot())
    }
    fn delete_candidate_history(&mut self, _: SessionId, _: &str) -> Result<Snapshot> {
        Ok(self.snapshot())
    }
    fn submit(&mut self, _: SessionId) -> Result<Snapshot> {
        self.calls.lock().unwrap().submits += 1;
        Ok(self.commit())
    }
    fn reset(&mut self, id: SessionId) -> Result<()> {
        // Resegmenting a search window must leave the editor's session intact.
        if id == SessionId::scripted(2) {
            self.probe.as_mut().unwrap().clear();
        } else {
            self.clear();
        }
        Ok(())
    }
    fn undo_learning(&mut self, _: SessionId) -> Result<()> {
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Script {
    inputs: u32,
    jobs: Vec<Job>,
    cancelled: Vec<u64>,
    takes: u32,
    /// What `take` answers for every job.
    answer: Option<Poll>,
    /// Index of the candidate preferred by every job taken after the first taken one.
    later: Option<usize>,
    /// The first job taken once `later` is set. It receives `answer`.
    main: Option<u64>,
    /// Spellings that a job prefers when it offers one of them. A job that
    /// offers none prefers its first candidate.
    wanted: Vec<String>,
    refuse: bool,
    /// The model waits for the user in the settings.
    setup_required: bool,
    /// The service waits before it starts a worker again.
    paused: bool,
    /// No worker can run on this machine.
    unsupported: bool,
    /// Jobs offered, including the refused ones.
    offered: u32,
    /// Windows handed over for a search, when searches are served.
    searches: Vec<Lattice>,
    /// What a search finds besides the displayed text.
    found: Option<Vec<FoundPath>>,
}
/// The steps of a scripted path, its score, and its text where that holds
/// more than the spellings.
type FoundPath = (Vec<u16>, f32, Option<String>);
/// Tickets of searches; those of jobs count from one.
const SEARCHES: u64 = 1000;
/// The score that a scripted search gives the displayed text.
const SHOWN: f32 = -20.0;
#[derive(Clone, Default)]
struct Reranker(Arc<Mutex<Script>>);
impl Rerank for Reranker {
    fn note_input(&self) -> bool {
        self.0.lock().unwrap().inputs += 1;
        false
    }
    fn setup_required(&self) -> bool {
        self.0.lock().unwrap().setup_required
    }
    fn paused(&self) -> bool {
        let script = self.0.lock().unwrap();
        script.paused || script.unsupported
    }
    fn unsupported(&self) -> bool {
        self.0.lock().unwrap().unsupported
    }
    fn submit(&self, job: Job) -> Option<u64> {
        let mut script = self.0.lock().unwrap();
        script.offered += 1;
        if script.refuse {
            return None;
        }
        script.jobs.push(job);
        Some(script.jobs.len() as u64)
    }
    fn submit_search(&self, lattice: Lattice) -> Option<u64> {
        let mut script = self.0.lock().unwrap();
        script.found.as_ref()?;
        script.searches.push(lattice);
        Some(SEARCHES + script.searches.len() as u64)
    }
    fn take(&self, id: u64) -> Poll {
        let mut script = self.0.lock().unwrap();
        script.takes += 1;
        if id > SEARCHES {
            let lattice = &script.searches[(id - SEARCHES) as usize - 1];
            let mut paths = vec![Path {
                score: SHOWN,
                text: lattice.shown(),
                steps: vec![0; lattice.segments.len()],
            }];
            for (steps, score, text) in script.found.iter().flatten() {
                let mut path = Path {
                    score: *score,
                    text: String::new(),
                    steps: steps.clone(),
                };
                // A path of another window is not one of this lattice.
                let Some(spellings) = lattice.spellings(&path) else {
                    continue;
                };
                path.text = text.clone().unwrap_or_else(|| spellings.concat());
                if lattice.admits(&path) && path.text != paths[0].text {
                    paths.push(path);
                }
            }
            return Poll::Found(paths);
        }
        if !script.wanted.is_empty() {
            let candidates = &script.jobs[id as usize - 1].candidates;
            let preferred = candidates
                .iter()
                .position(|c| script.wanted.contains(c))
                .unwrap_or(0);
            let mut scores = vec![Some(-40.0); candidates.len()];
            scores[preferred] = Some(0.0);
            return Poll::Ready(scores);
        }
        // The job of the focused segment is of no interest to a test of searches.
        if script.found.is_some() && script.answer.is_none() {
            let count = script.jobs[id as usize - 1].candidates.len();
            return Poll::Ready(vec![Some(-1.0); count]);
        }
        if let Some(preferred) = script.later
            && *script.main.get_or_insert(id) != id
        {
            let count = script.jobs[id as usize - 1].candidates.len();
            let mut scores = vec![Some(-40.0); count];
            scores[preferred.min(count - 1)] = Some(0.0);
            return Poll::Ready(scores);
        }
        script.answer.clone().unwrap_or(Poll::Pending)
    }
    fn cancel(&self, id: u64) {
        self.0.lock().unwrap().cancelled.push(id);
    }
}
impl Reranker {
    fn jobs(&self) -> usize {
        self.0.lock().unwrap().jobs.len()
    }
    fn answer(&self, scores: &[Option<f32>]) {
        self.0.lock().unwrap().answer = Some(Poll::Ready(scores.to_vec()));
    }
    /// Every job clearly prefers one of these spellings, or else what is displayed.
    fn want(&self, spellings: &[&str]) {
        self.0.lock().unwrap().wanted = spellings.iter().map(|s| (*s).to_owned()).collect();
    }
    /// Jobs taken after the next one clearly prefer the candidate at `index`.
    fn later(&self, index: usize) {
        self.0.lock().unwrap().later = Some(index);
    }
    fn cancelled(&self) -> Vec<u64> {
        self.0.lock().unwrap().cancelled.clone()
    }
    /// Serves searches, each finding these paths besides the displayed text.
    fn find(&self, paths: &[(&[u16], f32, Option<&str>)]) {
        self.0.lock().unwrap().found = Some(
            paths
                .iter()
                .map(|(steps, score, text)| (steps.to_vec(), *score, text.map(str::to_owned)))
                .collect(),
        );
    }
}

struct Fixture {
    engine: Engine<Backend>,
    calls: Arc<Mutex<Calls>>,
    llm: Reranker,
    connection: u64,
    revision: Revision,
    seq: u64,
    context: Context,
}
fn settings(llm: bool) -> Config {
    Config {
        llm,
        // Keep normal contexts eligible for the separately consented reranker.
        learning: true,
        emoji_dictionary: false,
        calculated_dates: false,
        ..Config::default()
    }
}
/// Thresholds that the scripted scores of these tests are written against. A
/// new engine starts with those of the registered weights; fixing them here
/// keeps every expectation when other weights are registered.
const POLICY: kanade_llm::profile::Preview = kanade_llm::profile::Preview {
    sentence: 5.0,
    clause: 7.0,
    runner_up: 0.75,
    added: 2.0,
    ending: 1.5,
    rank: 0.75,
    digits_seen: 0.0,
    digits: 3.0,
    shortlist: 6,
    shortlist_cost: 32,
    rounds: 1,
    katakana: 8,
    beam: 0,
    change: 0.0,
    dot: -1.0,
};
fn fixture(config: Config) -> Fixture {
    fixture_with_backend(config, Backend::default(), None)
}
fn fixture_with_backend(
    config: Config,
    backend: Backend,
    learning: Option<LearningService>,
) -> Fixture {
    let calls = backend.calls.clone();
    let mut engine = Engine::new(backend, learning);
    engine.set_preview(POLICY);
    engine.configure(config);
    let llm = Reranker::default();
    engine.set_reranker(Some(Box::new(llm.clone())));
    let welcome = engine.open(&Hello::for_input()).unwrap();
    Fixture {
        engine,
        calls,
        llm,
        connection: welcome.connection,
        revision: Revision {
            connection: welcome.connection,
            context: 1,
            composition: 0,
        },
        seq: 0,
        context: Context {
            privacy: Privacy::Normal as i32,
            preceding_text: CONTEXT.into(),
            app: APP.into(),
            surrounding_available: true,
        },
    }
}
impl Fixture {
    fn request(&self, key: Key) -> Request {
        Request {
            body: Some(request::Body::Key(KeyRequest {
                revision: Some(self.revision),
                event_seq: self.seq + 1,
                key: Some(key),
                context: Some(self.context.clone()),
                passed_through: false,
            })),
        }
    }
    fn send(&mut self, request: Request) -> std::result::Result<KeyReply, failure::Code> {
        match self.engine.handle(self.connection, request)? {
            Some(Response {
                body: Some(response::Body::Key(reply)),
            }) => {
                self.revision = reply.revision.unwrap();
                self.seq = reply.event_seq;
                Ok(reply)
            }
            other => panic!("unexpected response: {}", other.is_some()),
        }
    }
    fn key(&mut self, key: Key) -> KeyReply {
        let request = self.request(key);
        self.send(request).unwrap()
    }
    fn text(&mut self, text: &str) -> KeyReply {
        self.key(Key {
            text: text.into(),
            ..Default::default()
        })
    }
    fn special(&mut self, special: SpecialKey) -> KeyReply {
        self.key(Key {
            special: special as i32,
            ..Default::default()
        })
    }
    fn ack(&mut self, reply: &KeyReply) {
        let response = self
            .engine
            .handle(
                self.connection,
                Request {
                    body: Some(request::Body::Ack(Ack {
                        revision: reply.revision,
                        event_seq: reply.event_seq,
                        applied: true,
                    })),
                },
            )
            .unwrap();
        assert!(response.is_none());
    }
    /// Types a reading, acknowledges it, starts conversion and acknowledges that.
    fn convert(&mut self, reading: &str) -> KeyReply {
        let typed = self.text(reading);
        self.ack(&typed);
        let converted = self.special(SpecialKey::Space);
        self.ack(&converted);
        converted
    }
    fn poll_at(&mut self, revision: Revision, candidate_revision: u64) -> CandidateUpdate {
        match self
            .engine
            .handle(
                self.connection,
                Request {
                    body: Some(request::Body::Poll(CandidatePoll {
                        preview_event_seq: None,
                        revision: Some(revision),
                        candidate_revision,
                    })),
                },
            )
            .unwrap()
        {
            Some(Response {
                body: Some(response::Body::Candidates(update)),
            }) => {
                assert_eq!(update.revision, Some(revision));
                update
            }
            _ => panic!("a poll is always answered with a candidate update"),
        }
    }
    fn poll(&mut self, page: &CandidatePage) -> CandidateUpdate {
        self.poll_at(self.revision, page.candidate_revision)
    }
}
fn values(page: &CandidatePage) -> Vec<&str> {
    page.items.iter().map(|item| item.value.as_str()).collect()
}
fn page(reply: &KeyReply) -> &CandidatePage {
    reply.candidates.as_ref().unwrap()
}

#[test]
fn only_an_enabled_normal_context_signals_activity_and_retries_do_not_repeat_it() {
    for (enabled, privacy, excluded, expected) in [
        (false, Privacy::Normal, false, 0),
        (true, Privacy::Private, false, 0),
        (true, Privacy::Unknown, false, 0),
        (true, Privacy::Password, false, 0),
        (true, Privacy::Normal, true, 0),
        (true, Privacy::Normal, false, 1),
    ] {
        let mut config = settings(enabled);
        if excluded {
            config.learning_excluded_apps.push(APP.into());
        }
        let mut f = fixture(config);
        f.context.privacy = privacy as i32;
        let request = f.request(Key {
            text: "あ".into(),
            ..Default::default()
        });
        if privacy == Privacy::Password {
            assert_eq!(f.send(request).err(), Some(failure::Code::Privacy));
        } else {
            f.send(request.clone()).unwrap();
            f.send(request).unwrap();
        }
        let script = f.llm.0.lock().unwrap();
        assert_eq!(script.inputs, expected);
        assert_eq!(script.offered, 0);
    }
}

#[test]
fn nothing_is_queued_when_disabled_or_outside_a_normal_safe_context() {
    // Disabled by default: no job, no flag, and the list is Mozc's.
    let mut off = fixture(settings(false));
    let reply = off.convert("こうえん");
    assert_eq!(values(page(&reply)), ["公園", "講演", "公演", "後援"]);
    assert!(!page(&reply).refinement_pending);
    assert_eq!(off.llm.jobs(), 0);
    assert!(!Config::default().llm);

    type Edit = fn(&mut Fixture);
    let cases: [(&str, Edit); 11] = [
        ("private", |f| f.context.privacy = Privacy::Private as i32),
        ("unknown", |f| f.context.privacy = Privacy::Unknown as i32),
        ("excluded application", |f| {
            f.engine.configure(Config {
                learning_excluded_apps: vec![APP.into()],
                ..settings(true)
            });
        }),
        ("unknown application", |f| f.context.app.clear()),
        ("missing surrounding text", |f| {
            f.context.surrounding_available = false
        }),
        ("empty context", |f| f.context.preceding_text.clear()),
        ("address in context", |f| {
            f.context.preceding_text = "宛先は you@example.com で".into()
        }),
        ("link in context", |f| {
            f.context.preceding_text = "https://example.com/ を".into()
        }),
        ("credential-like context", |f| {
            f.context.preceding_text = format!("鍵 {}", "k".repeat(40))
        }),
        ("refused by the service", |f| {
            f.llm.0.lock().unwrap().refuse = true
        }),
        ("refused until the settings are set up", |f| {
            let mut script = f.llm.0.lock().unwrap();
            script.refuse = true;
            script.setup_required = true;
        }),
    ];
    for (name, edit) in cases {
        let mut f = fixture(settings(true));
        edit(&mut f);
        let reply = f.convert("こうえん");
        assert_eq!(f.llm.jobs(), 0, "{name}");
        assert!(!page(&reply).refinement_pending, "{name}");
        let expected = match name {
            "refused by the service" => RefinementOutcome::Unavailable,
            "refused until the settings are set up" => RefinementOutcome::SetupRequired,
            _ => RefinementOutcome::Unspecified,
        };
        assert_eq!(page(&reply).refinement_outcome(), expected, "{name}");
        // A poll in such a state is answered cheaply with "nothing".
        let update = f.poll(page(&reply));
        assert!(update.candidates.is_none() && !update.pending, "{name}");
        assert_eq!(f.llm.0.lock().unwrap().takes, 0, "{name}");
    }

    // Password input is refused before any conversion or job.
    let mut f = fixture(settings(true));
    f.context.privacy = Privacy::Password as i32;
    let request = f.request(Key {
        text: "こうえん".into(),
        ..Default::default()
    });
    assert_eq!(f.send(request).err(), Some(failure::Code::Privacy));
    assert_eq!(f.llm.jobs(), 0);

    // A reading that is too short is not sent either.
    let mut f = fixture(settings(true));
    f.convert("こ");
    assert_eq!(f.llm.jobs(), 0);
}

#[test]
fn a_protected_multi_segment_conversion_never_starts_a_sentence_search() {
    for privacy in [Privacy::Private, Privacy::Unknown, Privacy::Normal] {
        let mut config = settings(true);
        if privacy == Privacy::Normal {
            config.learning_excluded_apps.push(APP.into());
        }
        let mut f = fixture(config);
        f.context.privacy = privacy as i32;
        f.engine.set_preview(SEARCHED);
        f.llm.find(&[]);
        let reply = f.convert("こうえんをきく");
        assert_eq!(reply.preedit.as_ref().unwrap().segments.len(), 2);
        assert!(!page(&reply).refinement_pending);
        assert!(matches!(
            preview_poll(&mut f, &reply),
            response::Body::Candidates(update) if !update.pending && update.candidates.is_none()
        ));
        assert_eq!(f.calls.lock().unwrap().searches, 0);
        let script = f.llm.0.lock().unwrap();
        assert!(script.searches.is_empty());
        assert_eq!(script.offered, 0);
    }
}

#[test]
fn a_model_that_waits_for_the_settings_is_reported_instead_of_scored() {
    type Edit = fn(&mut Fixture);
    // The comparison each conversion would start, and how many jobs the
    // conversion itself offers for it.
    let cases: [(&str, &str, Edit, u32); 3] = [
        // The focused segment, after preceding text.
        ("focused segment", "こうえん", |_| {}, 1),
        // The whole text at the beginning of a field, where the focused
        // segment has no context to be scored with.
        (
            "beginning of a field",
            "かめらでとります",
            |f| f.context.preceding_text.clear(),
            0,
        ),
        // The whole text after preceding text. The focused segment has a
        // single choice, so no job is formed for it.
        ("single choice in focus", "かめらでとります", |_| {}, 0),
    ];
    for (name, reading, edit, offered) in cases {
        // The model waits for the user: the page says so at once. Nothing
        // is searched, and no job is offered that would only be refused.
        let mut f = fixture(settings(true));
        edit(&mut f);
        {
            let mut script = f.llm.0.lock().unwrap();
            script.refuse = true;
            script.setup_required = true;
        }
        let reply = f.convert(reading);
        assert!(!page(&reply).refinement_pending, "{name}");
        assert_eq!(
            page(&reply).refinement_outcome(),
            RefinementOutcome::SetupRequired,
            "{name}"
        );
        // A frontend that polls for a preview all the same gets that answer.
        let response::Body::Candidates(update) = preview_poll(&mut f, &reply) else {
            panic!("{name}: nothing may be previewed");
        };
        assert!(update.candidates.is_none() && !update.pending, "{name}");
        assert_eq!(
            update.refinement_outcome(),
            RefinementOutcome::SetupRequired,
            "{name}"
        );
        assert_eq!(f.llm.0.lock().unwrap().offered, offered, "{name}");

        // A service that merely refuses is not reported that way. Where the
        // focused segment offered no job, the text is still looked at.
        let mut f = fixture(settings(true));
        edit(&mut f);
        f.llm.0.lock().unwrap().refuse = true;
        let reply = f.convert(reading);
        assert_eq!(page(&reply).refinement_pending, offered == 0, "{name}");
        let response::Body::Candidates(update) = preview_poll(&mut f, &reply) else {
            panic!("{name}: nothing was scored");
        };
        assert!(update.candidates.is_none() && !update.pending, "{name}");
        assert_eq!(
            update.refinement_outcome(),
            RefinementOutcome::Unavailable,
            "{name}"
        );
        assert!(f.llm.0.lock().unwrap().offered > 0, "{name}");
    }
}

#[test]
fn a_service_that_waits_for_its_worker_is_not_handed_a_search() {
    let pause = |f: &mut Fixture| {
        let mut script = f.llm.0.lock().unwrap();
        script.refuse = true;
        script.paused = true;
    };
    let searches = |f: &Fixture| f.calls.lock().unwrap().searches;
    // The worker failed, and the service takes no job until a wait is over.
    // A conversion whose whole text would be compared is not searched for
    // that: the search would end in a job that is refused.
    for (name, preceding) in [
        ("beginning of a field", ""),
        ("single choice in focus", "昨日は"),
    ] {
        // The service waits already when the conversion is made.
        let mut f = fixture(settings(true));
        f.context.preceding_text = preceding.into();
        pause(&mut f);
        let reply = f.convert("かめらでとります");
        assert!(!page(&reply).refinement_pending, "{name}");
        assert_eq!(
            page(&reply).refinement_outcome(),
            RefinementOutcome::Unavailable,
            "{name}"
        );
        let response::Body::Candidates(update) = preview_poll(&mut f, &reply) else {
            panic!("{name}: nothing may be previewed");
        };
        assert!(update.candidates.is_none() && !update.pending, "{name}");
        assert_eq!(
            update.refinement_outcome(),
            RefinementOutcome::Unavailable,
            "{name}"
        );
        // No job was offered, nothing was searched, and the user is not
        // sent to the settings.
        assert_eq!(f.llm.0.lock().unwrap().offered, 0, "{name}");
        assert_eq!(searches(&f), 0, "{name}");

        // The worker fails after the conversion and before its first poll.
        let mut f = fixture(settings(true));
        f.context.preceding_text = preceding.into();
        let reply = f.convert("かめらでとります");
        assert!(page(&reply).refinement_pending, "{name}");
        pause(&mut f);
        let response::Body::Candidates(update) = preview_poll(&mut f, &reply) else {
            panic!("{name}: nothing may be previewed");
        };
        assert!(update.candidates.is_none() && !update.pending, "{name}");
        assert_eq!(
            update.refinement_outcome(),
            RefinementOutcome::Unavailable,
            "{name}"
        );
        assert_eq!(f.llm.0.lock().unwrap().offered, 0, "{name}");
        assert_eq!(searches(&f), 0, "{name}");
    }
    // A service that is served is searched: the count above is of this.
    let mut f = fixture(settings(true));
    f.context.preceding_text.clear();
    let reply = f.convert("かめらでとります");
    preview_poll(&mut f, &reply);
    assert_eq!(searches(&f), 1);

    // A calendar year needs no model. It is shown without a search, whether
    // the service waited before the conversion or only before the poll, and
    // also where the focused segment had a job that was refused.
    let mut config = settings(true);
    config.calculated_dates = true;
    for (reading, year, pause_first) in [
        ("にせんいちねんのあめ", "2001年の雨", true),
        ("にせんいちねんのあめ", "2001年の雨", false),
        ("あめはにせんいちねん", "雨は2001年", true),
    ] {
        let mut f = fixture(config.clone());
        if pause_first {
            pause(&mut f);
        }
        let initial = f.convert(reading);
        assert!(page(&initial).refinement_pending, "{reading}");
        pause(&mut f);
        assert_eq!(
            previewed(&mut f, &initial).as_deref(),
            Some(year),
            "{reading}"
        );
        assert_eq!(searches(&f), 0, "{reading}");
        // The segment in focus offered one job where it has choices, and
        // only while the service still took jobs.
        let jobs = usize::from(reading.starts_with("あめは") && !pause_first);
        assert_eq!(f.llm.jobs(), jobs, "{reading}");
    }
}

#[test]
fn a_calendar_year_is_shown_while_the_model_waits_for_the_settings() {
    let mut config = settings(true);
    config.calculated_dates = true;
    let mut f = fixture(config);
    {
        let mut script = f.llm.0.lock().unwrap();
        script.refuse = true;
        script.setup_required = true;
    }
    let initial = f.convert("にせんいちねんのあめ");
    assert_eq!(surface(initial.preedit.as_ref().unwrap()), "二千一年の雨");
    // The year needs no model, so this conversion is still looked at.
    assert!(page(&initial).refinement_pending);
    assert_eq!(previewed(&mut f, &initial).as_deref(), Some("2001年の雨"));
    assert_eq!(f.llm.jobs(), 0);
}

#[test]
fn a_machine_that_cannot_run_the_model_converts_as_with_the_model_off() {
    let unsupported = |f: &Fixture| {
        let mut script = f.llm.0.lock().unwrap();
        script.refuse = true;
        script.unsupported = true;
    };
    for (name, reading, preceding) in [
        ("focused segment", "こうえん", CONTEXT),
        ("beginning of a field", "かめらでとります", ""),
        ("single choice in focus", "かめらでとります", CONTEXT),
    ] {
        let convert = |llm: bool| {
            let mut f = fixture(settings(llm));
            f.context.preceding_text = preceding.into();
            unsupported(&f);
            let reply = f.convert(reading);
            (f, reply)
        };
        let (_, off) = convert(false);
        let (mut f, reply) = convert(true);
        // The window shows the same list with the same words below it.
        assert_eq!(values(page(&reply)), values(page(&off)), "{name}");
        assert!(!page(&reply).refinement_pending, "{name}");
        assert_eq!(
            page(&reply).status_line(),
            page(&off).status_line(),
            "{name}"
        );
        assert!(page(&off).status_line().ends_with("通常候補"));
        assert!(!page(&off).status_line().contains("AI"));
        // A frontend that polls all the same learns nothing else, and no
        // search is made for it.
        let response::Body::Candidates(update) = preview_poll(&mut f, &reply) else {
            panic!("{name}: nothing may be previewed");
        };
        assert!(update.candidates.is_none() && !update.pending, "{name}");
        assert_eq!(
            update.refinement_outcome(),
            RefinementOutcome::Unspecified,
            "{name}"
        );
        assert_eq!(f.calls.lock().unwrap().searches, 0, "{name}");
    }

    // A worker that was found out after a job was accepted.
    let mut f = fixture(settings(true));
    let reply = f.convert("こうえん");
    assert!(page(&reply).refinement_pending);
    unsupported(&f);
    f.llm.0.lock().unwrap().answer = Some(Poll::Gone);
    let gone = f.poll(page(&reply));
    assert!(gone.candidates.is_none() && !gone.pending);
    assert_eq!(gone.refinement_outcome(), RefinementOutcome::Unspecified);

    // A calendar year needs no model and is still shown.
    let mut config = settings(true);
    config.calculated_dates = true;
    let mut f = fixture(config);
    unsupported(&f);
    let initial = f.convert("にせんいちねんのあめ");
    assert_eq!(previewed(&mut f, &initial).as_deref(), Some("2001年の雨"));

    // A live conversion keeps its one edit and waits for nothing.
    let mut f = live_fixture();
    unsupported(&f);
    let live = wait_for_live(&mut f);
    assert!(
        live.candidates
            .as_ref()
            .is_none_or(|page| !page.refinement_pending)
    );
}

#[test]
fn excluding_an_app_cancels_its_pending_refinement() {
    let mut f = fixture(settings(true));
    let reply = f.convert("こうえん");
    assert!(page(&reply).refinement_pending);
    assert_eq!(f.llm.jobs(), 1);
    f.engine.configure(Config {
        learning_excluded_apps: vec![APP.into()],
        ..settings(true)
    });
    assert_eq!(f.llm.cancelled().len(), 1);
    f.llm.answer(&[Some(-4.), Some(-1.), Some(-2.), Some(-3.)]);
    let update = f.poll(page(&reply));
    assert!(!update.pending && update.candidates.is_none());
}

#[test]
fn a_job_carries_only_the_bounded_window_reading_and_displayed_choices() {
    let mut f = fixture(settings(true));
    f.context.preceding_text = format!("{}。{CONTEXT}", "前".repeat(200));
    let reply = f.convert("こうえん");
    assert!(page(&reply).refinement_pending);
    let script = f.llm.0.lock().unwrap();
    assert_eq!(script.jobs.len(), 1);
    let job = &script.jobs[0];
    assert!(job.valid());
    assert_eq!(
        job.context.chars().count(),
        kanade_llm::limits::CONTEXT_CHARS
    );
    assert!(job.context.ends_with(CONTEXT));
    assert_eq!(job.reading, "コウエン");
    assert_eq!((job.prefix.as_str(), job.suffix.as_str()), ("", ""));
    assert_eq!(job.candidates, ["公園", "講演", "公演", "後援"]);
}

#[test]
fn a_refinement_only_scores_candidates_on_the_displayed_page() {
    for page_size in [2, 3] {
        let mut f = fixture(Config {
            page_size,
            ..settings(true)
        });
        let reply = f.convert("こうえん");
        let before = page(&reply);
        assert!(before.refinement_pending);
        assert_eq!(before.items.len(), page_size as usize);
        assert_eq!(before.total, 4);

        // 公演 can overtake 講演 only when both are already visible.
        f.llm.want(&["公演"]);
        let update = f.poll(before);
        assert!(!update.pending);
        assert_eq!(update.refinement_outcome(), RefinementOutcome::Evaluated);
        if page_size == 2 {
            assert_eq!(values(before), ["公園", "講演"]);
            assert!(update.candidates.is_none());
        } else {
            assert_eq!(values(before), ["公園", "講演", "公演"]);
            let after = update.candidates.unwrap();
            assert_eq!(values(&after), ["公園", "公演", "講演"]);
            assert_eq!(after.selected, before.selected);
        }
        assert_eq!(f.llm.0.lock().unwrap().jobs[0].candidates, values(before));
        assert_eq!(f.special(SpecialKey::Enter).commit.unwrap().value, "公園");
    }
}

#[test]
fn a_refinement_keeps_the_display_settings_until_the_next_key() {
    for (page_size, font_size) in [(3, 24.0), (2, 17.0), (4, 24.0)] {
        let mut f = fixture(Config {
            page_size: 3,
            font_size: 17.0,
            ..settings(true)
        });
        let reply = f.convert("こうえん");
        let before = page(&reply);
        assert!(before.refinement_pending);
        f.engine.configure(Config {
            page_size,
            font_size,
            ..settings(true)
        });
        f.llm.want(&["公演"]);
        let after = f.poll(before).candidates.unwrap();
        assert_eq!(values(&after), ["公園", "公演", "講演"]);
        assert_eq!(after.font_size, before.font_size);
        assert_eq!(after.start, before.start);
        assert_eq!(after.total, before.total);
        assert_eq!(after.selected, before.selected);
        assert_eq!(after.footer, before.footer);

        let next = f.special(SpecialKey::Space);
        assert_eq!(page(&next).font_size, font_size);
        assert_eq!(page(&next).items.len(), page_size as usize);
        assert_eq!(page(&next).items[1].value, "公演");
        f.ack(&next);
        assert_eq!(f.special(SpecialKey::Enter).commit.unwrap().value, "公演");
    }
}

#[test]
fn an_update_reorders_unselected_mozc_choices_and_keeps_the_displayed_surface() {
    let mut f = fixture(settings(true));
    let reply = f.convert("こうえん");
    let before = page(&reply).clone();
    let keys = f.calls.lock().unwrap().keys;

    // Still running: no update, ask again.
    let update = f.poll(&before);
    assert!(update.candidates.is_none() && update.pending);

    // The model prefers 後援, then 公演, 講演; 公園 is displayed and selected.
    f.llm
        .answer(&[Some(-6.0), Some(-5.0), Some(-3.0), Some(-1.0)]);
    let update = f.poll(&before);
    assert!(!update.pending);
    let after = update.candidates.unwrap();
    assert_eq!(values(&after), ["公園", "後援", "公演", "講演"]);
    assert_eq!((after.selected, after.start, after.total), (0, 0, 4));
    assert!(!after.refinement_pending);
    assert_eq!(after.refinement_outcome(), RefinementOutcome::Evaluated);
    assert!(after.candidate_revision > before.candidate_revision);
    assert!(after.items.iter().all(|item| {
        item.source == CandidateSource::Mozc as i32
            && item.handle.unwrap().candidate_revision == after.candidate_revision
    }));
    assert_eq!(after.items[1].annotation, "文脈");
    assert_eq!(after.items.iter().filter(|c| c.ai_recommended).count(), 1);
    assert!(after.items[1].ai_recommended);
    assert!(after.items[2].annotation.is_empty());
    // A poll never reaches the conversion backend and changes no revision.
    assert_eq!(f.calls.lock().unwrap().keys, keys);
    assert!(f.calls.lock().unwrap().selects.is_empty());

    // Enter commits exactly what the preedit showed before the update.
    let committed = f.special(SpecialKey::Enter);
    let commit = committed.commit.clone().unwrap();
    assert_eq!(
        (commit.reading.as_str(), commit.value.as_str()),
        ("こうえん", "公園")
    );
    assert!(!commit.synthetic && !commit.transient);
    assert_eq!(f.calls.lock().unwrap().submits, 1);
    f.ack(&committed);

    // An existing Mozc annotation stays beside the AI badge.
    let reply = f.convert("かいとう");
    let before = page(&reply);
    assert_eq!(before.items[2].annotation, "カタカナ");
    assert!(!before.items[2].ai_recommended);
    f.llm.want(&["カイトウ"]);
    let after = f.poll(before).candidates.unwrap();
    assert_eq!(values(&after), ["回答", "カイトウ", "解答"]);
    assert_eq!(after.items[1].annotation, "カタカナ");
    assert!(after.items[1].ai_recommended);
    assert_eq!(after.items.iter().filter(|c| c.ai_recommended).count(), 1);
}

#[test]
fn a_repeated_poll_or_key_returns_the_applied_update_without_new_work() {
    let mut f = fixture(settings(true));
    let typed = f.text("こうえん");
    f.ack(&typed);
    let convert = f.request(Key {
        special: SpecialKey::Space as i32,
        ..Default::default()
    });
    let reply = f.send(convert.clone()).unwrap();
    f.ack(&reply);
    let before = page(&reply).clone();
    f.llm
        .answer(&[Some(-6.0), Some(-5.0), Some(-3.0), Some(-1.0)]);
    let first = f.poll(&before).candidates.unwrap();
    let takes = f.llm.0.lock().unwrap().takes;
    let keys = f.calls.lock().unwrap().keys;

    // The response was lost: the same poll gets the same page, not a new sort.
    let again = f.poll(&before).candidates.unwrap();
    assert_eq!(again, first);
    // Polling with the new page reports that nothing else is coming.
    let done = f.poll(&first);
    assert!(done.candidates.is_none() && !done.pending);
    assert_eq!(f.llm.0.lock().unwrap().takes, takes);

    // A retried key event is answered from the cache with the displayed list.
    let retried = match f.engine.handle(f.connection, convert).unwrap() {
        Some(Response {
            body: Some(response::Body::Key(reply)),
        }) => reply,
        _ => panic!("cached reply expected"),
    };
    assert_eq!(retried.event_seq, reply.event_seq);
    assert_eq!(retried.candidates.as_ref(), Some(&first));
    assert_eq!(f.llm.jobs(), 1);
    assert_eq!(f.calls.lock().unwrap().keys, keys);
}

#[test]
fn unacknowledged_stale_and_malformed_states_get_no_update() {
    let mut f = fixture(settings(true));
    let typed = f.text("こうえん");
    f.ack(&typed);
    let reply = f.special(SpecialKey::Space);
    let before = page(&reply).clone();
    f.llm
        .answer(&[Some(-6.0), Some(-5.0), Some(-3.0), Some(-1.0)]);

    // Before the acknowledgement the result stays untouched.
    let early = f.poll(&before);
    assert!(early.candidates.is_none() && early.pending);
    assert_eq!(f.llm.0.lock().unwrap().takes, 0);
    f.ack(&reply);

    // Another context, composition or candidate revision is simply stale.
    let mut other = f.revision;
    other.composition += 1;
    assert!(
        f.poll_at(other, before.candidate_revision)
            .candidates
            .is_none()
    );
    other = f.revision;
    other.context += 1;
    assert!(
        f.poll_at(other, before.candidate_revision)
            .candidates
            .is_none()
    );
    let stale = f.poll_at(f.revision, before.candidate_revision + 1);
    assert!(stale.candidates.is_none() && !stale.pending);
    assert_eq!(f.llm.0.lock().unwrap().takes, 0);

    // A poll without a revision is a protocol error.
    let malformed = f.engine.handle(
        f.connection,
        Request {
            body: Some(request::Body::Poll(CandidatePoll::default())),
        },
    );
    assert_eq!(malformed.err(), Some(failure::Code::Invalid));

    // The valid poll still works afterwards.
    assert!(f.poll(&before).candidates.is_some());
}

#[test]
fn unusable_scores_leave_the_list_alone() {
    for scores in [
        vec![Some(-1.0), Some(-2.0)],
        vec![Some(-1.0), Some(f32::NAN), Some(-2.0), Some(-3.0)],
        vec![Some(-1.0), Some(f32::NEG_INFINITY), Some(-2.0), Some(-3.0)],
        vec![None, None, None, None],
        vec![Some(-9.0), None, Some(-1.0), None],
        // Already in the model's order.
        vec![Some(-9.0), Some(-1.0), Some(-2.0), Some(-3.0)],
    ] {
        let mut f = fixture(settings(true));
        let reply = f.convert("こうえん");
        f.llm.answer(&scores);
        let update = f.poll(page(&reply));
        assert!(update.candidates.is_none() && !update.pending, "{scores:?}");
        let expected = if scores.len() == 4
            && scores.iter().flatten().all(|s| s.is_finite())
            && scores.iter().any(Option::is_some)
        {
            RefinementOutcome::Evaluated
        } else {
            RefinementOutcome::Unavailable
        };
        assert_eq!(update.refinement_outcome(), expected, "{scores:?}");
        assert_eq!(f.poll(page(&reply)), update);
        // The old handles stay valid because nothing moved.
        let enter = f.special(SpecialKey::Enter);
        assert_eq!(enter.commit.unwrap().value, "公園");
    }
    // A job that vanished. When the service stopped for good with it, the
    // user is needed in the settings.
    for (stopped, expected) in [
        (false, RefinementOutcome::Unavailable),
        (true, RefinementOutcome::SetupRequired),
    ] {
        let mut f = fixture(settings(true));
        let reply = f.convert("こうえん");
        assert!(page(&reply).refinement_pending);
        {
            let mut script = f.llm.0.lock().unwrap();
            script.answer = Some(Poll::Gone);
            script.setup_required = stopped;
        }
        let failed = f.poll(page(&reply));
        assert!(failed.candidates.is_none() && !failed.pending);
        assert_eq!(failed.refinement_outcome(), expected);
        assert_eq!(f.special(SpecialKey::Enter).commit.unwrap().value, "公園");
    }
    // Unscored choices keep their slots while the scored ones are ordered.
    let mut f = fixture(settings(true));
    let reply = f.convert("こうえん");
    f.llm.answer(&[Some(-1.0), Some(-5.0), None, Some(-2.0)]);
    let after = f.poll(page(&reply)).candidates.unwrap();
    assert_eq!(values(&after), ["公園", "後援", "公演", "講演"]);
    assert!(after.items.iter().all(|item| item.annotation.is_empty()));
}

#[test]
fn events_and_setting_changes_cancel_the_job_and_reject_its_result() {
    type Event = fn(&mut Fixture, &KeyReply);
    let events: [(&str, Event); 7] = [
        ("next candidate", |f, _| {
            let next = f.special(SpecialKey::Space);
            assert_eq!(page(&next).selected, 1);
            // A manual choice freezes the list: no second job.
            assert!(!page(&next).refinement_pending);
        }),
        ("Tab handled by Mozc", |f, _| {
            let next = f.special(SpecialKey::Tab);
            assert_eq!(page(&next).selected, 1);
            assert!(!page(&next).refinement_pending);
        }),
        ("click", |f, reply| {
            let handle = page(reply).items[2].handle;
            let request = Request {
                body: Some(request::Body::Select(SelectRequest {
                    revision: Some(f.revision),
                    event_seq: f.seq + 1,
                    handle,
                    submit: false,
                    privacy: Privacy::Normal as i32,
                })),
            };
            let selected = f.send(request).unwrap();
            assert_eq!(page(&selected).selected, 2);
            assert!(!page(&selected).refinement_pending);
        }),
        ("cancel conversion", |f, _| {
            f.special(SpecialKey::Escape);
        }),
        ("focus change", |f, _| {
            let context = f.revision.context + 1;
            f.engine
                .handle(
                    f.connection,
                    Request {
                        body: Some(request::Body::Reset(Reset { context })),
                    },
                )
                .unwrap();
        }),
        ("setting switched off", |f, _| {
            f.engine.configure(settings(false));
        }),
        ("reranker replaced", |f, _| f.engine.set_reranker(None)),
    ];
    for (name, event) in events {
        let mut f = fixture(settings(true));
        let reply = f.convert("こうえん");
        let revision = f.revision;
        assert_eq!(f.llm.jobs(), 1, "{name}");
        event(&mut f, &reply);
        assert_eq!(f.llm.cancelled(), [1], "{name}");
        // The finished result of the cancelled job is never applied.
        f.llm
            .answer(&[Some(-6.0), Some(-5.0), Some(-3.0), Some(-1.0)]);
        let update = f.poll_at(revision, page(&reply).candidate_revision);
        assert!(update.candidates.is_none() && !update.pending, "{name}");
        assert_eq!(f.llm.jobs(), 1, "{name}");
        assert_eq!(f.llm.0.lock().unwrap().takes, 0, "{name}");
    }
    // Closing the connection cancels as well.
    let mut f = fixture(settings(true));
    f.convert("こうえん");
    f.engine.close(f.connection);
    assert_eq!(f.llm.cancelled(), [1]);
}

#[test]
fn a_result_older_than_the_display_deadline_is_dropped() {
    let mut f = fixture(settings(true));
    let reply = f.convert("こうえん");
    f.llm
        .answer(&[Some(-6.0), Some(-5.0), Some(-3.0), Some(-1.0)]);
    std::thread::sleep(std::time::Duration::from_millis(
        kanade_llm::limits::RESULT_TTL_MS + 50,
    ));
    let update = f.poll(page(&reply));
    assert!(update.candidates.is_none() && !update.pending);
    assert_eq!(update.refinement_outcome(), RefinementOutcome::TimedOut);
    assert_eq!(f.poll(page(&reply)), update);
    assert_eq!(f.llm.cancelled(), [1]);
    let enter = f.special(SpecialKey::Enter);
    assert_eq!(enter.commit.unwrap().value, "公園");
}

#[test]
fn navigation_after_an_update_keeps_the_order_and_selects_real_candidates() {
    let mut f = fixture(settings(true));
    let reply = f.convert("こうえん");
    f.llm
        .answer(&[Some(-6.0), Some(-5.0), Some(-3.0), Some(-1.0)]);
    let updated = f.poll(page(&reply)).candidates.unwrap();
    assert_eq!(values(&updated), ["公園", "後援", "公演", "講演"]);

    // The handle from before the update names another slot now: refused.
    let stale = Request {
        body: Some(request::Body::Select(SelectRequest {
            revision: Some(f.revision),
            event_seq: f.seq + 1,
            handle: page(&reply).items[1].handle,
            submit: true,
            privacy: Privacy::Normal as i32,
        })),
    };
    assert_eq!(
        f.engine.handle(f.connection, stale).err(),
        Some(failure::Code::Stale)
    );

    // Space moves to the model's first choice, through the real backend.
    let next = f.special(SpecialKey::Space);
    assert_eq!(values(page(&next)), ["公園", "後援", "公演", "講演"]);
    assert_eq!(page(&next).selected, 1);
    assert_eq!(page(&next).items[1].annotation, "文脈");
    assert!(page(&next).items[1].ai_recommended);
    assert_eq!(
        page(&next).refinement_outcome(),
        RefinementOutcome::Evaluated
    );
    assert_eq!(f.calls.lock().unwrap().selects, ["後援"]);
    assert!(!page(&next).refinement_pending);
    assert_eq!(f.llm.jobs(), 1);
    f.ack(&next);

    // A digit follows the displayed numbering.
    let digit = f.text("3");
    assert_eq!(digit.commit.clone().unwrap().value, "公演");
    assert_eq!(f.calls.lock().unwrap().selects, ["後援", "公演"]);
    f.ack(&digit);

    // A click on a new handle selects that surface and commits it.
    let reply = f.convert("こうえん");
    let updated = f.poll(page(&reply)).candidates.unwrap();
    let clicked = f
        .send(Request {
            body: Some(request::Body::Select(SelectRequest {
                revision: Some(f.revision),
                event_seq: f.seq + 1,
                handle: updated.items[3].handle,
                submit: true,
                privacy: Privacy::Normal as i32,
            })),
        })
        .unwrap();
    assert_eq!(clicked.commit.unwrap().value, "講演");
}

fn second_page(new_size: Option<u32>) -> (Fixture, KeyReply) {
    let mut config = settings(false);
    config.page_size = 2;
    let mut f = fixture(config.clone());
    f.convert("こうえん");
    let next = f.special(SpecialKey::Down);
    f.ack(&next);
    let displayed = f.special(SpecialKey::Down);
    f.ack(&displayed);
    let shown = page(&displayed);
    assert_eq!((shown.start, shown.selected), (2, 2));
    assert_eq!(values(shown), ["公演", "後援"]);
    assert_eq!((shown.items[0].number, shown.items[1].number), (1, 2));
    if let Some(size) = new_size {
        config.page_size = size;
        f.engine.configure(config);
    }
    (f, displayed)
}

#[test]
fn digits_follow_the_displayed_page_after_a_page_size_change() {
    for (size, digit, expected) in [
        (None, "1", "公演"),
        (Some(3), "1", "公演"),
        (Some(1), "2", "後援"),
    ] {
        let (mut f, _) = second_page(size);
        let reply = f.text(digit);
        assert_eq!(reply.commit.as_ref().unwrap().value, expected);
        f.ack(&reply);
    }

    for click in [false, true] {
        let (mut f, displayed) = second_page(Some(3));
        let reply = if click {
            f.send(Request {
                body: Some(request::Body::Select(SelectRequest {
                    revision: Some(f.revision),
                    event_seq: f.seq + 1,
                    handle: page(&displayed).items[0].handle,
                    submit: true,
                    privacy: Privacy::Normal as i32,
                })),
            })
            .unwrap()
        } else {
            f.special(SpecialKey::Enter)
        };
        assert_eq!(reply.commit.as_ref().unwrap().value, "公演");
        f.ack(&reply);
    }
}

#[test]
fn navigation_redraws_the_page_with_the_new_page_size() {
    let (mut f, _) = second_page(Some(3));
    let down = f.special(SpecialKey::Down);
    assert_eq!(values(page(&down)), ["後援"]);
    assert_eq!((page(&down).start, page(&down).selected), (3, 3));
    f.ack(&down);

    let up = f.special(SpecialKey::Up);
    assert_eq!(values(page(&up)), ["公園", "講演", "公演"]);
    assert_eq!((page(&up).start, page(&up).selected), (0, 2));
    f.ack(&up);
    assert_eq!(f.text("1").commit.unwrap().value, "公園");
}

#[test]
fn a_smaller_page_size_keeps_empty_numbers_reserved_until_redraw() {
    let (mut f, _) = second_page(Some(3));
    let displayed = f.special(SpecialKey::Down);
    assert_eq!(values(page(&displayed)), ["後援"]);
    f.ack(&displayed);
    f.engine.configure(Config {
        page_size: 1,
        ..settings(false)
    });

    let keys = f.calls.lock().unwrap().keys;
    let reply = f.text("2");
    assert!(reply.consumed);
    assert!(reply.commit.is_none());
    assert_eq!(reply.preedit, displayed.preedit);
    assert_eq!(page(&reply).selected, page(&displayed).selected);
    assert_eq!(f.calls.lock().unwrap().keys, keys);
    f.ack(&reply);

    let up = f.special(SpecialKey::Up);
    assert_eq!(values(page(&up)), ["公演"]);
    f.ack(&up);
    f.text("2");
    assert_eq!(f.calls.lock().unwrap().keys, keys + 1);
}

#[test]
fn a_refinement_keeps_the_empty_numbers_of_the_displayed_page() {
    let mut f = fixture(Config {
        page_size: 9,
        ..settings(true)
    });
    let displayed = f.convert("こうえん");
    f.engine.configure(Config {
        page_size: 1,
        ..settings(true)
    });
    f.llm.want(&["公演"]);
    let updated = f.poll(page(&displayed)).candidates.unwrap();
    assert_eq!(values(&updated), ["公園", "公演", "講演", "後援"]);

    let keys = f.calls.lock().unwrap().keys;
    let reply = f.text("9");
    assert!(reply.consumed && reply.commit.is_none());
    assert_eq!(reply.preedit, displayed.preedit);
    assert_eq!(values(page(&reply)), ["公園"]);
    assert_eq!(f.calls.lock().unwrap().keys, keys);
    f.ack(&reply);
}

#[test]
fn a_larger_page_size_does_not_make_a_hidden_number_selectable() {
    let mut config = settings(false);
    config.page_size = 2;
    let mut f = fixture(config.clone());
    let displayed = f.convert("こうえん");
    assert_eq!(values(page(&displayed)), ["公園", "講演"]);
    config.page_size = 3;
    f.engine.configure(config);

    let keys = f.calls.lock().unwrap().keys;
    let reply = f.text("3");
    assert!(reply.consumed);
    assert!(reply.commit.is_none());
    assert_eq!(reply.preedit, displayed.preedit);
    assert_eq!(f.calls.lock().unwrap().keys, keys);
    f.ack(&reply);
}

#[test]
fn choices_from_other_sources_keep_their_slots() {
    let mut config = settings(true);
    config.calculated_dates = true;
    let mut f = fixture(config);
    f.engine.set_date(Some(Date::new(2026, 11, 15).unwrap()));
    let reply = f.convert("こんげつまつ");
    let before = page(&reply).clone();
    let dates: Vec<usize> = before
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.source == CandidateSource::Date as i32)
        .map(|(slot, _)| slot)
        .collect();
    assert!(!dates.is_empty());
    // Only Mozc surfaces are sent.
    assert_eq!(
        f.llm.0.lock().unwrap().jobs[0].candidates,
        ["今月末", "今月松", "根月末"]
    );
    f.llm.answer(&[Some(-1.0), Some(-9.0), Some(-2.0)]);
    let after = f.poll(&before).candidates.unwrap();
    for slot in &dates {
        assert_eq!(after.items[*slot], {
            let mut item = before.items[*slot].clone();
            item.handle.as_mut().unwrap().candidate_revision = after.candidate_revision;
            item
        });
    }
    let mozc = |page: &CandidatePage| -> Vec<String> {
        page.items
            .iter()
            .filter(|item| item.source == CandidateSource::Mozc as i32)
            .map(|item| item.value.clone())
            .collect()
    };
    assert_eq!(mozc(&before), ["今月末", "今月松", "根月末"]);
    assert_eq!(mozc(&after), ["今月末", "根月末", "今月松"]);
    assert_eq!(after.selected, before.selected);
}

#[test]
fn a_focused_segment_is_scored_inside_the_whole_displayed_sentence() {
    let mut f = fixture(settings(true));
    let reply = f.convert("こうえんをきく");
    {
        let script = f.llm.0.lock().unwrap();
        let job = &script.jobs[0];
        assert_eq!(job.reading, "コウエンヲキク");
        assert_eq!((job.prefix.as_str(), job.suffix.as_str()), ("", "聞く"));
        assert_eq!(job.candidates, ["公園を", "講演を", "公演を"]);
    }
    f.llm.answer(&[Some(-4.0), Some(-3.0), Some(-1.0)]);
    let after = f.poll(page(&reply)).candidates.unwrap();
    assert_eq!(values(&after), ["公園を", "公演を", "講演を"]);

    // Moving the focus builds another list and may start another job.
    let moved = f.special(SpecialKey::Right);
    assert_eq!(values(page(&moved)), ["聞く", "効く", "菊"]);
    assert!(page(&moved).refinement_pending);
    assert_eq!(f.llm.cancelled(), Vec::<u64>::new());
    let script = f.llm.0.lock().unwrap();
    assert_eq!(script.jobs.len(), 2);
    assert_eq!(
        (
            script.jobs[1].prefix.as_str(),
            script.jobs[1].suffix.as_str()
        ),
        ("公園を", "")
    );
    assert_eq!(script.jobs[1].candidates, ["聞く", "効く", "菊"]);
}

#[test]
fn commits_and_acknowledgements_match_the_disabled_engine() {
    let run = |llm: bool| {
        let mut f = fixture(settings(llm));
        let reply = f.convert("こうえん");
        if llm {
            f.llm
                .answer(&[Some(-6.0), Some(-5.0), Some(-3.0), Some(-1.0)]);
            assert!(f.poll(page(&reply)).candidates.is_some());
        }
        let committed = f.special(SpecialKey::Enter);
        // The commit waits for its acknowledgement exactly as before.
        let next = f.request(Key {
            text: "あ".into(),
            ..Default::default()
        });
        assert_eq!(
            f.engine.handle(f.connection, next).err(),
            Some(failure::Code::Sequence)
        );
        f.ack(&committed);
        (committed.commit, committed.preedit, committed.key_policy)
    };
    assert_eq!(run(true), run(false));
}

/// End to end with the real inference worker and model, and a scripted converter:
///
/// ```sh
/// cargo build -p kanade-llm --features llama --bin kanade-llm-worker
/// KANADE_LLM_WORKER="$PWD/target/debug/kanade-llm-worker" KANADE_LLM_MODEL=/path/to/model.gguf \
///   cargo test -p kanade-engine --test refine -- --ignored
/// ```
#[test]
#[ignore = "needs KANADE_LLM_WORKER and KANADE_LLM_MODEL"]
fn the_real_model_reorders_candidates_through_the_engine() {
    use kanade_llm::manager::{ImportRequest, JobPhase, StartResult};
    use std::time::{Duration, Instant};
    let worker = std::path::absolute(std::env::var_os("KANADE_LLM_WORKER").unwrap()).unwrap();
    let model = std::path::absolute(std::env::var_os("KANADE_LLM_MODEL").unwrap()).unwrap();
    let data = tempfile::tempdir().unwrap();
    let manager = kanade_llm::Manager::open(data.path().join("llm"), worker, true);
    let entry = &kanade_llm::profile::CATALOG[0];
    let started = manager.import(ImportRequest {
        path: model,
        model: entry.id.into(),
        license: entry.license.into(),
        terms_sha256: kanade_llm::profile::terms_sha256(entry),
        accept_license: true,
        accept_local_processing: true,
    });
    assert_eq!(started.result, StartResult::Started);
    let deadline = Instant::now() + Duration::from_secs(120);
    while !manager
        .status()
        .job
        .is_some_and(|job| matches!(job.phase, JobPhase::Done | JobPhase::Failed))
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    let status = manager.status();
    assert!(status.ready, "{:?} {:?}", status.reason, status.job);

    let mut f = fixture(settings(true));
    f.engine.set_reranker(Some(Box::new(manager.service())));
    f.context.preceding_text = "劇団の東京".into();
    // The first requests arrive while the worker is still loading the model
    // and expire; a later one is answered inside the display deadline.
    let deadline = Instant::now() + Duration::from_secs(60);
    let (updated, waited) = 'converted: loop {
        assert!(Instant::now() < deadline, "no update arrived");
        let reply = f.convert("こうえん");
        let submitted = Instant::now();
        assert_eq!(values(page(&reply)), ["公園", "講演", "公演", "後援"]);
        if page(&reply).refinement_pending {
            loop {
                let update = f.poll(page(&reply));
                if let Some(updated) = update.candidates {
                    break 'converted (updated, submitted.elapsed());
                }
                if !update.pending {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let cancelled = f.special(SpecialKey::Escape);
        f.ack(&cancelled);
        let cleared = f.special(SpecialKey::Enter);
        f.ack(&cleared);
        std::thread::sleep(Duration::from_millis(100));
    };
    println!("update after {} ms", waited.as_millis());
    assert!(waited < Duration::from_millis(kanade_llm::limits::RESULT_TTL_MS));
    // The displayed surface stays; the stage sense comes next.
    assert_eq!(updated.selected, 0);
    assert_eq!(updated.items[0].value, "公園");
    assert_eq!(updated.items[1].value, "公演");
    assert_eq!(updated.items[1].annotation, "文脈");
    let next = f.special(SpecialKey::Space);
    f.ack(&next);
    let committed = f.special(SpecialKey::Enter);
    assert_eq!(committed.commit.clone().unwrap().value, "公演");
    f.ack(&committed);

    // With the worker warm, an update arrives within a few polls.
    f.context.preceding_text = "このイベントは市の".into();
    let reply = f.convert("こうえん");
    let submitted = Instant::now();
    let updated = loop {
        let update = f.poll(page(&reply));
        if let Some(updated) = update.candidates {
            break updated;
        }
        assert!(update.pending, "the warm request was dropped");
        std::thread::sleep(Duration::from_millis(2));
    };
    let waited = submitted.elapsed();
    println!("warm update after {} ms", waited.as_millis());
    assert!(waited < Duration::from_millis(300));
    assert_eq!(updated.items[1].value, "後援");
}

#[test]
fn no_search_session_keeps_the_displayed_conversion_committable() {
    let mut f = fixture_with_backend(settings(true), Backend::default(), None);
    f.context.preceding_text.clear();
    let initial = f.convert("かめらでとります");
    let initial_surface = surface(initial.preedit.as_ref().unwrap());
    assert!(f.engine.worker_healthy());
    assert_eq!(
        f.special(SpecialKey::Enter).commit.unwrap().value,
        initial_surface
    );
}

#[test]
fn sentence_preview_is_acknowledged_once_and_plain_enter_commits_it() {
    let mut f = fixture(settings(true));
    f.context.preceding_text.clear();
    let initial = f.convert("かめらでとります");
    let page = page(&initial);
    assert!(page.refinement_pending);
    let request = Request {
        body: Some(request::Body::Poll(CandidatePoll {
            revision: Some(f.revision),
            candidate_revision: page.candidate_revision,
            preview_event_seq: Some(f.seq + 1),
        })),
    };
    f.llm.answer(&[Some(-4.0), Some(-0.2)]);
    let response = f
        .engine
        .handle(f.connection, request.clone())
        .unwrap()
        .unwrap();
    let Some(response::Body::Key(preview)) = response.body else {
        panic!("expected a preview")
    };
    assert_eq!(
        surface(preview.preedit.as_ref().unwrap()),
        "カメラで撮ります"
    );
    assert!(preview.commit.is_none());
    let retry = f.engine.handle(f.connection, request).unwrap().unwrap();
    assert_eq!(retry.body, Some(response::Body::Key(preview.clone())));
    assert_eq!(f.llm.jobs(), 1);
    f.seq = preview.event_seq;
    f.revision = preview.revision.unwrap();
    f.ack(&preview);
    let committed = f.special(SpecialKey::Enter);
    let commit = committed.commit.as_ref().unwrap();
    assert_eq!(commit.value, "カメラで撮ります");
    assert!(commit.transient);
}

fn camera_preview(f: &mut Fixture) -> KeyReply {
    f.context.preceding_text.clear();
    let initial = f.convert("かめらでとります");
    f.llm.answer(&[Some(-4.0), Some(-0.2)]);
    accept_preview(f, &initial)
}

fn accept_preview(f: &mut Fixture, initial: &KeyReply) -> KeyReply {
    let response::Body::Key(preview) = preview_poll(f, initial) else {
        panic!("expected a preview")
    };
    f.seq = preview.event_seq;
    f.revision = preview.revision.unwrap();
    f.ack(&preview);
    preview
}

#[test]
fn sentence_preview_survives_a_round_trip_to_a_segment_choice_without_rescoring() {
    for emoji_dictionary in [false, true] {
        check_camera_round_trip(fixture(Config {
            emoji_dictionary,
            ..settings(true)
        }));
    }
}

fn check_camera_round_trip(mut f: Fixture) {
    let preview = camera_preview(&mut f);
    assert_eq!(page(&preview).total, 2);
    assert_eq!(page(&preview).selected, 0);
    assert_eq!(values(page(&preview)), ["カメラで撮ります", "カメラで"]);
    assert_eq!(f.llm.jobs(), 1);
    for (key, index, text) in [
        (SpecialKey::Down, 1, "カメラで取ります"),
        (SpecialKey::Up, 0, "カメラで撮ります"),
    ] {
        let reply = f.special(key);
        let current = page(&reply);
        assert_eq!(current.total, 2);
        assert_eq!(current.selected, index);
        assert_eq!(values(current), values(page(&preview)));
        assert!(current.items[0].ai_recommended);
        assert!(!current.refinement_pending);
        assert_eq!(current.refinement_outcome(), RefinementOutcome::Evaluated);
        assert_eq!(surface(reply.preedit.as_ref().unwrap()), text);
        f.ack(&reply);
    }
    let committed = f.special(SpecialKey::Enter);
    let commit = committed.commit.as_ref().unwrap();
    assert_eq!(commit.value, "カメラで撮ります");
    assert!(commit.transient);
    f.ack(&committed);
    assert_eq!(f.llm.jobs(), 1);
    assert_eq!(f.llm.0.lock().unwrap().takes, 1);
}

fn yaku_preview(history_first: Option<&'static str>) -> (Fixture, KeyReply) {
    let mut f = fixture_with_backend(
        Config {
            emoji_dictionary: true,
            ..settings(true)
        },
        Backend {
            history_first,
            ..Default::default()
        },
        None,
    );
    let initial = f.convert("やく");
    f.llm.want(&["約"]);
    let preview = accept_preview(&mut f, &initial);
    (f, preview)
}

#[test]
fn sentence_preview_keeps_its_slot_when_navigation_adds_emoji() {
    // 「薬」が先頭なら最初から絵文字があり、「焼く」が先頭なら移動中に初めて加わる。
    for history_first in [None, Some("焼く")] {
        let (mut f, preview) = yaku_preview(history_first);
        let jobs = f.llm.jobs();
        let before = page(&preview);
        assert_eq!(before.selected, 0);
        assert!(before.items[0].ai_recommended);
        assert_eq!(before.items[0].value, "約");
        let mut has_emoji = history_first.is_none();
        assert_eq!(values(before).contains(&"💊"), has_emoji);
        for (key, slot) in [
            (SpecialKey::Down, 1),
            (SpecialKey::Down, 2),
            (SpecialKey::Down, 3),
            (SpecialKey::Up, 2),
            (SpecialKey::Up, 1),
            (SpecialKey::Up, 0),
        ] {
            let reply = f.special(key);
            let current = page(&reply);
            let expected = &before.items[slot as usize].value;
            has_emoji |= expected == "薬";
            assert_eq!(current.selected, slot);
            assert_eq!(surface(reply.preedit.as_ref().unwrap()), *expected);
            assert!(current.items[0].ai_recommended);
            assert!(values(current).starts_with(&values(before)));
            assert_eq!(values(current).contains(&"💊"), has_emoji);
            assert_eq!(current.refinement_outcome(), RefinementOutcome::Evaluated);
            assert!(!current.refinement_pending);
            f.ack(&reply);
        }
        assert_eq!(f.llm.jobs(), jobs);
        assert_eq!(f.special(SpecialKey::Enter).commit.unwrap().value, "約");
    }
}

#[test]
fn disabling_ai_retires_the_sentence_even_when_navigation_adds_emoji() {
    let (mut f, _) = yaku_preview(Some("焼く"));
    let down = f.special(SpecialKey::Down);
    f.ack(&down);
    f.engine.configure(Config {
        emoji_dictionary: true,
        ..settings(false)
    });
    let moved = f.special(SpecialKey::Down);
    assert_eq!(page(&moved).items[0].value, "焼く");
    assert!(values(page(&moved)).contains(&"💊"));
    assert!(page(&moved).items.iter().all(|c| !c.ai_recommended));
}

#[test]
fn an_accepted_sentence_expires_on_cancellation_or_segment_change() {
    for (leave, reopen) in [
        (SpecialKey::Escape, SpecialKey::Space),
        (SpecialKey::Right, SpecialKey::Left),
    ] {
        let mut f = fixture(settings(true));
        camera_preview(&mut f);
        let down = f.special(SpecialKey::Down);
        f.ack(&down);
        let left = f.special(leave);
        f.ack(&left);
        let returned = f.special(reopen);
        assert_eq!(values(page(&returned)), ["カメラで"]);
        assert_eq!(
            surface(returned.preedit.as_ref().unwrap()),
            "カメラで取ります"
        );
        f.ack(&returned);
    }
}

fn learning_store(temp: &tempfile::TempDir) -> LearningService {
    LearningService::start(
        temp.path().join("learning.json"),
        temp.path().join("absent.hsd"),
    )
    .unwrap()
}

#[test]
fn a_learned_spelling_survives_scoring_even_when_mozc_already_put_it_first() {
    let temp = tempfile::tempdir().unwrap();
    let learning = learning_store(&temp);
    assert!(learning.learned(
        1,
        vec![],
        vec![Word {
            reading: "こうえん".into(),
            value: "後援".into(),
        }],
        0,
    ));
    learning.flush_with_timeout(PATIENT).unwrap();

    for history_first in [Some("後援"), None] {
        let backend = Backend {
            history_first,
            ..Default::default()
        };
        let mut f = fixture_with_backend(settings(true), backend, Some(learning.clone()));
        let initial = f.convert("こうえん");
        assert_eq!(surface(initial.preedit.as_ref().unwrap()), "後援");
        assert_eq!(page(&initial).items[0].value, "後援");
        assert_eq!(
            f.calls.lock().unwrap().selects.len(),
            usize::from(history_first.is_none())
        );

        f.llm.want(&["公演"]);
        let response::Body::Candidates(update) = preview_poll(&mut f, &initial) else {
            panic!("scoring must preserve the learned spelling");
        };
        let updated = update.candidates.unwrap();
        assert_eq!(updated.selected, 0);
        assert_eq!(updated.items[0].value, "後援");
        assert_eq!(updated.items[1].value, "公演");
        assert_eq!(f.special(SpecialKey::Enter).commit.unwrap().value, "後援");
    }
}

#[test]
fn a_history_first_spelling_is_compared_with_context_before_enter() {
    // The same Mozc history without a matching Kanade preference.
    let temp = tempfile::tempdir().unwrap();
    let backend = Backend {
        history_first: Some("後援"),
        ..Default::default()
    };
    let mut f = fixture_with_backend(settings(true), backend, Some(learning_store(&temp)));
    let initial = f.convert("こうえん");
    assert_eq!(page(&initial).items[0].value, "後援");
    assert!(page(&initial).items.iter().all(|c| !c.ai_recommended));
    f.llm.want(&["公演"]);
    let response::Body::Key(preview) = preview_poll(&mut f, &initial) else {
        panic!("expected an acknowledged preview");
    };
    assert_eq!(surface(preview.preedit.as_ref().unwrap()), "公演");
    let updated = page(&preview);
    assert_eq!(updated.selected, 0);
    assert_eq!(updated.items[0].value, "公演");
    assert_eq!(updated.items[0].annotation, "文脈");
    assert!(updated.items[0].ai_recommended);
    assert!(
        updated.items[1..]
            .iter()
            .all(|c| !c.ai_recommended && c.value != "公演")
    );
    f.seq = preview.event_seq;
    f.revision = preview.revision.unwrap();
    f.ack(&preview);
    // The sentence replaced a Mozc row with the same spelling. Rebuilding the
    // list must neither duplicate that row nor lose the recommendation.
    let jobs = f.llm.jobs();
    for (key, slot) in [
        (SpecialKey::Down, 1),
        (SpecialKey::Down, 2),
        (SpecialKey::Up, 1),
        (SpecialKey::Up, 0),
    ] {
        let moved = f.special(key);
        assert_eq!(values(page(&moved)), values(updated));
        assert_eq!(page(&moved).selected, slot);
        assert!(page(&moved).items[0].ai_recommended);
        f.ack(&moved);
    }
    assert_eq!(f.llm.jobs(), jobs);
    let enter = f.special(SpecialKey::Enter);
    assert_eq!(enter.commit.unwrap().value, "公演");
}

#[test]
fn manual_navigation_supersedes_a_sentence_poll() {
    let mut f = fixture(settings(true));
    f.context.preceding_text.clear();
    let initial = f.convert("かめらでとります");
    let old = CandidatePoll {
        revision: Some(f.revision),
        candidate_revision: page(&initial).candidate_revision,
        preview_event_seq: Some(f.seq + 1),
    };
    let request = Request {
        body: Some(request::Body::Poll(old)),
    };
    f.engine.handle(f.connection, request.clone()).unwrap();
    let navigation = f.special(SpecialKey::Right);
    f.ack(&navigation);
    let response = f.engine.handle(f.connection, request).unwrap().unwrap();
    assert!(matches!(
        response.body,
        Some(response::Body::Candidates(CandidateUpdate {
            pending: false,
            candidates: None,
            ..
        }))
    ));
}

#[test]
fn contextual_alternatives_need_a_clear_advantage_over_the_default() {
    for (default_score, changes) in [(-8.0, true), (-5.5, false)] {
        let mut f = fixture(settings(true));
        let initial = f.convert("こうえんをきく");
        let request = Request {
            body: Some(request::Body::Poll(CandidatePoll {
                revision: Some(f.revision),
                candidate_revision: page(&initial).candidate_revision,
                preview_event_seq: Some(f.seq + 1),
            })),
        };
        f.llm.answer(&[
            Some(default_score),
            Some(0.),
            Some(-10.),
            Some(-11.),
            Some(-12.),
            None,
            None,
            None,
        ]);
        let response = f.engine.handle(f.connection, request).unwrap().unwrap();
        let script = f.llm.0.lock().unwrap();
        let job = script.jobs.last().unwrap();
        assert!(!job.context.is_empty());
        assert!(job.prefix.is_empty());
        assert_eq!(
            job.candidates,
            [
                "公園を聞く",
                "講演を聞く",
                "公園を効く",
                "公演を聞く",
                "公園を菊",
                "講演を効く",
                "公演を効く",
                "講演を菊"
            ]
        );
        if changes {
            let Some(response::Body::Key(reply)) = response.body else {
                panic!("expected preview");
            };
            assert_eq!(surface(reply.preedit.as_ref().unwrap()), "講演を聞く");
            assert!(reply.commit.is_none());
        } else {
            assert!(matches!(response.body, Some(response::Body::Candidates(_))));
        }
    }
}

#[test]
fn nearby_joint_spellings_keep_the_displayed_default() {
    for (other_joint, use_winner) in [(15.5, false), (-10.0, true)] {
        let mut f = fixture(settings(true));
        let initial = f.convert("こうえんをきく");
        let request = Request {
            body: Some(request::Body::Poll(CandidatePoll {
                revision: Some(f.revision),
                candidate_revision: page(&initial).candidate_revision,
                preview_event_seq: Some(f.seq + 1),
            })),
        };
        f.llm.answer(&[
            Some(0.0),
            Some(-1.0),
            Some(-2.0),
            Some(-3.0),
            Some(-4.0),
            Some(16.0),
            Some(other_joint),
            None,
        ]);
        let response = f.engine.handle(f.connection, request).unwrap().unwrap();
        if use_winner {
            let Some(response::Body::Key(reply)) = response.body else {
                panic!("expected preview")
            };
            assert_eq!(surface(reply.preedit.as_ref().unwrap()), "講演を効く");
        } else {
            assert!(matches!(response.body, Some(response::Body::Candidates(_))));
        }
    }
}

#[test]
fn an_accepted_spelling_is_scored_again_for_a_second_change() {
    let mut f = fixture(settings(true));
    // A model registered with two accepted spellings per window.
    f.engine.set_preview(kanade_llm::profile::Preview {
        rounds: 2,
        ..POLICY
    });
    let initial = f.convert("こうえんをきく");
    let request = Request {
        body: Some(request::Body::Poll(CandidatePoll {
            revision: Some(f.revision),
            candidate_revision: page(&initial).candidate_revision,
            preview_event_seq: Some(f.seq + 1),
        })),
    };
    // The first job accepts 講演 for the first segment.
    f.llm.answer(&[
        Some(-8.0),
        Some(0.),
        Some(-10.),
        Some(-11.),
        Some(-12.),
        None,
        None,
        None,
    ]);
    // The second job starts from that spelling and accepts another word for the next segment.
    f.llm.later(2);
    let response = f.engine.handle(f.connection, request).unwrap().unwrap();
    let script = f.llm.0.lock().unwrap();
    // The focused segment's own job, then two looks at the whole text.
    assert_eq!(script.jobs.len(), 3);
    let second = &script.jobs[2];
    assert_eq!(second.candidates[0], "講演を聞く");
    assert_eq!(second.context, script.jobs[1].context);
    assert_eq!(second.reading, script.jobs[1].reading);
    let Some(response::Body::Key(reply)) = response.body else {
        panic!("expected preview");
    };
    // Both accepted spellings are shown at once, and no third job follows.
    assert_eq!(second.candidates[1], "公園を聞く");
    assert_eq!(second.candidates[2], "講演を効く");
    assert_eq!(surface(reply.preedit.as_ref().unwrap()), "講演を効く");
}

/// Thresholds of weights that are registered with a search: a searched text
/// pays 1.5 for every segment it respells and then needs the lead of 5.
const SEARCHED: kanade_llm::profile::Preview = kanade_llm::profile::Preview {
    beam: 4,
    change: 1.5,
    dot: 1.0,
    ..POLICY
};

#[test]
fn the_worker_searches_a_window_and_several_segments_change_at_once() {
    let mut f = fixture(settings(true));
    f.engine.set_preview(SEARCHED);
    let initial = f.convert("こうえんをきく");
    // Both segments respelled: 2 × 1.5 and the lead of 5 are exactly met.
    f.llm
        .find(&[(&[1, 1], SHOWN + 8.0, None), (&[2, 0], SHOWN + 6.4, None)]);
    assert_eq!(previewed(&mut f, &initial).as_deref(), Some("講演を効く"));
    let script = f.llm.0.lock().unwrap();
    // The window went to the worker as it is displayed, with every spelling
    // of its segments in dictionary order. No whole text was listed and scored.
    assert_eq!(script.searches.len(), 1);
    let lattice = &script.searches[0];
    assert_eq!(lattice.context, CONTEXT);
    assert_eq!(lattice.reading, "コウエンヲキク");
    assert_eq!(
        lattice.segments,
        [["公園を", "講演を", "公演を"], ["聞く", "効く", "菊"]]
    );
    assert!(lattice.spans.is_empty());
    assert!(script.jobs.iter().all(|job| job.candidates.len() <= 4));
    assert!(
        !script
            .jobs
            .iter()
            .any(|job| job.candidates[0] == "公園を聞く")
    );
}

#[test]
fn a_searched_text_pays_for_every_respelled_segment_before_it_leads() {
    for (found, shown) in [
        // One segment: 1.5 and the lead of 5.
        (vec![(vec![1, 0], SHOWN + 6.5)], Some("講演を聞く")),
        (vec![(vec![1, 0], SHOWN + 6.4)], None),
        // Two segments need more than one does.
        (vec![(vec![1, 1], SHOWN + 7.9)], None),
        // The text with the larger lead after its costs wins, not the larger score.
        (
            vec![(vec![1, 1], SHOWN + 9.0), (vec![2, 0], SHOWN + 8.0)],
            Some("公演を聞く"),
        ),
        // Nothing found beside the display leaves it.
        (vec![], None),
    ] {
        let mut f = fixture(settings(true));
        f.engine.set_preview(SEARCHED);
        let initial = f.convert("こうえんをきく");
        let paths: Vec<(&[u16], f32, Option<&str>)> = found
            .iter()
            .map(|(steps, score)| (steps.as_slice(), *score, None))
            .collect();
        f.llm.find(&paths);
        assert_eq!(previewed(&mut f, &initial).as_deref(), shown, "{found:?}");
    }
}

#[test]
fn a_dot_that_the_search_writes_into_a_name_is_displayed() {
    for (steps, text, shown) in [
        // Only the dot differs: no segment is respelled.
        (vec![0, 0], "ジョン・スミスの歌", "ジョン・スミスの歌"),
        (vec![0, 1], "ジョン・スミスの唄", "ジョン・スミスの唄"),
    ] {
        let mut f = fixture(settings(true));
        f.engine.set_preview(SEARCHED);
        let initial = f.convert("じょんすみすのうた");
        f.llm.find(&[(&steps, SHOWN + 7.0, Some(text))]);
        assert_eq!(previewed(&mut f, &initial).as_deref(), Some(shown));
    }
    // The first segment has one spelling, and still the window is searched.
    let mut f = fixture(settings(true));
    f.engine.set_preview(SEARCHED);
    let initial = f.convert("じょんすみすのうた");
    f.llm.find(&[]);
    assert_eq!(previewed(&mut f, &initial), None);
    assert_eq!(
        f.llm.0.lock().unwrap().searches[0].segments[0],
        ["ジョンスミスの"]
    );
}

#[test]
fn every_clause_is_searched_and_a_number_read_across_segments_is_a_span() {
    let mut f = fixture(settings(true));
    f.engine.set_preview(SEARCHED);
    let initial = f.convert("かいは、あめ。");
    // A clause needs the larger lead of 7 after the cost of its respelled segment.
    f.llm.find(&[(&[1], SHOWN + 8.5, None)]);
    assert_eq!(previewed(&mut f, &initial).as_deref(), Some("回は、飴。"));
    {
        let script = f.llm.0.lock().unwrap();
        // One search for each clause, from the left. The later one follows
        // the spelling that the earlier one settled, not the displayed one.
        let contexts: Vec<_> = script.searches.iter().map(|l| l.context.clone()).collect();
        assert_eq!(contexts, [CONTEXT.to_owned(), format!("{CONTEXT}回は、")]);
        assert!(script.searches.iter().all(|l| l.segments.len() == 1));
    }
    // 八 and 市 read as one number: the kanji numerals span both segments.
    let mut f = fixture(settings(true));
    f.engine.set_preview(SEARCHED);
    let initial = f.convert("はちいちせたい");
    assert_eq!(surface(initial.preedit.as_ref().unwrap()), "八市世帯");
    f.llm.find(&[(&[SPAN_STEP, 0], SHOWN + 8.0, None)]);
    // The notation of the accepted number is compared next, and digits lead.
    f.llm.want(&["81世帯"]);
    assert_eq!(previewed(&mut f, &initial).as_deref(), Some("81世帯"));
    let script = f.llm.0.lock().unwrap();
    let lattice = &script.searches[0];
    assert_eq!(lattice.spans.len(), 1);
    assert_eq!(
        (
            lattice.spans[0].first,
            lattice.spans[0].end,
            lattice.spans[0].text.as_str()
        ),
        (0, 2, "八一")
    );
    let notation = script.jobs.last().unwrap();
    assert_eq!(notation.candidates[..2], ["八一世帯", "81世帯"]);
}

#[test]
fn punctuation_alone_gives_a_single_word_no_context() {
    for reading in ["きかん", "きかん。", "こうえん。", "こうえん．"] {
        let mut f = fixture(settings(true));
        f.engine.set_preview(SEARCHED);
        f.context.preceding_text.clear();
        let initial = f.convert(reading);
        f.llm.find(&[(&[1], SHOWN + 9.0, None)]);
        assert_eq!(previewed(&mut f, &initial), None, "{reading}");
        assert!(!page(&initial).refinement_pending, "{reading}");
        assert_eq!(f.calls.lock().unwrap().searches, 0, "{reading}");
        assert_eq!(f.llm.jobs(), 0, "{reading}");
    }
}

#[test]
fn a_word_before_a_period_can_use_committed_text_or_a_previous_clause() {
    for (preceding, reading, expected, context) in [
        (CONTEXT, "こうえん。", "講演。", CONTEXT),
        ("", "かいは、あめ。", "回は、飴。", "回は、"),
        ("", "さて、きかん。", "さて、機関。", "さて、"),
    ] {
        let mut f = fixture(settings(true));
        f.engine.set_preview(SEARCHED);
        f.context.preceding_text = preceding.into();
        let initial = f.convert(reading);
        f.llm.find(&[(&[1], SHOWN + 9.0, None)]);
        assert_eq!(previewed(&mut f, &initial).as_deref(), Some(expected));
        let script = f.llm.0.lock().unwrap();
        assert_eq!(script.searches.last().unwrap().context, context);
    }
}

#[test]
fn a_window_at_the_beginning_of_a_field_is_searched_from_its_first_segment() {
    for (reading, expected) in [
        ("こうえんをきく", "講演を聞く"),
        ("こうえんであそびます", "公園で遊びます"),
        ("こうえんをききました", "講演を聞きました"),
    ] {
        let mut f = fixture(settings(true));
        f.engine.set_preview(SEARCHED);
        f.context.preceding_text.clear();
        let initial = f.convert(reading);
        f.llm.find(&[(&[1, 0], SHOWN + 7.0, None)]);
        assert_eq!(previewed(&mut f, &initial).as_deref(), Some(expected));
        let script = f.llm.0.lock().unwrap();
        assert_eq!(script.searches.len(), 1);
        assert_eq!(script.searches[0].context, "");
        assert_eq!(script.searches[0].segments.len(), 2);
        assert!(script.jobs.is_empty());
    }
    // Weights without a beam leave the first segment as it is displayed.
    let mut f = fixture(settings(true));
    f.context.preceding_text.clear();
    let initial = f.convert("こうえんをきく");
    f.llm.want(&["講演を聞く", "効く"]);
    assert_eq!(previewed(&mut f, &initial).as_deref(), Some("公園を効く"));
}

fn live_fixture() -> Fixture {
    let mut f = fixture(Config {
        live_conversion: true,
        live_delay_ms: 100,
        punctuation_commit: true,
        ..settings(true)
    });
    f.engine.set_preview(SEARCHED);
    f.context.preceding_text.clear();
    f.llm.find(&[(&[0, 1], SHOWN + 9.0, None)]);
    f
}

fn wait_for_live(f: &mut Fixture) -> KeyReply {
    let typed = f.text("くるまにのります");
    f.ack(&typed);
    assert_eq!(page(&typed).live_delay_ms, 100);
    std::thread::sleep(std::time::Duration::from_millis(110));
    accept_preview(f, &typed)
}

fn scored_live(f: &mut Fixture) -> KeyReply {
    let live = wait_for_live(f);
    assert_eq!(surface(live.preedit.as_ref().unwrap()), "車に載ります");
    assert!(page(&live).refinement_pending);
    assert!(page(&live).items.is_empty());
    let scored = accept_preview(f, &live);
    assert!(scored.candidates.is_none() && scored.commit.is_none());
    assert_eq!(surface(scored.preedit.as_ref().unwrap()), "車に乗ります");
    scored
}

#[test]
fn live_sentence_commits_the_displayed_spelling_and_never_submits_the_original() {
    for punctuation in [false, true] {
        let mut f = live_fixture();
        scored_live(&mut f);
        let reply = if punctuation {
            f.text(".")
        } else {
            f.special(SpecialKey::Enter)
        };
        let commit = reply.commit.as_ref().unwrap();
        assert_eq!(
            commit.value,
            if punctuation {
                "車に乗ります。"
            } else {
                "車に乗ります"
            }
        );
        assert!(commit.synthetic && commit.transient);
        assert_eq!(f.calls.lock().unwrap().submits, 0);
        f.ack(&reply);
    }
}

#[test]
fn opening_live_sentence_preserves_the_preview_and_the_original_segments() {
    for key in [SpecialKey::Space, SpecialKey::Henkan] {
        let mut f = live_fixture();
        scored_live(&mut f);
        let opened = f.special(key);
        f.ack(&opened);
        assert_eq!(
            page(&opened).refinement_outcome(),
            RefinementOutcome::Evaluated
        );
        assert!(page(&opened).items[0].ai_recommended);
        assert_eq!(page(&opened).selected, 0);
        assert!(!page(&opened).refinement_pending);
        assert_eq!(surface(opened.preedit.as_ref().unwrap()), "車に乗ります");
        let other = f.special(SpecialKey::Down);
        assert_eq!(surface(other.preedit.as_ref().unwrap()), "車に載ります");
        f.ack(&other);
        let back = f.special(SpecialKey::Up);
        assert_eq!(surface(back.preedit.as_ref().unwrap()), "車に乗ります");
        assert_eq!(f.llm.0.lock().unwrap().searches.len(), 1);
    }
}

#[test]
fn editing_live_sentence_restores_the_reading_and_does_not_commit() {
    for append in [false, true] {
        let mut f = live_fixture();
        scored_live(&mut f);
        let reply = if append {
            f.text("ね")
        } else {
            f.special(SpecialKey::Escape)
        };
        assert!(reply.commit.is_none());
        assert_eq!(
            surface(reply.preedit.as_ref().unwrap()),
            if append {
                "くるまにのりますね"
            } else {
                "くるまにのります"
            }
        );
    }
}

#[test]
fn live_sentence_requires_context_access_consent_and_a_compatible_frontend() {
    for case in 0..3 {
        let mut f = live_fixture();
        match case {
            0 => f.context.surrounding_available = false,
            1 => {
                f.engine.configure(Config {
                    live_conversion: true,
                    live_delay_ms: 100,
                    ..settings(false)
                });
            }
            _ => {
                let welcome = f
                    .engine
                    .open(&Hello {
                        max_version: SELECT_PRIVACY_VERSION,
                        ..Hello::for_input()
                    })
                    .unwrap();
                f.connection = welcome.connection;
                f.revision.connection = f.connection;
            }
        }
        let preview = wait_for_live(&mut f);
        assert!(preview.candidates.is_none());
        assert_eq!(f.calls.lock().unwrap().searches, 0);
    }
}

#[test]
fn live_search_waits_for_ack_and_disabling_it_cancels_the_result() {
    let mut f = live_fixture();
    let typed = f.text("くるまにのります");
    f.ack(&typed);
    std::thread::sleep(std::time::Duration::from_millis(110));
    let response::Body::Key(live) = preview_poll(&mut f, &typed) else {
        panic!("missing live preview");
    };
    f.revision = live.revision.unwrap();
    f.seq = live.event_seq;
    assert!(matches!(
        preview_poll(&mut f, &live),
        response::Body::Candidates(CandidateUpdate { pending: true, .. })
    ));
    assert_eq!(f.calls.lock().unwrap().searches, 0);
    f.ack(&live);
    f.engine.configure(settings(true));
    assert!(matches!(
        preview_poll(&mut f, &live),
        response::Body::Candidates(CandidateUpdate { pending: false, .. })
    ));
    assert_eq!(f.calls.lock().unwrap().searches, 0);
    let reply = f.special(SpecialKey::Enter);
    assert_eq!(reply.commit.unwrap().value, "車に載ります");
}

#[test]
fn an_old_live_poll_cannot_replace_further_typing_or_a_commit() {
    for enter in [false, true] {
        let mut f = live_fixture();
        let live = wait_for_live(&mut f);
        let request = Request {
            body: Some(request::Body::Poll(CandidatePoll {
                revision: live.revision,
                candidate_revision: page(&live).candidate_revision,
                preview_event_seq: Some(f.seq + 1),
            })),
        };
        let reply = if enter {
            f.special(SpecialKey::Enter)
        } else {
            f.text("ね")
        };
        if enter {
            assert_eq!(reply.commit.as_ref().unwrap().value, "車に載ります");
        }
        f.ack(&reply);
        let stale = f.engine.handle(f.connection, request).unwrap().unwrap();
        assert!(matches!(
            stale.body,
            Some(response::Body::Candidates(CandidateUpdate {
                pending: false,
                candidates: None,
                ..
            }))
        ));
    }
}

#[test]
fn a_search_can_correct_the_final_verb_and_keep_the_period() {
    for (reading, expected) in [
        ("くるまにのります", "車に乗ります"),
        ("ざっしにのります", "雑誌に載ります"),
        ("かめらでとります．", "カメラで撮ります．"),
    ] {
        let mut f = fixture(settings(true));
        f.engine.set_preview(SEARCHED);
        f.context.preceding_text.clear();
        let initial = f.convert(reading);
        f.llm.find(&[(&[0, 1], SHOWN + 9.0, None)]);
        assert_eq!(previewed(&mut f, &initial).as_deref(), Some(expected));
        let script = f.llm.0.lock().unwrap();
        assert_eq!(script.searches.len(), 1);
        assert!(!script.searches[0].reading.contains('．'));
        assert!(script.jobs.is_empty());
    }
}

#[test]
fn a_sentence_keeps_only_its_learned_or_registered_segments_fixed() {
    let temp = tempfile::tempdir().unwrap();
    let learning = learning_store(&temp);
    assert!(learning.learned(
        1,
        vec![],
        vec![Word {
            reading: "こうえんを".into(),
            value: "公演を".into(),
        }],
        0,
    ));
    learning.flush_with_timeout(PATIENT).unwrap();
    for (learned, registered_last, displayed, corrected, steps) in [
        (false, None, "公園を聞く", "講演を聞く", [1, 0]),
        (true, None, "公演を聞く", "公演を効く", [0, 1]),
        (false, Some("利久"), "公園を利久", "講演を利久", [1, 0]),
    ] {
        for policy in [POLICY, SEARCHED] {
            let backend = Backend {
                registered_last,
                ..Default::default()
            };
            let mut f =
                fixture_with_backend(settings(true), backend, learned.then(|| learning.clone()));
            f.engine.set_preview(policy);
            let initial = f.convert("こうえんをきく");
            assert_eq!(surface(initial.preedit.as_ref().unwrap()), displayed);
            f.llm.find(&[(&steps, SHOWN + 12.0, None)]);
            f.llm.want(&[corrected]);
            assert_eq!(previewed(&mut f, &initial).as_deref(), Some(corrected));
            let script = f.llm.0.lock().unwrap();
            if policy.beam > 0 {
                let lattice = &script.searches[0];
                if learned {
                    assert_eq!(lattice.segments[0], ["公演を"]);
                    assert!(lattice.spans.iter().all(|s| s.first > 0));
                }
                if registered_last.is_some() {
                    assert_eq!(lattice.segments[1], ["利久"]);
                    assert!(lattice.spans.iter().all(|s| s.end <= 1));
                }
            } else {
                let candidates = &script.jobs.last().unwrap().candidates;
                assert_eq!(candidates[0], displayed);
                if learned {
                    assert!(candidates.iter().all(|text| text.starts_with("公演を")));
                }
                if registered_last.is_some() {
                    assert!(candidates.iter().all(|text| text.ends_with("利久")));
                }
            }
        }
    }
}

#[test]
fn digit_style_does_not_override_a_registered_spelling() {
    for registered in ["３匹", "三匹"] {
        let backend = Backend {
            registered_last: Some(registered),
            ..Default::default()
        };
        let mut f = fixture_with_backend(settings(true), backend, None);
        f.engine.set_preview(SEARCHED);
        f.context.preceding_text = DIGIT_CONTEXT.into();
        let initial = f.convert("こうえんのさんびき");
        f.llm.find(&[(&[1, 0], SHOWN + 12.0, None)]);
        f.llm.want(&["公園の3匹"]);
        assert_eq!(
            previewed(&mut f, &initial),
            Some(format!("公園の{registered}"))
        );
    }
}

#[test]
fn a_search_keeps_the_learned_spelling_of_a_name_without_a_dot() {
    let temp = tempfile::tempdir().unwrap();
    let learning = learning_store(&temp);
    assert!(learning.learned(
        1,
        vec![],
        vec![Word {
            reading: "じょんすみすの".into(),
            value: "ジョンスミスの".into(),
        }],
        0,
    ));
    learning.flush_with_timeout(PATIENT).unwrap();
    let mut f = fixture_with_backend(settings(true), Backend::default(), Some(learning));
    f.engine.set_preview(SEARCHED);
    let initial = f.convert("じょんすみすのうた");
    f.llm.find(&[
        (&[0, 0], SHOWN + 20.0, Some("ジョン・スミスの歌")),
        (&[0, 1], SHOWN + 12.0, None),
    ]);
    assert_eq!(
        previewed(&mut f, &initial).as_deref(),
        Some("ジョンスミスの唄")
    );
}

#[test]
fn a_registered_verb_cannot_be_replaced_by_an_ending_comparison() {
    let backend = Backend {
        registered_last: Some("録ります"),
        ..Default::default()
    };
    let mut f = fixture_with_backend(settings(true), backend, None);
    f.context.preceding_text.clear();
    let initial = f.convert("かめらでとります");
    assert_eq!(
        surface(initial.preedit.as_ref().unwrap()),
        "カメラで録ります"
    );
    f.llm.want(&["撮ります"]);
    assert_eq!(previewed(&mut f, &initial), None);
    assert_eq!(f.llm.jobs(), 0);
}

#[test]
fn a_search_without_context_keeps_the_learned_first_segment() {
    let temp = tempfile::tempdir().unwrap();
    let learning = learning_store(&temp);
    assert!(learning.learned(
        1,
        vec![],
        vec![Word {
            reading: "こうえんを".into(),
            value: "講演を".into(),
        }],
        0,
    ));
    learning.flush_with_timeout(PATIENT).unwrap();
    for history_first in [Some("講演を"), None] {
        let backend = Backend {
            history_first,
            ..Default::default()
        };
        let mut f = fixture_with_backend(settings(true), backend, Some(learning.clone()));
        f.engine.set_preview(SEARCHED);
        f.context.preceding_text.clear();
        let initial = f.convert("こうえんをききました");
        assert_eq!(
            surface(initial.preedit.as_ref().unwrap()),
            "講演を聞きました"
        );
        f.llm
            .find(&[(&[1, 0], SHOWN + 20.0, None), (&[0, 1], SHOWN + 9.0, None)]);
        assert_eq!(
            previewed(&mut f, &initial).as_deref(),
            Some("講演を聴きました")
        );
        let script = f.llm.0.lock().unwrap();
        assert_eq!(script.searches.len(), 1);
        assert_eq!(script.searches[0].segments[0], ["講演を"]);
        assert!(script.jobs.is_empty());
    }
}

#[test]
fn a_conversion_behind_text_that_may_not_be_sent_is_scored_without_context() {
    // A time, a date, a path with a comma in a file name, the value of a
    // label, an address, a key written without spaces around it, a line
    // indented with a tab, and a line that holds nothing but its indentation.
    let key = format!("鍵は{}で", "k".repeat(40));
    let cases = [
        "明日の10:30に",
        "2026/11/29の",
        "C:\\資料\\見積、改訂版.xlsxを開いて、",
        "password: hunter2 を",
        "宛先は you@example.com で",
        key.as_str(),
        "\t字下げした行で",
        "\u{3000}",
    ];
    for preceding in cases {
        // The conversion is searched as at the beginning of a field. The
        // worker gets its reading and its spellings, and nothing of the text
        // before it.
        let mut f = fixture(settings(true));
        f.engine.set_preview(SEARCHED);
        f.context.preceding_text = preceding.into();
        let initial = f.convert("こうえんをきく");
        assert!(page(&initial).refinement_pending, "{preceding}");
        f.llm.find(&[(&[1, 0], SHOWN + 7.0, None)]);
        assert_eq!(
            previewed(&mut f, &initial).as_deref(),
            Some("講演を聞く"),
            "{preceding}"
        );
        let script = f.llm.0.lock().unwrap();
        assert_eq!(script.searches.len(), 1, "{preceding}");
        assert_eq!(script.searches[0].context, "", "{preceding}");
        assert_eq!(script.searches[0].segments.len(), 2, "{preceding}");
        // The focused segment is compared in its context only, so no job
        // was offered for it.
        assert_eq!(script.offered, 0, "{preceding}");
        drop(script);

        // Weights without a beam list the texts themselves. The first
        // segment of the conversion is their context, as at the beginning
        // of a field.
        let mut f = fixture(settings(true));
        f.context.preceding_text = preceding.into();
        let initial = f.convert("こうえんをきく");
        f.llm.want(&["講演を聞く", "効く"]);
        assert_eq!(
            previewed(&mut f, &initial).as_deref(),
            Some("公園を効く"),
            "{preceding}"
        );
        let script = f.llm.0.lock().unwrap();
        assert!(!script.jobs.is_empty(), "{preceding}");
        for job in &script.jobs {
            assert_eq!(job.context, "公園を", "{preceding}");
            assert_eq!(job.prefix, "", "{preceding}");
        }
    }
}

#[test]
fn a_window_is_listed_and_scored_where_no_search_is_served() {
    // The registered weights have a beam, but this reranker serves no search.
    let mut f = fixture(settings(true));
    f.engine.set_preview(SEARCHED);
    let initial = f.convert("こうえんをきく");
    f.llm.want(&["講演を聞く"]);
    assert_eq!(previewed(&mut f, &initial).as_deref(), Some("講演を聞く"));
    let script = f.llm.0.lock().unwrap();
    assert!(script.searches.is_empty());
    assert!(
        script
            .jobs
            .iter()
            .any(|job| job.candidates[0] == "公園を聞く")
    );
    drop(script);

    // A list without context must keep the prefix and compare only the verb.
    let mut f = fixture(settings(true));
    f.engine.set_preview(SEARCHED);
    f.context.preceding_text.clear();
    let initial = f.convert("かめらでとります．");
    f.llm.want(&["撮ります"]);
    assert_eq!(
        previewed(&mut f, &initial).as_deref(),
        Some("カメラで撮ります．")
    );
    let script = f.llm.0.lock().unwrap();
    assert!(script.searches.is_empty());
    assert_eq!(script.jobs.len(), 1);
    assert!(script.jobs[0].valid());
    assert_eq!(script.jobs[0].prefix, "カメラで");
    assert_eq!(script.jobs[0].candidates, ["取ります", "撮ります"]);
}

/// Polls once for the sentence preview of a conversion.
fn preview_poll(f: &mut Fixture, initial: &KeyReply) -> response::Body {
    let request = Request {
        body: Some(request::Body::Poll(CandidatePoll {
            revision: Some(f.revision),
            candidate_revision: page(initial).candidate_revision,
            preview_event_seq: Some(f.seq + 1),
        })),
    };
    let response = f.engine.handle(f.connection, request).unwrap().unwrap();
    response.body.unwrap()
}

/// Polls once for the sentence preview and returns the text it displayed, if it changed.
fn previewed(f: &mut Fixture, initial: &KeyReply) -> Option<String> {
    match preview_poll(f, initial) {
        response::Body::Key(reply) => Some(surface(reply.preedit.as_ref().unwrap())),
        response::Body::Candidates(update) => {
            assert!(!update.pending);
            None
        }
        _ => panic!("unexpected response"),
    }
}

#[test]
fn every_clause_is_scored_and_the_accepted_spellings_are_shown_together() {
    for punctuation_method in PunctuationMethod::ALL {
        let [comma, period] = punctuation_method.marks();
        let mut f = fixture(Config {
            punctuation_method,
            ..settings(true)
        });
        let initial = f.convert(&format!("かいは{comma}あめ{period}"));
        assert!(page(&initial).refinement_pending, "{punctuation_method:?}");
        assert_eq!(
            surface(initial.preedit.as_ref().unwrap()),
            format!("会は{comma}雨{period}")
        );
        f.llm.want(&["回は", "飴"]);
        assert_eq!(
            previewed(&mut f, &initial),
            Some(format!("回は{comma}飴{period}"))
        );
        let script = f.llm.0.lock().unwrap();
        // One job for each clause, each with the text displayed before it as context.
        let first = script
            .jobs
            .iter()
            .find(|job| job.candidates.contains(&"回は".to_owned()))
            .unwrap();
        let second = script
            .jobs
            .iter()
            .find(|job| job.candidates.contains(&"飴".to_owned()))
            .unwrap();
        assert_eq!(first.context, CONTEXT);
        assert_eq!(second.context, format!("{CONTEXT}会は{comma}"));
        assert_eq!(
            (first.reading.as_str(), second.reading.as_str()),
            ("カイハ", "アメ")
        );
    }
}

#[test]
fn a_displayed_ascii_period_is_not_a_clause_separator() {
    let mut f = fixture(settings(true));
    let initial = f.convert("あめ.");
    assert!(!page(&initial).refinement_pending);
    assert_eq!(f.llm.jobs(), 0);
}

#[test]
fn an_empty_field_keeps_a_fullwidth_period_outside_the_verb_comparison() {
    let mut f = fixture(settings(true));
    f.context.preceding_text.clear();
    let initial = f.convert("かめらでとります．");
    assert!(page(&initial).refinement_pending);
    f.llm.want(&["撮ります"]);
    assert_eq!(
        previewed(&mut f, &initial).as_deref(),
        Some("カメラで撮ります．")
    );
    let script = f.llm.0.lock().unwrap();
    assert_eq!(script.jobs.len(), 1);
    let job = &script.jobs[0];
    assert_eq!(job.reading, "カメラデトリマス");
    assert_eq!(job.prefix, "カメラで");
    assert_eq!(job.candidates, ["取ります", "撮ります"]);
}

#[test]
fn only_the_accepted_clause_changes_when_the_other_keeps_its_spelling() {
    let mut f = fixture(settings(true));
    let initial = f.convert("かいは、あめ。");
    f.llm.want(&["飴"]);
    assert_eq!(previewed(&mut f, &initial).as_deref(), Some("会は、飴。"));
}

#[test]
fn numbers_follow_committed_digits_after_the_words_are_kept() {
    for (wanted, shown) in [("2位だ", Some("2位だ")), ("二医だった", None)] {
        let mut f = fixture(settings(true));
        f.context.preceding_text = DIGIT_CONTEXT.into();
        let initial = f.convert("にいだ");
        assert_eq!(surface(initial.preedit.as_ref().unwrap()), "二位だ");
        f.llm.want(&[wanted]);
        assert_eq!(previewed(&mut f, &initial).as_deref(), shown);
        let script = f.llm.0.lock().unwrap();
        // The words are compared first, then the same text with its number in digits.
        let last = script.jobs.last().unwrap();
        assert_eq!(last.candidates, ["二位だ", "2位だ"]);
    }
}

#[test]
fn a_number_read_as_separate_words_is_offered_as_one_in_two_notations() {
    for (wanted, shown) in [
        ("81世帯", Some("81世帯")),
        ("八一世帯", Some("八一世帯")),
        ("どれでもない", None),
    ] {
        let mut f = fixture(settings(true));
        let initial = f.convert("はちいちせたい");
        assert_eq!(surface(initial.preedit.as_ref().unwrap()), "八市世帯");
        f.llm.want(&[wanted]);
        assert_eq!(previewed(&mut f, &initial).as_deref(), shown);
        let script = f.llm.0.lock().unwrap();
        // Right after the displayed words: the range cut again as one number,
        // with kanji numerals and with digits.
        let job = script
            .jobs
            .iter()
            .find(|job| job.candidates[0] == "八市世帯")
            .unwrap();
        assert_eq!(job.candidates[1..3], ["八一世帯", "81世帯"]);
        assert_eq!(job.reading, "ハチイチセタイ");
    }
}

#[test]
fn a_number_keeps_kanji_numerals_until_the_words_of_its_window_are_settled() {
    let mut f = fixture(settings(true));
    // A model registered with a second look at each window.
    f.engine.set_preview(kanade_llm::profile::Preview {
        rounds: 2,
        ..POLICY
    });
    let initial = f.convert("はちいちせたい");
    f.llm.want(&["81世帯"]);
    assert_eq!(previewed(&mut f, &initial).as_deref(), Some("81世帯"));
    let script = f.llm.0.lock().unwrap();
    // The focused segment's own job, then three looks at the whole text.
    assert_eq!(script.jobs.len(), 4);
    assert_eq!(
        script.jobs[1].candidates[..3],
        ["八市世帯", "八一世帯", "81世帯"]
    );
    // The second look compares the other words around the number, which is
    // one segment with one spelling.
    assert_eq!(script.jobs[2].candidates, ["八一世帯", "八一世態"]);
    // Then the notation is compared, as for every number.
    assert_eq!(script.jobs[3].candidates, ["八一世帯", "81世帯"]);
}

#[test]
fn a_word_that_reads_like_a_number_is_not_cut_again() {
    let mut f = fixture(settings(true));
    let initial = f.convert("にじゅうに");
    assert_eq!(surface(initial.preedit.as_ref().unwrap()), "二重に");
    f.llm.want(&["22", "二十二"]);
    assert_eq!(previewed(&mut f, &initial), None);
    let script = f.llm.0.lock().unwrap();
    assert!(script.jobs.len() > 1);
    assert!(
        script
            .jobs
            .iter()
            .flat_map(|job| &job.candidates)
            .all(|c| c != "22" && c != "二十二")
    );
}

#[test]
fn a_calendar_year_is_shown_with_the_words_scored_around_it() {
    for (wanted, shown) in [("2001年の飴", "2001年の飴"), ("どれでもない", "2001年の雨")]
    {
        let mut config = settings(true);
        config.calculated_dates = true;
        let mut f = fixture(config);
        let initial = f.convert("にせんいちねんのあめ");
        assert_eq!(surface(initial.preedit.as_ref().unwrap()), "二千一年の雨");
        f.llm.want(&[wanted]);
        assert_eq!(previewed(&mut f, &initial).as_deref(), Some(shown));
        let script = f.llm.0.lock().unwrap();
        // The year has one spelling; only the other segment is compared.
        let job = script.jobs.last().unwrap();
        assert_eq!(job.candidates[0], "2001年の雨");
        assert!(job.candidates.contains(&"2001年の飴".to_owned()));
        assert!(job.candidates.iter().all(|c| !c.contains("二千")));
    }
}

#[test]
fn a_calendar_year_is_shown_without_a_score_that_is_slow() {
    use std::time::{Duration, Instant};
    // Decided changes are displayed once the conversion is older than this.
    let apply = Duration::from_millis(600);
    // Nothing is displayed once it is older than this.
    let expiry = Duration::from_millis(kanade_llm::limits::RESULT_TTL_MS);
    // The second poll has to reach the engine between the two deadlines. When
    // the machine is too busy for the times measured here to show that it did,
    // the conversion is repeated. The reply never decides whether an attempt counts.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(
            Instant::now() < deadline,
            "no poll arrived between the deadlines"
        );
        let mut config = settings(true);
        config.calculated_dates = true;
        let mut f = fixture(config);
        // The engine starts timing the conversion between these two instants.
        let before = Instant::now();
        let initial = f.convert("にせんいちねんのあめ");
        let after = Instant::now();
        // No score arrives. The engine waits for it at first.
        let first = preview_poll(&mut f, &initial);
        if before.elapsed() > apply {
            continue;
        }
        assert!(matches!(first, response::Body::Candidates(update) if update.pending));
        // Past the first deadline the year needs no score.
        std::thread::sleep((apply + Duration::from_millis(1)).saturating_sub(after.elapsed()));
        let shown = previewed(&mut f, &initial);
        if before.elapsed() > expiry {
            continue;
        }
        assert_eq!(shown.as_deref(), Some("2001年の雨"));
        let waiting = f.llm.jobs() as u64;
        assert!(f.llm.cancelled().contains(&waiting));
        break;
    }
}

#[test]
fn width_only_preview_keeps_the_models_default_and_commits_the_displayed_digits() {
    let mut f = fixture(settings(true));
    f.context.preceding_text = DIGIT_CONTEXT.into();
    let initial = f.convert("さんびき");
    assert_eq!(surface(initial.preedit.as_ref().unwrap()), "３匹");
    f.llm.answer(&[Some(0.0), Some(0.0)]);
    let request = Request {
        body: Some(request::Body::Poll(CandidatePoll {
            revision: Some(f.revision),
            candidate_revision: page(&initial).candidate_revision,
            preview_event_seq: Some(f.seq + 1),
        })),
    };
    let response = f.engine.handle(f.connection, request).unwrap().unwrap();
    let Some(response::Body::Key(preview)) = response.body else {
        panic!("expected a width-only preview");
    };
    assert_eq!(surface(preview.preedit.as_ref().unwrap()), "3匹");
    assert!(preview.commit.is_none());
    f.seq = preview.event_seq;
    f.revision = preview.revision.unwrap();
    f.ack(&preview);
    let confirmed = f.special(SpecialKey::Enter);
    assert_eq!(confirmed.commit.as_ref().unwrap().value, "3匹");
}

#[test]
fn a_search_keeps_the_hiragana_of_the_words_after_a_name() {
    let mut f = fixture(settings(true));
    f.engine.set_preview(SEARCHED);
    let initial = f.convert("すみすさんです");
    f.llm.find(&[]);
    assert_eq!(previewed(&mut f, &initial), None);
    {
        let script = f.llm.0.lock().unwrap();
        // さんです follows katakana of the display. The worker is offered
        // neither its katakana nor a kanji for it, and not the name in
        // hiragana, so no score can choose them.
        assert_eq!(
            script.searches[0].segments,
            [vec!["スミス"], vec!["さんです"]]
        );
    }
    // The name itself is left to the weights, its honorific is not.
    let mut f = fixture(settings(true));
    f.engine.set_preview(SEARCHED);
    let initial = f.convert("あんなちゃんと");
    f.llm.find(&[(&[1], SHOWN + 9.0, None)]);
    assert_eq!(
        previewed(&mut f, &initial).as_deref(),
        Some("アンナちゃんと")
    );
    assert_eq!(
        f.llm.0.lock().unwrap().searches[0].segments,
        [["杏奈ちゃんと", "アンナちゃんと", "安奈ちゃんと"]]
    );
}
