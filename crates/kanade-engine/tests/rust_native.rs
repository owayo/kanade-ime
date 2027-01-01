// SPDX-License-Identifier: MIT
//! Exercise the production session without Bazel, a local profile or any external dictionary.
use kanade_converter::Dictionary;
use kanade_engine::rust_backend::RustBackend;
use kanade_ipc::{
    Key, KeypadFallback, MOD_CONTROL, MOD_SHIFT, Privacy, SpecialKey, reading, surface,
};
use kanade_session::{
    ConversionEngine, Error, InputSettings, NumpadCharacterForm, SessionId, Snapshot,
};
use std::time::Instant;

fn dictionary() -> Dictionary {
    Dictionary::parse("2\n0\n0\n0\n0\n", &["あい\t1\t1\t10\t愛\nあい\t1\t1\t20\t藍\nあいさつ\t1\t1\t10\t挨拶\nにほん\t1\t1\t10\t日本\nご\t1\t1\t10\t語\n"]).unwrap()
}
fn open() -> (RustBackend, SessionId) {
    let mut backend = RustBackend::new(dictionary());
    let id = backend.create_session().unwrap();
    (backend, id)
}
fn text(s: &str) -> Key {
    Key {
        text: s.into(),
        ..Default::default()
    }
}
fn special(key: SpecialKey) -> Key {
    Key {
        special: key as i32,
        ..Default::default()
    }
}
fn send(b: &mut RustBackend, id: SessionId, k: Key) -> Snapshot {
    let out = b.key(id, &k, "").unwrap();
    assert!(out.consumed);
    out
}
fn type_keys(b: &mut RustBackend, id: SessionId, keys: &str) {
    for c in keys.chars() {
        let out = send(b, id, text(&c.to_string()));
        assert!(out.commit.is_none());
    }
}

#[test]
fn switching_fields_and_timeouts_do_not_repeat_an_edit() {
    let (mut b, id) = open();
    let other = b.create_session().unwrap();
    type_keys(&mut b, id, "nihon");
    type_keys(&mut b, other, "ai");
    b.set_deadline(Some(Instant::now()));
    assert!(matches!(b.key(id, &text("i"), ""), Err(Error::Timeout)));
    b.set_deadline(None);
    b.set_privacy(Privacy::Password).unwrap();
    assert!(b.key(id, &text("a"), "").is_err());
    b.set_privacy(Privacy::Private).unwrap();
    let out = send(&mut b, id, special(SpecialKey::Space));
    assert!(surface(&out.preedit) == "日本");
    let edit = send(&mut b, other, special(SpecialKey::Space));
    assert!(surface(&edit.preedit) == "愛");
    let next = send(&mut b, id, text("k"));
    assert!(next.commit.is_some_and(|c| c.value == "日本"));
    assert!(send(&mut b, id, text("a")).preedit.segments[0].value == "か");
    // A deleted session takes no further input; a new one gets another ID.
    b.delete_session(id).unwrap();
    assert!(b.submit(id).is_err() && b.key(id, &text("a"), "").is_err());
    assert!(b.create_session().unwrap() != id);
}

#[test]
fn only_normal_fields_can_request_or_submit_an_existing_completion() {
    for privacy in [Privacy::Private, Privacy::Unknown, Privacy::Normal] {
        let (mut b, id) = open();
        b.set_privacy(privacy).unwrap();
        type_keys(&mut b, id, "a");
        let result = b.key_with_suggestions(id, &text("i"), "", true).unwrap();
        if privacy == Privacy::Normal {
            assert!(result.suggesting && result.candidates.iter().any(|c| c.value == "挨拶"));
            b.set_privacy(Privacy::Private).unwrap();
            assert!(b.submit_suggestion(id, "挨拶").is_err());
            b.set_privacy(Privacy::Normal).unwrap();
            let commit = b.submit_suggestion(id, "挨拶").unwrap().commit.unwrap();
            assert!(commit.value == "挨拶" && commit.reading == "あいさつ");
            assert!(b.submit_suggestion(id, "挨拶").is_err());
        } else {
            assert!(!result.suggesting && result.candidates.is_empty());
            assert!(b.submit_suggestion(id, "挨拶").is_err());
        }
    }
}

#[test]
fn backspace_cancel_resize_and_function_keys_keep_the_original_reading() {
    let (mut b, id) = open();
    type_keys(&mut b, id, "nihongoi");
    send(&mut b, id, special(SpecialKey::Backspace));
    let converted = send(&mut b, id, special(SpecialKey::Space));
    assert!(surface(&converted.preedit) == "日本語");
    for arrow in [SpecialKey::Left, SpecialKey::Right] {
        let out = send(
            &mut b,
            id,
            Key {
                modifiers: MOD_SHIFT,
                ..special(arrow)
            },
        );
        assert!(out.converting && reading(&out.preedit) == "にほんご");
        assert!(out.preedit.segments.iter().filter(|s| s.focused).count() == 1);
    }
    send(&mut b, id, special(SpecialKey::Escape));
    for (command, expected) in [
        ("i", "ニホンゴ"),
        ("o", "ﾆﾎﾝｺﾞ"),
        ("p", "ｎｉｈｏｎｇｏ"),
        ("t", "nihongo"),
        ("u", "にほんご"),
    ] {
        let out = send(
            &mut b,
            id,
            Key {
                modifiers: MOD_CONTROL,
                ..text(command)
            },
        );
        assert!(surface(&out.preedit) == expected);
        assert!(reading(&out.preedit) == "にほんご");
    }
    let out = send(&mut b, id, special(SpecialKey::Enter));
    assert!(out.commit.is_some_and(|c| c.value == "にほんご"));
}

#[test]
fn restore_uses_utf16_and_numpad_direct_input_commits_once() {
    let (mut b, id) = open();
    assert!(matches!(
        b.restore_at(id, "あ😀い", 2),
        Err(Error::Unrestorable)
    ));
    let restored = b.restore_at(id, "あ😀い", 3).unwrap();
    assert!(restored.preedit.matches_reading("あ😀い", 3));
    let out = send(&mut b, id, special(SpecialKey::Backspace));
    assert!(surface(&out.preedit) == "あい" && out.preedit.cursor_utf16 == 1);
    send(&mut b, id, special(SpecialKey::End));
    b.set_input(InputSettings {
        numpad: NumpadCharacterForm::DirectInput,
        ..Default::default()
    })
    .unwrap();
    let pad = Key {
        keypad: KeypadFallback::AsText as i32,
        ..text("3")
    };
    let out = send(&mut b, id, pad.clone());
    assert!(out.commit.is_some_and(|c| c.value == "あい3"));
    assert!(!b.key(id, &pad, "").unwrap().consumed);
}

#[test]
fn corrupt_or_incomplete_dictionary_never_becomes_a_backend() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("test.knd");
    let mut contents = dictionary().image().unwrap();
    std::fs::write(&path, &contents).unwrap();
    assert!(RustBackend::load(&path).is_ok());
    contents[10] ^= 1;
    std::fs::write(&path, &contents).unwrap();
    assert!(RustBackend::load(&path).is_err());
    std::fs::write(&path, &contents[..8]).unwrap();
    assert!(RustBackend::load(&path).is_err());
}

// Compare interleaved sessions to independent backends. A fixed generator
// makes a failure reproducible by event number alone.
fn exercise_fields(count: usize) {
    use SpecialKey::*;
    let mut shared = RustBackend::new(dictionary());
    let mut fields: Vec<_> = (0..32)
        .map(|_| (shared.create_session().unwrap(), open()))
        .collect();
    let mut seed = 0x39238a51cdb0042fu64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let commands = [
        Left, Right, Home, End, Space, Space, Space, Enter, Enter, Escape, Backspace, Delete, Down,
        Up, Tab, Henkan, Muhenkan,
    ];
    let chars = b"aiueonihongokyattsu.,!?/023";
    for step in 0..count {
        let slot = next() as usize % fields.len();
        let (id, (isolated, local)) = &mut fields[slot];
        let privacy = [Privacy::Normal, Privacy::Private, Privacy::Unknown][slot % 3];
        shared.set_privacy(privacy).unwrap();
        isolated.set_privacy(privacy).unwrap();
        let mut k = match next() % 100 {
            0 => {
                shared.delete_session(*id).unwrap();
                assert!(shared.submit(*id).is_err());
                *id = shared.create_session().unwrap();
                isolated.reset(*local).unwrap();
                continue;
            }
            1..=4 => Key {
                modifiers: MOD_CONTROL,
                ..text(["u", "i", "o", "p", "t"][next() as usize % 5])
            },
            5..=39 => special(commands[next() as usize % commands.len()]),
            _ => text(&char::from(chars[next() as usize % chars.len()]).to_string()),
        };
        if matches!(k.special(), Left | Right | Space) && next() & 1 == 0 {
            k.modifiers = MOD_SHIFT;
        }
        let out = shared.key_with_suggestions(*id, &k, "", true).unwrap();
        let expected = isolated.key_with_suggestions(*local, &k, "", true).unwrap();
        assert!(out == expected, "interference at event {step}");
        assert!(
            out.preedit.cursor_utf16 <= kanade_ipc::utf16_len(&surface(&out.preedit)),
            "invalid caret at event {step}"
        );
        assert!(!out.suggesting || privacy == Privacy::Normal);
        if out.converting {
            assert!(out.selected < out.candidates.len());
            let active = &out.preedit.segments[out.focused_segment];
            assert!(active.focused && active.value == out.candidates[out.selected].value);
            assert!(out.preedit.segments.iter().filter(|s| s.focused).count() == 1);
        }
        if let Some(c) = out.commit {
            assert!(!c.value.is_empty());
            assert!(c.words.iter().map(|w| w.value.as_str()).collect::<String>() == c.value);
            assert!(
                c.words
                    .iter()
                    .map(|w| w.reading.as_str())
                    .collect::<String>()
                    == c.reading
            );
        }
    }
}

#[test]
fn a_million_interleaved_events() {
    exercise_fields(1_000_000);
}

#[test]
fn enter_finalizes_a_nasal_before_the_caret_without_changing_digit_width() {
    let (mut b, id) = open();
    type_keys(&mut b, id, "ka3");
    send(&mut b, id, special(SpecialKey::Left));
    let pending = send(&mut b, id, text("n"));
    assert!(pending.preedit.matches_reading("かn３", 2));
    b.reset(id).unwrap();
    let restored = b.restore_at(id, "かn３", 2).unwrap();
    assert!(restored.preedit.matches_reading("かn３", 2));
    let out = send(&mut b, id, special(SpecialKey::Enter));
    assert!(
        out.commit
            .is_some_and(|c| c.value == "かん３" && c.reading == "かん3")
    );
}

#[test]
fn a_pending_nasal_survives_reconnection_but_a_completed_one_stays_fixed() {
    let (mut b, id) = open();
    for (before, after) in [("かn", "かな"), ("かん", "かんあ"), ("Open", "Opena")] {
        let recovered = b.restore(id, before).unwrap();
        assert!(surface(&recovered.preedit) == before);
        let out = send(&mut b, id, text("a"));
        assert!(surface(&out.preedit) == after);
    }
}

#[test]
fn small_kana_are_one_editable_character_each() {
    let (mut b, id) = open();
    type_keys(&mut b, id, "gixyaltsuto");
    let out = send(&mut b, id, special(SpecialKey::Left));
    assert!(out.preedit.matches_reading("ぎゃっと", 3));
    send(&mut b, id, special(SpecialKey::Left));
    let out = send(&mut b, id, special(SpecialKey::Backspace));
    assert!(out.preedit.matches_reading("ぎっと", 1));
    type_keys(&mut b, id, "lyo");
    let out = send(&mut b, id, special(SpecialKey::Enter));
    assert!(out.commit.is_some_and(|c| c.value == "ぎょっと"));
}

#[test]
fn a_full_composition_and_its_next_key_are_applied_together() {
    let (mut b, id) = open();
    let keys = "a".repeat(256);
    let first = send(&mut b, id, text(&keys));
    assert!(first.commit.is_none());
    assert!(!b.key(id, &text(&"a".repeat(257)), "").unwrap().consumed);
    let next = send(&mut b, id, text("i"));
    assert!(next.commit.is_some_and(|c| c.value == "あ".repeat(256)));
    assert!(next.preedit.matches_reading("い", 1));
    let out = send(&mut b, id, special(SpecialKey::Enter));
    assert!(out.commit.is_some_and(|c| c.value == "い"));
}

#[test]
fn rollover_keeps_the_unfinished_romaji_and_the_rest_of_the_line() {
    for (stem, next, kana) in [
        ("k", "a", "か"),
        ("ky", "a", "きゃ"),
        ("n", "a", "な"),
        ("nn", "a", "んあ"),
        ("nnn", "a", "んな"),
        ("tt", "a", "った"),
    ] {
        let (mut b, id) = open();
        let n = 256 - stem.len();
        send(&mut b, id, text(&("a".repeat(n) + stem)));
        let reply = send(&mut b, id, text(next));
        let mut line = reply.commit.map(|c| c.value).unwrap_or_default();
        line.push_str(&surface(&reply.preedit));
        assert!(line == "あ".repeat(n) + kana, "split a syllable at {n}");
    }
    let (mut b, id) = open();
    send(&mut b, id, text(&("a".repeat(255) + "😀")));
    send(&mut b, id, special(SpecialKey::Left));
    let inserted = send(&mut b, id, text("k"));
    let mut line = inserted.commit.map(|c| c.value).unwrap_or_default();
    let vowel = send(&mut b, id, text("a"));
    line.push_str(&surface(&vowel.preedit));
    assert!(line == "あ".repeat(255) + "か😀");
    assert_eq!(vowel.preedit.cursor_utf16, 1);
}

#[test]
fn six_hundred_keys_leave_every_syllable_in_order() {
    let (mut b, id) = open();
    let mut committed = String::new();
    for i in 1..=100 {
        for (at, key) in "saikai".chars().enumerate() {
            let out = send(&mut b, id, text(&key.to_string()));
            if let Some(c) = out.commit {
                committed.push_str(&c.value);
            }
            if at == 5 {
                assert!(committed.clone() + &surface(&out.preedit) == "さいかい".repeat(i));
            }
        }
    }
    let end = send(&mut b, id, special(SpecialKey::Enter));
    committed.push_str(&end.commit.unwrap().value);
    assert!(committed == "さいかい".repeat(100));
    assert!(end.preedit.segments.is_empty());
}

#[test]
fn typing_before_a_full_reading_keeps_the_suffix_after_the_caret() {
    let (mut b, id) = open();
    send(&mut b, id, text(&"a".repeat(256)));
    send(&mut b, id, special(SpecialKey::Home));
    let pending = send(&mut b, id, text("k"));
    assert!(pending.commit.is_none());
    assert!(
        pending
            .preedit
            .matches_reading(&("k".to_owned() + &"あ".repeat(256)), 1)
    );
    let shown = surface(&pending.preedit);
    b.reset(id).unwrap();
    b.restore_at(id, &shown, 1).unwrap();
    let next = send(&mut b, id, text("a"));
    assert!(next.commit.is_some_and(|c| c.value == "か"));
    assert!(next.preedit.matches_reading(&"あ".repeat(256), 0));
}

#[test]
fn repeated_consonants_at_the_limit_still_accept_a_vowel() {
    let (mut b, id) = open();
    send(&mut b, id, text(&"k".repeat(256)));
    let last = send(&mut b, id, text("a"));
    let mut line = last.commit.map(|c| c.value).unwrap_or_default();
    line.push_str(&surface(&last.preedit));
    assert!(line == "っ".repeat(255) + "か");
}
