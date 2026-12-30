// SPDX-License-Identifier: MIT
//! A single learning thread writes one complete job per line. A reader never
//! truncates the log: another reader may open the store during an append.
use super::*;
use sha2::{Digest, Sha256};
use std::io::{Seek, SeekFrom};

const MAX_JOURNAL_BYTES: usize = 256 * 1024;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Base {
    sha256: [u8; 32],
    modified: std::time::SystemTime,
}

#[derive(Clone)]
pub(super) struct Journal {
    pub path: PathBuf,
    base: Base,
    offset: usize,
    pub len: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Delta {
    pub next_id: u64,
    pub records: BTreeMap<u64, Option<Record>>,
}

impl Delta {
    pub fn new(store: &Store, changes: &[Change]) -> Self {
        let mut records = BTreeMap::new();
        for id in changes.iter().map(Change::id) {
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
        len += self.next_id.to_string().len() - old.next_id.to_string().len();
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
        if len > MAX_STORE_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(len)
    }

    fn replay(self, store: &mut Store) -> io::Result<()> {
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

impl Journal {
    fn new(path: &Path, bytes: &[u8], modified: std::time::SystemTime) -> Self {
        Self {
            path: path.to_owned(),
            base: Base {
                sha256: Sha256::digest(bytes).into(),
                modified,
            },
            offset: 0,
            len: bytes.len(),
        }
    }

    pub fn recover(
        store: &mut Store,
        path: &Path,
        bytes: &[u8],
        modified: std::time::SystemTime,
    ) -> io::Result<()> {
        let mut journal = Self::new(path, bytes, modified);
        let mut data = vec![];
        match File::open(path.with_added_extension("journal")) {
            Ok(file) => {
                file.take(MAX_JOURNAL_BYTES as u64 + 1)
                    .read_to_end(&mut data)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if data.len() > MAX_JOURNAL_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Only a missing final newline denotes a torn write. Never silently
        // discard a complete but unreadable job (including a future format).
        if let Some(end) = data.iter().rposition(|&b| b == b'\n') {
            let mut lines = data[..end].split(|&b| b == b'\n');
            let base: Base = serde_json::from_slice(lines.next().unwrap())
                .map_err(|_| io::ErrorKind::InvalidData)?;
            if base == journal.base {
                for line in lines {
                    let delta: Delta =
                        serde_json::from_slice(line).map_err(|_| io::ErrorKind::InvalidData)?;
                    delta.replay(store)?;
                }
                journal.offset = end + 1;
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

    pub fn checkpoint(store: &Store, path: &Path) -> io::Result<Self> {
        let bytes = store.encode()?;
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        fs::create_dir_all(parent)?;
        let temp = path.with_extension("next");
        let mut options = File::options();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            options.mode(0o600);
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        let mut file = options.open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        // Windows finalizes the write timestamp on close.
        drop(file);
        let modified = fs::metadata(&temp)?.modified()?;
        fs::rename(temp, path)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        // The snapshot is committed. A crash or failed unlink here leaves
        // an obsolete header, which is ignored and replaced on the next write.
        let _ = fs::remove_file(path.with_added_extension("journal"));
        Ok(Self::new(path, &bytes, modified))
    }

    pub fn append(&mut self, store: &Store, delta: &Delta, len: usize) -> io::Result<()> {
        // A journal without the snapshot it belongs to cannot be recovered.
        if fs::metadata(&self.path)?.modified()? != self.base.modified {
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
            *self = Self::checkpoint(store, &self.path)?;
            return Ok(());
        }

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
            file.write_all(&line)?;
            file.sync_all()?;
            #[cfg(unix)]
            if offset == 0 {
                File::open(self.path.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all()?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            // A failed sync may still have left a complete line. Roll it
            // back now. The next save also forces a fresh snapshot.
            let _ = file.set_len(offset).and_then(|()| file.sync_all());
            return Err(error);
        }
        self.offset += line.len();
        self.len = len;
        Ok(())
    }
}
