// SPDX-License-Identifier: MIT
//! A single learning thread writes one complete job per line. A reader never
//! truncates the log: another reader may open the store during an append.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    io::{Seek, SeekFrom},
    time::{Duration, SystemTime},
};

const MAX_JOURNAL_BYTES: usize = 256 * 1024;
/// How far the time of a snapshot may be from the time its journal names. A
/// copy through an archive or onto a coarser file system rounds the time, a
/// ZIP archive to two seconds. An older version that saves the same bytes
/// again does so much later, and must not be followed by a journal it never
/// read: what it removed would come back.
const COPY_ROUNDING: Duration = Duration::from_secs(2);
/// The pauses before a step is tried again that another program holds up for
/// a moment. Only the learning thread saves, so nobody who types waits here.
const HELD_PAUSES: [Duration; 4] = [
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(40),
    Duration::from_millis(80),
];

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Base {
    sha256: [u8; 32],
    modified: SystemTime,
}

#[derive(Clone)]
pub(super) struct Journal {
    pub path: PathBuf,
    base: Base,
    offset: usize,
    pub len: usize,
    /// The file was applied although it names a slightly different time.
    rounded: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Delta {
    pub next_id: u64,
    pub records: BTreeMap<u64, Option<Record>>,
}

impl Delta {
    /// The records with these IDs as they are now. One that is gone is
    /// written as removed.
    pub fn new(store: &Store, ids: impl IntoIterator<Item = u64>) -> Self {
        let mut records = BTreeMap::new();
        for id in ids {
            records
                .entry(id)
                .or_insert_with(|| store.records.get(&id).cloned());
        }
        Self {
            next_id: store.next_id,
            records,
        }
    }

    // Charge each changed ID once, even after several selections of the same
    // word. Each record cost includes a comma except for the first entry.
    pub fn encoded_len(&self, old: &Store, mut len: usize) -> io::Result<usize> {
        let mut count = old.records.len();
        len += digits(self.next_id) - digits(old.next_id);
        len += usize::from(count != 0);
        for (id, after) in &self.records {
            if let Some(before) = old.records.get(id) {
                len -= record_bytes(before)?;
                count -= 1;
            }
            if let Some(record) = after {
                len += record_bytes(record)?;
                count += 1;
            }
        }
        len -= usize::from(count != 0);
        if len > old.limits.bytes {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(len)
    }

    pub fn replay(self, store: &mut Store) -> io::Result<()> {
        if self.next_id < store.next_id {
            return Err(io::ErrorKind::InvalidData.into());
        }
        for (id, record) in self.records {
            match record {
                Some(record) => {
                    if !record.valid(id, self.next_id)
                        || (id <= store.next_id && !store.records.contains_key(&id))
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    store.records.insert(id, record);
                }
                None => {
                    store
                        .records
                        .remove(&id)
                        .ok_or(io::ErrorKind::InvalidData)?;
                }
            }
        }
        if store.records.len() > MAX_RECORDS {
            return Err(io::ErrorKind::InvalidData.into());
        }
        store.next_id = self.next_id;
        Ok(())
    }
}

/// Whether another program holds the file so that this step cannot be done
/// now. Windows refuses a file that is open elsewhere without sharing, or a
/// range of it that is locked, with the codes 32 and 33. A scanner or a
/// backup lets go within moments.
fn held_elsewhere(error: &io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33))
}
/// A snapshot that is open elsewhere without permission to delete it is not
/// replaced either, and Windows reports that as access denied (5). So it
/// reports a read-only file, which no attempt changes: the retries then only
/// take their short time.
fn replacing_held(error: &io::Error) -> bool {
    held_elsewhere(error) || (cfg!(windows) && error.raw_os_error() == Some(5))
}
/// Repeats `step` after each of the pauses while `held` tells that waiting
/// can help.
fn retry<T>(
    held: impl Fn(&io::Error) -> bool,
    pauses: &[Duration],
    mut step: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    for pause in pauses {
        match step() {
            Err(error) if held(&error) => std::thread::sleep(*pause),
            result => return result,
        }
    }
    step()
}
/// What a journal holds, up to one byte over its limit.
fn contents(path: &Path) -> io::Result<Vec<u8>> {
    let mut data = vec![];
    File::open(path)?
        .take(MAX_JOURNAL_BYTES as u64 + 1)
        .read_to_end(&mut data)?;
    Ok(data)
}
/// Somebody else may have taken the file away. Nothing is left to do then.
fn unless_gone(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
fn remove(path: &Path) -> io::Result<()> {
    unless_gone(retry(held_elsewhere, &HELD_PAUSES, || {
        fs::remove_file(path)
    }))
}

impl Journal {
    fn new(path: &Path, bytes: &[u8], modified: SystemTime) -> Self {
        Self {
            path: path.to_owned(),
            base: Base {
                sha256: Sha256::digest(bytes).into(),
                modified,
            },
            offset: 0,
            len: bytes.len(),
            rounded: false,
        }
    }

    /// The size of the saved store, if the next change can be appended to
    /// its files. After a copy that rounded the time, the first save writes a
    /// snapshot instead, and the journal after it names the time that this
    /// snapshot really has.
    pub fn saved_len(&self) -> Option<usize> {
        (!self.rounded).then_some(self.len)
    }

    /// Where a journal is kept that was skipped: one written for the very
    /// bytes of the snapshot, which has another time than that journal
    /// names. There is one such file. A later one replaces it.
    pub fn skipped_path(path: &Path) -> PathBuf {
        path.with_added_extension("journal")
            .with_added_extension("skipped")
    }

    /// Moves the skipped journal beside `path` there, so that the next write
    /// neither truncates nor removes it.
    pub fn keep_skipped(path: &Path) -> io::Result<()> {
        let journal = path.with_added_extension("journal");
        let skipped = Self::skipped_path(path);
        unless_gone(retry(held_elsewhere, &HELD_PAUSES, || {
            match fs::rename(&journal, &skipped) {
                // Windows replaces no read-only file, and one that came from
                // a backup can be read-only. Removing it is possible.
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    unless_gone(fs::remove_file(&skipped))?;
                    fs::rename(&journal, &skipped)
                }
                result => result,
            }
        }))
    }

    /// Removes every skipped journal: the one that was kept and, if it was
    /// not moved yet, the one still beside `path`.
    pub fn remove_skipped(path: &Path, beside: bool) -> io::Result<()> {
        remove(&Self::skipped_path(path))?;
        if beside {
            remove(&path.with_added_extension("journal"))?;
        }
        Ok(())
    }

    /// Removes the journal that was kept if all its jobs are in the one that
    /// was applied now. Whoever copied the files again, this time with their
    /// times, is missing nothing any more.
    pub fn remove_skipped_if_read(&self) {
        let skipped = Self::skipped_path(&self.path);
        let Ok(kept) = contents(&skipped) else {
            return;
        };
        let jobs = kept
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |at| at + 1);
        let read = contents(&self.path.with_added_extension("journal")).is_ok_and(|data| {
            let applied = data.get(..self.offset);
            applied.is_some_and(|applied| applied.starts_with(&kept[..jobs]))
        });
        if read && jobs != 0 {
            // Once: the engine is starting, and the next start tries again.
            let _ = fs::remove_file(&skipped);
        }
    }

    pub fn recover(
        store: &mut Store,
        path: &Path,
        bytes: &[u8],
        modified: SystemTime,
        expected: bool,
    ) -> io::Result<()> {
        let mut journal = Self::new(path, bytes, modified);
        let data = match contents(&path.with_added_extension("journal")) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !expected => vec![],
            Err(e) => return Err(e),
        };
        if data.len() > MAX_JOURNAL_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Only a missing final newline denotes a torn write. Never silently
        // discard a complete but unreadable job (including a future format).
        if let Some(end) = data.iter().rposition(|&b| b == b'\n') {
            let mut lines = data[..end].split(|&b| b == b'\n');
            let base: Base = serde_json::from_slice(lines.next().unwrap())
                .map_err(|_| io::ErrorKind::InvalidData)?;
            if base.sha256 == journal.base.sha256 {
                let apart = match modified.duration_since(base.modified) {
                    Ok(later) => later,
                    Err(earlier) => earlier.duration(),
                };
                if apart <= COPY_ROUNDING {
                    for line in lines {
                        let delta: Delta =
                            serde_json::from_slice(line).map_err(|_| io::ErrorKind::InvalidData)?;
                        delta.replay(store)?;
                    }
                    journal.offset = end + 1;
                    journal.rounded = !apart.is_zero();
                } else if lines.next().is_some() {
                    // These bytes were saved again long after the journal
                    // was begun, by a copy that did not keep the time or by
                    // a version that knows no journal. The two cannot be
                    // told apart, so its jobs are not applied. They are not
                    // dropped either: see `Store::skipped_journal`.
                    store.skipped_journal = Some(path.to_owned());
                }
            }
        }
        // Legacy snapshots can omit fields. Their compact size is not
        // necessarily their size on disk, and flush must still migrate them.
        let canonical = serde_json::to_vec(store)?;
        if journal.offset != 0 {
            if canonical.len() > MAX_STORE_BYTES {
                return Err(io::ErrorKind::InvalidData.into());
            }
            journal.len = canonical.len();
        } else if canonical != bytes {
            return Ok(());
        }
        store.journal = Some(journal);
        Ok(())
    }

    /// Replaces the snapshot by `bytes` and removes the journal of the one
    /// before. A failure leaves no temporary file behind.
    pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        fs::create_dir_all(parent)?;
        let temp = path.with_extension("next");
        let write = || {
            let mut options = File::options();
            options.create(true).truncate(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                options.mode(0o600);
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
            }
            let mut file = options.open(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            // Windows finalizes the write timestamp on close.
            drop(file);
            fs::metadata(&temp)?.modified()
        };
        let modified = retry(held_elsewhere, &HELD_PAUSES, write)
            .and_then(|modified| {
                retry(replacing_held, &HELD_PAUSES, || fs::rename(&temp, path))?;
                Ok(modified)
            })
            .inspect_err(|_| {
                // Nothing reads this file, and a later save writes it anew.
                let _ = fs::remove_file(&temp);
            })?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        // The snapshot is committed. A crash or failed unlink here leaves
        // an obsolete header, which is ignored and replaced on the next write.
        let _ = remove(&path.with_added_extension("journal"));
        Ok(Self::new(path, bytes, modified))
    }

    /// Appends one job and syncs it. `Ok(false)`: the journal has no room
    /// for it, nothing was written, and the snapshot has to take it up.
    pub fn append(&mut self, delta: &Delta, len: usize) -> io::Result<bool> {
        // A journal without the snapshot it belongs to cannot be recovered.
        let snapshot = fs::metadata(&self.path)?;
        if !snapshot.is_file() || snapshot.modified()? != self.base.modified {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut line = vec![];
        if self.offset == 0 {
            serde_json::to_writer(&mut line, &self.base)?;
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, delta)?;
        line.push(b'\n');
        if self.offset + line.len() > MAX_JOURNAL_BYTES {
            return Ok(false);
        }
        // Each attempt starts from the length that is known to be synced.
        retry(held_elsewhere, &HELD_PAUSES, || self.write(&line))?;
        self.offset += line.len();
        self.len = len;
        Ok(true)
    }

    fn write(&self, line: &[u8]) -> io::Result<()> {
        let mut options = File::options();
        options.write(true).create(self.offset == 0).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            options.mode(0o600);
            if self.offset == 0 {
                fs::set_permissions(
                    self.path.parent().ok_or(io::ErrorKind::InvalidInput)?,
                    fs::Permissions::from_mode(0o700),
                )?;
            }
        }
        let mut file = options.open(self.path.with_added_extension("journal"))?;
        let offset = self.offset as u64;
        let size = file.metadata()?.len();
        if size < offset {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if size > offset {
            // Drop a torn tail or replace a stale journal before appending.
            file.set_len(offset)?;
        }
        file.seek(SeekFrom::Start(offset))?;
        let result = (|| {
            file.write_all(line)?;
            file.sync_all()?;
            #[cfg(unix)]
            if offset == 0 {
                File::open(self.path.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all()?;
            }
            Ok(())
        })();
        if result.is_err() {
            // A failed sync may still have left a complete line. Roll it
            // back now. The save that follows writes a fresh snapshot.
            let _ = file.set_len(offset).and_then(|()| file.sync_all());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_directory_with_the_snapshots_timestamp_cannot_back_an_append() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("learning.json");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("kept"), b"").unwrap();
        // Model a replacement within the same filesystem clock tick.
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let store = Store::default();
        let bytes = store.encode().unwrap();
        let mut journal = Journal::new(&path, &bytes, modified);
        let delta = Delta::new(&store, []);
        assert_eq!(
            journal.append(&delta, bytes.len()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(!path.with_added_extension("journal").exists());
    }

    #[test]
    fn a_step_held_up_for_a_moment_is_tried_again_and_any_other_failure_is_not() {
        let pauses = [Duration::ZERO; 3];
        let held = |error: &io::Error| error.kind() == io::ErrorKind::WouldBlock;
        // Returns what the step answered last and how often it was tried.
        let attempts = |failures: usize, kind: io::ErrorKind| {
            let count = Cell::new(0);
            let result = retry(held, &pauses, || {
                count.set(count.get() + 1);
                if count.get() <= failures {
                    return Err(kind.into());
                }
                Ok(())
            });
            (result.map_err(|error| error.kind()), count.get())
        };
        let busy = io::ErrorKind::WouldBlock;
        assert_eq!(attempts(0, busy), (Ok(()), 1));
        assert_eq!(attempts(2, busy), (Ok(()), 3));
        assert_eq!(attempts(3, busy), (Ok(()), 4));
        // It gives up after one attempt more than it has pauses.
        assert_eq!(attempts(4, busy), (Err(busy), 4));
        assert_eq!(attempts(usize::MAX, busy), (Err(busy), 4));
        // Waiting does not mend any other failure.
        let full = io::ErrorKind::StorageFull;
        assert_eq!(attempts(usize::MAX, full), (Err(full), 1));
    }

    #[test]
    fn only_the_codes_of_a_file_held_elsewhere_are_waited_out() {
        let code = io::Error::from_raw_os_error;
        for held in [32, 33] {
            assert_eq!(held_elsewhere(&code(held)), cfg!(windows));
            assert_eq!(replacing_held(&code(held)), cfg!(windows));
        }
        assert!(!held_elsewhere(&code(5)));
        assert_eq!(replacing_held(&code(5)), cfg!(windows));
        // A full disk, a missing file.
        for other in [112, 2] {
            assert!(!held_elsewhere(&code(other)) && !replacing_held(&code(other)));
        }
        assert!(!held_elsewhere(&io::ErrorKind::InvalidData.into()));
    }
}
