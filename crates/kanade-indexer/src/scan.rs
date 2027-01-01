use super::*;
use crate::failure::{Failure, FailureKind};
use std::{
    collections::HashSet,
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

const MAX_IDENTIFIERS: usize = 10_000;
const MAX_ANSWER: u64 = 8 * 1024 * 1024;
/// How long one exchange with the analyzer may take.
const ANALYSIS_LIMIT: Duration = Duration::from_secs(35);
/// A configuration that sets nothing, on every system.
const NO_CONFIGURATION: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

// The catalogue can still read legacy generations. Reusing one for a partial
// scan additionally requires proof that every file used the same overrides.
#[derive(Serialize, Deserialize)]
struct IndexedGeneration {
    #[serde(flatten)]
    snapshot: Generation,
    readings_digest: [u8; 32],
}

fn matching_generation(
    folder: &Path,
    number: u64,
    approval: u64,
    digest: [u8; 32],
) -> Option<Generation> {
    if number == 0 {
        return None;
    }
    let stored: IndexedGeneration =
        read_json(&folder.join(format!("generation-{number}.json"))).ok()?;
    (stored.snapshot.generation == number
        && stored.snapshot.approval == approval
        && stored.readings_digest == digest)
        .then_some(stored.snapshot)
}

fn readings_digest(project: &Project) -> Result<[u8; 32]> {
    // BTreeMap serializes the overrides in identifier order.
    Ok(Sha256::digest(serde_json::to_vec(&project.readings)?).into())
}

fn rpc(
    binary: &Path,
    request: serde_json::Value,
    control: Option<&crate::workflow::Control>,
) -> Result<serde_json::Value> {
    rpc_within(ANALYSIS_LIMIT, binary, request, control)
}
fn rpc_within(
    limit: Duration,
    binary: &Path,
    request: serde_json::Value,
    control: Option<&crate::workflow::Control>,
) -> Result<serde_json::Value> {
    ensure!(
        !control.is_some_and(crate::workflow::Control::cancelled),
        "index cancelled"
    );
    let deadline = Instant::now() + limit;
    let mut command = Command::new(binary);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Runs only in the child, leaving engine priority unchanged.
        unsafe {
            command.pre_exec(|| {
                crate::lifetime::limit_processor_time(crate::lifetime::PROCESSOR_SECONDS);
                if libc::setpriority(libc::PRIO_PROCESS, 0, 10) == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW. The engine has no console to share, and a console
        // window opened for a helper could be closed, which would end it.
        command.creation_flags(0x0800_0000);
    }
    // Never inherit a developer's debug logging configuration. With nothing
    // set the analyzer keeps no log, and no file of ours is left behind by a
    // process that is ended.
    let mut child = command
        .args(["--config", NO_CONFIGURATION, "session"])
        .env("RAYON_NUM_THREADS", "2")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context(Failure::from(FailureKind::AnalyzerUnavailable))?;
    #[cfg(all(test, unix))]
    tests::RPC_COUNT.set(tests::RPC_COUNT.get() + 1);
    // Before the analyzer is sent anything to work on.
    #[cfg(windows)]
    let job = crate::lifetime::Job::around(&child);
    let mut stdin = child.stdin.take().context("missing analysis input")?;
    let stdout = child.stdout.take().context("missing analysis output")?;
    let (tx, rx) = mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        let mut bytes = vec![];
        let result = (|| -> std::io::Result<()> {
            // A full pipe must not hide cancellation or the exchange deadline.
            writeln!(stdin, "{request}")?;
            drop(stdin);
            stdout.take(MAX_ANSWER + 1).read_to_end(&mut bytes)?;
            Ok(())
        })();
        let _ = tx.send((result, bytes));
    });
    let response = loop {
        if control.is_some_and(crate::workflow::Control::cancelled) || Instant::now() >= deadline {
            break Err(mpsc::RecvTimeoutError::Timeout);
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            result => break result,
        }
    };
    if response.is_err() {
        let _ = child.kill();
    }
    while child.try_wait()?.is_none() {
        if control.is_some_and(crate::workflow::Control::cancelled) || Instant::now() >= deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = child.wait()?;
    // Ends what the analyzer itself may have started. The reader waits for
    // everybody who holds the other end of its pipe.
    #[cfg(windows)]
    drop(job);
    let _ = reader.join();
    let (result, bytes) = response.context(Failure::from(FailureKind::AnalysisTimedOut))?;
    // An answer lists what it found, so it is the project that is too large.
    // The analyzer then fails as well, since nobody reads the rest.
    ensure!(
        bytes.len() as u64 <= MAX_ANSWER,
        Failure::from(FailureKind::AnalysisLimitExceeded)
    );
    result.context(Failure::from(FailureKind::AnalyzerFailed))?;
    ensure!(status.success(), Failure::from(FailureKind::AnalyzerFailed));
    let response: serde_json::Value =
        serde_json::from_slice(&bytes).context(Failure::from(FailureKind::AnalyzerFailed))?;
    if let Some(error) = response.get("error") {
        return Err(Failure::refused(error).into());
    }
    Ok(response.get("data").cloned().unwrap_or(response))
}
pub(crate) enum Update {
    Full,
    Manual(Vec<String>),
    Monitored { generation: u64, paths: Vec<String> },
}

impl Update {
    fn sources(self, root: &Path, base: Option<&Generation>) -> Option<Vec<String>> {
        let base = base?;
        match self {
            Self::Full => None,
            Self::Manual(paths) => Some(paths),
            // The analyzer's explicit path mode doesn't apply every full-scan
            // exclusion. Only reuse files admitted by this observer's own scan.
            Self::Monitored { generation, paths } => (generation == base.generation
                && !paths.is_empty()
                && paths.iter().all(|path| {
                    base.files.contains_key(path) && regular_file(root, Path::new(path))
                }))
            .then_some(paths),
        }
    }
}

fn regular_file(root: &Path, relative: &Path) -> bool {
    let mut path = root.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(std::path::Component::Normal(name)) = parts.next() {
        path.push(name);
        let Ok(meta) = path.symlink_metadata() else {
            return false;
        };
        if parts.peek().is_none() {
            // An in-place write also changes every other name of a hard link.
            #[cfg(unix)]
            if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
                return false;
            }
            return meta.is_file();
        }
        if !meta.is_dir() {
            return false;
        }
    }
    false
}

pub(crate) struct PublishedIndex {
    pub terms: usize,
    pub generation: u64,
    pub cleanup_complete: bool,
}

impl PublishedIndex {
    pub(crate) fn report_terms(self) -> usize {
        if !self.cleanup_complete {
            let _ = writeln!(
                std::io::stderr(),
                "warning: index published, but old generation cleanup was incomplete"
            );
        }
        self.terms
    }
}

pub fn index(data: &Path, id: &str, binary: &Path, changed: Option<Vec<String>>) -> Result<usize> {
    let update = changed.map_or(Update::Full, Update::Manual);
    index_inner(data, id, binary, update, None, None).map(PublishedIndex::report_terms)
}
pub(crate) fn index_bound(
    data: &Path,
    project: &Project,
    binary: &Path,
    control: Option<&crate::workflow::Control>,
    update: Update,
) -> Result<PublishedIndex> {
    index_inner(data, &project.id, binary, update, Some(project), control)
}
fn index_inner(
    data: &Path,
    id: &str,
    binary: &Path,
    update: Update,
    expected: Option<&Project>,
    control: Option<&crate::workflow::Control>,
) -> Result<PublishedIndex> {
    ensure!(valid_id(id), "invalid project ID");
    let _index_lock = storage_lock(data, &format!("index-{id}"))?;
    let registry = Registry::load(data)?;
    registry.ensure_exclusive_storage(data, id)?;
    let project = registry
        .projects
        .iter()
        .find(|p| p.id == id && p.enabled)
        .context("project has not been approved")?;
    ensure!(
        expected.is_none_or(|expected| expected == project),
        "project approval changed"
    );
    let root = &project.root;
    let identity = RootIdentity::approved(root, project.directory_binding.as_deref())?;
    let folder = data.join(id);
    let previous = read_json::<u64>(&folder.join("current.json")).unwrap_or(0);
    let readings_digest = readings_digest(project)?;
    let base = if matches!(update, Update::Full) {
        None
    } else {
        matching_generation(&folder, previous, project.approval, readings_digest)
    };
    let monitored = matches!(update, Update::Monitored { .. });
    let changed = update.sources(root, base.as_ref());
    let report = rpc(
        binary,
        serde_json::json!({"command":"scan_symbols", "dir":root, "source_files":changed}),
        control,
    )?;
    ensure!(
        report["complete"] == true,
        Failure::incomplete(&report["diagnostics"])
    );
    let mut generation = if changed.is_some() {
        base.context("missing incremental base")?
    } else {
        Generation::default()
    };
    if let Some(changed) = &changed {
        for path in changed {
            generation.files.remove(&path.replace('\\', "/"));
        }
    }
    for removed in report["removed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
    {
        generation.files.remove(removed);
    }
    let files = report["files"]
        .as_array()
        .context("invalid analysis report")?;
    #[cfg(all(test, unix))]
    tests::FILE_COUNT.set(files.len());
    if monitored && let Some(paths) = &changed {
        ensure!(
            files.len() == paths.len()
                && paths.iter().all(|path| files
                    .iter()
                    .any(|file| file["path"].as_str() == Some(path.as_str())))
                && report["removed"].as_array().is_none_or(Vec::is_empty),
            "monitored analysis did not cover the requested files"
        );
    }
    let names: Vec<_> = files
        .iter()
        .flat_map(|f| f["symbols"].as_array().into_iter().flatten())
        .filter_map(|s| s["name"].as_str())
        .take(MAX_IDENTIFIERS + 1)
        .map(str::to_owned)
        .collect();
    ensure!(
        names.len() <= MAX_IDENTIFIERS,
        Failure::from(FailureKind::TooManyIdentifiers)
    );
    let parts = rpc(
        binary,
        serde_json::json!({"command":"split_identifier", "names":names}),
        control,
    )?;
    let parts = parts["parts"]
        .as_array()
        .context("identifier splitting is unavailable")?;
    ensure!(
        parts.len() == names.len(),
        "identifier result length mismatch"
    );
    let mut readings = BTreeMap::new();
    for (name, parts) in names.iter().zip(parts) {
        let reading = identifier_reading(name, parts, &project.readings);
        if let Some(reading) = reading {
            readings.insert(name.as_str(), reading);
        }
    }
    for file in files {
        let path = file["path"].as_str().context("analysis path missing")?;
        let symbols = file["symbols"].as_array().into_iter().flatten();
        let terms = file_terms(symbols.filter_map(|symbol| {
            let name = symbol["name"].as_str()?;
            Some((readings.get(name)?.as_str(), name))
        }));
        generation.files.insert(path.to_owned(), terms);
    }
    let indexed = IndexedGeneration {
        snapshot: generation,
        readings_digest,
    };
    publish_controlled(data, project, &identity, previous, indexed, control)
}

fn file_terms<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<Term> {
    // Borrow the keys for this file only. Iteration order determines the output.
    let mut seen = HashSet::new();
    pairs
        .filter(|pair| seen.insert(*pair))
        .map(|(reading, value)| Term {
            reading: reading.to_owned(),
            value: value.to_owned(),
        })
        .filter(valid_term)
        .collect()
}

#[cfg(test)]
fn publish(
    data: &Path,
    project: &Project,
    identity: &RootIdentity,
    previous: u64,
    generation: Generation,
) -> Result<usize> {
    let indexed = IndexedGeneration {
        snapshot: generation,
        readings_digest: readings_digest(project)?,
    };
    publish_controlled(data, project, identity, previous, indexed, None).map(|p| p.terms)
}
fn publish_controlled(
    data: &Path,
    project: &Project,
    identity: &RootIdentity,
    previous: u64,
    mut indexed: IndexedGeneration,
    control: Option<&crate::workflow::Control>,
) -> Result<PublishedIndex> {
    let count = indexed.snapshot.files.values().map(Vec::len).sum();
    ensure!(
        count <= MAX_IDENTIFIERS,
        Failure::from(FailureKind::TooManyIdentifiers)
    );
    // Recheck the stored generation after analysis, even for incremental scans.
    // The per-project lock is held. Keep the read outside the shared registry lock.
    let folder = data.join(&project.id);
    let unchanged =
        matching_generation(&folder, previous, project.approval, indexed.readings_digest)
            .is_some_and(|stored| stored.files == indexed.snapshot.files);
    // A look at the folder takes as long as its volume does. Everybody who
    // changes an approval would wait for it with the shared lock, which does
    // not keep the folder in its place either.
    const CHANGED: &str = "project approval changed during analysis; generation not published";
    ensure!(identity.matches(&project.root), CHANGED);
    let _registry_lock = storage_lock(data, "registry")?;
    let approved = Registry::load(data)?;
    approved.ensure_exclusive_storage(data, &project.id)?;
    ensure!(approved.projects.iter().any(|p| p == project), CHANGED);
    if let Some(control) = control {
        control.publish()?;
    }
    let number = if unchanged {
        previous
    } else {
        let number = previous.checked_add(1).context("generation exhausted")?;
        indexed.snapshot.generation = number;
        indexed.snapshot.approval = project.approval;
        write_json(&folder.join(format!("generation-{number}.json")), &indexed)?;
        number
    };
    // Engine jobs reload explicitly. Standalone scans wake native watchers even
    // on reuse, so a temporarily unavailable project can return to the catalogue.
    if !unchanged || (cfg!(not(windows)) && control.is_none()) {
        write_json(&folder.join("current.json"), &number)?;
    }
    // Once the pointer is durable, cleanup cannot undo publication.
    Ok(PublishedIndex {
        terms: count,
        generation: number,
        cleanup_complete: prune_generations(&folder, previous),
    })
}
fn prune_generations(folder: &Path, previous: u64) -> bool {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return false;
    };
    let mut complete = true;
    for entry in entries {
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        let name = entry.file_name();
        let old = name
            .to_str()
            .and_then(|s| s.strip_prefix("generation-"))
            .and_then(|s| s.strip_suffix(".json"))
            .and_then(|s| s.parse::<u64>().ok());
        if old.is_some_and(|old| old < previous) {
            complete &= std::fs::remove_file(entry.path()).is_ok();
        }
    }
    complete
}
fn identifier_reading(
    name: &str,
    parts: &serde_json::Value,
    overrides: &BTreeMap<String, String>,
) -> Option<String> {
    overrides
        .get(name)
        .cloned()
        .or_else(|| crate::readings::lookup(name).map(str::to_owned))
        .or_else(|| {
            let pieces: Option<Vec<_>> = parts
                .as_array()?
                .iter()
                .map(|part| pronounce(part.as_str()?))
                .collect();
            pieces.filter(|p| !p.is_empty()).map(|p| p.concat())
        })
}

fn pronounce(word: &str) -> Option<String> {
    if let Some(reading) = crate::readings::lookup(word) {
        return Some(reading.into());
    }
    if word
        .chars()
        .all(|c| matches!(c,'ぁ'..='ゖ'|'ァ'..='ヺ'|'ー'))
    {
        return Some(word.into());
    }
    const LETTERS: [&str; 26] = [
        "エー",
        "ビー",
        "シー",
        "ディー",
        "イー",
        "エフ",
        "ジー",
        "エイチ",
        "アイ",
        "ジェー",
        "ケー",
        "エル",
        "エム",
        "エヌ",
        "オー",
        "ピー",
        "キュー",
        "アール",
        "エス",
        "ティー",
        "ユー",
        "ブイ",
        "ダブリュー",
        "エックス",
        "ワイ",
        "ゼット",
    ];
    word.bytes()
        .map(|b| {
            b.is_ascii_alphabetic()
                .then(|| {
                    LETTERS
                        .get((b.to_ascii_lowercase() - b'a') as usize)
                        .copied()
                })
                .flatten()
        })
        .collect::<Option<Vec<_>>>()
        .map(|v| v.concat())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        stand_in::StandIn,
        workflow::{ApprovalRequest, Control, approve_project},
    };

    fn approved_sample(temp: &Path) -> (PathBuf, Registry) {
        let data = temp.join("data");
        let root = temp.join("source");
        std::fs::create_dir(&root).unwrap();
        approve_project(
            &data,
            ApprovalRequest {
                revision: 0,
                id: "sample".into(),
                root,
                apps: vec!["editor".into()],
            },
        )
        .unwrap();
        let registry = Registry::load(&data).unwrap();
        (data, registry)
    }

    fn publish_sample(
        data: &Path,
        project: &Project,
        previous: u64,
        values: &[&str],
        control: &Control,
    ) -> Result<PublishedIndex> {
        let terms = file_terms(values.iter().map(|&name| ("サンプル", name)));
        let indexed = IndexedGeneration {
            snapshot: Generation {
                files: [("source.rs".into(), terms)].into(),
                ..Default::default()
            },
            readings_digest: readings_digest(project)?,
        };
        let identity = RootIdentity::capture(&project.root)?;
        publish_controlled(data, project, &identity, previous, indexed, Some(control))
    }

    #[test]
    fn unchanged_scan_keeps_the_index_and_still_finalizes_cancellation_and_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let (data, registry) = approved_sample(temp.path());
        let scan = |previous, names: &[&str], control: &Control| {
            publish_sample(&data, &registry.projects[0], previous, names, control)
        };
        let first = scan(0, &["One", "Two"], &Control::new()).unwrap();
        let second = scan(first.generation, &["One"], &Control::new()).unwrap();
        assert_eq!(second.generation, 2);
        let folder = data.join("sample");
        let old = folder.join("generation-1.json");
        let current = folder.join("generation-2.json");
        // A valid generation need not use the writer's exact whitespace.
        let mut bytes = std::fs::read(&current).unwrap();
        bytes.push(b'\n');
        std::fs::write(&current, &bytes).unwrap();
        let pointer = folder.join("current.json");
        std::fs::write(&pointer, b"2\n").unwrap();
        let before = Catalog::load(&data).unwrap();
        let cancelled = Control::new();
        assert!(cancelled.cancel());
        assert!(scan(2, &["One"], &cancelled).is_err());
        assert!(old.exists());

        let control = Control::new();
        let same = scan(2, &["One"], &control).unwrap();
        assert!(!control.cancel());
        assert_eq!(same.generation, 2);
        assert_eq!(same.terms, 1);
        assert!(same.cleanup_complete);
        assert!(!old.exists());
        assert_eq!(std::fs::read(current).unwrap(), bytes);
        assert!(!folder.join("generation-3.json").exists());
        assert_eq!(std::fs::read(pointer).unwrap(), b"2\n");
        catalog_tests::PARSES.set(0);
        let (after, retry) = Catalog::refresh(&data, &before).unwrap();
        assert!(!retry);
        assert_eq!(catalog_tests::PARSES.get(), 0);
        assert!(Arc::ptr_eq(
            &before.projects[0].index,
            &after.projects[0].index
        ));
        let added = scan(2, &["One", "Two"], &Control::new()).unwrap();
        assert_eq!(added.generation, 3);
    }

    #[test]
    fn a_folder_that_does_not_answer_when_a_scan_is_published_holds_up_nobody_else() {
        let temp = tempfile::tempdir().unwrap();
        let (data, registry) = approved_sample(temp.path());
        let project = &registry.projects[0];
        let identity = RootIdentity::capture(&project.root).unwrap();
        let held = crate::fault::hold(&project.root);
        std::thread::scope(|scope| {
            // Let go of when this fails as well: the scan is waited for.
            let held = held;
            let scan = scope.spawn(|| publish(&data, project, &identity, 0, Default::default()));
            held.reached();
            // Whoever waits for a lock in vain gets an error.
            drop(storage_lock(&data, "registry").unwrap());
            assert!(!scan.is_finished());
            drop(held);
            assert_eq!(scan.join().unwrap().unwrap(), 0);
        });
        assert!(data.join("sample/generation-1.json").is_file());
    }

    #[test]
    fn unchanged_terms_require_matching_approval_readings_and_intact_generation() {
        let temp = tempfile::tempdir().unwrap();
        let (data, mut registry) = approved_sample(temp.path());
        let scan = |project: &Project, previous| {
            let result =
                publish_sample(&data, project, previous, &["One"], &Control::new()).unwrap();
            assert_eq!(result.generation, previous + 1);
        };
        scan(&registry.projects[0], 0);
        registry.projects[0]
            .readings
            .insert("Unused".into(), "ヨミ".into());
        registry.save(&data).unwrap();
        scan(&registry.projects[0], 1);
        registry.projects[0].approval += 1;
        registry.save(&data).unwrap();
        let project = &registry.projects[0];
        scan(project, 2);
        let folder = data.join("sample");
        let mismatched = folder.join("generation-3.json");
        let mut stored: IndexedGeneration = read_json(&mismatched).unwrap();
        stored.snapshot.generation = 1;
        write_json(&mismatched, &stored).unwrap();
        scan(project, 3);
        std::fs::write(folder.join("generation-4.json"), "{").unwrap();
        scan(project, 4);
        std::fs::remove_file(folder.join("generation-5.json")).unwrap();
        scan(project, 5);
        assert_eq!(
            Catalog::load(&data).unwrap().lookup("editor", "サンプル"),
            ["One"]
        );
    }

    #[test]
    fn monitored_edits_require_known_regular_files_in_the_observers_generation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("one.rs"), "").unwrap();
        std::fs::write(root.join("ignored.rs"), "").unwrap();
        std::fs::create_dir(root.join("nested")).unwrap();
        let mut base = Generation {
            generation: 7,
            ..Default::default()
        };
        for path in ["one.rs", "nested", "gone.rs", "alias/one.rs"] {
            base.files.insert(path.to_owned(), vec![]);
        }
        let edit = |generation, name: &str| Update::Monitored {
            generation,
            paths: vec![name.to_owned()],
        };
        assert_eq!(
            edit(7, "one.rs").sources(root, Some(&base)).unwrap(),
            ["one.rs"]
        );
        assert!(edit(7, "one.rs").sources(root, None).is_none());
        assert!(edit(6, "one.rs").sources(root, Some(&base)).is_none());
        for name in ["ignored.rs", "nested", "gone.rs"] {
            assert!(edit(7, name).sources(root, Some(&base)).is_none());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root, root.join("alias")).unwrap();
            assert!(edit(7, "alias/one.rs").sources(root, Some(&base)).is_none());
            std::fs::hard_link(root.join("one.rs"), root.join("other.rs")).unwrap();
            assert!(edit(7, "one.rs").sources(root, Some(&base)).is_none());
        }
    }

    #[cfg(unix)]
    thread_local! {
        pub(super) static RPC_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static FILE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires the pinned analyzer; run alone with --ignored --nocapture --test-threads 1"]
    fn monitored_scan_matches_full_and_measures_publication() {
        fn cpu_time() -> Duration {
            [libc::RUSAGE_SELF, libc::RUSAGE_CHILDREN]
                .into_iter()
                .map(|who| {
                    let mut usage = std::mem::MaybeUninit::uninit();
                    // SAFETY: getrusage initializes the record on success.
                    let usage = unsafe {
                        assert_eq!(libc::getrusage(who, usage.as_mut_ptr()), 0);
                        usage.assume_init()
                    };
                    [usage.ru_utime, usage.ru_stime]
                        .into_iter()
                        .map(|t| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000))
                        .sum::<Duration>()
                })
                .sum()
        }
        let analyzer = PathBuf::from(std::env::var_os("KANADE_ASTRO_SIGHT").expect("set analyzer"));
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let root = temp.path().join("source");
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let project = Project {
            id: "sample".into(),
            approval: 7,
            root: root.clone(),
            apps: vec!["editor".into()],
            directory_binding: Some(crate::directory_binding(&root).unwrap()),
            enabled: true,
            monitoring: true,
            readings: Default::default(),
        };
        Registry {
            revision: 0,
            projects: vec![project.clone()],
        }
        .save(&data)
        .unwrap();
        let names: Vec<_> = (0..64).map(|i| format!("file{i}.rs")).collect();
        for path in &names {
            std::fs::write(root.join(path), "pub struct CacheRequest;\n").unwrap();
        }
        let measure = |update, saved, expected| {
            RPC_COUNT.set(0);
            let cpu = cpu_time();
            let start = Instant::now();
            let generation = index_bound(
                &data,
                &project,
                &analyzer,
                Some(&crate::workflow::Control::new()),
                update,
            )
            .unwrap()
            .generation;
            let elapsed = start.elapsed();
            let cpu = cpu_time() - cpu;
            let (files, processes) = (FILE_COUNT.get(), RPC_COUNT.get());
            eprintln!(
                "saved={saved} analyzed={files} processes={processes} cpu={cpu:?} publication={elapsed:?}"
            );
            assert_eq!(files, expected);
            assert_eq!(processes, 2);
            read_json::<Generation>(&data.join(format!("sample/generation-{generation}.json")))
                .unwrap()
        };
        let mut base = measure(Update::Full, 0, names.len());
        for saved in [1, 32] {
            let paths = names[..saved].to_vec();
            for path in &paths {
                std::fs::write(root.join(path), "pub struct NetworkClient;\n").unwrap();
            }
            let incremental = measure(
                Update::Monitored {
                    generation: base.generation,
                    paths,
                },
                saved,
                saved,
            );
            base = measure(Update::Full, saved, names.len());
            assert!(incremental.files == base.files);
            assert_eq!(incremental.generation, base.generation);
        }
    }

    #[test]
    fn file_terms_keep_first_occurrences_of_valid_reading_and_value_pairs() {
        let pairs = [
            ("カナ", "Z"),
            ("", "EmptyReading"),
            ("カナ", "A"),
            ("カナ", "Z"),
            ("ヨミ", "Bad Name"),
            ("ヨミ", "Z"),
            ("カナ", "A"),
            ("ヨミ", "Bad Name"),
        ];
        let terms = file_terms(pairs.into_iter());
        let actual: Vec<_> = terms
            .iter()
            .map(|term| (term.reading.as_str(), term.value.as_str()))
            .collect();
        assert_eq!(actual, [("カナ", "Z"), ("カナ", "A"), ("ヨミ", "Z")]);
    }

    #[test]
    fn file_terms_deduplicate_only_within_each_file() {
        assert!(file_terms(std::iter::empty()).is_empty());
        let pair = ("カナ", "Kana");
        let single = file_terms(std::iter::once(pair));
        assert_eq!(single.len(), 1);
        assert_eq!(file_terms(std::iter::repeat_n(pair, 10_000)), single);
    }

    #[test]
    fn file_terms_preserve_all_distinct_values_at_the_identifier_limit() {
        let values: Vec<_> = (0..10_000).map(|i| format!("Item{i}")).collect();
        let terms = file_terms(values.iter().map(|value| ("アイテム", value.as_str())));
        assert!(terms.iter().map(|term| &term.value).eq(&values));
    }

    #[test]
    fn project_generations_follow_storage_case_sensitivity_and_survive_either_revocation() {
        use crate::management::{Edit, Operation, apply};
        for (other_id, revoke_newer) in [
            ("alpha", false),
            ("alpha", true),
            ("Beta", false),
            ("Beta", true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let data = temp.path().join("data");
            let project = |id: &str, approval: u64, app: &str| {
                let root = temp.path().join(app);
                std::fs::create_dir(&root).unwrap();
                Project {
                    id: id.into(),
                    approval,
                    root: root.canonicalize().unwrap(),
                    apps: vec![app.into()],
                    enabled: true,
                    monitoring: false,
                    directory_binding: None,
                    readings: Default::default(),
                }
            };
            let first = project("Alpha", 1, "editor");
            let second = project(other_id, 2, "terminal");
            let mut registry = Registry {
                revision: 0,
                projects: vec![first.clone()],
            };
            registry.save(&data).unwrap();
            let identity = RootIdentity::capture(&first.root).unwrap();
            let generation = |p: &Project| Generation {
                generation: p.approval,
                approval: p.approval,
                files: BTreeMap::from([(
                    "sample.rs".into(),
                    vec![Term {
                        reading: "サンプル".into(),
                        value: p.id.clone(),
                    }],
                )]),
            };
            publish(&data, &first, &identity, 0, generation(&first)).unwrap();
            // Check the actual dictionary directories, independently of the registry check.
            let folder = data.join(&first.id);
            let shared = data.join(&second.id).try_exists().unwrap();
            registry.projects.push(second.clone());
            if shared {
                assert!(registry.save(&data).is_err());
                // Reproduce the on-disk layout written by the old indexer.
                registry.projects[1].approval = first.approval;
                write_json(&data.join("registry.json"), &registry).unwrap();
                assert!(Registry::load(&data).is_err());
                registry.projects[1].approval = second.approval;
                write_json(&data.join("registry.json"), &registry).unwrap();
                write_json(&folder.join("generation-2.json"), &generation(&second)).unwrap();
                write_json(&folder.join("current.json"), &2u64).unwrap();
                // Even a scan admitted before the collision must not publish or prune.
                assert!(publish(&data, &first, &identity, 2, generation(&first)).is_err());
                assert_eq!(read_json::<u64>(&folder.join("current.json")).unwrap(), 2);
            } else {
                registry.save(&data).unwrap();
                let identity = RootIdentity::capture(&second.root).unwrap();
                publish(&data, &second, &identity, 0, generation(&second)).unwrap();
            }
            let catalog = Catalog::load(&data).unwrap();
            assert_eq!(catalog.lookup("editor", "サンプル"), ["Alpha"]);
            assert_eq!(catalog.lookup("terminal", "サンプル"), [other_id]);
            let (removed, kept) = if revoke_newer {
                let result = apply(
                    &data,
                    Edit {
                        revision: registry.revision,
                        id: second.id.clone(),
                        approval: second.approval,
                        operation: Operation::Revoke,
                    },
                )
                .unwrap();
                assert_eq!(result.cleanup_complete, !shared);
                (&second, &first)
            } else {
                assert_eq!(remove_project(&data, &first.id).is_err(), shared);
                (&first, &second)
            };
            assert_eq!(data.join(&removed.id).exists(), shared);
            let catalog = Catalog::load(&data).unwrap();
            assert!(catalog.lookup(&removed.apps[0], "サンプル").is_empty());
            assert_eq!(
                catalog.lookup(&kept.apps[0], "サンプル"),
                [kept.id.as_str()]
            );
            remove_project(&data, &kept.id).unwrap();
            assert!(!folder.exists());
            assert!(!data.join(&second.id).exists());
        }
    }
    #[test]
    #[cfg(unix)]
    fn cancellation_interrupts_an_analyzer_that_does_not_read_its_input() {
        use std::sync::Arc;
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("analyzer");
        // The child creates its own executable, avoiding inherited writable FDs
        // from other tests' concurrent spawns.
        assert!(
            Command::new("/bin/sh")
                .args([
                    "-c",
                    "printf '%s\\n' '#!/bin/sh' 'exec /bin/sleep 3' > \"$1\"; chmod 700 \"$1\"",
                    "fixture"
                ])
                .arg(&binary)
                .status()
                .unwrap()
                .success()
        );
        let control = Arc::new(crate::workflow::Control::new());
        let worker = control.clone();
        let started = Instant::now();
        let thread = std::thread::spawn(move || {
            rpc(
                &binary,
                serde_json::json!({"payload":"x".repeat(1024*1024)}),
                Some(&worker),
            )
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(control.cancel());
        assert!(thread.join().unwrap().is_err());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancellation waited for blocked input"
        );
    }
    /// The kind of failure of one exchange, and how long it took.
    fn exchange(limit: Duration, analyzer: &StandIn) -> (Option<FailureKind>, Duration) {
        let started = Instant::now();
        let request = serde_json::json!({"command": "scan_symbols"});
        let result = rpc_within(limit, &analyzer.program(), request, None);
        let kind = result
            .err()
            .map(|error| error.downcast_ref::<Failure>().expect("a cause").kind());
        (kind, started.elapsed())
    }
    #[test]
    fn an_analyzer_gets_no_configuration_and_ends_at_its_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let analyzer = StandIn::new(temp.path());
        // The same with an analyzer that could not be put into a job.
        for refused in [false, true] {
            #[cfg(windows)]
            crate::lifetime::tests::WITHOUT_JOB.set(refused);
            let (failure, _) = exchange(ANALYSIS_LIMIT, &analyzer);
            assert_eq!(failure, None, "refused={refused}");
            let arguments = analyzer.arguments().unwrap();
            assert_eq!(arguments, format!("--config {NO_CONFIGURATION} session"));
            #[cfg(unix)]
            assert_eq!(analyzer.processor_limit(), "120");
            analyzer.hold();
            let limit = Duration::from_millis(500);
            let (failure, took) = exchange(limit, &analyzer);
            assert_eq!(failure, Some(FailureKind::AnalysisTimedOut));
            assert!(took >= limit && took < ANALYSIS_LIMIT, "{took:?}");
            analyzer.release();
        }
    }
    #[test]
    fn an_answer_beyond_the_limit_is_told_from_an_analyzer_that_failed() {
        let temp = tempfile::tempdir().unwrap();
        let analyzer = StandIn::new(temp.path());
        analyzer.answer(&"x".repeat(MAX_ANSWER as usize + 1));
        let (failure, _) = exchange(ANALYSIS_LIMIT, &analyzer);
        assert_eq!(failure, Some(FailureKind::AnalysisLimitExceeded));
    }
    #[test]
    fn manual_publication_checks_the_whole_generation_and_retains_the_previous_one() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let root = temp.path().canonicalize().unwrap();
        let project = Project {
            id: "sample".into(),
            approval: 1,
            root: root.clone(),
            apps: vec!["editor".into()],
            enabled: true,
            monitoring: false,
            directory_binding: None,
            readings: Default::default(),
        };
        Registry {
            revision: 0,
            projects: vec![project.clone()],
        }
        .save(&data)
        .unwrap();
        let identity = RootIdentity::capture(&root).unwrap();
        let terms = (0..10_000)
            .map(|n| Term {
                reading: "アイテム".into(),
                value: format!("Item{n}"),
            })
            .collect();
        let mut generation = Generation::default();
        generation.files.insert("a.rs".into(), terms);
        assert_eq!(
            publish(&data, &project, &identity, 0, generation).unwrap(),
            10_000
        );

        let folder = data.join("sample");
        let previous = folder.join("generation-1.json");
        let before = std::fs::read(&previous).unwrap();
        let mut merged: Generation = read_json(&previous).unwrap();
        merged.files.insert(
            "b.rs".into(),
            vec![Term {
                reading: "キャッシュ".into(),
                value: "Cache".into(),
            }],
        );
        assert!(publish(&data, &project, &identity, 1, merged).is_err());
        assert_eq!(read_json::<u64>(&folder.join("current.json")).unwrap(), 1);
        assert_eq!(std::fs::read(previous).unwrap(), before);
        assert!(!folder.join("generation-2.json").exists());
    }
    #[test]
    fn changed_approval_cannot_publish_an_old_scan() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let root = temp.path().canonicalize().unwrap();
        let project = Project {
            id: "sample".into(),
            approval: 0,
            root: root.clone(),
            apps: vec!["com.example.Editor".into()],
            enabled: true,
            monitoring: false,
            directory_binding: None,
            readings: Default::default(),
        };
        let mut registry = Registry {
            revision: 0,
            projects: vec![project.clone()],
        };
        registry.save(&data).unwrap();
        let identity = RootIdentity::capture(&root).unwrap();
        publish(&data, &project, &identity, 0, Generation::default()).unwrap();
        let pointer = data.join("sample/current.json");
        let before = std::fs::read(&pointer).unwrap();
        registry.projects[0].enabled = false;
        registry.save(&data).unwrap();
        assert!(publish(&data, &project, &identity, 1, Generation::default()).is_err());
        assert_eq!(std::fs::read(pointer).unwrap(), before);
    }
    #[test]
    fn identifier_readings_use_words_acronyms_and_explicit_overrides() {
        let empty = BTreeMap::new();
        for (name, parts, expected) in [
            (
                "CacheRequest",
                vec!["Cache", "Request"],
                "キャッシュリクエスト",
            ),
            (
                "DatabaseConnection",
                vec!["Database", "Connection"],
                "データベースコネクション",
            ),
            (
                "HTTPClient",
                vec!["HTTP", "Client"],
                "エイチティーティーピークライアント",
            ),
            ("Utf8", vec!["Utf", "8"], "ユーティーエフエイト"),
            ("JsonParser", vec!["Json", "Parser"], "ジェイソンパーサー"),
        ] {
            assert_eq!(
                identifier_reading(name, &serde_json::json!(parts), &empty).as_deref(),
                Some(expected)
            );
        }
        let overrides = BTreeMap::from([("Utf8".into(), "ユーザーシテイ".into())]);
        assert_eq!(
            identifier_reading("Utf8", &serde_json::json!(["Utf", "8"]), &overrides).as_deref(),
            Some("ユーザーシテイ")
        );
        assert_eq!(pronounce("ZQX").as_deref(), Some("ゼットキューエックス"));
        assert_eq!(pronounce("かな").as_deref(), Some("かな"));
        assert!(pronounce("bad-value").is_none());
    }
}
