use super::*;
use kanade_session::FocusCandidate;

mod live_preview;

#[test]
fn a_selection_must_match_the_same_contiguous_span_of_complete_words() {
    let word = |reading: &str, value: &str| Word {
        reading: reading.into(),
        value: value.into(),
    };
    let words = [
        word("きょう", "今日"),
        word("かんじ", "漢字"),
        word("を", "を"),
        word("かく", "書く"),
    ];
    assert!(contains_selection(&words, &word("かんじを", "漢字を")));
    assert!(contains_selection(
        &words,
        &word("かんじをかく", "漢字を書く")
    ));
    for selection in [
        word("かんじ", "漢字を"),
        word("かんじを", "漢字"),
        word("かんじかく", "漢字書く"),
        word("じを", "字を"),
        word("かんじを", "感じを"),
        word("かんじが", "漢字を"),
    ] {
        assert!(!contains_selection(&words, &selection));
    }
    let missing = [word("かんじ", "漢字"), Word::default(), word("を", "を")];
    assert!(!contains_selection(&missing, &word("かんじを", "漢字を")));
}

fn conversion(parts: &[(&str, &str)], values: &[&str]) -> Snapshot {
    let focused_segment = parts.len() - 1;
    Snapshot {
        converting: true,
        focused_segment,
        preedit: Preedit {
            segments: parts
                .iter()
                .enumerate()
                .map(|(i, &(reading, value))| Segment {
                    reading: reading.into(),
                    value: value.into(),
                    focused: i == focused_segment,
                    value_utf16: utf16_len(value),
                })
                .collect(),
            cursor_utf16: parts.iter().map(|(_, v)| utf16_len(v)).sum(),
        },
        candidates: values
            .iter()
            .map(|&value| FocusCandidate {
                reading: parts[focused_segment].0.into(),
                value: value.into(),
                annotation: String::new(),
                history_deletable: false,
                transliteration: false,
            })
            .collect(),
        ..Snapshot::default()
    }
}

fn choices_with_spellings(snapshot: &Snapshot, literal: Option<&str>) -> Vec<Choice> {
    let mut engine = Engine::new(live_preview::LiveBackend::default(), None);
    let connection = engine.open(&Hello::for_input()).unwrap().connection;
    let mut session = engine.sessions.remove(&connection).unwrap();
    session.literal_spelling = literal.map(str::to_owned);
    let mut choices = mozc_choices(snapshot, usize::MAX);
    engine.add_spellings(
        &session,
        snapshot,
        &reading(&snapshot.preedit),
        &mut choices,
    );
    choices
}

#[test]
fn complete_kana_keeps_mozc_order_before_matching_english_spellings() {
    for (keys, reading, values, word) in [
        ("take", "たけ", ["竹", "丈", "たけ"], "take"),
        ("me", "め", ["目", "め", "芽"], "ME"),
        ("dame", "だめ", ["だめ", "駄目", "ダメ"], "dame"),
        ("kite", "きて", ["来て", "着て", "きて"], "kite"),
    ] {
        let snapshot = conversion(&[(reading, values[0])], &values);
        let choices = choices_with_spellings(&snapshot, Some(keys));
        assert!(
            choices
                .iter()
                .map(|c| c.value.as_str())
                .eq(values.into_iter().chain([word]))
        );
        assert_eq!(choices[1].source, CandidateSource::Mozc);
        assert_eq!(choices[3].source, CandidateSource::English);
    }
}

#[test]
fn ambiguous_spelling_defers_homophones_and_preserves_mozc_duplicates() {
    let snapshot = conversion(&[("あい", "愛")], &["愛", "アイ", "藍"]);
    let choices = choices_with_spellings(&snapshot, Some("ai"));
    assert!(
        choices
            .iter()
            .map(|c| c.value.as_str())
            .eq(["愛", "アイ", "藍", "AI", "EYE", "eyes", "aye"])
    );

    let values = ["竹", "丈", "take", "たけ"];
    let mut snapshot = conversion(&[("たけ", "竹")], &values);
    snapshot.candidates[2].transliteration = true;
    let choices = choices_with_spellings(&snapshot, Some("take"));
    assert!(choices.iter().map(|c| c.value.as_str()).eq(values));
    assert_eq!(choices[2].source, CandidateSource::Mozc);
    assert!(choices[2].transliteration);
}

#[test]
fn remaining_latin_letters_and_reading_only_hits_keep_the_second_slot() {
    for (keys, reading, word) in [
        (Some("monday"), "もんだｙ", "Monday"),
        (Some("google"), "ごおgぇ", "Google"),
        (None, "まんでー", "Monday"),
        (Some("raito"), "らいと", "light"),
    ] {
        let snapshot = conversion(&[(reading, reading)], &[reading, "別候補"]);
        let choices = choices_with_spellings(&snapshot, keys);
        assert_eq!(choices[1].value, word);
        assert_eq!(choices[1].source, CandidateSource::English);
    }
}

fn choices_with_emoji(snapshot: &Snapshot) -> Vec<Choice> {
    let mut choices = mozc_choices(snapshot, usize::MAX);
    insert_emoji(
        &mut choices,
        kanade_emoji::Catalog::bundled(),
        snapshot,
        &reading(&snapshot.preedit),
        &[],
    );
    choices
}

#[test]
fn later_emoji_keep_existing_slots_and_share_the_catalog_limit() {
    let values = ["ロケット", "矢印", "日本語", "甲", "乙", "丙", "丁"];
    let snapshot = conversion(&[("にほんご", "ロケット")], &values);
    let initial = choices_with_emoji(&snapshot);
    assert_eq!(initial[6].value, "🚀");
    let mut displayed = initial.clone();
    for value in ["矢印", "日本語", "ロケット"] {
        let moved = conversion(&[("にほんご", value)], &values);
        let mut choices = mozc_choices(&moved, usize::MAX);
        insert_emoji(
            &mut choices,
            kanade_emoji::Catalog::bundled(),
            &moved,
            "にほんご",
            &displayed,
        );
        assert_eq!(choices.len(), values.len() + kanade_emoji::LIMIT);
        assert!(
            choices
                .iter()
                .zip(&displayed)
                .all(|(a, b)| a.value == b.value)
        );
        displayed = choices;
    }
}

#[test]
fn retained_emoji_are_scoped_to_the_original_focused_segment_and_boundaries() {
    let mut engine = Engine::new(live_preview::LiveBackend::default(), None);
    let connection = engine.open(&Hello::for_input()).unwrap().connection;
    let mut session = engine.sessions.remove(&connection).unwrap();
    let values = ["ロケット", "日本語"];
    let first = conversion(&[("この", "この"), ("にほんご", "ロケット")], &values);
    engine.refresh_choices(&mut session, &first);
    session.snapshot = first;
    let moved = conversion(&[("この", "この"), ("にほんご", "日本語")], &values);
    engine.refresh_choices(&mut session, &moved);
    let rocket = session.choices.iter().find(|c| c.value == "🚀").unwrap();
    assert!(!rocket.whole_reading);
    assert_eq!(rocket.reading, "にほんご");
    session.snapshot = moved.clone();
    let mut other = moved.clone();
    other.focused_segment = 0;
    assert!(displayed_choices(&session, &other).is_empty());
    let resized = conversion(&[("このに", "このに"), ("ほんご", "本語")], &["本語"]);
    assert!(displayed_choices(&session, &resized).is_empty());
    engine.refresh_choices(&mut session, &Snapshot::default());
    engine.refresh_choices(&mut session, &moved);
    assert!(!session.choices.iter().any(|c| c.value == "🚀"));
}

#[test]
fn a_miss_keeps_even_mozc_variation_sequences_in_order() {
    let values = ["日本語", "❤", "❤️", "にほんご"];
    let snapshot = conversion(&[("にほんご", "日本語")], &values);
    let choices = choices_with_emoji(&snapshot);
    assert!(choices.iter().all(|c| c.source == CandidateSource::Mozc));
    assert!(choices.iter().map(|c| c.value.as_str()).eq(values));
}

#[test]
fn both_lookups_replace_only_the_last_equivalent_slot() {
    let snapshot = conversion(
        &[("あかいはーと", "赤いハート")],
        &["赤いハート", "❤", "赤いはーと", "❤︎", "♥"],
    );
    let choices = choices_with_emoji(&snapshot);
    assert!(
        choices
            .iter()
            .map(|c| c.value.as_str())
            .eq(["赤いハート", "赤いはーと", "❤️", "♥"])
    );
    assert_eq!(choices[2].source, CandidateSource::Emoji);
    assert!(choices[2].whole_reading);
    assert_eq!(choices[2].reading, "あかいはーと");
}

#[test]
fn segment_fallback_requires_three_characters_and_replaces_only_that_segment() {
    for (reading, value, expected) in [
        ("いぬ", "犬", None),
        ("はーと", "ハート", Some("❤️")),
        ("ろけっと", "ロケット", Some("🚀")),
    ] {
        let snapshot = conversion(&[("わたしの", "私の"), (reading, value)], &[value]);
        let choices = choices_with_emoji(&snapshot);
        if let Some(emoji) = expected {
            let hit = choices.iter().find(|c| c.value == emoji).unwrap();
            assert!(!hit.whole_reading);
            assert_eq!(hit.reading, reading);
        } else {
            assert_eq!(choices.len(), 1);
        }
    }
}

#[test]
fn terms_keep_the_first_choice_and_the_source_of_existing_values() {
    let snapshot = conversion(&[("こうせい", "構成")], &["構成", "校正"]);
    let mut choices = mozc_choices(&snapshot, usize::MAX);
    insert_terms(
        &mut choices,
        ["公正", "校正", "更生"].into_iter().map(String::from),
        "こうせい",
        "学習した語",
        CandidateSource::Learned,
        false,
    );
    insert_terms(
        &mut choices,
        ["公正", "厚生"].into_iter().map(String::from),
        "こうせい",
        "プロジェクトの語",
        CandidateSource::Project,
        true,
    );
    assert!(
        choices
            .iter()
            .map(|c| c.value.as_str())
            .eq(["構成", "厚生", "公正", "更生", "校正"])
    );
    assert_eq!(choices[1].source, CandidateSource::Project);
    assert!(choices[1].whole_reading);
    assert_eq!(choices[2].source, CandidateSource::Learned);
    assert!(!choices[2].whole_reading);
    assert_eq!(choices[4].source, CandidateSource::Mozc);
}

#[test]
fn full_catalog_page_follows_six_ordinary_choices() {
    let snapshot = conversion(
        &[("かお", "顔")],
        &["顔", "かお", "カオ", "佳央", "花緒", "佳緒", "香緒"],
    );
    let choices = choices_with_emoji(&snapshot);
    let hits = kanade_emoji::Catalog::bundled().lookup("かお");
    assert_eq!(hits.len(), kanade_emoji::LIMIT);
    assert_eq!(choices.len(), 7 + hits.len());
    assert!(
        choices[6..choices.len() - 1]
            .iter()
            .map(|c| c.value.as_str())
            .eq(hits)
    );
    assert_eq!(choices.last().unwrap().value, "香緒");
}

#[test]
fn frozen_order_follows_surfaces_and_keeps_current_annotations() {
    let snapshot = conversion(&[("こうせい", "構成")], &["構成", "校正", "更生", "厚生"]);
    let mut choices = mozc_choices(&snapshot, usize::MAX);
    let mut frozen = refine::Frozen::capture(&snapshot, &choices).unwrap();
    assert!(frozen.restore(&snapshot, &mut choices));
    assert_eq!(choices[0].value, "構成");
    frozen.hint = Some("更生".into());
    choices.rotate_left(1);
    choices[0].annotation = "辞書".into();
    assert!(frozen.restore(&snapshot, &mut choices));
    assert!(
        choices
            .iter()
            .map(|c| c.value.as_str())
            .eq(["構成", "校正", "更生", "厚生"])
    );
    assert_eq!(choices[1].annotation, "辞書");
    assert_eq!(choices[2].annotation, "文脈");
    choices[2].annotation = "既存".into();
    assert!(frozen.restore(&snapshot, &mut choices));
    assert_eq!(choices[2].annotation, "既存");
}

#[test]
fn changed_list_or_reading_does_not_restore_even_part_of_the_order() {
    let mut snapshot = conversion(&[("こうせい", "構成")], &["構成", "校正", "更生"]);
    let mut choices = mozc_choices(&snapshot, usize::MAX);
    let frozen = refine::Frozen::capture(&snapshot, &choices).unwrap();
    choices.reverse();
    choices[2].value = "厚生".into();
    assert!(!frozen.restore(&snapshot, &mut choices));
    assert!(
        choices
            .iter()
            .map(|c| c.value.as_str())
            .eq(["更生", "校正", "厚生"])
    );
    choices[2].value = "構成".into();
    snapshot.preedit.segments[0].reading = "こうせいし".into();
    assert!(!frozen.restore(&snapshot, &mut choices));
    assert_eq!(choices[0].value, "更生");
}

#[test]
fn a_frozen_sentence_requires_the_same_reading_and_segment_boundaries() {
    let snapshot = conversion(
        &[("かめら", "カメラ"), ("で", "で"), ("とります", "取ります")],
        &["取ります", "撮ります"],
    );
    let mut choices = mozc_choices(&snapshot, usize::MAX);
    let mut frozen = refine::Frozen::capture(&snapshot, &choices).unwrap();
    let sentence = Choice::sentence(
        "カメラで撮ります".into(),
        reading(&snapshot.preedit),
        CandidateSource::Llm,
    );
    frozen.set_sentence(&snapshot, &sentence);
    assert!(frozen.restore(&snapshot, &mut choices));

    // The focused segment and all its choices are unchanged in both cases.
    for (first, second) in [("びでお", "で"), ("かめ", "らで")] {
        let mut changed = snapshot.clone();
        changed.preedit.segments[0].reading = first.into();
        changed.preedit.segments[1].reading = second.into();
        assert!(!frozen.restore(&changed, &mut choices));
    }
}

#[test]
fn reuse_requires_the_original_boundaries_and_all_candidate_metadata() {
    let mut first = conversion(
        &[("かめら", "カメラ"), ("で", "で"), ("とります", "取ります")],
        &["取ります", "撮ります", "撮ります"],
    );
    first.consumed = true;
    let mut moved = first.clone();
    moved.preedit.segments[2].value = "撮ります".into();
    moved.selected = 1;
    assert!(same_conversion(&first, &moved));
    let changed = |edit: fn(&mut Snapshot)| {
        let mut other = moved.clone();
        edit(&mut other);
        assert!(!same_conversion(&first, &other));
    };
    changed(|s| {
        s.preedit.segments[0].reading = "かめ".into();
        s.preedit.segments[1].reading = "らで".into();
    });
    changed(|s| s.focused_segment = 0);
    changed(|s| s.preedit.segments[0].value = "亀ら".into());
    changed(|s| s.candidates[2].annotation = "辞書".into());
    changed(|s| s.candidates[2].reading = "とる".into());
    changed(|s| s.candidates[2].value = "録ります".into());
    changed(|s| s.candidates[2].transliteration = true);
    changed(|s| s.candidates[2].history_deletable = true);
    changed(|s| s.candidates.swap(0, 1));
    changed(|s| s.synthetic_preview = true);
    first.synthetic_preview = true;
    assert!(!same_conversion(&first, &moved));
}

#[test]
#[ignore = "表示済みの候補順の復元を release で計測する"]
fn benchmark_frozen_order() {
    use std::{hint::black_box, time::Instant};
    const RUNS: u32 = 2000;
    for count in [9, 128] {
        let values: Vec<_> = (0..count).map(|i| format!("候補{i}")).collect();
        let snapshot = conversion(
            &[("こうほ", "候補0")],
            &values.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let mut choices = mozc_choices(&snapshot, usize::MAX);
        let frozen = refine::Frozen::capture(&snapshot, &choices).unwrap();
        for case in ["same", "rotated"] {
            let mut run = || {
                if case == "rotated" {
                    choices.rotate_left(1);
                }
                assert!(frozen.restore(black_box(&snapshot), black_box(&mut choices)));
            };
            for _ in 0..500 {
                run();
            }
            for _ in 0..7 {
                let start = Instant::now();
                for _ in 0..RUNS {
                    run();
                }
                println!("{case} {count} {} ns", (start.elapsed() / RUNS).as_nanos());
            }
        }
    }
}

#[test]
#[ignore = "候補生成の手動計測用。release で実行する"]
fn benchmark_emoji_choices() {
    use std::{hint::black_box, time::Instant};
    const RUNS: u32 = 2000;
    for (case, reading, value, count) in [
        ("miss", "にほんご", "日本語", 9),
        ("miss", "にほんご", "日本語", 128),
        ("hit", "あかいはーと", "赤いハート", 9),
        ("full", "かお", "顔", 128),
    ] {
        let mut values: Vec<_> = (0..count).map(|i| format!("候補{i}")).collect();
        values[0] = value.into();
        if case == "hit" {
            values[1] = "❤".into();
        }
        let snapshot = conversion(
            &[(reading, value)],
            &values.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let run = || drop(black_box(choices_with_emoji(black_box(&snapshot))));
        for _ in 0..500 {
            run();
        }
        for _ in 0..7 {
            let start = Instant::now();
            for _ in 0..RUNS {
                run();
            }
            println!("{case} {count} {} ns", (start.elapsed() / RUNS).as_nanos());
        }
    }
}
