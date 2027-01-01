//! Inputs are read only from this repository's fixtures. No exported text corpus.
use crate::{Case, romaji};
use anyhow::{Result, ensure};
use kanade_composer::Composer;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

pub const BASE: &str = "eval/input-regression.jsonl";
pub const CHALLENGE: &str = "eval/core-challenge.jsonl";
/// Two unchanged files of the pinned upstream quality regression tests.
pub const UPSTREAM: &str = "eval/upstream";

// IDs are positional. Bind the baseline to the ordered, decoded public cases
// so reordering rows or editing accepted spellings cannot mask a regression.
pub fn fingerprint(cases: &[Case]) -> String {
    let mut digest = Sha256::new();
    for case in cases {
        digest.update((case.accepted.len() as u64).to_le_bytes());
        for field in [&case.domain, &case.romaji, &case.preceding]
            .into_iter()
            .chain(&case.accepted)
        {
            digest.update((field.len() as u64).to_le_bytes());
            digest.update(field.as_bytes());
        }
    }
    kanade_llm::profile::hex(&digest.finalize())
}

#[derive(Default, Serialize)]
pub struct Selection {
    positive_rows: usize,
    outside_table: usize,
    overlap: usize,
    merged: usize,
    // One entry per evaluated row, in the same order as the report.
    source_lines: Vec<Vec<(&'static str, usize)>>,
}

fn synthetic(path: &str) -> Result<Vec<Case>> {
    fs::read_to_string(path)?
        .lines()
        .enumerate()
        .map(|(i, line)| {
            serde_json::from_str(line)
                .map_err(|_| anyhow::anyhow!("invalid comparison row {}", i + 1))
        })
        .collect()
}

fn compose(keys: &str) -> Result<String> {
    let mut composer = Composer::default();
    for c in keys.chars() {
        composer.push(c)?;
    }
    Ok(composer.reading())
}

fn keys(reading: &str) -> Option<String> {
    if reading.is_empty() || !reading.chars().all(|c| matches!(c, 'ぁ'..='ゖ' | 'ー')) {
        return None;
    }
    let parts = reading
        .split('ん')
        .map(romaji::keys)
        .collect::<Option<Vec<_>>>()?;
    Some(parts.join("n'"))
}

// Each reading is one trial. A second target for it is another legitimate
// spelling. Source order, not a previous converter's success, determines IDs.
#[derive(Default)]
struct Pool {
    dev_readings: BTreeSet<String>,
    dev_spellings: BTreeSet<String>,
    by_reading: BTreeMap<String, usize>,
    cases: Vec<Case>,
    selection: Selection,
}

impl Pool {
    fn add(&mut self, source: &'static str, text: &str) -> Result<()> {
        for (i, line) in text.lines().enumerate() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            let fields: Vec<_> = line.split('\t').collect();
            let row = i + 1;
            ensure!(fields.len() >= 4, "invalid {source} row {row}");
            if !matches!(fields[3], "Conversion Expected" | "Conversion Match") {
                continue;
            }
            self.selection.positive_rows += 1;
            let (reading, target) = (fields[1], fields[2]);
            ensure!(!target.is_empty(), "empty target at {source} row {row}");
            let Some(romaji) = keys(reading) else {
                self.selection.outside_table += 1;
                continue;
            };
            if self.dev_readings.contains(reading) || self.dev_spellings.contains(target) {
                self.selection.overlap += 1;
                continue;
            }
            // A failed round trip must fail the run, never remove a difficult row.
            ensure!(
                compose(&romaji)? == reading,
                "reading mismatch at {source} row {row}"
            );
            if let Some(&index) = self.by_reading.get(reading) {
                self.selection.merged += 1;
                self.cases[index].accepted.push(target.to_owned());
                self.selection.source_lines[index].push((source, row));
            } else {
                self.by_reading.insert(reading.to_owned(), self.cases.len());
                self.selection.source_lines.push(vec![(source, row)]);
                self.cases.push(Case {
                    romaji,
                    accepted: vec![target.to_owned()],
                    domain: source.into(),
                    preceding: String::new(),
                });
            }
        }
        Ok(())
    }
}

pub fn read(dataset: &str) -> Result<(Vec<Case>, Option<Selection>)> {
    if dataset != UPSTREAM {
        return Ok((synthetic(dataset)?, None));
    }
    let mut pool = Pool::default();
    for source in [BASE, CHALLENGE] {
        for case in synthetic(source)? {
            pool.dev_readings.insert(compose(&case.romaji)?);
            pool.dev_spellings.extend(case.accepted);
        }
    }
    for source in ["oss.tsv", "regression.tsv"] {
        pool.add(
            source,
            &fs::read_to_string(Path::new(UPSTREAM).join(source))?,
        )?;
    }
    ensure!(!pool.cases.is_empty(), "empty upstream evaluation");
    Ok((pool.cases, Some(pool.selection)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_readings_exclude_development_examples_and_negative_commands() {
        let mut pool = Pool::default();
        pool.dev_readings.insert("あ".into());
        pool.dev_spellings.insert("伊".into());
        pool.add(
            "first",
            "# header\nt\tあ\t亜\tConversion Expected\nt\tい\t伊\tConversion Match\n\
            t\tう\t宇\tConversion Not Expected\nt\t1\t一\tConversion Expected\n\
            t\tしんあい\t親愛\tConversion Expected",
        )
        .unwrap();
        pool.add("second", "t\tしんあい\t信愛\tConversion Match")
            .unwrap();
        assert_eq!(pool.cases.len(), 1);
        assert_eq!(pool.cases[0].accepted.len(), 2);
        assert_eq!(pool.selection.positive_rows, 5);
        assert_eq!(pool.selection.overlap, 2);
        assert_eq!(pool.selection.outside_table, 1);
        assert_eq!(pool.selection.merged, 1);
        assert_eq!(
            pool.selection.source_lines[0],
            [("first", 6), ("second", 1)]
        );
    }
}
