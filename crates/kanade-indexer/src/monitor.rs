//! Opt-in source notifications submit bounded jobs to the shared index queue.
//! Relative paths are bounded, kept in memory, and never exposed in status or logs.
use crate::{
    Project, Registry,
    failure::FailureKind,
    management::ScopeQuery,
    scan::Update,
    workflow::{Background, Service, Stage},
};
use anyhow::Result;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Watching,
    Waiting,
    Indexing,
    Backoff,
    Unavailable,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Status {
    pub id: String,
    pub state: State,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Report {
    pub supported: bool,
    pub healthy: bool,
    pub projects: Vec<Status>,
}
impl Report {
    fn update(&mut self, tracks: &BTreeMap<String, Track>, healthy: bool) {
        self.healthy = healthy;
        if self.projects.len() == tracks.len()
            && self
                .projects
                .iter()
                .zip(tracks)
                .all(|(status, (id, track))| status.id == *id && status.state == track.state)
        {
            return;
        }
        self.projects = tracks
            .iter()
            .map(|(id, track)| Status {
                id: id.clone(),
                state: track.state,
            })
            .collect();
    }
}
pub struct Manager {
    stop: Arc<AtomicBool>,
    sender: mpsc::SyncSender<()>,
    report: Arc<Mutex<Report>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Manager {
    pub fn start(data: PathBuf, service: Arc<Service>) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::sync_channel(1);
        let report = Arc::new(Mutex::new(Report {
            supported: !cfg!(windows),
            healthy: !cfg!(windows),
            projects: vec![],
        }));
        let thread = if cfg!(windows) {
            None
        } else {
            let shared = report.clone();
            let stopped = stop.clone();
            let notify = sender.clone();
            Some(
                std::thread::Builder::new()
                    .name("kanade-project-monitor".into())
                    .spawn(move || run(data, service, stopped, shared, notify, receiver))?,
            )
        };
        Ok(Self {
            stop,
            sender,
            report,
            thread,
        })
    }
    pub fn status(&self) -> Report {
        self.report.lock().map(|v| v.clone()).unwrap_or_default()
    }
}
impl Drop for Manager {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            // 既に通知があれば、その通知で停止フラグを確認できる。
            let _ = self.sender.try_send(());
            let _ = thread.join();
        }
    }
}
const MAX_PATHS: usize = 128;

enum Batch {
    Full,
    Files(BTreeSet<String>),
}
impl Batch {
    fn from_event(root: &Path, event: &Event) -> Self {
        // A rename can span projects. Never treat either side as a content edit.
        if !event.need_rescan()
            && matches!(event.kind, EventKind::Modify(ModifyKind::Data(_)))
            && let [path] = event.paths.as_slice()
            && let Ok(relative) = path.strip_prefix(root)
            && let Some(name) = relative.to_str()
            && !name.is_empty()
            && name.len() <= 4096
            && !name.contains('\\')
            && relative.components().all(|part| {
                matches!(part, Component::Normal(n) if !n.as_encoded_bytes().starts_with(b"."))
            })
        {
            Self::Files(BTreeSet::from([name.to_owned()]))
        } else {
            Self::Full
        }
    }

    fn merge(&mut self, other: Self) {
        if let Self::Files(paths) = self
            && let Self::Files(more) = other
        {
            paths.extend(more);
            if paths.len() <= MAX_PATHS {
                return;
            }
        }
        *self = Self::Full;
    }
}

#[derive(Default)]
struct Wake {
    registry: bool,
    rebuild: bool,
    projects: BTreeMap<String, Batch>,
}
struct Track {
    project: Project,
    state: State,
    dirty: Option<Instant>,
    quiet: Instant,
    not_before: Instant,
    backoff: Duration,
    active: Option<(u64, Instant)>,
    generation: Option<u64>,
    pending: Batch,
}
impl Track {
    fn new(project: Project) -> Self {
        let now = Instant::now();
        Self {
            project,
            state: State::Waiting,
            dirty: Some(now),
            quiet: now + Duration::from_millis(500),
            not_before: now,
            backoff: Duration::from_secs(5),
            active: None,
            generation: None,
            pending: Batch::Full,
        }
    }
    fn changed(&mut self, batch: Batch) {
        self.pending.merge(batch);
        let now = Instant::now();
        self.dirty.get_or_insert(now);
        self.quiet = now + Duration::from_millis(500);
    }
    fn update(&self) -> Update {
        match (&self.pending, self.generation) {
            (Batch::Files(paths), Some(generation)) if !paths.is_empty() => Update::Monitored {
                generation,
                paths: paths.iter().cloned().collect(),
            },
            _ => Update::Full,
        }
    }

    fn submitted(&mut self, id: u64, now: Instant) {
        self.active = Some((id, now));
        self.dirty = None;
        self.pending = Batch::Files(BTreeSet::new());
        self.state = State::Indexing;
    }

    /// Takes in how the active job ended. `None` if its status was lost.
    fn finished(&mut self, job: Option<Background>, now: Instant) {
        let (_, started) = self.active.take().expect("active index job");
        let stage = job.as_ref().map(|job| job.stage);
        // The same files would fail in the same way. What ends that is an
        // edit, which is notified, so no scan is due before one.
        let lasting = job
            .as_ref()
            .and_then(|job| job.failure)
            .is_some_and(FailureKind::lasts_until_an_edit);
        // Saves during analysis belong to the next batch, including a second
        // save of the same file. A failed publication invalidates both batches.
        if stage == Some(Stage::Ready) {
            self.generation = job.and_then(|job| job.generation);
        } else {
            self.generation = None;
            if lasting {
                self.pending = Batch::Full;
            } else {
                self.changed(Batch::Full);
            }
        }
        if lasting || matches!(stage, Some(Stage::Ready | Stage::Cancelled)) {
            self.state = if lasting {
                State::Backoff
            } else {
                State::Watching
            };
            self.backoff = Duration::from_secs(5);
            self.not_before = now + (started.elapsed() * 4).max(Duration::from_secs(2));
        } else {
            self.state = State::Backoff;
            self.not_before = now + self.backoff;
            if stage == Some(Stage::Failed) {
                self.backoff = (self.backoff * 2).min(Duration::from_secs(300));
            }
        }
    }

    fn deadline(&self) -> Option<Instant> {
        let since = self.dirty?;
        Some(
            self.not_before
                .max(self.quiet.min(since + Duration::from_secs(2))),
        )
    }
}
fn relevant(root: &Path, event: &Event) -> bool {
    event.paths.is_empty() || event.paths.iter().any(|path| {
        root.starts_with(path) || path.strip_prefix(root).is_ok_and(|relative| {
            relative.ends_with(".git/info/exclude")
                || Path::new(".git/info/exclude").starts_with(relative)
                || !relative.components().any(|part| {
                    matches!(part, Component::Normal(n) if matches!(n.to_str(), Some(".git" | ".hg" | ".svn")))
                })
        })
    })
}
fn observe(
    data: &Path,
    roots: &[(String, PathBuf)],
    wake: Arc<Mutex<Wake>>,
    sender: mpsc::SyncSender<()>,
) -> (Option<RecommendedWatcher>, BTreeSet<String>, bool) {
    let source = roots.to_vec();
    let registry = data.join("registry.json");
    let callback = move |event: notify::Result<Event>| {
        let Ok(mut flags) = wake.lock() else {
            return;
        };
        match event {
            Ok(event) if event.need_rescan() || !matches!(event.kind, EventKind::Access(_)) => {
                let all = event.need_rescan();
                flags.rebuild |= all;
                flags.registry |= all
                    || event
                        .paths
                        .iter()
                        .any(|p| p == &registry || registry.starts_with(p));
                for (id, root) in &source {
                    if !all && relevant(root, &event) {
                        flags
                            .projects
                            .entry(id.clone())
                            .or_insert_with(|| Batch::Files(BTreeSet::new()))
                            .merge(Batch::from_event(root, &event));
                    }
                }
            }
            Err(_) => {
                flags.registry = true;
                flags.rebuild = true;
                // Reattaching the observer schedules a full scan for every root.
            }
            _ => return,
        }
        if flags.registry || !flags.projects.is_empty() {
            let _ = sender.try_send(());
        }
    };
    let mut failed = BTreeSet::new();
    let Ok(mut watcher) = RecommendedWatcher::new(
        callback,
        notify::Config::default().with_follow_symlinks(false),
    ) else {
        return (
            None,
            roots.iter().map(|(id, _)| id.clone()).collect(),
            false,
        );
    };
    let registry_watched = watcher.watch(data, RecursiveMode::NonRecursive).is_ok();
    for (id, root) in roots {
        if watcher.watch(root, RecursiveMode::Recursive).is_err() {
            failed.insert(id.clone());
        }
    }
    (Some(watcher), failed, registry_watched)
}
fn cancel(track: &Track, service: &Service) {
    if let Some((id, _)) = track.active {
        let _ = service.cancel(id);
    }
}
fn bound(data: &Path, project: &Project) -> bool {
    project
        .root
        .canonicalize()
        .is_ok_and(|p| p == project.root && !p.starts_with(data) && !data.starts_with(&p))
        && project
            .directory_binding
            .as_ref()
            .is_some_and(|expected| crate::directory_matches(&project.root, expected))
}
fn next_project(tracks: &BTreeMap<String, Track>, now: Instant) -> Option<String> {
    tracks
        .iter()
        .filter(|(_, track)| {
            track.state != State::Unavailable
                && track.active.is_none()
                && track.deadline().is_some_and(|deadline| deadline <= now)
        })
        .min_by_key(|(_, track)| track.dirty)
        .map(|(id, _)| id.clone())
}
fn next_check(tracks: &BTreeMap<String, Track>, registry: Instant, now: Instant) -> Instant {
    tracks
        .values()
        .filter(|track| track.state != State::Unavailable)
        .filter_map(|track| {
            if track.active.is_some() {
                // 解析キューは完了通知を持たない。実行中だけ進捗を確認する。
                Some(now + Duration::from_millis(250))
            } else {
                track.deadline()
            }
        })
        .fold(registry, Instant::min)
}

fn run(
    data: PathBuf,
    service: Arc<Service>,
    stop: Arc<AtomicBool>,
    report: Arc<Mutex<Report>>,
    sender: mpsc::SyncSender<()>,
    receiver: mpsc::Receiver<()>,
) {
    let wake = Arc::new(Mutex::new(Wake::default()));
    let mut tracks: BTreeMap<String, Track> = BTreeMap::new();
    let mut previous: Option<Registry> = None;
    let mut roots = vec![];
    let mut observer = None;
    let mut registry_watched = false;
    let mut failed = BTreeSet::new();
    let mut retry_observer = Instant::now();
    let mut next_registry = Instant::now();
    let data = data.canonicalize().unwrap_or(data);
    while !stop.load(Ordering::Acquire) {
        let flags = wake
            .lock()
            .map(|mut flags| std::mem::take(&mut *flags))
            .unwrap_or_default();
        let now = Instant::now();
        if flags.registry || now >= next_registry {
            next_registry = now + Duration::from_secs(2);
            match Registry::load(&data) {
                Ok(registry) => {
                    tracks.retain(|_, track| {
                        let keep = registry
                            .projects
                            .iter()
                            .any(|p| p == &track.project && p.enabled && p.monitoring);
                        if !keep {
                            cancel(track, &service);
                        }
                        keep
                    });
                    for project in registry
                        .projects
                        .iter()
                        .filter(|p| p.enabled && p.monitoring)
                    {
                        tracks
                            .entry(project.id.clone())
                            .or_insert_with(|| Track::new(project.clone()));
                    }
                    let current: Vec<_> = tracks
                        .iter()
                        .filter(|(_, t)| bound(&data, &t.project))
                        .map(|(id, t)| (id.clone(), t.project.root.clone()))
                        .collect();
                    // 登録ファイルだけの監視失敗で、正常なソースの再解析を繰り返さない。
                    let retry_watch = observer.is_none()
                        || !failed.is_empty()
                        || (tracks.is_empty() && !registry_watched);
                    if flags.rebuild
                        || current != roots
                        || previous.as_ref() != Some(&registry)
                        || (now >= retry_observer && retry_watch)
                    {
                        // Attach before marking scans dirty; changes during indexing stay pending.
                        let (new, errors, watched) =
                            observe(&data, &current, wake.clone(), sender.clone());
                        observer = new;
                        registry_watched = watched;
                        failed = errors;
                        roots = current;
                        retry_observer = now + Duration::from_secs(5);
                        for track in tracks.values_mut() {
                            track.changed(Batch::Full);
                        }
                    } else if retry_watch {
                        next_registry = next_registry.min(retry_observer);
                    } else if tracks.is_empty() {
                        // 監視開始直後は短い間隔で再確認し、通知の取りこぼしを補う。
                        // 監視中の承認がある場合は従来の 2 秒ごとの確認を保つ。
                        next_registry = now + Duration::from_secs(10);
                    }
                    for track in tracks.values_mut() {
                        if !roots.iter().any(|(id, _)| id == &track.project.id)
                            || failed.contains(&track.project.id)
                        {
                            cancel(track, &service);
                            track.state = State::Unavailable;
                        } else if track.state == State::Unavailable {
                            track.state = State::Waiting;
                            track.changed(Batch::Full);
                        }
                    }
                    previous = Some(registry);
                }
                Err(_) => {
                    for track in tracks.values() {
                        cancel(track, &service);
                    }
                    tracks.clear();
                    observer = None;
                    registry_watched = false;
                    roots.clear();
                    previous = None;
                    if let Ok(mut status) = report.lock() {
                        status.healthy = false;
                        status.projects.clear();
                    }
                    let _ = receiver
                        .recv_timeout(next_registry.saturating_duration_since(Instant::now()));
                    continue;
                }
            }
        }
        for (id, batch) in flags.projects {
            if let Some(track) = tracks.get_mut(&id) {
                track.changed(batch);
            }
        }
        for track in tracks.values_mut() {
            if track.state == State::Unavailable {
                continue;
            }
            if let Some((id, _)) = track.active {
                match service.background_status(id) {
                    Some(job) if !job.stage.finished() => {}
                    ended => track.finished(ended, now),
                }
            }
        }
        if !stop.load(Ordering::Acquire)
            && let Some(id) = next_project(&tracks, now)
        {
            let track = tracks.get_mut(&id).expect("selected track");
            let Some(registry) = &previous else {
                continue;
            };
            let query = ScopeQuery {
                revision: registry.revision,
                id: track.project.id.clone(),
                approval: track.project.approval,
            };
            match service.submit_background(query, track.update()) {
                Ok(job) => {
                    if let Ok(id) = job.id.parse() {
                        track.submitted(id, now);
                    }
                }
                Err(_) => {
                    track.state = State::Waiting;
                    track.not_before = now + Duration::from_secs(1);
                }
            }
        }
        if let Ok(mut status) = report.lock() {
            status.update(&tracks, observer.is_some() && failed.is_empty());
        }
        let deadline = next_check(&tracks, next_registry, now);
        let _ = receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
    for track in tracks.values() {
        cancel(track, &service);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track() -> Track {
        Track::new(Project {
            id: "sample".into(),
            approval: 1,
            root: "source".into(),
            directory_binding: None,
            monitoring: true,
            apps: vec!["com.example.Editor".into()],
            enabled: true,
            readings: BTreeMap::new(),
        })
    }

    #[test]
    fn idle_checks_and_pending_work_use_their_own_deadlines() {
        let now = Instant::now();
        let registry = now + Duration::from_secs(2);
        let mut tracks = BTreeMap::new();
        assert_eq!(next_check(&tracks, registry, now), registry);
        let mut track = sample_track();
        track.dirty = None;
        track.state = State::Watching;
        tracks.insert("sample".into(), track);
        assert_eq!(next_check(&tracks, registry, now), registry);

        let track = tracks.get_mut("sample").unwrap();
        track.not_before = now;
        track.dirty = Some(now);
        track.quiet = now + Duration::from_millis(500);
        assert_eq!(
            next_check(&tracks, registry, now),
            now + Duration::from_millis(500)
        );
        // 連続保存でも最初の変更から 2 秒で処理を始める。失敗時の再試行制限は守る。
        let track = tracks.get_mut("sample").unwrap();
        track.dirty = Some(now - Duration::from_millis(1800));
        assert_eq!(
            next_check(&tracks, registry, now),
            now + Duration::from_millis(200)
        );
        tracks.get_mut("sample").unwrap().not_before = now + Duration::from_secs(5);
        assert_eq!(next_check(&tracks, registry, now), registry);
        tracks.get_mut("sample").unwrap().active = Some((1, now));
        assert_eq!(
            next_check(&tracks, registry, now),
            now + Duration::from_millis(250)
        );
        tracks.get_mut("sample").unwrap().state = State::Unavailable;
        assert_eq!(next_check(&tracks, registry, now), registry);
    }

    #[test]
    fn unchanged_report_keeps_the_same_project_ids() {
        let mut report = Report::default();
        let mut tracks = BTreeMap::from([("sample".into(), sample_track())]);
        report.update(&tracks, true);
        let id = report.projects[0].id.as_ptr();
        report.update(&tracks, false);
        assert!(!report.healthy);
        assert_eq!(report.projects[0].id.as_ptr(), id);
        tracks.get_mut("sample").unwrap().state = State::Unavailable;
        report.update(&tracks, true);
        assert!(report.projects[0].state == State::Unavailable);
        tracks.clear();
        report.update(&tracks, true);
        assert!(report.projects.is_empty());
    }

    #[test]
    fn shutdown_wakes_the_waiter_even_when_a_notification_is_pending() {
        for pending in [false, true] {
            let (sender, receiver) = mpsc::sync_channel(1);
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            if pending {
                sender.try_send(()).unwrap();
            }
            let (done, result) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                while receiver.recv_timeout(Duration::from_secs(5)).is_ok() {
                    if stopped.load(Ordering::Acquire) {
                        done.send(()).unwrap();
                        break;
                    }
                }
            });
            drop(Manager {
                stop,
                sender,
                report: Default::default(),
                thread: Some(thread),
            });
            result.try_recv().unwrap();
        }
    }

    fn track(id: &str) -> Track {
        let project: Project = serde_json::from_value(serde_json::json!({
            "id":id,"approval":7,"root":"source","apps":["com.example.Editor"],"enabled":true,"readings":{}
        })).unwrap();
        assert!(!project.monitoring);
        Track::new(project)
    }

    /// How a job ended. Without a stage its status was lost.
    fn ended(
        stage: Option<Stage>,
        generation: u64,
        failure: Option<FailureKind>,
    ) -> Option<Background> {
        stage.map(|stage| Background {
            stage,
            generation: Some(generation),
            failure,
        })
    }

    fn edit(path: &str) -> Batch {
        let root = Path::new("source");
        let kind = EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content));
        Batch::from_event(root, &Event::new(kind).add_path(root.join(path)))
    }

    #[test]
    fn only_bounded_regular_edits_can_reuse_a_generation() {
        use notify::event::{CreateKind, RemoveKind, RenameMode};
        let root = Path::new("source");
        let mut batch = edit("one.rs");
        for _ in 0..=MAX_PATHS {
            batch.merge(edit("one.rs"));
        }
        assert!(
            matches!(&batch, Batch::Files(paths) if paths.len() == 1 && paths.contains("one.rs"))
        );
        for i in 0..MAX_PATHS {
            batch.merge(edit(&format!("file{i}.rs")));
        }
        batch.merge(edit("one.rs"));
        assert!(matches!(batch, Batch::Full));

        for kind in [
            EventKind::Any,
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            EventKind::Remove(RemoveKind::File),
            EventKind::Remove(RemoveKind::Folder),
        ] {
            let event = Event::new(kind).add_path(root.join("one.rs"));
            assert!(matches!(Batch::from_event(root, &event), Batch::Full));
        }
        for path in [
            "",
            "../outside.rs",
            ".gitignore",
            ".ignore",
            ".git/info/exclude",
        ] {
            assert!(matches!(edit(path), Batch::Full));
        }
        let kind = EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content));
        let event = Event::new(kind)
            .add_path(root.join("one.rs"))
            .set_flag(notify::event::Flag::Rescan);
        assert!(matches!(Batch::from_event(root, &event), Batch::Full));
    }

    #[test]
    fn pending_saves_survive_publication_failure_cancellation_and_lost_status() {
        let now = Instant::now();
        for stage in [
            Some(Stage::Ready),
            Some(Stage::Failed),
            Some(Stage::Cancelled),
            None,
        ] {
            let mut track = track("sample");
            track.changed(edit("one.rs"));
            assert!(matches!(track.update(), Update::Full));
            track.submitted(1, now);
            track.changed(edit("one.rs"));
            track.finished(ended(Some(Stage::Ready), 5, None), now);
            assert!(
                matches!(track.update(), Update::Monitored { generation: 5, paths } if paths == ["one.rs"])
            );
            track.submitted(2, now);
            track.changed(edit("one.rs"));
            track.changed(edit("two.rs"));
            track.finished(ended(stage, 6, None), now);
            assert!(track.dirty.is_some());
            assert!(track.deadline().is_some_and(|deadline| deadline > now));
            if stage == Some(Stage::Ready) {
                assert!(
                    matches!(track.update(), Update::Monitored { generation: 6, paths } if paths == ["one.rs", "two.rs"])
                );
            } else {
                assert!(matches!(track.update(), Update::Full));
            }
        }
    }

    #[test]
    fn a_failure_that_only_an_edit_ends_is_not_scanned_again_before_one() {
        use FailureKind::{
            AnalysisLimitExceeded, AnalysisTimedOut, OversizedSources, SyntaxErrors,
            TooManyIdentifiers, UnreadableEntries,
        };
        let now = Instant::now();
        let hour = now + Duration::from_secs(3600);
        for (failure, lasting) in [
            (Some(SyntaxErrors), true),
            (Some(OversizedSources), true),
            (Some(TooManyIdentifiers), true),
            // These can pass by themselves, and so can what has no name.
            (Some(AnalysisTimedOut), false),
            (Some(AnalysisLimitExceeded), false),
            (Some(UnreadableEntries), false),
            (None, false),
        ] {
            let mut tracks = BTreeMap::from([("sample".into(), track("sample"))]);
            let fail = |tracks: &mut BTreeMap<String, Track>| {
                let track = tracks.get_mut("sample").unwrap();
                track.submitted(1, now);
                track.finished(ended(Some(Stage::Failed), 0, failure), now);
            };
            for _ in 0..3 {
                fail(&mut tracks);
                let due = next_project(&tracks, hour).is_some();
                assert_eq!(due, !lasting, "{failure:?}");
                // It still shows as one that failed.
                assert!(tracks["sample"].state == State::Backoff);
            }
            if !lasting {
                continue;
            }
            assert_eq!(next_check(&tracks, hour, now), hour);
            // An edit is scanned soon, whatever failed before, and wholly.
            let edited = tracks.get_mut("sample").unwrap();
            edited.changed(edit("one.rs"));
            assert!(matches!(edited.update(), Update::Full));
            let soon = Instant::now() + Duration::from_secs(5);
            assert!(next_project(&tracks, soon).is_some());
            // So is one that was saved while the scan that failed ran.
            let edited = tracks.get_mut("sample").unwrap();
            edited.submitted(2, now);
            edited.changed(edit("one.rs"));
            edited.finished(ended(Some(Stage::Failed), 0, failure), now);
            assert!(matches!(edited.update(), Update::Full));
            assert!(next_project(&tracks, soon).is_some());
        }
    }

    #[test]
    fn an_older_waiting_project_precedes_a_frequently_changed_project() {
        let now = Instant::now();
        let make = |id: &str, age: Duration| {
            let mut track = track(id);
            track.dirty = Some(now - age);
            track.not_before = now;
            track.quiet = now;
            track
        };
        let mut tracks = BTreeMap::from([
            ("a-hot".into(), make("a-hot", Duration::from_secs(1))),
            (
                "z-waiting".into(),
                make("z-waiting", Duration::from_secs(5)),
            ),
        ]);
        assert_eq!(next_project(&tracks, now).as_deref(), Some("z-waiting"));
        tracks.get_mut("z-waiting").unwrap().active = Some((7, now));
        assert_eq!(next_project(&tracks, now).as_deref(), Some("a-hot"));
    }
    #[test]
    fn notification_filter_preserves_ignore_file_changes_and_excludes_vcs_internals() {
        let root = Path::new("project");
        for (path, expected) in [
            ("project/.git/index", false),
            ("project/.git/info", true),
            ("project/.git/info/exclude", true),
            ("project/nested/.git/info/exclude", true),
            ("project/.gitignore", true),
            ("project/build/main.rs", true),
            ("other/main.rs", false),
        ] {
            let event = Event::new(EventKind::Any).add_path(path.into());
            assert_eq!(relevant(root, &event), expected);
        }
    }
    #[test]
    #[ignore = "requires native notifications and the pinned analyzer; set KANADE_ASTRO_SIGHT"]
    #[cfg(not(windows))]
    fn monitoring_is_opt_in_restarts_and_stops_without_replacing_a_failed_generation() {
        fn wait(mut ready: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(45);
            while !ready() {
                assert!(Instant::now() < deadline, "monitor deadline exceeded");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let analyzer = PathBuf::from(std::env::var_os("KANADE_ASTRO_SIGHT").expect("set analyzer"));
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("source");
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join("one.rs"), "pub struct CacheRequest;\n").unwrap();
        let data = temp.path().join("data");
        let mut registry = Registry::default();
        registry.projects.push(Project {
            id: "sample".into(),
            approval: 7,
            root: root.clone(),
            directory_binding: Some(crate::directory_binding(&root).unwrap()),
            monitoring: false,
            apps: vec!["com.example.Editor".into()],
            enabled: true,
            readings: Default::default(),
        });
        registry.save(&data).unwrap();
        let service = Arc::new(Service::start(data.clone(), analyzer, || true).unwrap());
        let manager = Manager::start(data.clone(), service.clone()).unwrap();
        wait(|| manager.status().healthy);
        assert!(!data.join("sample/current.json").exists());
        let enable = |enabled| {
            let registry = Registry::load(&data).unwrap();
            crate::management::apply(
                &data,
                crate::management::Edit {
                    revision: registry.revision,
                    id: "sample".into(),
                    approval: 7,
                    operation: crate::management::Operation::SetMonitoring { enabled },
                },
            )
            .unwrap();
        };
        enable(true);
        let contains = |reading: &str, value: &str| {
            crate::Catalog::load(&data).is_ok_and(|catalog| {
                catalog
                    .lookup("com.example.Editor", reading)
                    .contains(&value.to_string())
            })
        };
        wait(|| contains("キャッシュリクエスト", "CacheRequest"));
        std::fs::write(root.join("two.rs"), "pub struct JsonParser;\n").unwrap();
        wait(|| contains("ジェイソンパーサー", "JsonParser"));
        let pointer = data.join("sample/current.json");
        let before = std::fs::read(&pointer).unwrap();
        std::fs::write(root.join("two.rs"), "pub struct Broken {\n").unwrap();
        wait(|| {
            manager
                .status()
                .projects
                .iter()
                .any(|p| p.state == State::Backoff)
        });
        assert_eq!(std::fs::read(&pointer).unwrap(), before);
        std::fs::write(root.join("two.rs"), "pub struct NetworkClient;\n").unwrap();
        wait(|| contains("ネットワーククライアント", "NetworkClient"));
        std::fs::rename(root.join("two.rs"), root.join("renamed.rs")).unwrap();
        wait(|| {
            let n: u64 = crate::read_json(&pointer).unwrap();
            let snapshot: crate::Generation =
                crate::read_json(&data.join(format!("sample/generation-{n}.json"))).unwrap();
            snapshot.files.contains_key("renamed.rs") && !snapshot.files.contains_key("two.rs")
        });
        std::fs::remove_file(root.join("renamed.rs")).unwrap();
        wait(|| {
            contains("キャッシュリクエスト", "CacheRequest")
                && !contains("ネットワーククライアント", "NetworkClient")
        });
        enable(false);
        wait(|| manager.status().projects.is_empty());
        let before = std::fs::read(&pointer).unwrap();
        std::fs::write(root.join("three.rs"), "pub struct DatabaseConnection;\n").unwrap();
        std::thread::sleep(Duration::from_millis(750));
        assert_eq!(std::fs::read(&pointer).unwrap(), before);
        drop(manager);
        enable(true);
        let restarted = Manager::start(data.clone(), service).unwrap();
        wait(|| contains("データベースコネクション", "DatabaseConnection"));
        std::fs::rename(&root, temp.path().join("old")).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("other.rs"), "pub struct Unapproved;\n").unwrap();
        wait(|| {
            restarted
                .status()
                .projects
                .iter()
                .any(|p| p.state == State::Unavailable)
        });
        let registry = Registry::load(&data).unwrap();
        assert!(crate::scan::index(&data, "sample", Path::new("unused"), None).is_err());
        assert!(registry.projects[0].monitoring);
        drop(restarted);
    }
}
