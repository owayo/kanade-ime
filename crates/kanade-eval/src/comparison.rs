//! Paired offline evaluation. Neither the input nor the candidates are diagnostics.
mod convert;
mod fixtures;
mod rerank;
#[cfg(unix)]
pub(crate) mod session;

use super::{Case, fresh, trial};
use anyhow::{Result, ensure};
pub(super) use convert::run as convert_core;
use kanade_composer::Composer;
use kanade_converter::{Dictionary, convert};
use kanade_ipc::Privacy;
use kanade_mozc::ConversionEngine;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    time::{Duration, Instant},
};

fn dictionary() -> Result<Dictionary> {
    let dir = Path::new("third_party/mozc/src/data/dictionary_oss");
    let matrix = fs::read_to_string(dir.join("connection_single_column.txt"))?;
    let shards = (0..10)
        .map(|i| fs::read_to_string(dir.join(format!("dictionary{i:02}.txt"))))
        .collect::<std::io::Result<Vec<_>>>()?;
    let sources: Vec<_> = shards.iter().map(String::as_str).collect();
    Ok(Dictionary::parse(&matrix, &sources)?)
}

/// Build a local, self-contained dictionary. Publish only a complete file,
/// and never replace a previous working dictionary or any other user file.
pub(super) fn build_dictionary(path: &Path) -> Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let bytes = dictionary()?.image()?;
    let entries = Dictionary::from_image(&bytes)?.len();
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary.write_all(&bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist_noclobber(path).map_err(|err| err.error)?;
    println!(
        "{}",
        serde_json::json!({"entries":entries, "bytes":bytes.len()})
    );
    Ok(())
}

#[derive(Default, Serialize)]
struct Counts {
    cases: usize,
    rust_first: usize,
    rust_whole_nine: usize,
    // Position zero means no additional "next candidate" operations.
    rust_rank_counts: [usize; 9],
    #[serde(skip_serializing_if = "Option::is_none")]
    reranked_first: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mozc: Option<ReferenceCounts>,
}

#[derive(Default, Serialize)]
struct ReferenceCounts {
    first: usize,
    focused_nine: usize,
    rust_first_on_same_reading: usize,
    rust_whole_nine_on_same_reading: usize,
}

#[derive(Default, Serialize, Deserialize)]
struct Baseline {
    fixture_sha256: String,
    cases: usize,
    missed_first: BTreeSet<usize>,
    missed_whole_nine: BTreeSet<usize>,
}

impl Baseline {
    fn check(&self, actual: &Self) -> Result<()> {
        ensure!(
            self.fixture_sha256 == actual.fixture_sha256
                && self.cases != 0
                && self.cases == actual.cases
                && self.missed_whole_nine.is_subset(&self.missed_first)
                && self
                    .missed_first
                    .iter()
                    .all(|i| (1..=self.cases).contains(i)),
            "invalid core baseline or changed evaluation cases"
        );
        let first: Vec<_> = actual.missed_first.difference(&self.missed_first).collect();
        let nine: Vec<_> = actual
            .missed_whole_nine
            .difference(&self.missed_whole_nine)
            .collect();
        ensure!(
            first.is_empty() && nine.is_empty(),
            "core regression: first {first:?}, whole nine {nine:?}"
        );
        Ok(())
    }
}

// Nearest-rank percentiles of successful calls. The worker includes IPC.
fn percentiles(times: &mut [Duration]) -> serde_json::Value {
    times.sort_unstable();
    let at = |p: usize| {
        let rank = (times.len() * p).div_ceil(100);
        rank.checked_sub(1).map(|i| times[i].as_nanos())
    };
    serde_json::json!({"count":times.len(), "p50":at(50), "p95":at(95), "p99":at(99)})
}

/// Warm the dictionary, then alternate first-only and full-list searches on
/// exactly the same synthetic readings. Never include scoring in the timer.
pub(super) fn bench() -> Result<()> {
    let start = Instant::now();
    let dict = dictionary()?;
    let source_load_ms = start.elapsed().as_millis();
    let fixture = fs::read_to_string("eval/input-regression.jsonl")?;
    let mut readings = Vec::new();
    for (i, line) in fixture.lines().enumerate() {
        let case: Case = serde_json::from_str(line)
            .map_err(|_| anyhow::anyhow!("invalid benchmark row {}", i + 1))?;
        let mut composer = Composer::default();
        for c in case.romaji.chars() {
            composer.push(c)?;
        }
        let reading = composer.reading();
        let result = convert(&dict, &reading, 9)?;
        ensure!(
            !result.truncated && !result.candidates.is_empty(),
            "incomplete warmup at row {}",
            i + 1
        );
        readings.push((reading, result.candidates));
    }
    ensure!(!readings.is_empty(), "empty benchmark");
    // Only public dictionary data is packed. Keep it in memory and use the
    // original text dictionary's answers to check the restored index.
    let packed = dict.pack()?;
    let packed_bytes = packed.len();
    drop(dict);
    let start = Instant::now();
    let dict = Dictionary::unpack(&packed)?;
    let restore_ms = start.elapsed().as_millis();
    drop(packed);
    for (reading, _) in &readings {
        std::hint::black_box(convert(&dict, reading, 9)?);
    }
    let rounds = 10_000_usize.div_ceil(readings.len());
    let mut first = Vec::with_capacity(rounds * readings.len());
    let mut nine = Vec::with_capacity(first.capacity());
    for round in 0..rounds {
        for (i, (reading, expected)) in readings.iter().enumerate() {
            let limits = if (round + i).is_multiple_of(2) {
                [1, 9]
            } else {
                [9, 1]
            };
            for limit in limits {
                let start = Instant::now();
                let result = convert(&dict, std::hint::black_box(reading), limit)?;
                let elapsed = start.elapsed();
                ensure!(
                    !result.truncated && result.candidates == expected[..limit.min(expected.len())],
                    "unstable result at row {}",
                    i + 1
                );
                if limit == 1 {
                    first.push(elapsed)
                } else {
                    nine.push(elapsed)
                }
            }
        }
    }
    println!(
        "{}",
        serde_json::json!({
            "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
            "source_load_ms": source_load_ms, "packed_bytes": packed_bytes,
            "restore_from_memory_ms": restore_ms,
            "readings": readings.len(), "rounds": rounds,
            "rust_first_ns": percentiles(&mut first), "rust_whole_nine_ns": percentiles(&mut nine),
        })
    );
    Ok(())
}

// Diagnostic only. The decoder never sees the accepted spellings. Every
// transition has a finite cost, so a pair of byte offsets suffices here.
fn reachable(dict: &Dictionary, reading: &str, target: &str) -> bool {
    let mut offsets = vec![BTreeSet::new(); reading.len() + 1];
    offsets[0].insert(0);
    for (pos, ch) in reading.char_indices() {
        let reached = std::mem::take(&mut offsets[pos]);
        if reached.is_empty() {
            continue;
        }
        let mut advance = |width: usize, value: &str| {
            for &i in &reached {
                if target[i..].starts_with(value) {
                    offsets[pos + width].insert(i + value.len());
                }
            }
        };
        let suffix = &reading[pos..];
        advance(ch.len_utf8(), &suffix[..ch.len_utf8()]);
        dict.visit_prefixes(suffix, |word| {
            advance(word.reading.len(), word.surface);
            true
        });
    }
    offsets[reading.len()].contains(&target.len())
}

#[derive(Default)]
struct SearchStats {
    times: Vec<Duration>,
    failed: Vec<usize>,
    truncated: Vec<usize>,
    unreachable: Vec<usize>,
    outside_nine: Vec<usize>,
    unguarded: Changes,
    guarded: Changes,
}

#[derive(Default, Serialize)]
struct Changes {
    gained_first: Vec<usize>,
    lost_first: Vec<usize>,
}

impl Changes {
    fn record(&mut self, row: usize, before: bool, after: bool) {
        if after && !before {
            self.gained_first.push(row);
        } else if before && !after {
            self.lost_first.push(row);
        }
    }
}

impl SearchStats {
    fn rank(
        &mut self,
        dict: &Dictionary,
        row: usize,
        reading: &str,
        case: &Case,
        reranker: Option<&mut rerank::Reranker>,
    ) -> (Option<usize>, bool) {
        let start = Instant::now();
        let result = convert(dict, reading, 9);
        let elapsed = start.elapsed();
        let Ok(result) = result else {
            self.failed.push(row);
            return (None, false);
        };
        if result.candidates.is_empty() {
            self.failed.push(row);
            return (None, false);
        }
        self.times.push(elapsed);
        if result.truncated {
            self.truncated.push(row);
        }
        let chosen = match reranker {
            Some(scorer) if !result.truncated => scorer.pick(row, reading, &result.candidates),
            _ => 0,
        };
        let proposal = &result.candidates[chosen];
        let promote =
            chosen != 0 && rerank::supported(&result.candidates[0].segments, &proposal.segments);
        let rank = result
            .candidates
            .iter()
            .take(9)
            .position(|c| case.accepted.contains(&c.surface));
        if rank.is_none() && !result.truncated {
            if case
                .accepted
                .iter()
                .any(|target| reachable(dict, reading, target))
            {
                self.outside_nine.push(row);
            } else {
                self.unreachable.push(row);
            }
        }
        let original = rank == Some(0);
        let proposed = case.accepted.contains(&proposal.surface);
        let final_first = if promote { proposed } else { original };
        self.unguarded.record(row, original, proposed);
        self.guarded.record(row, original, final_first);
        (rank, final_first)
    }
}

pub(super) fn run(args: &[String]) -> Result<()> {
    let (mut rust_only, mut check) = (false, false);
    let mut dataset = fixtures::BASE;
    let mut tsumugi = false;
    for arg in args {
        match arg.as_str() {
            "--rust-only" if !rust_only && !tsumugi => rust_only = true,
            "--tsumugi" if !tsumugi && !rust_only => tsumugi = true,
            "--challenge" if dataset == fixtures::BASE => dataset = fixtures::CHALLENGE,
            "--upstream" if dataset == fixtures::BASE => dataset = fixtures::UPSTREAM,
            "--check" if !check => check = true,
            _ => anyhow::bail!(
                "usage: kanade-eval compare-core [--rust-only | --tsumugi] [--challenge | --upstream] [--check]"
            ),
        }
    }
    let baseline = match dataset {
        fixtures::UPSTREAM => "eval/core-upstream-baseline.json",
        fixtures::CHALLENGE => "eval/core-challenge-baseline.json",
        _ => "eval/core-baseline.json",
    };
    let (cases, selection) = fixtures::read(dataset)?;
    let start = Instant::now();
    let dict = dictionary()?;
    let load_ms = start.elapsed().as_millis();
    let temp = (!rust_only).then(tempfile::tempdir).transpose()?;
    let mut worker = temp.as_ref().map(|dir| fresh(dir.path())).transpose()?;
    if let Some(mozc) = &mut worker {
        mozc.set_privacy(Privacy::Private)?;
    }
    let mut domains = BTreeMap::<String, Counts>::new();
    let mut total = Counts::default();
    let mut actual = Baseline {
        fixture_sha256: fixtures::fingerprint(&cases),
        ..Default::default()
    };
    let mut gained = Vec::new();
    let mut lost = Vec::new();
    let mut unpaired = Vec::new();
    let mut reading_mismatches = Vec::new();
    let mut search = SearchStats::default();
    let mut worker_times = Vec::new();
    let mut compose_times = Vec::new();
    let mut reranker = tsumugi.then(rerank::Reranker::start).transpose()?;

    for (i, case) in cases.into_iter().enumerate() {
        let row = i + 1;
        ensure!(
            !case.accepted.is_empty() && case.preceding.is_empty(),
            "expected context-free row {row}"
        );
        let mut composer = Composer::default();
        let start = Instant::now();
        let composed = case
            .romaji
            .chars()
            .try_for_each(|c| composer.push(c))
            .map(|_| composer.reading())
            .ok();
        compose_times.push(start.elapsed());
        let reference = worker
            .as_mut()
            .map(|mozc| trial(mozc, &case))
            .transpose()
            .map_err(|_| anyhow::anyhow!("worker failed at row {row}, comparison incomplete"))?;
        let (rank, final_first) = match composed.as_deref() {
            Some(text) => search.rank(&dict, row, text, &case, reranker.as_mut()),
            None => {
                search.failed.push(row);
                (None, false)
            }
        };
        // Keep the primary scores identical with or without the worker.
        // Separately measure how search behaves on the worker's reading.
        let mut same_reading_rank = rank;
        if let Some(reference) = &reference {
            worker_times.push(reference.space_time);
            if let Some(text) = reference.reading.as_deref() {
                if Some(text) != composed.as_deref() {
                    reading_mismatches.push(row);
                    let result = convert(&dict, text, 9)?;
                    ensure!(
                        !result.truncated && !result.candidates.is_empty(),
                        "incomplete paired search at row {row}"
                    );
                    same_reading_rank = result
                        .candidates
                        .iter()
                        .position(|c| case.accepted.contains(&c.surface));
                }
            } else {
                unpaired.push(row);
                same_reading_rank = None;
            }
        }
        let first = rank == Some(0);
        let nine = rank.is_some();
        for counts in [&mut total, domains.entry(case.domain).or_default()] {
            counts.cases += 1;
            if tsumugi {
                *counts.reranked_first.get_or_insert_default() += usize::from(final_first);
            }
            if let Some(rank) = rank {
                counts.rust_rank_counts[rank] += 1;
            }
            if let Some(reference) = &reference {
                let old = counts.mozc.get_or_insert_default();
                old.first += usize::from(reference.first);
                old.focused_nine += usize::from(reference.focused_nine);
                old.rust_first_on_same_reading += usize::from(same_reading_rank == Some(0));
                old.rust_whole_nine_on_same_reading += usize::from(same_reading_rank.is_some());
            }
            counts.rust_first += usize::from(first);
            counts.rust_whole_nine += usize::from(nine);
        }
        actual.cases += 1;
        if !first {
            actual.missed_first.insert(row);
        }
        if !nine {
            actual.missed_whole_nine.insert(row);
        }
        if let Some(reference) = &reference {
            if first && !reference.first {
                gained.push(row);
            }
            if !first && reference.first {
                lost.push(row);
            }
        }
    }
    if let Some(mozc) = &mut worker {
        mozc.shutdown()?;
    }
    let report = serde_json::json!({
        "dataset": dataset,
        "selection": selection,
        "worker": worker.as_ref().map(|m| &m.identity().tag),
        "dictionary_entries": dict.len(),
        "dictionary_load_ms": load_ms,
        "total": total, "domains": domains,
        "gained_first": gained, "lost_first": lost,
        "unpaired": unpaired, "failed": search.failed, "truncated": search.truncated,
        "unreachable": search.unreachable, "reachable_outside_nine": search.outside_nine,
        "reading_mismatches": reading_mismatches,
        "mozc_space_roundtrip_ns": percentiles(&mut worker_times),
        "rust_compose_row_ns": percentiles(&mut compose_times),
        "rust_search_ns": percentiles(&mut search.times),
        "reranking": reranker.as_mut().map(|r| serde_json::json!({
            "worker": r.report(), "guarded": search.guarded, "unguarded": search.unguarded,
        })),
        "rust_baseline": actual,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    if check {
        ensure!(
            unpaired.is_empty()
                && search.failed.is_empty()
                && search.truncated.is_empty()
                && reranker.as_ref().is_none_or(rerank::Reranker::complete),
            "incomplete core comparison"
        );
        let expected: Baseline = serde_json::from_slice(&fs::read(baseline)?)?;
        expected.check(&actual)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_pairs_of_evaluation_units_round_trip_with_explicit_nasal_boundaries() {
        let mut composer = Composer::default();
        for (a, first) in crate::romaji::syllables() {
            for (b, second) in crate::romaji::syllables() {
                // "nna" is んな in this composer. Request んあ explicitly.
                let first = if first == "nn" && second.starts_with(['a', 'i', 'u', 'e', 'o']) {
                    "n'"
                } else {
                    first
                };
                for c in first.chars().chain(second.chars()) {
                    composer.push(c).unwrap();
                }
                assert!(composer.reading() == format!("{a}{b}"));
                composer.clear();
            }
        }
    }

    #[test]
    fn reachability_keeps_alternative_boundaries_and_unknown_characters() {
        let dict = Dictionary::parse(
            "1\n0\n",
            &["あ\t0\t0\t1\t一\nあい\t0\t0\t8\t一二\nい\t0\t0\t2\t井\n"],
        )
        .unwrap();
        assert!(reachable(&dict, "あい", "一井"));
        assert!(reachable(&dict, "あい🌱", "一二🌱"));
        assert!(!reachable(&dict, "あい", "一"));
        assert!(!reachable(&dict, "あい", "一二井"));
        assert!(!reachable(&dict, "あい", "愛"));
    }

    #[test]
    fn baseline_checks_both_ranks_by_row() {
        let old = Baseline {
            fixture_sha256: "a".repeat(64),
            cases: 3,
            missed_first: [1, 2].into(),
            missed_whole_nine: [1].into(),
        };
        let mut new = Baseline {
            cases: 3,
            ..Default::default()
        };
        assert!(old.check(&new).is_err());
        new.fixture_sha256.clone_from(&old.fixture_sha256);
        old.check(&new).unwrap();
        new.missed_first.insert(3);
        assert!(old.check(&new).is_err());
        new.missed_first = [2].into();
        new.missed_whole_nine.insert(2);
        assert!(old.check(&new).is_err());
        new.missed_whole_nine.clear();
        new.cases = 2;
        assert!(old.check(&new).is_err());
    }

    #[test]
    fn empty_samples_do_not_look_like_fast_calls() {
        assert!(percentiles(&mut [])["p99"].is_null());
        let mut times: Vec<_> = (1..=100).rev().map(Duration::from_nanos).collect();
        let result = percentiles(&mut times);
        assert_eq!(result["p50"], 50);
        assert_eq!(result["p95"], 95);
        assert_eq!(result["p99"], 99);
    }
}
