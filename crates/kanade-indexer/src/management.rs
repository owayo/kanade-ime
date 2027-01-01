//! Revision-bound management of existing approvals. New directories must be
//! approved separately; application scopes change only through an explicit edit.
use crate::{Registry, StorageLock, storage_lock, valid_id};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub revision: u64,
    pub id: String,
    pub approval: u64,
    pub operation: Operation,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    SetEnabled { enabled: bool },
    SetApps { apps: Vec<String> },
    SetMonitoring { enabled: bool },
    Revoke,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeQuery {
    pub revision: u64,
    pub id: String,
    pub approval: u64,
}

/// A bounded scope snapshot, without source terms or reading overrides.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppScope {
    pub revision: u64,
    pub id: String,
    pub approval: u64,
    pub root: String,
    pub apps: Vec<String>,
}

/// Maximum UTF-8 length of an app ID that can be sent in an input context.
pub const MAX_APP_BYTES: usize = 256;
// Older approvals must remain visible in the scope editor until corrected or revoked.
pub(crate) const LEGACY_MAX_APP_BYTES: usize = 512;

pub fn valid_apps(apps: &[String]) -> bool {
    valid_apps_with_limit(apps, MAX_APP_BYTES)
}

fn valid_apps_with_limit(apps: &[String], max_bytes: usize) -> bool {
    !apps.is_empty()
        && apps.len() <= 64
        && apps.iter().all(|app| {
            !app.trim().is_empty() && app.len() <= max_bytes && !app.chars().any(char::is_control)
        })
}

pub fn app_scope(registry: &Registry, query: &ScopeQuery) -> Result<AppScope, EditError> {
    if !valid_id(&query.id) {
        return Err(EditError::Invalid);
    }
    if registry.revision != query.revision {
        return Err(EditError::Stale);
    }
    let project = registry
        .projects
        .iter()
        .find(|project| project.id == query.id)
        .ok_or(EditError::NotFound)?;
    if project.approval != query.approval {
        return Err(EditError::Stale);
    }
    if !valid_apps_with_limit(&project.apps, LEGACY_MAX_APP_BYTES) {
        return Err(EditError::Invalid);
    }
    Ok(AppScope {
        revision: registry.revision,
        id: project.id.clone(),
        approval: project.approval,
        root: project.root.to_string_lossy().chars().take(1024).collect(),
        apps: project.apps.clone(),
    })
}

#[derive(Serialize, Deserialize)]
pub struct Outcome {
    pub listing: Listing,
    pub cleanup_complete: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    pub approval: u64,
    pub root: String,
    pub enabled: bool,
    pub apps: usize,
    pub readings: usize,
    #[serde(default)]
    pub monitoring: bool,
    /// Whether a dictionary was ever built. An enabled approval without one
    /// offers nothing until a scan succeeds. Missing if that is not known, as
    /// from an engine that does not tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexed: Option<bool>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Listing {
    pub revision: u64,
    pub projects: Vec<Summary>,
}
impl Listing {
    /// Describes approvals read from `data`, where their dictionaries are.
    pub fn of(data: &Path, registry: &Registry) -> Self {
        Self {
            revision: registry.revision,
            projects: registry
                .projects
                .iter()
                .map(|p| Summary {
                    id: p.id.clone(),
                    approval: p.approval,
                    enabled: p.enabled,
                    root: p.root.to_string_lossy().chars().take(1024).collect(),
                    apps: p.apps.len(),
                    readings: p.readings.len(),
                    monitoring: p.monitoring,
                    indexed: crate::published(data, &p.id),
                })
                .collect(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditState {
    Applied,
    Stale,
    NotFound,
    Busy,
    Invalid,
    Unavailable,
}
#[derive(Serialize, Deserialize)]
pub struct Reply {
    pub result: EditState,
    pub listing: Option<Listing>,
    pub cleanup_complete: bool,
    pub reloaded: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditError {
    Stale,
    NotFound,
    Busy,
    Invalid,
    Unavailable,
}
impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "project edit failed: {self:?}")
    }
}
impl std::error::Error for EditError {}
fn storage_error(error: anyhow::Error) -> EditError {
    if error.is::<crate::RegistryChanged>() {
        EditError::Stale
    } else if error.is::<std::fs::TryLockError>() {
        EditError::Busy
    } else {
        EditError::Unavailable
    }
}
/// Changes an approval, and removes the dictionary of one that is taken back.
pub fn apply(data: &Path, edit: Edit) -> std::result::Result<Outcome, EditError> {
    let Applied { registry, cleanup } = change(data, edit)?;
    Ok(Outcome {
        listing: Listing::of(data, &registry),
        cleanup_complete: cleanup.is_none_or(|cleanup| cleanup.run().is_ok()),
    })
}
/// A change that holds from now on.
pub struct Applied {
    /// The approvals right after it. What is taken back is to end before
    /// anything else is looked at, also for a list of these.
    pub registry: Registry,
    /// What a revocation leaves to be done.
    pub cleanup: Option<Cleanup>,
}
/// The dictionary of an approval that was taken back. To remove it takes a look
/// at every folder that is still approved, and one of them may not answer.
#[must_use = "the dictionary stays until this runs"]
pub struct Cleanup {
    data: PathBuf,
    id: String,
}
impl Cleanup {
    /// Removes it, unless it may hold files of the user.
    pub fn run(self) -> Result<()> {
        cleanup(&self.data, &self.id)
    }
}

/// A failed cleanup never rolls back revocation. The CLI can retry it without
/// touching the registry or requiring another approval.
pub fn remove_project(data: &Path, id: &str) -> Result<()> {
    ensure!(valid_id(id), "invalid project ID");
    let registry = Registry::load(data)?;
    let result = if let Some(project) = registry.projects.iter().find(|p| p.id == id) {
        let edit = Edit {
            revision: registry.revision,
            id: id.into(),
            approval: project.approval,
            operation: Operation::Revoke,
        };
        change(data, edit)?.cleanup.map_or(Ok(()), Cleanup::run)
    } else {
        cleanup(data, id)
    };
    result.with_context(|| {
        format!(
            "project dictionary cleanup incomplete at {}",
            data.join(id).display()
        )
    })
}

/// Changes an approval and leaves the rest to the caller.
pub fn change(data: &Path, edit: Edit) -> std::result::Result<Applied, EditError> {
    if !valid_id(&edit.id) {
        return Err(EditError::Invalid);
    }
    let mut registry = Registry::load(data).map_err(storage_error)?;
    if registry.revision != edit.revision {
        return Err(EditError::Stale);
    }
    let position = registry
        .projects
        .iter()
        .position(|p| p.id == edit.id)
        .ok_or(EditError::NotFound)?;
    if registry.projects[position].approval != edit.approval {
        return Err(EditError::Stale);
    }
    let mut revoked = None;
    match edit.operation {
        Operation::SetEnabled { enabled } => registry.projects[position].enabled = enabled,
        Operation::SetApps { apps } => {
            if !valid_apps(&apps) {
                return Err(EditError::Invalid);
            }
            registry.projects[position].apps = apps;
        }
        Operation::SetMonitoring { enabled } => {
            if enabled {
                if cfg!(windows) || !registry.projects[position].enabled {
                    return Err(EditError::Invalid);
                }
                let root = &registry.projects[position].root;
                let resolved = root.canonicalize().map_err(|_| EditError::Unavailable)?;
                let storage = data.canonicalize().map_err(|_| EditError::Unavailable)?;
                if &resolved != root || root.starts_with(&storage) || storage.starts_with(root) {
                    return Err(EditError::Invalid);
                }
                let binding = crate::directory_binding(root).map_err(|_| EditError::Unavailable)?;
                if registry.projects[position]
                    .directory_binding
                    .as_ref()
                    .is_some_and(|expected| expected != &binding)
                {
                    return Err(EditError::Stale);
                }
                registry.projects[position].directory_binding = Some(binding);
            }
            registry.projects[position].monitoring = enabled;
        }
        Operation::Revoke => {
            revoked = Some(registry.projects.remove(position));
        }
    }
    // Recheck the revision under the writer lock.
    let lock = storage_lock(data, "registry").map_err(storage_error)?;
    if let Some(project) = &revoked {
        // An approval whose source cannot be noted stays. Without it nobody
        // would know of files of the user in a dictionary directory.
        let holder = holder(data, &project.root).map_err(storage_error)?;
        for id in [Some(&edit.id), holder.as_ref()].into_iter().flatten() {
            note_source(data, id, &project.root, &lock).map_err(storage_error)?;
        }
    }
    registry.save_locked(data, &lock).map_err(storage_error)?;
    drop(lock);
    Ok(Applied {
        registry,
        cleanup: revoked.map(|_| Cleanup {
            data: data.to_owned(),
            id: edit.id,
        }),
    })
}

/// Why the dictionary directory of a revoked approval was kept. Without the
/// approval nothing else says which directory was its source, so a retry
/// learns it from here. Only the directory with this binding is meant.
#[derive(Serialize, Deserialize)]
struct Protection {
    binding: String,
    #[serde(flatten)]
    reason: Reason,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
enum Reason {
    /// The source was this directory, or one around or inside it. Nothing
    /// that happens later makes it safe to remove, so no path is kept.
    Overlap,
    /// These sources could not be checked. Their paths are needed to check
    /// them again, and are gone from here as soon as that succeeds.
    Unverified { sources: Vec<PathBuf> },
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Marker {
    Explained(Protection),
    /// The binding alone, as it was written before reasons were kept. It can
    /// stand for an overlap.
    Unexplained(String),
}
impl Marker {
    fn read(path: &Path) -> Result<Option<Self>> {
        if !path.try_exists()? {
            return Ok(None);
        }
        crate::read_json(path).map(Some)
    }
    fn remove(path: &Path) -> Result<()> {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
    fn binding(&self) -> &str {
        match self {
            Self::Explained(protection) => &protection.binding,
            Self::Unexplained(binding) => binding,
        }
    }
}
/// Where an approved source lies in relation to a dictionary directory.
enum Source {
    Elsewhere,
    Overlapping,
    Unverified(Arc<std::io::Error>),
}
/// What a look at each source found: where it is, or why that is not known.
type Located = BTreeMap<PathBuf, Result<PathBuf, Arc<std::io::Error>>>;

/// The dictionary directory of a project ID as it is now. Only the holder of
/// the registry lock can rely on that, and only the holder changes the marker.
struct Folder {
    path: PathBuf,
    resolved: PathBuf,
    binding: String,
    marker: PathBuf,
}
impl Folder {
    fn find(data: &Path, id: &str) -> Result<Option<Self>> {
        let path = data.join(id);
        let marker = data.join(".locks").join(format!("protected-{id}.json"));
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            // A marker has nothing left to protect, and a later directory
            // could come to have the same binding.
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Marker::remove(&marker).map(|()| None);
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(metadata.is_dir(), "expected an ordinary directory");
        let resolved = path.canonicalize()?;
        let binding = crate::directory_binding(&resolved)?;
        Ok(Some(Self {
            path,
            resolved,
            binding,
            marker,
        }))
    }
    /// What keeps the directory from being removed. Sources that were revoked
    /// and not checked since stay named, also if there is none.
    fn protection(&self) -> Result<Reason> {
        Ok(match Marker::read(&self.marker)? {
            Some(marker) if marker.binding() == self.binding => match marker {
                Marker::Explained(Protection { reason, .. }) => reason,
                Marker::Unexplained(_) => Reason::Overlap,
            },
            // Another directory has taken the place of the protected one.
            _ => Reason::Unverified { sources: vec![] },
        })
    }
    fn protect(&self, reason: Reason) -> Result<()> {
        let binding = self.binding.clone();
        crate::write_json(&self.marker, &Protection { binding, reason })
    }
    fn locate(&self, found: &Result<PathBuf, Arc<std::io::Error>>) -> Source {
        match found {
            Ok(root) if root.starts_with(&self.resolved) || self.resolved.starts_with(root) => {
                Source::Overlapping
            }
            Ok(_) => Source::Elsewhere,
            // A source that is not there has no files to protect, and the
            // dictionary directory, which is there, does not lie in it.
            Err(error) if error.kind() == ErrorKind::NotFound => Source::Elsewhere,
            Err(error) => Source::Unverified(error.clone()),
        }
    }
}

/// The directory of a project ID if a cleanup could remove it.
fn removable(data: &Path, id: &str) -> Result<Option<Folder>> {
    match data.join(id).symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => Folder::find(data, id),
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        // There is no dictionary, and no cleanup removes anything else.
        _ => Ok(None),
    }
}

/// The project ID whose dictionary directory `source` is, or lies in. An
/// approval of an earlier version can have been given to such a folder, and the
/// ID need not be its own. The cleanup of the other one finds that out only as
/// long as this approval is there.
///
/// A folder is approved by the path that it resolves to. So this is told from
/// the paths alone, and nobody waits for the folder. A source around the whole
/// storage is not meant: what is in it there, the indexer has made.
fn holder(data: &Path, source: &Path) -> Result<Option<String>> {
    let data = data.canonicalize()?;
    let inside = source.strip_prefix(&data).ok();
    let id = inside.and_then(|path| path.iter().next()?.to_str());
    Ok(id.filter(|id| valid_id(id)).map(str::to_owned))
}

/// Keeps a dictionary directory from being removed before `source` was checked,
/// whose approval is taken back. Once that is gone nothing else says where it
/// was, neither to whoever removes the directory nor after a crash. So this
/// comes first. It does no harm to an approval that stays.
fn note_source(data: &Path, id: &str, source: &Path, _lock: &StorageLock) -> Result<()> {
    let Some(folder) = removable(data, id)? else {
        return Ok(());
    };
    let mut sources = match folder.protection() {
        Ok(Reason::Overlap) => return Ok(()),
        Ok(Reason::Unverified { sources }) => sources,
        // A marker that says nothing keeps every cleanup from going on.
        Err(error) if error.is::<serde_json::Error>() => return Ok(()),
        Err(error) => return Err(error),
    };
    if sources.iter().any(|known| known == source) {
        return Ok(());
    }
    sources.push(source.to_owned());
    folder.protect(Reason::Unverified { sources })
}

fn cleanup(data: &Path, id: &str) -> Result<()> {
    cleanup_with(data, id, &|root| {
        #[cfg(feature = "fault-injection")]
        crate::fault::wait(root);
        root.canonicalize()
    })
}

/// Removes the dictionary directory of an ID that is not approved, unless a
/// source lies in or around it. A look at a source takes as long as its volume
/// does. So nobody waits for that: the lock is held only to see what has to be
/// looked at, and then to act on it if nothing has been added since.
fn cleanup_with(
    data: &Path,
    id: &str,
    resolve: &dyn Fn(&Path) -> std::io::Result<PathBuf>,
) -> Result<()> {
    let mut located = Located::new();
    loop {
        let lock = storage_lock(data, "registry")?;
        let unknown = remove_if_known(data, id, &located, &lock)?;
        drop(lock);
        if unknown.is_empty() {
            return Ok(());
        }
        for source in unknown {
            let found = resolve(&source).map_err(Arc::new);
            located.insert(source, found);
        }
    }
}

/// One attempt. Returns the sources that have to be looked at first, or none
/// once the directory is gone.
fn remove_if_known(
    data: &Path,
    id: &str,
    located: &Located,
    _lock: &StorageLock,
) -> Result<Vec<PathBuf>> {
    let Some(folder) = Folder::find(data, id)? else {
        return Ok(vec![]);
    };
    // A legacy source may itself be the dictionary directory. Preserve this
    // protection across retries.
    let sources = match folder.protection()? {
        Reason::Overlap => bail!("possible overlap with a revoked source directory"),
        Reason::Unverified { sources } => sources,
    };
    let unknown = |sources: &mut dyn Iterator<Item = &PathBuf>| -> Vec<PathBuf> {
        let unknown = sources.filter(|source| !located.contains_key(*source));
        unknown.cloned().collect()
    };
    let first = unknown(&mut sources.iter());
    if !first.is_empty() {
        return Ok(first);
    }
    let mut unverified = vec![];
    let mut failure = None;
    for source in sources {
        match folder.locate(&located[&source]) {
            Source::Elsewhere => {}
            Source::Overlapping => {
                folder.protect(Reason::Overlap)?;
                bail!(OVERLAP);
            }
            Source::Unverified(error) => {
                unverified.push(source);
                failure = Some(error);
            }
        }
    }
    if let Some(error) = failure {
        folder.protect(Reason::Unverified {
            sources: unverified,
        })?;
        return Err(error).context(UNVERIFIED);
    }
    Marker::remove(&folder.marker)?;
    let registry = Registry::load(data)?;
    ensure!(
        !registry.storage_in_use(data, id)?,
        "storage is still in use by an approved project"
    );
    let others = unknown(&mut registry.projects.iter().map(|project| &project.root));
    if !others.is_empty() {
        return Ok(others);
    }
    for project in &registry.projects {
        match folder.locate(&located[&project.root]) {
            Source::Elsewhere => {}
            Source::Overlapping => bail!(OVERLAP),
            Source::Unverified(error) => return Err(error).context(UNVERIFIED),
        }
    }
    let mut generated = Vec::new();
    for entry in std::fs::read_dir(&folder.path)? {
        let entry = entry?;
        ensure!(
            entry.file_type()?.is_file() && generated_filename(&entry.file_name()),
            "unrecognized files in dictionary directory"
        );
        generated.push(entry.path());
    }
    // A file appearing after validation must not be swept up recursively.
    for file in generated {
        std::fs::remove_file(file)?;
    }
    std::fs::remove_dir(folder.path)?;
    Ok(vec![])
}
const OVERLAP: &str = "dictionary overlaps a source directory";
const UNVERIFIED: &str = "cannot verify source directory";

fn generated_filename(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    if name == "current.json" {
        return true;
    }
    if let Some(number) = name
        .strip_prefix("generation-")
        .and_then(|s| s.strip_suffix(".json"))
    {
        return !number.is_empty() && number.bytes().all(|c| c.is_ascii_digit());
    }
    name.strip_suffix(".next")
        .and_then(|s| {
            s.strip_prefix("current.")
                .or_else(|| s.strip_prefix("generation-"))
        })
        .is_some_and(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'-'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Project;
    fn fixture() -> (tempfile::TempDir, Registry) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("source");
        std::fs::create_dir(&root).unwrap();
        let mut registry = Registry::default();
        registry.projects.push(Project {
            id: "sample".into(),
            approval: 7,
            root,
            apps: vec!["com.example.Editor".into()],
            enabled: true,
            monitoring: false,
            directory_binding: None,
            readings: Default::default(),
        });
        registry.save(&temp.path().join("data")).unwrap();
        (temp, registry)
    }
    fn edit(registry: &Registry, operation: Operation) -> Edit {
        Edit {
            revision: registry.revision,
            id: "sample".into(),
            approval: 7,
            operation,
        }
    }
    #[test]
    fn stale_lists_and_replaced_approvals_cannot_change_access() {
        let (temp, registry) = fixture();
        let data = temp.path().join("data");
        let outcome = apply(
            &data,
            edit(&registry, Operation::SetEnabled { enabled: false }),
        )
        .unwrap();
        assert!(!outcome.listing.projects[0].enabled);
        assert_eq!(
            Registry::load(&data).unwrap().projects[0].apps,
            registry.projects[0].apps
        );
        assert!(apply(&data, edit(&registry, Operation::Revoke)).is_err());
        let mut latest = Registry::load(&data).unwrap();
        latest.projects[0].approval = 8;
        latest.save(&data).unwrap();
        let before = std::fs::read(data.join("registry.json")).unwrap();
        assert!(apply(&data, edit(&latest, Operation::Revoke)).is_err());
        assert_eq!(std::fs::read(data.join("registry.json")).unwrap(), before);
    }
    #[test]
    fn revocation_cleans_generations_and_preserves_source_even_when_paths_overlap() {
        let (temp, mut registry) = fixture();
        let data = temp.path().join("data");
        let folder = data.join("sample");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("generation-1.json"), "fixture").unwrap();
        let outcome = apply(&data, edit(&registry, Operation::Revoke)).unwrap();
        assert!(outcome.cleanup_complete && outcome.listing.projects.is_empty());
        assert!(registry.projects[0].root.is_dir());
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("source.rs"), "pub struct Example;").unwrap();
        registry = Registry::load(&data).unwrap();
        registry.projects.push(Project {
            id: "sample".into(),
            approval: 7,
            root: folder.clone(),
            apps: vec!["com.example.Editor".into()],
            enabled: true,
            monitoring: false,
            directory_binding: None,
            readings: Default::default(),
        });
        registry.save(&data).unwrap();
        let outcome = apply(&data, edit(&registry, Operation::Revoke)).unwrap();
        assert!(!outcome.cleanup_complete && outcome.listing.projects.is_empty());
        assert!(folder.join("source.rs").is_file());
        assert!(crate::remove_project(&data, "sample").is_err());
        assert!(folder.join("source.rs").is_file());
        // A second invocation must not forget the overlap even when the
        // source contains nothing but a file named like a generated one.
        std::fs::rename(folder.join("source.rs"), folder.join("current.json")).unwrap();
        assert!(crate::remove_project(&data, "sample").is_err());
        assert!(folder.join("current.json").is_file());
    }
    /// The dictionary directory of the project, with one generation in it.
    fn dictionary(data: &Path) -> PathBuf {
        let folder = data.join("sample");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("generation-1.json"), "fixture").unwrap();
        folder
    }
    fn another(id: &str, approval: u64, root: &Path) -> Project {
        std::fs::create_dir(root).unwrap();
        Project {
            id: id.into(),
            approval,
            root: root.to_owned(),
            apps: vec!["com.example.Editor".into()],
            enabled: true,
            monitoring: false,
            directory_binding: None,
            readings: Default::default(),
        }
    }
    #[test]
    fn revocation_after_the_source_disappeared_removes_the_dictionary() {
        for (moved, blocked) in [(false, false), (true, false), (false, true), (true, true)] {
            let (temp, registry) = fixture();
            let data = temp.path().join("data");
            let folder = dictionary(&data);
            let unknown = folder.join("unrelated");
            if blocked {
                std::fs::write(&unknown, "keep").unwrap();
            }
            let root = &registry.projects[0].root;
            if moved {
                std::fs::rename(root, temp.path().join("moved")).unwrap();
            } else {
                std::fs::remove_dir(root).unwrap();
            }
            let outcome = apply(&data, edit(&registry, Operation::Revoke)).unwrap();
            assert!(outcome.listing.projects.is_empty());
            assert_eq!(outcome.cleanup_complete, !blocked, "moved={moved}");
            if blocked {
                // A cleanup that stopped for another reason ends once that
                // reason is gone, whether or not the source is there.
                assert!(crate::remove_project(&data, "sample").is_err());
                assert!(folder.join("generation-1.json").is_file());
                std::fs::remove_file(&unknown).unwrap();
                crate::remove_project(&data, "sample").unwrap();
            }
            assert!(!folder.exists(), "moved={moved} blocked={blocked}");
            assert!(!data.join(".locks/protected-sample.json").exists());
        }
    }
    #[test]
    fn a_later_approval_of_the_same_id_can_be_revoked_after_an_earlier_source_disappeared() {
        let (temp, registry) = fixture();
        let data = temp.path().join("data");
        dictionary(&data);
        std::fs::remove_dir(&registry.projects[0].root).unwrap();
        // Whatever became of this cleanup, it must not outlive its approval.
        apply(&data, edit(&registry, Operation::Revoke)).unwrap();
        let root = temp.path().join("second");
        let mut registry = Registry::load(&data).unwrap();
        registry.projects.push(another("sample", 8, &root));
        registry.save(&data).unwrap();
        let folder = dictionary(&data);
        crate::remove_project(&data, "sample").unwrap();
        assert!(!folder.exists());
        assert!(root.is_dir());
    }
    #[test]
    fn the_missing_source_of_another_approval_does_not_block_a_cleanup() {
        let (temp, mut registry) = fixture();
        let data = temp.path().join("data");
        let other = temp.path().join("other");
        registry.projects.push(another("other", 9, &other));
        registry.save(&data).unwrap();
        let folder = dictionary(&data);
        std::fs::remove_dir(&other).unwrap();
        let outcome = apply(&data, edit(&registry, Operation::Revoke)).unwrap();
        assert!(outcome.cleanup_complete);
        assert!(!folder.exists());
        assert_eq!(outcome.listing.projects.len(), 1);
    }
    /// A cleanup for which the system answers `resolve` for every source,
    /// after the last approval was taken back.
    fn clean(
        data: &Path,
        removed: Option<&Path>,
        resolve: &dyn Fn(&Path) -> std::io::Result<PathBuf>,
    ) -> Result<(), String> {
        let mut registry = Registry::load(data).unwrap();
        registry.projects.clear();
        registry.save(data).unwrap();
        if let Some(root) = removed {
            let lock = storage_lock(data, "registry").unwrap();
            note_source(data, "sample", root, &lock).unwrap();
        }
        cleanup_with(data, "sample", resolve).map_err(|e| e.to_string())
    }
    fn denied(_: &Path) -> std::io::Result<PathBuf> {
        Err(ErrorKind::PermissionDenied.into())
    }
    #[test]
    fn a_source_that_could_not_be_checked_is_checked_again_by_a_retry() {
        let (temp, _) = fixture();
        let data = temp.path().join("data");
        let marker = data.join(".locks/protected-sample.json");
        let marked = || std::fs::read_to_string(&marker).unwrap();
        let folder = dictionary(&data);
        let (first, second) = (temp.path().join("first"), temp.path().join("second"));
        // Two approvals of one ID were revoked, and neither source could be
        // checked. A retry, which is told of no source, has to check both.
        for root in [Some(&*first), Some(&*second), None] {
            assert_eq!(clean(&data, root, &denied), Err(UNVERIFIED.to_owned()));
            assert!(marked().contains(r#""reason":"unverified""#));
            assert!(folder.join("generation-1.json").is_file());
        }
        // Only what is still unknown is kept.
        let result = clean(&data, None, &|root| {
            if root == first {
                Err(ErrorKind::NotFound.into())
            } else {
                denied(root)
            }
        });
        assert_eq!(result, Err(UNVERIFIED.to_owned()));
        assert!(!marked().contains("first") && marked().contains("second"));
        clean(&data, None, &|root| {
            assert_eq!(root, second);
            Ok(root.to_owned())
        })
        .unwrap();
        assert!(!folder.exists() && !marker.exists());
    }
    #[test]
    fn a_source_that_proves_to_overlap_later_is_protected_for_good() {
        let (temp, _) = fixture();
        let data = temp.path().join("data");
        let marker = data.join(".locks/protected-sample.json");
        let folder = dictionary(&data);
        let root = temp.path().join("first");
        assert!(clean(&data, Some(&root), &denied).is_err());
        let own = folder.canonicalize().unwrap();
        let result = clean(&data, None, &|_| Ok(own.join("inside")));
        assert_eq!(result, Err(OVERLAP.to_owned()));
        // The path is no longer needed.
        let text = std::fs::read_to_string(&marker).unwrap();
        assert!(text.contains(r#""reason":"overlap""#) && !text.contains("first"));
        // Nothing takes it back: not a later look at the same source, nor
        // another revocation that could not check its own.
        let elsewhere = |root: &Path| Ok(root.to_owned());
        for resolve in [&elsewhere as &dyn Fn(&Path) -> _, &denied] {
            for removed in [None, Some(&*root)] {
                assert!(clean(&data, removed, resolve).is_err());
                assert_eq!(std::fs::read_to_string(&marker).unwrap(), text);
                assert!(folder.join("generation-1.json").is_file());
            }
        }
    }
    #[test]
    fn a_revoked_source_is_known_to_whoever_removes_the_dictionary_next() {
        let (temp, registry) = fixture();
        let data = temp.path().join("data");
        let folder = dictionary(&data);
        let root = registry.projects[0].root.clone();
        let marker = data.join(".locks/protected-sample.json");
        let mut stale = edit(&registry, Operation::Revoke);
        stale.revision += 1;
        assert!(change(&data, stale).is_err());
        assert!(!marker.exists());
        let applied = change(&data, edit(&registry, Operation::Revoke)).unwrap();
        // The change holds, nothing was looked at yet, and the lock is free.
        assert!(applied.registry.projects.is_empty());
        assert!(Registry::load(&data).unwrap().projects.is_empty());
        assert!(folder.is_dir());
        drop(storage_lock(&data, "registry").unwrap());
        // Whoever comes now, or after a crash at this point, has the same
        // source to check.
        let asked = std::cell::RefCell::new(vec![]);
        let result = cleanup_with(&data, "sample", &|source| {
            asked.borrow_mut().push(source.to_owned());
            Ok(folder.canonicalize().unwrap())
        });
        assert_eq!(result.unwrap_err().to_string(), OVERLAP);
        assert_eq!(*asked.borrow(), [root]);
        // What the other one has found out holds for this one as well.
        assert!(applied.cleanup.unwrap().run().is_err());
        assert!(folder.join("generation-1.json").is_file());
    }
    #[test]
    fn a_source_is_noted_before_the_approval_is_gone() {
        let (temp, registry) = fixture();
        let data = temp.path().join("data");
        let folder = dictionary(&data);
        let marker = data.join(".locks/protected-sample.json");
        // The approval cannot be taken out of the file: the process might as
        // well have ended here.
        let file = data.join("registry.json");
        let saved = std::fs::read(&file).unwrap();
        let mut permissions = std::fs::metadata(&data).unwrap().permissions();
        let writable = permissions.clone();
        permissions.set_readonly(true);
        if cfg!(windows) {
            std::fs::set_permissions(&file, permissions).unwrap();
        } else {
            std::fs::set_permissions(&data, permissions).unwrap();
        }
        let refused = change(&data, edit(&registry, Operation::Revoke)).is_err();
        std::fs::set_permissions(if cfg!(windows) { &file } else { &data }, writable).unwrap();
        if refused {
            assert_eq!(std::fs::read(&file).unwrap(), saved);
            assert!(std::fs::read_to_string(&marker).unwrap().contains("source"));
            let outcome = apply(&data, edit(&registry, Operation::Revoke)).unwrap();
            assert!(outcome.cleanup_complete);
        }
        assert!(!folder.exists() || !refused);
    }
    #[test]
    fn an_approval_stays_if_its_source_cannot_be_noted() {
        let (temp, mut registry) = fixture();
        let data = temp.path().join("data");
        let folder = dictionary(&data);
        // As a legacy approval can be: the files are the user's.
        registry.projects[0].root = folder.canonicalize().unwrap();
        registry.save(&data).unwrap();
        // Nothing can take the place of a directory that is not empty.
        let marker = data.join(".locks/protected-sample.json");
        std::fs::create_dir(&marker).unwrap();
        std::fs::write(marker.join("other"), "").unwrap();
        let revoke = || apply(&data, edit(&registry, Operation::Revoke));
        assert!(matches!(revoke(), Err(EditError::Unavailable)));
        assert_eq!(Registry::load(&data).unwrap().projects.len(), 1);
        assert!(crate::remove_project(&data, "sample").is_err());
        assert!(folder.join("generation-1.json").is_file());
        std::fs::remove_dir_all(&marker).unwrap();
        assert!(!revoke().unwrap().cleanup_complete);
        assert!(crate::remove_project(&data, "sample").is_err());
        assert!(folder.join("generation-1.json").is_file());

        // Where no cleanup removes anything there is nothing to note.
        for not_a_directory in [false, true] {
            let (temp, registry) = fixture();
            let data = temp.path().join("data");
            let folder = dictionary(&data);
            if not_a_directory {
                std::fs::remove_dir_all(&folder).unwrap();
                std::fs::write(&folder, "").unwrap();
            } else {
                std::fs::write(data.join(".locks/protected-sample.json"), "{").unwrap();
            }
            let outcome = apply(&data, edit(&registry, Operation::Revoke)).unwrap();
            assert!(outcome.listing.projects.is_empty() && !outcome.cleanup_complete);
            assert!(crate::remove_project(&data, "sample").is_err());
            assert!(folder.exists());
        }
    }
    /// As a legacy approval can be: its folder is, or lies in, the dictionary
    /// directory of another one. The files there are the user's.
    #[test]
    fn files_of_another_approval_stay_whichever_of_the_two_is_taken_back_first() {
        #[derive(Debug, PartialEq)]
        enum Order {
            OtherFirst,
            DuringTheCleanup,
            AfterTheCleanup,
        }
        for inside in [false, true] {
            for order in [
                Order::OtherFirst,
                Order::DuringTheCleanup,
                Order::AfterTheCleanup,
            ] {
                let (temp, mut registry) = fixture();
                let data = temp.path().join("data");
                let folder = dictionary(&data);
                let mut root = folder.canonicalize().unwrap();
                if inside {
                    root.push("source");
                    std::fs::create_dir(&root).unwrap();
                }
                registry
                    .projects
                    .push(another("other", 9, &temp.path().join("other")));
                registry.projects[1].root.clone_from(&root);
                registry.save(&data).unwrap();
                let revoke = |id: &str| {
                    let registry = Registry::load(&data).unwrap();
                    let project = registry.projects.iter().find(|p| p.id == id).unwrap();
                    let edit = Edit {
                        revision: registry.revision,
                        id: id.into(),
                        approval: project.approval,
                        operation: Operation::Revoke,
                    };
                    change(&data, edit).unwrap()
                };
                if order == Order::OtherFirst {
                    revoke("other").cleanup.unwrap().run().unwrap();
                }
                let applied = revoke("sample");
                let result = match order {
                    // While its own source is looked at, which comes first.
                    Order::DuringTheCleanup => cleanup_with(&data, "sample", &|source| {
                        if source != root {
                            revoke("other").cleanup.unwrap().run().unwrap();
                        }
                        Ok(source.to_owned())
                    }),
                    _ => applied.cleanup.unwrap().run(),
                };
                assert!(result.is_err(), "{order:?}");
                if order == Order::AfterTheCleanup {
                    revoke("other").cleanup.unwrap().run().unwrap();
                }
                assert!(crate::remove_project(&data, "sample").is_err(), "{order:?}");
                assert!(folder.join("generation-1.json").is_file(), "{order:?}");
            }
        }
    }
    #[test]
    fn a_source_that_was_moved_out_of_a_dictionary_directory_does_not_keep_it() {
        let (temp, mut registry) = fixture();
        let data = temp.path().join("data");
        let folder = dictionary(&data);
        let root = folder.canonicalize().unwrap().join("source");
        std::fs::create_dir(&root).unwrap();
        let mut other = registry.projects[0].clone();
        other.id = "other".into();
        other.root.clone_from(&root);
        registry.projects.push(other);
        registry.save(&data).unwrap();
        std::fs::rename(&root, temp.path().join("moved")).unwrap();
        crate::remove_project(&data, "other").unwrap();
        assert!(folder.is_dir());
        crate::remove_project(&data, "sample").unwrap();
        assert!(!folder.exists());
        assert!(!data.join(".locks/protected-sample.json").exists());
    }
    #[test]
    fn a_directory_that_is_approved_again_during_a_cleanup_is_left_alone() {
        let (temp, mut registry) = fixture();
        let data = temp.path().join("data");
        let folder = dictionary(&data);
        let other = temp.path().join("other");
        registry.projects.push(another("other", 9, &other));
        registry.save(&data).unwrap();
        registry.projects.remove(0);
        registry.save(&data).unwrap();
        // While the remaining folder is looked at, the ID gets a new source
        // and a new dictionary in the same place.
        let second = temp.path().join("second");
        let result = cleanup_with(&data, "sample", &|root| {
            assert_eq!(root, other);
            let mut registry = Registry::load(&data).unwrap();
            registry.projects.push(another("sample", 10, &second));
            registry.save(&data).unwrap();
            dictionary(&data);
            Ok(root.to_owned())
        });
        assert!(result.unwrap_err().to_string().contains("still in use"));
        assert!(folder.join("generation-1.json").is_file());
        // A folder that is approved during one look is looked at as well.
        crate::remove_project(&data, "sample").unwrap();
        dictionary(&data);
        let asked = std::cell::RefCell::new(vec![]);
        let third = temp.path().join("third");
        cleanup_with(&data, "sample", &|root| {
            asked.borrow_mut().push(root.to_owned());
            if root == other {
                let mut registry = Registry::load(&data).unwrap();
                registry.projects.push(another("third", 11, &third));
                registry.save(&data).unwrap();
            }
            Ok(root.to_owned())
        })
        .unwrap();
        assert_eq!(*asked.borrow(), [other, third]);
        assert!(!folder.exists());
    }
    #[test]
    fn a_marker_without_a_reason_ends_only_with_its_directory() {
        let (temp, registry) = fixture();
        let data = temp.path().join("data");
        let marker = data.join(".locks/protected-sample.json");
        let folder = dictionary(&data);
        let binding = crate::directory_binding(&folder.canonicalize().unwrap()).unwrap();
        crate::write_json(&marker, &binding).unwrap();
        // Nothing tells it from the marker of an overlap, even though the
        // source is known to be elsewhere, and then to be gone.
        let outcome = apply(&data, edit(&registry, Operation::Revoke)).unwrap();
        assert!(!outcome.cleanup_complete);
        std::fs::remove_dir(&registry.projects[0].root).unwrap();
        assert!(crate::remove_project(&data, "sample").is_err());
        assert!(folder.join("generation-1.json").is_file() && marker.is_file());
        // What the guide tells to do: look into the directory, remove it by
        // hand and run the command again.
        std::fs::remove_dir_all(&folder).unwrap();
        crate::remove_project(&data, "sample").unwrap();
        assert!(!marker.exists());
        // It never applied to another directory in the same place.
        let folder = dictionary(&data);
        crate::write_json(&marker, &format!("{binding}0")).unwrap();
        crate::remove_project(&data, "sample").unwrap();
        assert!(!folder.exists() && !marker.exists());
    }
    #[test]
    fn invalid_actions_and_ids_leave_the_registry_unchanged() {
        let (temp, registry) = fixture();
        let data = temp.path().join("data");
        let mut bad = edit(&registry, Operation::Revoke);
        bad.id = "../source".into();
        assert!(apply(&data, bad).is_err());
        assert!(
            serde_json::from_str::<Operation>(
                r#"{"kind":"set_enabled","enabled":true,"root":"other"}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<Operation>(r#"{"kind":"approve"}"#).is_err());
        assert!(Registry::load(&data).unwrap() == registry);
    }
    #[test]
    fn scope_replacement_is_revision_bound_and_preserves_other_approval_data() {
        let (temp, mut registry) = fixture();
        let data = temp.path().join("data");
        registry.projects[0]
            .readings
            .insert("CacheRequest".into(), "キャッシュ".into());
        registry.save(&data).unwrap();
        let query = ScopeQuery {
            revision: registry.revision,
            id: "sample".into(),
            approval: 7,
        };
        let scope = app_scope(&registry, &query).unwrap();
        assert_eq!(scope.apps, ["com.example.Editor"]);
        let apps = vec!["com.example.Terminal".into(), "com.example.Other".into()];
        let proposal = edit(&registry, Operation::SetApps { apps: apps.clone() });
        apply(&data, proposal.clone()).unwrap();
        let changed = Registry::load(&data).unwrap();
        assert_eq!(changed.projects[0].apps, apps);
        let mut expected = registry.projects[0].clone();
        expected.apps = apps;
        assert_eq!(changed.projects[0], expected);
        assert!(matches!(apply(&data, proposal), Err(EditError::Stale)));
        assert!(matches!(app_scope(&changed, &query), Err(EditError::Stale)));
        let before = std::fs::read(data.join("registry.json")).unwrap();
        for apps in [
            vec![],
            vec![" ".into()],
            vec!["bad\nID".into()],
            vec!["a".repeat(513)],
            vec!["a".into(); 65],
        ] {
            assert!(matches!(
                apply(&data, edit(&changed, Operation::SetApps { apps })),
                Err(EditError::Invalid)
            ));
        }
        let mut wrong = edit(
            &changed,
            Operation::SetApps {
                apps: vec!["com.example.Editor".into()],
            },
        );
        wrong.approval += 1;
        assert!(matches!(apply(&data, wrong), Err(EditError::Stale)));
        assert_eq!(std::fs::read(data.join("registry.json")).unwrap(), before);
    }
    #[test]
    fn legacy_application_ids_can_be_read_replaced_or_revoked_but_not_registered() {
        let (temp, mut registry) = fixture();
        let data = temp.path().join("data");
        registry.projects[0].apps = vec!["a".repeat(512)];
        assert!(registry.save(&data).is_err());
        let mut new = registry.clone();
        new.revision = 0;
        assert!(new.save(&temp.path().join("new")).is_err());
        // Simulate an approval written before the input limit was enforced.
        crate::write_json(&data.join("registry.json"), &registry).unwrap();
        let mut stored = Registry::load(&data).unwrap();
        stored.projects[0].enabled = false;
        stored.save(&data).unwrap();
        let query = ScopeQuery {
            revision: stored.revision,
            id: "sample".into(),
            approval: 7,
        };
        assert_eq!(
            app_scope(&stored, &query).unwrap().apps,
            registry.projects[0].apps
        );
        let replacement = |app: &str| Operation::SetApps {
            apps: vec![app.into()],
        };
        assert!(matches!(
            apply(&data, edit(&stored, replacement(&"a".repeat(257)))),
            Err(EditError::Invalid)
        ));
        apply(&data, edit(&stored, replacement("com.example.Editor"))).unwrap();
        assert_eq!(
            Registry::load(&data).unwrap().projects[0].apps,
            ["com.example.Editor"]
        );
        crate::write_json(&data.join("registry.json"), &registry).unwrap();
        apply(&data, edit(&registry, Operation::Revoke)).unwrap();
        assert!(Registry::load(&data).unwrap().projects.is_empty());
    }
    #[test]
    fn scope_details_are_bounded_and_exclude_reading_overrides() {
        let (_temp, mut registry) = fixture();
        registry.projects[0].apps = vec!["a".repeat(512); 64];
        registry.projects[0]
            .readings
            .insert("PrivateIdentifier".into(), "サンプル".into());
        let query = ScopeQuery {
            revision: registry.revision,
            id: "sample".into(),
            approval: 7,
        };
        let bytes = serde_json::to_vec(&app_scope(&registry, &query).unwrap()).unwrap();
        assert!(bytes.len() < 40 * 1024);
        assert!(!bytes.windows(17).any(|s| s == b"PrivateIdentifier"));
        let mut wrong = query;
        wrong.approval += 1;
        assert!(matches!(
            app_scope(&registry, &wrong),
            Err(EditError::Stale)
        ));
        assert!(
            serde_json::from_str::<ScopeQuery>(
                r#"{"revision":1,"id":"sample","approval":7,"root":"other"}"#
            )
            .is_err()
        );
    }
    #[test]
    fn a_list_tells_which_approvals_have_a_dictionary_to_old_programs_too() {
        /// A summary as programs knew it before `indexed`.
        #[derive(Deserialize)]
        struct Known {
            id: String,
            enabled: bool,
        }
        let (temp, mut registry) = fixture();
        let data = temp.path().join("data");
        let root = temp.path().join("other");
        registry.projects.push(another("pending", 9, &root));
        std::fs::write(dictionary(&data).join("current.json"), "1").unwrap();
        let listing = Listing::of(&data, &registry);
        let indexed: Vec<_> = listing.projects.iter().map(|p| p.indexed).collect();
        assert_eq!(indexed, [Some(true), Some(false)]);
        let sent = serde_json::to_value(&listing).unwrap();
        for (shown, project) in registry.projects.iter().enumerate() {
            let known = sent["projects"][shown].clone();
            let known: Known = serde_json::from_value(known).unwrap();
            assert_eq!(known.id, project.id);
            assert_eq!(known.enabled, project.enabled);
        }
        // An engine from before it says nothing, which is not "none yet".
        let mut old = sent;
        for project in old["projects"].as_array_mut().unwrap() {
            project.as_object_mut().unwrap().remove("indexed");
        }
        let read: Listing = serde_json::from_value(old.clone()).unwrap();
        assert!(read.projects.iter().all(|p| p.indexed.is_none()));
        assert_eq!(serde_json::to_value(read).unwrap(), old);
    }
    #[test]
    fn management_metadata_is_bounded_independently_of_reading_overrides() {
        let (temp, mut registry) = fixture();
        for i in 0..10000 {
            registry.projects[0]
                .readings
                .insert(format!("Identifier{i}"), "サンプル".into());
        }
        registry.projects[0].apps = vec!["a".repeat(512); 64];
        let mut listing = Listing::of(&temp.path().join("data"), &registry);
        assert_eq!(listing.projects[0].readings, 10000);
        assert_eq!(listing.projects[0].apps, 64);
        listing.projects = vec![listing.projects[0].clone(); 32];
        let encoded = serde_json::to_vec(&listing).unwrap();
        assert!(encoded.len() < 256 * 1024);
        assert!(!encoded.windows(10).any(|s| s == b"Identifier"));
    }
}
