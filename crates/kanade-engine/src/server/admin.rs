use super::{
    projects::{Outcome, Projects, REQUEST_WAIT},
    *,
};
use kanade_learn::service::{AdminAction, LearningService, Managed};
use kanade_llm::manager::{Activation, ImportRequest, Started};
use serde::Deserialize;
use std::{
    path::PathBuf,
    sync::{Mutex, OnceLock, PoisonError},
};
/// What is started by the first request that needs it. Only a start that
/// succeeded is kept. What was in the way of one that failed need not be there
/// any more, so the next request tries again.
struct OnceStarted<T> {
    kept: OnceLock<T>,
    /// Held during a start: others wait for that one instead of a second.
    starting: Mutex<()>,
}
impl<T> OnceStarted<T> {
    fn new() -> Self {
        Self {
            kept: OnceLock::new(),
            starting: Mutex::default(),
        }
    }
    fn get(&self) -> Option<&T> {
        self.kept.get()
    }
    fn get_or_start(&self, start: impl FnOnce() -> io::Result<T>) -> io::Result<&T> {
        if let Some(kept) = self.kept.get() {
            return Ok(kept);
        }
        let _starting = self.starting.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(kept) = self.kept.get() {
            return Ok(kept);
        }
        let started = start()?;
        Ok(self.kept.get_or_init(|| started))
    }
}
pub(super) struct Administration {
    data: PathBuf,
    settings: Mutex<Settings>,
    /// Empty while the learning store cannot be read. Filled once: two
    /// services would write the same files.
    learning: OnceLock<LearningService>,
    /// Why the learning store could not be read. Held while it is read again.
    /// Without meaning once `learning` is filled.
    learning_unread: Mutex<Unread>,
    project_catalog: Projects,
    project_jobs: OnceStarted<Arc<kanade_indexer::workflow::Service>>,
    project_monitor: OnceStarted<kanade_indexer::monitor::Manager>,
    /// Held by each thread that removes the dictionary of an approval which
    /// was taken back.
    cleanups: Arc<()>,
    dictionary: OnceStarted<dictionary::Service>,
    dictionary_pages: kanade_session::dictionary::PageCache,
    /// Whether the registered words in use are those of the file.
    words: dictionary::Words,
    /// Why they are not, as far as that was recorded. Held while the file is
    /// read again. Without meaning once `words` is set.
    words_unread: Mutex<Option<Unread>>,
    llm: kanade_llm::Manager,
    /// How long a request waits for the engine to answer settings handed to
    /// it, or for a change to the learning store to be saved.
    patience: Duration,
    /// How long it waits for the project dictionaries it asked to be loaded.
    project_patience: Duration,
    /// Finds the program that looks for identifiers.
    analyzer: fn() -> anyhow::Result<PathBuf>,
    pub(super) frontend_panics: reports::FrontendPanics,
}
impl Drop for Administration {
    fn drop(&mut self) {
        self.project_catalog.stop();
    }
}
/// What the engine answered for settings handed to it: how far the input
/// settings among them have reached the worker. `None` when it did not answer
/// within the wait. The settings are queued then and take force in their turn.
type Reach = Option<InputChange>;
/// The name of an answer in the reply to a request that saves settings.
fn reach_name(reach: Reach) -> &'static str {
    match reach {
        Some(InputChange::Applied) => "applied",
        Some(InputChange::Failed) => "failed",
        None => "unconfirmed",
    }
}
/// For a request that reports no reach: an engine that has not answered
/// leaves its outcome unknown, as it always did.
fn confirmed(reach: Reach) -> io::Result<()> {
    reach.map(drop).ok_or(io::ErrorKind::TimedOut.into())
}
/// The settings in force.
struct Settings {
    config: config::Config,
    /// The settings file exists but could not be read, so `config` is
    /// `Config::unreadable()`. Nothing writes the file while this holds: it may
    /// carry settings from a newer version, or a repair in progress.
    unreadable: Option<Unread>,
}
impl Unread {
    fn problem(self) -> StoreProblem {
        if self.may_pass() {
            StoreProblem::Unavailable
        } else {
            StoreProblem::Invalid
        }
    }
    /// Keeps why another attempt failed. That is recorded once: attempts go
    /// on while the file stays as it is. Contents known to be wrong are not
    /// forgotten because somebody has the file open now.
    fn change(&mut self, found: Self) {
        if self.may_pass() && *self != found {
            found.record();
            *self = found;
        }
    }
}
#[derive(Deserialize)]
#[serde(untagged)]
enum SettingsRequest {
    Edit(SettingsChanges),
    Replace(config::SettingsFields),
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsChanges {
    changes: serde_json::Map<String, serde_json::Value>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum ModelImport {
    Activate(ImportAndActivate),
    Import(ImportRequest),
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportAndActivate {
    import_and_activate: ImportRequest,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ModelQualification {
    activate: bool,
}
impl Administration {
    pub(super) fn runtime_status(&self, tx: &SyncSender<Work>) -> RuntimeStatus {
        let (reply, response) = mpsc::sync_channel(1);
        let engine_running = tx
            .try_send(Work::WorkerRunning(reply))
            .ok()
            .and_then(|()| response.recv_timeout(ipc::MENU_STATUS_TIMEOUT).ok())
            .flatten();
        RuntimeStatus {
            engine_running,
            ai: self.llm.ai_state() as i32,
        }
    }
    /// `settings` is `None` when the settings file could not be read.
    pub(super) fn new(
        data: PathBuf,
        settings: Option<config::Config>,
        learning: Option<LearningService>,
        project_catalog: Projects,
        llm: kanade_llm::Manager,
    ) -> Self {
        let unread = |file| Unread {
            file,
            reason: Reason::InvalidContents,
        };
        Self {
            data,
            settings: Mutex::new(Settings {
                unreadable: settings.is_none().then(|| unread(StoredFile::Settings)),
                config: settings.unwrap_or_else(config::Config::unreadable),
            }),
            learning: learning.map(OnceLock::from).unwrap_or_default(),
            learning_unread: Mutex::new(unread(StoredFile::Learning)),
            project_catalog,
            project_jobs: OnceStarted::new(),
            project_monitor: OnceStarted::new(),
            cleanups: Arc::default(),
            dictionary: OnceStarted::new(),
            dictionary_pages: Default::default(),
            words: dictionary::Words::new(true, false),
            words_unread: Mutex::default(),
            llm,
            patience: Duration::from_secs(5),
            project_patience: REQUEST_WAIT,
            analyzer: kanade_indexer::workflow::analyzer_path,
            frontend_panics: Default::default(),
        }
    }
    /// Tells why the files could not be read that `new` was given nothing
    /// for. Without this their contents are taken to be at fault. Tells as well
    /// whether registered words are stored and in use, or why they are not.
    pub(super) fn note_unread(
        &mut self,
        settings: Option<Unread>,
        learning: Option<Unread>,
        words: Result<bool, Unread>,
    ) {
        if let (Some(unread), Ok(current)) = (settings, self.settings.get_mut()) {
            current.unreadable = Some(unread);
        }
        if let (Some(unread), Ok(current)) = (learning, self.learning_unread.get_mut()) {
            *current = unread;
        }
        self.words = match words {
            Ok(stored) => dictionary::Words::new(true, stored),
            Err(_) => dictionary::Words::new(false, true),
        };
        if let (Err(unread), Ok(recorded)) = (words, self.words_unread.get_mut()) {
            // The start did not wait for a file in use. `read_words_soon` does,
            // and records it if that takes too long.
            if unread.reason != Reason::InUse {
                unread.record();
                *recorded = Some(unread);
            }
        }
    }
    /// A missing record or exclusion is a rejected edit. Report it explicitly
    /// so the client can distinguish it from a lost reply after a save.
    /// Every other learning edit that fails has changed nothing either.
    pub(super) fn response(
        self: &Arc<Self>,
        request: &Manage,
        tx: &SyncSender<Work>,
    ) -> io::Result<response::Body> {
        use manage::Action;
        match self.handle(request, tx) {
            Ok(reply) => Ok(response::Body::Management(reply)),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && error.raw_os_error().is_none()
                    && matches!(
                        request.action(),
                        Action::DeleteLearning | Action::UnblockReading
                    ) =>
            {
                Ok(response::Body::Failure(Failure {
                    code: failure::Code::Stale as i32,
                }))
            }
            Err(_)
                if matches!(
                    request.action(),
                    Action::DeleteLearning
                        | Action::ClearLearning
                        | Action::BlockReading
                        | Action::UnblockReading
                ) =>
            {
                Ok(response::Body::Failure(Failure {
                    code: failure::Code::Unavailable as i32,
                }))
            }
            Err(error) => Err(error),
        }
    }
    /// Answers a request, with whether the settings file and the learning
    /// store could be read.
    pub(super) fn handle(
        self: &Arc<Self>,
        request: &Manage,
        tx: &SyncSender<Work>,
    ) -> io::Result<Management> {
        // Read under the same lock as the settings it describes, so settings
        // kept off for a file that could not be read never pass as read.
        let mut settings_state = None;
        self.read_learning_again(tx);
        self.read_words_again(tx, false);
        use manage::Action;
        let action = Action::try_from(request.action).map_err(|_| io::ErrorKind::InvalidInput)?;
        let value = match action {
            Action::ProjectMonitorStatus => {
                let _ = self.projects(tx);
                serde_json::to_value(self.project_monitor.get().map(|manager|manager.status()).unwrap_or_default())?
            }
            Action::ListProjectReadings => {
                let query = serde_json::from_str(&request.json).map_err(|_| io::ErrorKind::InvalidInput)?;
                serde_json::to_value(kanade_indexer::overrides::page(self.project_catalog.folder(), query).map_err(|_| io::ErrorKind::InvalidData)?)?
            }
            Action::PrepareProject => {
                let request = serde_json::from_str(&request.json).map_err(|_| io::ErrorKind::InvalidInput)?;
                serde_json::to_value(self.projects(tx)?.prepare(request).map_err(|_| io::ErrorKind::InvalidData)?)?
            }
            Action::StartProjectJob => {
                let request = serde_json::from_str(&request.json).map_err(|_| io::ErrorKind::InvalidInput)?;
                serde_json::to_value(self.projects(tx)?.submit(request).map_err(|_| io::ErrorKind::InvalidData)?)?
            }
            Action::ProjectJobStatus | Action::CancelProjectJob => {
                match self.project_jobs.get() {
                    Some(service) if action == Action::CancelProjectJob => serde_json::to_value(service.cancel(request.job_id).map_err(|_| io::ErrorKind::InvalidData)?)?,
                    Some(service) => serde_json::to_value(service.status(request.job_id).map_err(|_| io::ErrorKind::InvalidData)?)?,
                    _ if action == Action::ProjectJobStatus && request.job_id == 0 => serde_json::json!([]),
                    _ => return Err(io::ErrorKind::NotFound.into()),
                }
            }
            Action::ListProjects => {
                let folder = self.project_catalog.folder();
                match kanade_indexer::Registry::load(folder) {
                    // The program that asked cannot know which file it is.
                    Err(_) => self.unreadable_approvals(),
                    // Management lists metadata only; large reading overrides
                    // stay on disk.
                    Ok(registry) if matches!(request.json.trim(), "" | "null") => {
                        serde_json::to_value(kanade_indexer::management::Listing::of(folder, &registry))?
                    }
                    Ok(registry) => {
                        let query = serde_json::from_str(&request.json)
                            .map_err(|_| io::ErrorKind::InvalidInput)?;
                        serde_json::to_value(kanade_indexer::management::app_scope(&registry, &query)
                            .map_err(|_| io::ErrorKind::InvalidData)?)?
                    }
                }
            }
            Action::EditProject => {
                use kanade_indexer::management::{Edit, EditError, EditState, Listing, Operation, Reply};
                let edit: Edit = serde_json::from_str(&request.json).map_err(|_| io::ErrorKind::InvalidInput)?;
                let data = self.project_catalog.folder();
                if matches!(edit.operation, Operation::SetMonitoring { enabled: true }) {
                    // It may not have started yet, and is to see the change.
                    let _ = self.projects(tx);
                }
                let reply = match kanade_indexer::management::change(data, edit) {
                    Ok(applied) => {
                        // What is taken back ends here, before anything looks
                        // at a folder.
                        self.project_catalog.request(tx);
                        // One folder can hold up both, and whoever asked does
                        // not wait twice.
                        let until = Instant::now() + self.project_patience;
                        let left = || until.saturating_duration_since(Instant::now());
                        Reply {
                            result: EditState::Applied,
                            listing: Some(Listing::of(data, &applied.registry)),
                            cleanup_complete: applied.cleanup.is_none_or(|cleanup| self.clean_up(cleanup, left())),
                            reloaded: self.project_catalog.settled(left()).is_some_and(Outcome::reloaded),
                        }
                    }
                    Err(error) => Reply {
                        result: match error { EditError::Stale => EditState::Stale, EditError::NotFound => EditState::NotFound, EditError::Busy => EditState::Busy, EditError::Invalid => EditState::Invalid, EditError::Unavailable => EditState::Unavailable },
                        listing: kanade_indexer::Registry::load(data).ok().map(|r| Listing::of(data, &r)),
                        cleanup_complete: false, reloaded: false,
                    },
                };
                serde_json::to_value(reply)?
            }
            Action::ReloadProjects => {
                let outcome = self.project_catalog.reload(tx, self.project_patience);
                let mut reply = if outcome == Some(Outcome::ApprovalsUnreadable) {
                    self.unreadable_approvals()
                } else {
                    serde_json::json!({})
                };
                reply["reloaded"] = outcome.is_some_and(Outcome::reloaded).into();
                if let Some(reason) = Outcome::reason(outcome) {
                    reply["reason"] = reason.into();
                }
                reply
            }
            Action::GetSettings => {
                let query: Option<config::SettingsQuery> = if request.json.is_empty() {
                    None
                } else {
                    serde_json::from_str(&request.json).map_err(|_| io::ErrorKind::InvalidInput)?
                };
                let mut current = self.settings.lock().map_err(|_| io::ErrorKind::Other)?;
                // The file may have been repaired, removed or let go since.
                // Reading it again writes nothing; settings that can be read
                // take effect. Settings the engine could not be handed are
                // retried by the next request; until then they are still
                // reported unreadable.
                if current.unreadable.is_some() {
                    self.take_up(&mut current, tx);
                }
                settings_state = Some(current.unreadable);
                serde_json::Value::Object(query.unwrap_or_default().select(&current.config)?)
            }
            Action::SetSettings => {
                let edit: SettingsRequest = serde_json::from_str(&request.json)
                    .map_err(|_| io::ErrorKind::InvalidInput)?;
                let mut current = self.settings.lock().map_err(|_| io::ErrorKind::Other)?;
                let settings = match edit {
                    SettingsRequest::Replace(fields) => current.config.replace(fields)
                        .map_err(|_| io::ErrorKind::InvalidInput)?,
                    SettingsRequest::Edit(edit) => {
                        let mut merged = current.config.fields()?;
                        merged.extend(edit.changes);
                        serde_json::from_value(serde_json::Value::Object(merged))
                            .map_err(|_| io::ErrorKind::InvalidInput)?
                    }
                };
                settings.validate()?;
                // Switching the model on needs a qualified model and runtime.
                // Other settings stay editable while `llm` is already on.
                if settings.llm && !current.config.llm && !self.llm.ready() {
                    return Err(io::ErrorKind::Unsupported.into());
                }
                // The file is saved from here on. Whether the worker types
                // by it already is a separate answer, which the reply names.
                let switched_on =
                    settings.project_dictionary && !current.config.project_dictionary;
                let reach = self.apply_settings(&mut current, settings, tx)?;
                // No other request waits for a look at the approved folders.
                drop(current);
                let mut reply = serde_json::json!({"saved":true,"input":reach_name(reach)});
                if switched_on && self.project_catalog.settled(self.project_patience).is_none() {
                    reply["projects"] = "loading".into();
                }
                reply
            }
            #[allow(deprecated)]
            Action::SetLearningApps => return Err(io::ErrorKind::Unsupported.into()),
            Action::SetLearningExclusions => {
                let edit: config::LearningExclusionsEdit = serde_json::from_str(&request.json)
                    .map_err(|_| io::ErrorKind::InvalidInput)?;
                let mut current = self.settings.lock().map_err(|_| io::ErrorKind::Other)?;
                let settings = edit.apply(&current.config)?;
                confirmed(self.apply_settings(&mut current, settings, tx)?)?;
                // This action predates field negotiation. Clients read their
                // full negotiated settings with GetSettings after the edit.
                serde_json::Value::Object(config::SettingsQuery::default().select(&current.config)?)
            }
            Action::LlmStatus => serde_json::to_value(self.llm.status())?,
            Action::LlmImport => {
                let request = serde_json::from_str(&request.json)
                    .map_err(|_| io::ErrorKind::InvalidInput)?;
                let started = match request {
                    ModelImport::Import(import) => self.llm.import(import),
                    ModelImport::Activate(request) => self.start_activating(tx, |activation| {
                        self.llm.import_with_activation(request.import_and_activate, activation)
                    })?,
                };
                serde_json::to_value(started)?
            }
            Action::LlmQualify => {
                let options: ModelQualification = if request.json.is_empty() {
                    ModelQualification::default()
                } else {
                    serde_json::from_str(&request.json).map_err(|_| io::ErrorKind::InvalidInput)?
                };
                serde_json::to_value(if options.activate {
                    self.start_activating(tx, |activation| self.llm.qualify_with_activation(activation))?
                } else {
                    self.llm.qualify()
                })?
            }
            Action::LlmRemove => {
                let mut current = self.settings.lock().map_err(|_| io::ErrorKind::Other)?;
                let result = self.llm.remove();
                if result != kanade_llm::manager::RemoveResult::Busy && current.config.llm {
                    let mut settings = current.config.clone();
                    settings.llm = false;
                    confirmed(self.apply_settings(&mut current, settings, tx)?)?;
                }
                serde_json::json!({"result": result})
            }
            // Without a store there is nothing to list, and the reply says so.
            Action::ListLearning => self.learner().ok().map(|learning| {
                let full = learning.health().full;
                self.read_learning(|store| {
                    let total = store.records().count();
                    serde_json::json!({
                        "records":store.records().skip(request.offset as usize).take(50).cloned().collect::<Vec<_>>(),
                        "total":total, "offset":request.offset, "limit":kanade_learn::MAX_RECORDS,
                        "full":full || total >= kanade_learn::MAX_RECORDS
                    })
                })
            }).transpose()?.unwrap_or_else(|| serde_json::json!({"records":[],"total":0,"offset":0})),
            Action::ListBlockedReadings => self.read_learning(|store| {
                let readings = store.blocked_readings();
                let start = (request.offset as usize).min(readings.len());
                let end = (start + 50).min(readings.len());
                serde_json::json!({
                    "blocked": &readings[start..end], "total": readings.len(), "offset": request.offset
                })
            })?,
            Action::ListMozcDictionary => {
                use kanade_session::dictionary::EMPTY_REVISION;
                let read = || self.dictionary_pages.read(&self.data.join("mozc"), request.offset);
                let held = |page: &Result<kanade_session::dictionary::Page, _>| {
                    page.as_ref().map_or(true, |page| page.revision != EMPTY_REVISION)
                };
                let page = self.words.noting(read, held).map_err(|_| io::ErrorKind::InvalidData)?;
                if self.words.to_come(&page.revision) {
                    return Err(io::ErrorKind::NotFound.into());
                }
                // Whoever repaired the file looks here, and the words that
                // can be listed are to be offered as well.
                self.read_words_again(tx, true);
                serde_json::to_value(page)?
            }
            Action::EditMozcDictionary => {
                let edit = serde_json::from_str(&request.json)
                    .map_err(|_| io::ErrorKind::InvalidInput)?;
                serde_json::to_value(self.dictionary(tx)?.submit(edit)?)?
            }
            Action::DictionaryJobStatus | Action::CancelDictionaryJob => {
                match self.dictionary.get() {
                    Some(service) => {
                        if action == Action::CancelDictionaryJob {
                            serde_json::to_value(service.cancel(request.job_id)?)?
                        } else {
                            serde_json::to_value(service.status(request.job_id)?)?
                        }
                    }
                    _ if action == Action::DictionaryJobStatus && request.job_id == 0 => {
                        serde_json::json!([])
                    }
                    _ => return Err(io::ErrorKind::NotFound.into()),
                }
            }
            Action::PromoteLearning => {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Promotion {
                    revision: String,
                    dictionary_index: Option<u32>,
                    #[serde(default)]
                    pos: Option<String>,
                }
                let proposal: Promotion = serde_json::from_str(&request.json)
                    .map_err(|_| io::ErrorKind::InvalidInput)?;
                let correction = self.read_learning(|store| {
                    store.records().find(|r| r.id == request.record_id)
                        .map(|r| r.correction.clone())
                })?.ok_or(io::ErrorKind::NotFound)?;
                let edit = kanade_session::dictionary::Edit::Upsert {
                    revision: proposal.revision,
                    dictionary_index: proposal.dictionary_index,
                    entry_index: None,
                    entry: kanade_session::dictionary::NewEntry {
                        reading: correction.reading,
                        value: correction.accepted,
                        pos: proposal.pos.unwrap_or_else(|| "noun".into()),
                        comment: String::new(),
                    },
                };
                serde_json::to_value(self.dictionary(tx)?.submit(edit)?)?
            }
            Action::DeleteLearning => {
                self.edit_learning(AdminAction::Delete(request.record_id), "deleted")?
            }
            Action::ClearLearning => {
                self.edit_learning(AdminAction::Clear, "cleared")?
            }
            Action::BlockReading | Action::UnblockReading => {
                let reading: String = serde_json::from_str(&request.json)
                    .map_err(|_| io::ErrorKind::InvalidInput)?;
                if reading.len() > 256 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                if action == Action::BlockReading {
                    self.edit_learning(AdminAction::Block(reading), "blocked")?
                } else {
                    self.edit_learning(AdminAction::Unblock(reading), "unblocked")?
                }
            }
            Action::ClearMozcConversion | Action::ClearMozcPrediction => {
                // Reserved wire operations from older clients. No external history exists.
                return Err(io::ErrorKind::Unsupported.into());
            }
        };
        let health = self.learner().map(LearningService::health);
        let health = health.unwrap_or_default();
        let settings = settings_state.or_else(|| {
            let current = self.settings.lock().ok()?;
            Some(current.unreadable)
        });
        let learning = Some(self.learning_unread());
        let state = |known: Option<Option<Unread>>| match known {
            Some(Some(_)) => StoreState::Unreadable,
            Some(None) => StoreState::Read,
            None => StoreState::Unspecified,
        } as i32;
        let problem = |unread: Option<Unread>| {
            unread.map_or(StoreProblem::Unspecified, Unread::problem) as i32
        };
        // The settings application may run with another data directory, so
        // it shows the file the engine opened rather than one of its own.
        let named = |unread: Option<Unread>| {
            unread.map_or_else(String::new, |unread| {
                self.path(unread.file).to_string_lossy().into_owned()
            })
        };
        Ok(Management {
            json: serde_json::to_string(&value)?,
            settings: state(settings),
            learning: state(learning),
            correction_dictionary: match self
                .learning
                .get()
                .and_then(LearningService::dictionary_available)
            {
                Some(true) => StoreState::Read,
                Some(false) => StoreState::Unreadable,
                None => StoreState::Unspecified,
            } as i32,
            settings_file: named(settings.flatten()),
            learning_file: named(learning.flatten()),
            settings_problem: problem(settings.flatten()),
            learning_problem: problem(learning.flatten()),
            learning_save_failed: health.save_failed,
            learning_journal_skipped: health.journal_skipped,
        })
    }
    fn start_activating(
        self: &Arc<Self>,
        tx: &SyncSender<Work>,
        start: impl FnOnce(Option<Activation>) -> Started,
    ) -> io::Result<Started> {
        // Take the job slot before another settings operation can turn the
        // previous model off or remove it.
        let current = self.settings.lock().map_err(|_| io::ErrorKind::Other)?;
        if current.unreadable.is_some() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if current.config.llm {
            return Ok(start(None));
        }
        let admin = Arc::downgrade(self);
        let tx = tx.clone();
        Ok(start(Some(Box::new(move || {
            let admin = admin.upgrade().ok_or(io::ErrorKind::BrokenPipe)?;
            let mut current = admin.settings.lock().map_err(|_| io::ErrorKind::Other)?;
            if !current.config.llm {
                let mut settings = current.config.clone();
                settings.llm = true;
                confirmed(admin.apply_settings(&mut current, settings, &tx)?)?;
            }
            Ok(())
        }))))
    }
    /// Answers a request that needs approvals which cannot be read.
    fn unreadable_approvals(&self) -> serde_json::Value {
        let file = kanade_indexer::Registry::file(self.project_catalog.folder());
        serde_json::json!({
            "reason": Outcome::reason(Some(Outcome::ApprovalsUnreadable)),
            "file": file.to_string_lossy(),
        })
    }
    pub(super) fn start_projects(&self, tx: &SyncSender<Work>) {
        let _ = self.projects(tx);
    }
    fn projects(
        &self,
        tx: &SyncSender<Work>,
    ) -> io::Result<&Arc<kanade_indexer::workflow::Service>> {
        let service = self.project_jobs.get_or_start(|| {
            let analyzer = (self.analyzer)().map_err(|_| io::ErrorKind::NotFound)?;
            Ok(Arc::new(self.project_catalog.jobs(analyzer, tx)?))
        })?;
        // Everything but the scans that nobody asks for goes without it.
        let _ = self.project_monitor.get_or_start(|| {
            let folder = self.project_catalog.folder().to_owned();
            kanade_indexer::monitor::Manager::start(folder, service.clone())
                .map_err(|_| io::ErrorKind::Other.into())
        });
        Ok(service)
    }
    /// Removes the dictionary of an approval that was taken back, and returns
    /// whether it is gone by then. A folder that does not answer keeps the
    /// dictionary there for as long, but neither the request nor its
    /// connection: a thread of its own waits, and finishes this once the
    /// folder answers.
    fn clean_up(&self, cleanup: kanade_indexer::management::Cleanup, patience: Duration) -> bool {
        // As many as there can be approvals. A removal by hand does the rest.
        const LIMIT: usize = 32;
        let held = self.cleanups.clone();
        if Arc::strong_count(&held) > 1 + LIMIT {
            return false;
        }
        let (done, waited) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("kanade-project-cleanup".into())
            .spawn(move || {
                let _ = done.send(cleanup.run().is_ok());
                drop(held);
            });
        thread.is_ok() && waited.recv_timeout(patience).unwrap_or(false)
    }
    /// The file that keeps the learning store from being used, if one does.
    fn learning_unread(&self) -> Option<Unread> {
        let unread = self
            .learning_unread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.learning.get().is_none().then_some(*unread)
    }
    fn path(&self, file: StoredFile) -> PathBuf {
        match file {
            StoredFile::Settings => self.settings_file(),
            StoredFile::Learning => self.learning_file(),
            StoredFile::LearningJournal => self.learning_file().with_added_extension("journal"),
            StoredFile::UserDictionary => dictionary::file(&self.data),
        }
    }
    fn settings_file(&self) -> PathBuf {
        super::settings_file(&self.data)
    }
    fn learning_file(&self) -> PathBuf {
        super::learning_file(&self.data)
    }
    /// Whether a file could not be read for a reason that can end by itself.
    pub(super) fn may_read_again(&self) -> bool {
        let settings = self
            .settings
            .lock()
            .is_ok_and(|current| current.unreadable.is_some_and(Unread::may_pass));
        let words = !self.words.loaded()
            && self
                .words_unread
                .lock()
                .is_ok_and(|recorded| recorded.is_none_or(Unread::may_pass));
        settings || words || self.learning_unread().is_some_and(Unread::may_pass)
    }
    /// Reads such files again, without being asked and while there is no
    /// input. Returns whether any is left.
    pub(super) fn read_again(&self, tx: &SyncSender<Work>) -> bool {
        if let Ok(mut current) = self.settings.lock()
            && current.unreadable.is_some_and(Unread::may_pass)
        {
            self.take_up(&mut current, tx);
        }
        self.read_learning_again(tx);
        self.read_words_again(tx, false);
        self.may_read_again()
    }
    /// Reads registered words that another program had open at the start, which
    /// went on without them. As a rule that is over in a moment. It is
    /// recorded only if it is not.
    pub(super) fn read_words_soon(&self, tx: &SyncSender<Work>) {
        let Ok(mut recorded) = self.words_unread.lock() else {
            return;
        };
        if !self.words.loaded() && recorded.is_none() {
            let until = Instant::now() + BUSY_FILES;
            let read = || once_free(until, |_| dictionary::read_again(&self.data));
            self.use_words(read, &mut recorded, tx);
        }
    }
    /// Puts the registered words into use if their file can be read by now.
    /// Contents that cannot be used are tried again only when somebody `asked`
    /// for the words.
    fn read_words_again(&self, tx: &SyncSender<Work>, asked: bool) {
        // Another thread that holds this is reading the file.
        let Ok(mut recorded) = self.words_unread.try_lock() else {
            return;
        };
        if !self.words.loaded() && (asked || recorded.is_none_or(Unread::may_pass)) {
            self.use_words(|| dictionary::read_again(&self.data), &mut recorded, tx);
        }
    }
    fn use_words(
        &self,
        read: impl FnOnce() -> Result<kanade_session::dictionary::PersonalDictionary, Unread>,
        recorded: &mut Option<Unread>,
        tx: &SyncSender<Work>,
    ) {
        let read = self.words.noting(
            read,
            |read| !matches!(read, Err(found) if found.reason == Reason::NotFound),
        );
        match (read, recorded) {
            (Ok(words), _) => self.words.hand_over(words, tx, self.patience),
            (Err(found), Some(known)) => known.change(found),
            (Err(found), recorded) => {
                found.record();
                *recorded = Some(found);
            }
        }
    }
    /// Reads settings again that could not be read, and puts them into force
    /// or keeps why they still cannot be.
    fn take_up(&self, current: &mut Settings, tx: &SyncSender<Work>) {
        match read_settings(&self.settings_file(), current.unreadable) {
            Ok(settings) => {
                if self.adopt(current, settings, tx).is_ok() {
                    record(Event::SettingsRecovered);
                }
            }
            Err(found) => {
                if let Some(unread) = &mut current.unreadable {
                    unread.change(found);
                }
            }
        }
    }
    /// Starts learning if the store could not be opened before and can be read
    /// now. The engine is handed the same service.
    fn read_learning_again(&self, tx: &SyncSender<Work>) {
        if self.learning.get().is_some() {
            return;
        }
        let Ok(mut unread) = self.learning_unread.lock() else {
            return;
        };
        // Another request may have read it while this one waited.
        if self.learning.get().is_some() || !unread.may_pass() {
            return;
        }
        match read_learning(&self.learning_file(), Some(*unread)) {
            Ok(store) => {
                // A thread that cannot be started now is tried again as well.
                if let Ok(learning) = start_learning(&self.data, store)
                    && self.learning.set(learning.clone()).is_ok()
                {
                    drop(unread);
                    record(Event::LearningStoreRecovered);
                    let _ = tx.send(Work::Learning(learning));
                }
            }
            Err(found) => unread.change(found),
        }
    }
    /// Saves, applies to the engine and updates the model service, in that
    /// order. A settings file that could not be read is refused rather than
    /// written over. Once the file is saved, a missing engine response leaves
    /// application unconfirmed, even if its queue has already closed.
    fn apply_settings(
        &self,
        current: &mut Settings,
        settings: config::Config,
        tx: &SyncSender<Work>,
    ) -> io::Result<Reach> {
        if current.unreadable.is_some() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        settings.save(&self.settings_file())?;
        match self.adopt(current, settings.clone(), tx) {
            Ok(reach) => Ok(reach),
            Err(_) => {
                current.config = settings;
                Ok(None)
            }
        }
    }
    /// Applies settings to the engine and the model service without saving.
    /// Settings handed to the engine are the ones in force from then on: it
    /// applies its work in order, even after the wait for its answer ends, so
    /// a late answer leaves no report of the settings it replaced.
    fn adopt(
        &self,
        current: &mut Settings,
        settings: config::Config,
        tx: &SyncSender<Work>,
    ) -> io::Result<Reach> {
        let (ack, done) = mpsc::sync_channel(1);
        let configure = |projects| {
            tx.send(Work::Configure(
                settings.clone().follow_links(),
                projects,
                ack,
            ))
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
        };
        let enabled = settings.project_dictionary;
        let replaced = if enabled == current.config.project_dictionary {
            configure(None)?;
            None
        } else {
            // Nobody waits here for what switching on has to load.
            Some(self.project_catalog.switch(enabled, tx, configure)?)
        };
        self.llm.set_enabled(settings.llm);
        *current = Settings {
            config: settings,
            unreadable: None,
        };
        let reach = done.recv_timeout(self.patience).ok();
        // The engine has let go of it now, or will in its turn.
        drop(replaced);
        Ok(reach)
    }
    /// Shortens the wait for the engine's answer, for a test of an engine
    /// that does not give one.
    #[cfg(test)]
    pub(super) fn with_patience(mut self, patience: Duration) -> Self {
        self.patience = patience;
        self
    }
    /// Changes the wait for project dictionaries, for a test of folders that
    /// do not answer.
    #[cfg(test)]
    pub(super) fn with_project_patience(mut self, patience: Duration) -> Self {
        self.project_patience = patience;
        self
    }
    /// Names an analyzer, which a test has none beside its own program.
    #[cfg(test)]
    fn with_analyzer(mut self, analyzer: fn() -> anyhow::Result<PathBuf>) -> Self {
        self.analyzer = analyzer;
        self
    }
    #[cfg(test)]
    pub(super) fn project_catalog(&self) -> &Projects {
        &self.project_catalog
    }
    /// A change that takes longer to save than the request waits is not
    /// called off: the learning thread finishes it. The reply tells that its
    /// outcome is not known yet, instead of reporting a failure.
    fn edit_learning(&self, action: AdminAction, done: &str) -> io::Result<serde_json::Value> {
        let managed = self.learner()?.manage_with_timeout(action, self.patience)?;
        Ok(match managed {
            Managed::Saved => serde_json::json!({ done: true }),
            Managed::Unconfirmed => serde_json::json!({ done: false, "reason": "unconfirmed" }),
        })
    }
    /// Reads the learning store. The learning thread keeps readers out for
    /// the instant in which it publishes a change, and the request waits that
    /// out on the thread of its connection. One that cannot read even then
    /// says so, and never that the store is empty.
    fn read_learning<T>(&self, read: impl Fn(&kanade_learn::Store) -> T) -> io::Result<T> {
        let learning = self.learner()?;
        for _ in 0..20 {
            if let Some(value) = learning.read(&read) {
                return Ok(value);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        learning.read(&read).ok_or(io::ErrorKind::WouldBlock.into())
    }
    fn learner(&self) -> io::Result<&LearningService> {
        self.learning.get().ok_or(io::ErrorKind::Unsupported.into())
    }
    fn dictionary(&self, tx: &SyncSender<Work>) -> io::Result<&dictionary::Service> {
        self.dictionary.get_or_start(|| {
            dictionary::Service::start(self.data.join("mozc"), tx.clone(), self.words.clone())
        })
    }
}

#[test]
fn learning_exclusion_pages_and_edits_do_not_enqueue_input_work() {
    use manage::Action;
    use serde_json::json;
    let data = tempfile::tempdir().unwrap();
    let path = data.path().join("kanade/learning.json");
    let mut store = kanade_learn::Store::default();
    for i in 0..50 {
        store
            .block_reading(&format!("あ{}", "い".repeat(i)))
            .unwrap();
    }
    let learning =
        LearningService::with_store(store, path.clone(), data.path().join("absent.hsd")).unwrap();
    let admin = Arc::new(Administration::new(
        data.path().to_owned(),
        Some(config::Config::default()),
        Some(learning),
        Projects::new(data.path(), false),
        kanade_llm::Manager::open(
            data.path().join("kanade/llm"),
            data.path().join("no-worker"),
            false,
        ),
    ));
    let (tx, rx) = mpsc::sync_channel(1);
    let ask = |action: Action, json: &str, offset| -> io::Result<serde_json::Value> {
        let reply = admin.handle(
            &Manage {
                action: action as i32,
                json: json.into(),
                offset,
                ..Default::default()
            },
            &tx,
        )?;
        Ok(serde_json::from_str(&reply.json)?)
    };
    for reading in [r#""kousei""#, r#""""#, "null"] {
        for action in [Action::BlockReading, Action::UnblockReading] {
            assert_eq!(
                ask(action, reading, 0).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
    let missing = Manage {
        action: Action::DeleteLearning as i32,
        record_id: 42,
        ..Default::default()
    };
    assert_eq!(
        admin.handle(&missing, &tx).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert!(
        matches!(admin.response(&missing, &tx).unwrap(), response::Body::Failure(error) if error.code() == failure::Code::Stale)
    );
    assert!(!path.exists());
    // The failed deletion went through the learning thread, after dictionary startup.
    let records = admin
        .handle(
            &Manage {
                action: Action::ListLearning as i32,
                ..Default::default()
            },
            &tx,
        )
        .unwrap();
    assert_eq!(records.learning(), StoreState::Read);
    assert_eq!(records.correction_dictionary(), StoreState::Unreadable);
    assert_eq!(
        ask(Action::BlockReading, r#""ｺｳｾｲ""#, 0).unwrap(),
        json!({"blocked":true})
    );
    let page = |offset| ask(Action::ListBlockedReadings, "", offset).unwrap();
    assert_eq!(page(0)["blocked"].as_array().unwrap().len(), 50);
    assert_eq!(
        page(50),
        json!({"blocked":["コウセイ"],"total":51,"offset":50})
    );
    assert_eq!(
        ask(Action::UnblockReading, r#""こうせい""#, 0).unwrap(),
        json!({"unblocked":true})
    );
    assert_eq!(page(50), json!({"blocked":[],"total":50,"offset":50}));
    assert_eq!(
        ask(Action::UnblockReading, r#""こうせい""#, 0)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        kanade_learn::Store::load(&path)
            .unwrap()
            .blocked_readings()
            .len(),
        50
    );
    assert!(!admin.settings_file().exists());
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[cfg(test)]
mod learning_tests {
    use super::*;
    use manage::Action;
    use serde_json::json;

    /// How long a test waits for the learning thread.
    const PATIENT: Duration = Duration::from_secs(60);

    struct Data {
        folder: tempfile::TempDir,
        learning: LearningService,
    }
    impl Data {
        fn path(&self) -> PathBuf {
            super::super::learning_file(self.folder.path())
        }
        /// A store with the given number of choices and one excluded reading.
        fn new(choices: u64) -> Self {
            let folder = tempfile::tempdir().unwrap();
            let mut store = kanade_learn::Store::default();
            store.block_reading("べつ").unwrap();
            let data = Self {
                learning: LearningService::with_store(
                    store,
                    super::super::learning_file(folder.path()),
                    folder.path().join("absent.hsd"),
                )
                .unwrap(),
                folder,
            };
            for id in 1..=choices {
                data.learn(id);
            }
            data.learning.flush_with_timeout(PATIENT).unwrap();
            data
        }
        fn learn(&self, id: u64) {
            let word = Word {
                reading: "こうせい".into(),
                value: format!("候補{id}"),
            };
            assert!(self.learning.learned(id, vec![], vec![word], 1));
        }
        fn admin(&self, patience: Duration) -> Arc<Administration> {
            administration(self.folder.path(), Some(self.learning.clone()), patience)
        }
        /// Keeps the learning thread from publishing what it saves, and with
        /// that from answering, until the returned value is dropped.
        fn hold(&self) -> Held {
            let (release, released) = mpsc::channel::<()>();
            let (ready, held) = mpsc::channel();
            let learning = self.learning.clone();
            let reader = std::thread::spawn(move || {
                learning.read(|_| {
                    ready.send(()).unwrap();
                    let _ = released.recv();
                });
            });
            held.recv().unwrap();
            Held {
                release: Some(release),
                reader: Some(reader),
            }
        }
    }
    struct Held {
        release: Option<mpsc::Sender<()>>,
        reader: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for Held {
        fn drop(&mut self) {
            self.release.take();
            let _ = self.reader.take().map(std::thread::JoinHandle::join);
        }
    }
    fn administration(
        folder: &std::path::Path,
        learning: Option<LearningService>,
        patience: Duration,
    ) -> Arc<Administration> {
        let llm =
            kanade_llm::Manager::open(folder.join("kanade/llm"), folder.join("no-worker"), false);
        let settings = Some(config::Config::default());
        let projects = Projects::new(folder, false);
        let admin = Administration::new(folder.to_owned(), settings, learning, projects, llm);
        Arc::new(admin.with_patience(patience))
    }
    fn ask(admin: &Arc<Administration>, action: Action, json: &str) -> io::Result<response::Body> {
        let (tx, _rx) = mpsc::sync_channel(1);
        let request = Manage {
            action: action as i32,
            json: json.into(),
            record_id: 1,
            offset: if action == Action::ListLearning {
                50
            } else {
                0
            },
            ..Default::default()
        };
        admin.response(&request, &tx)
    }
    fn value(reply: io::Result<response::Body>) -> (serde_json::Value, Management) {
        let Ok(response::Body::Management(reply)) = reply else {
            panic!("no reply with a result");
        };
        (serde_json::from_str(&reply.json).unwrap(), reply)
    }
    fn refusal(reply: io::Result<response::Body>) -> failure::Code {
        let Ok(response::Body::Failure(failure)) = reply else {
            panic!("not refused");
        };
        failure.code()
    }

    #[test]
    fn an_edit_that_is_not_saved_in_time_is_unconfirmed_and_still_made() {
        for (action, json, done, again) in [
            (Action::DeleteLearning, "", "deleted", false),
            (Action::ClearLearning, "", "cleared", true),
            (Action::BlockReading, r#""こうせい""#, "blocked", true),
            (Action::UnblockReading, r#""べつ""#, "unblocked", false),
        ] {
            let data = Data::new(1);
            let state = || {
                let read = |store: &kanade_learn::Store| {
                    (store.records().count(), store.blocked_readings().len())
                };
                data.learning.read(read).unwrap()
            };
            let held = data.hold();
            let hasty = data.admin(Duration::from_millis(20));
            let (reply, _) = value(ask(&hasty, action, json));
            assert_eq!(reply, json!({ done: false, "reason": "unconfirmed" }));
            drop(held);
            data.learning.flush_with_timeout(PATIENT).unwrap();
            assert_ne!(state(), (1, 1), "{action:?} is carried out");

            // Within the wait the answer comes after the change. What is gone
            // already is reported as such.
            let admin = data.admin(PATIENT);
            let reply = ask(&admin, action, json);
            if again {
                assert_eq!(value(reply).0, json!({ done: true }));
            } else {
                assert_eq!(refusal(reply), failure::Code::Stale);
            }
        }
    }

    #[test]
    fn a_store_that_is_being_published_is_never_listed_as_empty() {
        let data = Data::new(60);
        let admin = data.admin(PATIENT);
        let page = |total: u64| {
            let (page, reply) = value(ask(&admin, Action::ListLearning, ""));
            assert_eq!(reply.learning(), StoreState::Read);
            assert_eq!(page["total"], total);
            assert_eq!(page["records"].as_array().unwrap().len() as u64, total - 50);
            assert_eq!(page["offset"], 50);
            assert_eq!(page["limit"], 10_000);
            assert_eq!(page["full"], false);
        };
        page(60);
        let held = data.hold();
        data.learn(61);
        // Once the learning thread waits to publish this, no reader gets in.
        let deadline = Instant::now() + PATIENT;
        while data.learning.read(|_| ()).is_some() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        for (action, json) in [
            (Action::ListLearning, ""),
            (Action::ListBlockedReadings, ""),
            (Action::PromoteLearning, r#"{"revision":""}"#),
        ] {
            let error = ask(&admin, action, json).err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{action:?}");
        }
        drop(held);
        data.learning.flush_with_timeout(PATIENT).unwrap();
        page(61);

        // Only a store that could not be read has an empty page.
        let admin = administration(data.folder.path(), None, PATIENT);
        let (page, reply) = value(ask(&admin, Action::ListLearning, ""));
        assert_eq!(page, json!({"records":[],"total":0,"offset":0}));
        assert_eq!(reply.learning(), StoreState::Unreadable);
    }

    #[test]
    fn a_project_service_that_could_not_start_is_started_by_a_later_request() {
        let data = tempfile::tempdir().unwrap();
        let Some(admin) = Arc::into_inner(administration(data.path(), None, PATIENT)) else {
            panic!("somebody else holds the administration");
        };
        // No dictionary is built here.
        let admin = Arc::new(admin.with_analyzer(|| Ok("no-analyzer".into())));
        let projects = data.path().join("kanade/projects");
        std::fs::create_dir_all(&projects).unwrap();
        let root = data.path().join("source");
        std::fs::create_dir(&root).unwrap();
        let request = json!({
            "revision": 0, "id": "sample", "root": root, "apps": ["com.example.Editor"]
        })
        .to_string();
        // Nothing can be made below a file.
        let locks = projects.join(".locks");
        std::fs::write(&locks, "").unwrap();
        for _ in 0..2 {
            assert!(ask(&admin, Action::PrepareProject, &request).is_err());
            assert!(admin.project_monitor.get().is_none());
        }
        std::fs::remove_file(&locks).unwrap();
        let (preview, _) = value(ask(&admin, Action::PrepareProject, &request));
        assert_eq!(preview["id"], "sample");
        // It is the one service from here on, and is watched with.
        let started = admin.project_jobs.get().map(Arc::as_ptr);
        let (jobs, _) = value(ask(&admin, Action::ProjectJobStatus, ""));
        assert_eq!(jobs, json!([]));
        let (monitor, _) = value(ask(&admin, Action::ProjectMonitorStatus, ""));
        assert_eq!(monitor["supported"], !cfg!(windows));
        assert_eq!(admin.project_jobs.get().map(Arc::as_ptr), started);
    }

    #[test]
    fn a_start_that_failed_is_tried_again_and_one_that_succeeded_is_kept() {
        let started = OnceStarted::new();
        let refused = || Err(io::ErrorKind::StorageFull.into());
        assert!(started.get_or_start(refused).is_err());
        assert!(started.get().is_none());
        // All of these need it at the same time, and one of them starts it.
        let starts = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let kept = started.get_or_start(|| {
                        std::thread::sleep(Duration::from_millis(20));
                        Ok(starts.fetch_add(1, Ordering::Relaxed))
                    });
                    assert_eq!(*kept.unwrap(), 0);
                });
            }
        });
        assert_eq!(starts.into_inner(), 1);
        assert_eq!(*started.get_or_start(refused).unwrap(), 0);
    }

    #[test]
    fn what_keeps_the_store_from_being_saved_or_read_is_in_every_reply() {
        let data = Data::new(2);
        let admin = data.admin(PATIENT);
        let health = |admin: &Arc<Administration>| {
            let (_, reply) = value(ask(admin, Action::ListBlockedReadings, ""));
            (reply.learning_save_failed, reply.learning_journal_skipped)
        };
        assert_eq!(health(&admin), (false, false));
        // The snapshot cannot be written while a directory has the name of
        // its temporary file. An edit changes nothing then, and says so.
        let temporary = data.path().with_extension("next");
        std::fs::create_dir(&temporary).unwrap();
        for (action, json) in [
            (Action::DeleteLearning, ""),
            (Action::ClearLearning, ""),
            (Action::BlockReading, r#""こうせい""#),
            (Action::UnblockReading, r#""べつ""#),
        ] {
            let refused = refusal(ask(&admin, action, json));
            assert_eq!(refused, failure::Code::Unavailable, "{action:?}");
        }
        let count = |learning: &LearningService| learning.read(|s| s.records().count());
        assert_eq!(count(&data.learning), Some(2));
        assert_eq!(health(&admin), (true, false));
        std::fs::remove_dir(&temporary).unwrap();
        let (_, reply) = value(ask(&admin, Action::UnblockReading, r#""べつ""#));
        assert!(!reply.learning_save_failed);

        // The next choice goes to the journal. Then the snapshot is copied
        // without its time.
        data.learn(3);
        data.learning.flush_with_timeout(PATIENT).unwrap();
        drop(admin);
        let Data { folder, learning } = data;
        drop(learning);
        let path = super::super::learning_file(folder.path());
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + PATIENT)
            .unwrap();
        drop(file);
        let learning = LearningService::start(path, folder.path().join("absent.hsd")).unwrap();
        assert_eq!(count(&learning), Some(2));
        let admin = administration(folder.path(), Some(learning), PATIENT);
        assert_eq!(health(&admin), (false, true));
        let (_, reply) = value(ask(&admin, Action::ClearLearning, ""));
        assert!(!reply.learning_journal_skipped);
    }
}

#[test]
fn listing_dictionary_pages_does_not_enqueue_input_work() {
    let data = tempfile::tempdir().unwrap();
    let llm = kanade_llm::Manager::open(
        data.path().join("kanade/llm"),
        data.path().join("no-worker"),
        false,
    );
    let admin = Arc::new(Administration::new(
        data.path().to_owned(),
        Some(config::Config::default()),
        None,
        Projects::new(data.path(), false),
        llm,
    ));
    let (tx, rx) = mpsc::sync_channel(2);
    for offset in [0, 50] {
        let request = Manage {
            action: manage::Action::ListMozcDictionary as i32,
            offset,
            ..Default::default()
        };
        let reply = admin.handle(&request, &tx).unwrap();
        let page: kanade_session::dictionary::Page = serde_json::from_str(&reply.json).unwrap();
        assert_eq!(page.offset, offset);
    }
    assert!(admin.dictionary.get().is_none());
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}
