//! Offline experiment on the fixed synthetic fixtures. No user profile,
//! document context or learned data. The synchronous decoder never waits for
//! this worker in the product.
use super::percentiles;
use anyhow::{Result, anyhow};
use kanade_converter::{Candidate, Segment};
use kanade_llm::{
    Lattice, Path as Scored, default_worker, katakana, limits, process::Worker, profile,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

pub(super) struct Reranker {
    worker: Worker,
    model: &'static profile::Model,
    times: Vec<Duration>,
    skipped: Vec<usize>,
    failed: Vec<usize>,
    late: Vec<usize>,
    unavailable: bool,
}

impl Reranker {
    pub fn start() -> Result<Self> {
        let model = profile::model("tsumugi-s-f16").ok_or_else(|| anyhow!("unregistered model"))?;
        let file = Path::new("artifacts/models").join(model.file_name);
        let mut worker = Worker::spawn(&default_worker())
            .map_err(|_| anyhow!("build the matching inference worker first"))?;
        worker
            .load(&file, model, limits::THREADS)
            .map_err(|_| anyhow!("could not verify and load the pinned model"))?;
        Ok(Self {
            worker,
            model,
            times: vec![],
            skipped: vec![],
            failed: vec![],
            late: vec![],
            unavailable: false,
        })
    }

    // A single segment exposes exactly the full sentences the decoder found.
    // Do not invent preceding context to make a context-free example eligible.
    pub fn pick(&mut self, row: usize, reading: &str, candidates: &[Candidate]) -> usize {
        let lattice = Lattice {
            context: String::new(),
            reading: katakana(reading),
            segments: vec![candidates.iter().map(|c| c.surface.clone()).collect()],
            spans: vec![],
        };
        if candidates.len() < 2 || !lattice.valid() {
            self.skipped.push(row);
            return 0;
        }
        if self.unavailable {
            self.failed.push(row);
            return 0;
        }
        let start = Instant::now();
        let result = self.worker.search(
            &lattice,
            limits::BUDGET_MS,
            Duration::from_millis(limits::HARD_TIMEOUT_MS),
        );
        let elapsed = start.elapsed();
        let paths = match result {
            Ok(paths) => paths,
            Err(failure) => {
                self.unavailable = !failure.recoverable();
                self.failed.push(row);
                return 0;
            }
        };
        if elapsed > Duration::from_millis(limits::RESULT_TTL_MS) {
            self.late.push(row);
            return 0;
        }
        self.times.push(elapsed);
        winner(&lattice.segments[0], &paths, self.model.preview)
    }

    pub fn complete(&self) -> bool {
        self.failed.is_empty() && self.late.is_empty()
    }

    pub fn report(&mut self) -> serde_json::Value {
        serde_json::json!({
            "model": self.model.name,
            "skipped": self.skipped, "failed": self.failed, "late": self.late,
            "search_roundtrip_ns": percentiles(&mut self.times)
        })
    }
}

// With no preceding document text, require an unchanged content word in
// the sentence. Change one known kanji stem only. Re-segmentation and edits
// that drop a stem need evidence beyond this context-free experiment.
pub(super) fn supported(shown: &[Segment], proposal: &[Segment]) -> bool {
    let has_kanji = |s: &str| {
        s.chars().any(|c| matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{20000}'..='\u{2fa1f}' | '\u{30000}'..='\u{323af}'))
    };
    let mut changes = 0;
    let mut context = false;
    if shown.len() != proposal.len() {
        return false;
    }
    for (a, b) in shown.iter().zip(proposal) {
        if a.range != b.range || a.unknown || b.unknown {
            return false;
        }
        if a.surface == b.surface {
            context |= has_kanji(&a.surface) || a.surface.chars().any(|c| matches!(c, 'ァ'..='ヺ'));
        } else if has_kanji(&a.surface) && has_kanji(&b.surface) {
            changes += 1;
        } else {
            return false;
        }
    }
    changes == 1 && context
}

// Score only existing surfaces. A worker can also suggest punctuation. A
// spelling outside the decoder's list cannot be selected in this experiment.
fn winner(surfaces: &[String], paths: &[Scored], policy: profile::Preview) -> usize {
    let Some((shown, alternatives)) = paths.split_first() else {
        return 0;
    };
    let mut choice = 0;
    let mut best = shown.score;
    for path in alternatives {
        let Some(rank) = surfaces.iter().position(|s| *s == path.text) else {
            continue;
        };
        let score = path.score - policy.rank * rank as f32;
        if score.is_finite() && score - shown.score >= policy.sentence && score > best {
            best = score;
            choice = rank;
        }
    }
    choice
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_isolated_word_or_a_particle_cannot_justify_a_respelling() {
        let sentence = |word: &str| {
            [word, "を", "見る"]
                .into_iter()
                .enumerate()
                .map(|(i, s)| Segment {
                    surface: s.into(),
                    range: i * 3..(i + 1) * 3,
                    unknown: false,
                })
                .collect::<Vec<_>>()
        };
        let shown = sentence("絵");
        let mut other = sentence("柄");
        assert!(!supported(&shown[..1], &other[..1]));
        assert!(!supported(&shown[..2], &other[..2]));
        assert!(supported(&shown, &other));
        assert!(!supported(&shown, &sentence("え")));
        other[2].unknown = true;
        assert!(!supported(&shown, &other));
        other[2].unknown = false;
        other[2].range.end += 3;
        assert!(!supported(&shown, &other));
    }

    #[test]
    fn weak_leads_and_spellings_outside_the_list_do_not_change_the_display() {
        let surfaces = ["甲", "乙", "丙"].map(str::to_owned);
        let path = |text: &str, score| Scored {
            text: text.into(),
            score,
            steps: vec![],
        };
        let policy = profile::CATALOG[0].preview;
        let mut paths = [
            path("甲", 0.0),
            path("乙", policy.sentence),
            path("丁", 100.0),
        ];
        assert_eq!(winner(&surfaces, &paths, policy), 0);
        paths[1].score += policy.rank;
        assert_eq!(winner(&surfaces, &paths, policy), 1);
        paths[1].score = f32::NAN;
        assert_eq!(winner(&surfaces, &paths, policy), 0);
    }
}
