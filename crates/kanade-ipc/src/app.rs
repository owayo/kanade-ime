// SPDX-License-Identifier: MIT
//! Which application an exclusion from learning names, on Windows.
//!
//! An application is known there by the path of its program, and an update can
//! move that: packaged applications, and many that update themselves, live in
//! a folder named after their version. An exclusion protects the user. It
//! therefore outlives such a move, and one that names a little too much is
//! better than one that names nothing and does not say so. Never compare this
//! way to grant anything.

const SEPARATORS: [char; 2] = ['\\', '/'];

/// Whether `entry`, as the user wrote or chose it, names the program at `path`.
/// Explorer copies a path in quotation marks.
///
/// A full path names that program in every version. Anything else names the
/// end of a path, so `editor.exe`, or `editor` alone, is every program of that
/// name. The extension `.exe` may be left out. A folder is no program.
pub(crate) fn names(entry: &str, path: &str) -> bool {
    let entry = entry.trim_matches('"');
    let (start, wanted) = split(entry);
    let (root, parts) = split(path);
    let full = start.is_some();
    let mut parts = root.into_iter().flatten().chain(parts).rev();
    let mut wanted = start.into_iter().flatten().chain(wanted).rev();
    let (Some(last), Some(program)) = (wanted.next(), parts.next()) else {
        return false;
    };
    let without_extension = || {
        unversioned(last.text)
            .chain(".exe".chars())
            .eq(unversioned(program.text))
    };
    !entry.ends_with(SEPARATORS)
        && !program.fixed
        && (same(last, program) || without_extension())
        && wanted.all(|name| parts.next().is_some_and(|part| same(name, part)))
        && !(full && parts.next().is_some())
}

/// A name in a path. That of a drive, a server or a share is `fixed`: a number
/// with dots in it is the address of a server there, and no version.
#[derive(Clone, Copy)]
struct Name<'a> {
    text: &'a str,
    fixed: bool,
}

/// What a full path starts with, a drive or a server and its share, and the
/// names that follow.
fn split(
    path: &str,
) -> (
    Option<[Name<'_>; 2]>,
    impl DoubleEndedIterator<Item = Name<'_>>,
) {
    let (share, path) = match path.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => (true, share),
            None => (false, rest),
        },
        None => (
            path.starts_with(SEPARATORS) && path[1..].starts_with(SEPARATORS),
            path,
        ),
    };
    let first = |path| -> (&str, &str) {
        let path: &str = str::trim_start_matches(path, SEPARATORS);
        path.split_at(path.find(SEPARATORS).unwrap_or(path.len()))
    };
    let (start, rest) = if share {
        let (server, rest) = first(path);
        let (share, rest) = first(rest);
        (Some([server, share]), rest)
    } else if path.as_bytes().get(1) == Some(&b':') {
        let (drive, rest) = path.split_at(2);
        (Some(["", drive]), rest)
    } else {
        (None, path)
    };
    let names = rest.split(SEPARATORS).filter(|name| !name.is_empty());
    (
        start.map(|names| names.map(|text| Name { text, fixed: true })),
        names.map(|text| Name { text, fixed: false }),
    )
}

/// Whether two names are the same but for case and version.
fn same(first: Name, second: Name) -> bool {
    if first.fixed || second.fixed {
        return lowered(first.text).eq(lowered(second.text));
    }
    let (first, second) = (first.text, second.text);
    match (package(first), package(second)) {
        (Some(first), Some(second)) => {
            lowered(first.0).eq(lowered(second.0)) && lowered(first.1).eq(lowered(second.1))
        }
        _ => unversioned(first).eq(unversioned(second)),
    }
}
/// The name and the publisher of a package, from the folder it is installed
/// in: `<name>_<version>_<architecture>_<resource>_<publisher>`.
fn package(folder: &str) -> Option<(&str, &str)> {
    let mut parts = folder.split('_');
    let (name, version) = (parts.next()?, parts.next()?);
    let (_architecture, _resource) = (parts.next()?, parts.next()?);
    let publisher = parts.next()?;
    let whole = parts.next().is_none()
        && !name.is_empty()
        && version_length(version) == version.len()
        && publisher.len() == 13;
    whole.then_some((name, publisher))
}

/// The characters of a name without regard to case.
fn lowered(name: &str) -> impl Iterator<Item = char> {
    name.chars().flat_map(char::to_lowercase)
}

/// The characters of a name without regard to case, and with one mark in the
/// place of each version.
fn unversioned(mut name: &str) -> impl Iterator<Item = char> {
    std::iter::from_fn(move || {
        let first = name.chars().next()?;
        let version = version_length(name);
        name = &name[version.max(first.len_utf8())..];
        // No path contains the mark.
        Some(if version == 0 { first } else { '\0' })
    })
    .flat_map(char::to_lowercase)
}

/// The length of the version that a name begins with: numbers with dots
/// between them. One number alone is part of the name, as in `vim91`.
fn version_length(name: &str) -> usize {
    let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
    let first = digits(name);
    let mut length = first;
    while first > 0 && name[length..].starts_with('.') {
        match digits(&name[length + 1..]) {
            0 => break,
            more => length += 1 + more,
        }
    }
    if length > first { length } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTES: &str = r"C:\Program Files\Notes\notes.exe";

    #[test]
    fn a_full_path_names_one_program() {
        for entry in [
            NOTES,
            r"c:\PROGRAM FILES\notes\NOTES.EXE",
            "C:/Program Files/Notes/notes.exe",
            r#""C:\Program Files\Notes\notes.exe""#,
            r"\\?\C:\Program Files\Notes\notes.exe",
            r"C:\Program Files\Notes\notes",
        ] {
            assert!(names(entry, NOTES), "{entry}");
        }
        assert!(names(NOTES, r"\\?\C:\Program Files\Notes\notes.exe"));
        for entry in [
            r"D:\Program Files\Notes\notes.exe",
            r"C:\Program Files\Other\notes.exe",
            r"C:\Program Files\Notes\other.exe",
            r"C:\Program Files\Notes\bin\notes.exe",
            r"C:\Notes\notes.exe",
            r"C:\notes.exe",
            r"C:\Program Files\Notes",
            r"C:\Program Files\Notes\notes\",
            r"C:\Program Files\Notes\notes.exe\",
        ] {
            assert!(!names(entry, NOTES), "{entry}");
        }
        assert!(names(
            r"\\server\share\tool.exe",
            r"\\SERVER\share\tool.exe"
        ));
        assert!(names(
            r"\\server\share\tool.exe",
            r"\\?\UNC\server\share\tool.exe"
        ));
        assert!(!names(
            r"\\server\share\tool.exe",
            r"C:\server\share\tool.exe"
        ));
        // The number of a server is no version, nor is that of its share.
        assert!(names(r"\\192.0.2.1\a\tool.exe", r"\\192.0.2.1\A\tool.exe"));
        for other in [r"\\192.0.2.2\a\tool.exe", r"\\192.0.2.1\b\tool.exe"] {
            assert!(!names(r"\\192.0.2.1\a\tool.exe", other), "{other}");
        }
        assert!(!names(r"\\server\1.2\tool.exe", r"\\server\1.3\tool.exe"));
        // The end of a path may reach into its start.
        assert!(names(r"share\tool.exe", r"\\server\share\tool.exe"));
        assert!(names(r"server\share\tool.exe", r"\\server\share\tool.exe"));
        assert!(!names(r"1.2\tool.exe", r"\\server\1.3\tool.exe"));
        assert!(!names("share", r"\\server\share"));
        // Letters outside ASCII have two cases as well.
        assert!(names(r"C:\Ärger\ＥＤＩＴ.exe", r"C:\ärger\ｅｄｉｔ.exe"));
        assert!(names(r"C:\道具\編集.exe", r"C:\道具\編集.exe"));
        assert!(!names(r"C:\道具\編集.exe", r"C:\道具\変換.exe"));
    }

    #[test]
    fn a_version_in_a_path_does_not_matter() {
        for (entry, path) in [
            (
                r"C:\Program Files\WindowsApps\Example.Notes_11.2312.18.0_x64__8wekyb3d8bbwe\Notes\Notes.exe",
                r"C:\Program Files\WindowsApps\Example.Notes_11.2401.26.0_x64__8wekyb3d8bbwe\Notes\Notes.exe",
            ),
            // The new version may be built for another processor.
            (
                r"C:\Program Files\WindowsApps\Example.Player_1.2.3.0_x86__zpdnekdrzrea0\Player.exe",
                r"C:\Program Files\WindowsApps\Example.Player_1.3.0.0_x64__zpdnekdrzrea0\Player.exe",
            ),
            (
                r"C:\Apps\chat\app-4.35.126\chat.exe",
                r"C:\Apps\chat\app-4.36.9\chat.exe",
            ),
            (r"C:\Apps\vim\9.0.2190\vim.exe", r"C:\Apps\vim\9.1\vim.exe"),
            (
                r"C:\Apps\Tool v1.2\tool.exe",
                r"C:\Apps\Tool v1.10\tool.exe",
            ),
            (
                r"C:\Apps\node-v22.1.0-win-x64\node.exe",
                r"C:\Apps\node-v24.0.1-win-x64\node.exe",
            ),
            (r"C:\Portable\notes-1.2.exe", r"C:\Portable\notes-1.3.exe"),
        ] {
            assert!(names(entry, path), "{entry}");
            assert!(names(path, entry), "{path}");
        }
        for (entry, path) in [
            // Another publisher, and another package of the same one.
            (
                r"C:\Program Files\WindowsApps\Example.Notes_1.0.0.0_x64__8wekyb3d8bbwe\Notes.exe",
                r"C:\Program Files\WindowsApps\Example.Notes_1.0.0.0_x64__zpdnekdrzrea0\Notes.exe",
            ),
            (
                r"C:\Program Files\WindowsApps\Example.Notes_1.0.0.0_x64__8wekyb3d8bbwe\Notes.exe",
                r"C:\Program Files\WindowsApps\Example.Other_1.0.0.0_x64__8wekyb3d8bbwe\Notes.exe",
            ),
            // The rest of the name counts, and so does a number of its own.
            (
                r"C:\Apps\chat\app-4.35.126\chat.exe",
                r"C:\Apps\chat\old-4.35.126\chat.exe",
            ),
            (
                r"C:\Apps\chat\app-4.35.126\chat.exe",
                r"C:\Apps\chat\4.35.126\chat.exe",
            ),
            (
                r"C:\Apps\chat\app-4.35.126\chat.exe",
                r"C:\Apps\mail\app-4.35.126\chat.exe",
            ),
            (r"C:\Games\Quiz1\quiz.exe", r"C:\Games\Quiz2\quiz.exe"),
            (r"C:\Apps\vim\9.0\vim.exe", r"C:\Apps\vim\current\vim.exe"),
        ] {
            assert!(!names(entry, path), "{entry}");
        }
    }

    #[test]
    fn a_name_without_a_folder_is_every_program_of_that_name() {
        for entry in [
            "notes.exe",
            "NOTES",
            "\"notes.exe\"",
            r"Notes\notes.exe",
            r"\Notes\notes.exe",
        ] {
            assert!(names(entry, NOTES), "{entry}");
            assert!(names(entry, r"D:\Notes\Notes.exe"), "{entry}");
        }
        for entry in [
            "note",
            "notes.ex",
            "otes.exe",
            "notes.exe.exe",
            r"Other\notes.exe",
            "Notes\\",
        ] {
            assert!(!names(entry, r"C:\Apps\Tool\notes.exe"), "{entry}");
        }
        // An entry that names nothing excludes nothing.
        for entry in ["\"", "\\", "/", r"\\", r"\\?\", "C:", "C:\\"] {
            assert!(!names(entry, NOTES), "{entry}");
        }
        assert!(!names("notes.exe", ""));
    }
}
