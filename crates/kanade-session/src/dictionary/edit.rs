use super::*;
use std::{
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewEntry {
    pub reading: String,
    pub value: String,
    #[serde(default = "noun")]
    pub pos: String,
    #[serde(default)]
    pub comment: String,
}
fn noun() -> String {
    "noun".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Edit {
    Upsert {
        revision: String,
        dictionary_index: Option<u32>,
        entry_index: Option<u32>,
        entry: NewEntry,
    },
    Delete {
        revision: String,
        dictionary_index: u32,
        entry_index: u32,
    },
    CreateDictionary {
        revision: String,
        name: String,
    },
    RenameDictionary {
        revision: String,
        dictionary_index: u32,
        name: String,
    },
    DeleteDictionary {
        revision: String,
        dictionary_index: u32,
    },
}
impl Edit {
    pub fn revision(&self) -> &str {
        match self {
            Self::Upsert { revision, .. }
            | Self::Delete { revision, .. }
            | Self::CreateDictionary { revision, .. }
            | Self::RenameDictionary { revision, .. }
            | Self::DeleteDictionary { revision, .. } => revision,
        }
    }
}

/// Holds the writer lock and an already-synced immutable replacement.
pub struct Prepared {
    personal: PersonalDictionary,
    target: PathBuf,
    /// The revision that the edit was made from, or `None` without a file.
    base: Option<String>,
    staged: PathBuf,
    revision: String,
    published: bool,
    _lock: WriterLock,
}
struct WriterLock(File);
impl Drop for WriterLock {
    fn drop(&mut self) {
        // A concurrent spawn can inherit the open file description until exec.
        // Explicit unlock releases our lock even while that duplicate is open.
        let _ = self.0.unlock();
    }
}
impl Prepared {
    /// The index of the saved words, to be used after the rename.
    pub fn take_index(&mut self) -> PersonalDictionary {
        assert!(self.published);
        std::mem::take(&mut self.personal)
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }
    pub fn published(&self) -> bool {
        self.published
    }
    /// Replaces the file in one atomic rename. Everything else that can fail has
    /// already been done.
    ///
    /// The writer lock keeps out other edits of Kanade, and no other program.
    /// One that restores the file can have put it back meanwhile, or can have
    /// another one in its place. Such a file is not written over: `Conflict`.
    /// Reading it again keeps the time short in which that goes unnoticed.
    pub fn publish(&mut self) -> Result<(), Error> {
        if !self.published {
            let profile = self.target.parent().ok_or(Error::Invalid)?;
            let now = match read_file(profile) {
                Ok(bytes) => bytes.as_deref().map(revision),
                // Whatever this is, it is not what was read.
                Err(Error::Invalid) => return Err(Error::Conflict),
                Err(error) => return Err(error),
            };
            if now != self.base {
                return Err(Error::Conflict);
            }
            std::fs::rename(&self.staged, &self.target)?;
            self.published = true;
        }
        Ok(())
    }
    /// Directory durability belongs on the management thread, after publication.
    pub fn sync_directory(&self) -> Result<(), Error> {
        #[cfg(unix)]
        File::open(self.target.parent().ok_or(Error::Invalid)?)?.sync_all()?;
        Ok(())
    }
}
impl Drop for Prepared {
    fn drop(&mut self) {
        if !self.published {
            let _ = std::fs::remove_file(&self.staged);
        }
    }
}

pub fn prepare(profile: &Path, edit: Edit) -> Result<Prepared, Error> {
    prepare_if(profile, edit, |_| true)
}
/// The same, unless `usable` refuses what is stored now, of which it gets the
/// revision. Nothing was written then.
pub fn prepare_if(
    profile: &Path,
    edit: Edit,
    usable: impl FnOnce(&str) -> bool,
) -> Result<Prepared, Error> {
    std::fs::create_dir_all(profile)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(profile, std::fs::Permissions::from_mode(0o700))?;
    }
    let lock = kanade_ipc::lock_file::open(&profile.join("kanade-dictionary.lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(Error::Busy),
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    let lock = WriterLock(lock);
    let stored = read_file(profile)?;
    let found = stored.is_some();
    let bytes = stored.unwrap_or_default();
    let now = revision(&bytes);
    if !usable(&now) {
        return Err(io::Error::from(io::ErrorKind::NotFound).into());
    }
    let mut storage = decode(&bytes)?;
    if edit.revision() != now {
        return Err(Error::Conflict);
    }
    // prost cannot preserve unknown fields. Never silently discard an extension or
    // an unsupported encoding from an existing dictionary during a known-field edit.
    if storage.version.unwrap_or(0) != 0 || storage.encode_to_vec() != bytes {
        return Err(Error::Unsupported);
    }
    apply(&mut storage, edit)?;
    validate_storage(&storage)?;
    let bytes = storage.encode_to_vec();
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Error::Invalid);
    }
    remove_stale(profile)?;
    let mut options = File::options();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let (staged, mut file) = loop {
        let sequence = SEQUENCE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| Error::Invalid)?;
        let path = profile.join(format!(
            "kanade-dictionary-{}-{sequence}.next",
            std::process::id()
        ));
        match options.open(&path) {
            Ok(file) => break (path, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let prepared = Prepared {
        personal: PersonalDictionary::index(storage),
        target: profile.join("user_dictionary.db"),
        base: found.then_some(now),
        staged,
        revision: revision(&bytes),
        published: false,
        _lock: lock,
    };
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    Ok(prepared)
}

fn remove_stale(profile: &Path) -> Result<(), Error> {
    for entry in std::fs::read_dir(profile)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name
            .to_str()
            .and_then(|s| s.strip_prefix("kanade-dictionary-"))
            .and_then(|s| s.strip_suffix(".next"))
        else {
            continue;
        };
        if name.split_once('-').is_some_and(|(pid, sequence)| {
            pid.parse::<u32>().is_ok() && sequence.parse::<u64>().is_ok()
        }) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}
fn text(value: &str, required: bool) -> Result<(), Error> {
    if (required && value.trim().is_empty())
        || value.len() > 300
        || value.chars().any(char::is_control)
    {
        return Err(Error::Invalid);
    }
    Ok(())
}
// Mozc's UserDictionary::AddEntry applies NormalizeReading and then
// NormalizeVoicedSoundMark. Only comparisons use this form, never storage.
pub(super) fn normalized_reading(reading: &str) -> impl Iterator<Item = char> {
    // U+FF61..=U+FF9F, with the katakana-to-hiragana step folded in.
    const KANA: [char; 63] = [
        '。', '「', '」', '、', '・', 'を', 'ぁ', 'ぃ', 'ぅ', 'ぇ', 'ぉ', 'ゃ', 'ゅ', 'ょ', 'っ',
        'ー', 'あ', 'い', 'う', 'え', 'お', 'か', 'き', 'く', 'け', 'こ', 'さ', 'し', 'す', 'せ',
        'そ', 'た', 'ち', 'つ', 'て', 'と', 'な', 'に', 'ぬ', 'ね', 'の', 'は', 'ひ', 'ふ', 'へ',
        'ほ', 'ま', 'み', 'む', 'め', 'も', 'や', 'ゆ', 'よ', 'ら', 'り', 'る', 'れ', 'ろ', 'わ',
        'ん', '゛', '゜',
    ];
    let mut chars = reading.chars().peekable();
    std::iter::from_fn(move || {
        let c = chars.next()?;
        Some(match c {
            'う' | 'ウ' | 'ｳ' if chars.next_if(|&mark| matches!(mark, '゛' | 'ﾞ')).is_some() => {
                'ゔ'
            }
            '｡'..='ﾟ' => {
                let kana = KANA[c as usize - '｡' as usize];
                match c {
                    'ｶ'..='ﾄ' | 'ﾊ'..='ﾎ' if chars.next_if_eq(&'ﾞ').is_some() => {
                        char::from_u32(kana as u32 + 1).unwrap()
                    }
                    'ﾊ'..='ﾎ' if chars.next_if_eq(&'ﾟ').is_some() => {
                        char::from_u32(kana as u32 + 2).unwrap()
                    }
                    _ => kana,
                }
            }
            'ァ'..='ヴ' => char::from_u32(c as u32 - 0x60).unwrap(),
            // fullwidthascii-halfwidthascii.tsv uses these punctuation variants.
            '　' => ' ',
            '”' => '"',
            '’' => '\'',
            '−' => '-',
            '￥' => '\\',
            '〜' => '~',
            '＂' | '＇' | '－' | '＼' | '～' => c,
            '！'..='～' => char::from_u32(c as u32 - 0xfee0).unwrap(),
            _ => c,
        })
    })
}
fn upsert_entry(
    dictionary: &mut pb::UserDictionary,
    entry_index: Option<u32>,
    entry: NewEntry,
) -> Result<(), Error> {
    text(&entry.reading, true)?;
    text(&entry.value, true)?;
    text(&entry.comment, false)?;
    if !entry.reading.chars().all(|c| c.is_ascii_graphic()
        || matches!(c, 'ぁ'..='ゖ' | '゙'..='゜' | 'ァ'..='ヺ' | '・' | 'ー' | '、' | '。' | '「'..='』' | '〜' | '！'..='～' | '｡'..='ﾟ')) {
        return Err(Error::Invalid);
    }
    let pos = pb::user_dictionary::PosType::from_str_name(&entry.pos.to_ascii_uppercase())
        .ok_or(Error::Invalid)?;
    if pos == pb::user_dictionary::PosType::NoPos {
        return Err(Error::Invalid);
    }
    let same_word = |old: &pb::user_dictionary::Entry| {
        old.pos == Some(pos as i32)
            && old.value() == entry.value
            && normalized_reading(old.key()).eq(normalized_reading(&entry.reading))
    };
    let entries = &mut dictionary.entries;
    let target = if let Some(index) = entry_index {
        let index = index as usize;
        let current = entries.get(index).ok_or(Error::Invalid)?;
        // An existing duplicate can still change its comment or reading style.
        if !same_word(current) && entries.iter().any(same_word) {
            return Err(Error::Invalid);
        }
        &mut entries[index]
    } else if let Some(old) = entries.iter_mut().find(|old| same_word(old)) {
        old.comment = Some(entry.comment);
        return Ok(());
    } else {
        entries.push_mut(Default::default())
    };
    target.key = Some(entry.reading);
    target.value = Some(entry.value);
    target.pos = Some(pos as i32);
    target.comment = Some(entry.comment);
    Ok(())
}
fn check_name(
    storage: &pb::UserDictionaryStorage,
    name: &str,
    current: Option<&str>,
) -> Result<(), Error> {
    text(name, true)?;
    if current != Some(name) && storage.dictionaries.iter().any(|d| d.name() == name) {
        return Err(Error::Invalid);
    }
    Ok(())
}
fn create(storage: &mut pb::UserDictionaryStorage, name: String) -> Result<usize, Error> {
    check_name(storage, &name, None)?;
    if storage.dictionaries.len() >= 100 {
        return Err(Error::Invalid);
    }
    let id = storage
        .dictionaries
        .iter()
        .filter_map(|d| d.id)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(Error::Invalid)?;
    storage.dictionaries.push(pb::UserDictionary {
        id: Some(id),
        name: Some(name),
        entries: vec![],
    });
    Ok(storage.dictionaries.len() - 1)
}
fn apply(storage: &mut pb::UserDictionaryStorage, edit: Edit) -> Result<(), Error> {
    match edit {
        Edit::Upsert {
            dictionary_index,
            entry_index,
            entry,
            ..
        } => {
            let index = match dictionary_index {
                Some(index) => index as usize,
                None if entry_index.is_some() => return Err(Error::Invalid),
                None => match storage
                    .dictionaries
                    .iter()
                    .position(|d| d.name.as_deref() == Some("Kanade 手動登録"))
                {
                    Some(index) => index,
                    None => create(storage, "Kanade 手動登録".into())?,
                },
            };
            let dictionary = storage.dictionaries.get_mut(index).ok_or(Error::Invalid)?;
            upsert_entry(dictionary, entry_index, entry)?;
        }
        Edit::Delete {
            dictionary_index,
            entry_index,
            ..
        } => {
            let dictionary = storage
                .dictionaries
                .get_mut(dictionary_index as usize)
                .ok_or(Error::Invalid)?;
            if entry_index as usize >= dictionary.entries.len() {
                return Err(Error::Invalid);
            }
            dictionary.entries.remove(entry_index as usize);
        }
        Edit::CreateDictionary { name, .. } => {
            create(storage, name)?;
        }
        Edit::RenameDictionary {
            dictionary_index,
            name,
            ..
        } => {
            let index = dictionary_index as usize;
            let current = storage.dictionaries.get(index).ok_or(Error::Invalid)?;
            check_name(storage, &name, current.name.as_deref())?;
            storage.dictionaries[index].name = Some(name);
        }
        Edit::DeleteDictionary {
            dictionary_index, ..
        } => {
            if dictionary_index as usize >= storage.dictionaries.len() {
                return Err(Error::Invalid);
            }
            storage.dictionaries.remove(dictionary_index as usize);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry() -> NewEntry {
        NewEntry {
            reading: "かなで".into(),
            value: "KanadeFixture".into(),
            pos: "noun".into(),
            comment: String::new(),
        }
    }
    fn upsert(revision: String) -> Edit {
        Edit::Upsert {
            revision,
            dictionary_index: None,
            entry_index: None,
            entry: entry(),
        }
    }
    fn commit(profile: &Path, edit: Edit) -> Page {
        let mut prepared = prepare(profile, edit).unwrap();
        prepared.publish().unwrap();
        prepared.sync_directory().unwrap();
        assert!(prepared.published());
        let result = read(profile, 0).unwrap();
        assert_eq!(result.revision, prepared.revision());
        result
    }
    fn word(page: &Page, index: Option<u32>, reading: &str, comment: &str) -> Edit {
        Edit::Upsert {
            revision: page.revision.clone(),
            dictionary_index: Some(0),
            entry_index: index,
            entry: NewEntry {
                reading: reading.into(),
                comment: comment.into(),
                ..entry()
            },
        }
    }
    fn assert_rejected(profile: &Path, edit: Edit) {
        let path = profile.join("user_dictionary.db");
        let original = std::fs::read(&path).unwrap();
        assert!(matches!(prepare(profile, edit), Err(Error::Invalid)));
        assert_eq!(std::fs::read(path).unwrap(), original);
    }
    #[test]
    fn equivalent_readings_update_only_the_first_comment_and_keep_the_stored_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let mut page = commit(profile, upsert(read(profile, 0).unwrap().revision));
        for (reading, comment) in [("カナデ", "first"), ("ｶﾅﾃﾞ", "second")] {
            page = commit(profile, word(&page, None, reading, comment));
            assert_eq!(page.total, 1);
            assert_eq!(page.entries[0].reading, "かなで");
            assert_eq!(page.entries[0].comment, comment);
        }

        let mixed = "ｳﾞｧﾝﾊﾟｲｱ･Ａ１〜";
        page = commit(profile, word(&page, None, mixed, ""));
        page = commit(profile, word(&page, None, "う゛ぁんぱいあ・A1~", "updated"));
        assert_eq!(page.total, 2);
        assert_eq!(page.entries[1].reading, mixed);
        assert_eq!(page.entries[1].comment, "updated");
        assert_rejected(profile, word(&page, Some(1), "ｶﾅﾃﾞ", "collision"));
    }
    #[test]
    fn reading_comparisons_follow_mozc_punctuation_and_voicing_rules() {
        for (input, expected) in [
            ("｡｢｣､･ｰｦﾞﾜﾞ", "。「」、・ーを゛わ゛"),
            ("ｶﾞｻﾞﾁﾞﾂﾞﾎﾞﾍﾟｳﾞヴう゛", "がざぢづぼぺゔゔゔ"),
            ("Ａａ０１＠＆＝｜”’−￥〜", "Aa01@&=|\"'-\\~"),
            ("＂＇－＼～ヵヶか゛", "＂＇－＼～ヵヶか゛"),
        ] {
            assert_eq!(normalized_reading(input).collect::<String>(), expected);
        }
    }
    #[test]
    fn equivalent_readings_with_distinct_spellings_or_parts_of_speech_are_kept() {
        let mut dictionary = pb::UserDictionary::default();
        upsert_entry(&mut dictionary, None, entry()).unwrap();
        let mut other = entry();
        other.reading = "カナデ".into();
        other.value = "Other".into();
        upsert_entry(&mut dictionary, None, other).unwrap();
        let mut proper = entry();
        proper.reading = "ｶﾅﾃﾞ".into();
        proper.pos = "proper_noun".into();
        upsert_entry(&mut dictionary, None, proper).unwrap();
        assert_eq!(dictionary.entries.len(), 3);
    }
    #[test]
    fn dictionary_names_must_be_unique_on_creation_and_rename() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        let first = commit(profile, upsert(read(profile, 0).unwrap().revision));
        let create = |revision| Edit::CreateDictionary {
            revision,
            name: "Second".into(),
        };
        let page = commit(profile, create(first.revision));
        assert_rejected(profile, create(page.revision.clone()));
        assert_rejected(
            profile,
            Edit::RenameDictionary {
                revision: page.revision.clone(),
                dictionary_index: 0,
                name: "Second".into(),
            },
        );
        let unchanged = commit(
            profile,
            Edit::RenameDictionary {
                revision: page.revision.clone(),
                dictionary_index: 1,
                name: "Second".into(),
            },
        );
        assert_eq!(unchanged, page);
    }
    #[test]
    fn legacy_duplicates_remain_individually_editable_and_deletable() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        commit(profile, upsert(read(profile, 0).unwrap().revision));
        let (_, mut storage) = load(profile).unwrap();
        let mut duplicate = storage.dictionaries[0].entries[0].clone();
        duplicate.key = Some("カナデ".into());
        storage.dictionaries[0].entries.push(duplicate);
        for id in [2, 3] {
            storage.dictionaries.push(pb::UserDictionary {
                id: Some(id),
                name: storage.dictionaries[0].name.clone(),
                entries: vec![],
            });
        }
        std::fs::write(profile.join("user_dictionary.db"), storage.encode_to_vec()).unwrap();
        let page = read(profile, 0).unwrap();
        let page = commit(profile, word(&page, None, "ｶﾅﾃﾞ", "first"));
        let page = commit(profile, word(&page, Some(1), "ｶﾅﾃﾞ", "second"));
        assert_eq!(page.total, 2);
        assert_eq!(page.entries[0].comment, "first");
        assert_eq!(page.entries[1].comment, "second");
        assert_eq!(page.entries[1].reading, "ｶﾅﾃﾞ");
        let page = commit(
            profile,
            Edit::Delete {
                revision: page.revision,
                dictionary_index: 0,
                entry_index: 0,
            },
        );
        assert_eq!(page.total, 1);
        assert_eq!(page.entries[0].comment, "second");
        let page = commit(
            profile,
            Edit::RenameDictionary {
                revision: page.revision,
                dictionary_index: 1,
                name: page.dictionaries[1].name.clone(),
            },
        );
        let page = commit(
            profile,
            Edit::RenameDictionary {
                revision: page.revision,
                dictionary_index: 2,
                name: "Renamed".into(),
            },
        );
        let page = commit(
            profile,
            Edit::DeleteDictionary {
                revision: page.revision,
                dictionary_index: 1,
            },
        );
        assert_eq!(page.dictionaries.len(), 2);
        assert_eq!(page.dictionaries[1].name, "Renamed");
        assert_eq!(page.total, 1);
    }
    #[test]
    fn cancellation_conflicts_and_writer_lock_leave_the_published_file_unchanged() {
        let profile = tempfile::tempdir().unwrap();
        let before = read(profile.path(), 0).unwrap();
        let pending = prepare(profile.path(), upsert(before.revision.clone())).unwrap();
        assert!(!pending.published());
        assert_eq!(read(profile.path(), 0).unwrap().revision, before.revision);
        assert!(matches!(
            prepare(profile.path(), upsert(before.revision.clone())),
            Err(Error::Busy)
        ));
        drop(pending);
        assert!(!profile.path().join("user_dictionary.db").exists());
        let after = commit(profile.path(), upsert(before.revision.clone()));
        assert_eq!(after.total, 1);
        assert!(matches!(
            prepare(profile.path(), upsert(before.revision)),
            Err(Error::Conflict)
        ));
        assert_eq!(read(profile.path(), 0).unwrap(), after);
        let repeated = commit(profile.path(), upsert(after.revision.clone()));
        assert_eq!(repeated.total, 1);
        assert_eq!(repeated.revision, after.revision);
    }
    #[test]
    fn an_edit_never_takes_the_place_of_a_file_that_came_after_it_was_prepared() {
        let folder = tempfile::tempdir().unwrap();
        let profile = folder.path();
        let path = profile.join("user_dictionary.db");
        let aside = profile.join("aside");
        let page = commit(profile, upsert(read(profile, 0).unwrap().revision));
        let original = std::fs::read(&path).unwrap();
        let refused = |mut pending: Prepared| {
            let now = std::fs::read(&path).ok();
            assert!(matches!(pending.publish(), Err(Error::Conflict)));
            assert!(!pending.published());
            let staged = pending.staged.clone();
            assert!(staged.exists());
            drop(pending);
            assert!(!staged.exists());
            assert_eq!(std::fs::read(&path).ok(), now);
        };
        // Whoever replaces the file has taken it away, and brings it back.
        std::fs::rename(&path, &aside).unwrap();
        let pending = prepare(profile, upsert(EMPTY_REVISION.into())).unwrap();
        std::fs::rename(&aside, &path).unwrap();
        refused(pending);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        // Another file is in its place, or none yet.
        let other = word(&page, Some(0), "かなで", "other");
        let pending = prepare(profile, other.clone()).unwrap();
        std::fs::remove_file(&path).unwrap();
        refused(pending);
        std::fs::write(&path, &original).unwrap();
        let pending = prepare(profile, other.clone()).unwrap();
        let (_, mut storage) = load(profile).unwrap();
        // As long as the one before, and as old.
        let kept = std::fs::metadata(&path).unwrap().modified().unwrap();
        storage.dictionaries[0].entries[0].value = Some("KanadeFixturE".into());
        let replacement = storage.encode_to_vec();
        assert_eq!(replacement.len(), original.len());
        std::fs::write(&path, replacement).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(kept).unwrap();
        refused(pending);
        // What is there is no dictionary at all.
        std::fs::write(&path, &original).unwrap();
        let pending = prepare(profile, other.clone()).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        refused(pending);
        std::fs::remove_dir(&path).unwrap();
        // A file that stays as it was is replaced, whatever else is done in
        // its folder.
        std::fs::write(&path, &original).unwrap();
        let mut pending = prepare(profile, other).unwrap();
        std::fs::write(&aside, "").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), original);
        pending.publish().unwrap();
        assert_eq!(read(profile, 0).unwrap().entries[0].comment, "other");
    }
    /// The attribute can come with a copy of the profile. Nothing is written to
    /// the lock, so it neither stops an edit nor lets a second one in.
    #[test]
    fn a_read_only_writer_lock_still_admits_one_edit_at_a_time() {
        let folder = tempfile::tempdir().unwrap();
        let profile = folder.path();
        let page = commit(profile, upsert(read(profile, 0).unwrap().revision));
        let lock = profile.join("kanade-dictionary.lock");
        let set_read_only = |value| {
            let mut permissions = std::fs::metadata(&lock).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(value);
            std::fs::set_permissions(&lock, permissions).unwrap();
        };
        set_read_only(true);
        let pending = prepare(profile, word(&page, Some(0), "かなで", "first")).unwrap();
        assert!(matches!(
            prepare(profile, word(&page, Some(0), "かなで", "second")),
            Err(Error::Busy)
        ));
        drop(pending);
        let page = commit(profile, word(&page, Some(0), "かなで", "third"));
        assert_eq!(page.entries[0].comment, "third");
        assert!(std::fs::metadata(&lock).unwrap().permissions().readonly());
        // Windows removes no folder that holds a read-only file.
        set_read_only(false);
    }
    #[test]
    fn entry_and_dictionary_edits_preserve_unedited_locale_and_metadata() {
        let profile = tempfile::tempdir().unwrap();
        let initial = commit(
            profile.path(),
            upsert(read(profile.path(), 0).unwrap().revision),
        );
        let (_, mut storage) = load(profile.path()).unwrap();
        storage.dictionaries[0].entries[0].locale = Some("ja".into());
        std::fs::write(
            profile.path().join("user_dictionary.db"),
            storage.encode_to_vec(),
        )
        .unwrap();
        let mut new = entry();
        new.value = "UpdatedFixture".into();
        let updated = commit(
            profile.path(),
            Edit::Upsert {
                revision: read(profile.path(), 0).unwrap().revision,
                dictionary_index: Some(0),
                entry_index: Some(0),
                entry: new,
            },
        );
        assert_eq!(updated.total, initial.total);
        let (_, storage) = load(profile.path()).unwrap();
        assert_eq!(storage.dictionaries[0].id, Some(1));
        assert_eq!(
            storage.dictionaries[0].entries[0].locale.as_deref(),
            Some("ja")
        );
        let created = commit(
            profile.path(),
            Edit::CreateDictionary {
                revision: updated.revision,
                name: "Second".into(),
            },
        );
        assert_eq!(created.dictionaries.len(), 2);
        let renamed = commit(
            profile.path(),
            Edit::RenameDictionary {
                revision: created.revision,
                dictionary_index: 1,
                name: "Renamed".into(),
            },
        );
        assert_eq!(renamed.dictionaries[1].name, "Renamed");
        let deleted = commit(
            profile.path(),
            Edit::Delete {
                revision: renamed.revision,
                dictionary_index: 0,
                entry_index: 0,
            },
        );
        assert_eq!(deleted.total, 0);
        let removed = commit(
            profile.path(),
            Edit::DeleteDictionary {
                revision: deleted.revision,
                dictionary_index: 1,
            },
        );
        assert_eq!(removed.dictionaries.len(), 1);
    }
    #[test]
    fn unsupported_fields_and_invalid_words_are_not_rewritten() {
        let profile = tempfile::tempdir().unwrap();
        let current = commit(
            profile.path(),
            upsert(read(profile.path(), 0).unwrap().revision),
        );
        let path = profile.path().join("user_dictionary.db");
        let original = std::fs::read(&path).unwrap();
        let mut unknown = original.clone();
        unknown.extend_from_slice(&[0xa0, 0x06, 0x01]); // Unknown storage field 100.
        std::fs::write(&path, &unknown).unwrap();
        assert!(matches!(
            prepare(
                profile.path(),
                upsert(read(profile.path(), 0).unwrap().revision)
            ),
            Err(Error::Unsupported)
        ));
        assert!(std::fs::read(&path).unwrap() == unknown);
        std::fs::write(&path, &original).unwrap();
        for (reading, value, pos) in [
            ("漢字", "Fixture", "noun"),
            ("かな", "bad\nvalue", "noun"),
            ("かな", "Fixture", "invalid"),
            ("かな", "Fixture", "no_pos"),
        ] {
            let edit = Edit::Upsert {
                revision: current.revision.clone(),
                dictionary_index: Some(0),
                entry_index: None,
                entry: NewEntry {
                    reading: reading.into(),
                    value: value.into(),
                    pos: pos.into(),
                    comment: String::new(),
                },
            };
            assert!(matches!(prepare(profile.path(), edit), Err(Error::Invalid)));
            assert!(std::fs::read(&path).unwrap() == original);
        }
    }
    #[test]
    #[cfg(unix)]
    fn closing_a_writer_unlocks_even_if_a_spawn_inherited_its_file_description() {
        let profile = tempfile::tempdir().unwrap();
        let edit = upsert(read(profile.path(), 0).unwrap().revision);
        let pending = prepare(profile.path(), edit.clone()).unwrap();
        // dup models the open file description inherited between fork and exec.
        let inherited = pending._lock.0.try_clone().unwrap();
        drop(pending);
        assert!(prepare(profile.path(), edit).is_ok());
        drop(inherited);
    }
}
