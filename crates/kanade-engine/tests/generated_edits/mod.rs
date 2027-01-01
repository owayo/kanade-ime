//! Compare accepted edits against a small kana editor over the real transport.
//! Only vowels are typed so the oracle needs no composition or dictionary code.
use kanade_ipc::{
    CandidateHandle, Context, Key, KeyReply, MOD_SHIFT, Privacy, SpecialKey as K,
    frontend::Document, reading, surface,
};

#[derive(Default)]
struct Field {
    reply: KeyReply,
    edits: usize,
}

impl Document for Field {
    fn apply(&mut self, reply: &KeyReply) -> bool {
        self.reply.clone_from(reply);
        self.edits += 1;
        true
    }

    fn finish_reading(&mut self, _: &str) -> bool {
        panic!("unexpected recovery")
    }
}

#[derive(Default)]
struct Editor {
    kana: Vec<char>,
    cursor: usize,
    converting: bool,
    split: bool,
}

enum Action {
    Key(Key),
    Select(CandidateHandle, String),
}

fn press(special: K) -> Action {
    Action::Key(Key {
        special: special as i32,
        ..Default::default()
    })
}

impl Editor {
    fn edit(&mut self, pick: &mut impl FnMut(usize) -> usize) -> Action {
        let op = match self.kana.len() {
            0 => 0,
            24.. => 13,
            _ => pick(26),
        };
        match op {
            9 => {
                self.cursor = self.cursor.saturating_sub(1);
                press(K::Left)
            }
            10 => {
                self.cursor = (self.cursor + 1).min(self.kana.len());
                press(K::Right)
            }
            11 if self.cursor > 0 => {
                self.cursor -= 1;
                self.kana.remove(self.cursor);
                press(K::Backspace)
            }
            12 if self.cursor < self.kana.len() => {
                self.kana.remove(self.cursor);
                press(K::Delete)
            }
            13 | 14 => press(K::Enter),
            15 => {
                *self = Self::default();
                press(K::Escape)
            }
            16 => {
                self.cursor = 0;
                press(K::Home)
            }
            17 => {
                self.cursor = self.kana.len();
                press(K::End)
            }
            18..=20 => {
                self.converting = true;
                self.split = false;
                press(K::Space)
            }
            _ => {
                let index = pick(5);
                self.kana
                    .insert(self.cursor, ['あ', 'い', 'う', 'え', 'お'][index]);
                self.cursor += 1;
                Action::Key(Key {
                    text: ["a", "i", "u", "e", "o"][index].into(),
                    ..Default::default()
                })
            }
        }
    }

    fn convert(&mut self, reply: &KeyReply, pick: &mut impl FnMut(usize) -> usize) -> Action {
        let segments = &reply.preedit.as_ref().unwrap().segments;
        let choices = &reply.candidates.as_ref().unwrap().items;
        self.split |= segments.len() > 1;
        match pick(13) {
            0..=2 => {
                self.converting = false;
                press(K::Escape)
            }
            3 => press(K::Enter),
            op @ (4 | 5) => Action::Key(Key {
                special: if op == 4 { K::Left } else { K::Right } as i32,
                modifiers: MOD_SHIFT,
                ..Default::default()
            }),
            6 | 7 if segments.len() == 1 && !choices.is_empty() => {
                let item = &choices[pick(choices.len())];
                Action::Select(item.handle.unwrap(), item.value.clone())
            }
            _ => press([K::Left, K::Right, K::Space, K::Up, K::Down][pick(5)]),
        }
    }
}

#[test]
#[ignore = "requires the pinned dictionary and a debug engine; cargo xtask contract"]
fn edits_match_the_reading_cursor_and_commit_after_each_event() {
    #[cfg(unix)]
    let mut engine = super::Fixture::start();
    #[cfg(unix)]
    let mut client = engine.client();
    #[cfg(windows)]
    let engine = super::windows_support::Engine::start("generated-edits");
    #[cfg(windows)]
    let mut client = engine.client().unwrap();
    let mut field = Field::default();
    let mut editor = Editor::default();
    let mut state = 0x4b41_4e41_4445_u64;
    let mut pick = |limit| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % limit as u64) as usize
    };
    let events = std::env::var("KANADE_TEST_EDIT_EVENTS")
        .map_or(10_000, |s| s.parse::<usize>().unwrap().max(10_000));
    for i in 0..events {
        let action = if editor.converting {
            editor.convert(&field.reply, &mut pick)
        } else {
            editor.edit(&mut pick)
        };
        let expected = match action {
            Action::Key(key) => {
                let commit = (key.special() == K::Enter)
                    .then(|| surface(field.reply.preedit.as_ref().unwrap()));
                let context = Context {
                    privacy: Privacy::Private as i32,
                    app: "com.example.Editor".into(),
                    ..Default::default()
                };
                assert_eq!(
                    client.key_result(key, context, false, &mut field),
                    Some(true),
                    "event {i}"
                );
                commit
            }
            Action::Select(handle, value) => {
                assert!(
                    client.select(handle, Privacy::Private, &mut field),
                    "event {i}"
                );
                if field.reply.commit.is_some() {
                    Some(value)
                } else {
                    // A full-reading preview may have hidden a split. A choice
                    // for just the focused clause must leave the rest editable.
                    let segments = &field.reply.preedit.as_ref().unwrap().segments;
                    assert!(editor.split && segments.len() > 1, "event {i}");
                    assert!(
                        segments.iter().any(|s| s.focused && s.value == value),
                        "event {i}"
                    );
                    None
                }
            }
        };
        assert_eq!(field.edits, i + 1, "event {i}");
        assert!(client.is_connected() && !client.is_held(), "event {i}");
        assert!(
            field.reply.commit.as_ref().map(|c| &c.value) == expected.as_ref(),
            "commit {i}"
        );
        if expected.is_some() {
            editor = Editor::default();
        }
        let kana: String = editor.kana.iter().collect();
        let shown = field.reply.preedit.as_ref();
        assert!(
            shown.map(reading).unwrap_or_default() == kana,
            "reading {i}"
        );
        if !editor.converting {
            assert!(
                shown.map(surface).unwrap_or_default() == kana,
                "surface {i}"
            );
            assert_eq!(
                shown.map_or(0, |p| p.cursor_utf16) as usize,
                editor.cursor,
                "cursor {i}"
            );
        }
    }
    #[cfg(unix)]
    assert!(engine.engine_is_running());
    #[cfg(windows)]
    assert!(engine.running());
}
