use super::{
    projects::{Outcome, Projects, REQUEST_WAIT},
    *,
};
use kanade_learn::service::{AdminAction, LearningService};
use kanade_llm::manager::{Activation, ImportRequest, Started};
use serde::Deserialize;
use std::{
    path::PathBuf,
    sync::{Mutex, OnceLock},
};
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
    project_jobs: OnceLock<io::Result<Arc<kanade_indexer::workflow::Service>>>,
    project_monitor: OnceLock<io::Result<kanade_indexer::monitor::Manager>>,
    dictionary: OnceLock<io::Result<dictionary::Service>>,
    dictionary_pages: kanade_session::dictionary::PageCache,
    /// Whether the registered words in use are those of the file.
    words: dictionary::Loaded,
    /// Why they are not, as far as that was recorded. Held while the file is
    /// read again. Without meaning once `words` is set.
    words_unread: Mutex<Option<Unread>>,
    llm: kanade_llm::Manager,
    /// How long a request waits for the engine to answer settings handed to it.
    patience: Duration,
    /// How long it waits for the project dictionaries it asked to be loaded.
    project_patience: Duration,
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
/// What was read of a file that was there when the engine started. That none
/// is there now does not make this a first start: whoever replaces the file
/// may not have finished. The defaults would switch on what the settings may
/// say is off, and a new learning store would be written over the old one.
fn present<T>(read: Option<T>) -> io::Result<T> {
    read.ok_or_else(|| io::ErrorKind::NotFound.into())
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
            project_jobs: OnceLock::new(),
            project_monitor: OnceLock::new(),
            dictionary: OnceLock::new(),
            dictionary_pages: Default::default(),
            words: dictionary::Loaded::new(true),
            words_unread: Mutex::default(),
            llm,
            patience: Duration::from_secs(5),
            project_patience: REQUEST_WAIT,
        }
    }
    /// Tells why the files could not be read that `new` was given nothing
    /// for. Without this their contents are taken to be at fault, and the
    /// registered words to be in use.
    pub(super) fn note_unread(
        &mut self,
        settings: Option<Unread>,
        learning: Option<Unread>,
        words: Option<Unread>,
    ) {
        if let (Some(unread), Ok(current)) = (settings, self.settings.get_mut()) {
            current.unreadable = Some(unread);
        }
        if let (Some(unread), Ok(current)) = (learning, self.learning_unread.get_mut()) {
            *current = unread;
        }
        if let (Some(unread), Ok(recorded)) = (words, self.words_unread.get_mut()) {
            self.words = dictionary::Loaded::new(false);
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
                serde_json::to_value(self.project_monitor.get().and_then(|result|result.as_ref().ok()).map(|manager|manager.status()).unwrap_or_default())?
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
                    Some(Ok(service)) if action == Action::CancelProjectJob => serde_json::to_value(service.cancel(request.job_id).map_err(|_| io::ErrorKind::InvalidData)?)?,
                    Some(Ok(service)) => serde_json::to_value(service.status(request.job_id).map_err(|_| io::ErrorKind::InvalidData)?)?,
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
                use kanade_indexer::management::{EditError, EditState, Listing, Reply};
                let edit = serde_json::from_str(&request.json).map_err(|_| io::ErrorKind::InvalidInput)?;
                let data = self.project_catalog.folder();
                // What is taken back ends here, before anything looks at a folder.
                let saved = || self.project_catalog.request(tx);
                let reply = match kanade_indexer::management::apply_with(data, edit, saved) {
                    Ok(outcome) => Reply {
                        result: EditState::Applied,
                        listing: Some(outcome.listing),
                        cleanup_complete: outcome.cleanup_complete,
                        reloaded: self
                            .project_catalog
                            .settled(self.project_patience)
                            .is_some_and(Outcome::reloaded),
                    },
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
                    self.take_up(&mut current, config::Config::load(&self.settings_file()), tx);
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
            Action::ListLearning => self.learning.get().and_then(|learning| learning.read(|store| {
                serde_json::json!({
                    "records":store.records().skip(request.offset as usize).take(50).cloned().collect::<Vec<_>>(),
                    "total":store.records().count(), "offset":request.offset
                })
            })).unwrap_or_else(|| serde_json::json!({"records":[],"total":0,"offset":0})),
            Action::ListBlockedReadings => self.learner()?.read(|store| {
                let readings = store.blocked_readings();
                let start = (request.offset as usize).min(readings.len());
                let end = (start + 50).min(readings.len());
                serde_json::json!({
                    "blocked": &readings[start..end], "total": readings.len(), "offset": request.offset
                })
            }).ok_or(io::ErrorKind::WouldBlock)?,
            Action::ListMozcDictionary => {
                let page = self.dictionary_pages.read(&self.data.join("mozc"), request.offset)
                    .map_err(|_| io::ErrorKind::InvalidData)?;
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
                    Some(Ok(service)) => {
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
                let correction = self.learner()?.read(|store| {
                    store.records().find(|r| r.id == request.record_id)
                        .map(|r| r.correction.clone())
                }).flatten().ok_or(io::ErrorKind::NotFound)?;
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
                self.learner()?.manage(AdminAction::Delete(request.record_id))?;
                serde_json::json!({"deleted":true})
            }
            Action::ClearLearning => {
                self.learner()?.manage(AdminAction::Clear)?;
                serde_json::json!({"cleared":true})
            }
            Action::BlockReading | Action::UnblockReading => {
                let reading: String = serde_json::from_str(&request.json)
                    .map_err(|_| io::ErrorKind::InvalidInput)?;
                if reading.len() > 256 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                if action == Action::BlockReading {
                    self.learner()?.manage(AdminAction::Block(reading))?;
                    serde_json::json!({"blocked":true})
                } else {
                    self.learner()?.manage(AdminAction::Unblock(reading))?;
                    serde_json::json!({"unblocked":true})
                }
            }
            Action::ClearMozcConversion | Action::ClearMozcPrediction => {
                // Reserved wire operations from older clients. No external history exists.
                return Err(io::ErrorKind::Unsupported.into());
            }
        };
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
        self.project_jobs
            .get_or_init(|| {
                let analyzer = kanade_indexer::workflow::analyzer_path()
                    .map_err(|_| io::ErrorKind::NotFound)?;
                let service = Arc::new(self.project_catalog.jobs(analyzer, tx)?);
                let _ = self.project_monitor.get_or_init(|| {
                    kanade_indexer::monitor::Manager::start(
                        self.project_catalog.folder().to_owned(),
                        service.clone(),
                    )
                    .map_err(|_| io::ErrorKind::Other.into())
                });
                Ok(service)
            })
            .as_ref()
            .map_err(|_| io::ErrorKind::Other.into())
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
        let words = !self.words.get()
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
            let read = config::Config::read(&self.settings_file());
            self.take_up(&mut current, read.and_then(present), tx);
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
        if !self.words.get() && recorded.is_none() {
            let until = Instant::now() + BUSY_FILES;
            let read = once_free(until, || dictionary::read_again(&self.data));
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
        if !self.words.get() && (asked || recorded.is_none_or(Unread::may_pass)) {
            self.use_words(dictionary::read_again(&self.data), &mut recorded, tx);
        }
    }
    fn use_words(
        &self,
        read: Result<kanade_session::dictionary::PersonalDictionary, Unread>,
        recorded: &mut Option<Unread>,
        tx: &SyncSender<Work>,
    ) {
        match (read, recorded) {
            (Ok(words), _) => self.words.hand_over(words, tx, self.patience),
            (Err(found), Some(known)) => known.change(found),
            (Err(found), recorded) => {
                found.record();
                *recorded = Some(found);
            }
        }
    }
    /// Puts settings into force that could be read after all, or keeps why
    /// they still cannot.
    fn take_up(
        &self,
        current: &mut Settings,
        read: io::Result<config::Config>,
        tx: &SyncSender<Work>,
    ) {
        match read {
            Ok(settings) => {
                if self.adopt(current, settings, tx).is_ok() {
                    record(Event::SettingsRecovered);
                }
            }
            Err(error) => {
                if let Some(unread) = &mut current.unreadable {
                    unread.change(Unread::of(StoredFile::Settings, &error));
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
        let read = match Store::open(&self.learning_file()) {
            Ok(store) => present(store).map_err(|error| Unread::of(StoredFile::Learning, &error)),
            Err(failure) => Err(Unread::of(failure.file, &failure.error)),
        };
        match read {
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
    #[cfg(test)]
    pub(super) fn project_catalog(&self) -> &Projects {
        &self.project_catalog
    }
    fn learner(&self) -> io::Result<&LearningService> {
        self.learning.get().ok_or(io::ErrorKind::Unsupported.into())
    }
    fn dictionary(&self, tx: &SyncSender<Work>) -> io::Result<&dictionary::Service> {
        self.dictionary
            .get_or_init(|| {
                dictionary::Service::start(self.data.join("mozc"), tx.clone(), self.words.clone())
            })
            .as_ref()
            .map_err(|_| io::ErrorKind::Other.into())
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
