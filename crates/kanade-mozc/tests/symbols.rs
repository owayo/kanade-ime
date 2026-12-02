use kanade_ipc::{Key, MOD_META, MOD_SHIFT, Privacy, SpecialKey, reading, surface};
use kanade_mozc::{
    ConversionEngine, InputSettings, Mozc, PunctuationMethod, SessionId, Snapshot,
    SpaceCharacterForm, SymbolMethod, default_worker,
};

fn typed(mozc: &mut Mozc, id: SessionId, text: &str) -> Snapshot {
    let mut out = Snapshot::default();
    for character in text.chars() {
        let key = Key {
            text: character.into(),
            ..Default::default()
        };
        out = mozc.key(id, &key, "").unwrap();
        assert!(out.consumed, "{character}");
    }
    out
}
fn space(modifiers: u32) -> Key {
    Key {
        special: SpecialKey::Space as i32,
        modifiers,
        ..Default::default()
    }
}
/// What `,.` and `[]/` type in a session, as displayed and as committed.
fn marks(mozc: &mut Mozc, id: SessionId) -> (String, String) {
    let mut typed_marks = |keys: &str| {
        let displayed = surface(&typed(mozc, id, keys).preedit);
        let committed = mozc.submit(id).unwrap().commit.unwrap().value;
        assert_eq!(displayed, committed, "{keys}");
        committed
    };
    (typed_marks(",."), typed_marks("[]/"))
}
/// The text of a setting's marks, as the settings window labels it.
fn label<const N: usize>(marks: [char; N]) -> String {
    marks.iter().collect()
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn physical_keypad_width_operators_and_candidate_digits() {
    use kanade_ipc::KeypadFallback;
    use kanade_mozc::NumpadCharacterForm::*;
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&default_worker(), profile.path()).unwrap();
    let id = mozc.create_session().unwrap();
    let keypad = |ch: char| Key {
        text: ch.into(),
        keypad: KeypadFallback::ToApplication as i32,
        ..Default::default()
    };
    // Every symbol is a single physical key, including the separate decimal
    // and comma keys. Ordinary punctuation uses its own settings.
    // Mozc widens ASCII '-' to U+2212. Its Windows output normalizer
    // converts U+2212 to U+FF0D when committing the composition.
    let fullwidth = if cfg!(windows) {
        "０１２３４５６７８９＊＋\u{ff0d}．／＝，"
    } else {
        "０１２３４５６７８９＊＋\u{2212}．／＝，"
    };
    for (form, expected) in [
        (FullWidth, fullwidth),
        (HalfWidth, "0123456789*+-./=,"),
        (InputMode, fullwidth),
    ] {
        mozc.set_input(InputSettings {
            numpad: form,
            ..Default::default()
        })
        .unwrap();
        mozc.set_privacy(Privacy::Private).unwrap();
        for ch in "0123456789*+-./=,".chars() {
            let out = mozc.key(id, &keypad(ch), "").unwrap();
            assert!(out.consumed && out.commit.is_none(), "{form:?} {ch}");
        }
        assert_eq!(
            mozc.submit(id).unwrap().commit.unwrap().value,
            expected,
            "{form:?}"
        );
    }
    for (form, digit) in [
        (InputMode, "２"),
        (FullWidth, "２"),
        (HalfWidth, "2"),
        (DirectInput, "2"),
    ] {
        mozc.set_input(InputSettings {
            numpad: form,
            ..Default::default()
        })
        .unwrap();
        typed(&mut mozc, id, "nihongo");
        let converted = mozc.key(id, &space(0), "").unwrap();
        assert!(converted.converting);
        let displayed = surface(&converted.preedit);
        let out = mozc.key(id, &keypad('2'), "").unwrap();
        assert!(out.consumed && !out.converting, "{form:?}");
        let applied = out.commit.as_ref().map(|c| c.value.as_str()).unwrap_or("");
        assert_eq!(
            format!("{applied}{}", surface(&out.preedit)),
            format!("{displayed}{digit}"),
            "{form:?}"
        );
        if form == DirectInput {
            assert!(out.preedit.segments.is_empty());
        }
        mozc.reset(id).unwrap();
    }
    for ch in "0123456789*+-./=,".chars() {
        let idle = mozc.key(id, &keypad(ch), "").unwrap();
        assert!(!idle.consumed && idle.commit.is_none() && idle.preedit.segments.is_empty());
    }
    typed(&mut mozc, id, "a");
    let composed = mozc.key(id, &keypad('8'), "").unwrap();
    assert_eq!(composed.commit.unwrap().value, "あ8");
    assert!(composed.consumed && composed.preedit.segments.is_empty());
    mozc.set_input(InputSettings::default()).unwrap();
    let passed = mozc.key(id, &keypad('2'), "").unwrap();
    assert!(!passed.consumed && passed.preedit.segments.is_empty());
    let old_mac = Key {
        keypad: KeypadFallback::AsText as i32,
        ..keypad('2')
    };
    assert_eq!(surface(&mozc.key(id, &old_mac, "").unwrap().preedit), "２");
    mozc.shutdown().unwrap();
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn ordinary_digit_is_unchanged_when_keypad_settings_change() {
    use kanade_mozc::NumpadCharacterForm::*;
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&default_worker(), profile.path()).unwrap();
    mozc.set_privacy(Privacy::Private).unwrap();
    let id = mozc.create_session().unwrap();
    let mut baseline = None;
    for form in [
        PlatformDefault,
        FullWidth,
        HalfWidth,
        DirectInput,
        InputMode,
        PlatformDefault,
    ] {
        mozc.set_input(InputSettings {
            numpad: form,
            ..Default::default()
        })
        .unwrap();
        let mut results = Vec::new();
        // Idle, composing (which can suggest), and the visible candidate list.
        for (prefix, convert) in [("", false), ("nihongo", false), ("nihongo", true)] {
            mozc.reset(id).unwrap();
            typed(&mut mozc, id, prefix);
            if convert {
                mozc.key(id, &space(0), "").unwrap();
            }
            let out = typed(&mut mozc, id, "2");
            results.push((
                out.converting,
                surface(&out.preedit),
                out.commit.map(|c| c.value),
            ));
        }
        assert_eq!(
            results,
            *baseline.get_or_insert_with(|| results.clone()),
            "{form:?}"
        );
    }
    mozc.shutdown().unwrap();
}
/// A Space with nothing composed, then a reading and a Space.
fn check_space(mozc: &mut Mozc, id: SessionId, fullwidth: bool, when: &str) {
    let idle = mozc.key(id, &space(0), "").unwrap();
    assert!(idle.preedit.segments.is_empty(), "{when}");
    if fullwidth {
        assert!(idle.consumed, "{when}");
        assert_eq!(idle.commit.unwrap().value, "\u{3000}", "{when}");
    } else {
        // The application types this space; the worker adds nothing.
        assert!(!idle.consumed, "{when}");
        assert!(idle.commit.is_none(), "{when}");
    }
    // With a reading the same key converts, whatever the setting.
    typed(mozc, id, "nihongo");
    let converted = mozc.key(id, &space(0), "").unwrap();
    assert!(converted.consumed && converted.converting, "{when}");
    assert!(converted.commit.is_none(), "{when}");
    assert_eq!(reading(&converted.preedit), "にほんご", "{when}");
    mozc.reset(id).unwrap();
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn shifted_tilde_remains_fullwidth_in_hiragana() {
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&default_worker(), profile.path()).unwrap();
    mozc.set_privacy(Privacy::Private).unwrap();
    for modifiers in [0, MOD_SHIFT] {
        for (input, expected) in [
            ("~", "〜"),
            ("a~", "あ〜"),
            ("~a", "〜あ"),
            ("~~", "〜〜"),
            ("nihongo~", "にほんご〜"),
        ] {
            // Mozc's Windows normalizer maps the wave dash to fullwidth tilde.
            let expected = if cfg!(windows) {
                expected.replace('〜', "～")
            } else {
                expected.to_owned()
            };
            let id = mozc.create_session().unwrap();
            let mut visible = String::new();
            for character in input.chars() {
                let out = mozc
                    .key(
                        id,
                        &Key {
                            text: character.to_string(),
                            modifiers: if character == '~' { modifiers } else { 0 },
                            ..Default::default()
                        },
                        "",
                    )
                    .unwrap();
                assert!(out.consumed, "modifiers={modifiers}");
                assert!(out.commit.is_none());
                visible = surface(&out.preedit);
            }
            assert_eq!(visible, expected);
            assert_eq!(mozc.submit(id).unwrap().commit.unwrap().value, expected);
            mozc.delete_session(id).unwrap();
        }
    }
    mozc.shutdown().unwrap();
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn an_idle_space_follows_its_setting_from_the_start_and_a_reading_still_converts() {
    for form in SpaceCharacterForm::ALL {
        let input = InputSettings {
            space: form,
            ..Default::default()
        };
        // Every key is sent in hiragana mode, where following the input mode
        // means fullwidth.
        let fullwidth = form != SpaceCharacterForm::HalfWidth;
        assert_eq!(input.fullwidth_idle_space(), fullwidth);
        let profile = tempfile::tempdir().unwrap();
        let mut mozc = Mozc::start_with(&default_worker(), profile.path(), input).unwrap();
        assert_eq!(mozc.input(), input);
        let id = mozc.create_session().unwrap();
        check_space(&mut mozc, id, fullwidth, "after the start");
        // A change of learning writes the configuration again, with the same
        // input settings, and so does a replacement of the worker.
        mozc.set_privacy(Privacy::Normal).unwrap();
        check_space(&mut mozc, id, fullwidth, "while learning");
        mozc.set_privacy(Privacy::Private).unwrap();
        check_space(&mut mozc, id, fullwidth, "in a private context");
        mozc.restart().unwrap();
        assert_eq!(mozc.input(), input);
        let id = mozc.create_session().unwrap();
        check_space(&mut mozc, id, fullwidth, "after a replacement");
        mozc.shutdown().unwrap();
    }
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn a_changed_space_setting_reaches_a_session_that_is_already_open() {
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&default_worker(), profile.path()).unwrap();
    // A worker started without settings types as Kanade always did.
    assert_eq!(mozc.input(), InputSettings::default());
    let id = mozc.create_session().unwrap();
    check_space(&mut mozc, id, false, "by default");
    for form in [
        SpaceCharacterForm::FullWidth,
        SpaceCharacterForm::HalfWidth,
        SpaceCharacterForm::InputMode,
        SpaceCharacterForm::HalfWidth,
    ] {
        let input = InputSettings {
            space: form,
            ..Default::default()
        };
        mozc.set_input(input).unwrap();
        // Telling it what it already holds changes nothing.
        mozc.set_input(input).unwrap();
        let fullwidth = form != SpaceCharacterForm::HalfWidth;
        check_space(&mut mozc, id, fullwidth, "right after the change");
        mozc.set_privacy(Privacy::Normal).unwrap();
        check_space(&mut mozc, id, fullwidth, "after learning was switched on");
        mozc.set_privacy(Privacy::Unknown).unwrap();
        check_space(&mut mozc, id, fullwidth, "after learning was switched off");
    }
    // A replacement can be given settings saved while it was not running.
    let wide = InputSettings {
        space: SpaceCharacterForm::FullWidth,
        ..Default::default()
    };
    mozc.restart_with(wide).unwrap();
    assert_eq!(mozc.input(), wide);
    let id = mozc.create_session().unwrap();
    check_space(&mut mozc, id, true, "after a replacement with new settings");
    mozc.shutdown().unwrap();
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn a_modified_idle_space_is_never_typed_fullwidth_by_the_setting() {
    let profile = tempfile::tempdir().unwrap();
    let wide = InputSettings {
        space: SpaceCharacterForm::FullWidth,
        ..Default::default()
    };
    let mut mozc = Mozc::start_with(&default_worker(), profile.path(), wide).unwrap();
    let id = mozc.create_session().unwrap();
    // A Command chord belongs to the system. It is not sent to the worker,
    // with nothing composed and during a composition alike.
    let chord = mozc.key(id, &space(MOD_META), "").unwrap();
    assert!(!chord.consumed && chord.commit.is_none());
    assert!(chord.preedit.segments.is_empty());
    let composing = typed(&mut mozc, id, "ka");
    let chord = mozc.key(id, &space(MOD_META), "").unwrap();
    assert!(!chord.consumed && chord.commit.is_none() && !chord.converting);
    assert_eq!(chord.preedit, composing.preedit);
    // The plain key still converts that composition.
    assert!(mozc.key(id, &space(0), "").unwrap().converting);
    mozc.reset(id).unwrap();
    // The pinned keymap gives Shift+Space the other width. A frontend leaves
    // that chord to the application while nothing is composed; if it ever
    // arrived here, it would still not be the fullwidth space of the setting.
    let shifted = mozc.key(id, &space(MOD_SHIFT), "").unwrap();
    assert!(shifted.preedit.segments.is_empty());
    assert!(shifted.commit.is_none_or(|commit| commit.value == " "));
    mozc.shutdown().unwrap();
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn punctuation_and_symbols_follow_their_settings() {
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&default_worker(), profile.path()).unwrap();
    mozc.set_privacy(Privacy::Private).unwrap();
    // This session stays open through every change.
    let id = mozc.create_session().unwrap();
    assert_eq!(marks(&mut mozc, id), ("、。".into(), "「」・".into()));
    for punctuation in PunctuationMethod::ALL {
        for symbols in SymbolMethod::ALL {
            let input = InputSettings {
                punctuation,
                symbols,
                ..Default::default()
            };
            mozc.set_input(input).unwrap();
            let expected = (label(punctuation.marks()), label(symbols.marks()));
            assert_eq!(marks(&mut mozc, id), expected, "right after the change");
            let fresh = mozc.create_session().unwrap();
            assert_eq!(marks(&mut mozc, fresh), expected, "in a new session");
            mozc.delete_session(fresh).unwrap();
        }
    }
    // The last choice survives a change of learning and a replacement.
    let last = (
        label(PunctuationMethod::CommaKuten.marks()),
        label(SymbolMethod::SquareBracketMiddleDot.marks()),
    );
    assert_eq!(last, ("，。".into(), "［］・".into()));
    mozc.set_privacy(Privacy::Normal).unwrap();
    assert_eq!(marks(&mut mozc, id), last, "while learning");
    mozc.set_privacy(Privacy::Unknown).unwrap();
    assert_eq!(
        marks(&mut mozc, id),
        last,
        "after learning was switched off"
    );
    mozc.restart().unwrap();
    let id = mozc.create_session().unwrap();
    assert_eq!(marks(&mut mozc, id), last, "after a replacement");
    mozc.shutdown().unwrap();
    // A worker started with a choice types it from its first key.
    for (punctuation, symbols) in PunctuationMethod::ALL.into_iter().zip(SymbolMethod::ALL) {
        let profile = tempfile::tempdir().unwrap();
        let input = InputSettings {
            punctuation,
            symbols,
            ..Default::default()
        };
        let mut mozc = Mozc::start_with(&default_worker(), profile.path(), input).unwrap();
        let id = mozc.create_session().unwrap();
        assert_eq!(
            marks(&mut mozc, id),
            (label(punctuation.marks()), label(symbols.marks())),
            "from the start"
        );
        mozc.shutdown().unwrap();
    }
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn a_change_of_input_settings_keeps_what_the_worker_learned() {
    let convert = |mozc: &mut Mozc, id: SessionId| {
        typed(mozc, id, "kami");
        mozc.key(id, &space(0), "").unwrap()
    };
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&default_worker(), profile.path()).unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    let initial = convert(&mut mozc, id);
    let baseline = initial.preedit.segments[0].value.clone();
    let learned = initial
        .candidates
        .iter()
        .find(|candidate| !candidate.transliteration && candidate.value != baseline)
        .unwrap()
        .value
        .clone();
    mozc.reset(id).unwrap();
    for _ in 0..4 {
        convert(&mut mozc, id);
        mozc.select(id, &learned).unwrap();
        mozc.submit(id).unwrap();
    }
    // Nothing was synced since. The change syncs before the worker reads its
    // history again, so the choice is still preferred afterwards.
    let comma = InputSettings {
        punctuation: PunctuationMethod::CommaPeriod,
        ..Default::default()
    };
    mozc.set_input(comma).unwrap();
    assert_eq!(convert(&mut mozc, id).preedit.segments[0].value, learned);
    mozc.reset(id).unwrap();
    // The change kept learning switched on, and it was written to disk.
    mozc.restart().unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    assert_eq!(convert(&mut mozc, id).preedit.segments[0].value, learned);
    mozc.reset(id).unwrap();
    assert_eq!(marks(&mut mozc, id).0, "，．");
    mozc.shutdown().unwrap();
}
