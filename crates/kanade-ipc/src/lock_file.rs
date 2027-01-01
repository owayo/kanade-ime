// SPDX-License-Identifier: MIT
//! The files that keep two processes from using the same data.
use std::{fs::File, io, path::Path};

/// Opens the file a lock is taken on, and makes it if there is none.
///
/// Nothing is ever written to such a file, and a lock needs no right to write.
/// One that carries the read-only attribute, or that this user may only read,
/// is therefore opened for reading and locked all the same: the attribute can
/// come with a copy, or from a change to every file of a folder, and it would
/// keep the engine from starting until somebody removed it by hand. It is left
/// as it is.
pub fn open(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).or_else(|refused| match refused.kind() {
        // Without such a file the first refusal says more: none can be made.
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            File::open(path).map_err(|_| refused)
        }
        _ => Err(refused),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn set_read_only(path: &Path, value: bool) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(value);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn a_lock_is_taken_and_excludes_others_whether_or_not_the_file_can_be_written() {
        let folder = std::env::temp_dir().join(format!("kanade-lock-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        let path = folder.join("some.lock");
        // There is none yet: it is made.
        drop(open(&path).unwrap());
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        // The attribute is there from the start, or arrives after the first
        // one has the lock.
        for (before, read_only) in [(false, false), (true, true), (false, true)] {
            set_read_only(&path, before);
            let first = open(&path).unwrap();
            first.try_lock().unwrap();
            set_read_only(&path, read_only);
            let second = open(&path).unwrap();
            assert!(matches!(
                second.try_lock(),
                Err(fs::TryLockError::WouldBlock)
            ));
            // A concurrent fork can briefly hold the open file description
            // after close. Test exclusion and release independently of that race.
            first.unlock().unwrap();
            second.try_lock().unwrap();
            second.unlock().unwrap();
            // The attribute is the user's.
            let after = fs::metadata(&path).unwrap().permissions().readonly();
            assert_eq!(after, read_only);
        }
        set_read_only(&path, false);
        // Where no file can be made, the reason is that and not its absence.
        let missing = open(&folder.join("missing/some.lock")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        fs::remove_dir_all(&folder).unwrap();
    }
}
