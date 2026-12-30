//! Explicit dictionary administration. Callers must keep disk access off key handling.
use crate::mozc::user_dictionary as pb;
use prost::Message;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

const MAX_BYTES: u64 = 8 * 1024 * 1024;
const PAGE_SIZE: usize = 50;
mod edit;
pub use edit::{Edit, NewEntry, Prepared, prepare};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReloadState {
    Idle,
    Loading,
    Ready,
    Failed,
    Busy,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Reload {
    pub generation: u64,
    pub state: ReloadState,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("dictionary storage is unavailable")]
    Io(#[from] io::Error),
    #[error("dictionary storage is invalid or exceeds its limit")]
    Invalid,
    #[error("dictionary changed; refresh before editing")]
    Conflict,
    #[error("dictionary contains an unsupported storage representation")]
    Unsupported,
    #[error("another dictionary edit is in progress")]
    Busy,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DictionaryInfo {
    pub index: u32,
    pub name: String,
    pub entries: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub dictionary_index: u32,
    pub entry_index: u32,
    pub reading: String,
    pub value: String,
    pub pos: Option<String>,
    pub comment: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Page {
    pub revision: String,
    pub dictionaries: Vec<DictionaryInfo>,
    pub entries: Vec<Entry>,
    pub offset: u32,
    pub total: u32,
}
fn read_bytes(profile: &Path) -> Result<Vec<u8>, Error> {
    let path = profile.join("user_dictionary.db");
    let mut bytes = vec![];
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.is_file() || metadata.len() > MAX_BYTES {
                return Err(Error::Invalid);
            }
            bytes.reserve_exact(metadata.len() as usize);
            File::open(path)?
                .take(MAX_BYTES + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_BYTES {
                return Err(Error::Invalid);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(bytes)
}
fn decode(bytes: &[u8]) -> Result<pb::UserDictionaryStorage, Error> {
    let storage = pb::UserDictionaryStorage::decode(bytes).map_err(|_| Error::Invalid)?;
    validate_storage(&storage)?;
    Ok(storage)
}
// Edits always read and validate the file under the writer lock.
fn load(profile: &Path) -> Result<(Vec<u8>, pb::UserDictionaryStorage), Error> {
    let bytes = read_bytes(profile)?;
    let storage = decode(&bytes)?;
    Ok((bytes, storage))
}
fn validate_storage(storage: &pb::UserDictionaryStorage) -> Result<(), Error> {
    let total: usize = storage.dictionaries.iter().map(|d| d.entries.len()).sum();
    if storage.dictionaries.len() > 100
        || total > 100_000
        || storage.dictionaries.iter().any(|d| {
            d.name.as_ref().is_some_and(|n| n.len() > 300)
                || d.entries.iter().any(|e| {
                    [&e.key, &e.value, &e.comment]
                        .iter()
                        .any(|s| s.as_ref().is_some_and(|s| s.len() > 300))
                })
        })
    {
        return Err(Error::Invalid);
    }
    Ok(())
}
fn revision(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
/// One management service shares a single validated generation across connections.
/// There is no settings-close message, so idle listings expire without another request.
#[derive(Default)]
pub struct PageCache {
    inner: Arc<Mutex<Pages>>,
}
#[derive(Default)]
struct Pages {
    snapshot: Option<DictionarySnapshot>,
    expires: Option<Instant>,
    #[cfg(test)]
    decodes: usize,
}
struct DictionarySnapshot {
    bytes: Vec<u8>,
    revision: String,
    storage: pb::UserDictionaryStorage,
}

impl PageCache {
    pub fn read(&self, profile: &Path, offset: u32) -> Result<Page, Error> {
        self.read_for(profile, offset, Duration::from_secs(30))
    }

    fn read_for(&self, profile: &Path, offset: u32, idle: Duration) -> Result<Page, Error> {
        let mut pages = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("dictionary cache unavailable"))?;
        let page = pages.read(profile, offset)?;
        if pages.expires.is_none() {
            // Only the first request starts a timer. Never keep the owner alive
            // while sleeping, or retain entries if a timer cannot be started.
            let weak = Arc::downgrade(&self.inner);
            let timer = std::thread::Builder::new()
                .name("kanade-dictionary-idle".into())
                .spawn(move || Pages::expire(weak, idle));
            if timer.is_err() {
                pages.snapshot = None;
                return Ok(page);
            }
        }
        pages.expires = Some(Instant::now() + idle);
        Ok(page)
    }
}

pub fn read(profile: &Path, offset: u32) -> Result<Page, Error> {
    Pages::default().read(profile, offset)
}

impl Pages {
    fn expire(weak: Weak<Mutex<Self>>, mut wait: Duration) {
        loop {
            std::thread::sleep(wait);
            let Some(inner) = weak.upgrade() else { return };
            let Ok(mut pages) = inner.lock() else { return };
            let Some(remaining) = pages
                .expires
                .and_then(|end| end.checked_duration_since(Instant::now()))
            else {
                pages.snapshot = None;
                pages.expires = None;
                return;
            };
            wait = remaining;
        }
    }

    fn read(&mut self, profile: &Path, offset: u32) -> Result<Page, Error> {
        // Taking first also discards the previous generation on any I/O or decode failure.
        let previous = self.snapshot.take();
        let bytes = read_bytes(profile)?;
        let snapshot = match previous.filter(|s| s.bytes == bytes) {
            Some(snapshot) => snapshot,
            None => {
                #[cfg(test)]
                {
                    self.decodes += 1;
                }
                let mut storage = decode(&bytes)?;
                // Prost grows these vectors geometrically. Do not hold their spare
                // capacity while the user browses a large dictionary.
                for dictionary in &mut storage.dictionaries {
                    dictionary.entries.shrink_to_fit();
                }
                DictionarySnapshot {
                    storage,
                    revision: revision(&bytes),
                    bytes,
                }
            }
        };
        Ok(self.snapshot.insert(snapshot).page(offset))
    }
}

impl DictionarySnapshot {
    fn page(&self, offset: u32) -> Page {
        let mut total = 0;
        let mut dictionaries = Vec::with_capacity(self.storage.dictionaries.len());
        let mut entries = Vec::with_capacity(PAGE_SIZE);
        for (index, dictionary) in self.storage.dictionaries.iter().enumerate() {
            dictionaries.push(DictionaryInfo {
                index: index as u32,
                name: dictionary.name.clone().unwrap_or_default(),
                entries: dictionary.entries.len() as u32,
            });
            let start = (offset as usize)
                .saturating_sub(total)
                .min(dictionary.entries.len());
            total += dictionary.entries.len();
            // Skip whole dictionaries and clone only the requested slice.
            let end = (start + (PAGE_SIZE - entries.len())).min(dictionary.entries.len());
            for (i, e) in dictionary.entries[start..end].iter().enumerate() {
                entries.push(Entry {
                    dictionary_index: index as u32,
                    entry_index: (start + i) as u32,
                    reading: e.key.clone().unwrap_or_default(),
                    value: e.value.clone().unwrap_or_default(),
                    pos: e
                        .pos
                        .and_then(|p| pb::user_dictionary::PosType::try_from(p).ok())
                        .map(|p| p.as_str_name().to_ascii_lowercase()),
                    comment: e.comment.clone().unwrap_or_default(),
                });
            }
        }
        Page {
            revision: self.revision.clone(),
            dictionaries,
            entries,
            offset,
            total: total as u32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_older_worker_is_rejected_before_it_can_receive_a_dictionary_control() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("worker");
        std::fs::write(&binary, b"fixture").unwrap();
        let lock: toml::Value =
            toml::from_str(include_str!("../../../locks/mozc.lock.toml")).unwrap();
        let mut manifest = serde_json::json!({
            "mozc_commit":lock["mozc"]["commit"].as_str(),
            "tag":lock["mozc"]["tag"].as_str(),
            "sha256":crate::artifact_hash(std::fs::File::open(&binary).unwrap()).unwrap(),
            "worker_protocol":2,
        });
        let path = binary.with_file_name("manifest.json");
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        crate::verify_artifact(&binary).unwrap();
        manifest.as_object_mut().unwrap().remove("worker_protocol");
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(matches!(
            crate::verify_artifact(&binary),
            Err(crate::Error::Version)
        ));
        manifest["worker_protocol"] = serde_json::json!(1);
        std::fs::write(path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(matches!(
            crate::verify_artifact(&binary),
            Err(crate::Error::Version)
        ));
    }
    #[test]
    #[ignore = "requires the locked worker; make contract"]
    fn dictionary_only_reload_preserves_composition_and_unsynced_prediction() {
        use crate::{ConversionEngine, Mozc, SessionId, Snapshot};
        use kanade_ipc::{Key, Privacy, SpecialKey};
        use std::time::{Duration, Instant};
        fn type_text(worker: &mut Mozc, id: SessionId, text: &str) -> Snapshot {
            let mut result = Snapshot::default();
            for ch in text.chars() {
                result = worker
                    .key(
                        id,
                        &Key {
                            text: ch.to_string(),
                            ..Default::default()
                        },
                        "",
                    )
                    .unwrap();
            }
            result
        }
        fn wait(worker: &mut Mozc, generation: u64, expected: ReloadState) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let result = worker.dictionary_reload_status().unwrap();
                assert_eq!(result.generation, generation);
                if result.state == expected {
                    return;
                }
                assert_eq!(result.state, ReloadState::Loading);
                assert!(
                    Instant::now() < deadline,
                    "dictionary reload deadline exceeded"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let profile = tempfile::tempdir().unwrap();
        let mut worker = Mozc::start(&crate::default_worker(), profile.path()).unwrap();
        assert_eq!(
            worker.dictionary_reload_status().unwrap(),
            Reload {
                generation: 0,
                state: ReloadState::Idle
            }
        );
        worker.reload_dictionary(1).unwrap();
        wait(&mut worker, 1, ReloadState::Failed);
        worker.set_privacy(Privacy::Normal).unwrap();
        let id = worker.create_session().unwrap();
        worker
            .add_history("かなでれきし", "KanadeHistoryFixture")
            .unwrap();
        let storage = pb::UserDictionaryStorage {
            dictionaries: vec![pb::UserDictionary {
                id: Some(1),
                name: Some("Fixture".into()),
                entries: vec![pb::user_dictionary::Entry {
                    key: Some("かなでじしょ".into()),
                    value: Some("KanadeDictionaryFixture".into()),
                    pos: Some(pb::user_dictionary::PosType::Noun as i32),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        let path = profile.path().join("user_dictionary.db");
        std::fs::write(&path, storage.encode_to_vec()).unwrap();
        type_text(&mut worker, id, "kana");
        worker.reload_dictionary(2).unwrap();
        let continued = type_text(&mut worker, id, "dejisho");
        assert!(kanade_ipc::reading(&continued.preedit) == "かなでじしょ");
        wait(&mut worker, 2, ReloadState::Ready);
        worker.reset(id).unwrap();
        type_text(&mut worker, id, "kanadejisho");
        let converted = worker
            .key(
                id,
                &Key {
                    special: SpecialKey::Space as i32,
                    ..Default::default()
                },
                "",
            )
            .unwrap();
        assert!(
            converted
                .candidates
                .iter()
                .any(|c| c.value == "KanadeDictionaryFixture")
        );
        worker.reset(id).unwrap();
        assert!(
            type_text(&mut worker, id, "kanaderekishi")
                .candidates
                .iter()
                .any(|c| c.value == "KanadeHistoryFixture")
        );
        worker.reset(id).unwrap();
        std::fs::write(&path, [0xff]).unwrap();
        // Repeating a generation returns its cached completion, without loading a new file.
        assert_eq!(
            worker.reload_dictionary(2).unwrap().state,
            ReloadState::Ready
        );
        worker.reload_dictionary(3).unwrap();
        wait(&mut worker, 3, ReloadState::Failed);
        type_text(&mut worker, id, "kanadejisho");
        let retained = worker
            .key(
                id,
                &Key {
                    special: SpecialKey::Space as i32,
                    ..Default::default()
                },
                "",
            )
            .unwrap();
        assert!(
            retained
                .candidates
                .iter()
                .any(|c| c.value == "KanadeDictionaryFixture")
        );
        worker.reset(id).unwrap();
        std::fs::write(path, storage.encode_to_vec()).unwrap();
        worker.reload_dictionary(4).unwrap();
        wait(&mut worker, 4, ReloadState::Ready);
    }
    #[test]
    #[ignore = "requires the locked worker; make contract"]
    fn pinned_dictionary_fixture_is_visible_to_the_worker_without_rewriting_storage() {
        use crate::{ConversionEngine, Mozc};
        use kanade_ipc::{Key, Privacy, SpecialKey};
        use std::time::{Duration, Instant};
        let profile = tempfile::tempdir().unwrap();
        let storage = pb::UserDictionaryStorage {
            dictionaries: vec![pb::UserDictionary {
                id: Some(1),
                name: Some("Fixture".into()),
                entries: vec![pb::user_dictionary::Entry {
                    key: Some("かなでじしょ".into()),
                    value: Some("KanadeDictionaryFixture".into()),
                    pos: Some(pb::user_dictionary::PosType::Noun as i32),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        std::fs::write(
            profile.path().join("user_dictionary.db"),
            storage.encode_to_vec(),
        )
        .unwrap();
        let before = read(profile.path(), 0).unwrap();
        let mut worker = Mozc::start(&crate::default_worker(), profile.path()).unwrap();
        worker.set_privacy(Privacy::Normal).unwrap();
        let id = worker.create_session().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            worker.reset(id).unwrap();
            for ch in "kanadejisho".chars() {
                worker
                    .key(
                        id,
                        &Key {
                            text: ch.to_string(),
                            ..Default::default()
                        },
                        "",
                    )
                    .unwrap();
            }
            let result = worker
                .key(
                    id,
                    &Key {
                        special: SpecialKey::Space as i32,
                        ..Default::default()
                    },
                    "",
                )
                .unwrap();
            assert!(
                kanade_ipc::reading(&result.preedit) == "かなでじしょ",
                "fixture reading differs"
            );
            if result
                .candidates
                .iter()
                .any(|c| c.value == "KanadeDictionaryFixture")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "dictionary fixture was not loaded"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        worker.reset(id).unwrap();
        worker.set_privacy(Privacy::Private).unwrap();
        for ch in "kanadejisho".chars() {
            worker
                .key(
                    id,
                    &Key {
                        text: ch.to_string(),
                        ..Default::default()
                    },
                    "",
                )
                .unwrap();
        }
        let private = worker
            .key(
                id,
                &Key {
                    special: SpecialKey::Space as i32,
                    ..Default::default()
                },
                "",
            )
            .unwrap();
        assert!(
            !private
                .candidates
                .iter()
                .any(|c| c.value == "KanadeDictionaryFixture")
        );
        worker.reset(id).unwrap();
        worker.sync().unwrap();
        assert_eq!(read(profile.path(), 0).unwrap().revision, before.revision);
    }
    fn dictionary(name: &str, count: usize) -> pb::UserDictionary {
        pb::UserDictionary {
            name: Some(name.into()),
            entries: (0..count)
                .map(|index| pb::user_dictionary::Entry {
                    key: Some("かなで".into()),
                    value: Some(format!("Entry{index}")),
                    pos: Some(pb::user_dictionary::PosType::Noun as i32),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }
    #[test]
    fn pages_cross_dictionary_boundaries_and_revisions_cover_the_original_file() {
        let profile = tempfile::tempdir().unwrap();
        let empty = read(profile.path(), 0).unwrap();
        assert_eq!(empty.total, 0);

        let storage = pb::UserDictionaryStorage {
            dictionaries: vec![dictionary("First", 1), dictionary("Second", 50)],
            ..Default::default()
        };
        let path = profile.path().join("user_dictionary.db");
        std::fs::write(&path, storage.encode_to_vec()).unwrap();
        let cache = PageCache::default();
        let first = cache.read(profile.path(), 0).unwrap();
        let second = cache.read(profile.path(), 50).unwrap();
        assert_eq!(cache.inner.lock().unwrap().decodes, 1);
        assert_eq!(first.entries[1].dictionary_index, 1);
        assert_eq!(first.entries[1].entry_index, 0);
        assert!(
            cache
                .read(profile.path(), u32::MAX)
                .unwrap()
                .entries
                .is_empty()
        );
        assert_eq!(first.total, 51);
        assert_eq!(first.entries.len(), 50);
        assert_eq!(second.entries.len(), 1);
        assert_ne!(first.revision, empty.revision);
        assert_eq!(first.revision, second.revision);
        assert_eq!(second.entries[0].dictionary_index, 1);
        assert_eq!(second.entries[0].entry_index, 49);
        assert_eq!(second.entries[0].pos.as_deref(), Some("noun"));
        assert!(read(profile.path(), 51).unwrap().entries.is_empty());
        let mut invalid = storage.clone();
        invalid.dictionaries[0].name = Some("x".repeat(301));
        std::fs::write(&path, invalid.encode_to_vec()).unwrap();
        assert!(matches!(read(profile.path(), 0), Err(Error::Invalid)));
        std::fs::write(&path, [0xff]).unwrap();
        assert!(matches!(read(profile.path(), 0), Err(Error::Invalid)));
        File::create(path).unwrap().set_len(MAX_BYTES + 1).unwrap();
        assert!(matches!(read(profile.path(), 0), Err(Error::Invalid)));
    }

    #[test]
    fn cached_pages_follow_replacements_publication_deletion_and_failures() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let path = profile.join("user_dictionary.db");
        let cache = PageCache::default();
        let bytes = |name: &str| {
            pb::UserDictionaryStorage {
                dictionaries: vec![dictionary(name, 1)],
                ..Default::default()
            }
            .encode_to_vec()
        };
        std::fs::write(&path, bytes("First")).unwrap();
        let old = cache.read(profile, 0).unwrap();
        let replacement = profile.join("replacement");
        std::fs::write(&replacement, bytes("Other")).unwrap();
        std::fs::rename(replacement, &path).unwrap();
        let delete = |revision| Edit::Delete {
            revision,
            dictionary_index: 0,
            entry_index: 0,
        };
        // No intervening list request: an edit cannot trust the cached revision.
        assert!(matches!(
            prepare(profile, delete(old.revision.clone())),
            Err(Error::Conflict)
        ));
        let current = cache.read(profile, 0).unwrap();
        assert_ne!(old.revision, current.revision);
        assert_eq!(current.dictionaries[0].name, "Other");
        let mut edit = prepare(profile, delete(current.revision.clone())).unwrap();
        edit.publish().unwrap();
        let saved = cache.read(profile, 0).unwrap();
        assert_eq!(saved.revision, edit.revision());
        assert_eq!(saved.total, 0);
        drop(edit);
        assert!(matches!(
            prepare(profile, delete(current.revision)),
            Err(Error::Conflict)
        ));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(cache.read(profile, 0).unwrap().revision, revision(&[]));
        assert!(matches!(
            prepare(profile, delete(saved.revision)),
            Err(Error::Conflict)
        ));

        for invalid in [vec![0xff], bytes(&"x".repeat(301))] {
            std::fs::write(&path, invalid).unwrap();
            assert!(matches!(cache.read(profile, 0), Err(Error::Invalid)));
            assert!(cache.inner.lock().unwrap().snapshot.is_none());
            std::fs::write(&path, bytes("First")).unwrap();
            assert_eq!(cache.read(profile, 0).unwrap(), old);
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(cache.read(profile, 0), Err(Error::Invalid)));
        assert!(cache.inner.lock().unwrap().snapshot.is_none());
    }

    #[test]
    fn idle_cache_releases_entries_without_another_request() {
        let dir = tempfile::tempdir().unwrap();
        let cache = PageCache::default();
        let storage = pb::UserDictionaryStorage {
            dictionaries: vec![dictionary("First", 1)],
            ..Default::default()
        };
        std::fs::write(
            dir.path().join("user_dictionary.db"),
            storage.encode_to_vec(),
        )
        .unwrap();
        cache.read_for(dir.path(), 0, Duration::ZERO).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while cache.inner.lock().unwrap().snapshot.is_some() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(retained_bytes(&cache.inner.lock().unwrap()), 0);
        cache.read(dir.path(), 0).unwrap();
        assert_eq!(cache.inner.lock().unwrap().decodes, 2);
    }

    // Heap capacity held between requests, excluding allocator and thread overhead.
    fn retained_bytes(pages: &Pages) -> usize {
        let Some(snapshot) = &pages.snapshot else {
            return 0;
        };
        let dictionaries = &snapshot.storage.dictionaries;
        let mut bytes = snapshot.bytes.capacity()
            + snapshot.revision.capacity()
            + dictionaries.capacity() * size_of::<pb::UserDictionary>();
        for d in dictionaries {
            bytes += d.name.as_ref().map_or(0, String::capacity)
                + d.entries.capacity() * size_of::<pb::user_dictionary::Entry>();
            for entry in &d.entries {
                for text in [&entry.key, &entry.value, &entry.comment, &entry.locale] {
                    bytes += text.as_ref().map_or(0, String::capacity);
                }
            }
        }
        bytes
    }

    #[test]
    #[ignore = "release measurement of synthetic dictionary pages"]
    fn benchmark_dictionary_pages() {
        for total in [1_000u32, 10_000, 100_000] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("user_dictionary.db");
            let bytes = pb::UserDictionaryStorage {
                dictionaries: (0..10)
                    .map(|i| dictionary(&format!("Fixture{i}"), total as usize / 10))
                    .collect(),
                ..Default::default()
            }
            .encode_to_vec();
            let file_bytes = bytes.len();
            std::fs::write(path, bytes).unwrap();
            let cache = PageCache::default();
            let measure = |offset| {
                let start = Instant::now();
                let page = cache.read(dir.path(), offset).unwrap();
                let elapsed = start.elapsed();
                assert_eq!(
                    (page.total, page.offset, page.entries.len()),
                    (total, offset, PAGE_SIZE)
                );
                elapsed
            };
            let first = measure(0);
            let cold_decodes = cache.inner.lock().unwrap().decodes;
            let mut head = [Duration::ZERO; 9];
            let mut tail = head;
            for (end, start) in tail.iter_mut().zip(&mut head) {
                *end = measure(total - PAGE_SIZE as u32);
                *start = measure(0);
            }
            head.sort_unstable();
            tail.sort_unstable();
            let pages = cache.inner.lock().unwrap();
            let warm_decodes = pages.decodes - cold_decodes;
            let retained = retained_bytes(&pages);
            assert_eq!((cold_decodes, warm_decodes), (1, 0));
            eprintln!(
                "entries={total} file_bytes={file_bytes} first={first:?} head_median={:?} tail_median={:?} cold_decodes={cold_decodes} warm_decodes={warm_decodes} retained_bytes={retained}",
                head[4], tail[4]
            );
        }
    }
}
