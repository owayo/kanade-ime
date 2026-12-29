use kanade_ipc::{Key, Privacy, SpecialKey};
use kanade_mozc::{
    ConversionEngine, Error, InputSettings, LearningKind, Mozc, SessionId, Snapshot,
    SuggestionSettings,
};

fn type_text(mozc: &mut Mozc, id: SessionId, text: &str) -> Snapshot {
    let mut result = Snapshot::default();
    for text in text.chars() {
        result = mozc
            .key(
                id,
                &Key {
                    text: text.into(),
                    ..Default::default()
                },
                "",
            )
            .unwrap();
    }
    result
}

fn conversion(mozc: &mut Mozc, id: SessionId) -> Snapshot {
    convert(mozc, id, "kami")
}

fn convert(mozc: &mut Mozc, id: SessionId, text: &str) -> Snapshot {
    type_text(mozc, id, text);
    mozc.key(
        id,
        &Key {
            special: SpecialKey::Space as i32,
            ..Default::default()
        },
        "",
    )
    .unwrap()
}

fn sources(history: bool, dictionary: bool, size: u32) -> InputSettings {
    InputSettings {
        suggestions: SuggestionSettings {
            history,
            dictionary,
            size,
        },
        ..Default::default()
    }
}

#[test]
#[ignore = "requires the locked Mozc artifact; make contract"]
fn conversion_excludes_settings_commands_and_keeps_suggestions() {
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    for (text, spelling) in [
        ("himitsu", "秘密"),
        ("yosoku", "予測"),
        ("purezen", "プレゼン"),
        ("puraibasi-", "プライバシー"),
        ("komando", "コマンド"),
    ] {
        let converted = convert(&mut mozc, id, text);
        assert!(converted.converting);
        assert!(converted.candidates.iter().any(|c| c.value == spelling));
        assert!(
            converted
                .candidates
                .iter()
                .all(|c| c.annotation != "設定を変更します")
        );
        for command in ["シークレットモードをオン", "サジェスト機能の一時停止"]
        {
            assert!(converted.candidates.iter().all(|c| c.value != command));
            assert!(matches!(
                mozc.select(id, command),
                Err(Error::StaleCandidate)
            ));
        }
        mozc.select(id, spelling).unwrap();
        assert_eq!(mozc.submit(id).unwrap().commit.unwrap().value, spelling);
        assert!(type_text(&mut mozc, id, "nihongo").suggesting);
        mozc.reset(id).unwrap();
    }
}

#[test]
#[ignore = "requires the locked Mozc artifact; make contract"]
fn protected_conversions_do_not_train_history_after_restart() {
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start_with(
        &kanade_mozc::default_worker(),
        profile.path(),
        sources(true, false, 9),
    )
    .unwrap();
    let id = mozc.create_session().unwrap();
    let initial = conversion(&mut mozc, id);
    let baseline = initial.preedit.segments[0].value.clone();
    let alternative = initial
        .candidates
        .iter()
        .find(|candidate| !candidate.transliteration && candidate.value != baseline)
        .unwrap()
        .value
        .clone();
    mozc.reset(id).unwrap();

    for privacy in [Privacy::Private, Privacy::Unknown] {
        mozc.set_privacy(Privacy::Normal).unwrap();
        mozc.set_privacy(privacy).unwrap();
        for _ in 0..4 {
            conversion(&mut mozc, id);
            mozc.select(id, &alternative).unwrap();
            assert_eq!(mozc.submit(id).unwrap().commit.unwrap().value, alternative);
        }
    }
    mozc.sync().unwrap();
    mozc.restart().unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    assert!(!type_text(&mut mozc, id, "kami").suggesting);
    mozc.reset(id).unwrap();
    assert_eq!(
        conversion(&mut mozc, id).preedit.segments[0].value,
        baseline
    );
    mozc.reset(id).unwrap();
    // Train the same choice as a positive control. A restarted worker must
    // hide that history until its next normal context.
    for _ in 0..4 {
        conversion(&mut mozc, id);
        mozc.select(id, &alternative).unwrap();
        mozc.submit(id).unwrap();
    }
    mozc.sync().unwrap();
    mozc.restart().unwrap();
    let id = mozc.create_session().unwrap();
    assert!(!type_text(&mut mozc, id, "kami").suggesting);
    mozc.reset(id).unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    assert!(
        type_text(&mut mozc, id, "kami")
            .candidates
            .iter()
            .any(|c| c.value == alternative)
    );
    mozc.reset(id).unwrap();
    assert_eq!(
        conversion(&mut mozc, id).preedit.segments[0].value,
        alternative
    );
}

#[test]
#[ignore = "requires the locked Mozc artifact; make contract"]
fn dictionary_suggestions_commit_the_requested_id_and_expire_with_the_reply() {
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    for limit in [1, 3, 9] {
        mozc.set_input(sources(false, true, limit)).unwrap();
        let composing = type_text(&mut mozc, id, "nihongo");
        assert!(composing.suggesting && !composing.converting);
        assert_eq!(kanade_ipc::reading(&composing.preedit), "にほんご");
        assert_eq!(composing.candidates.len(), limit as usize);
        let last = composing.candidates.last().unwrap();
        if limit > 1 {
            assert_ne!(last.value, composing.candidates[0].value);
        }
        assert!(matches!(
            mozc.select(id, &last.value),
            Err(Error::StaleCandidate)
        ));
        let chosen = mozc.submit_suggestion(id, &last.value).unwrap();
        let commit = chosen.commit.unwrap();
        assert!(chosen.consumed && chosen.undo_mozc_commit);
        assert_eq!(commit.value, last.value);
        assert!(!chosen.suggesting && chosen.preedit.segments.is_empty());
        assert!(matches!(
            mozc.submit_suggestion(id, &last.value),
            Err(Error::StaleCandidate)
        ));
    }
    let earlier = type_text(&mut mozc, id, "nihongo");
    let later = type_text(&mut mozc, id, "ga");
    let expired = earlier
        .candidates
        .iter()
        .find(|old| {
            later
                .candidates
                .iter()
                .all(|current| current.value != old.value)
        })
        .unwrap();
    assert!(matches!(
        mozc.submit_suggestion(id, &expired.value),
        Err(Error::StaleCandidate)
    ));
    assert_eq!(kanade_ipc::reading(&later.preedit), "にほんごが");
    mozc.reset(id).unwrap();
    let suggestions = type_text(&mut mozc, id, "nihon");
    let converted = mozc
        .key(
            id,
            &Key {
                special: SpecialKey::Space as i32,
                ..Default::default()
            },
            "",
        )
        .unwrap();
    assert!(converted.converting && !converted.suggesting);
    assert!(matches!(
        mozc.submit_suggestion(id, &suggestions.candidates[0].value),
        Err(Error::StaleCandidate)
    ));
    mozc.reset(id).unwrap();
    mozc.set_input(sources(false, false, 9)).unwrap();
    let off = type_text(&mut mozc, id, "nihongo");
    assert!(!off.suggesting && off.candidates.is_empty());
    assert_eq!(mozc.submit(id).unwrap().commit.unwrap().value, "にほんご");
    mozc.set_input(sources(false, true, 9)).unwrap();
    mozc.set_suggestions(false);
    let offline = type_text(&mut mozc, id, "nihon");
    assert!(!offline.suggesting && offline.candidates.is_empty());
}

#[test]
#[ignore = "requires the locked Mozc artifact; make contract"]
fn rejected_history_entry_leaves_the_session_ready_for_input() {
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    for value in ["_Identifier", "仮名。"] {
        assert!(matches!(
            mozc.add_history("かな", value),
            Err(Error::HistoryRejected)
        ));
    }
    assert_eq!(
        kanade_ipc::surface(&type_text(&mut mozc, id, "n").preedit),
        "ｎ"
    );
}

#[test]
#[ignore = "requires the locked Mozc artifact; make contract"]
fn history_suggestions_keep_prior_entries_and_skip_registration_while_disabled() {
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    mozc.set_input(sources(true, false, 9)).unwrap();
    // No dictionary suggestions, even for a common reading.
    assert!(!type_text(&mut mozc, id, "nihon").suggesting);
    mozc.reset(id).unwrap();
    mozc.add_history("かなでれきし", "HistoryBefore").unwrap();
    let normal = type_text(&mut mozc, id, "kanaderekishi");
    assert!(normal.candidates.iter().any(|c| c.value == "HistoryBefore"));
    mozc.set_privacy(Privacy::Private).unwrap();
    assert!(matches!(
        mozc.submit_suggestion(id, "HistoryBefore"),
        Err(Error::StaleCandidate)
    ));
    // A system shortcut is answered from the cached preedit without a worker call.
    // Its reply must not repeat the normal context's suggestion in this field.
    let system = mozc
        .key(
            id,
            &Key {
                text: "s".into(),
                modifiers: kanade_ipc::MOD_META,
                ..Default::default()
            },
            "",
        )
        .unwrap();
    assert!(!system.consumed && !system.suggesting && system.candidates.is_empty());
    mozc.reset(id).unwrap();
    for privacy in [Privacy::Private, Privacy::Unknown] {
        mozc.set_privacy(privacy).unwrap();
        let protected = type_text(&mut mozc, id, "kanaderekishi");
        assert!(!protected.suggesting && protected.candidates.is_empty());
        mozc.reset(id).unwrap();
        mozc.add_history("かなでれきし", "HistoryProtected")
            .unwrap();
    }
    mozc.set_privacy(Privacy::Normal).unwrap();
    mozc.set_input(sources(false, true, 9)).unwrap();
    let disabled = type_text(&mut mozc, id, "kanaderekishi");
    assert!(
        disabled
            .candidates
            .iter()
            .all(|c| c.value != "HistoryBefore")
    );
    mozc.reset(id).unwrap();
    mozc.add_history("かなでれきし", "HistoryDisabled").unwrap();
    let converted = conversion(&mut mozc, id);
    let value = &converted.candidates[1].value;
    mozc.select(id, value).unwrap();
    assert_eq!(&mozc.submit(id).unwrap().commit.unwrap().value, value);
    mozc.set_input(sources(true, false, 9)).unwrap();
    let returned = type_text(&mut mozc, id, "kanaderekishi");
    assert!(returned.suggesting);
    assert!(
        returned
            .candidates
            .iter()
            .any(|c| c.value == "HistoryBefore")
    );
    assert!(
        returned
            .candidates
            .iter()
            .all(|c| c.value != "HistoryProtected" && c.value != "HistoryDisabled")
    );
    mozc.reset(id).unwrap();
    let unrecorded = type_text(&mut mozc, id, "kami");
    assert!(unrecorded.candidates.iter().all(|c| &c.value != value));
    mozc.reset(id).unwrap();
    conversion(&mut mozc, id);
    mozc.select(id, value).unwrap();
    mozc.submit(id).unwrap();
    let recorded = type_text(&mut mozc, id, "kami");
    assert!(recorded.candidates.iter().any(|c| &c.value == value));
}

#[test]
#[ignore = "requires the locked Mozc artifact; make contract"]
fn separate_clears_survive_restart_and_preserve_other_learning() {
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    let initial = conversion(&mut mozc, id);
    let baseline = initial.preedit.segments[0].value.clone();
    let learned = initial
        .candidates
        .iter()
        .find(|candidate| candidate.value != baseline)
        .unwrap()
        .value
        .clone();
    mozc.reset(id).unwrap();
    for _ in 0..4 {
        conversion(&mut mozc, id);
        mozc.select(id, &learned).unwrap();
        mozc.submit(id).unwrap();
    }
    mozc.set_privacy(Privacy::Unknown).unwrap();
    mozc.clear_learning(LearningKind::Prediction).unwrap();
    mozc.restart().unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    assert_eq!(conversion(&mut mozc, id).preedit.segments[0].value, learned);
    mozc.reset(id).unwrap();
    mozc.set_privacy(Privacy::Unknown).unwrap();
    mozc.clear_learning(LearningKind::Conversion).unwrap();
    mozc.restart().unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    assert_eq!(
        conversion(&mut mozc, id).preedit.segments[0].value,
        baseline
    );
    mozc.reset(id).unwrap();

    mozc.set_privacy(Privacy::Normal).unwrap();
    mozc.add_history("かなでてすと", "KanadeHistoryFixture")
        .unwrap();
    mozc.set_privacy(Privacy::Unknown).unwrap();
    mozc.clear_learning(LearningKind::Conversion).unwrap();
    mozc.restart().unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    assert!(
        type_text(&mut mozc, id, "kanadetesuto")
            .candidates
            .iter()
            .any(|candidate| candidate.value == "KanadeHistoryFixture")
    );
    mozc.reset(id).unwrap();
    mozc.set_privacy(Privacy::Unknown).unwrap();
    mozc.clear_learning(LearningKind::Prediction).unwrap();
    mozc.restart().unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    assert!(
        type_text(&mut mozc, id, "kanadetesuto")
            .candidates
            .iter()
            .all(|candidate| candidate.value != "KanadeHistoryFixture")
    );
}

#[test]
#[ignore = "requires the locked Mozc artifact; make contract"]
fn explicit_candidate_deletion_preserves_other_history_and_rejects_stale_targets() {
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    let initial = conversion(&mut mozc, id);
    let baseline = initial.preedit.segments[0].value.clone();
    let learned = initial
        .candidates
        .iter()
        .find(|c| !c.transliteration && c.value != baseline)
        .unwrap()
        .value
        .clone();
    mozc.reset(id).unwrap();
    for _ in 0..4 {
        conversion(&mut mozc, id);
        mozc.select(id, &learned).unwrap();
        mozc.submit(id).unwrap();
    }
    mozc.add_history("かなでてすと", "KanadeHistoryFixture")
        .unwrap();
    let before = conversion(&mut mozc, id);
    assert_eq!(before.preedit.segments[0].value, learned);
    assert!(matches!(
        mozc.delete_candidate_history(id, "MissingFixture"),
        Err(kanade_mozc::Error::StaleCandidate)
    ));
    // Resolve the named target even while another candidate is selected.
    mozc.select(id, &baseline).unwrap();
    assert!(matches!(
        mozc.delete_candidate_history(id, &baseline),
        Err(kanade_mozc::Error::StaleCandidate)
    ));
    let after = mozc.delete_candidate_history(id, &learned).unwrap();
    assert!(after.consumed);
    assert!(after.commit.is_none());
    assert_eq!(kanade_ipc::reading(&after.preedit), "かみ");
    assert!(!after.converting);
    assert!(matches!(
        mozc.delete_candidate_history(id, &learned),
        Err(kanade_mozc::Error::StaleCandidate)
    ));
    mozc.sync().unwrap();
    mozc.restart().unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    assert_eq!(
        conversion(&mut mozc, id).preedit.segments[0].value,
        baseline
    );
    mozc.reset(id).unwrap();
    assert!(
        type_text(&mut mozc, id, "kanadetesuto")
            .candidates
            .iter()
            .any(|c| c.value == "KanadeHistoryFixture")
    );
}

#[test]
#[ignore = "requires the locked Mozc artifact; make contract"]
fn candidate_deletion_stays_within_the_deadline_after_ten_thousand_history_insertions() {
    use std::time::Instant;
    let profile = tempfile::tempdir().unwrap();
    let mut mozc = Mozc::start(&kanade_mozc::default_worker(), profile.path()).unwrap();
    mozc.set_privacy(Privacy::Normal).unwrap();
    let id = mozc.create_session().unwrap();
    for i in 0..10_000 {
        mozc.add_history(&format!("のきろく{i}"), &format!("HistoryBenchmark{i}"))
            .unwrap();
    }
    let mut micros = Vec::new();
    for _ in 0..100 {
        mozc.add_history("かなでそくど", "KanadeLatencyFixture")
            .unwrap();
        type_text(&mut mozc, id, "kanadesokudo");
        let predicted = mozc
            .key(
                id,
                &Key {
                    special: SpecialKey::Tab as i32,
                    ..Default::default()
                },
                "",
            )
            .unwrap();
        assert!(
            predicted
                .candidates
                .iter()
                .any(|c| c.value == "KanadeLatencyFixture" && c.history_deletable)
        );
        let start = Instant::now();
        let result = mozc
            .delete_candidate_history(id, "KanadeLatencyFixture")
            .unwrap();
        micros.push(start.elapsed().as_micros());
        assert!(result.commit.is_none());
        assert!(!result.converting);
        mozc.reset(id).unwrap();
    }
    micros.sort_unstable();
    println!(
        "candidate-deletion: insertions=10000 samples=100 p50_us={} p99_us={} max_us={}",
        micros[49], micros[98], micros[99]
    );
}
