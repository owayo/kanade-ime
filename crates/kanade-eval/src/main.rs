use anyhow::{Context, Result, ensure};
use kanade_ipc::{Key, Privacy, SpecialKey};
use kanade_mozc::{ConversionEngine, Mozc, SessionId, Snapshot};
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
fn type_text(mozc: &mut Mozc, id: SessionId, text: &str) -> Result<Snapshot> {
    let mut out = Snapshot::default();
    for c in text.chars() {
        out = mozc.key(id, &key(c), "")?;
    }
    Ok(out)
}
fn fresh(profile: &Path) -> Result<Mozc> {
    Ok(Mozc::start(&kanade_mozc::default_worker(), profile)?)
}
fn contract() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let profile = temp.path().join("profile");
    let mut mozc = fresh(&profile)?;
    mozc.set_privacy(Privacy::Normal)?;
    let id = mozc.create_session()?;
    let typed = type_text(&mut mozc, id, "nihongo")?;
    ensure!(
        kanade_ipc::reading(&typed.preedit) == "にほんご",
        "romaji preedit contract"
    );
    let converted = mozc.key(id, &special(SpecialKey::Space), "")?;
    ensure!(!converted.candidates.is_empty(), "candidate contract");
    ensure!(
        converted.candidates.iter().any(|c| c.value == "日本語"),
        "known conversion contract"
    );
    mozc.select(id, "日本語")?;
    let committed = mozc.submit(id)?;
    let commit = committed.commit.context("submit did not return a result")?;
    ensure!(
        commit.value == "日本語" && commit.reading == "にほんご",
        "select + submit contract"
    );
    ensure!(!commit.words.is_empty(), "result token contract");
    let undone = mozc.key(id, &special(SpecialKey::Backspace), "日本語")?;
    ensure!(
        !undone.consumed,
        "Backspace must pass through after a commit"
    );
    type_text(&mut mozc, id, "kyouhaiitenkidesu")?;
    let multi = mozc.key(id, &special(SpecialKey::Space), "")?;
    ensure!(
        multi.preedit.segments.len() > 1,
        "multiple segments contract"
    );
    let moved = mozc.key(id, &special(SpecialKey::Right), "")?;
    ensure!(
        !moved.preedit.segments.is_empty(),
        "focus move must preserve preedit"
    );
    mozc.reset(id)?;
    mozc.sync()?;
    mozc.reload()?;
    mozc.delete_session(id)?;
    ensure!(
        mozc.key(id, &key('a'), "").is_err(),
        "expired session must fail"
    );
    mozc.shutdown()?;
    drop(mozc);
    let mut mozc = fresh(&profile)?;
    mozc.set_privacy(Privacy::Private)?;
    let id = mozc.create_session()?;
    type_text(&mut mozc, id, "nihongo")?;
    let out = mozc.key(id, &special(SpecialKey::Space), "")?;
    ensure!(
        !out.candidates.is_empty(),
        "private input must still convert"
    );
    mozc.reset(id)?;
    mozc.delete_session(id)?;
    mozc.shutdown()?;
    println!(
        "{{\"contract\":\"passed\",\"checks\":[\"romaji\",\"candidates\",\"select-submit\",\"result-tokens\",\"undo-pass-through\",\"segments\",\"focus\",\"reset\",\"sync-reload\",\"expired-session\",\"restart\",\"private-input\"]}}"
    );
    Ok(())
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
    // A shared reading exists only for an ordinary conversion with no early commit.
    reading: Option<String>,
    space_time: std::time::Duration,
}

fn trial(mozc: &mut Mozc, case: &Case) -> Result<Trial> {
    let id = mozc.create_session()?;
    let mut committed = String::new();
    for c in case.romaji.chars() {
        let typed = mozc.key(id, &key(c), &case.preceding)?;
        if let Some(commit) = &typed.commit {
            committed.push_str(&commit.value);
        }
        if !typed.consumed {
            committed.push(c);
        }
    }
    let start = Instant::now();
    let out = mozc.key(id, &special(SpecialKey::Space), &case.preceding)?;
    let space_time = start.elapsed();
    if let Some(commit) = &out.commit {
        committed.push_str(&commit.value);
    }
    let value = format!("{committed}{}", kanade_ipc::surface(&out.preedit));
    let first = case.accepted.contains(&value);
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
    mozc.reset(id)?;
    mozc.delete_session(id)?;
    // Space resolves a pending nasal and normalizes digits in the reading.
    let reading = kanade_ipc::reading(&out.preedit);
    let comparable = committed.is_empty() && out.converting && !reading.is_empty();
    Ok(Trial {
        first,
        focused_nine,
        reading: comparable.then_some(reading),
        space_time,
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
    let temp = tempfile::tempdir()?;
    let mut mozc = fresh(temp.path())?;
    mozc.set_privacy(Privacy::Private)?;
    let mut domains = Domains::new();
    for (row, line) in std::fs::read_to_string(path)?.lines().enumerate() {
        if line.trim().is_empty() {
            ensure!(baseline.is_none(), "empty evaluation row {}", row + 1);
            continue;
        }
        let case: Case = serde_json::from_str(line)
            .map_err(|_| anyhow::anyhow!("invalid evaluation row {}", row + 1))?;
        let result = trial(&mut mozc, &case)?;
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
    mozc.shutdown()?;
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
fn bench() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut mozc = fresh(temp.path())?;
    mozc.set_privacy(Privacy::Private)?;
    let id = mozc.create_session()?;
    // Keep the original benchmark comparable with earlier private-profile runs.
    let request_suggestion = true;
    let mut times = vec![];
    for _ in 0..100 {
        for c in "nihongo".chars() {
            let start = Instant::now();
            mozc.key_with_suggestions(id, &key(c), "", request_suggestion)?;
            times.push(start.elapsed().as_micros() as u64);
        }
        let start = Instant::now();
        mozc.key_with_suggestions(id, &special(SpecialKey::Space), "", request_suggestion)?;
        times.push(start.elapsed().as_micros() as u64);
        mozc.reset(id)?;
    }
    println!("{}", worker_timings(&mut times, request_suggestion));
    mozc.delete_session(id)?;
    mozc.shutdown()?;
    Ok(())
}
fn worker_timings(times: &mut [u64], request_suggestion: bool) -> serde_json::Value {
    times.sort_unstable();
    let n = times.len();
    serde_json::json!({
        "metric": "worker_round_trip_us",
        "samples": n,
        "p50": times[n / 2],
        "p95": times[n * 95 / 100],
        "p99": times[n * 99 / 100],
        "max": times[n - 1],
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "profile": "private, warm",
        "request_suggestion": request_suggestion,
    })
}

#[test]
#[ignore = "requires the locked worker; make contract"]
fn private_conversion_is_unchanged_by_suggestion_requests() -> Result<()> {
    private_key_suggestions(false)
}

#[test]
#[ignore = "requires the locked Mozc artifact, run in release mode with --nocapture"]
fn benchmark_private_key_suggestions() -> Result<()> {
    private_key_suggestions(true)
}

#[cfg(test)]
fn private_key_suggestions(measure: bool) -> Result<()> {
    let (warmup, pairs) = if measure { (10, 100) } else { (0, 1) };
    let temp = tempfile::tempdir()?;
    let mut mozc = fresh(temp.path())?;
    mozc.set_privacy(Privacy::Private)?;
    let id = mozc.create_session()?;
    let space = special(SpecialKey::Space);
    for text in ["nihongo", "kyouhaiitenkinanodedenshaninottekouenniikimasu"] {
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
                    let typed = mozc.key_with_suggestions(id, input, "", request)?;
                    let elapsed = start.map(|t| t.elapsed());
                    ensure!(typed.consumed && typed.commit.is_none(), "unexpected edit");
                    if pair >= warmup {
                        if let Some(elapsed) = elapsed {
                            times[slot].push(elapsed.as_micros() as u64);
                        }
                        suggestions[slot] += usize::from(typed.suggesting);
                    }
                }
                let converted = mozc.key_with_suggestions(id, &space, "", request)?;
                ensure!(
                    converted.converting && !converted.candidates.is_empty(),
                    "conversion failed"
                );
                if let Some(previous) = &first {
                    ensure!(&converted == previous, "conversion changed with prediction");
                } else {
                    first = Some(converted);
                }
                mozc.reset(id)?;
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
            let mut report = worker_timings(samples, slot == 1);
            report["keys_per_sequence"] = keys.len().into();
            report["matched_conversions"] = pairs.into();
            report["suggestion_replies"] = suggestions[slot].into();
            println!("{report}");
        }
    }
    mozc.delete_session(id)?;
    mozc.shutdown()?;
    Ok(())
}

fn convert(romaji: &str) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut mozc = fresh(temp.path())?;
    mozc.set_privacy(Privacy::Private)?;
    let id = mozc.create_session()?;
    type_text(&mut mozc, id, romaji)?;
    let out = mozc.key(id, &special(SpecialKey::Space), "")?;
    println!(
        "{}",
        serde_json::json!({"preedit":out.preedit,"candidates":out.candidates.iter().take(9).map(|c|&c.value).collect::<Vec<_>>()})
    );
    mozc.reset(id)?;
    mozc.delete_session(id)?;
    mozc.shutdown()?;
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
        Some("build-core-dictionary") if args.len() == 3 => {
            comparison::build_dictionary(Path::new(&args[2]))
        }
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
            "usage: kanade-eval <contract|bench|bench-core|build-core-dictionary FILE|evaluate [dataset] [--baseline FILE]|compare-core [--rust-only | --tsumugi] [--challenge | --upstream] [--check]|convert-core [--kana] [--limit N]|convert ROMAJI|candidates [--limit N] [--max-reading N] [--deadline-ms N] [--suggest]>"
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
