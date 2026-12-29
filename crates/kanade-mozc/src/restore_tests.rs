// SPDX-License-Identifier: MIT
//! Compare reconstruction with the former prediction-enabled requests on a clean profile.
use super::*;

fn special(key: SpecialKey) -> Key {
    Key {
        special: key as i32,
        ..Default::default()
    }
}

fn vowel() -> Key {
    Key {
        text: "o".into(),
        ..Default::default()
    }
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn shift_enter_cannot_commit_an_unseen_suggestion_after_restore() {
    let profile = tempfile::tempdir().unwrap();
    let mut worker = Mozc::start(&default_worker(), profile.path()).unwrap();
    worker.set_privacy(Privacy::Normal).unwrap();
    let id = worker.create_session().unwrap();
    let shift_enter = Key {
        modifiers: ipc::MOD_SHIFT,
        ..special(SpecialKey::Enter)
    };

    let reading = "にほんご";
    for cursor in 0..=ipc::utf16_len(reading) {
        let restored = worker.restore_at(id, reading, cursor).unwrap();
        assert!(!restored.suggesting);
        // Shift+Enter accepts the first suggestion if Mozc still has one.
        let after = worker.key(id, &shift_enter, "").unwrap();
        assert!(after.commit.is_none());
        assert!(after.preedit.matches_reading(reading, cursor));
        let resumed = worker.key(id, &vowel(), "").unwrap();
        assert!(resumed.suggesting);
        worker.reset(id).unwrap();
    }
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn restoring_without_prediction_preserves_the_composer_and_conversion() {
    let profile = tempfile::tempdir().unwrap();
    let mut worker = Mozc::start(&default_worker(), profile.path()).unwrap();
    worker.set_privacy(Privacy::Normal).unwrap();
    let sources = worker.suggestion_sources();
    assert!(sources.is_some());
    let reference = worker.create_session().unwrap();
    let live = worker.create_session().unwrap();

    for (reading, cursor, pending, multiple) in [
        ("にほんご", 4, false, false),
        ("にほんｇ", 4, true, false),
        ("かな", 1, false, false),
        ("わたしはねこがすきです", 11, false, true),
    ] {
        let before = worker
            .restore_reading(reference, reading, cursor, sources)
            .unwrap();
        let after = worker.restore_at(live, reading, cursor).unwrap();
        assert!(after.preedit.matches_reading(reading, cursor));
        assert!(before.preedit == after.preedit);
        assert!(!after.suggesting && after.candidates.is_empty());
        assert!(worker.sessions[&live].candidates.is_empty());
        if reading == "にほんご" {
            assert!(before.suggesting);
        }
        if pending {
            let expected = worker.key(reference, &vowel(), "").unwrap();
            let resumed = worker.key(live, &vowel(), "").unwrap();
            assert!(resumed.preedit.matches_reading("にほんご", 4));
            assert!(resumed.suggesting && resumed == expected);
        }
        let space = special(SpecialKey::Space);
        let expected = worker.key(reference, &space, "").unwrap();
        let converted = worker.key(live, &space, "").unwrap();
        assert!(converted.converting && converted.commit.is_none());
        assert!(converted == expected);
        let count = converted.preedit.segments.len();
        assert!(!multiple || count > 1);
        for _ in 1..count {
            let right = special(SpecialKey::Right);
            let expected = worker.key(reference, &right, "").unwrap();
            assert!(worker.key(live, &right, "").unwrap() == expected);
        }
        worker.reset(reference).unwrap();
        worker.reset(live).unwrap();
    }

    // Offline evaluation may explicitly enable or disable prediction.
    for enabled in [false, true] {
        worker.set_suggestions(enabled);
        worker.restore(live, "にほんｇ").unwrap();
        let resumed = worker.key(live, &vowel(), "").unwrap();
        assert!(resumed.preedit.matches_reading("にほんご", 4));
        assert_eq!(resumed.suggesting, enabled);
        worker.reset(live).unwrap();
    }
}

#[derive(Default)]
struct Sample {
    elapsed: Duration,
    restores: usize,
    splits: usize,
    predictions: usize,
}

// Time only the worker exchanges for the whole sentence and the same four
// possible cuts. Count a cut once both halves finish inside the search budget.
fn search(worker: &mut Mozc, whole: &str, cuts: &[(&str, &str)], previous: bool) -> Sample {
    worker.set_suggestions(previous);
    let mut sample = Sample::default();
    let start = Instant::now();
    let deadline = start + Duration::from_millis(80);
    let id = worker.create_session().unwrap();
    let mut convert = |worker: &mut Mozc, reading: &str| {
        let restored = if previous {
            worker.restore_reading(
                id,
                reading,
                ipc::utf16_len(reading),
                worker.suggestion_sources(),
            )
        } else {
            worker.restore(id, reading)
        }
        .unwrap();
        sample.restores += 1;
        sample.predictions += usize::from(restored.suggesting);
        let snap = worker.key(id, &special(SpecialKey::Space), "").unwrap();
        assert!(snap.converting && snap.commit.is_none());
        assert!(ipc::reading(&snap.preedit) == reading);
        snap.preedit.segments.len()
    };
    for _ in 1..convert(worker, whole) {
        worker.key(id, &special(SpecialKey::Right), "").unwrap();
    }
    'cuts: for &(left, right) in cuts {
        for reading in [left, right] {
            if Instant::now() >= deadline {
                break 'cuts;
            }
            worker.reset(id).unwrap();
            convert(worker, reading);
        }
        if Instant::now() < deadline {
            sample.splits += 1;
        }
    }
    worker.delete_session(id).unwrap();
    sample.elapsed = start.elapsed();
    sample
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn probe_restoration_converts_the_same_reading_without_predictions() {
    let profile = tempfile::tempdir().unwrap();
    let mut worker = Mozc::start_probe(&default_worker(), profile.path()).unwrap();
    worker.set_privacy(Privacy::Normal).unwrap();
    assert!(worker.suggestion_sources().is_none());
    for previous in [false, true] {
        // One conversion in each mode. No cut or time limit affects the assertions.
        let result = search(&mut worker, "にほんご", &[], previous);
        assert_eq!(result.restores, 1);
        assert_eq!(result.predictions, usize::from(previous));
    }
}

#[test]
#[ignore = "worker benchmark; run in release mode with --ignored --nocapture"]
fn benchmark_probe_restoration() {
    let profile = tempfile::tempdir().unwrap();
    let mut worker = Mozc::start_probe(&default_worker(), profile.path()).unwrap();
    worker.set_privacy(Privacy::Normal).unwrap();
    assert!(worker.suggestion_sources().is_none());

    let parts = ["わたしは", "あした", "えきまで", "あるいて", "いきます"];
    let whole = parts.concat();
    let cuts: Vec<_> = (1..parts.len())
        .map(|i| whole.split_at(parts[..i].concat().len()))
        .collect();
    let mut samples = [Vec::new(), Vec::new()];
    for round in 0..55 {
        for previous in [round % 2 == 0, round % 2 != 0] {
            let sample = search(&mut worker, &whole, &cuts, previous);
            if round >= 5 {
                samples[usize::from(previous)].push(sample);
            }
        }
    }
    for (previous, mut rows) in samples.into_iter().enumerate() {
        rows.sort_unstable_by_key(|s| s.elapsed);
        let predictions: usize = rows.iter().map(|s| s.predictions).sum();
        assert_eq!(predictions > 0, previous == 1);
        println!(
            "prediction={} searches={} restores={} p50_us={} p95_us={} splits_within_80ms={}/{}",
            previous == 1,
            rows.len(),
            rows.iter().map(|s| s.restores).sum::<usize>(),
            rows[rows.len() / 2].elapsed.as_micros(),
            rows[rows.len() * 95 / 100].elapsed.as_micros(),
            rows.iter().map(|s| s.splits).sum::<usize>(),
            rows.len() * cuts.len(),
        );
    }
}
