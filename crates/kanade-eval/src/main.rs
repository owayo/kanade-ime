use anyhow::{Context, Result, ensure};
use kanade_engine::rust_backend::RustBackend;
use kanade_ipc::{Key, Privacy, SpecialKey};
use kanade_session::{ConversionEngine, SessionId, Snapshot};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Instant,
};

mod candidates;
mod comparison;
mod romaji;

fn key(c: char) -> Key {
    Key {
        text: c.to_string(),
        ..Default::default()
    }
}
fn special(key: SpecialKey) -> Key {
    Key {
        special: key as i32,
        ..Default::default()
    }
}
fn type_text(engine: &mut impl ConversionEngine, id: SessionId, text: &str) -> Result<Snapshot> {
    let mut out = Snapshot::default();
    for c in text.chars() {
        out = engine.key(id, &key(c), "")?;
    }
    Ok(out)
}
/// The engine's converter, in this process, on the dictionary every engine
/// reads. It keeps no profile and learns nothing, so a second one answers
/// exactly like the first.
fn open(privacy: Privacy) -> Result<RustBackend> {
    let mut engine =
        RustBackend::open_default().context("the default dictionary could not be opened")?;
    engine.set_privacy(privacy)?;
    Ok(engine)
}
fn contract() -> Result<()> {
    let mut engine = open(Privacy::Normal)?;
    let id = engine.create_session()?;
    let typed = type_text(&mut engine, id, "nihongo")?;
    ensure!(
        kanade_ipc::reading(&typed.preedit) == "にほんご",
        "romaji preedit contract"
    );
    let converted = engine.key(id, &special(SpecialKey::Space), "")?;
    ensure!(
        converted.converting && !converted.candidates.is_empty(),
        "candidate contract"
    );
    ensure!(
        converted.candidates.iter().any(|c| c.value == "日本語"),
        "known conversion contract"
    );
    engine.select(id, "日本語")?;
    let committed = engine.submit(id)?;
    let commit = committed.commit.context("submit did not return a result")?;
    ensure!(
        commit.value == "日本語" && commit.reading == "にほんご",
        "select + submit contract"
    );
    ensure!(!commit.words.is_empty(), "result token contract");
    let idle = engine.key(id, &special(SpecialKey::Backspace), "日本語")?;
    ensure!(!idle.consumed, "Backspace must pass through after a commit");
    // A new conversion is one segment. The first move divides it into
    // clauses and must not change what is displayed.
    let reading = "きょうはいいてんきです";
    type_text(&mut engine, id, "kyouhaiitenkidesu")?;
    let whole = engine.key(id, &special(SpecialKey::Space), "")?;
    ensure!(
        whole.converting
            && whole.preedit.segments.len() == 1
            && kanade_ipc::reading(&whole.preedit) == reading,
        "whole sentence contract"
    );
    let moved = engine.key(id, &special(SpecialKey::Right), "")?;
    ensure!(
        moved.preedit.segments.len() > 1
            && kanade_ipc::reading(&moved.preedit) == reading
            && kanade_ipc::surface(&moved.preedit) == kanade_ipc::surface(&whole.preedit),
        "clause contract"
    );
    let focused = moved.preedit.segments.get(moved.focused_segment);
    ensure!(
        moved.focused_segment == 1
            && focused.is_some_and(|segment| {
                segment.focused
                    && moved.candidates.first().map(|c| c.value.as_str())
                        == Some(segment.value.as_str())
            }),
        "focus contract"
    );
    engine.reset(id)?;
    let fresh = type_text(&mut engine, id, "a")?;
    ensure!(
        !fresh.converting && kanade_ipc::reading(&fresh.preedit) == "あ",
        "reset contract"
    );
    engine.reset(id)?;
    // A frontend that lost its engine restores the reading it last showed,
    // with its caret, and goes on typing there.
    let restored = engine.restore_at(id, "かな", 1)?;
    ensure!(
        restored.commit.is_none()
            && !restored.converting
            && kanade_ipc::reading(&restored.preedit) == "かな"
            && restored.preedit.cursor_utf16 == 1,
        "restore contract"
    );
    let continued = engine.key(id, &key('i'), "")?;
    ensure!(
        kanade_ipc::reading(&continued.preedit) == "かいな" && continued.preedit.cursor_utf16 == 2,
        "typing after a restore contract"
    );
    engine.reset(id)?;
    let other = engine.create_session()?;
    type_text(&mut engine, id, "ni")?;
    let apart = type_text(&mut engine, other, "hongo")?;
    let joined = type_text(&mut engine, id, "hongo")?;
    ensure!(
        kanade_ipc::reading(&apart.preedit) == "ほんご"
            && kanade_ipc::reading(&joined.preedit) == "にほんご",
        "sessions must not share a composition"
    );
    engine.delete_session(other)?;
    engine.reset(id)?;
    engine.delete_session(id)?;
    ensure!(
        engine.key(id, &key('a'), "").is_err(),
        "expired session must fail"
    );
    // Only an ordinary field is offered words while it is still composing.
    let id = engine.create_session()?;
    let suggested = type_with_suggestions(&mut engine, id, "nihongo")?;
    ensure!(
        suggested.suggesting && !suggested.converting && !suggested.candidates.is_empty(),
        "suggestion contract"
    );
    engine.reset(id)?;
    engine.set_privacy(Privacy::Private)?;
    let private = type_with_suggestions(&mut engine, id, "nihongo")?;
    ensure!(
        !private.suggesting && private.candidates.is_empty(),
        "private input must not be offered suggestions"
    );
    let out = engine.key(id, &special(SpecialKey::Space), "")?;
    ensure!(
        out.converting && !out.candidates.is_empty(),
        "private input must still convert"
    );
    engine.reset(id)?;
    engine.set_privacy(Privacy::Password)?;
    ensure!(
        engine.key(id, &key('a'), "").is_err(),
        "a password field must not reach the converter"
    );
    engine.set_privacy(Privacy::Private)?;
    engine.delete_session(id)?;
    println!(
        "{{\"contract\":\"passed\",\"checks\":[\"romaji\",\"candidates\",\"select-submit\",\"result-tokens\",\"idle-pass-through\",\"whole-sentence\",\"clauses\",\"focus\",\"reset\",\"restore\",\"sessions\",\"expired-session\",\"suggestions\",\"private-input\",\"password\"]}}"
    );
    Ok(())
}
fn type_with_suggestions(
    engine: &mut impl ConversionEngine,
    id: SessionId,
    text: &str,
) -> Result<Snapshot> {
    let mut out = Snapshot::default();
    for c in text.chars() {
        out = engine.key_with_suggestions(id, &key(c), "", true)?;
    }
    Ok(out)
}
#[derive(Deserialize)]
struct Case {
    romaji: String,
    accepted: Vec<String>,
    domain: String,
    #[serde(default)]
    preceding: String,
}
#[derive(Default, Deserialize, Serialize)]
struct Score {
    cases: u32,
    correct: u32,
    top1: f64,
    top9_correct: u32,
    top9: f64,
    missed_cases: Vec<usize>,
    not_in_top9_cases: Vec<usize>,
}

type Domains = BTreeMap<String, Score>;

#[derive(Deserialize)]
struct Baseline {
    cases: usize,
    top1_correct: usize,
    top9_correct: usize,
    domains: Domains,
}

// Row numbers refer to the whole fixture, independently of domain grouping.
fn missed_rows(domains: &Domains) -> (BTreeSet<usize>, BTreeSet<usize>) {
    let mut top1 = BTreeSet::new();
    let mut top9 = BTreeSet::new();
    for score in domains.values() {
        top1.extend(&score.missed_cases);
        top9.extend(&score.not_in_top9_cases);
    }
    (top1, top9)
}

impl Baseline {
    fn check(&self, actual: &Domains) -> Result<()> {
        let cases: usize = actual.values().map(|s| s.cases as usize).sum();
        ensure!(
            cases == self.cases,
            "case count changed: expected {}, got {cases}",
            self.cases
        );
        let (prior_first, prior_nine) = missed_rows(&self.domains);
        ensure!(
            cases.checked_sub(prior_first.len()) == Some(self.top1_correct)
                && cases.checked_sub(prior_nine.len()) == Some(self.top9_correct)
                && prior_nine.is_subset(&prior_first)
                && prior_first.iter().all(|row| (1..=cases).contains(row)),
            "inconsistent evaluation baseline"
        );
        let (first, nine) = missed_rows(actual);
        let top1: Vec<_> = first.difference(&prior_first).collect();
        let top9: Vec<_> = nine.difference(&prior_nine).collect();
        ensure!(
            top1.is_empty() && top9.is_empty(),
            "regressed rows: top1 {top1:?}, top9 {top9:?}"
        );
        Ok(())
    }
}

fn evaluation_paths(args: &[String]) -> Result<(&Path, Option<&Path>)> {
    const USAGE: &str = "usage: kanade-eval evaluate [dataset] [--baseline FILE]";
    let mut dataset = None;
    let mut baseline = None;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--baseline" if baseline.is_none() => {
                baseline = Some(Path::new(args.next().context(USAGE)?));
            }
            path if dataset.is_none() && !path.starts_with("--") => dataset = Some(Path::new(path)),
            _ => anyhow::bail!(USAGE),
        }
    }
    Ok((
        dataset.unwrap_or(Path::new("eval/conversion.jsonl")),
        baseline,
    ))
}

struct Trial {
    first: bool,
    focused_nine: bool,
}

fn trial(engine: &mut impl ConversionEngine, case: &Case) -> Result<Trial> {
    let id = engine.create_session()?;
    let mut committed = String::new();
    for c in case.romaji.chars() {
        let typed = engine.key(id, &key(c), &case.preceding)?;
        if let Some(commit) = &typed.commit {
            committed.push_str(&commit.value);
        }
        if !typed.consumed {
            committed.push(c);
        }
    }
    let out = engine.key(id, &special(SpecialKey::Space), &case.preceding)?;
    if let Some(commit) = &out.commit {
        committed.push_str(&commit.value);
    }
    let value = format!("{committed}{}", kanade_ipc::surface(&out.preedit));
    let first = case.accepted.contains(&value);
    // A new conversion is one segment, so each candidate is a whole sentence.
    // Replacing only the focused segment also holds for a divided one.
    let focused_nine = first
        || out.candidates.iter().take(9).any(|candidate| {
            let mut value = committed.clone();
            for (i, segment) in out.preedit.segments.iter().enumerate() {
                value.push_str(if i == out.focused_segment {
                    &candidate.value
                } else {
                    &segment.value
                });
            }
            case.accepted.contains(&value)
        });
    engine.reset(id)?;
    engine.delete_session(id)?;
    Ok(Trial {
        first,
        focused_nine,
    })
}

fn evaluate(args: &[String]) -> Result<()> {
    let (path, baseline) = evaluation_paths(args)?;
    let baseline: Option<Baseline> = baseline
        .map(|path| {
            serde_json::from_slice(&std::fs::read(path)?)
                .map_err(|_| anyhow::anyhow!("invalid evaluation baseline"))
        })
        .transpose()?;
    let started = Instant::now();
    let mut engine = open(Privacy::Private)?;
    let mut domains = Domains::new();
    for (row, line) in std::fs::read_to_string(path)?.lines().enumerate() {
        if line.trim().is_empty() {
            ensure!(baseline.is_none(), "empty evaluation row {}", row + 1);
            continue;
        }
        let case: Case = serde_json::from_str(line)
            .map_err(|_| anyhow::anyhow!("invalid evaluation row {}", row + 1))?;
        let result = trial(&mut engine, &case)?;
        let score = domains.entry(case.domain).or_default();
        score.cases += 1;
        if result.first {
            score.correct += 1;
        } else {
            // Identify fixture rows without logging the supplied input or output.
            score.missed_cases.push(row + 1);
        }
        if result.focused_nine {
            score.top9_correct += 1;
        } else {
            score.not_in_top9_cases.push(row + 1);
        }
    }
    for score in domains.values_mut() {
        score.top1 = score.correct as f64 / score.cases as f64;
        score.top9 = score.top9_correct as f64 / score.cases as f64;
    }
    if let Some(baseline) = baseline {
        baseline.check(&domains)?;
        eprintln!(
            "checked {} cases in {} ms",
            baseline.cases,
            started.elapsed().as_millis()
        );
    }
    println!("{}", serde_json::to_string_pretty(&domains)?);
    Ok(())
}
/// Seven keys and Space, a hundred times, in an ordinary field: every key
/// also looks for suggestions, as it does while a user types. The timer holds
/// one call into the converter and nothing else. No process is between the
/// caller and the converter, so this is not a transport measurement.
fn bench() -> Result<()> {
    let request_suggestion = true;
    let mut engine = open(Privacy::Normal)?;
    let id = engine.create_session()?;
    let mut times = vec![];
    // The first round only brings the dictionary into memory.
    for round in 0..=100 {
        for c in "nihongo".chars() {
            let start = Instant::now();
            engine.key_with_suggestions(id, &key(c), "", request_suggestion)?;
            times.push(start.elapsed().as_nanos() as u64);
        }
        let start = Instant::now();
        engine.key_with_suggestions(id, &special(SpecialKey::Space), "", request_suggestion)?;
        times.push(start.elapsed().as_nanos() as u64);
        engine.reset(id)?;
        if round == 0 {
            times.clear();
        }
    }
    println!("{}", key_timings(&mut times, request_suggestion));
    engine.delete_session(id)?;
    Ok(())
}
fn key_timings(times: &mut [u64], request_suggestion: bool) -> serde_json::Value {
    times.sort_unstable();
    let n = times.len();
    serde_json::json!({
        "metric": "in_process_key_ns",
        "samples": n,
        "p50": times[n / 2],
        "p95": times[n * 95 / 100],
        "p99": times[n * 99 / 100],
        "max": times[n - 1],
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "privacy": "normal",
        "state": "warm",
        "request_suggestion": request_suggestion,
    })
}

#[test]
#[ignore = "requires the default dictionary; make contract"]
fn conversion_is_unchanged_by_suggestion_requests() -> Result<()> {
    key_suggestions(false)
}

#[test]
#[ignore = "requires the default dictionary, run in release mode with --nocapture"]
fn benchmark_key_suggestions() -> Result<()> {
    key_suggestions(true)
}

#[cfg(test)]
fn key_suggestions(measure: bool) -> Result<()> {
    let (warmup, pairs) = if measure { (10, 100) } else { (0, 1) };
    let mut engine = open(Privacy::Normal)?;
    let id = engine.create_session()?;
    let space = special(SpecialKey::Space);
    for text in ["nihongo", "kyouhaiitenkinanodedenshaninottekouennniikimasu"] {
        let keys: Vec<_> = text.chars().map(key).collect();
        let mut times = [Vec::new(), Vec::new()];
        let mut suggestions = [0usize; 2];
        for pair in 0..warmup + pairs {
            let mut first = None;
            // Alternate which run comes first. Only the romaji keys are timed.
            for request in [pair % 2 == 0, pair % 2 != 0] {
                let slot = usize::from(request);
                for input in &keys {
                    let start = measure.then(Instant::now);
                    let typed = engine.key_with_suggestions(id, input, "", request)?;
                    let elapsed = start.map(|t| t.elapsed());
                    ensure!(typed.consumed && typed.commit.is_none(), "unexpected edit");
                    if pair >= warmup {
                        if let Some(elapsed) = elapsed {
                            times[slot].push(elapsed.as_nanos() as u64);
                        }
                        suggestions[slot] += usize::from(typed.suggesting);
                    }
                }
                let converted = engine.key_with_suggestions(id, &space, "", request)?;
                ensure!(
                    converted.converting && !converted.candidates.is_empty(),
                    "conversion failed"
                );
                if let Some(previous) = &first {
                    ensure!(&converted == previous, "conversion changed with prediction");
                } else {
                    first = Some(converted);
                }
                engine.reset(id)?;
            }
        }
        ensure!(
            suggestions[0] == 0 && suggestions[1] > 0,
            "unexpected suggestion counts"
        );
        if !measure {
            continue;
        }
        for (slot, samples) in times.iter_mut().enumerate() {
            let mut report = key_timings(samples, slot == 1);
            report["keys_per_sequence"] = keys.len().into();
            report["matched_conversions"] = pairs.into();
            report["suggestion_replies"] = suggestions[slot].into();
            println!("{report}");
        }
    }
    engine.delete_session(id)?;
    Ok(())
}

fn convert(romaji: &str) -> Result<()> {
    let mut engine = open(Privacy::Private)?;
    let id = engine.create_session()?;
    type_text(&mut engine, id, romaji)?;
    let out = engine.key(id, &special(SpecialKey::Space), "")?;
    println!(
        "{}",
        serde_json::json!({"preedit":out.preedit,"candidates":out.candidates.iter().take(9).map(|c|&c.value).collect::<Vec<_>>()})
    );
    engine.reset(id)?;
    engine.delete_session(id)?;
    Ok(())
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("contract") => contract(),
        Some("bench") => bench(),
        Some("bench-core") if args.len() == 2 => comparison::bench(),
        #[cfg(unix)]
        Some("core-session") => comparison::session::run(&args[2..]),
        Some("evaluate") => evaluate(&args[2..]),
        Some("compare-core") => comparison::run(&args[2..]),
        Some("convert-core") => comparison::convert_core(&args[2..]),
        Some("convert") => convert(args.get(2).context("romaji is required")?),
        Some("candidates") => candidates::run(
            candidates::Options::parse(&args[2..])?,
            std::io::stdin().lock(),
            std::io::stdout().lock(),
        ),
        _ => anyhow::bail!(
            "usage: kanade-eval <contract|bench|bench-core|evaluate [dataset] [--baseline FILE]|compare-core [--rust-only | --tsumugi] [--challenge | --upstream] [--check]|convert-core [--kana] [--limit N]|convert ROMAJI|candidates [--limit N] [--max-reading N] [--deadline-ms N]>"
        ),
    }
}

#[cfg(test)]
mod evaluation_tests {
    use super::*;

    fn baseline() -> Baseline {
        serde_json::from_str(
            r#"{
                "cases": 3, "top1_correct": 1, "top9_correct": 2,
                "domains": {
                    "synthetic": {
                        "cases": 3, "correct": 1, "top1": 0.333,
                        "top9_correct": 2, "top9": 0.667,
                        "missed_cases": [2, 3], "not_in_top9_cases": [3]
                    }
                }
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn comparison_is_optional_and_requires_a_baseline_path() {
        assert_eq!(
            evaluation_paths(&[]).unwrap(),
            (Path::new("eval/conversion.jsonl"), None)
        );
        let args = ["cases".into(), "--baseline".into(), "reference".into()];
        assert_eq!(
            evaluation_paths(&args[..1]).unwrap(),
            (Path::new("cases"), None)
        );
        assert!(evaluation_paths(&args[..2]).is_err());
        assert_eq!(
            evaluation_paths(&args).unwrap(),
            (Path::new("cases"), Some(Path::new("reference")))
        );
    }

    #[test]
    fn inconsistent_baseline_cannot_excuse_a_miss() {
        let mut expected = baseline();
        expected
            .domains
            .get_mut("synthetic")
            .unwrap()
            .missed_cases
            .push(1);
        assert!(expected.check(&expected.domains).is_err());
    }

    #[test]
    fn another_improvement_cannot_hide_a_new_first_choice_miss() {
        let mut actual = baseline().domains;
        actual.get_mut("synthetic").unwrap().missed_cases = vec![1, 3];
        let error = baseline().check(&actual).unwrap_err();
        assert_eq!(error.to_string(), "regressed rows: top1 [1], top9 []");
    }

    #[test]
    fn losing_a_top_nine_match_alone_fails() {
        let mut actual = baseline().domains;
        let score = actual.get_mut("synthetic").unwrap();
        score.top9_correct -= 1;
        score.not_in_top9_cases = vec![2, 3];
        let error = baseline().check(&actual).unwrap_err();
        assert_eq!(error.to_string(), "regressed rows: top1 [], top9 [2]");
    }

    #[test]
    fn unchanged_results_and_improvements_pass() {
        let mut actual = baseline().domains;
        baseline().check(&actual).unwrap();
        let score = actual.get_mut("synthetic").unwrap();
        score.top9_correct += 1;
        score.not_in_top9_cases.clear();
        baseline().check(&actual).unwrap();
    }

    #[test]
    fn changed_case_count_fails_even_if_all_matches_are_preserved() {
        for cases in [2, 4] {
            let mut actual = baseline().domains;
            actual.get_mut("synthetic").unwrap().cases = cases;
            assert!(baseline().check(&actual).is_err());
        }
    }
}
