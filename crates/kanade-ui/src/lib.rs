// SPDX-License-Identifier: MIT
use anyhow::{Context, Result, bail};
use kanade_engine::config::{Config, SettingsFields, SettingsQuery};
use kanade_ipc::{self as ipc, manage::Action, *};
use std::time::Duration;
#[cfg(windows)]
pub mod chosen_program;
#[cfg(any(test, all(feature = "native", any(windows, target_os = "macos"))))]
mod edit_buffer;
pub mod failures;
pub mod learning;
pub mod models;
#[cfg(any(test, all(feature = "native", any(windows, target_os = "macos"))))]
mod notices;
pub mod placement;
#[cfg(any(test, all(feature = "native", any(windows, target_os = "macos"))))]
mod settings_save;
pub mod user_dictionary;
pub mod writing;
#[cfg(unix)]
type Stream = ipc::unix::DeadlineStream;
#[cfg(windows)]
type Stream = ipc::windows::Pipe;
/// State of the files the engine opened. Older engines omit unknown fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stores {
    pub settings: StoreState,
    pub learning: StoreState,
    pub correction_dictionary: StoreState,
    /// A file the engine could not read, as the engine opened it, since this
    /// application may run with another data directory. Empty otherwise.
    pub settings_file: String,
    pub learning_file: String,
    /// Why it could not. Unspecified where it did, and on an older engine.
    pub settings_problem: StoreProblem,
    pub learning_problem: StoreProblem,
    /// Fields actually returned by the settings engine, including defaults.
    settings_fields: Vec<String>,
    /// The latest change to the learning store could not be saved.
    pub learning_save_failed: bool,
    /// What was learned last was not read when the engine started.
    pub learning_journal_skipped: bool,
}
impl Stores {
    pub const UNKNOWN: Self = Self {
        settings: StoreState::Unspecified,
        learning: StoreState::Unspecified,
        correction_dictionary: StoreState::Unspecified,
        settings_file: String::new(),
        learning_file: String::new(),
        settings_problem: StoreProblem::Unspecified,
        learning_problem: StoreProblem::Unspecified,
        settings_fields: Vec::new(),
        learning_save_failed: false,
        learning_journal_skipped: false,
    };
    pub fn supports_setting(&self, name: &str) -> bool {
        self.settings_fields.iter().any(|field| field == name)
    }
}
pub fn manage(request: Manage) -> Result<serde_json::Value> {
    Ok(manage_with_stores(request)?.0)
}
/// Like `manage`, also reporting what the engine could read.
pub fn manage_with_stores(request: Manage) -> Result<(serde_json::Value, Stores)> {
    let action = request.action();
    let (stream, close) = connect_management(request.action)?;
    learning::outcome(action, send_management(stream, close, request))?
        .context("engine rejected the management request")
}
/// Failures up to and including the handshake leave the request unsent.
fn connect_management(action: i32) -> Result<(Stream, bool)> {
    #[cfg(test)]
    no_engine::refuse()?;
    let timeout = Duration::from_secs(match Action::try_from(action) {
        Ok(Action::EditProject) => 15,
        // The server waits up to five seconds after saving. Allow the file
        // write and delivery of the answer on either side of that wait.
        Ok(Action::SetSettings | Action::SetLearningExclusions) => 10,
        // It waits as long for the learning store to be saved.
        Ok(action) if learning::edits(action) => 10,
        _ => 5,
    });
    #[cfg(unix)]
    let mut stream = Stream::connect(&ipc::unix::socket_path()?, timeout)?;
    // Like the text service, the settings application names the engine by
    // the native path beside its own, which needs no drive letter.
    #[cfg(windows)]
    let mut stream = Stream::connect(&ipc::windows::Program::Native(
        ipc::windows::native_executable()?.with_file_name("kanade-engine.exe"),
    ))?;
    stream.begin(timeout);
    ipc::send(
        &mut stream,
        &Request {
            body: Some(request::Body::Hello(Hello {
                min_version: 2,
                max_version: 2,
                management_only: true,
            })),
        },
    )?;
    let welcome: Response = ipc::receive(&mut stream)?;
    let Some(response::Body::Welcome(welcome)) = welcome.body else {
        bail!("engine rejected the protocol version");
    };
    stream.begin(timeout);
    Ok((stream, welcome.connection != 0))
}
/// The unit tests press the same buttons as a user. The computer that runs
/// them may have an engine installed, with the settings and the learning of
/// its user, so they never look for one. What a test was about to ask is
/// counted for its own thread.
#[cfg(test)]
mod no_engine {
    use std::cell::Cell;
    thread_local! {
        static ASKED: Cell<usize> = const { Cell::new(0) };
    }
    pub(crate) fn refuse() -> anyhow::Result<()> {
        ASKED.set(ASKED.get() + 1);
        anyhow::bail!("a unit test has no engine")
    }
    /// How often the engine was wanted since the last call.
    #[cfg(all(feature = "window-tests", any(windows, target_os = "macos")))]
    pub(crate) fn asked() -> usize {
        ASKED.take()
    }
}
/// Once the write begins, even a failed flush can mean the request arrived.
/// Only an explicit refusal is known to have left the settings unchanged.
fn send_management(
    mut stream: Stream,
    close: bool,
    request: Manage,
) -> Result<Option<(serde_json::Value, Stores)>> {
    let action = request.action();
    ipc::send(
        &mut stream,
        &Request {
            body: Some(request::Body::Manage(request)),
        },
    )?;
    let response = receive_management(&mut stream, action)?;
    if close {
        // An older engine created a conversion session for this connection.
        let _ = ipc::send(
            &mut stream,
            &Request {
                body: Some(request::Body::Close(true)),
            },
        );
    }
    Ok(response)
}
fn receive_management(
    stream: &mut impl std::io::Read,
    action: Action,
) -> Result<Option<(serde_json::Value, Stores)>> {
    let result = match ipc::receive::<Response, _>(stream)?.body {
        Some(response::Body::Management(result)) => result,
        Some(response::Body::Failure(error)) => {
            if error.code() == failure::Code::Stale {
                match action {
                    Action::DeleteLearning => bail!("learning record not found"),
                    Action::UnblockReading => bail!("reading is not blocked"),
                    _ => {}
                }
            }
            return Ok(None);
        }
        _ => bail!("unexpected management response"),
    };
    let state = |value| StoreState::try_from(value).unwrap_or(StoreState::Unspecified);
    let problem = |value| StoreProblem::try_from(value).unwrap_or(StoreProblem::Unspecified);
    let stores = Stores {
        settings: state(result.settings),
        learning: state(result.learning),
        correction_dictionary: state(result.correction_dictionary),
        settings_problem: problem(result.settings_problem),
        learning_problem: problem(result.learning_problem),
        settings_file: result.settings_file,
        learning_file: result.learning_file,
        settings_fields: Vec::new(),
        learning_save_failed: result.learning_save_failed,
        learning_journal_skipped: result.learning_journal_skipped,
    };
    Ok(Some((serde_json::from_str(&result.json)?, stores)))
}
pub fn settings() -> Result<Config> {
    Ok(settings_with_stores()?.0)
}
/// The settings in force. While the settings file cannot be read, these keep
/// every optional feature off and the engine refuses to save them.
pub fn settings_with_stores() -> Result<(Config, Stores)> {
    let (settings, stores) = manage_with_stores(settings_request()?)?;
    decode_settings(settings, stores)
}
fn settings_request() -> Result<Manage> {
    Ok(Manage {
        action: Action::GetSettings as i32,
        json: serde_json::to_string(&SettingsQuery::all()?)?,
        ..Default::default()
    })
}
fn decode_settings(settings: serde_json::Value, mut stores: Stores) -> Result<(Config, Stores)> {
    let fields = settings.as_object().context("invalid settings response")?;
    stores.settings_fields.extend(fields.keys().cloned());
    Ok((
        serde_json::from_value(settings).context("invalid settings response")?,
        stores,
    ))
}
pub fn settings_document() -> Result<(SettingsFields, Stores)> {
    let (config, stores) = settings_with_stores()?;
    let mut fields = config.fields()?;
    fields.retain(|key, _| stores.supports_setting(key));
    Ok((fields, stores))
}
/// How far saved settings have reached the conversion worker. The settings
/// file is saved in every case. The worker's input and suggestion settings
/// can lag behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// In force.
    Applied,
    /// The input settings follow once the compositions on display have ended.
    /// Only engines up to v26.12.109 wait for that. One of them can still run
    /// after an update.
    Deferred,
    /// The worker did not take the input settings. The engine replaces it,
    /// and the replacement starts with them.
    Failed,
    /// The engine did not answer in time. It takes the settings up in turn.
    Unconfirmed,
}
impl Reach {
    /// Reads the engine's answer to a request that saved settings. An engine
    /// from before the answer has no input settings to hand on.
    fn of(reply: &serde_json::Value) -> Self {
        match reply["input"].as_str() {
            Some("deferred") => Self::Deferred,
            Some("failed") => Self::Failed,
            Some("applied") => Self::Applied,
            None if reply.get("input").is_none() => Self::Applied,
            _ => Self::Unconfirmed,
        }
    }
}
/// What the engine answered to settings that it saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saved {
    pub reach: Reach,
    /// Project candidates were switched on, and the engine has not finished
    /// looking at the approved folders. Their terms follow by themselves.
    pub loading_projects: bool,
}
impl Saved {
    fn of(reply: &serde_json::Value) -> Self {
        Self {
            reach: Reach::of(reply),
            loading_projects: reply["projects"] == "loading",
        }
    }
}
pub fn save(settings: &Config) -> Result<Reach> {
    settings.validate()?;
    let (_, stores) = settings_with_stores()?;
    let defaults = Config::default().fields()?;
    let mut fields = settings.fields()?;
    // Typed callers have no way to distinguish absent fields from defaults.
    fields.retain(|key, value| stores.supports_setting(key) || defaults.get(key) != Some(value));
    Ok(save_fields(fields, &stores)?.reach)
}
/// A settings JSON file must contain every field returned by `settings`.
/// Validate a copy so Config's defaults cannot hide omissions in the original.
pub fn save_document(fields: SettingsFields) -> Result<Saved> {
    let requested: Config = serde_json::from_value(serde_json::Value::Object(fields.clone()))?;
    requested.validate()?;
    let (_, stores) = settings_with_stores()?;
    save_fields(fields, &stores)
}
fn replacement_request(fields: SettingsFields, stores: &Stores) -> Result<Manage> {
    // The engine uses defaults for omitted legacy settings, including learning.
    let missing: Vec<_> = stores
        .settings_fields
        .iter()
        .map(String::as_str)
        .filter(|name| !fields.contains_key(*name))
        .collect();
    if !missing.is_empty() {
        bail!(
            "missing settings: {}. Edit the output of `kanade-ui settings`.",
            missing.join(", ")
        );
    }
    if fields.keys().any(|key| !stores.supports_setting(key)) {
        bail!("the connected engine does not support a requested setting");
    }
    Ok(Manage {
        action: Action::SetSettings as i32,
        json: serde_json::to_string(&fields)?,
        ..Default::default()
    })
}
fn save_fields(fields: SettingsFields, stores: &Stores) -> Result<Saved> {
    let reply = manage(replacement_request(fields, stores)?)?;
    Ok(Saved::of(&reply))
}
/// The settings whose value differs, by the name the engine knows them by. A
/// value changed back to its default is among them: every setting is always
/// written out here, although the settings file omits some defaults.
#[cfg(any(test, all(feature = "native", any(windows, target_os = "macos"))))]
fn changes(
    previous: &Config,
    settings: &Config,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let previous = previous.fields()?;
    let mut changes = settings.fields()?;
    changes.retain(|key, value| previous.get(key) != Some(value));
    Ok(changes)
}
#[cfg(all(feature = "native", any(windows, target_os = "macos")))]
pub mod native;

#[cfg(test)]
mod tests {
    use super::*;
    use kanade_session::{
        NumpadCharacterForm, PunctuationMethod, SpaceCharacterForm, SymbolMethod,
    };
    use serde_json::json;

    #[test]
    fn record_pages_distinguish_dictionary_failures_from_older_engines() {
        for (value, expected) in [
            (0, StoreState::Unspecified),
            (1, StoreState::Read),
            (2, StoreState::Unreadable),
            (99, StoreState::Unspecified),
        ] {
            let mut wire = Vec::new();
            ipc::send(
                &mut wire,
                &Response {
                    body: Some(response::Body::Management(Management {
                        json: r#"{"records":[]}"#.into(),
                        learning: StoreState::Read as i32,
                        correction_dictionary: value,
                        ..Default::default()
                    })),
                },
            )
            .unwrap();
            let (page, stores) = receive_management(&mut &wire[..], Action::ListLearning)
                .unwrap()
                .unwrap();
            assert_eq!(page, json!({"records":[]}));
            assert_eq!(stores.learning, StoreState::Read);
            assert_eq!(stores.correction_dictionary, expected);
        }
    }

    #[test]
    fn a_settings_document_must_include_every_field_the_engine_returned() {
        let current = Config {
            learning: false,
            learning_excluded_apps: vec!["org.example.editor".into()],
            ..Default::default()
        };
        for query in [SettingsQuery::default(), SettingsQuery::all().unwrap()] {
            let document = query.select(&current).unwrap();
            let (_, stores) =
                decode_settings(serde_json::Value::Object(document.clone()), Stores::UNKNOWN)
                    .unwrap();
            let request = replacement_request(document.clone(), &stores).unwrap();
            assert_eq!(request.action, Action::SetSettings as i32);
            assert_eq!(
                serde_json::from_str::<SettingsFields>(&request.json).unwrap(),
                document
            );

            let partial = serde_json::from_value(json!({"font_size": 20.0})).unwrap();
            let message = replacement_request(partial, &stores)
                .unwrap_err()
                .to_string();
            assert!(message.contains("learning_excluded_apps"));
            assert!(message.contains("page_size"));
            assert!(!message.contains("font_size"));
            assert!(!message.contains("org.example.editor"));
            for key in document.keys() {
                let mut partial = document.clone();
                partial.remove(key);
                let error = replacement_request(partial, &stores).unwrap_err();
                assert!(error.to_string().contains(key), "missing {key} in {error}");
            }
        }
    }

    #[test]
    fn a_ui_talking_to_an_older_engine_only_offers_and_writes_its_settings() {
        let request = settings_request().unwrap();
        assert_eq!(request.action, Action::GetSettings as i32);
        let query: SettingsQuery = serde_json::from_str(&request.json).unwrap();
        for name in [
            "live_delay_ms",
            "live_min_chars",
            "space_character_form",
            "numpad_character_form",
            "punctuation_method",
            "symbol_method",
        ] {
            assert!(query.fields.iter().any(|field| field == name));
        }
        // The old engine ignores GetSettings.json and returns its flat Config.
        let old = json!({
            "learning_excluded_apps": [], "learning": true, "live_conversion": false,
            "llm": false, "writing_assistance": false, "project_dictionary": false,
            "calculated_dates": true, "emoji_dictionary": true, "page_size": 9,
            "font_size": 19.0, "punctuation_commit": true
        });
        let (config, stores) = decode_settings(old.clone(), Stores::UNKNOWN).unwrap();
        assert!(stores.supports_setting("punctuation_commit"));
        for name in [
            "live_delay_ms",
            "live_min_chars",
            "space_character_form",
            "numpad_character_form",
            "punctuation_method",
            "symbol_method",
        ] {
            assert!(!stores.supports_setting(name));
        }
        let edited = Config {
            font_size: 22.0,
            ..config.clone()
        };
        assert_eq!(
            changes(&config, &edited).unwrap(),
            json!({"font_size":22.0}).as_object().unwrap().clone()
        );
        let mut replacement = old.as_object().unwrap().clone();
        replacement.insert("font_size".into(), 22.0.into());
        let request = replacement_request(replacement.clone(), &stores).unwrap();
        assert_eq!(request.action, Action::SetSettings as i32);
        assert_eq!(
            serde_json::from_str::<SettingsFields>(&request.json).unwrap(),
            replacement
        );
        replacement.insert("space_character_form".into(), "half_width".into());
        assert!(replacement_request(replacement, &stores).is_err());
    }
    #[test]
    fn a_choice_changed_back_to_its_default_is_sent_as_a_change() {
        let defaults = Config::default();
        let chosen = Config {
            space_character_form: SpaceCharacterForm::FullWidth,
            numpad_character_form: NumpadCharacterForm::DirectInput,
            punctuation_method: PunctuationMethod::CommaPeriod,
            symbol_method: SymbolMethod::SquareBracketSlash,
            ..Default::default()
        };
        let sent = |previous: &Config, settings: &Config| {
            serde_json::Value::Object(changes(previous, settings).unwrap())
        };
        // Only what changed is sent, so that a setting changed elsewhere
        // meanwhile is not written over.
        assert_eq!(
            sent(&defaults, &chosen),
            json!({
                "space_character_form": "full_width",
                "numpad_character_form": "direct_input",
                "punctuation_method": "comma_period",
                "symbol_method": "square_bracket_slash",
            })
        );
        // Back to the defaults: each is named, with its default value.
        assert_eq!(
            sent(&chosen, &defaults),
            json!({
                "space_character_form": "half_width",
                "numpad_character_form": "platform_default",
                "punctuation_method": "touten_kuten",
                "symbol_method": "corner_bracket_middle_dot",
            })
        );
        let one = Config {
            space_character_form: SpaceCharacterForm::HalfWidth,
            font_size: 20.0,
            ..chosen.clone()
        };
        assert_eq!(
            sent(&chosen, &one),
            json!({ "space_character_form": "half_width", "font_size": 20.0 })
        );
        assert_eq!(sent(&chosen, &chosen), json!({}));
    }
    #[test]
    fn the_answer_to_a_save_names_how_far_the_input_settings_reached() {
        for (input, reach) in [
            ("applied", Reach::Applied),
            ("deferred", Reach::Deferred),
            ("failed", Reach::Failed),
            ("unconfirmed", Reach::Unconfirmed),
        ] {
            assert_eq!(Reach::of(&json!({ "saved": true, "input": input })), reach);
        }
        // An engine from before the answer, which has no such settings.
        assert_eq!(Reach::of(&json!({ "saved": true })), Reach::Applied);
        assert_eq!(
            Reach::of(&json!({ "saved": true, "input": "pending" })),
            Reach::Unconfirmed
        );
        // Project dictionaries that are still loading change nothing of that.
        for (reply, loading_projects) in [
            (json!({ "saved": true, "input": "applied" }), false),
            (
                json!({ "saved": true, "input": "applied", "projects": "loading" }),
                true,
            ),
        ] {
            let saved = Saved {
                reach: Reach::Applied,
                loading_projects,
            };
            assert_eq!(Saved::of(&reply), saved);
        }
    }
    #[test]
    fn editing_a_suggestion_setting_sends_only_that_setting_including_its_default() {
        let defaults = Config::default();
        for (chosen, away, back) in [
            (
                Config {
                    use_history_suggest: false,
                    ..defaults.clone()
                },
                json!({"use_history_suggest": false}),
                json!({"use_history_suggest": true}),
            ),
            (
                Config {
                    use_dictionary_suggest: false,
                    ..defaults.clone()
                },
                json!({"use_dictionary_suggest": false}),
                json!({"use_dictionary_suggest": true}),
            ),
            (
                Config {
                    suggestions_size: 9,
                    ..defaults.clone()
                },
                json!({"suggestions_size": 9}),
                json!({"suggestions_size": 3}),
            ),
        ] {
            let sent = |before, after| serde_json::Value::Object(changes(before, after).unwrap());
            assert_eq!(sent(&defaults, &chosen), away);
            assert_eq!(sent(&chosen, &defaults), back);
        }
    }
    #[test]
    fn only_suggestion_controls_returned_by_the_settings_engine_are_available() {
        let names = [
            "use_history_suggest",
            "use_dictionary_suggest",
            "suggestions_size",
        ];
        let request = settings_request().unwrap();
        let query: SettingsQuery = serde_json::from_str(&request.json).unwrap();
        assert!(
            names
                .iter()
                .all(|name| query.fields.iter().any(|field| field == name))
        );
        for returned in [None, Some(names[0]), Some(names[1]), Some(names[2])] {
            let fields = returned.into_iter().map(str::to_owned).collect();
            let reply = SettingsQuery { fields }.select(&Config::default()).unwrap();
            let (_, stores) =
                decode_settings(serde_json::Value::Object(reply.clone()), Stores::UNKNOWN).unwrap();
            for name in names {
                assert_eq!(stores.supports_setting(name), Some(name) == returned);
                let mut edit = reply.clone();
                let value = Config::default().fields().unwrap()[name].clone();
                edit.insert(name.into(), value);
                assert_eq!(
                    replacement_request(edit, &stores).is_ok(),
                    Some(name) == returned
                );
            }
        }
    }
}
