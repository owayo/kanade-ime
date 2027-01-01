//! Explicit project approval and indexing jobs. Status retains metadata only.
use crate::{
    Project, Registry, directory_binding,
    failure::{Failure, FailureKind},
    management::{ScopeQuery, valid_apps},
    scan, valid_id,
};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) struct Control(AtomicU8);
impl Control {
    pub(crate) fn new() -> Self {
        Self(AtomicU8::new(0))
    }
    pub(crate) fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == 2
    }
    pub(crate) fn cancel(&self) -> bool {
        matches!(
            self.0
                .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire),
            Ok(_) | Err(2)
        )
    }
    pub(crate) fn publish(&self) -> Result<()> {
        self.0
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| anyhow::anyhow!("index cancelled"))
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequest {
    pub revision: u64,
    pub id: String,
    pub root: PathBuf,
    pub apps: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preview {
    pub token: String,
    pub revision: u64,
    pub id: String,
    pub root: PathBuf,
    pub apps: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Approve { token: String },
    Index { query: ScopeQuery },
    Reading { edit: crate::overrides::Edit },
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Queued,
    Preparing,
    Indexing,
    Reloading,
    Ready,
    Failed,
    Cancelled,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub id: String,
    pub state: Stage,
    pub saved_revision: Option<String>,
    pub terms: Option<usize>,
    pub reloaded: bool,
    /// A fixed name. That of a failure tells its cause where one is known.
    pub reason: Option<String>,
    /// How many files are at fault, for a failure that is one of files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<usize>,
}
impl Stage {
    pub(crate) fn finished(self) -> bool {
        matches!(self, Self::Ready | Self::Failed | Self::Cancelled)
    }
}
impl Status {
    pub fn finished(&self) -> bool {
        self.state.finished()
    }
}
struct Plan {
    request: ApprovalRequest,
    binding: String,
    expires: Instant,
}

fn prepare_approval(data: &Path, mut request: ApprovalRequest) -> Result<Plan> {
    ensure!(
        valid_id(&request.id) && valid_apps(&request.apps),
        "invalid approval"
    );
    let registry = Registry::load(data)?;
    ensure!(
        registry.revision == request.revision && registry.can_approve(data, &request.id)?,
        "approval changed"
    );
    request.root = request.root.canonicalize()?;
    // The CLI may be creating the very first approval.
    std::fs::create_dir_all(data)?;
    let storage = data.canonicalize()?;
    ensure!(
        !request.root.starts_with(&storage) && !storage.starts_with(&request.root),
        "source overlaps storage"
    );
    let binding = directory_binding(&request.root)?;
    Ok(Plan {
        request,
        binding,
        expires: Instant::now() + Duration::from_secs(300),
    })
}

/// Save an explicit CLI approval without starting the indexing service.
pub fn approve_project(data: &Path, request: ApprovalRequest) -> Result<()> {
    let plan = prepare_approval(data, request)?;
    approve(data, plan)?;
    Ok(())
}
struct Slot {
    status: Status,
    generation: Option<u64>,
    failure: Option<FailureKind>,
    control: Arc<Control>,
    background: bool,
}
/// What a monitor learns of a job it submitted.
pub(crate) struct Background {
    pub(crate) stage: Stage,
    pub(crate) generation: Option<u64>,
    pub(crate) failure: Option<FailureKind>,
}
/// Why a job failed, for a log that keeps fixed names and numbers only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failed {
    /// The cause, if it has a name.
    pub kind: Option<FailureKind>,
    pub files: Option<usize>,
    /// The approval or the reading was saved before the job failed.
    pub saved: bool,
}
impl Failed {
    fn reason(&self) -> &'static str {
        match self.kind {
            Some(kind) => kind.code(),
            None if self.saved => "index_failed",
            None => "approval_or_index_failed",
        }
    }
}
struct State {
    next: u64,
    plans: BTreeMap<u64, Plan>,
    jobs: BTreeMap<u64, Slot>,
}
impl State {
    /// A number above every earlier one, for a preview or an accepted job.
    fn number(&mut self) -> Result<u64> {
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("project identity exhausted"))?;
        Ok(self.next)
    }
}
enum Input {
    Approve(Plan),
    Index(Project),
    Reading(crate::overrides::Edit),
}
impl Input {
    fn project(&self) -> &str {
        match self {
            Self::Approve(plan) => &plan.request.id,
            Self::Index(project) => &project.id,
            Self::Reading(edit) => &edit.query.id,
        }
    }
}
struct Job {
    id: u64,
    input: Input,
    update: scan::Update,
    control: Arc<Control>,
    background: bool,
}
pub struct Service {
    data: PathBuf,
    state: Arc<Mutex<State>>,
    tx: mpsc::SyncSender<Job>,
}

fn identity() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}
fn registry_project(data: &Path, query: &ScopeQuery) -> Result<Project> {
    let registry = Registry::load(data)?;
    ensure!(
        registry.revision == query.revision && valid_id(&query.id),
        "project changed"
    );
    registry.ensure_exclusive_storage(data, &query.id)?;
    registry
        .projects
        .into_iter()
        .find(|project| {
            project.id == query.id && project.approval == query.approval && project.enabled
        })
        .ok_or_else(|| anyhow::anyhow!("project changed or disabled"))
}
/// A foreground CLI scan observes the same approval snapshot as a queued job.
pub fn index_once(
    data: &Path,
    query: &ScopeQuery,
    binary: &Path,
    changed: Option<Vec<String>>,
) -> Result<usize> {
    let project = registry_project(data, query)?;
    let update = changed.map_or(scan::Update::Full, scan::Update::Manual);
    scan::index_bound(data, &project, binary, None, update).map(scan::PublishedIndex::report_terms)
}

/// The standalone CLI saves the edit without starting the engine's queue.
pub fn save_reading(data: &Path, edit: crate::overrides::Edit) -> Result<()> {
    registry_project(data, &edit.query)?;
    crate::overrides::apply(data, edit)?;
    Ok(())
}

impl Service {
    pub fn start(
        data: PathBuf,
        analyzer: PathBuf,
        notify: impl Fn() -> bool + Send + 'static,
    ) -> Result<Self> {
        Self::start_reporting(data, analyzer, notify, |_| {})
    }
    /// Starts a service that also tells `report` why a job failed. An
    /// automatic job that keeps failing in the same way is reported once.
    pub fn start_reporting(
        data: PathBuf,
        analyzer: PathBuf,
        notify: impl Fn() -> bool + Send + 'static,
        report: impl Fn(Failed) + Send + 'static,
    ) -> Result<Self> {
        // Every change of the approvals takes its lock for itself. Whoever
        // holds one now does not keep the service from starting.
        crate::lock_folder(&data)?;
        let state = Arc::new(Mutex::new(State {
            next: identity().max(1),
            plans: BTreeMap::new(),
            jobs: BTreeMap::new(),
        }));
        let shared = state.clone();
        let folder = data.clone();
        let (tx, rx) = mpsc::sync_channel::<Job>(2);
        std::thread::Builder::new()
            .name("kanade-project-jobs".into())
            .spawn(move || {
                // How the last job of a project failed. Projects are few.
                let mut failing = BTreeMap::new();
                while let Ok(job) = rx.recv() {
                    let project = job.input.project().to_owned();
                    let background = job.background;
                    let stage = run(job, &folder, &analyzer, &shared, &notify, |failed| {
                        let before = failing.insert(project.clone(), failed);
                        if !background || before != Some(failed) {
                            report(failed);
                        }
                    });
                    if stage == Stage::Ready {
                        failing.remove(&project);
                    }
                }
            })?;
        Ok(Self { data, state, tx })
    }
    pub fn prepare(&self, request: ApprovalRequest) -> Result<Preview> {
        let plan = prepare_approval(&self.data, request)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("project state unavailable"))?;
        state.plans.retain(|_, plan| plan.expires > Instant::now());
        // Repeated review must not lock the current window out. Evicting an
        // older preview only makes its later submission fail closed.
        while state.plans.len() >= 4 {
            state.plans.pop_first();
        }
        let id = state.number()?;
        let request = &plan.request;
        let preview = Preview {
            token: id.to_string(),
            revision: request.revision,
            id: request.id.clone(),
            root: request.root.clone(),
            apps: request.apps.clone(),
        };
        state.plans.insert(id, plan);
        Ok(preview)
    }
    pub fn submit(&self, request: Request) -> Result<Status> {
        self.submit_inner(request, None)
    }
    pub(crate) fn submit_background(
        &self,
        query: ScopeQuery,
        update: scan::Update,
    ) -> Result<Status> {
        self.submit_inner(Request::Index { query }, Some(update))
    }
    fn submit_inner(&self, request: Request, update: Option<scan::Update>) -> Result<Status> {
        let background = update.is_some();
        let indexed = match &request {
            Request::Index { query } => Some(registry_project(&self.data, query)?),
            _ => None,
        };
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("project state unavailable"))?;
        ensure!(
            !state
                .jobs
                .values()
                .any(|slot| !slot.status.finished() && (background || !slot.background)),
            "project job already running"
        );
        let input = match request {
            Request::Approve { token } => {
                // The token only finds the preview. Jobs accepted since then
                // have higher numbers, and the lowest number is forgotten
                // first.
                let plan = state
                    .plans
                    .remove(&token.parse::<u64>()?)
                    .ok_or_else(|| anyhow::anyhow!("approval preview unavailable"))?;
                ensure!(plan.expires > Instant::now(), "approval preview expired");
                Input::Approve(plan)
            }
            Request::Index { .. } => Input::Index(indexed.expect("checked index request")),
            Request::Reading { edit } => {
                ensure!(edit.valid(), "invalid reading edit");
                registry_project(&self.data, &edit.query)?;
                Input::Reading(edit)
            }
        };
        let id = state.number()?;
        if !background {
            for slot in state
                .jobs
                .values()
                .filter(|slot| slot.background && !slot.status.finished())
            {
                let _ = slot.control.cancel();
            }
        }
        let status = Status {
            id: id.to_string(),
            state: Stage::Queued,
            saved_revision: None,
            terms: None,
            reloaded: false,
            reason: None,
            files: None,
        };
        let control = Arc::new(Control::new());
        self.tx
            .try_send(Job {
                id,
                input,
                update: update.unwrap_or(scan::Update::Full),
                control: control.clone(),
                background,
            })
            .map_err(|_| anyhow::anyhow!("project service unavailable"))?;
        state.jobs.insert(
            id,
            Slot {
                status: status.clone(),
                generation: None,
                failure: None,
                control,
                background,
            },
        );
        while state.jobs.len() > 16 {
            state.jobs.pop_first();
        }
        Ok(status)
    }
    pub(crate) fn background_status(&self, id: u64) -> Option<Background> {
        let state = self.state.lock().ok()?;
        let slot = state.jobs.get(&id)?;
        Some(Background {
            stage: slot.status.state,
            generation: slot.generation,
            failure: slot.failure,
        })
    }
    pub fn status(&self, id: u64) -> Result<Vec<Status>> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("project state unavailable"))?;
        if id == 0 {
            Ok(state
                .jobs
                .values()
                .map(|slot| slot.status.clone())
                .collect())
        } else {
            Ok(vec![
                state
                    .jobs
                    .get(&id)
                    .ok_or_else(|| anyhow::anyhow!("project job unavailable"))?
                    .status
                    .clone(),
            ])
        }
    }
    pub fn cancel(&self, id: u64) -> Result<Status> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("project state unavailable"))?;
        let slot = state
            .jobs
            .get_mut(&id)
            .ok_or_else(|| anyhow::anyhow!("project job unavailable"))?;
        if !slot.status.finished() {
            ensure!(slot.control.cancel(), "index publication already started");
            slot.status.reason = Some("cancellation_requested".into());
        }
        Ok(slot.status.clone())
    }
}
fn update(state: &Mutex<State>, id: u64, change: impl FnOnce(&mut Slot)) {
    if let Ok(mut state) = state.lock()
        && let Some(slot) = state.jobs.get_mut(&id)
    {
        change(slot);
    }
}
fn approve(data: &Path, plan: Plan) -> Result<(Project, u64)> {
    let mut registry = Registry::load(data)?;
    let preview = plan.request;
    ensure!(
        registry.revision == preview.revision && registry.can_approve(data, &preview.id)?,
        "approval changed"
    );
    crate::RootIdentity::approved(&preview.root, Some(&plan.binding))?;
    let approval = identity().max(
        registry
            .projects
            .iter()
            .map(|project| project.approval)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("approval identity exhausted"))?,
    );
    let project = Project {
        id: preview.id,
        approval,
        root: preview.root,
        monitoring: false,
        directory_binding: Some(plan.binding),
        apps: preview.apps,
        enabled: true,
        readings: Default::default(),
    };
    registry.projects.push(project.clone());
    registry.save(data)?;
    Ok((project, registry.revision))
}
/// Runs one job and returns how it ended. A failure is reported before its
/// status shows it.
fn run(
    job: Job,
    data: &Path,
    analyzer: &Path,
    state: &Mutex<State>,
    notify: &impl Fn() -> bool,
    report: impl FnOnce(Failed),
) -> Stage {
    let mut saved = None;
    update(state, job.id, |slot| slot.status.state = Stage::Preparing);
    let outcome = (|| -> Result<scan::PublishedIndex> {
        ensure!(!job.control.cancelled(), "index cancelled");
        let project = match job.input {
            Input::Approve(plan) => {
                let (project, revision) = approve(data, plan)?;
                saved = Some(revision);
                project
            }
            Input::Index(project) => project,
            Input::Reading(edit) => {
                let (project, revision) = crate::overrides::apply(data, edit)?;
                saved = Some(revision);
                project
            }
        };
        update(state, job.id, |slot| {
            slot.status.saved_revision = saved.map(|revision| revision.to_string());
        });
        ensure!(!job.control.cancelled(), "index cancelled");
        update(state, job.id, |slot| slot.status.state = Stage::Indexing);
        scan::index_bound(data, &project, analyzer, Some(&job.control), job.update)
    })();
    match outcome {
        Ok(published) => {
            update(state, job.id, |slot| {
                slot.generation = Some(published.generation);
                slot.status.state = Stage::Reloading;
                slot.status.terms = Some(published.terms);
            });
            let reloaded = notify();
            update(state, job.id, |slot| {
                let status = &mut slot.status;
                status.state = Stage::Ready;
                status.reloaded = reloaded;
                status.reason = (!published.cleanup_complete).then(|| "cleanup_incomplete".into());
            });
            Stage::Ready
        }
        Err(_) if job.control.cancelled() => {
            update(state, job.id, |slot| {
                slot.status.state = Stage::Cancelled;
                slot.status.reason = Some("cancelled".into());
            });
            Stage::Cancelled
        }
        Err(error) => {
            // The error itself can name files. Only its kind leaves here.
            let cause = error.downcast_ref::<Failure>();
            let failed = Failed {
                kind: cause.map(Failure::kind),
                files: cause.and_then(Failure::files),
                saved: saved.is_some(),
            };
            report(failed);
            update(state, job.id, |slot| {
                slot.failure = failed.kind;
                slot.status.state = Stage::Failed;
                slot.status.reason = Some(failed.reason().into());
                slot.status.files = failed.files;
            });
            Stage::Failed
        }
    }
}

/// Installed engines use their signed sibling. Development may select an analyzer explicitly.
pub fn analyzer_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("KANADE_ASTRO_SIGHT") {
        return Ok(path.into());
    }
    let sibling = std::env::current_exe()?.with_file_name(if cfg!(windows) {
        "kanade-project-analyzer.exe"
    } else {
        "kanade-project-analyzer"
    });
    if sibling.is_file() {
        Ok(sibling)
    } else {
        bail!("bundled project analyzer unavailable")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stand_in::StandIn;
    fn fixture() -> (tempfile::TempDir, Service, ApprovalRequest) {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let service = Service::start(
            temp.path().join("data"),
            temp.path().join("missing-analyzer"),
            || true,
        )
        .unwrap();
        let request = ApprovalRequest {
            revision: 0,
            id: "sample".into(),
            root: source,
            apps: vec!["com.example.Editor".into()],
        };
        (temp, service, request)
    }
    /// A second project, approved before the one of the fixture.
    fn approve_another(temp: &tempfile::TempDir, service: &Service) -> ScopeQuery {
        let root = temp.path().join("other");
        std::fs::create_dir(&root).unwrap();
        approve_project(
            &service.data,
            ApprovalRequest {
                revision: 0,
                id: "other".into(),
                root,
                apps: vec!["com.example.Editor".into()],
            },
        )
        .unwrap();
        let registry = Registry::load(&service.data).unwrap();
        ScopeQuery {
            revision: registry.revision,
            id: "other".into(),
            approval: registry.projects[0].approval,
        }
    }
    fn finished(service: &Service, id: &str) -> Status {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let status = service.status(id.parse().unwrap()).unwrap().remove(0);
            if status.finished() {
                return status;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[test]
    fn preview_does_not_grant_access_and_replaced_directory_cannot_be_approved() {
        let (temp, service, request) = fixture();
        let preview = service.prepare(request.clone()).unwrap();
        assert!(Registry::load(&service.data).unwrap().projects.is_empty());
        std::fs::rename(&request.root, temp.path().join("previous")).unwrap();
        std::fs::create_dir(&request.root).unwrap();
        let status = service
            .submit(Request::Approve {
                token: preview.token,
            })
            .unwrap();
        let status = finished(&service, &status.id);
        assert_eq!(status.state, Stage::Failed);
        assert!(status.saved_revision.is_none());
        assert!(Registry::load(&service.data).unwrap().projects.is_empty());
    }
    #[test]
    fn failed_index_preserves_explicit_approval_and_status_contains_no_vocabulary() {
        let (_temp, service, request) = fixture();
        let preview = service.prepare(request.clone()).unwrap();
        let token = preview.token.clone();
        let status = service
            .submit(Request::Approve {
                token: token.clone(),
            })
            .unwrap();
        let status = finished(&service, &status.id);
        assert_eq!(status.state, Stage::Failed);
        assert!(status.saved_revision.is_some());
        let registry = Registry::load(&service.data).unwrap();
        assert_eq!(registry.projects[0].apps, request.apps);
        assert!(registry.projects[0].directory_binding.is_some());
        assert!(service.submit(Request::Approve { token }).is_err());
        let encoded = serde_json::to_string(&status).unwrap();
        assert!(!encoded.contains("com.example.Editor"));
        assert!(!encoded.contains(request.root.to_str().unwrap()));
    }
    #[test]
    fn a_service_starts_while_somebody_changes_the_approvals() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let _held = crate::storage_lock(&data, "registry").unwrap();
        // It would fail if it needed the lock.
        Service::start(data, temp.path().join("missing-analyzer"), || true).unwrap();
    }
    #[test]
    fn preview_count_and_source_storage_overlap_are_bounded() {
        let (_temp, service, mut request) = fixture();
        request.root = service.data.clone();
        assert!(service.prepare(request.clone()).is_err());
        request.root = service.data.parent().unwrap().join("source");
        request.apps.clear();
        assert!(service.prepare(request.clone()).is_err());
        request.apps = vec!["com.example.Editor".into()];
        let first = service.prepare(request.clone()).unwrap();
        for _ in 0..4 {
            service.prepare(request.clone()).unwrap();
        }
        assert!(
            service
                .submit(Request::Approve { token: first.token })
                .is_err()
        );
        assert_eq!(service.state.lock().unwrap().plans.len(), 4);
        assert!(Registry::load(&service.data).unwrap().projects.is_empty());
    }
    #[test]
    fn an_approval_keeps_its_status_after_sixteen_jobs_since_its_preview() {
        let (temp, service, request) = fixture();
        let query = approve_another(&temp, &service);
        let preview = service
            .prepare(ApprovalRequest {
                revision: query.revision,
                ..request
            })
            .unwrap();
        let index = || {
            let request = Request::Index {
                query: query.clone(),
            };
            finished(&service, &service.submit(request).unwrap().id)
        };
        for _ in 0..16 {
            index();
        }
        let job = service
            .submit(Request::Approve {
                token: preview.token,
            })
            .unwrap();
        // An accepted job can be asked about until it has ended, and then for
        // as long as any other: until sixteen newer ones were accepted.
        let status = finished(&service, &job.id);
        assert!(status.saved_revision.is_some());
        let registry = Registry::load(&service.data).unwrap();
        let known = || {
            let jobs = service.status(0).unwrap();
            assert!(jobs.len() <= 16);
            jobs.iter().any(|status| status.id == job.id)
        };
        let query = ScopeQuery {
            revision: registry.revision,
            ..query
        };
        for newer in 1..=16 {
            assert!(known(), "forgotten after {newer} newer jobs");
            let request = Request::Index {
                query: query.clone(),
            };
            finished(&service, &service.submit(request).unwrap().id);
        }
        assert!(!known());
    }
    #[test]
    fn a_running_approval_can_be_cancelled_and_excludes_other_manual_jobs() {
        let (temp, service, request) = fixture();
        let query = approve_another(&temp, &service);
        let analyzer = StandIn::new(temp.path());
        let service = Service::start(service.data.clone(), analyzer.program(), || true).unwrap();
        let preview = service
            .prepare(ApprovalRequest {
                revision: query.revision,
                ..request
            })
            .unwrap();
        for _ in 0..16 {
            let request = Request::Index {
                query: query.clone(),
            };
            let job = service.submit(request).unwrap();
            assert_eq!(finished(&service, &job.id).state, Stage::Ready);
        }
        analyzer.hold();
        let job = service
            .submit(Request::Approve {
                token: preview.token,
            })
            .unwrap();
        let id = job.id.parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while service.status(id).unwrap()[0].state != Stage::Indexing {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let registry = Registry::load(&service.data).unwrap();
        let other = service.submit(Request::Index {
            query: ScopeQuery {
                revision: registry.revision,
                ..query
            },
        });
        let refused = other.err().expect("another manual job was accepted");
        assert_eq!(refused.to_string(), "project job already running");
        let asked = service.cancel(id).unwrap();
        assert_eq!(asked.reason.as_deref(), Some("cancellation_requested"));
        let status = finished(&service, &job.id);
        assert_eq!(status.state, Stage::Cancelled);
        assert_eq!(status.reason.as_deref(), Some("cancelled"));
        // The approval itself was saved before the scan began.
        assert!(status.saved_revision.is_some());
    }
    #[test]
    fn a_failed_scan_is_named_by_its_cause_and_nothing_else() {
        let (temp, without_analyzer, request) = fixture();
        let data = without_analyzer.data.clone();
        let source = request.root.clone();
        approve_project(&data, request).unwrap();
        let analyzer = StandIn::new(temp.path());
        let service = Service::start(data.clone(), analyzer.program(), || true).unwrap();
        let registry = Registry::load(&data).unwrap();
        let index = |service: &Service| {
            let request = Request::Index {
                query: ScopeQuery {
                    revision: registry.revision,
                    id: "sample".into(),
                    approval: registry.projects[0].approval,
                },
            };
            finished(service, &service.submit(request).unwrap().id)
        };
        assert_eq!(index(&service).state, Stage::Ready);
        let pointer = data.join("sample/current.json");
        let before = std::fs::read(&pointer).unwrap();
        let check = |status: Status, reason: &str, files: Option<usize>| {
            assert_eq!(status.state, Stage::Failed, "{reason}");
            let text = serde_json::to_string(&status).unwrap();
            let status: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(status["reason"], reason);
            assert_eq!(status["files"], serde_json::json!(files), "{reason}");
            for private in ["secret", "Item", "com.example", "source\"", "os error"] {
                assert!(!text.contains(private), "{text}");
            }
            assert!(!text.contains(temp.path().to_str().unwrap()));
            assert_eq!(std::fs::read(&pointer).unwrap(), before, "{reason}");
        };

        let many: Vec<_> = (0..10_001)
            .map(|n| serde_json::json!({"name": format!("Item{n}")}))
            .collect();
        let many = serde_json::json!({
            "complete": true, "files": [{"path": "secret/many.rs", "symbols": many}]
        });
        let incomplete = |lines: &str| {
            format!(r#"{{"complete":false,"diagnostics":[{lines}],"files":[],"removed":[]}}"#)
        };
        let refused =
            |code: &str| format!(r#"{{"error":{{"code":"{code}","message":"secret detail"}}}}"#);
        let syntax = r#""parse diagnostics: secret/one.rs""#;
        let large = r#""oversized source: secret/two.rs""#;
        for (answer, reason, files) in [
            (incomplete(syntax), "syntax_errors", Some(1)),
            (
                incomplete(&format!("{large},{syntax},{large}")),
                "oversized_sources",
                Some(2),
            ),
            (
                incomplete(r#""unreadable project entry""#),
                "unreadable_entries",
                Some(1),
            ),
            (
                incomplete(r#""analysis limit exceeded""#),
                "analysis_limit_exceeded",
                None,
            ),
            (
                incomplete(r#""attributes unavailable: secret/three.rs""#),
                "analysis_incomplete",
                Some(1),
            ),
            (refused("IO_ERROR"), "unreadable_entries", None),
            (refused("PATH_OUT_OF_BOUNDS"), "analysis_rejected", None),
            ("secret, not JSON".into(), "analyzer_failed", None),
            (many.to_string(), "too_many_identifiers", None),
        ] {
            analyzer.answer(&answer);
            check(index(&service), reason, files);
        }
        check(index(&without_analyzer), "analyzer_unavailable", None);
        let moved = temp.path().join("secret");
        std::fs::rename(&source, &moved).unwrap();
        check(index(&service), "directory_unavailable", None);
        std::fs::create_dir(&source).unwrap();
        check(index(&service), "directory_changed", None);
        // A later success says nothing of the failures before it.
        std::fs::remove_dir(&source).unwrap();
        std::fs::rename(&moved, &source).unwrap();
        analyzer.answer(r#"{"complete":true,"files":[]}"#);
        let status = index(&service);
        assert_eq!(status.state, Stage::Ready);
        assert!(status.reason.is_none() && status.files.is_none());
    }
    #[test]
    fn a_failure_is_reported_once_for_automatic_jobs_and_always_for_manual_ones() {
        let (temp, service, request) = fixture();
        let data = service.data.clone();
        approve_project(&data, request).unwrap();
        let analyzer = StandIn::new(temp.path());
        let (told, failures) = mpsc::channel();
        let report = move |failed| told.send(failed).unwrap();
        let service =
            Service::start_reporting(data.clone(), analyzer.program(), || true, report).unwrap();
        let registry = Registry::load(&data).unwrap();
        let query = ScopeQuery {
            revision: registry.revision,
            id: "sample".into(),
            approval: registry.projects[0].approval,
        };
        let scan = |automatic: bool| {
            let job = if automatic {
                service.submit_background(query.clone(), scan::Update::Full)
            } else {
                service.submit(Request::Index {
                    query: query.clone(),
                })
            };
            finished(&service, &job.unwrap().id);
            failures.try_iter().collect::<Vec<_>>()
        };
        let failed = |kind, files| Failed {
            kind: Some(kind),
            files,
            saved: false,
        };
        let syntax = failed(FailureKind::SyntaxErrors, Some(1));
        analyzer.answer(r#"{"complete":false,"diagnostics":["parse diagnostics: a.rs"]}"#);
        assert_eq!(scan(true), [syntax]);
        // The same again after every pause would fill the log.
        assert_eq!(scan(true), []);
        assert_eq!(scan(false), [syntax]);
        assert_eq!(scan(true), []);
        analyzer.answer("none");
        assert_eq!(scan(true), [failed(FailureKind::AnalyzerFailed, None)]);
        analyzer.answer(r#"{"complete":true,"files":[]}"#);
        assert_eq!(scan(true), []);
        analyzer.answer("none");
        assert_eq!(scan(true), [failed(FailureKind::AnalyzerFailed, None)]);
        // An edit that was saved and not indexed is told apart.
        let (broken, reported) = mpsc::channel();
        let service = Service::start_reporting(
            data,
            temp.path().join("missing"),
            || true,
            move |failed| broken.send(failed).unwrap(),
        )
        .unwrap();
        let edit = crate::overrides::Edit {
            query,
            identifier: "CacheRequest".into(),
            reading: Some("キャッシュ".into()),
        };
        let job = service.submit(Request::Reading { edit }).unwrap();
        finished(&service, &job.id);
        let failed = reported.try_recv().unwrap();
        assert!(failed.saved);
        assert_eq!(failed.kind, Some(FailureKind::AnalyzerUnavailable));
    }
    #[test]
    #[ignore = "requires the pinned analyzer; set KANADE_ASTRO_SIGHT"]
    fn the_pinned_analyzer_tells_apart_what_keeps_a_scan_from_completing() {
        let analyzer = PathBuf::from(std::env::var_os("KANADE_ASTRO_SIGHT").expect("set analyzer"));
        let broken = "pub struct Broken {\n".to_owned();
        let large = format!("// {}\npub struct Large;\n", "x".repeat(1024 * 1024));
        let many: String = (0..10_001)
            .map(|n| format!("pub struct Item{n};\n"))
            .collect();
        for (sources, reason, files) in [
            (vec![&broken], "syntax_errors", Some(1)),
            (vec![&broken, &broken], "syntax_errors", Some(2)),
            (vec![&large, &broken], "oversized_sources", Some(1)),
            (vec![&many], "too_many_identifiers", None),
        ] {
            let (_temp, service, request) = fixture();
            let data = service.data.clone();
            let source = request.root.clone();
            std::fs::write(source.join("one.rs"), "pub struct CacheRequest;\n").unwrap();
            for (n, text) in sources.into_iter().enumerate() {
                std::fs::write(source.join(format!("other{n}.rs")), text).unwrap();
            }
            approve_project(&data, request).unwrap();
            let service = Service::start(data.clone(), analyzer.clone(), || true).unwrap();
            let registry = Registry::load(&data).unwrap();
            let job = service
                .submit(Request::Index {
                    query: ScopeQuery {
                        revision: registry.revision,
                        id: "sample".into(),
                        approval: registry.projects[0].approval,
                    },
                })
                .unwrap();
            let status = serde_json::to_value(finished(&service, &job.id)).unwrap();
            assert_eq!(status["state"], "failed");
            assert_eq!(status["reason"], reason);
            assert_eq!(status["files"], serde_json::json!(files), "{reason}");
        }
    }
    #[test]
    fn publication_and_cancellation_are_exclusive() {
        let cancelled = Control::new();
        assert!(cancelled.cancel());
        assert!(cancelled.cancel());
        assert!(cancelled.publish().is_err());
        let published = Control::new();
        published.publish().unwrap();
        assert!(!published.cancel());
    }
    #[test]
    #[ignore = "requires the pinned analyzer; set KANADE_ASTRO_SIGHT"]
    fn manual_reading_edits_queue_behind_a_background_publication() {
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
            root,
            directory_binding: None,
            monitoring: true,
            apps: vec!["com.example.Editor".into()],
            enabled: true,
            readings: Default::default(),
        });
        registry.save(&data).unwrap();
        let (entered, waiting) = mpsc::sync_channel(1);
        let (release, gate) = mpsc::sync_channel(1);
        let gate = Mutex::new(Some(gate));
        let service = Service::start(data.clone(), analyzer, move || {
            if let Some(gate) = gate.lock().unwrap().take() {
                entered.send(()).unwrap();
                let _ = gate.recv();
            }
            true
        })
        .unwrap();
        let query = ScopeQuery {
            revision: registry.revision,
            id: "sample".into(),
            approval: 7,
        };
        let background = service
            .submit_background(query.clone(), scan::Update::Full)
            .unwrap();
        waiting.recv_timeout(Duration::from_secs(30)).unwrap();
        let manual = service
            .submit(Request::Reading {
                edit: crate::overrides::Edit {
                    query: query.clone(),
                    identifier: "CacheRequest".into(),
                    reading: Some("キャッシュ".into()),
                },
            })
            .unwrap();
        assert_eq!(manual.state, Stage::Queued);
        assert!(service.submit(Request::Index { query }).is_err());
        release.send(()).unwrap();
        assert_eq!(finished(&service, &background.id).state, Stage::Ready);
        assert_eq!(finished(&service, &manual.id).state, Stage::Ready);
        assert_eq!(
            crate::Catalog::load(&data)
                .unwrap()
                .lookup("com.example.Editor", "キャッシュ"),
            ["CacheRequest"]
        );
    }
    #[test]
    #[ignore = "requires the pinned analyzer; set KANADE_ASTRO_SIGHT"]
    fn reading_jobs_rebuild_and_report_saved_edits_after_analysis_failure() {
        let analyzer = PathBuf::from(std::env::var_os("KANADE_ASTRO_SIGHT").expect("set analyzer"));
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("source");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("one.rs"), "pub struct CacheRequest;\n").unwrap();
        let data = temp.path().join("data");
        let service = Service::start(data.clone(), analyzer, || true).unwrap();
        let preview = service
            .prepare(ApprovalRequest {
                revision: 0,
                id: "sample".into(),
                root,
                apps: vec!["com.example.Editor".into()],
            })
            .unwrap();
        let first = service
            .submit(Request::Approve {
                token: preview.token,
            })
            .unwrap();
        assert_eq!(finished(&service, &first.id).state, Stage::Ready);
        let registry = Registry::load(&data).unwrap();
        let edit = crate::overrides::Edit {
            query: ScopeQuery {
                revision: registry.revision,
                id: "sample".into(),
                approval: registry.projects[0].approval,
            },
            identifier: "CacheRequest".into(),
            reading: Some("キャッシュ".into()),
        };
        let job = service
            .submit(Request::Reading { edit: edit.clone() })
            .unwrap();
        let done = finished(&service, &job.id);
        assert_eq!(done.state, Stage::Ready);
        assert!(done.saved_revision.is_some());
        let catalog = crate::Catalog::load(&data).unwrap();
        assert_eq!(
            catalog.lookup("com.example.Editor", "キャッシュ"),
            ["CacheRequest"]
        );
        assert!(
            catalog
                .lookup("com.example.Editor", "キャッシュリクエスト")
                .is_empty()
        );
        assert!(
            service
                .submit(Request::Reading { edit: edit.clone() })
                .is_err()
        );
        let mut reset = edit.clone();
        reset.query.revision = Registry::load(&data).unwrap().revision;
        reset.reading = None;
        let job = service.submit(Request::Reading { edit: reset }).unwrap();
        assert_eq!(finished(&service, &job.id).state, Stage::Ready);
        assert_eq!(
            crate::Catalog::load(&data)
                .unwrap()
                .lookup("com.example.Editor", "キャッシュリクエスト"),
            ["CacheRequest"]
        );
        let pointer = data.join("sample/current.json");
        let before = std::fs::read(&pointer).unwrap();
        let broken = Service::start(data.clone(), temp.path().join("missing"), || true).unwrap();
        let mut changed = edit;
        changed.query.revision = Registry::load(&data).unwrap().revision;
        let job = broken.submit(Request::Reading { edit: changed }).unwrap();
        let done = finished(&broken, &job.id);
        assert_eq!(done.state, Stage::Failed);
        assert!(done.saved_revision.is_some());
        assert_eq!(std::fs::read(pointer).unwrap(), before);
        assert_eq!(
            Registry::load(&data).unwrap().projects[0].readings["CacheRequest"],
            "キャッシュ"
        );
        let status = serde_json::to_string(&done).unwrap();
        assert!(!status.contains("CacheRequest"));
        assert!(!status.contains("キャッシュ"));
    }
    #[test]
    #[ignore = "requires the pinned analyzer; set KANADE_ASTRO_SIGHT"]
    fn approval_and_full_rebuild_use_bound_snapshots_and_keep_a_failed_generation() {
        let analyzer = PathBuf::from(std::env::var_os("KANADE_ASTRO_SIGHT").expect("set analyzer"));
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("one.rs"), "pub struct CacheRequest;\n").unwrap();
        let data = temp.path().join("data");
        let service = Service::start(data.clone(), analyzer.clone(), || true).unwrap();
        let preview = service
            .prepare(ApprovalRequest {
                revision: 0,
                id: "sample".into(),
                root: source.clone(),
                apps: vec!["com.example.Editor".into()],
            })
            .unwrap();
        let first = service
            .submit(Request::Approve {
                token: preview.token,
            })
            .unwrap();
        let first = finished(&service, &first.id);
        assert_eq!(first.state, Stage::Ready);
        assert_eq!(first.terms, Some(1));
        assert!(first.reloaded);
        let catalog = crate::Catalog::load(&data).unwrap();
        assert_eq!(
            catalog.lookup("com.example.Editor", "キャッシュリクエスト"),
            ["CacheRequest"]
        );
        assert!(
            catalog
                .lookup("com.example.Other", "キャッシュリクエスト")
                .is_empty()
        );
        std::fs::write(source.join("two.rs"), "pub struct JsonParser;\n").unwrap();
        let registry = Registry::load(&data).unwrap();
        let project = registry.projects[0].clone();
        let query = ScopeQuery {
            revision: registry.revision,
            id: project.id.clone(),
            approval: project.approval,
        };
        let next = service
            .submit(Request::Index {
                query: query.clone(),
            })
            .unwrap();
        assert_eq!(finished(&service, &next.id).terms, Some(2));
        // An undeletable old generation must not suppress catalogue reload.
        let old = data.join("sample/generation-1.json");
        std::fs::remove_file(&old).unwrap();
        std::fs::create_dir(&old).unwrap();
        let next = service
            .submit(Request::Index {
                query: query.clone(),
            })
            .unwrap();
        let done = finished(&service, &next.id);
        assert_eq!(done.state, Stage::Ready);
        assert!(done.reloaded);
        assert_eq!(done.reason.as_deref(), Some("cleanup_incomplete"));
        let pointer = data.join("sample/current.json");
        let before = std::fs::read(&pointer).unwrap();
        let broken = Service::start(data.clone(), temp.path().join("missing"), || true).unwrap();
        let failed = broken.submit(Request::Index { query }).unwrap();
        assert_eq!(finished(&broken, &failed.id).state, Stage::Failed);
        assert_eq!(std::fs::read(&pointer).unwrap(), before);
        let cancelled = Control::new();
        assert!(cancelled.cancel());
        assert!(
            scan::index_bound(
                &data,
                &project,
                &analyzer,
                Some(&cancelled),
                scan::Update::Full
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&pointer).unwrap(), before);
        let previous = crate::Catalog::load(&data).unwrap();
        std::fs::rename(&source, temp.path().join("previous")).unwrap();
        std::fs::create_dir(&source).unwrap();
        assert!(
            scan::index_bound(
                &data,
                &project,
                &analyzer,
                Some(&Control::new()),
                scan::Update::Full
            )
            .is_err()
        );
        let (catalog, _) = crate::Catalog::refresh(&data, &previous).unwrap();
        assert!(
            catalog
                .lookup("com.example.Editor", "キャッシュリクエスト")
                .is_empty()
        );
    }
}
