use kanade_session::{
    InputSettings, NumpadCharacterForm, PunctuationMethod, SpaceCharacterForm, SuggestionSettings,
    SymbolMethod,
};
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};
/// Earlier versions reject unknown keys. Keep default-valued input settings
/// out of the file so it stays readable until a new setting is changed.
/// Management sends defaults too, so a setting can be changed back.
const OMITTED_AT_DEFAULT: &[&str] = &[
    "live_delay_ms",
    "live_min_chars",
    "space_character_form",
    "numpad_character_form",
    "punctuation_method",
    "symbol_method",
    "use_history_suggest",
    "use_dictionary_suggest",
    "suggestions_size",
];
/// The complete flat JSON shape accepted by the settings UI before it could
/// name the fields it understands. New settings are negotiated individually.
const LEGACY_FIELDS: &[&str] = &[
    "learning_excluded_apps",
    "learning",
    "live_conversion",
    "llm",
    "writing_assistance",
    "project_dictionary",
    "calculated_dates",
    "emoji_dictionary",
    "page_size",
    "font_size",
    "punctuation_commit",
];

pub type SettingsFields = serde_json::Map<String, serde_json::Value>;

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SettingsQuery {
    pub fields: Vec<String>,
}
impl SettingsQuery {
    pub fn all() -> serde_json::Result<Self> {
        Ok(Self {
            fields: Config::default()
                .fields()?
                .into_iter()
                .map(|(name, _)| name)
                .collect(),
        })
    }
    pub fn select(&self, config: &Config) -> serde_json::Result<SettingsFields> {
        let mut fields = config.fields()?;
        fields
            .retain(|name, _| LEGACY_FIELDS.contains(&name.as_str()) || self.fields.contains(name));
        Ok(fields)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub learning_excluded_apps: Vec<String>,
    /// The programs that exclusions lead to through a link or a short name,
    /// by which the system knows them once they run. Not a setting: found
    /// when the settings take force, by `follow_links`.
    #[serde(skip)]
    pub excluded_programs: Vec<String>,
    pub learning: bool,
    pub live_conversion: bool,
    pub live_delay_ms: u32,
    pub live_min_chars: u32,
    pub llm: bool,
    pub writing_assistance: bool,
    pub project_dictionary: bool,
    pub calculated_dates: bool,
    pub emoji_dictionary: bool,
    pub page_size: u32,
    pub font_size: f32,
    pub punctuation_commit: bool,
    /// The width of a Space typed while nothing is composed.
    pub space_character_form: SpaceCharacterForm,
    /// How digits and arithmetic operators on the physical keypad are entered.
    pub numpad_character_form: NumpadCharacterForm,
    /// What `,` and `.` type.
    pub punctuation_method: PunctuationMethod,
    /// What `[`, `]` and `/` type.
    pub symbol_method: SymbolMethod,
    /// Use and update Mozc's prediction history for suggestions.
    pub use_history_suggest: bool,
    /// Offer suggestions from Mozc's system dictionary while composing.
    pub use_dictionary_suggest: bool,
    /// Maximum number of suggestions displayed before conversion.
    pub suggestions_size: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LearningExclusionsEdit {
    pub previous: Vec<String>,
    pub apps: Vec<String>,
}
impl LearningExclusionsEdit {
    pub fn apply(&self, current: &Config) -> io::Result<Config> {
        if current.learning_excluded_apps != self.previous {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        if self.apps.len() > 64
            || self.apps.iter().any(|app| {
                app.is_empty()
                    || app.len() > 512
                    || app.trim() != app
                    || app.chars().any(char::is_control)
            })
            || self
                .apps
                .iter()
                .enumerate()
                .any(|(i, app)| self.apps[..i].contains(app))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut settings = current.clone();
        settings.learning_excluded_apps.clone_from(&self.apps);
        settings.validate()?;
        Ok(settings)
    }
}

impl Default for Config {
    fn default() -> Self {
        let suggestions = SuggestionSettings::default();
        Self {
            learning_excluded_apps: vec![],
            excluded_programs: vec![],
            learning: true,
            live_conversion: false,
            live_delay_ms: 300,
            live_min_chars: 3,
            llm: false,
            writing_assistance: false,
            project_dictionary: false,
            calculated_dates: true,
            emoji_dictionary: true,
            page_size: kanade_ipc::PAGE_SIZE as u32,
            font_size: 17.0,
            punctuation_commit: false,
            // An idle Space went to the application before there was a
            // choice, and punctuation and symbols were the upstream defaults.
            space_character_form: SpaceCharacterForm::HalfWidth,
            numpad_character_form: NumpadCharacterForm::PlatformDefault,
            punctuation_method: PunctuationMethod::ToutenKuten,
            symbol_method: SymbolMethod::CornerBracketMiddleDot,
            use_history_suggest: suggestions.history,
            use_dictionary_suggest: suggestions.dictionary,
            suggestions_size: suggestions.size,
        }
    }
}
impl Config {
    pub fn fields(&self) -> serde_json::Result<SettingsFields> {
        serde_json::from_value(serde_json::to_value(self)?)
    }
    /// A full replacement keeps the original defaults for omitted legacy
    /// settings. Fields added later are preserved unless present in the write.
    pub(crate) fn replace(&self, mut fields: SettingsFields) -> serde_json::Result<Self> {
        for (name, value) in self.fields()? {
            if !LEGACY_FIELDS.contains(&name.as_str()) {
                fields.entry(name).or_insert(value);
            }
        }
        serde_json::from_value(serde_json::Value::Object(fields))
    }
    /// What the engine uses while its settings file exists but cannot be read.
    /// The file may say that a feature is off, so every feature a user
    /// switches stays off rather than taking its default. Learning off also
    /// keeps Mozc from learning. The candidate count and the text size, which
    /// switch nothing on, keep their defaults. The space, punctuation and
    /// symbol settings also keep their defaults.
    pub fn unreadable() -> Self {
        Self {
            learning: false,
            llm: false,
            project_dictionary: false,
            calculated_dates: false,
            emoji_dictionary: false,
            punctuation_commit: false,
            use_history_suggest: false,
            use_dictionary_suggest: false,
            ..Self::default()
        }
    }
    pub fn learning_allowed(&self, app: &str) -> bool {
        self.learning
            && kanade_ipc::learning_app_allowed(app, &self.learning_excluded_apps)
            && !kanade_ipc::learning_app_excluded(app, &self.excluded_programs)
    }
    /// Whether an exclusion names the program of a process, or leads to it.
    pub fn learning_excluded(&self, program: &str) -> bool {
        kanade_ipc::learning_app_excluded(program, &self.learning_excluded_apps)
            || kanade_ipc::learning_app_excluded(program, &self.excluded_programs)
    }
    /// The exclusions as the user made them, and the programs they lead to.
    pub fn exclusions(&self) -> impl Iterator<Item = &String> {
        self.learning_excluded_apps
            .iter()
            .chain(&self.excluded_programs)
    }
    /// Finds the programs that exclusions lead to through a link or a short
    /// name. This reads the disk and is not for the thread that takes keys. A
    /// link that leads to a share which does not answer is not waited for: its
    /// entry then holds for the path as written.
    pub fn follow_links(mut self) -> Self {
        self.excluded_programs.clear();
        #[cfg(windows)]
        if !self.learning_excluded_apps.is_empty() {
            let entries = self.learning_excluded_apps.clone();
            let (found, programs) = std::sync::mpsc::sync_channel(1);
            std::thread::spawn(move || {
                let linked = |entry: &String| kanade_ipc::windows::linked_program(entry);
                let _ = found.send(entries.iter().filter_map(linked).collect());
            });
            let patience = std::time::Duration::from_secs(1);
            self.excluded_programs = programs.recv_timeout(patience).unwrap_or_default();
        }
        self
    }
    /// Input and suggestion settings that the conversion worker must apply.
    pub fn input(&self) -> InputSettings {
        InputSettings {
            space: self.space_character_form,
            numpad: self.numpad_character_form,
            punctuation: self.punctuation_method,
            symbols: self.symbol_method,
            suggestions: SuggestionSettings {
                history: self.use_history_suggest,
                dictionary: self.use_dictionary_suggest,
                size: self.suggestions_size,
            },
        }
    }
    pub fn validate(&self) -> io::Result<()> {
        // `llm` is accepted here; administration additionally requires a
        // qualified model and runtime before it can be switched on.
        if self.writing_assistance {
            return Err(io::ErrorKind::Unsupported.into());
        }
        if !(12.0..=40.0).contains(&self.font_size)
            || !(100..=1000).contains(&self.live_delay_ms)
            || !(2..=10).contains(&self.live_min_chars)
            || !(1..=9).contains(&self.page_size)
            || !(1..=9).contains(&self.suggestions_size)
            || self.learning_excluded_apps.len() > 64
            || self
                .learning_excluded_apps
                .iter()
                .any(|app| !kanade_ipc::learning_app_allowed(app, &[]))
            || self
                .learning_excluded_apps
                .iter()
                .enumerate()
                .any(|(i, app)| self.learning_excluded_apps[..i].contains(app))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(())
    }
    pub fn save(&self, path: &Path) -> io::Result<()> {
        self.validate()?;
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(parent)?;
        let temp = path.with_extension("next");
        let invalid = |_| io::Error::from(io::ErrorKind::InvalidInput);
        let mut stored = toml::Table::try_from(self).map_err(invalid)?;
        let defaults = toml::Table::try_from(Self::default()).map_err(invalid)?;
        for &key in OMITTED_AT_DEFAULT {
            if stored.get(key) == defaults.get(key) {
                stored.remove(key);
            }
        }
        let data = toml::to_string_pretty(&stored).map_err(|_| io::ErrorKind::InvalidInput)?;
        let mut options = std::fs::File::options();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        std::io::Write::write_all(&mut file, data.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(temp, path)?;
        Ok(())
    }
    /// The saved settings. A first start has no file, and the defaults.
    pub fn load(path: &Path) -> io::Result<Self> {
        Self::read(path).map(Option::unwrap_or_default)
    }
    /// The saved settings, or `None` where there is no file. `InvalidData`
    /// says that the file was read and that its contents cannot be used; any
    /// other error says nothing about them.
    pub fn read(path: &Path) -> io::Result<Option<Self>> {
        match std::fs::read_to_string(path) {
            Ok(data) => {
                let mut table: toml::Table =
                    toml::from_str(&data).map_err(|_| io::ErrorKind::InvalidData)?;
                // The former allowlist is not an exclusion list. Retire it on
                // load; all other settings and explicit new exclusions survive.
                if let Some(legacy) = table.remove("learning_apps") {
                    let apps = legacy.as_array().ok_or(io::ErrorKind::InvalidData)?;
                    if apps.len() > 64
                        || apps
                            .iter()
                            .any(|app| app.as_str().is_none_or(|s| s.len() > 512))
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                }
                let config: Self = table.try_into().map_err(|_| io::ErrorKind::InvalidData)?;
                config.validate().map_err(|_| io::ErrorKind::InvalidData)?;
                Ok(Some(config))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}
/// The pipe this engine listens on. `KANADE_INSTANCE` names an isolated
/// instance, which a test or development engine sets together with its own
/// data directory. Frontends never read it: they reach the installed engine.
#[cfg(windows)]
pub fn endpoint() -> io::Result<String> {
    match std::env::var("KANADE_INSTANCE") {
        Ok(label) => kanade_ipc::windows::instance_endpoint(&label),
        Err(std::env::VarError::NotPresent) => kanade_ipc::windows::endpoint(),
        Err(std::env::VarError::NotUnicode(_)) => Err(io::ErrorKind::InvalidInput.into()),
    }
}
/// Where the engine and its supervisor record what happens to them, in a data
/// directory.
pub fn log_directory(data: &Path) -> PathBuf {
    data.join("logs")
}
/// Whether the engine could make a file in this data directory, or in the
/// folder that would hold it where there is none yet. The file this is tried
/// with is gone once it is closed, so nothing is left of it.
pub fn check_writable(data: &Path) -> io::Result<()> {
    let data = std::path::absolute(data)?;
    let folder = data.ancestors().find(|folder| folder.exists());
    tempfile::tempfile_in(folder.ok_or(io::ErrorKind::NotFound)?).map(drop)
}
pub fn data_directory() -> io::Result<PathBuf> {
    if let Some(path) = std::env::var_os("KANADE_DATA_DIR") {
        return Ok(path.into());
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(|p| PathBuf::from(p).join("Library/Application Support/kanade-ime"))
            .ok_or(io::ErrorKind::NotFound.into())
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(|p| PathBuf::from(p).join("kanade-ime"))
            .ok_or(io::ErrorKind::NotFound.into())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")))
            .map(|p| p.join("kanade-ime"))
            .ok_or(io::ErrorKind::NotFound.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_learning_and_legacy_allowlists_use_exclusions() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.toml");
        for old in ["[]", "[\"com.apple.TextEdit\"]", "[\"com.example.Editor\"]"] {
            std::fs::write(&path, format!("learning_apps = {old}\nfont_size = 24.0\n")).unwrap();
            let config = Config::load(&path).unwrap();
            assert!(config.learning_allowed("com.example.Editor"));
            assert!(config.learning_allowed("com.example.Other"));
            assert!(config.learning_allowed("com.apple.TextEdit"));
            assert!(config.learning_excluded_apps.is_empty());
            assert_eq!(config.font_size, 24.0);
            config.save(&path).unwrap();
            let saved: toml::Table =
                toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert!(!saved.contains_key("learning_apps"));
        }
        std::fs::write(&path, "learning_apps = [\"com.apple.TextEdit\"]\nlearning = false\nlearning_excluded_apps = [\"com.example.Secret\"]\n").unwrap();
        let config = Config::load(&path).unwrap();
        assert!(!config.learning);
        assert_eq!(config.learning_excluded_apps, ["com.example.Secret"]);
        assert!(!config.learning_allowed("com.example.Other"));
        let config = Config {
            learning: true,
            ..config
        };
        assert!(config.learning_allowed("com.example.Other"));
        assert!(!config.learning_allowed("com.example.Secret"));
        assert!(!config.learning_allowed(""));
        std::fs::write(&path, "learning_apps = false").unwrap();
        assert!(Config::load(&path).is_err());
        std::fs::write(&path, "learning_excluded_app = []").unwrap();
        assert!(Config::load(&path).is_err());
        assert!(serde_json::from_str::<Config>(r#"{"learning_apps":[]}"#).is_err());
    }
    #[test]
    fn unreadable_settings_switch_every_feature_off() {
        let config = Config::unreadable();
        // Every switch, including any added later, so none takes its default.
        for (key, value) in toml::Table::try_from(&config).unwrap() {
            assert_ne!(value.as_bool(), Some(true), "{key}");
        }
        assert!(!config.learning_allowed("com.example.Editor"));
        assert_eq!(config.page_size, Config::default().page_size);
        assert_eq!(config.font_size, Config::default().font_size);
        assert_eq!(
            config.input(),
            InputSettings {
                suggestions: SuggestionSettings {
                    history: false,
                    dictionary: false,
                    size: Config::default().suggestions_size,
                },
                ..InputSettings::default()
            }
        );
        config.validate().unwrap();
    }
    /// The keys of a saved settings file.
    fn saved_keys(path: &Path) -> Vec<String> {
        let text = std::fs::read_to_string(path).unwrap();
        toml::from_str::<toml::Table>(&text)
            .unwrap()
            .into_iter()
            .map(|(key, _)| key)
            .collect()
    }
    #[test]
    fn a_file_from_before_the_input_settings_reads_with_what_was_typed_then() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.toml");
        // Written by the previous version, with every key it knew.
        std::fs::write(
            &path,
            "learning_excluded_apps = [\"com.example.Secret\"]\nlearning = false\n\
             live_conversion = false\nllm = false\nwriting_assistance = false\n\
             project_dictionary = true\ncalculated_dates = false\nemoji_dictionary = false\n\
             page_size = 7\nfont_size = 24.0\npunctuation_commit = true\n",
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.input(), InputSettings::default());
        assert_eq!(config.input(), Config::default().input());
        assert_eq!(config.space_character_form, SpaceCharacterForm::HalfWidth);
        // What the file does say is kept.
        assert!(!config.learning && config.project_dictionary && config.punctuation_commit);
        assert_eq!(config.learning_excluded_apps, ["com.example.Secret"]);
        assert_eq!((config.page_size, config.font_size), (7, 24.0));
        // Saved again without a choice, the previous version can still read
        // it: it refuses a file with a key it does not know.
        config.save(&path).unwrap();
        let keys = saved_keys(&path);
        assert_eq!(keys.len(), 11, "{keys:?}");
        for &key in OMITTED_AT_DEFAULT {
            assert!(!keys.iter().any(|saved| saved == key), "{key}");
        }
        let again = Config::load(&path).unwrap();
        assert_eq!(
            toml::Table::try_from(&again).unwrap(),
            toml::Table::try_from(&config).unwrap()
        );
    }
    #[test]
    fn every_choice_is_saved_by_name_and_a_default_leaves_the_file_again() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.toml");
        for space in SpaceCharacterForm::ALL {
            for punctuation in PunctuationMethod::ALL {
                for symbols in SymbolMethod::ALL {
                    let config = Config {
                        space_character_form: space,
                        punctuation_method: punctuation,
                        symbol_method: symbols,
                        font_size: 20.0,
                        ..Default::default()
                    };
                    config.save(&path).unwrap();
                    let loaded = Config::load(&path).unwrap();
                    assert_eq!(loaded.input(), config.input());
                    assert_eq!(loaded.font_size, 20.0);
                    // Only a choice other than the default is in the file.
                    let keys = saved_keys(&path);
                    let defaults = InputSettings::default();
                    for (key, chosen) in [
                        ("space_character_form", space != defaults.space),
                        ("punctuation_method", punctuation != defaults.punctuation),
                        ("symbol_method", symbols != defaults.symbols),
                    ] {
                        assert_eq!(keys.iter().any(|saved| saved == key), chosen, "{key}");
                    }
                }
            }
        }
        std::fs::write(
            &path,
            "space_character_form = \"input_mode\"\npunctuation_method = \"comma_period\"\n\
             symbol_method = \"square_bracket_slash\"\n",
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.space_character_form, SpaceCharacterForm::InputMode);
        assert_eq!(config.punctuation_method, PunctuationMethod::CommaPeriod);
        assert_eq!(config.symbol_method, SymbolMethod::SquareBracketSlash);
        // The same names travel through the management interface, which
        // never leaves one out: a change back to a default is sent as such.
        let json = serde_json::to_value(Config::default()).unwrap();
        assert_eq!(json["space_character_form"], "half_width");
        assert_eq!(json["punctuation_method"], "touten_kuten");
        assert_eq!(json["symbol_method"], "corner_bracket_middle_dot");
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(json["space_character_form"], "input_mode");
        let back: Config = serde_json::from_value(json).unwrap();
        assert_eq!(back.input(), config.input());
    }
    #[test]
    fn saving_and_resetting_keypad_form_preserves_other_input_settings() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.toml");
        std::fs::write(&path, "symbol_method = \"square_bracket_slash\"\n").unwrap();
        let mut config = Config::load(&path).unwrap();
        assert_eq!(config.input().numpad, NumpadCharacterForm::PlatformDefault);
        for (form, name) in [
            (NumpadCharacterForm::InputMode, "input_mode"),
            (NumpadCharacterForm::FullWidth, "full_width"),
            (NumpadCharacterForm::HalfWidth, "half_width"),
            (NumpadCharacterForm::DirectInput, "direct_input"),
            (NumpadCharacterForm::PlatformDefault, "platform_default"),
        ] {
            config.numpad_character_form = form;
            config.save(&path).unwrap();
            let reloaded = Config::load(&path).unwrap();
            assert_eq!(reloaded.input().numpad, form);
            assert_eq!(reloaded.symbol_method, SymbolMethod::SquareBracketSlash);
            assert_eq!(
                serde_json::to_value(&reloaded).unwrap()["numpad_character_form"],
                name
            );
            assert_eq!(
                saved_keys(&path)
                    .iter()
                    .any(|key| key == "numpad_character_form"),
                form != NumpadCharacterForm::PlatformDefault
            );
        }
    }
    #[test]
    fn a_value_this_version_does_not_know_makes_the_file_unreadable_and_leaves_it() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.toml");
        for text in [
            // A choice added by a later version.
            "space_character_form = \"quarter_width\"\n",
            "punctuation_method = \"ideographic\"\n",
            "symbol_method = \"angle_bracket\"\n",
            // The upstream spelling or number, a switch, a list, nothing.
            "punctuation_method = \"COMMA_PERIOD\"\n",
            "space_character_form = 2\n",
            "symbol_method = true\n",
            "punctuation_method = [\"comma_period\"]\n",
            "space_character_form = \"\"\n",
            // A key of a later version beside known ones.
            "space_character_form = \"full_width\"\nfuture_setting = \"half_width\"\n",
            "numpad_character_form = \"quarter_width\"\n",
            // Cut off in the middle of a value.
            "font_size = 20.0\npunctuation_method = \"comma_",
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(
                Config::load(&path).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{text}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        // The management interface refuses the same values before anything
        // is saved.
        for json in [
            r#"{"space_character_form":"quarter_width"}"#,
            r#"{"punctuation_method":1}"#,
            r#"{"symbol_method":null}"#,
            r#"{"numpad_character_form":"quarter_width"}"#,
        ] {
            assert!(serde_json::from_str::<Config>(json).is_err(), "{json}");
        }
    }
    #[test]
    fn live_conversion_is_opt_in_and_timing_is_negotiated() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.toml");
        let defaults = Config::load(&path).unwrap();
        assert!(!defaults.live_conversion);
        defaults.save(&path).unwrap();
        assert!(
            !saved_keys(&path)
                .iter()
                .any(|k| k == "live_delay_ms" || k == "live_min_chars")
        );
        let config = Config {
            live_conversion: true,
            live_delay_ms: 100,
            live_min_chars: 10,
            ..defaults
        };
        config.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        let legacy = SettingsQuery::default().select(&loaded).unwrap();
        assert!(!legacy.contains_key("live_delay_ms"));
        let kept = loaded.replace(legacy).unwrap();
        assert!(kept.live_conversion);
        assert_eq!((kept.live_delay_ms, kept.live_min_chars), (100, 10));
        for (live_delay_ms, live_min_chars) in [(99, 3), (1001, 3), (300, 1), (300, 11)] {
            assert!(
                Config {
                    live_delay_ms,
                    live_min_chars,
                    ..Default::default()
                }
                .validate()
                .is_err()
            );
        }
    }

    #[test]
    fn suggestion_sources_and_limit_round_trip_independently() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.toml");
        let defaults = Config::load(&path).unwrap();
        assert!(defaults.use_history_suggest && defaults.use_dictionary_suggest);
        assert_eq!(defaults.suggestions_size, 3);
        for history in [true, false] {
            for dictionary in [true, false] {
                for size in 1..=9 {
                    let config = Config {
                        use_history_suggest: history,
                        use_dictionary_suggest: dictionary,
                        suggestions_size: size,
                        page_size: 7,
                        ..Default::default()
                    };
                    config.save(&path).unwrap();
                    let loaded = Config::load(&path).unwrap();
                    assert_eq!(
                        loaded.input().suggestions,
                        SuggestionSettings {
                            history,
                            dictionary,
                            size
                        }
                    );
                    assert_eq!(loaded.page_size, 7);
                    let keys = saved_keys(&path);
                    for (key, changed) in [
                        ("use_history_suggest", !history),
                        ("use_dictionary_suggest", !dictionary),
                        ("suggestions_size", size != 3),
                    ] {
                        assert_eq!(keys.iter().any(|saved| saved == key), changed, "{key}");
                    }
                }
            }
        }
        for text in [
            "suggestions_size = 0",
            "suggestions_size = 10",
            "suggestions_size = -1",
            "use_history_suggest = 1",
            "use_dictionary_suggest = 'false'",
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(Config::load(&path).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }
    #[test]
    fn older_settings_clients_preserve_suggestions_when_replacing_their_settings() {
        let current = Config {
            use_history_suggest: false,
            use_dictionary_suggest: false,
            suggestions_size: 8,
            ..Default::default()
        };
        let names = [
            "use_history_suggest",
            "use_dictionary_suggest",
            "suggestions_size",
        ];
        for fields in [
            vec![],
            vec![
                "space_character_form".into(),
                "numpad_character_form".into(),
            ],
        ] {
            let mut old = SettingsQuery { fields }.select(&current).unwrap();
            assert!(names.iter().all(|name| !old.contains_key(*name)));
            old.insert("page_size".into(), 5.into());
            let saved = current.replace(old).unwrap();
            assert_eq!(saved.page_size, 5);
            assert_eq!(saved.input().suggestions, current.input().suggestions);
        }
        let mut partial = SettingsQuery {
            fields: vec!["use_history_suggest".into()],
        }
        .select(&current)
        .unwrap();
        assert_eq!(partial.get("use_history_suggest"), Some(&false.into()));
        assert!(!partial.contains_key("use_dictionary_suggest"));
        assert!(!partial.contains_key("suggestions_size"));
        partial.insert("use_history_suggest".into(), true.into());
        let saved = current.replace(partial).unwrap();
        assert!(saved.use_history_suggest);
        assert!(!saved.use_dictionary_suggest);
        assert_eq!(saved.suggestions_size, 8);
    }
    #[test]
    fn a_folder_is_checked_for_writing_without_leaving_anything_in_it() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        // There is none before the first start, and none is made.
        check_writable(&data).unwrap();
        check_writable(&data.join("deeper")).unwrap();
        assert!(!data.exists());
        // A file has the name of the folder.
        std::fs::write(&data, "").unwrap();
        assert!(check_writable(&data).is_err());
        let left = std::fs::read_dir(temp.path()).unwrap().count();
        assert_eq!(left, 1);
    }
    #[test]
    fn app_scope_is_bound_to_its_snapshot_and_preserves_other_settings() {
        let mut current = Config::default();
        let edit = LearningExclusionsEdit {
            previous: current.learning_excluded_apps.clone(),
            apps: vec!["com.example.Editor".into()],
        };
        current.font_size = 24.;
        let changed = edit.apply(&current).unwrap();
        assert_eq!(changed.font_size, 24.);
        assert_eq!(changed.learning_excluded_apps, edit.apps);
        assert!(edit.apply(&changed).is_err());
        for apps in [
            vec!["".into()],
            vec!["com.example.Editor\n".into()],
            vec!["a".into(), "a".into()],
            vec!["a".into(); 65],
        ] {
            assert!(
                LearningExclusionsEdit {
                    previous: current.learning_excluded_apps.clone(),
                    apps
                }
                .apply(&current)
                .is_err()
            );
        }
        assert!(
            LearningExclusionsEdit {
                previous: current.learning_excluded_apps.clone(),
                apps: vec![]
            }
            .apply(&current)
            .is_ok()
        );
    }
}
