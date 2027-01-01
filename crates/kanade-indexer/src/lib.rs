// SPDX-License-Identifier: MIT
//! Project dictionaries contain approved vocabulary, never source or document excerpts.
use anyhow::{Context, Result, ensure};
use hasami::kana::reading_key;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
pub mod failure;
mod lifetime;
pub mod management;
pub use management::remove_project;
pub mod monitor;
pub mod overrides;
mod readings;
pub mod scan;
pub mod watch;
pub mod workflow;

/// A volume that does not answer, for the tests of what waits for a look at
/// an approved folder. Compiled only with the `fault-injection` feature, which
/// no shipped build enables.
#[cfg(feature = "fault-injection")]
pub mod fault {
    use std::path::{Path, PathBuf};

    /// Keeps every look at one folder from ending, in every process, until
    /// this is dropped.
    pub struct Held(PathBuf);
    pub fn hold(root: &Path) -> Held {
        let gate = gate(root);
        std::fs::write(&gate, "").expect("a file beside the folder");
        Held(gate)
    }
    impl Held {
        /// Waits until somebody looks at the folder.
        pub fn reached(&self) {
            let reached = reached(&self.0);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !reached.exists() {
                assert!(std::time::Instant::now() < deadline, "nobody looks there");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
    impl Drop for Held {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(reached(&self.0));
            let _ = std::fs::remove_file(&self.0);
        }
    }
    fn reached(gate: &Path) -> PathBuf {
        gate.with_added_extension("reached")
    }
    fn gate(root: &Path) -> PathBuf {
        let mut name = root.as_os_str().to_owned();
        name.push(".held");
        name.into()
    }
    pub(crate) fn wait(root: &Path) {
        let gate = gate(root);
        if gate.exists() {
            let _ = std::fs::write(reached(&gate), "");
        }
        while gate.exists() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub id: String,
    #[serde(default)]
    pub approval: u64,
    pub root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory_binding: Option<String>,
    #[serde(default)]
    pub monitoring: bool,
    pub apps: Vec<String>,
    pub enabled: bool,
    #[serde(default)]
    pub readings: BTreeMap<String, String>,
}
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    #[serde(default)]
    pub revision: u64,
    pub projects: Vec<Project>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Term {
    pub reading: String,
    pub value: String,
}
#[derive(Default, Serialize, Deserialize)]
pub struct Generation {
    pub generation: u64,
    #[serde(default)]
    pub approval: u64,
    pub files: BTreeMap<String, Vec<Term>>,
}
#[derive(Default)]
pub struct Catalog {
    projects: Vec<ProjectTerms>,
    /// Enabled approvals whose dictionary could not be loaded: their folder
    /// was not found as it was approved, or the dictionary could not be read.
    left_out: usize,
    /// One of these may load later without anybody changing it: its folder
    /// could not be looked at, or its dictionary could not be read. A folder
    /// that was replaced does not become the approved one again by itself.
    pending: bool,
}
struct ProjectTerms {
    project: Project,
    binding: Option<String>,
    index: Arc<GenerationIndex>,
}
struct GenerationIndex {
    generation: u64,
    digest: [u8; 32],
    /// Unique pairs ordered by canonical reading, then spelling.
    terms: Box<[Term]>,
}
impl GenerationIndex {
    fn values<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a String> {
        let start = self
            .terms
            .partition_point(|term| term.reading.as_str() < key);
        self.terms[start..]
            .iter()
            .take_while(move |term| term.reading == key)
            .map(|term| &term.value)
    }
}
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(&read_json_bytes(path)?)?)
}
fn read_json_bytes(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = vec![];
    std::fs::File::open(path)?
        .take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 8 * 1024 * 1024,
        "project data exceeds its limit"
    );
    Ok(bytes)
}
pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() <= 8 * 1024 * 1024,
        "project data exceeds its limit"
    );
    let parent = path.parent().context("missing directory")?;
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut options = std::fs::File::options();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let (temporary, mut file) = loop {
        let sequence = SEQUENCE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| std::io::Error::other("temporary sequence exhausted"))?;
        let temporary = path.with_extension(format!("{}-{sequence}.next", std::process::id()));
        match options.open(&temporary) {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let result = (|| -> Result<()> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}
// The registry and dictionary directories share a parent. Probe an existing
// name there even before the first index, without writing during a reload.
// On the first registry save the writer has already created the lock directory.
fn storage_ignores_case(data: &Path) -> Result<bool> {
    let marker = if data.join("registry.json").try_exists()? {
        "registry.json"
    } else {
        ensure!(data.join(".locks").try_exists()?, "project storage changed");
        ".locks"
    };
    if !data.join(marker.to_ascii_uppercase()).try_exists()? {
        return Ok(false);
    }
    // On case-sensitive storage both spellings could exist independently.
    let mut seen = false;
    for entry in std::fs::read_dir(data)? {
        if entry?
            .file_name()
            .eq_ignore_ascii_case(std::ffi::OsStr::new(marker))
        {
            if seen {
                return Ok(false);
            }
            seen = true;
        }
    }
    ensure!(seen, "project storage changed");
    Ok(true)
}
impl Registry {
    pub fn can_approve(&self, data: &Path, id: &str) -> Result<bool> {
        Ok(valid_id(id) && self.projects.len() < 32 && !self.storage_in_use(data, id)?)
    }
    // Project IDs are ASCII. Case variants matter only for storage ownership,
    // never when selecting a particular approval for an edit or a revocation.
    fn has_storage_alias(&self, data: &Path, id: &str) -> Result<bool> {
        Ok(self
            .projects
            .iter()
            .any(|p| p.id != id && p.id.eq_ignore_ascii_case(id))
            && storage_ignores_case(data)?)
    }
    fn storage_in_use(&self, data: &Path, id: &str) -> Result<bool> {
        Ok(self.projects.iter().any(|p| p.id == id) || self.has_storage_alias(data, id)?)
    }
    fn ensure_exclusive_storage(&self, data: &Path, id: &str) -> Result<()> {
        ensure!(
            !self.has_storage_alias(data, id)?,
            "project dictionary shared by multiple approvals"
        );
        Ok(())
    }
    /// The file that keeps the approvals.
    pub fn file(data: &Path) -> PathBuf {
        data.join("registry.json")
    }
    /// What can be done about a file that cannot be read, for a terminal. The
    /// reason alone names neither the file nor a way out.
    pub fn repair_advice(file: &str) -> String {
        format!(
            "cannot read the project approvals in {file}; restore that file, \
             or move it away and approve the projects again"
        )
    }
    pub fn load(data: &Path) -> Result<Self> {
        let path = Self::file(data);
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let registry: Self = read_json(&path)?;
        ensure!(registry.projects.len() <= 32, "too many projects");
        for (i, p) in registry.projects.iter().enumerate() {
            ensure!(
                valid_id(&p.id)
                    && !p.apps.is_empty()
                    && p.apps.len() <= 64
                    && p.apps
                        .iter()
                        .all(|a| !a.is_empty() && a.len() <= management::LEGACY_MAX_APP_BYTES),
                "invalid project approval"
            );
            // Legacy case variants can still be read and revoked individually
            // only if their generations are distinguishable by approval.
            for q in &registry.projects[..i] {
                ensure!(p.id != q.id, "ambiguous project approvals");
                if p.approval == q.approval && p.id.eq_ignore_ascii_case(&q.id) {
                    ensure!(!storage_ignores_case(data)?, "ambiguous project approvals");
                }
            }
        }
        Ok(registry)
    }
    pub fn save(&mut self, data: &Path) -> Result<()> {
        let lock = storage_lock(data, "registry")?;
        self.save_locked(data, &lock)
    }
    fn save_locked(&mut self, data: &Path, _lock: &StorageLock) -> Result<()> {
        let stored = Self::load(data)?;
        if stored.revision != self.revision {
            return Err(RegistryChanged.into());
        }
        for (i, p) in self.projects.iter().enumerate() {
            ensure!(
                !self.projects[..i].iter().any(|q| p.id == q.id),
                "duplicate project ID"
            );
            let previous = stored
                .projects
                .iter()
                .find(|q| p.id == q.id && p.approval == q.approval);
            if previous.is_none() {
                self.ensure_exclusive_storage(data, &p.id)?;
            }
            if previous.is_none_or(|q| p.apps != q.apps) {
                ensure!(management::valid_apps(&p.apps), "invalid application IDs");
            }
        }
        let next = Self {
            revision: self.revision.checked_add(1).context("registry exhausted")?,
            projects: self.projects.clone(),
        };
        write_json(&Self::file(data), &next)?;
        self.revision = next.revision;
        Ok(())
    }
}
#[derive(Debug)]
struct RegistryChanged;
impl std::fmt::Display for RegistryChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("project approvals changed; reload before saving")
    }
}
impl std::error::Error for RegistryChanged {}
/// Why a load of the dictionaries ended without a catalogue although the
/// approvals could be read. Any other failure means that they could not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadEnded {
    /// The approvals changed on the way, so what was read may belong to an
    /// access that has been taken back.
    ApprovalsChanged,
    /// Nobody wants the result any more.
    Unwanted,
}
impl std::fmt::Display for LoadEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ApprovalsChanged => "project approvals changed during reload",
            Self::Unwanted => "project reload was given up",
        })
    }
}
impl std::error::Error for LoadEnded {}
struct StorageLock(std::fs::File);
impl Drop for StorageLock {
    fn drop(&mut self) {
        // A concurrent spawn can temporarily retain the open file description.
        let _ = self.0.unlock();
    }
}
/// Makes the folder of the locks, and with it the one of the project data.
fn lock_folder(data: &Path) -> Result<PathBuf> {
    let directory = data.join(".locks");
    std::fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(directory)
}
fn storage_lock(data: &Path, name: &str) -> Result<StorageLock> {
    let directory = lock_folder(data)?;
    let mut options = std::fs::File::options();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(directory.join(format!("{name}.lock")))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock)
                if name == "registry" && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(error) => return Err(error).context("project storage is busy"),
        }
    }
    Ok(StorageLock(file))
}
struct RootIdentity {
    binding: String,
    #[cfg(windows)]
    previous_binding: String,
}
impl RootIdentity {
    /// The folder at `root`, as long as it is the one that was approved.
    fn approved(root: &Path, binding: Option<&str>) -> Result<Self> {
        use failure::{Failure, FailureKind};
        let identity = Self::capture(root).map_err(|error| {
            let kind = if out_of_reach(&error) {
                FailureKind::DirectoryUnavailable
            } else {
                FailureKind::DirectoryChanged
            };
            error.context(Failure::from(kind))
        })?;
        ensure!(
            binding.is_none_or(|expected| identity.matches_saved(expected)),
            Failure::from(FailureKind::DirectoryChanged)
        );
        Ok(identity)
    }
    fn capture(root: &Path) -> Result<Self> {
        #[cfg(feature = "fault-injection")]
        fault::wait(root);
        ensure!(root.canonicalize()? == root, "approved root changed");
        #[cfg(windows)]
        {
            use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
                GetFileInformationByHandle,
            };
            let handle = std::fs::File::options()
                .access_mode(0)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(root)?;
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: the directory handle remains open and info is a writable output record.
            if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            ensure!(
                info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
                    == FILE_ATTRIBUTE_DIRECTORY,
                "approved root is not a directory"
            );
            let created = handle
                .metadata()?
                .created()?
                .duration_since(std::time::UNIX_EPOCH)?;
            let previous_binding =
                format!("created:{}:{}", created.as_secs(), created.subsec_nanos());
            let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
            ensure!(index != 0, "directory file ID unavailable");
            Ok(Self {
                binding: format!(
                    "windows:{}:{index}:{previous_binding}",
                    info.dwVolumeSerialNumber
                ),
                previous_binding,
            })
        }
        #[cfg(not(windows))]
        {
            let metadata = std::fs::symlink_metadata(root)?;
            ensure!(metadata.is_dir(), "approved root is not a directory");
            #[cfg(unix)]
            let binding = {
                use std::os::unix::fs::MetadataExt;
                format!("unix:{}:{}", metadata.dev(), metadata.ino())
            };
            #[cfg(not(unix))]
            let binding = {
                let created = metadata.created()?.duration_since(std::time::UNIX_EPOCH)?;
                format!("created:{}:{}", created.as_secs(), created.subsec_nanos())
            };
            Ok(Self { binding })
        }
    }
    fn matches(&self, root: &Path) -> bool {
        Self::capture(root).is_ok_and(|current| self.binding == current.binding)
    }
    fn matches_saved(&self, expected: &str) -> bool {
        #[cfg(windows)]
        if self.previous_binding == expected {
            return true;
        }
        self.binding == expected
    }
}
/// Whether `RootIdentity::capture` could not look at a folder, rather than
/// found another one than was approved. It may only be away for now.
fn out_of_reach(error: &anyhow::Error) -> bool {
    error.is::<std::io::Error>()
}
fn directory_matches(root: &Path, expected: &str) -> bool {
    RootIdentity::capture(root).is_ok_and(|identity| identity.matches_saved(expected))
}
pub fn directory_binding(root: &Path) -> Result<String> {
    Ok(RootIdentity::capture(root)?.binding)
}
impl Project {
    /// Whether this is the approval that `previous` was, of the same folder.
    /// One from before folders were bound can have been bound since.
    fn continues(&self, previous: &Self) -> bool {
        self.id == previous.id
            && self.approval == previous.approval
            && self.root == previous.root
            && (previous.directory_binding.is_none()
                || self.directory_binding == previous.directory_binding)
    }
    fn can_reuse_terms_from(&self, previous: &Self) -> bool {
        // Monitoring only schedules scans. Require an explicit choice for every new field.
        let Self {
            id,
            approval,
            root,
            directory_binding,
            monitoring: _,
            apps,
            enabled,
            readings,
        } = self;
        id == &previous.id
            && approval == &previous.approval
            && root == &previous.root
            && directory_binding == &previous.directory_binding
            && apps == &previous.apps
            && enabled == &previous.enabled
            && readings == &previous.readings
    }
}
impl Catalog {
    pub fn load(data: &Path) -> Result<Self> {
        Self::refresh(data, &Self::default()).map(|(catalog, _)| catalog)
    }
    /// Loads what is approved now, and whether a dictionary that is there
    /// could not be read. Terms of the previous catalogue stay in that case.
    pub fn refresh(data: &Path, previous: &Self) -> Result<(Self, bool)> {
        Self::refresh_while(data, previous, &|| true)
    }
    /// Like `refresh`, and touches no further folder or dictionary once
    /// `wanted` denies. One look at an approved folder can take as long as
    /// its volume does.
    pub fn refresh_while(
        data: &Path,
        previous: &Self,
        wanted: &dyn Fn() -> bool,
    ) -> Result<(Self, bool)> {
        Self::refresh_registry(data, previous, &Registry::load(data)?, wanted)
    }
    fn refresh_registry(
        data: &Path,
        previous: &Self,
        registry: &Registry,
        wanted: &dyn Fn() -> bool,
    ) -> Result<(Self, bool)> {
        let mut catalog = Self::default();
        let mut retry = false;
        for project in registry.projects.iter().filter(|p| p.enabled) {
            if !wanted() {
                return Err(LoadEnded::Unwanted.into());
            }
            // An approval that has published no generation has nothing to
            // load or to try again: its first scan announces itself. Terms
            // that were in use and lost their files are another matter.
            if !previous.holds(project) && published(data, &project.id) == Some(false) {
                continue;
            }
            let identity = RootIdentity::capture(&project.root);
            // That may have taken long enough for the answer to change.
            if !wanted() {
                return Err(LoadEnded::Unwanted.into());
            }
            if let Some(expected) = &project.directory_binding
                && !identity
                    .as_ref()
                    .is_ok_and(|root| root.matches_saved(expected))
            {
                catalog.left_out += 1;
                catalog.pending |= identity.as_ref().is_err_and(out_of_reach);
                continue;
            }
            // Legacy approvals without a saved binding are still readable. Only
            // share a validated index when the actual directory is unchanged.
            let binding = identity.ok().map(|root| root.binding);
            let old = previous.projects.iter().find(|p| {
                p.project.id == project.id
                    && p.project.approval == project.approval
                    && p.project.root == project.root
                    && p.project.directory_binding == project.directory_binding
                    && p.binding == binding
            });
            let cached = old.filter(|_| binding.is_some()).map(|p| &p.index);
            let index = match project_terms(data, project, cached) {
                Ok(Some(index)) => index,
                Ok(None) => continue,
                Err(_) => {
                    catalog.left_out += 1;
                    catalog.pending = true;
                    retry = true;
                    let Some(old) = old.filter(|p| project.can_reuse_terms_from(&p.project)) else {
                        continue;
                    };
                    old.index.clone()
                }
            };
            catalog.projects.push(ProjectTerms {
                project: project.clone(),
                binding,
                index,
            });
        }
        if &Registry::load(data)? != registry {
            return Err(LoadEnded::ApprovalsChanged.into());
        }
        Ok((catalog, retry))
    }
    /// How many enabled approvals could not be loaded. One that has never
    /// been indexed is not among them. Nothing names a project or a folder.
    pub fn left_out(&self) -> usize {
        self.left_out
    }
    /// Whether loading again later can find what was left out now.
    pub fn pending(&self) -> bool {
        self.pending
    }
    /// Whether both offer the very same terms to the same applications.
    pub fn same_terms(&self, other: &Self) -> bool {
        self.projects.len() == other.projects.len()
            && self
                .projects
                .iter()
                .zip(&other.projects)
                .all(|(a, b)| Arc::ptr_eq(&a.index, &b.index) && a.project.apps == b.project.apps)
    }
    /// What is left of this catalogue once it offers only what `registry`
    /// still allows, or `None` if that is all of it. Terms stay for an approval
    /// that holds and is enabled, and for the applications that had them and
    /// are still approved.
    ///
    /// This looks at no folder and adds nothing. Another application, or an
    /// approval that is enabled again, gets its terms from a load, which
    /// checks the folder first.
    pub fn narrowed(&self, registry: &Registry) -> Option<Self> {
        let allowed = |terms: &ProjectTerms| -> Vec<String> {
            let mut apps = terms.project.apps.clone();
            let approval = registry
                .projects
                .iter()
                .find(|project| project.enabled && project.continues(&terms.project));
            apps.retain(|app| approval.is_some_and(|project| project.apps.contains(app)));
            apps
        };
        if self
            .projects
            .iter()
            .all(|terms| allowed(terms).len() == terms.project.apps.len())
        {
            return None;
        }
        let mut projects = Vec::new();
        for terms in &self.projects {
            let apps = allowed(terms);
            if !apps.is_empty() {
                projects.push(ProjectTerms {
                    project: Project {
                        apps,
                        ..terms.project.clone()
                    },
                    binding: terms.binding.clone(),
                    index: terms.index.clone(),
                });
            }
        }
        Some(Self { projects, ..*self })
    }
    /// Whether no application is offered any term.
    pub fn is_empty(&self) -> bool {
        self.projects.is_empty()
    }
    /// Whether terms of this approval are in the catalogue.
    fn holds(&self, project: &Project) -> bool {
        self.projects
            .iter()
            .any(|p| p.project.id == project.id && p.project.approval == project.approval)
    }
    pub fn lookup(&self, app: &str, reading: &str) -> Vec<String> {
        let key = reading_key(reading);
        let mut values: Vec<_> = self
            .projects
            .iter()
            .filter(|p| p.project.apps.iter().any(|a| a == app))
            .flat_map(|p| p.index.values(&key))
            .take(16)
            .cloned()
            .collect();
        values.sort();
        values.dedup();
        values
    }
}
/// Whether a dictionary was ever published for a project ID. `None` if that
/// cannot be told.
pub(crate) fn published(data: &Path, id: &str) -> Option<bool> {
    data.join(id).join("current.json").try_exists().ok()
}
fn project_terms(
    data: &Path,
    project: &Project,
    cached: Option<&Arc<GenerationIndex>>,
) -> Result<Option<Arc<GenerationIndex>>> {
    let folder = data.join(&project.id);
    let current: u64 = read_json(&folder.join("current.json"))?;
    let load = |number| generation_index(&folder, number, project.approval, cached);
    let index = load(current)?;
    // A legacy case collision may have left this approval's last published
    // generation immediately behind the other project's current pointer.
    if index.is_none() && project.approval != 0 && current > 1 && storage_ignores_case(data)? {
        let previous = current - 1;
        // A new approval need not have a previous generation. If we already
        // used that generation, even its disappearance must trigger a retry.
        if cached.is_some_and(|index| index.generation == previous)
            || folder
                .join(format!("generation-{previous}.json"))
                .try_exists()?
        {
            return load(previous);
        }
    }
    Ok(index)
}
fn generation_index(
    folder: &Path,
    number: u64,
    approval: u64,
    cached: Option<&Arc<GenerationIndex>>,
) -> Result<Option<Arc<GenerationIndex>>> {
    // Check the bytes on every reload, including explicit retries after a
    // replacement or corruption under the same generation number.
    let bytes = read_json_bytes(&folder.join(format!("generation-{number}.json")))?;
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    if let Some(index) = cached
        && index.generation == number
        && index.digest == digest
    {
        return Ok(Some(index.clone()));
    }
    #[cfg(test)]
    catalog_tests::PARSES.set(catalog_tests::PARSES.get() + 1);
    let generation: Generation = serde_json::from_slice(&bytes)?;
    drop(bytes);
    ensure!(
        generation.generation == number,
        "project generation mismatch"
    );
    if generation.approval != approval {
        return Ok(None);
    }
    Ok(Some(Arc::new(GenerationIndex {
        generation: number,
        digest,
        terms: index_terms(generation.files.into_values().flatten()),
    })))
}

fn index_terms(terms: impl IntoIterator<Item = Term>) -> Box<[Term]> {
    // Apply the input bound before validation or sorting, in file order.
    let mut terms: Vec<_> = terms
        .into_iter()
        .take(50_000)
        .filter_map(|mut term| {
            if let Cow::Owned(reading) = validated_reading(&term)? {
                term.reading = reading;
            }
            Some(term)
        })
        .collect();
    terms.sort_unstable_by(|a, b| (&a.reading, &a.value).cmp(&(&b.reading, &b.value)));
    terms.dedup();
    terms.into_boxed_slice()
}

pub fn valid_term(term: &Term) -> bool {
    validated_reading(term).is_some()
}

fn validated_reading(term: &Term) -> Option<Cow<'_, str>> {
    if term.value.is_empty()
        || term.value.chars().count() > 64
        || term.value.chars().any(char::is_whitespace)
        || term.reading.is_empty()
        || term.reading.chars().count() > 128
    {
        return None;
    }
    let canonical = |text: &str| text.chars().all(|c| matches!(c, 'ァ'..='ヺ' | 'ー'));
    if canonical(&term.reading) {
        return Some(Cow::Borrowed(&term.reading));
    }
    let key = reading_key(&term.reading);
    canonical(&key).then_some(Cow::Owned(key))
}
#[cfg(test)]
mod catalog_tests;
#[cfg(test)]
#[path = "../tests/support/stand_in.rs"]
mod stand_in;
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn new_windows_approvals_bind_the_file_id_and_old_approvals_remain_readable() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let identity = RootIdentity::capture(&root).unwrap();
        assert!(identity.binding.starts_with("windows:"));
        assert!(identity.previous_binding.starts_with("created:"));
        assert!(directory_matches(&root, &identity.previous_binding));
        assert!(directory_matches(&root, &identity.binding));
        assert!(!directory_matches(&root, "created:0:0"));
    }

    #[test]
    fn interrupted_temporary_write_does_not_block_future_generations() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("current.json");
        std::fs::write(target.with_extension("next"), "incomplete").unwrap();
        write_json(&target, &42u64).unwrap();
        assert_eq!(read_json::<u64>(&target).unwrap(), 42);
        assert_eq!(
            std::fs::read_to_string(target.with_extension("next")).unwrap(),
            "incomplete"
        );
    }
    #[test]
    fn first_save_checks_case_variants_before_a_registry_or_generation_exists() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path();
        std::fs::create_dir(data.join("Probe")).unwrap();
        let shared = data.join("probe").try_exists().unwrap();
        let mut registry = Registry {
            revision: 0,
            projects: ["Alpha", "alpha"]
                .into_iter()
                .map(|id| Project {
                    id: id.into(),
                    approval: 0,
                    root: data.into(),
                    apps: vec!["editor".into()],
                    enabled: true,
                    monitoring: false,
                    directory_binding: None,
                    readings: Default::default(),
                })
                .collect(),
        };
        assert_eq!(registry.save(data).is_err(), shared);
        if shared {
            assert!(!data.join("registry.json").exists());
        } else {
            // An unrelated uppercase filename must not make distinct IDs ambiguous.
            std::fs::File::create_new(data.join("REGISTRY.JSON")).unwrap();
            assert!(Registry::load(data).unwrap() == registry);
        }
    }
    #[test]
    fn stale_registry_writes_and_parallel_index_locks_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let mut current = Registry::default();
        current.save(temp.path()).unwrap();
        let mut stale = Registry::load(temp.path()).unwrap();
        current.save(temp.path()).unwrap();
        assert!(stale.save(temp.path()).is_err());
        assert_eq!(
            Registry::load(temp.path()).unwrap().revision,
            current.revision
        );
        let lock = storage_lock(temp.path(), "index-sample").unwrap();
        assert!(storage_lock(temp.path(), "index-sample").is_err());
        let inherited = lock.0.try_clone().unwrap();
        drop(lock);
        assert!(storage_lock(temp.path(), "index-sample").is_ok());
        drop(inherited);
    }
    #[test]
    fn approval_does_not_follow_a_replaced_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let identity = RootIdentity::capture(&root).unwrap();
        std::fs::rename(&root, temp.path().join("old")).unwrap();
        std::fs::create_dir(&root).unwrap();
        assert!(!identity.matches(&root));
        #[cfg(unix)]
        {
            std::fs::remove_dir(&root).unwrap();
            std::os::unix::fs::symlink(temp.path().join("old"), &root).unwrap();
            assert!(!identity.matches(&root));
        }
    }
    #[test]
    fn monitoring_changes_retain_terms_only_for_the_same_approval_until_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let root = dir.path().join("source");
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let mut registry = Registry {
            revision: 0,
            projects: vec![Project {
                id: "sample".into(),
                approval: 7,
                root: root.clone(),
                directory_binding: Some(directory_binding(&root).unwrap()),
                monitoring: false,
                apps: vec!["editor".into()],
                enabled: true,
                readings: BTreeMap::new(),
            }],
        };
        registry.save(&data).unwrap();
        let folder = data.join("sample");
        let publish = |generation, value: &str| {
            let term = Term {
                reading: "サンプル".into(),
                value: value.into(),
            };
            write_json(
                &folder.join(format!("generation-{generation}.json")),
                &Generation {
                    generation,
                    approval: 7,
                    files: [("source.rs".into(), vec![term])].into(),
                },
            )
            .unwrap();
            write_json(&folder.join("current.json"), &generation).unwrap();
        };
        publish(1, "First");
        let mut catalog = Catalog::load(&data).unwrap();
        assert_eq!(catalog.lookup("editor", "サンプル"), ["First"]);
        std::fs::write(folder.join("generation-1.json"), "{").unwrap();
        for monitoring in [true, false] {
            registry.projects[0].monitoring = monitoring;
            registry.save(&data).unwrap();
            let (retained, retry) = Catalog::refresh(&data, &catalog).unwrap();
            assert!(retry);
            assert_eq!(retained.lookup("editor", "サンプル"), ["First"]);
            assert_eq!(retained.projects[0].project.monitoring, monitoring);
            catalog = retained;
        }

        publish(2, "Second");
        let (recovered, retry) = Catalog::refresh(&data, &catalog).unwrap();
        assert!(!retry);
        assert_eq!(recovered.lookup("editor", "サンプル"), ["Second"]);

        let approved = registry.projects[0].clone();
        std::fs::remove_file(folder.join("generation-2.json")).unwrap();
        registry.projects[0].enabled = false;
        registry.save(&data).unwrap();
        let (disabled, retry) = Catalog::refresh(&data, &recovered).unwrap();
        assert!(!retry);
        assert!(disabled.lookup("editor", "サンプル").is_empty());
        registry.projects.clear();
        registry.save(&data).unwrap();
        let (revoked, retry) = Catalog::refresh(&data, &recovered).unwrap();
        assert!(!retry);
        assert!(revoked.lookup("editor", "サンプル").is_empty());

        // A replacement directory at the same path cannot inherit the old terms.
        registry.projects.push(approved);
        registry.projects[0].monitoring = true;
        registry.save(&data).unwrap();
        std::fs::rename(&root, dir.path().join("previous")).unwrap();
        std::fs::create_dir(&root).unwrap();
        let (replaced, _) = Catalog::refresh(&data, &recovered).unwrap();
        assert!(replaced.lookup("editor", "サンプル").is_empty());
        registry.projects[0].directory_binding = Some(directory_binding(&root).unwrap());
        registry.save(&data).unwrap();
        let (rebound, retry) = Catalog::refresh(&data, &recovered).unwrap();
        assert!(retry);
        assert!(rebound.lookup("editor", "サンプル").is_empty());
    }
    #[test]
    fn generations_are_scoped_to_approved_applications() {
        let dir = tempfile::tempdir().unwrap();
        Registry {
            revision: 0,
            projects: vec![Project {
                id: "sample".into(),
                approval: 0,
                root: dir.path().into(),
                apps: vec!["editor".into()],
                enabled: true,
                monitoring: false,
                directory_binding: None,
                readings: BTreeMap::new(),
            }],
        }
        .save(dir.path())
        .unwrap();
        let folder = dir.path().join("sample");
        write_json(
            &folder.join("generation-1.json"),
            &Generation {
                generation: 1,
                approval: 0,
                files: BTreeMap::from([(
                    "a.rs".into(),
                    vec![Term {
                        reading: "にゅうりょく".into(),
                        value: "入力API".into(),
                    }],
                )]),
            },
        )
        .unwrap();
        write_json(&folder.join("current.json"), &1u64).unwrap();
        let catalog = Catalog::load(dir.path()).unwrap();
        assert_eq!(catalog.lookup("editor", "ニュウリョク"), ["入力API"]);
        assert!(catalog.lookup("other", "にゅうりょく").is_empty());
        let generation_path = folder.join("generation-1.json");
        let before = std::fs::read(&generation_path).unwrap();
        std::fs::write(&generation_path, "{").unwrap();
        let (retained, retry) = Catalog::refresh(dir.path(), &catalog).unwrap();
        assert!(retry);
        assert_eq!(retained.lookup("editor", "ニュウリョク"), ["入力API"]);
        let mut registry = Registry::load(dir.path()).unwrap();
        registry.projects[0].approval = 1;
        registry.save(dir.path()).unwrap();
        assert!(
            Catalog::refresh(dir.path(), &retained)
                .unwrap()
                .0
                .lookup("editor", "ニュウリョク")
                .is_empty()
        );
        std::fs::write(&generation_path, before).unwrap();
        assert!(
            Catalog::load(dir.path())
                .unwrap()
                .lookup("editor", "ニュウリョク")
                .is_empty()
        );
        assert!(!valid_id("../sample"));
    }
}
