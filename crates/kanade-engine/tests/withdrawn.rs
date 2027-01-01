// SPDX-License-Identifier: MIT
//! What a user can still choose from a list on display after something in it
//! was switched off or taken back.
#![forbid(unsafe_code)]

use kanade_converter::Dictionary;
use kanade_engine::{Engine, config::Config, dates::Date, rust_backend::RustBackend};
use kanade_indexer::{Catalog, Generation, Project, Registry, Term, write_json};
use kanade_ipc::{failure::Code, *};
use kanade_session::NumpadCharacterForm;
use std::{path::Path, sync::Arc};

const APP: &str = "com.example.Editor";

/// Approved projects, each with one word for the same reading.
struct Projects(tempfile::TempDir);
impl Projects {
    fn new(words: &[&str]) -> Self {
        let projects = Self(tempfile::tempdir().unwrap());
        let mut registry = Registry::default();
        for (number, word) in (1..).zip(words) {
            let root = projects.0.path().join(format!("source-{word}"));
            std::fs::create_dir(&root).unwrap();
            registry.projects.push(Project {
                id: (*word).into(),
                approval: number,
                root: root.canonicalize().unwrap(),
                directory_binding: None,
                monitoring: false,
                apps: vec![APP.into()],
                enabled: true,
                readings: Default::default(),
            });
            let term = Term {
                reading: "カナデ".into(),
                value: (*word).into(),
            };
            let folder = projects.data().join(word);
            let generation = Generation {
                generation: 1,
                approval: number,
                files: [("source.rs".into(), vec![term])].into(),
            };
            write_json(&folder.join("generation-1.json"), &generation).unwrap();
            write_json(&folder.join("current.json"), &1u64).unwrap();
        }
        registry.save(projects.data()).unwrap();
        projects
    }
    fn data(&self) -> &Path {
        self.0.path()
    }
    fn catalog(&self) -> Arc<Catalog> {
        Arc::new(Catalog::load(self.data()).unwrap())
    }
    /// Takes the approval of this word back, as the engine is told of it.
    fn revoke(&self, word: &str, editor: &mut Editor) {
        let mut registry = Registry::load(self.data()).unwrap();
        registry.projects.retain(|project| project.id != word);
        registry.save(self.data()).unwrap();
        editor.engine.set_projects(self.catalog());
    }
}

struct Editor {
    engine: Engine<RustBackend>,
    revision: Revision,
    seq: u64,
    last: KeyReply,
}
impl Editor {
    fn new(settings: Config) -> Self {
        let words = "かなで\t0\t0\t1\t奏\nかなで\t0\t0\t2\t奏で\nかなでる\t0\t0\t3\t奏でる\n\
                     ろけっと\t0\t0\t1\tロケット\nこんげつまつ\t0\t0\t1\t今月末\n";
        let dictionary = Dictionary::parse("1\n0\n", &[words]).unwrap();
        let mut engine = Engine::new(RustBackend::new(dictionary), None);
        engine.configure(settings);
        let connection = engine.open(&Hello::for_input()).unwrap().connection;
        Self {
            engine,
            revision: Revision {
                connection,
                context: 1,
                composition: 0,
            },
            seq: 0,
            last: KeyReply::default(),
        }
    }
    fn send(&mut self, body: request::Body) -> Result<&KeyReply, Code> {
        self.seq += 1;
        let request = Request { body: Some(body) };
        let connection = self.revision.connection;
        let response = self.engine.handle(connection, request.clone())?;
        // A retry gets the same answer.
        assert!(self.engine.handle(connection, request).unwrap() == response);
        let Some(response::Body::Key(reply)) = response.unwrap().body else {
            panic!("expected a key reply");
        };
        self.revision = reply.revision.unwrap();
        self.last = reply;
        let ack = Ack {
            revision: Some(self.revision),
            event_seq: self.seq,
            applied: true,
        };
        let ack = Request {
            body: Some(request::Body::Ack(ack)),
        };
        assert_eq!(self.engine.handle(connection, ack), Ok(None));
        Ok(&self.last)
    }
    fn event(&mut self, key: Key, privacy: Privacy) -> &KeyReply {
        let request = KeyRequest {
            revision: Some(self.revision),
            event_seq: self.seq + 1,
            key: Some(key),
            context: Some(Context {
                privacy: privacy as i32,
                app: APP.into(),
                ..Default::default()
            }),
            passed_through: false,
        };
        self.send(request::Body::Key(request)).unwrap()
    }
    fn press(&mut self, special: SpecialKey) -> &KeyReply {
        let key = Key {
            special: special as i32,
            ..Default::default()
        };
        self.event(key, Privacy::Normal)
    }
    fn press_shifted(&mut self, special: SpecialKey) -> &KeyReply {
        let key = Key {
            special: special as i32,
            modifiers: MOD_SHIFT,
            ..Default::default()
        };
        self.event(key, Privacy::Normal)
    }
    fn type_text(&mut self, text: &str) -> &KeyReply {
        for letter in text.chars() {
            let key = Key {
                text: letter.into(),
                ..Default::default()
            };
            self.event(key, Privacy::Normal);
        }
        &self.last
    }
    /// The number under which a candidate is on display.
    fn press_number(&mut self, item: &CandidateItem) -> &KeyReply {
        self.type_text(&item.number.to_string())
    }
    fn click(&mut self, item: &CandidateItem, submit: bool) -> Result<&KeyReply, Code> {
        self.send(request::Body::Select(SelectRequest {
            revision: Some(self.revision),
            event_seq: self.seq + 1,
            handle: item.handle,
            submit,
            privacy: Privacy::Normal as i32,
        }))
    }
    fn item(&self, value: &str) -> CandidateItem {
        let page = self.last.candidates.as_ref().expect("a list on display");
        let mut items = page.items.iter();
        items
            .find(|item| item.value == value)
            .unwrap_or_else(|| panic!("{value} is not in the list"))
            .clone()
    }
    fn listed(&self) -> Vec<&str> {
        let page = self.last.candidates.iter();
        page.flat_map(|page| page.items.iter().map(|item| item.value.as_str()))
            .collect()
    }
    fn displayed(&self) -> String {
        surface(self.last.preedit.as_ref().unwrap())
    }
    fn committed(&self) -> Option<&str> {
        self.last
            .commit
            .as_ref()
            .map(|commit| commit.value.as_str())
    }
    /// The last event was used up, and the document has nothing new.
    fn kept(&self, displayed: &str, listed: &[&str]) {
        assert!(self.last.consumed);
        assert_eq!(self.committed(), None);
        assert_eq!(self.displayed(), displayed);
        assert_eq!(self.listed(), listed);
    }
}

fn with_projects() -> Config {
    Config {
        project_dictionary: true,
        ..Config::default()
    }
}

/// A list with the words of both projects, the first of them displayed.
fn two_projects(settings: Config) -> (Projects, Editor) {
    let projects = Projects::new(&["Alpha", "Beta"]);
    let mut editor = Editor::new(settings);
    editor.engine.set_projects(projects.catalog());
    editor.type_text("kanade");
    editor.press(SpecialKey::Space);
    let all = ["奏", "Alpha", "Beta", "奏で", "かなで", "カナデ"];
    let shown = editor.listed().len();
    assert!(shown >= 2 && editor.listed() == all[..shown]);
    assert_eq!(editor.last.candidates.as_ref().unwrap().total, 6);
    editor.press(SpecialKey::Down);
    assert_eq!(editor.displayed(), "Alpha");
    (projects, editor)
}

#[test]
fn moving_on_skips_a_revoked_word_and_lists_it_no_more() {
    let (projects, mut editor) = two_projects(with_projects());
    projects.revoke("Beta", &mut editor);
    editor.press(SpecialKey::Down);
    editor.kept("奏で", &["奏", "Alpha", "奏で", "かなで", "カナデ"]);
    editor.press(SpecialKey::Up);
    assert_eq!(editor.displayed(), "Alpha");
    editor.press(SpecialKey::Enter);
    assert_eq!(editor.committed(), Some("Alpha"));

    // From a revoked word itself the same direction leads on.
    for (key, next) in [(SpecialKey::Down, "Beta"), (SpecialKey::Up, "奏")] {
        let (projects, mut editor) = two_projects(with_projects());
        projects.revoke("Alpha", &mut editor);
        editor.press(key);
        editor.kept(next, &["奏", "Beta", "奏で", "かなで", "カナデ"]);
    }
}

#[test]
fn pages_lead_on_past_revoked_words() {
    for (key, next) in [
        (SpecialKey::PageDown, "奏で"),
        (SpecialKey::PageUp, "かなで"),
    ] {
        let (projects, mut editor) = two_projects(Config {
            page_size: 2,
            ..with_projects()
        });
        assert_eq!(editor.listed(), ["奏", "Alpha"]);
        projects.revoke("Beta", &mut editor);
        // The page that follows began with the word, and so does no page now.
        editor.press(key);
        assert!(editor.last.consumed && editor.committed().is_none());
        assert_eq!(editor.displayed(), next);
        assert!(!editor.listed().contains(&"Beta"));
        editor.press(SpecialKey::Enter);
        assert_eq!(editor.committed(), Some(next));
    }
    // A single page has nowhere to move, except from a revoked word.
    for key in [SpecialKey::PageDown, SpecialKey::PageUp] {
        for (revoked, displayed) in [("Beta", "Alpha"), ("Alpha", "奏")] {
            let (projects, mut editor) = two_projects(with_projects());
            projects.revoke(revoked, &mut editor);
            editor.press(key);
            let other = if revoked == "Beta" { "Alpha" } else { "Beta" };
            editor.kept(displayed, &["奏", other, "奏で", "かなで", "カナデ"]);
            editor.press(SpecialKey::Enter);
            assert_eq!(editor.committed(), Some(displayed));
        }
    }
}

#[test]
fn a_revoked_word_cannot_be_chosen_and_the_conversion_goes_on() {
    for (click, submit) in [(false, true), (true, true), (true, false)] {
        let (projects, mut editor) = two_projects(with_projects());
        let beta = editor.item("Beta");
        projects.revoke("Beta", &mut editor);
        if click {
            editor.click(&beta, submit).unwrap();
        } else {
            editor.press_number(&beta);
        }
        // What was displayed is still one to choose, and stays.
        editor.kept("Alpha", &["奏", "Alpha", "奏で", "かなで", "カナデ"]);
        // That handle is an old one now.
        assert_eq!(editor.click(&beta, true).err(), Some(Code::Stale));
        editor.seq -= 1;
        editor.press(SpecialKey::Enter);
        assert_eq!(editor.committed(), Some("Alpha"));
    }
}

#[test]
fn numbers_and_clicks_mean_the_list_on_display_whatever_was_revoked_since() {
    for click in [false, true] {
        for (value, committed) in [
            ("Alpha", None),
            ("Beta", Some("Beta")),
            ("奏で", Some("奏で")),
        ] {
            let (projects, mut editor) = two_projects(with_projects());
            let item = editor.item(value);
            projects.revoke("Alpha", &mut editor);
            if click {
                editor.click(&item, true).unwrap();
            } else {
                editor.press_number(&item);
            }
            assert_eq!(editor.committed(), committed, "{value}");
            if committed.is_none() {
                editor.kept("奏", &["奏", "Beta", "奏で", "かなで", "カナデ"]);
            }
        }
    }
    // A number without a row means none of them.
    for (revoked, displayed, other) in [("Alpha", "奏", "Beta"), ("Beta", "Alpha", "Alpha")] {
        let (projects, mut editor) = two_projects(with_projects());
        projects.revoke(revoked, &mut editor);
        editor.type_text("9");
        editor.kept(displayed, &["奏", other, "奏で", "かなで", "カナデ"]);
    }
}

#[test]
fn enter_on_a_revoked_word_shows_the_conversion_it_covered() {
    for enter in [Editor::press, Editor::press_shifted] {
        let (projects, mut editor) = two_projects(with_projects());
        projects.revoke("Alpha", &mut editor);
        enter(&mut editor, SpecialKey::Enter);
        editor.kept("奏", &["奏", "Beta", "奏で", "かなで", "カナデ"]);
        assert_eq!(editor.last.candidates.as_ref().unwrap().selected, 0);
        enter(&mut editor, SpecialKey::Enter);
        assert_eq!(editor.committed(), Some("奏"));
    }
}

/// The converter itself holds another candidate than the one on display, and
/// takes Shift + Enter for a key that commits.
#[test]
fn enter_with_shift_commits_what_is_on_display_or_highlighted() {
    let (_projects, mut editor) = two_projects(with_projects());
    editor.press_shifted(SpecialKey::Enter);
    assert_eq!(editor.committed(), Some("Alpha"));
    let (mut editor, item) = suggested();
    editor.press_shifted(SpecialKey::Enter);
    assert_eq!(editor.committed(), Some(item.value.as_str()));
    editor.type_text("kanade");
    editor.press_shifted(SpecialKey::Enter);
    assert_eq!(editor.committed(), Some("かなで"));
    // Without a composition it is the application's.
    editor.press_shifted(SpecialKey::Enter);
    assert!(!editor.last.consumed && editor.committed().is_none());
}

#[test]
fn typing_on_from_a_revoked_word_goes_on_with_the_reading() {
    let (projects, mut editor) = two_projects(with_projects());
    projects.revoke("Alpha", &mut editor);
    // The first letter of a syllable is not lost, or the next one would
    // become another.
    editor.type_text("r");
    editor.kept("かなでr", &[]);
    editor.type_text("u");
    assert_eq!(editor.displayed(), "かなでる");
    editor.press(SpecialKey::Space);
    assert_eq!(editor.displayed(), "奏でる");
    editor.press(SpecialKey::Enter);
    assert_eq!(editor.committed(), Some("奏でる"));

    // A mark that commits what is displayed has nothing to commit.
    let (projects, mut editor) = two_projects(Config {
        punctuation_commit: true,
        ..with_projects()
    });
    projects.revoke("Alpha", &mut editor);
    editor.type_text(",");
    editor.kept("かなで、", &[]);

    // A digit that goes straight into the document would take text with it. It
    // is not lost either.
    let (projects, mut editor) = two_projects(Config {
        numpad_character_form: NumpadCharacterForm::DirectInput,
        ..with_projects()
    });
    projects.revoke("Alpha", &mut editor);
    let digit = Key {
        text: "7".into(),
        keypad: KeypadFallback::AsText as i32,
        ..Default::default()
    };
    editor.event(digit, Privacy::Normal);
    editor.kept("かなで７", &[]);
}

#[test]
fn a_revoked_word_in_one_clause_leaves_the_others_as_they_were() {
    for typed in [false, true] {
        let projects = Projects::new(&["Alpha"]);
        let mut editor = Editor::new(with_projects());
        editor.engine.set_projects(projects.catalog());
        editor.type_text("kanaderoketto");
        editor.press(SpecialKey::Space);
        for _ in "ろけっと".chars() {
            let shorter = Key {
                special: SpecialKey::Left as i32,
                modifiers: MOD_SHIFT,
                ..Default::default()
            };
            editor.event(shorter, Privacy::Normal);
        }
        let clauses = editor.last.preedit.as_ref().unwrap().segments.len();
        assert_eq!((clauses, editor.displayed().as_str()), (2, "奏ロケット"));
        editor.press(SpecialKey::Down);
        assert_eq!(editor.displayed(), "Alphaロケット");
        projects.revoke("Alpha", &mut editor);
        if typed {
            editor.type_text("a");
            assert_eq!(editor.displayed(), "かなでろけっとあ");
            assert_eq!(editor.committed(), None);
            continue;
        }
        editor.press(SpecialKey::Enter);
        editor.kept("奏ロケット", &["奏", "奏で", "かなで", "カナデ"]);
        editor.press(SpecialKey::Right);
        assert_eq!(editor.listed()[0], "ロケット");
        editor.press(SpecialKey::Enter);
        assert_eq!(editor.committed(), Some("奏ロケット"));
    }
}

#[test]
fn candidates_that_were_switched_off_cannot_be_chosen_and_the_conversion_goes_on() {
    let emoji = Config {
        emoji_dictionary: false,
        ..Config::default()
    };
    let date = Config {
        calculated_dates: false,
        ..Config::default()
    };
    for (typed, value, settings) in [
        ("roketto", "🚀", emoji),
        ("kongetsumatsu", "2024-02-29", date),
    ] {
        for shown in [false, true] {
            let mut editor = Editor::new(Config::default());
            editor.engine.set_date(Date::new(2024, 2, 1));
            editor.type_text(typed);
            editor.press(SpecialKey::Space);
            let first = editor.displayed();
            let item = editor.item(value);
            if shown {
                editor.click(&item, false).unwrap();
                assert_eq!(editor.displayed(), value);
            }
            editor.engine.configure(settings.clone());
            if shown {
                editor.press(SpecialKey::Enter);
            } else {
                editor.click(&item, true).unwrap();
            }
            assert_eq!(editor.committed(), None);
            assert_eq!(editor.displayed(), first);
            assert!(!editor.listed().is_empty() && !editor.listed().contains(&value));
            editor.press(SpecialKey::Enter);
            assert_eq!(editor.committed(), Some(first.as_str()));
        }
    }
}

/// The reading with its second suggestion highlighted.
fn suggested() -> (Editor, CandidateItem) {
    let mut editor = Editor::new(Config::default());
    editor.type_text("kanade");
    editor.press(SpecialKey::Tab);
    editor.press(SpecialKey::Tab);
    let page = editor.last.candidates.as_ref().unwrap();
    assert!(page.suggestion && page.suggestion_selected && page.selected == 1);
    let item = page.items[1].clone();
    assert_ne!(item.value, "かなで");
    (editor, item)
}
fn without_suggestions() -> Config {
    Config {
        use_dictionary_suggest: false,
        ..Config::default()
    }
}

#[test]
fn a_highlighted_suggestion_survives_a_change_of_how_many_are_shown() {
    for size in [1, 9] {
        let (mut editor, item) = suggested();
        editor.engine.configure(Config {
            suggestions_size: size,
            ..Config::default()
        });
        editor.press(SpecialKey::Enter);
        assert_eq!(editor.committed(), Some(item.value.as_str()), "{size}");
        // The next list has the new size.
        editor.type_text("kanade");
        assert_eq!(editor.listed().len(), if size == 1 { 1 } else { 3 });
    }
}

#[test]
fn enter_never_commits_the_reading_in_place_of_a_withdrawn_suggestion() {
    for again in [false, true] {
        let (mut editor, _) = suggested();
        editor.engine.configure(without_suggestions());
        if again {
            // That they are on once more does not bring this list back.
            editor.engine.configure(Config::default());
        }
        editor.press(SpecialKey::Enter);
        editor.kept("かなで", &[]);
        editor.press(SpecialKey::Enter);
        assert_eq!(editor.committed(), Some("かなで"));
    }
    let (mut editor, _) = suggested();
    editor.engine.configure(without_suggestions());
    editor.press_shifted(SpecialKey::Enter);
    editor.kept("かなで", &[]);
    // The field has turned into another kind under the same reading.
    let (mut editor, _) = suggested();
    let enter = Key {
        special: SpecialKey::Enter as i32,
        ..Default::default()
    };
    editor.event(enter.clone(), Privacy::Private);
    editor.kept("かなで", &[]);
    editor.event(enter, Privacy::Private);
    assert_eq!(editor.committed(), Some("かなで"));
    // Nothing was highlighted here. Enter was meant for the reading.
    let mut editor = Editor::new(Config::default());
    editor.type_text("kanade");
    assert!(!editor.listed().is_empty());
    editor.engine.configure(without_suggestions());
    editor.press(SpecialKey::Enter);
    assert_eq!(editor.committed(), Some("かなで"));
}

#[test]
fn a_key_for_a_withdrawn_list_closes_it_and_leaves_the_reading_alone() {
    for highlighted in [false, true] {
        for key in [
            SpecialKey::Escape,
            SpecialKey::Tab,
            SpecialKey::Down,
            SpecialKey::Up,
        ] {
            let (mut editor, _) = suggested();
            if !highlighted {
                editor = Editor::new(Config::default());
                editor.type_text("kanade");
                assert!(!editor.listed().is_empty());
            }
            editor.engine.configure(without_suggestions());
            editor.press(key);
            editor.kept("かなで", &[]);
            // Without the list the keys mean what they always do.
            editor.press(SpecialKey::Escape);
            assert!(editor.last.preedit.as_ref().unwrap().segments.is_empty());
        }
    }
}

#[test]
fn a_click_on_a_withdrawn_suggestion_closes_the_list_and_typing_goes_on() {
    for submit in [true, false] {
        let (mut editor, item) = suggested();
        editor.engine.configure(without_suggestions());
        editor.click(&item, submit).unwrap();
        editor.kept("かなで", &[]);
        assert_eq!(editor.click(&item, submit).err(), Some(Code::Stale));
    }
    let (mut editor, _) = suggested();
    editor.engine.configure(without_suggestions());
    editor.type_text("ru");
    editor.kept("かなでる", &[]);
    editor.press(SpecialKey::Space);
    assert_eq!(editor.displayed(), "奏でる");
}
