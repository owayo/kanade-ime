// SPDX-License-Identifier: MIT
//! Score an initial conversion against alternatives from a disposable Mozc session.
mod boundary_data;
mod calendar;
mod clause;
mod cut_data;
mod edit_data;
mod kana;
mod numerals;
pub(super) mod probe;
mod search;
mod spelling_data;
mod spoken;

pub(super) use spoken::amount;

use super::*;
use kanade_llm::{
    Job, Lattice as Spellings, Path, Poll, Rerank, SPAN_STEP, Span, limits, profile::Preview,
};
use kanade_session::FocusCandidate;
use std::borrow::Cow;
use std::time::Duration;

/// Windows scored for one conversion: every clause, and each part of a long clause.
const MAX_WINDOWS: usize = 4;
/// A later window is submitted only this early in the preview's lifetime.
const SCAN_START_MS: u64 = 350;
/// Changes already chosen are shown instead of waiting longer for another window.
const SCAN_APPLY_MS: u64 = 600;
/// Thresholds that the scripted scores of the unit tests are written against.
/// Registering other weights changes none of their expectations.
#[cfg(test)]
pub(crate) const TEST_POLICY: Preview = Preview {
    sentence: 5.0,
    clause: 7.0,
    runner_up: 0.75,
    added: 2.0,
    ending: 1.5,
    rank: 0.75,
    digits_seen: 0.0,
    digits: 3.0,
    shortlist: 6,
    shortlist_cost: 32,
    rounds: 1,
    katakana: 8,
    beam: 0,
    change: 0.0,
    dot: -1.0,
};

/// A segment whose displayed spelling a candidate replaces.
type Change = (usize, String);

/// The segments that one window scores, and their dictionary candidates.
#[derive(Clone)]
struct Lattice {
    parts: Vec<Segment>,
    /// An empty list fixes this segment to the spelling in `parts`. The
    /// worker still sees that spelling, unlike an omitted segment.
    lists: Vec<Vec<FocusCandidate>>,
    /// Numbers read across these segments, found in the whole clause.
    numbers: Vec<spoken::Number>,
}

/// A window as the worker searches it, and what the engine knows about
/// its spellings beyond their order.
#[derive(Clone)]
struct Searched {
    lattice: Spellings,
    /// The cost of each span, and the kanji numerals of a number that it
    /// reads across segments. The notation of such a number is still open.
    spans: Vec<(f32, Option<String>)>,
}

#[derive(Clone, Copy)]
struct EditCosts {
    change: f32,
    stem: f32,
    // Exactly one alternative beats the display before applying costs.
    sole_leader: bool,
    // A leading path erases a whole word using a lower dictionary choice.
    unstable_word: bool,
}

impl Searched {
    // Charge every path in the window the same price for the same kana.
    // Otherwise a change shared by two paths can reverse their choice of
    // an unrelated word. Leave isolated edits in a phrase alone unless a
    // competing multi-segment correction also has a plausible lead.
    fn costs(&self, shown: &Path, alternatives: &[Path], change: f32, margin: f32) -> EditCosts {
        let mut protect = self.lattice.segments.len() == 1;
        let mut leaders = 0;
        let mut unstable_word = false;
        for path in alternatives {
            let lead = path.score - shown.score;
            if lead > 0.0 {
                leaders += 1;
            }
            if lead >= margin
                && path
                    .steps
                    .iter()
                    .filter(|&&step| step != 0)
                    .nth(1)
                    .is_some()
            {
                protect = true;
                unstable_word |= self.replaces_late_word(path);
            }
        }
        EditCosts {
            change,
            stem: if protect { 2.0 * margin } else { 0.0 },
            sole_leader: leaders == 1,
            unstable_word,
        }
    }

    // Spans skip segments. Only use the one-to-one alignment here.
    fn replaces_late_word(&self, path: &Path) -> bool {
        let segments = &self.lattice.segments;
        if path.steps.len() != segments.len() || path.steps.iter().any(|s| s & SPAN_STEP != 0) {
            return false;
        }
        path.steps.iter().zip(segments).any(|(&step, choices)| {
            step > 2
                && choices
                    .first()
                    .zip(choices.get(usize::from(step)))
                    .is_some_and(|(shown, word)| kana::drops_word(shown, word))
        })
    }

    fn adjusted_score(&self, path: &Path, costs: EditCosts) -> Option<f32> {
        let mut value = path.score;
        let mut at = 0;
        let single = self.lattice.segments.len() == 1;
        // A joined span or a second edit never gets a discount.
        let isolated = !single
            && costs.sole_leader
            && path.steps.iter().filter(|&&step| step != 0).count() == 1;
        for step in &path.steps {
            let place = usize::from(step & !SPAN_STEP);
            if step & SPAN_STEP != 0 {
                let span = self.lattice.spans.get(place)?;
                if usize::from(span.first) != at {
                    return None;
                }
                value -= costs.change + self.spans.get(place)?.0;
                at = usize::from(span.end);
            } else {
                if at >= self.lattice.segments.len() {
                    return None;
                }
                if place > 0 {
                    value = self.adjust_segment(value, at, place, costs, isolated)?;
                }
                at += 1;
            }
        }
        (at == self.lattice.segments.len()).then_some(value)
    }

    fn adjust_segment(
        &self,
        mut value: f32,
        at: usize,
        place: usize,
        costs: EditCosts,
        isolated: bool,
    ) -> Option<f32> {
        let single = self.lattice.segments.len() == 1;
        let choices = self.lattice.segments.get(at)?;
        let shown = choices.first()?;
        let spelling = choices.get(place)?;
        let to_kana = kana::drops_stem(shown, spelling);
        let near = place <= 2;
        let stem = to_kana || kana::drops_stem(spelling, shown);
        // Keep the full cost for transliterations. The first
        // alternative can turn a name into an unrelated word.
        value -= if isolated && near && stem && !self.lattice.context.is_empty() {
            0.0
        } else if isolated && place == 1 && kana::small_edit(shown, spelling) {
            costs.change * 0.5
        } else {
            costs.change
        };
        // A long kana ending supplies little evidence for erasing
        // the stem. Reduce the discount on marginal changes only.
        if to_kana
            && !single
            && ((costs.stem > 0.0 && shown.chars().count() >= 3)
                || (isolated && place == 2 && shown.chars().count() > 3))
        {
            value -= 0.5 * costs.change;
        }
        // With no neighbouring segment, a spelling outside
        // the first three needs a stronger lead.
        if single && !near {
            value -= costs.change;
        }
        if to_kana || (!single && kana::drops_word(shown, spelling)) {
            value -= costs.stem;
        }
        // A low-ranked transliteration can drag its neighbours
        // along. In a contested window also charge for changing
        // those neighbours on paths that keep the word.
        if costs.unstable_word {
            value -= costs.change;
            if !near && kana::drops_word(shown, spelling) {
                value -= costs.stem;
            }
        }
        if !single && kana::adds_internal_kanji(shown, spelling) {
            // A fully phonetic expression is particularly vulnerable
            // to turning an auxiliary verb into a second main verb.
            value -= if shown.chars().all(kana::hiragana) || (place > 1 && costs.sole_leader) {
                4.0
            } else {
                1.0
            } * costs.change;
        }
        // Avoid changing both the notation of a count and the word
        // that follows it on a weak single-segment alternative.
        if single && !near && kana::respells_count_and_word(shown, spelling) {
            value -= costs.change;
        }
        if kana::transliterates_word(shown, spelling) {
            // Keep close alternatives for names. Phonetic fallbacks
            // low in the list need evidence proportional to their rank.
            if place > 2 {
                value -= 2.0 * place.min(8) as f32 * costs.change;
            } else if !single {
                value -= 2.0 * costs.change;
            }
        }
        if single {
            // An internal script change loses both the stem
            // boundary and the original spelling of the ending.
            if kana::changes_script_inside(shown, spelling) {
                value -= 2.0 * costs.stem + costs.change;
            } else if place > 1
                && self.lattice.context.chars().count() <= 2
                && kana::inflected_compound(shown)
            {
                value -= costs.stem;
            }
        } else if self.lattice.context.is_empty()
            && ((at == 0
                && self
                    .lattice
                    .segments
                    .get(1)
                    .and_then(|choices| choices.first())
                    .is_some_and(|next| kana::bare_compound(next))
                && kana::inflected_compound(shown)
                && kana::inflected_compound(spelling)
                && !kana::small_edit(shown, spelling))
                || (stem && !to_kana && shown.chars().count() >= 4))
        {
            value -= costs.change;
        }
        Some(value)
    }
}

/// A number read across segments, and the candidates that write it with
/// kanji numerals and with ASCII digits.
struct Spoken {
    number: spoken::Number,
    kanji: Option<usize>,
    digits: Option<usize>,
    /// The displayed text with the numerals of the number's segments in
    /// digits, when it shows any: 4級から for 四級から.
    shown_digits: Option<String>,
}

struct Proposal {
    job: Job,
    before: String,
    after: String,
    penalties: Vec<f32>,
    margin: f32,
    original_count: usize,
    /// Compares ways to write the numbers of a spelling that is already chosen.
    numerals: bool,
    /// For each candidate, the segments it respells. `None` when it moves a
    /// segment boundary or was not built from the window's segments.
    changes: Vec<Option<Vec<Change>>>,
    /// Numbers read across segments, each offered in two notations.
    numbers: Vec<Spoken>,
    /// Candidates that are scored only to compare a number's digits with:
    /// the display with its own numerals in digits. They are never chosen.
    references: Vec<usize>,
    /// Kanji numerals of such numbers accepted in an earlier look at this
    /// window. Whether to write them with digits is still to be compared.
    undecided: Vec<String>,
    /// The scored segments and their dictionary candidates.
    lattice: Option<Lattice>,
    /// How many spellings of this window have been accepted before.
    round: u8,
    /// Thresholds of the model that scores the candidates.
    policy: Preview,
    /// The window for the worker's search. With it, the worker combines the
    /// spellings itself and `job` is only scored where no search is served.
    search: Option<Searched>,
}

impl Proposal {
    // Middle dots and digit notation are applied to a whole text after its
    // spellings have been chosen. Keep the fixed words intact in that text.
    fn keeps_fixed_words(&self, mut text: &str) -> bool {
        if let Some(lattice) = &self.lattice {
            for (part, list) in lattice.parts.iter().zip(&lattice.lists) {
                if list.is_empty() {
                    let Some((_, rest)) = text.split_once(&part.value) else {
                        return false;
                    };
                    text = rest;
                }
            }
        }
        true
    }

    // A listed job needs a prefix when there is no preceding text. If the
    // worker declines a search, compare the verb with that prefix fixed.
    fn into_ending(mut self) -> Option<Self> {
        let lattice = self.lattice?;
        let ending = Ending::parse(&lattice.parts)?;
        let list = lattice.lists.get(ending.prefix.len())?;
        self.job.candidates.clear();
        let mut verb = ending.proposal(list, self.job, &self.policy)?;
        verb.before = self.before;
        verb.after.push_str(&self.after);
        Some(verb)
    }

    fn render(&self, index: usize) -> String {
        format!(
            "{}{}{}{}",
            self.before, self.job.prefix, self.job.candidates[index], self.after
        )
    }

    // The number that a candidate writes, and how it writes it.
    fn spoken(&self, index: usize) -> Option<(&spoken::Number, &str)> {
        self.numbers.iter().find_map(|spoken| {
            let [kanji, digits] = spoken.number.spellings();
            if spoken.kanji == Some(index) {
                Some((&spoken.number, kanji.as_str()))
            } else if spoken.digits == Some(index) {
                Some((&spoken.number, digits.as_str()))
            } else {
                None
            }
        })
    }

    // The lead that digits need over kanji numerals. Committed text that shows
    // ASCII digits has settled the style.
    fn digit_lead(&self, committed: &str) -> f32 {
        if committed.bytes().any(|b| b.is_ascii_digit()) {
            self.policy.digits_seen
        } else {
            self.policy.digits
        }
    }

    // The kanji numerals of numbers read from the kana whose notation is
    // open once candidate `winner` is accepted.
    fn open_notation(&self, winner: usize) -> Vec<String> {
        let mut spoken = self.undecided.clone();
        if let Some((number, spelling)) = self.spoken(winner)
            && *spelling == number.spellings()[0]
        {
            spoken.push(spelling.to_owned());
        }
        spoken
    }

    // A text with one confirmed correction often needs another. Look once
    // more around the accepted spelling, with the same context and reading.
    fn next_round(&self, winner: usize) -> Option<Proposal> {
        if self.numerals || self.round >= self.policy.rounds || winner == 0 {
            return None;
        }
        let mut lattice = self.lattice.clone()?;
        if let Some((number, spelling)) = self.spoken(winner) {
            // The accepted number is one segment from here on. Another reading
            // of its segments is settled with it; later numbers move along.
            let range = number.range.clone();
            let (parts, lists) = number.cut(spelling);
            let cut = parts.len();
            lattice.parts.splice(range.clone(), parts);
            lattice.lists.splice(range.clone(), lists);
            lattice
                .numbers
                .retain(|other| other.range.end <= range.start || range.end <= other.range.start);
            for other in &mut lattice.numbers {
                if other.range.start >= range.end {
                    let moved = |at: usize| at - range.len() + cut;
                    other.range = moved(other.range.start)..moved(other.range.end);
                }
            }
        } else {
            let changes = self.changes.get(winner)?.as_ref()?;
            // A number is read from the spellings that were displayed.
            lattice
                .numbers
                .retain(|number| !changes.iter().any(|(pos, _)| number.range.contains(pos)));
            for (pos, value) in changes {
                lattice.parts[*pos].value.clone_from(value);
                let list = &mut lattice.lists[*pos];
                let chosen = match list.iter().position(|c| c.value == *value) {
                    Some(index) => list.remove(index),
                    None => FocusCandidate {
                        reading: String::new(),
                        annotation: String::new(),
                        value: value.clone(),
                        transliteration: false,
                        history_deletable: false,
                    },
                };
                list.insert(0, chosen);
            }
        }
        let job = Job {
            candidates: Vec::new(),
            ..self.job.clone()
        };
        let Lattice {
            parts,
            lists,
            numbers,
        } = &lattice;
        let mut item = contextual_proposal(
            parts,
            lists,
            job,
            &self.policy,
            numbers,
            &self.before,
            &self.after,
        );
        search::paired(&mut item, parts, lists);
        item.before.clone_from(&self.before);
        item.after.clone_from(&self.after);
        item.margin = self.margin;
        item.round = self.round + 1;
        item.undecided = self.open_notation(winner);
        item.lattice = Some(lattice);
        item.job.valid_for(true).then_some(item)
    }

    // After the words are chosen, the model compares the same text with its
    // numbers in digits. Both have one reading, so only the context decides.
    fn numeral_choice(&self, winner: usize, committed: &str) -> Option<Proposal> {
        let text = self.job.candidates.get(winner)?;
        self.notation(text, &self.open_notation(winner), committed)
    }

    // `text` is the spelling chosen for the window, and `spoken` the kanji
    // numerals of the numbers in it that were read across segments.
    fn notation(&self, text: &str, spoken: &[String], committed: &str) -> Option<Proposal> {
        if self.numerals || self.job.context.is_empty() || !self.job.prefix.is_empty() {
            return None;
        }
        let mut candidates = vec![text.to_owned()];
        for variant in numerals::variants(text, &self.after, spoken) {
            if variant.chars().count() <= limits::CANDIDATE_CHARS
                && self.keeps_fixed_words(&variant)
                && !candidates.contains(&variant)
            {
                candidates.push(variant);
            }
        }
        let count = candidates.len();
        let job = Job {
            candidates,
            ..self.job.clone()
        };
        (count > 1 && job.valid_for(true)).then(|| Proposal {
            job,
            before: self.before.clone(),
            after: self.after.clone(),
            penalties: vec![0.0; count],
            margin: self.digit_lead(committed),
            original_count: count,
            numerals: true,
            changes: vec![None; count],
            numbers: Vec::new(),
            references: Vec::new(),
            undecided: Vec::new(),
            lattice: None,
            round: self.round,
            policy: self.policy,
            search: None,
        })
    }

    // A searched window follows the text before it as it now stands: the
    // spellings accepted for earlier windows are part of its context. `base`
    // is the displayed text and `edits` what has been accepted in it.
    fn follow(&mut self, committed: &str, base: &str, edits: &[(usize, usize, String)]) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        let start = self.before.len();
        let earlier: Vec<_> = edits
            .iter()
            .filter(|edit| edit.1 <= start)
            .cloned()
            .collect();
        let Some(displayed) = base.get(..start).filter(|_| !earlier.is_empty()) else {
            return;
        };
        let before = compose(displayed, &earlier);
        let context = kanade_llm::context_window(&format!("{committed}{before}"));
        if !context.is_empty() {
            search.lattice.context.clone_from(&context);
            self.job.context = context;
        }
    }

    // The path of a search that replaces the display of this window, or zero
    // for the display itself. Even an isolated script change has to lead
    // the displayed text by the full margin after costs.
    fn found(&self, paths: &[Path]) -> usize {
        let (Some(search), Some((shown, alternatives))) = (&self.search, paths.split_first())
        else {
            return 0;
        };
        let policy = &self.policy;
        let mut best: Option<(usize, f32)> = None;
        let costs = search.costs(shown, alternatives, policy.change, self.margin);
        for (index, path) in paths.iter().enumerate().skip(1) {
            let Some(value) = search.adjusted_score(path, costs) else {
                return 0;
            };
            if best.is_none_or(|(_, other)| value > other)
                && self.keeps_fixed_words(&path.text)
                && searched_spelling_is_kept(&shown.text, &path.text, policy.katakana)
            {
                best = Some((index, value));
            }
        }
        match best {
            Some((index, value)) if value - shown.score >= self.margin => index,
            _ => 0,
        }
    }

    // The comparison of notations that follows the path chosen by a search.
    fn found_notation(&self, path: &Path, committed: &str) -> Option<Proposal> {
        let search = self.search.as_ref()?;
        let spoken: Vec<String> = path
            .steps
            .iter()
            .filter(|step| *step & SPAN_STEP != 0)
            .filter_map(|step| search.spans.get(usize::from(step & !SPAN_STEP))?.1.clone())
            .collect();
        self.notation(&path.text, &spoken, committed)
    }

    // Whether candidate `index` may replace the display under the safeguards
    // for names. A number heeds only the amount of katakana around it.
    fn admitted(&self, index: usize) -> bool {
        if self.job.context.is_empty() {
            return true;
        }
        let (shown, chosen) = (self.render(0), self.render(index));
        if self.spoken(index).is_some() {
            number_is_trusted(&shown, &chosen, self.policy.katakana)
        } else {
            preserves_name_spelling(&shown, &chosen, self.policy.katakana)
        }
    }

    // Only change the provisional spelling with a clear advantage over
    // both Mozc's default and the other spellings under consideration.
    // `committed` is the text before the conversion.
    fn winner(&self, scores: &[Option<f32>], committed: &str) -> Option<usize> {
        let job = &self.job;
        if scores.len() != job.candidates.len()
            || scores[..self.original_count].iter().any(Option::is_none)
            || scores.iter().flatten().any(|s| !s.is_finite())
        {
            return None;
        }
        if self.numerals {
            // Every candidate is scored: the check above covers the whole list.
            let values: Vec<f32> = scores.iter().copied().collect::<Option<_>>()?;
            let best = (1..values.len()).max_by(|a, b| values[*a].total_cmp(&values[*b]))?;
            let lead = values[best] - values[0];
            return Some(if lead >= self.margin { best } else { 0 });
        }
        let raw = scores;
        let mut scores: Vec<_> = raw
            .iter()
            .zip(&self.penalties)
            .map(|(s, p)| s.map_or(f32::NEG_INFINITY, |v| v - p))
            .collect();
        // The two notations of a number are one alternative, not rivals. Its
        // digits stand for it only with their lead over the kanji numerals.
        let lead = self.digit_lead(committed);
        for spoken in &self.numbers {
            let Some(digits) = spoken.digits else {
                continue;
            };
            // Digits are compared with digits. Where the display shows a
            // numeral, the model favors any spelling with digits over it, so
            // 49 has to lead 4級 rather than 四級. Without that spelling of
            // the display, the kanji numerals are compared instead.
            let fair = spoken.shown_digits.as_ref().is_none_or(|shown| {
                job.candidates
                    .iter()
                    .position(|c| c == shown)
                    .and_then(|index| raw[index].zip(raw[digits]))
                    .is_some_and(|(shown, number)| number - shown >= self.margin)
            });
            // The notation that stands for the number has to be one that may
            // be displayed. Otherwise its kanji numerals would be dropped for
            // digits that the safeguards then refuse.
            let stands = fair
                && self.admitted(digits)
                && spoken
                    .kanji
                    .is_none_or(|kanji| scores[digits] - scores[kanji] >= lead);
            match spoken.kanji {
                Some(kanji) if stands => scores[kanji] = f32::NEG_INFINITY,
                _ if stands => {}
                _ => scores[digits] = f32::NEG_INFINITY,
            }
        }
        for &reference in &self.references {
            scores[reference] = f32::NEG_INFINITY;
        }
        let mut order: Vec<_> = (0..scores.len()).collect();
        order.sort_by(|a, b| scores[*b].total_cmp(&scores[*a]));
        let originals: Vec<_> = order
            .iter()
            .copied()
            .filter(|&i| i < self.original_count)
            .collect();
        let mut winner = 0;
        if let [first, second, ..] = originals[..] {
            let runner_up_margin = if job.context.is_empty() {
                self.margin
            } else {
                self.policy.runner_up * self.margin
            };
            if scores[first] - scores[0] >= self.margin
                && scores[first] - scores[second] >= runner_up_margin
            {
                winner = first;
            }
        }
        let best = order[0];
        let expanded_margin = self.margin + self.policy.added;
        if best >= self.original_count && scores[best] - scores[order[1]] >= expanded_margin {
            winner = best;
        }
        if winner != 0 && !self.admitted(winner) {
            winner = 0;
        }
        // While the words of the window are looked at again, the number is
        // written with kanji numerals. Its notation is compared once they are
        // settled, like that of every other number. So it is where the kanji
        // numerals were not scored beside the digits.
        if let Some(spoken) = self.numbers.iter().find(|s| s.digits == Some(winner))
            && let Some(kanji) = spoken.kanji
            && (self.round < self.policy.rounds || raw[kanji].is_none())
        {
            winner = kanji;
        }
        Some(winner)
    }
}

enum Scan {
    /// The search or a model job has not answered yet.
    Waiting,
    /// The text with every accepted change, if any window was scored.
    Finished(Option<String>, RefinementOutcome),
}

// Put the chosen spelling of each scored window back into the displayed text.
fn compose(base: &str, edits: &[(usize, usize, String)]) -> String {
    let mut ordered: Vec<_> = edits.iter().collect();
    ordered.sort_by_key(|edit| std::cmp::Reverse(edit.0));
    let mut text = base.to_owned();
    for (start, end, value) in ordered {
        text.replace_range(*start..*end, value);
    }
    text
}

// Keep the numerical value chosen by the converter. Use the width of digits
// already typed in committed text only when that text uses ASCII digits
// consistently. Digits in the conversion itself, such as a calendar year,
// are the same evidence: one text does not mix the two widths.
fn contextual_digits(surface: &str, committed: &str) -> Option<String> {
    let wide = |c: char| ('０'..='９').contains(&c);
    let ascii = |text: &str| text.bytes().any(|b| b.is_ascii_digit());
    if !surface.contains(wide) || !(ascii(committed) || ascii(surface)) || committed.contains(wide)
    {
        return None;
    }
    Some(
        surface
            .chars()
            .map(|c| {
                if wide(c) {
                    char::from(b'0' + (u32::from(c) - u32::from('０')) as u8)
                } else {
                    c
                }
            })
            .collect(),
    )
}

pub(super) struct Pending {
    revision: Revision,
    candidate_revision: u64,
    started: Instant,
    /// A reserved segment job, owned and cancelled by the refinement.
    pub(super) segment: Option<u64>,
    context: String,
    year: Option<String>,
    learned: Option<usize>,
    search: Option<probe::Ticket>,
    // In-process converters have no independent worker to own their session.
    inline: Option<Box<Scoring>>,
}

/// Spellings chosen before the disposable converter sees the reading.
#[derive(Clone, Copy)]
struct Fixed {
    learned: Option<usize>,
    years: bool,
}

struct Alternatives {
    windows: Vec<Proposal>,
    keep_digit_width: bool,
}

struct Scoring {
    started: Instant,
    years: bool,
    keep_digit_width: bool,
    context: String,
    work: Option<(u64, Proposal)>,
    /// Windows not yet scored, the next one last.
    queue: Vec<Proposal>,
    submitted: bool,
    /// The displayed text when the search answered.
    base: String,
    /// Byte ranges of `base` and the spelling chosen for each.
    edits: Vec<(usize, usize, String)>,
    evaluated: bool,
}

// A reading can contain marks from more than one punctuation setting.
fn is_clause_separator(c: char) -> bool {
    matches!(c, '、' | '。' | '，' | '．')
}

// Count the nonempty segments that clause splitting would produce. Mozc
// can put a mark in its own segment or join two clauses in one segment.
fn has_internal_context(parts: &[Segment]) -> bool {
    parts
        .iter()
        .flat_map(|part| part.reading.split(is_clause_separator))
        .filter(|reading| !reading.is_empty())
        .nth(1)
        .is_some()
}

// Mozc folds ， and ． to ASCII in conversion keys. Restoring the reading
// requires the fullwidth forms. Only restore them when the displayed marks
// agree, and keep the original keys for verifying the probe's conversion.
fn sentence_preedit(preedit: &Preedit) -> Option<Cow<'_, Preedit>> {
    let mut result = Cow::Borrowed(preedit);
    let mut length = 0;
    for (index, part) in preedit.segments.iter().enumerate() {
        length += part.reading.chars().count();
        if length > limits::READING_CHARS {
            return None;
        }
        if !part.reading.contains([',', '.']) {
            continue;
        }
        let restored = part.reading.replace(',', "，").replace('.', "．");
        if restored
            .matches(is_clause_separator)
            .ne(part.value.matches(is_clause_separator))
        {
            return None;
        }
        result.to_mut().segments[index].reading = restored;
    }
    Some(result)
}

impl Pending {
    pub(super) fn prepare(session: &Session, context: String, dates: bool) -> Option<Self> {
        let preedit = sentence_preedit(&session.snapshot.preedit)?;
        let parts = &preedit.segments;
        let whole = reading(&preedit);
        if session.manual
            || (session.live != live::State::Showing
                && session.choices.get(session.selected_choice)?.source != CandidateSource::Mozc)
            || !kanade_llm::eligible(
                Privacy::Normal,
                &whole.replace(is_clause_separator, ""),
                false,
            )
        {
            return None;
        }
        // A preference can already be first in Mozc, without a selection.
        let learned = session
            .automatic
            .then_some(session.snapshot.focused_segment);
        let year = if dates && learned.is_none() && whole.contains("ねん") {
            calendar::surface(parts, &context)
        } else {
            None
        };
        if year.is_none()
            && (!(1..=24).contains(&parts.len())
                || (learned.is_some() && parts.len() == 1)
                || ((context.is_empty() || learned.is_some()) && !has_internal_context(parts)))
        {
            return None;
        }
        Some(Self {
            revision: session.revision,
            candidate_revision: session.candidate_revision,
            started: Instant::now(),
            segment: None,
            context,
            year,
            learned,
            search: None,
            inline: None,
        })
    }

    fn fixed(&self) -> Fixed {
        Fixed {
            learned: self.learned,
            years: self.year.is_some(),
        }
    }

    /// Whether nothing of this conversion can be shown without a score. A
    /// calendar year needs none.
    pub(super) fn needs_model(&self) -> bool {
        self.year.is_none()
    }

    fn current(&self, session: &Session, settings: &config::Config) -> bool {
        self.revision == session.revision
            && self.candidate_revision == session.candidate_revision
            && !session.manual
            && session.snapshot.converting
            && session.privacy == Privacy::Normal
            && settings.llm
            && session.origin.may_learn(&session.app, settings)
            && (self.year.is_none() || settings.calculated_dates)
    }

    fn expired(&self) -> bool {
        self.started.elapsed() >= Duration::from_millis(limits::RESULT_TTL_MS)
    }

    pub(super) fn cancel(self, llm: Option<&(dyn Rerank + Sync)>) {
        // Dropping the ticket also wakes the worker if it is awaiting a score.
        if let (Some(inline), Some(llm)) = (self.inline, llm) {
            inline.cancel(llm);
        }
    }
}

// The inflection data covers single-kanji stems with the same kana ending.
fn ending(surface: &str) -> Option<&str> {
    let split = surface
        .trim_end_matches(|c| ('ぁ'..='ゖ').contains(&c))
        .len();
    let (stem, kana) = surface.split_at(split);
    let mut chars = stem.chars();
    let single = chars.next().is_some_and(|c| ('一'..='鿿').contains(&c)) && chars.next().is_none();
    (single && kana.chars().count() >= 2).then_some(kana)
}

fn key(special: SpecialKey) -> Key {
    Key {
        special: special as i32,
        ..Default::default()
    }
}

struct Ending<'a> {
    prefix: &'a [Segment],
    displayed: &'a str,
    inflection: &'a str,
    attached: &'a str,
    mark: &'a str,
}

impl<'a> Ending<'a> {
    fn parse(parts: &'a [Segment]) -> Option<Self> {
        let (last, prefix) = parts.split_last()?;
        let mark = last
            .reading
            .strip_suffix(is_clause_separator)
            .map_or("", |stem| &last.reading[stem.len()..]);
        let (verb, prefix, attached) = if !mark.is_empty() && last.reading == mark {
            if last.value != mark {
                return None;
            }
            let (verb, prefix) = prefix.split_last()?;
            (verb, prefix, "")
        } else {
            (last, prefix, mark)
        };
        let reading = verb.reading.strip_suffix(attached)?;
        let displayed = verb.value.strip_suffix(attached)?;
        if !(1..=3).contains(&prefix.len())
            || reading.contains(is_clause_separator)
            || prefix
                .iter()
                .any(|part| part.reading.contains(is_clause_separator))
        {
            return None;
        }
        Some(Self {
            prefix,
            displayed,
            inflection: ending(displayed)?,
            attached,
            mark,
        })
    }

    fn proposal(
        &self,
        last: &[FocusCandidate],
        mut job: Job,
        policy: &Preview,
    ) -> Option<Proposal> {
        job.reading = job.reading.strip_suffix(self.mark)?.to_owned();
        job.prefix = self.prefix.iter().map(|s| s.value.as_str()).collect();
        job.candidates.push(self.displayed.to_owned());
        for c in last.iter().take(limits::CANDIDATES) {
            let Some(value) = c.value.strip_suffix(self.attached) else {
                continue;
            };
            if !c.transliteration
                && ending(value) == Some(self.inflection)
                && !job.candidates.iter().any(|v| v == value)
                && job.candidates.len() < limits::CANDIDATES
            {
                job.candidates.push(value.to_owned());
            }
        }
        job.valid().then(|| Proposal {
            before: String::new(),
            after: self.mark.to_owned(),
            penalties: vec![0.; job.candidates.len()],
            original_count: job.candidates.len(),
            changes: vec![None; job.candidates.len()],
            numbers: Vec::new(),
            references: Vec::new(),
            undecided: Vec::new(),
            job,
            margin: policy.ending,
            numerals: false,
            lattice: None,
            round: 1,
            policy: *policy,
            search: None,
        })
    }
}

// What a search may change beside a name. The worker writes a middle dot
// only where the weights expect one, so a text that differs from the display
// in nothing but dots is kept. Otherwise only the amount of katakana beside
// which the weights keep kanji applies: a search respells several segments
// at once, and the other safeguards for single respellings refused more
// right texts than wrong ones.
fn searched_spelling_is_kept(original: &str, candidate: &str, katakana_limit: u8) -> bool {
    let plain = |text: &str| text.replace('・', "");
    if plain(original) == plain(candidate) {
        return true;
    }
    let original: Vec<char> = original.chars().collect();
    let candidate: Vec<char> = candidate.chars().collect();
    let (old, _) = differing(&original, &candidate);
    !beside_katakana(&original, old, katakana_limit)
}

// The window as the worker searches it: every spelling of every segment, the
// numbers read across segments and the other divisions of the reading that
// the probe found. `None` where the bounds of a search do not hold it.
fn searched(
    parts: &[Segment],
    lists: &[Vec<FocusCandidate>],
    item: &Proposal,
    numbers: &[spoken::Number],
    splits: &[search::Split],
) -> Option<Searched> {
    let usable = |value: &str| {
        (1..=limits::CANDIDATE_CHARS).contains(&value.chars().count())
            && !value.chars().any(char::is_control)
            && !kanade_llm::profile::TSUMUGI.prompt.reserves(value)
    };
    // The character displayed ahead of each segment: a search keeps the
    // hiragana that the converter attached to a katakana word.
    let ahead = |index: usize| match index.checked_sub(1) {
        Some(previous) => parts[previous].value.chars().last(),
        None => item.job.context.chars().last(),
    };
    let mut segments = Vec::with_capacity(parts.len());
    for (index, (part, list)) in parts.iter().zip(lists).enumerate() {
        let offered =
            |value: &str| usable(value) && kana::respellable(&[&part.value], value, ahead(index));
        let mut choices = vec![part.value.clone()];
        for candidate in list {
            if choices.len() < limits::SEARCH_CHOICES
                && !candidate.transliteration
                && offered(&candidate.value)
                && !choices.contains(&candidate.value)
            {
                choices.push(candidate.value.clone());
            }
        }
        // A spelling that agreed with the source text where the dictionary
        // order did not is searched even where the dictionary lacks it. It
        // takes the last place of a full list.
        if !list.is_empty()
            && let Some((spelling, _)) = search::teacher_spelling(&part.reading, &part.value)
            && offered(&spelling)
            && !choices.contains(&spelling)
        {
            choices.truncate(limits::SEARCH_CHOICES - 1);
            choices.push(spelling);
        }
        segments.push(choices);
    }
    let width = |segments: &[Segment]| -> usize { segments.iter().map(|s| s.value.len()).sum() };
    let mut spans: Vec<Span> = Vec::new();
    let mut costs = Vec::new();
    let mut add = |first: usize, end: usize, text: &str, cost: f32, number: Option<String>| {
        let covered: Vec<&str> = parts[first..end].iter().map(|s| s.value.as_str()).collect();
        let displayed = covered.concat();
        let known = |span: &Span| {
            (
                usize::from(span.first),
                usize::from(span.end),
                span.text.as_str(),
            ) == (first, end, text)
        };
        if spans.len() < limits::SEARCH_SPANS
            && first < end
            && usable(text)
            && text != displayed
            && kana::respellable(&covered, text, ahead(first))
            && !spans.iter().any(known)
        {
            spans.push(Span {
                first: first as u8,
                end: end as u8,
                text: text.to_owned(),
            });
            costs.push((cost, number));
        }
    };
    // A number that the converter read as separate words, in kanji numerals.
    // Whether it is written with digits is compared once the words are chosen.
    for number in numbers.iter().take(2) {
        let kanji = &number.spellings()[0];
        let range = number.range.clone();
        add(
            range.start,
            range.end,
            &number.written(kanji),
            item.policy.rank,
            Some(kanji.clone()),
        );
    }
    for split in splits {
        let Some(text) = item.job.candidates.get(split.index) else {
            continue;
        };
        let from = width(&parts[..split.start]);
        let Some(to) = text.len().checked_sub(width(&parts[split.end..])) else {
            continue;
        };
        if let Some(inner) = text.get(from..to) {
            add(
                split.start,
                split.end,
                inner,
                item.penalties[split.index],
                None,
            );
        }
    }
    let lattice = Spellings {
        context: item.job.context.clone(),
        reading: item.job.reading.clone(),
        segments,
        spans,
    };
    lattice.valid().then_some(Searched {
        lattice,
        spans: costs,
    })
}

// Mozc can offer a reading in kana for an entire name, or omit the dots in
// a transliterated name. Those are useful manual choices even when a small
// language model strongly prefers the more common spelling. Kanji in a text
// with `katakana` or more katakana characters, as beside a transliterated
// name, are kept as well; zero leaves them to the model.
fn preserves_name_spelling(original: &str, candidate: &str, katakana_limit: u8) -> bool {
    let original: Vec<char> = original.chars().collect();
    let candidate: Vec<char> = candidate.chars().collect();
    let (old, new) = differing(&original, &candidate);
    let old_kanji = kanji_count(old);
    let old_katakana = katakana_count(old);
    !(old.contains(&'・')
        || new.contains(&'・')
        || (old_kanji >= 2 && kanji_count(new) < old_kanji)
        || (old_katakana >= 3 && katakana_count(new) < old_katakana)
        || beside_katakana(&original, old, katakana_limit))
}

// A number read across segments replaces words that were never a name, so
// fewer kanji or katakana are no sign of one. Only the amount of katakana
// beside which the weights keep kanji applies.
fn number_is_trusted(original: &str, candidate: &str, katakana_limit: u8) -> bool {
    let original: Vec<char> = original.chars().collect();
    let candidate: Vec<char> = candidate.chars().collect();
    let (old, _) = differing(&original, &candidate);
    !beside_katakana(&original, old, katakana_limit)
}

// The characters of two texts between their common beginning and end.
fn differing<'a>(original: &'a [char], candidate: &'a [char]) -> (&'a [char], &'a [char]) {
    let prefix = original
        .iter()
        .zip(candidate)
        .take_while(|(a, b)| a == b)
        .count();
    let left = &original[prefix..];
    let right = &candidate[prefix..];
    let suffix = left
        .iter()
        .rev()
        .zip(right.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (&left[..left.len() - suffix], &right[..right.len() - suffix])
}

fn kanji_count(text: &[char]) -> usize {
    text.iter().filter(|&&c| ('一'..='鿿').contains(&c)).count()
}

fn katakana_count(text: &[char]) -> usize {
    text.iter()
        .filter(|&&c| matches!(c, 'ァ'..='ヺ' | 'ー'))
        .count()
}

// Whether `old`, a part of `original`, has kanji that the weights keep
// because the text holds `limit` or more katakana characters.
fn beside_katakana(original: &[char], old: &[char], limit: u8) -> bool {
    kanji_count(old) > 0 && limit > 0 && katakana_count(original) >= usize::from(limit)
}

// `spoken` are the numbers read across `parts`, as found in their whole
// clause. `before` and `after` are the texts displayed around `parts`.
fn contextual_proposal(
    parts: &[Segment],
    lists: &[Vec<FocusCandidate>],
    mut job: Job,
    policy: &Preview,
    spoken: &[spoken::Number],
    before: &str,
    after: &str,
) -> Proposal {
    job.candidates
        .push(parts.iter().map(|s| s.value.as_str()).collect());
    let mut penalties = vec![0.0];
    let mut changes = vec![Some(Vec::new())];
    // Reserve at most two slots for source-confirmed alternatives. They still
    // need a positive model score lead and pass the normal preview checks.
    for (pos, part) in parts.iter().enumerate() {
        if !lists[pos].is_empty()
            && let Some((spelling, support)) = search::teacher_spelling(&part.reading, &part.value)
        {
            let value = search::substitute(parts, pos, &spelling);
            if value.chars().count() <= limits::CANDIDATE_CHARS
                && preserves_name_spelling(&job.candidates[0], &value, policy.katakana)
                && !job.candidates.contains(&value)
            {
                job.candidates.push(value);
                penalties.push(if support >= 5 { -3.5 } else { -2.5 });
                changes.push(Some(vec![(pos, spelling)]));
                if job.candidates.len() == 3 {
                    break;
                }
            }
        }
    }
    // A number that the converter read as separate words takes the next
    // slots, with kanji numerals and with digits, so that both are scored.
    let mut numbers = Vec::new();
    // The two spellings of each of them, and whether the kanji numerals took
    // a slot of their own. Their places are known once every slot is taken.
    let mut twins: Vec<([Option<String>; 2], bool)> = Vec::new();
    for number in spoken.iter().take(2) {
        let mut texts = [None, None];
        let mut own = false;
        for (slot, spelling) in number.spellings().iter().enumerate() {
            let value: String = parts[..number.range.start]
                .iter()
                .map(|s| s.value.clone())
                .chain([number.written(spelling)])
                .chain(parts[number.range.end..].iter().map(|s| s.value.clone()))
                .collect();
            let offered = match job.candidates.iter().position(|c| *c == value) {
                Some(index) => index > 0,
                None => {
                    let added = value.chars().count() <= limits::CANDIDATE_CHARS
                        && number_is_trusted(&job.candidates[0], &value, policy.katakana);
                    if added {
                        job.candidates.push(value.clone());
                        penalties.push(policy.rank);
                        changes.push(None);
                        own |= slot == 0;
                    }
                    added
                }
            };
            texts[slot] = offered.then_some(value);
        }
        if texts.iter().any(Option::is_some) {
            let width =
                |segments: &[Segment]| -> usize { segments.iter().map(|s| s.value.len()).sum() };
            let from = width(&parts[..number.range.start]);
            let to = from + width(&parts[number.range.clone()]);
            numbers.push(Spoken {
                number: number.clone(),
                kanji: None,
                digits: None,
                shown_digits: numerals::digits_within(&job.candidates[0], after, from..to),
            });
            twins.push((texts, own));
        }
    }
    // Take the next distinct alternative at each position before exploring lower ranks.
    let mut later = 0;
    for rank in 1..=3 {
        for (pos, list) in lists.iter().enumerate() {
            if let Some(c) = list.get(rank)
                && !c.transliteration
            {
                let value: String = parts
                    .iter()
                    .enumerate()
                    .map(|(i, s)| {
                        if i == pos {
                            c.value.as_str()
                        } else {
                            s.value.as_str()
                        }
                    })
                    .collect();
                if value.chars().count() <= limits::CANDIDATE_CHARS
                    && !job.candidates.contains(&value)
                {
                    job.candidates.push(value);
                    penalties.push(rank as f32 * policy.rank);
                    changes.push(Some(vec![(pos, c.value.clone())]));
                    later += usize::from(rank > 1);
                    if job.candidates.len() == limits::CANDIDATES {
                        break;
                    }
                }
            }
        }
        if job.candidates.len() == limits::CANDIDATES {
            break;
        }
    }
    // What the digits of a number are compared with has to be scored: the
    // display with its own numerals in digits. Unless it is a candidate
    // already, it takes one of the nine places that are always scored: a
    // free one, or that of a second or third alternative, which moves back.
    // The first alternative of every segment keeps its place. Where no other
    // place is left, the number's kanji numerals give theirs. The number is
    // then compared in digits, and its notation afterwards. Digits that the
    // safeguards refuse are not worth the place.
    let whole = |text: &str| format!("{before}{}{text}{after}", job.prefix);
    let mut room = limits::CANDIDATES - job.candidates.len() + later;
    let mut shown: Vec<String> = Vec::new();
    let mut behind: Vec<String> = Vec::new();
    for (spoken, (texts, own)) in numbers.iter().zip(&twins) {
        let (Some(digits), Some(text)) = (&texts[1], &spoken.shown_digits) else {
            continue;
        };
        if text.chars().count() > limits::CANDIDATE_CHARS
            || job.candidates.contains(text)
            || shown.contains(text)
        {
            continue;
        }
        if room > 0 {
            room -= 1;
        } else if *own
            && (job.context.is_empty()
                || number_is_trusted(&whole(&job.candidates[0]), &whole(digits), policy.katakana))
        {
            behind.extend(texts[0].clone());
        } else {
            continue;
        }
        shown.push(text.clone());
    }
    let mut moved = Vec::new();
    for text in &behind {
        if let Some(at) = job.candidates.iter().position(|c| c == text) {
            moved.push((
                job.candidates.remove(at),
                penalties.remove(at),
                changes.remove(at),
            ));
        }
    }
    let at = job
        .candidates
        .len()
        .min(limits::CANDIDATES.saturating_sub(shown.len()));
    for (offset, text) in shown.iter().enumerate() {
        job.candidates.insert(at + offset, text.clone());
        penalties.insert(at + offset, 0.0);
        changes.insert(at + offset, None);
    }
    let at = job.candidates.len().min(limits::CANDIDATES);
    for (offset, (text, penalty, change)) in moved.into_iter().enumerate() {
        job.candidates.insert(at + offset, text);
        penalties.insert(at + offset, penalty);
        changes.insert(at + offset, change);
    }
    let place = |text: &String| job.candidates.iter().position(|c| c == text);
    let references: Vec<_> = shown.iter().filter_map(place).collect();
    for (spoken, (texts, _)) in numbers.iter_mut().zip(&twins) {
        spoken.kanji = texts[0].as_ref().and_then(place);
        spoken.digits = texts[1].as_ref().and_then(place);
    }
    let original_count = job.candidates.len().min(limits::CANDIDATES);
    let mut p = Proposal {
        job,
        before: String::new(),
        after: String::new(),
        penalties,
        margin: policy.sentence,
        original_count,
        numerals: false,
        changes,
        numbers,
        references,
        undecided: Vec::new(),
        lattice: None,
        round: 1,
        policy: *policy,
        search: None,
    };
    search::widen(&mut p, parts, lists);
    p
}

// Score a clause in windows within the model's limits, the last window first.
// The text displayed before a window supplies the same left context as
// preceding text; the text after it is kept as displayed.
fn scored_windows(
    parts: &[Segment],
    lists: &[Vec<FocusCandidate>],
    job: &Job,
    limit: usize,
    policy: &Preview,
    explore: impl FnOnce(&Lattice, &mut Proposal) -> Vec<search::Split>,
) -> Vec<Proposal> {
    let mut found = Vec::new();
    let mut explore = Some(explore);
    // Numbers that the converter read as separate words. The whole clause is
    // read for them, and each is scored whole.
    let mut numbers = spoken::numbers(parts, lists);
    numbers.retain(|number| !lists[number.range.clone()].iter().any(Vec::is_empty));
    // Without preceding text, the first segment has nothing to its left: a
    // listed text needs a context. A search writes it after the reading alone.
    let first = usize::from(job.context.is_empty() && policy.beam == 0);
    let mut end = parts.len();
    while end > first && found.len() < limit {
        let mut start = end;
        let mut length = 0;
        while start > first && end - start < 8 {
            let chars = parts[start - 1].value.chars().count();
            if length + chars > limits::CANDIDATE_CHARS {
                break;
            }
            length += chars;
            start -= 1;
        }
        if start == end {
            // A single segment exceeds the limit. Leave it as displayed.
            end -= 1;
            continue;
        }
        // A window does not begin inside a number: the next window takes it.
        let cut = |number: &&spoken::Number| {
            let range = &number.range;
            range.start < start && start < range.end && range.end < end
        };
        if let Some(number) = numbers.iter().find(cut) {
            start = number.range.end;
        }
        let window = &parts[start..end];
        let choices = &lists[start..end];
        if choices.iter().all(Vec::is_empty) {
            end = start;
            continue;
        }
        let before: String = parts[..start].iter().map(|s| s.value.as_str()).collect();
        let mut job = job.clone();
        if window.len() < parts.len() {
            let reading: String = window.iter().map(|s| s.reading.as_str()).collect();
            job.reading = kanade_llm::katakana(&reading);
        }
        if start > 0 {
            job.context = kanade_llm::context_window(&format!("{}{before}", job.context));
            // The text before the window may not be sent. A search writes the
            // window after its reading alone; a listed text needs a context.
            if job.context.is_empty() && policy.beam == 0 {
                end = start;
                continue;
            }
        }
        let inside: Vec<_> = numbers
            .iter()
            .filter(|number| start <= number.range.start && number.range.end <= end)
            .map(|number| {
                let mut number = number.clone();
                number.range = number.range.start - start..number.range.end - start;
                number
            })
            .collect();
        let after: String = parts[end..].iter().map(|s| s.value.as_str()).collect();
        let mut item = contextual_proposal(window, choices, job, policy, &inside, &before, &after);
        let lattice = Lattice {
            parts: window.to_vec(),
            lists: choices.to_vec(),
            numbers: inside,
        };
        let splits = explore
            .take()
            .map_or_else(Vec::new, |probe| probe(&lattice, &mut item));
        search::paired(&mut item, window, choices);
        search::extend_splits(&mut item, window, choices, &splits);
        if policy.beam > 0 {
            item.search = searched(window, choices, &item, &lattice.numbers, &splits);
        }
        item.before = before;
        item.after = after;
        item.lattice = Some(lattice);
        if item.search.is_some() || item.job.valid_for(true) {
            found.push(item);
        }
        end = start;
    }
    found
}

fn with_years(
    parts: &[Segment],
    lists: &[Vec<FocusCandidate>],
    spans: &[(usize, usize, String)],
) -> (Vec<Segment>, Vec<Vec<FocusCandidate>>) {
    let mut segments = Vec::new();
    let mut choices = Vec::new();
    let mut at = 0;
    for (start, end, year) in spans {
        segments.extend_from_slice(&parts[at..*start]);
        choices.extend_from_slice(&lists[at..*start]);
        segments.push(Segment {
            reading: parts[*start..*end]
                .iter()
                .map(|s| s.reading.as_str())
                .collect(),
            value: year.clone(),
            ..Default::default()
        });
        choices.push(vec![FocusCandidate {
            reading: String::new(),
            annotation: String::new(),
            value: year.clone(),
            transliteration: false,
            history_deletable: false,
        }]);
        at = *end;
    }
    segments.extend_from_slice(&parts[at..]);
    choices.extend_from_slice(&lists[at..]);
    (segments, choices)
}

// Keep the typing session untouched. Check the reconstructed segmentation before using each list.
// With `years`, calendar years written across segments are replaced before scoring.
fn alternatives<C: ConversionEngine>(
    backend: &mut C,
    original: &Preedit,
    context: &str,
    fixed: Fixed,
    policy: &Preview,
    cleanup_timeout: Option<Duration>,
    check: impl Fn() -> Option<()>,
) -> Option<Alternatives> {
    let preedit = sentence_preedit(original)?;
    let parts = &preedit.segments;
    let whole = reading(&preedit);
    let ending = if policy.beam == 0 && context.is_empty() && !fixed.years {
        Ending::parse(parts)
    } else {
        None
    };
    let split_deadline = Instant::now() + Duration::from_millis(80);
    check()?;
    let probe = backend.create_session().ok()?;
    // Finish the current exchange before observing cancellation. All exits
    // from collect still delete the disposable session below.
    let collect = |backend: &mut C| -> Option<Alternatives> {
        check()?;
        backend.restore(probe, &whole).ok()?;
        check()?;
        let mut snap = backend.key(probe, &key(SpecialKey::Space), context).ok()?;
        let mut lists = Vec::with_capacity(parts.len());
        let mut keep_digit_width = false;
        let job = Job {
            context: context.into(),
            reading: kanade_llm::katakana(&whole),
            prefix: String::new(),
            suffix: String::new(),
            candidates: Vec::new(),
        };
        for pos in 0..parts.len() {
            check()?;
            if !snap.converting
                || snap.commit.is_some()
                || snap.focused_segment != pos
                || !snap
                    .preedit
                    .segments
                    .iter()
                    .map(|s| &s.reading)
                    .eq(original.segments.iter().map(|s| &s.reading))
            {
                return None;
            }
            // An empty probe list means that the displayed spelling is the
            // only one allowed. It still supplies context to all other words.
            let displayed = snap
                .candidates
                .iter()
                .position(|c| c.value == parts[pos].value)
                .filter(|_| fixed.learned != Some(pos));
            if displayed.is_none() && parts[pos].value.contains(|c| matches!(c, '０'..='９')) {
                keep_digit_width = true;
            }
            if let Some(ending) = &ending {
                if pos == ending.prefix.len() {
                    displayed?;
                    return Some(Alternatives {
                        windows: vec![ending.proposal(&snap.candidates, job, policy)?],
                        keep_digit_width,
                    });
                }
            } else if let Some(displayed) = displayed {
                // The disposable profile has no conversion history. Anchor the
                // comparison to the visible spelling, even if it ranks lower here.
                snap.candidates[..=displayed].rotate_right(1);
                let mut list = Vec::<FocusCandidate>::new();
                for c in &snap.candidates {
                    if !list.iter().any(|other| other.value == c.value) {
                        list.push(c.clone());
                    }
                    if list.len() == limits::SEARCH_CHOICES {
                        break;
                    }
                }
                lists.push(list);
            } else {
                lists.push(Vec::new());
            }
            if pos + 1 < parts.len() {
                check()?;
                snap = backend.key(probe, &key(SpecialKey::Right), context).ok()?;
            }
        }
        // A calendar year takes the place of the segments that spell it. The
        // other segments are scored around it; the year itself has one spelling.
        let dated = fixed
            .years
            .then(|| calendar::years(parts, context))
            .flatten()
            .filter(|spans| {
                spans
                    .iter()
                    .all(|&(start, end, _)| !lists[start..end].iter().any(Vec::is_empty))
            })
            .map(|spans| with_years(parts, &lists, &spans));
        let (parts, lists) = match &dated {
            Some((parts, lists)) => (parts.as_slice(), lists.as_slice()),
            None => (parts.as_slice(), lists.as_slice()),
        };
        let resegment = |lattice: &Lattice, p: &mut Proposal| {
            search::resegment(backend, probe, lattice, p, split_deadline, &check)
        };
        let found = if whole.contains(is_clause_separator) {
            clause::proposals(parts, lists, &job, policy, resegment)
        } else {
            scored_windows(parts, lists, &job, MAX_WINDOWS, policy, resegment)
        };
        check()?;
        (!found.is_empty()).then_some(Alternatives {
            windows: found,
            keep_digit_width,
        })
    };
    let result = collect(backend);
    if !backend.healthy() {
        return None;
    }
    // Only a background search can spend extra time releasing its session.
    // An inline scan remains under the input request's original deadline.
    if let Some(timeout) = cleanup_timeout {
        backend.set_deadline(Some(Instant::now() + timeout));
    }
    backend.delete_session(probe).ok()?;
    result
}

impl<C: ConversionEngine> Engine<C> {
    /// Only the first successful ACK can enqueue work. Never wait for a
    /// search, a free queue slot or a model answer on the input connection.
    pub(super) fn start_sentence(&mut self, session: &mut Session) {
        let (Some(worker), Some(llm), Some(pending)) =
            (&mut self.probe, &self.llm, session.sentence.as_ref())
        else {
            return;
        };
        if !pending.current(session, &self.settings) || pending.expired() {
            return;
        }
        let ticket = worker.submit(
            &session.snapshot.preedit,
            pending,
            self.preview,
            llm.clone(),
        );
        if let Some(pending) = &mut session.sentence {
            pending.search = ticket;
        }
    }

    pub(super) fn poll_sentence(
        &mut self,
        session: &mut Session,
        poll: &CandidatePoll,
        seq: u64,
    ) -> Result<response::Body, Code> {
        let revision = session.revision;
        let status = |pending, outcome| {
            Ok(response::Body::Candidates(CandidateUpdate {
                revision: Some(revision),
                candidates: None,
                pending,
                refinement_outcome: outcome as i32,
            }))
        };
        if poll.revision != Some(revision) || poll.candidate_revision != session.candidate_revision
        {
            return status(false, RefinementOutcome::Unspecified);
        }
        if session.pending.is_some() {
            return status(true, RefinementOutcome::Unspecified);
        }
        session.check_revision(poll.revision, seq)?;
        let mut pending = session.sentence.take().ok_or(Code::Invalid)?;
        let llm = self.llm.as_deref();
        if !pending.current(session, &self.settings) {
            pending.cancel(llm);
            return status(false, RefinementOutcome::Unspecified);
        }
        if pending.expired() {
            pending.cancel(llm);
            return status(false, RefinementOutcome::TimedOut);
        }
        let Some(llm) = llm else {
            return status(false, RefinementOutcome::Unavailable);
        };
        let scan = if self.probe.is_some() {
            match &pending.search {
                Some(ticket) => ticket.poll(),
                None => Scan::Finished(None, RefinementOutcome::Unavailable),
            }
        } else {
            // An in-process converter can only be borrowed by its owner.
            pending.inline_scan(
                &mut self.backend,
                &session.snapshot.preedit,
                &self.preview,
                llm,
            )
        };
        if pending.expired() {
            pending.cancel(Some(llm));
            return status(false, RefinementOutcome::TimedOut);
        }
        let (scored, outcome) = match scan {
            Scan::Waiting
                if pending.year.is_some()
                    && pending.started.elapsed() >= Duration::from_millis(SCAN_APPLY_MS) =>
            {
                pending.search = None;
                (None, RefinementOutcome::TimedOut)
            }
            Scan::Waiting => {
                session.sentence = Some(pending);
                return status(true, RefinementOutcome::Unspecified);
            }
            Scan::Finished(scored, outcome) => (scored, outcome),
        };
        // A calendar year needs no model. Show it even when nothing was scored.
        let digits = |text: String| contextual_digits(&text, &pending.context).unwrap_or(text);
        let year = pending.year.take().map(digits);
        let Some(value) = scored.or_else(|| year.clone()) else {
            return status(false, outcome);
        };
        if value == surface(&session.snapshot.preedit) {
            return status(false, RefinementOutcome::Evaluated);
        }
        let source = if year.as_ref() == Some(&value) {
            CandidateSource::Date
        } else {
            CandidateSource::Llm
        };
        self.apply_sentence(session, seq, value, source)
            .map(response::Body::Key)
    }

    pub(super) fn apply_sentence(
        &mut self,
        session: &mut Session,
        seq: u64,
        value: String,
        source: CandidateSource,
    ) -> Result<KeyReply, Code> {
        refine::cancel(self.llm.as_deref(), session);
        let choice =
            candidates::Choice::sentence(value, reading(&session.snapshot.preedit), source);
        let preview = self.choose(session, &choice, false)?;
        session.automatic = true;
        if session.live == live::State::Showing {
            // Preserve the deferred ordering until the user actually opens the list.
            return self.reply(session, seq, preview, true);
        }
        if let Some(order) = &mut session.frozen {
            order.set_sentence(&session.snapshot, &choice);
        }
        choice.prepend_sentence(&session.snapshot, &mut session.choices);
        session.selected_choice = 0;
        let mut reply = self.reply(session, seq, preview, true)?;
        if let Some(page) = &mut reply.candidates {
            page.refinement_outcome = if source == CandidateSource::Llm {
                RefinementOutcome::Evaluated
            } else {
                RefinementOutcome::Unspecified
            } as i32;
        }
        Ok(reply)
    }
}

impl Pending {
    fn inline_scan(
        &mut self,
        backend: &mut impl ConversionEngine,
        preedit: &Preedit,
        policy: &Preview,
        llm: &(dyn Rerank + Sync),
    ) -> Scan {
        if self.inline.is_none() {
            if llm.setup_required() || llm.paused() {
                return Scan::Finished(None, refine::unscored(Some(llm)));
            }
            let fixed = self.fixed();
            let proposals =
                alternatives(backend, preedit, &self.context, fixed, policy, None, || {
                    Some(())
                });
            self.inline = proposals
                .and_then(|items| Scoring::new(items, self.started, &self.context, fixed.years))
                .map(Box::new);
        }
        match &mut self.inline {
            Some(scoring) => scoring.advance(llm, || false),
            None => Scan::Finished(None, RefinementOutcome::Unspecified),
        }
    }
}

impl Scoring {
    fn new(
        alternatives: Alternatives,
        started: Instant,
        context: &str,
        years: bool,
    ) -> Option<Self> {
        let mut proposals = alternatives.windows;
        let base = proposals.first()?.render(0);
        proposals.reverse();
        // Searched windows follow the text as the windows before them settled it.
        if proposals.iter().all(|proposal| proposal.search.is_some()) {
            proposals.sort_by_key(|proposal| std::cmp::Reverse(proposal.before.len()));
        }
        Some(Self {
            started,
            years,
            keep_digit_width: alternatives.keep_digit_width,
            context: context.to_owned(),
            work: None,
            queue: proposals,
            submitted: false,
            base,
            edits: Vec::new(),
            evaluated: false,
        })
    }

    fn deadline(&self) -> Instant {
        let ms = if self.years || !self.edits.is_empty() {
            SCAN_APPLY_MS
        } else {
            limits::RESULT_TTL_MS
        };
        self.started + Duration::from_millis(ms)
    }

    fn cancel(&self, llm: &dyn Rerank) {
        if let Some((ticket, _)) = self.work {
            llm.cancel(ticket);
        }
    }

    // Each window keeps the displayed text around it. Only accepted changes
    // are combined, and only the frontend can request the resulting preview.
    fn advance(&mut self, llm: &(dyn Rerank + Sync), cancelled: impl Fn() -> bool) -> Scan {
        loop {
            if cancelled() || Instant::now() >= self.deadline() {
                self.cancel(llm);
                break;
            }
            let (ticket, proposal) = match self.work.take() {
                Some(work) => work,
                None => {
                    let Some(mut proposal) = self.queue.pop() else {
                        break;
                    };
                    proposal.follow(&self.context, &self.base, &self.edits);
                    if (self.submitted
                        && self.started.elapsed() > Duration::from_millis(SCAN_START_MS))
                        || cancelled()
                        || Instant::now() >= self.deadline()
                        || llm.setup_required()
                        || llm.paused()
                    {
                        break;
                    }
                    // Where the worker searches the window itself, the texts
                    // listed in the job are not scored.
                    let searched = proposal
                        .search
                        .as_ref()
                        .and_then(|search| llm.submit_search(search.lattice.clone()));
                    let ticket = if searched.is_some() {
                        searched
                    } else if proposal.job.context.is_empty() {
                        if proposal.job.prefix.is_empty() {
                            let Some(verb) = proposal.into_ending() else {
                                break;
                            };
                            proposal = verb;
                        }
                        llm.submit(proposal.job.clone())
                    } else {
                        llm.submit_sentence(proposal.job.clone())
                    };
                    let Some(ticket) = ticket else {
                        break;
                    };
                    self.submitted = true;
                    if cancelled() {
                        llm.cancel(ticket);
                        break;
                    }
                    (ticket, proposal)
                }
            };
            match llm.take(ticket) {
                Poll::Pending => {
                    self.work = Some((ticket, proposal));
                    return Scan::Waiting;
                }
                Poll::Gone => break,
                Poll::Found(paths) => {
                    let winner = proposal.found(&paths);
                    let Some(chosen) = paths.get(winner) else {
                        continue;
                    };
                    self.evaluated = true;
                    let start = proposal.before.len();
                    let end = self.base.len() - proposal.after.len();
                    if winner != 0 {
                        self.edits.retain(|edit| edit.0 != start);
                        self.edits.push((start, end, chosen.text.clone()));
                    }
                    // The search settled the words of this window; its numbers follow.
                    if let Some(next) = proposal.found_notation(chosen, &self.context) {
                        self.queue.push(next);
                    }
                }
                Poll::Ready(scores) => {
                    let Some(winner) = proposal.winner(&scores, &self.context) else {
                        continue;
                    };
                    self.evaluated = true;
                    let start = proposal.before.len();
                    let end = self.base.len() - proposal.after.len();
                    if winner != 0 {
                        // The numeral choice replaces the spelling chosen for its window.
                        self.edits.retain(|edit| edit.0 != start);
                        let value =
                            format!("{}{}", proposal.job.prefix, proposal.job.candidates[winner]);
                        self.edits.push((start, end, value));
                    }
                    // Settle the words of this window first, then its numbers.
                    let next = proposal
                        .next_round(winner)
                        .or_else(|| proposal.numeral_choice(winner, &self.context));
                    if let Some(next) = next {
                        self.queue.push(next);
                    }
                }
            }
        }
        if !self.evaluated {
            return Scan::Finished(None, refine::unscored(Some(llm)));
        }
        let mut text = compose(&self.base, &self.edits);
        if !self.keep_digit_width
            && let Some(digits) = contextual_digits(&text, &self.context)
        {
            text = digits;
        }
        Scan::Finished(Some(text), RefinementOutcome::Evaluated)
    }
}

#[cfg(test)]
mod tests {
    use super::preserves_name_spelling;

    #[test]
    fn keep_a_whole_word_when_correcting_its_neighbour() {
        use super::{Path, Searched, Spellings};
        let search = Searched {
            lattice: Spellings {
                context: String::new(),
                reading: "カイカゴロ".into(),
                segments: vec![
                    vec!["開化".into(), "開花".into()],
                    vec!["頃".into(), "ごろ".into()],
                ],
                spans: vec![],
            },
            spans: vec![],
        };
        let path = |steps: [u16; 2], score| Path {
            score,
            text: String::new(),
            steps: steps.to_vec(),
        };
        let shown = path([0, 0], -24.0);
        let correction = path([1, 0], -6.0);
        let both = path([1, 1], -4.0);
        let costs = search.costs(&shown, std::slice::from_ref(&correction), 1.5, 3.0);
        assert_eq!(search.adjusted_score(&correction, costs), Some(-6.75));
        let paths = [correction, both];
        let costs = search.costs(&shown, &paths, 1.5, 3.0);
        assert_eq!(search.adjusted_score(&paths[0], costs), Some(-7.5));
        assert_eq!(search.adjusted_score(&paths[1], costs), Some(-13.0));
    }

    #[test]
    fn protect_a_neighbour_only_if_a_low_ranked_reading_can_win() {
        use super::{Path, Searched, Spellings};
        let search = Searched {
            lattice: Spellings {
                context: "近くの".into(),
                reading: "モリノナカ".into(),
                segments: vec![
                    vec!["森".into(), "守".into(), "盛".into(), "モリ".into()],
                    vec!["の中".into(), "の仲".into()],
                ],
                spans: vec![],
            },
            spans: vec![],
        };
        let path = |steps: [u16; 2], score| Path {
            score,
            steps: steps.to_vec(),
            text: String::new(),
        };
        let shown = path([0, 0], -24.0);
        let next = path([0, 1], -18.5);
        for steps in [[3, 0], [2, 1], [4, 1]] {
            let costs = search.costs(&shown, &[path(steps, -10.0)], 1.5, 3.0);
            assert!(!costs.unstable_word);
        }
        let both = path([3, 1], -8.0);
        let costs = search.costs(&shown, std::slice::from_ref(&both), 1.5, 3.0);
        assert!(costs.unstable_word);
        assert_eq!(search.adjusted_score(&next, costs), Some(-21.5));
        assert_eq!(search.adjusted_score(&both, costs), Some(-26.0));
    }

    #[test]
    fn a_single_segment_needs_support_to_change_the_middle_or_a_compound() {
        use super::{Path, Searched, Spellings};
        let score = |context: &str, words: &[&str], place| {
            let search = Searched {
                lattice: Spellings {
                    context: context.into(),
                    reading: String::new(),
                    segments: vec![words.iter().map(|s| s.to_string()).collect()],
                    spans: vec![],
                },
                spans: vec![],
            };
            let path = |step, score| Path {
                score,
                steps: vec![step],
                text: String::new(),
            };
            let alt = path(place, -1.0);
            let costs = search.costs(&path(0, -10.0), std::slice::from_ref(&alt), 1.5, 3.0);
            search.adjusted_score(&alt, costs)
        };
        assert_eq!(score("家に", &["持ちかえる", "持ち帰る"], 1), Some(-16.0));
        let words = &["機関を", "期間を", "器官を"];
        assert_eq!(score("", words, 1), Some(-2.5));
        assert_eq!(score("この", words, 2), Some(-8.5));
        assert_eq!(score("呼吸の", words, 2), Some(-2.5));
    }

    #[test]
    fn without_context_a_following_verb_still_disambiguates_the_noun() {
        use super::{Path, Searched, Spellings};
        let score = |context: &str, shown: &str, other: &str, next: &str| {
            let search = Searched {
                lattice: Spellings {
                    context: context.into(),
                    reading: String::new(),
                    segments: vec![vec![shown.into(), other.into()], vec![next.into()]],
                    spans: vec![],
                },
                spans: vec![],
            };
            let path = |step, score| Path {
                score,
                steps: vec![step, 0],
                text: String::new(),
            };
            let alt = path(1, -1.0);
            let costs = search.costs(&path(0, -6.0), std::slice::from_ref(&alt), 1.5, 3.0);
            search.adjusted_score(&alt, costs)
        };
        assert_eq!(score("", "公園の", "講演の", "予定"), Some(-4.0));
        assert_eq!(score("", "公園を", "講演を", "聞く"), Some(-2.5));
        assert_eq!(score("次の", "公園の", "講演の", "予定"), Some(-2.5));
        assert_eq!(score("", "かいて", "書いて", "ある"), Some(-2.5));
        assert_eq!(score("", "えがいて", "描いて", "ある"), Some(-4.0));
        assert_eq!(score("絵を", "えがいて", "描いて", "ある"), Some(-1.0));
    }

    #[test]
    fn a_possible_name_pays_the_full_cost_in_either_direction() {
        use super::{Path, Searched, Spellings};
        let mut search = Searched {
            lattice: Spellings {
                context: "午後は".into(),
                reading: "ユキトアソブ".into(),
                segments: vec![vec!["ユキと".into(), "雪と".into()], vec!["遊ぶ".into()]],
                spans: vec![],
            },
            spans: vec![],
        };
        let path = |step, score| Path {
            score,
            text: String::new(),
            steps: vec![step, 0],
        };
        let alternative = [path(1, -5.0)];
        let costs = search.costs(&path(0, -9.0), &alternative, 1.5, 3.0);
        assert_eq!(search.adjusted_score(&alternative[0], costs), Some(-6.5));
        search.lattice.segments[0].swap(0, 1);
        assert_eq!(search.adjusted_score(&alternative[0], costs), Some(-6.5));
    }

    #[test]
    fn only_a_clear_single_stem_edit_in_a_phrase_can_skip_the_change_cost() {
        use super::{Path, Searched, Spellings};

        let mut search = Searched {
            lattice: Spellings {
                context: String::new(),
                reading: "ソトデカク".into(),
                segments: vec![
                    vec!["外で".into(), "そとで".into()],
                    vec!["かく".into(), "書く".into(), "描く".into(), "欠く".into()],
                ],
                spans: vec![],
            },
            spans: vec![],
        };
        let path = |steps: &[u16], score| Path {
            score,
            text: String::new(),
            steps: steps.to_vec(),
        };
        let shown = path(&[0, 0], -8.0);
        let score = |search: &Searched, steps: &[u16], rival| {
            let paths = [path(steps, -4.5), path(&[1, 0], rival)];
            let costs = search.costs(&shown, &paths, 1.5, 3.0);
            search.adjusted_score(&paths[0], costs)
        };
        assert_eq!(score(&search, &[0, 1], -9.0), Some(-6.0));
        search.lattice.context = "今日は".into();
        assert_eq!(score(&search, &[0, 1], -9.0), Some(-4.5));
        assert_eq!(score(&search, &[0, 2], -9.0), Some(-4.5));
        assert_eq!(score(&search, &[0, 3], -9.0), Some(-6.0));
        assert_eq!(score(&search, &[0, 1], -7.0), Some(-6.0));
        assert_eq!(score(&search, &[1, 1], -9.0), Some(-13.5));
        search.lattice.segments[1].swap(0, 1);
        assert_eq!(score(&search, &[0, 1], -9.0), Some(-4.5));
        assert_eq!(score(&search, &[0, 2], -9.0), Some(-6.0));
        search.lattice.context.clear();
        assert_eq!(score(&search, &[0, 1], -9.0), Some(-6.0));
    }

    #[test]
    fn a_lower_dictionary_choice_needs_one_extra_change_cost_in_a_word() {
        use super::{Path, Searched, Spellings};

        let search = Searched {
            lattice: Spellings {
                context: String::new(),
                reading: "キカン".into(),
                segments: vec![vec![
                    "期間".into(),
                    "機関".into(),
                    "帰還".into(),
                    "器官".into(),
                ]],
                spans: vec![],
            },
            spans: vec![],
        };
        let word = |place, score| Path {
            score,
            text: String::new(),
            steps: vec![place],
        };
        let shown = word(0, -10.0);
        let paths = [word(2, -5.0), word(3, -5.0)];
        let costs = search.costs(&shown, &paths, 1.5, 3.0);
        assert_eq!(search.adjusted_score(&paths[0], costs), Some(-6.5));
        assert_eq!(search.adjusted_score(&paths[1], costs), Some(-8.0));
        assert_eq!(search.adjusted_score(&word(4, -5.0), costs), None);
    }

    #[test]
    fn a_reading_after_a_joined_span_needs_a_stronger_lead_than_a_new_stem() {
        use super::{Path, SPAN_STEP, Searched, Span, Spellings};
        let search = Searched {
            lattice: Spellings {
                context: String::new(),
                reading: "ニワデトル".into(),
                segments: vec![
                    vec!["二".into()],
                    vec!["羽で".into()],
                    vec!["取る".into(), "とる".into(), "撮る".into()],
                ],
                spans: vec![Span {
                    first: 0,
                    end: 2,
                    text: "庭で".into(),
                }],
            },
            spans: vec![(0.5, None)],
        };
        let path = |text: &str, steps: &[u16], score| Path {
            score,
            text: text.into(),
            steps: steps.to_vec(),
        };
        let mut paths = vec![
            path("二羽で取る", &[0, 0, 0], -12.0),
            path("二羽でとる", &[0, 0, 1], -4.0),
        ];
        let costs = |paths: &[Path]| search.costs(&paths[0], &paths[1..], 1.5, 3.0);
        assert_eq!(costs(&paths).stem, 0.0);
        paths.push(path("庭でとる", &[SPAN_STEP, 1], -11.0));
        assert_eq!(costs(&paths).stem, 0.0);
        paths[2].score = -1.0;
        let cost = costs(&paths);
        assert_eq!(cost.stem, 6.0);
        // Both paths keep their relative preference for 庭 over 二羽.
        assert_eq!(search.adjusted_score(&paths[1], cost), Some(-11.5));
        assert_eq!(search.adjusted_score(&paths[2], cost), Some(-10.5));
        let score = |steps: &[u16]| search.adjusted_score(&path("", steps, -1.0), cost);
        assert_eq!(score(&[SPAN_STEP, 0]), Some(-3.0));
        assert_eq!(score(&[SPAN_STEP, 2]), Some(-4.5));
        assert_eq!(score(&[SPAN_STEP]), None);
        assert_eq!(score(&[SPAN_STEP, 3]), None);
        assert_eq!(score(&[0, SPAN_STEP, 1]), None);
    }

    #[test]
    fn a_searched_text_may_differ_in_dots_and_heeds_the_katakana_beside_kanji() {
        use super::searched_spelling_is_kept as kept;
        // The single-respelling safeguards refuse both of these.
        assert!(!preserves_name_spelling(
            "ジョンスミスの歌",
            "ジョン・スミスの歌",
            0
        ));
        assert!(!preserves_name_spelling(
            "一旦保管した",
            "いったん保管した",
            0
        ));
        assert!(kept("ジョンスミスの歌", "ジョン・スミスの歌", 0));
        assert!(kept("一旦保管した", "いったん保管した", 0));
        // Kanji beside that much katakana are kept where the weights ask for it,
        // but a dot is still written.
        assert!(!kept("ジョンスミスの歌", "ジョンスミスの唄", 6));
        assert!(kept("ジョンスミスの歌", "ジョンスミスの唄", 7));
        assert!(kept("ジョンスミスの歌", "ジョン・スミスの歌", 6));
    }

    #[test]
    fn a_long_clause_is_scored_in_consecutive_windows() {
        use super::{FocusCandidate, Job, MAX_WINDOWS, Segment, scored_windows};
        let policy = &super::TEST_POLICY;
        let option = |value: &str| FocusCandidate {
            reading: String::new(),
            annotation: String::new(),
            value: value.into(),
            transliteration: false,
            history_deletable: false,
        };
        // Ten segments of four characters: eight fit one window.
        let parts: Vec<_> = (0..10)
            .map(|i| Segment {
                reading: "かきくけ".into(),
                value: format!("書き区{i}"),
                ..Default::default()
            })
            .collect();
        let lists: Vec<_> = parts
            .iter()
            .enumerate()
            .map(|(i, p)| vec![option(&p.value), option(&format!("柿苦{i}"))])
            .collect();
        let job = Job {
            context: "前の文。".into(),
            reading: "カキクケ".repeat(10),
            prefix: String::new(),
            suffix: String::new(),
            candidates: vec![],
        };
        let whole: String = parts.iter().map(|p| p.value.as_str()).collect();
        let found = scored_windows(&parts, &lists, &job, MAX_WINDOWS, policy, |_, _| Vec::new());
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|item| item.render(0) == whole));
        // The last eight segments come first, with the first two as their context.
        assert_eq!(found[0].before, "書き区0書き区1");
        assert_eq!(found[0].after, "");
        assert_eq!(found[0].job.context, "前の文。書き区0書き区1");
        assert_eq!(found[0].job.reading, "カキクケ".repeat(8));
        assert_eq!(found[1].before, "");
        assert_eq!(found[1].after, whole["書き区0書き区1".len()..]);
        assert_eq!(found[1].job.context, "前の文。");
        assert_eq!(found[1].job.reading, "カキクケ".repeat(2));
        assert!(found[1].job.candidates.contains(&"柿苦0書き区1".to_owned()));
        // Without preceding text the first segment is context only.
        let alone = Job {
            context: String::new(),
            ..job.clone()
        };
        let found = scored_windows(&parts, &lists, &alone, MAX_WINDOWS, policy, |_, _| {
            Vec::new()
        });
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].before, "書き区0");
        assert_eq!(found[1].job.context, "書き区0");
        assert_eq!(found[1].job.candidates[0], "書き区1");
        assert_eq!(
            scored_windows(&parts, &lists, &job, 1, policy, |_, _| Vec::new()).len(),
            1
        );
    }

    #[test]
    fn accepted_windows_are_combined_and_weak_leads_keep_the_display() {
        use super::{Job, Proposal, compose};
        let base = "人気は、二年とする。";
        let edits = [
            (
                "人気は、".len(),
                "人気は、二年とする".len(),
                "2年とする".to_owned(),
            ),
            (0, "人気は".len(), "任期は".to_owned()),
        ];
        assert_eq!(compose(base, &edits), "任期は、2年とする。");
        assert_eq!(compose(base, &[]), base);
        let proposal = Proposal {
            job: Job {
                context: "委員の".into(),
                reading: "ニンキハ".into(),
                prefix: String::new(),
                suffix: String::new(),
                candidates: vec!["人気は".into(), "任期は".into(), "人気派".into()],
            },
            before: String::new(),
            after: "、二年とする。".into(),
            penalties: vec![0.0, 0.75, 1.5],
            margin: 5.0,
            original_count: 3,
            numerals: false,
            changes: vec![None; 3],
            numbers: Vec::new(),
            references: Vec::new(),
            undecided: Vec::new(),
            lattice: None,
            round: 1,
            policy: super::TEST_POLICY,
            search: None,
        };
        let winner = |scores: &[Option<f32>]| proposal.winner(scores, "委員の");
        // A lead of five over the display and 3.75 over the runner-up, after penalties.
        assert_eq!(winner(&[Some(-20.0), Some(-14.0), Some(-30.0)]), Some(1));
        assert_eq!(winner(&[Some(-20.0), Some(-14.5), Some(-30.0)]), Some(0));
        assert_eq!(winner(&[Some(-20.0), Some(-14.0), Some(-16.0)]), Some(0));
        assert_eq!(winner(&[Some(-20.0), None, Some(-30.0)]), None);
        assert_eq!(winner(&[Some(-20.0), Some(-14.0)]), None);
    }

    #[test]
    fn decimal_width_follows_unambiguous_committed_digits() {
        use super::contextual_digits;
        let surface = "第１２回の３日目、二人でＡ組へ";
        assert_eq!(
            contextual_digits(surface, "前回は9日間。").as_deref(),
            Some("第12回の3日目、二人でＡ組へ")
        );
        for context in ["", "第九回。", "第９回。", "9月１０日。"] {
            assert_eq!(contextual_digits(surface, context), None);
        }
        assert_eq!(contextual_digits("三人で12回", "9月に"), None);
        // A year in digits is evidence from the conversion itself.
        assert_eq!(
            contextual_digits("1993年３月場所に", "").as_deref(),
            Some("1993年3月場所に")
        );
        assert_eq!(contextual_digits("1993年３月場所に", "第９回。"), None);
    }

    #[test]
    fn numbers_are_compared_after_the_words_and_follow_committed_digits() {
        use super::{Job, Proposal};
        let policy = super::TEST_POLICY;
        let words = Proposal {
            job: Job {
                context: "2010年には".into(),
                reading: "ニイダッタ".into(),
                prefix: String::new(),
                suffix: String::new(),
                candidates: vec!["二位だった".into(), "二医だった".into()],
            },
            before: "同じく".into(),
            after: "場合には".into(),
            penalties: vec![0.0, 0.75],
            margin: 5.0,
            original_count: 2,
            numerals: false,
            changes: vec![None; 2],
            numbers: Vec::new(),
            references: Vec::new(),
            undecided: Vec::new(),
            lattice: None,
            round: 1,
            policy,
            search: None,
        };
        let choice = words.numeral_choice(0, "2010年には").unwrap();
        assert!(choice.numerals);
        assert_eq!(choice.job.candidates, ["二位だった", "2位だった"]);
        assert_eq!(
            (choice.before.as_str(), choice.after.as_str()),
            ("同じく", "場合には")
        );
        // Committed digits settle a tie; the kanji numeral stays when it scores higher.
        assert_eq!(choice.margin, policy.digits_seen);
        assert_eq!(choice.winner(&[Some(-8.0), Some(-8.0)], ""), Some(1));
        assert_eq!(choice.winner(&[Some(-8.0), Some(-8.5)], ""), Some(0));
        // Without them the digits need a clear lead.
        let plain = words.numeral_choice(0, "前の文。").unwrap();
        assert_eq!(plain.margin, policy.digits);
        assert_eq!(
            plain.winner(&[Some(-8.0), Some(-8.0 + policy.digits - 0.5)], ""),
            Some(0)
        );
        assert_eq!(
            plain.winner(&[Some(-8.0), Some(-8.0 + policy.digits)], ""),
            Some(1)
        );
        // A word without a number, and a choice that is already about numbers.
        assert!(words.numeral_choice(1, "2010年には").is_none());
        assert!(choice.numeral_choice(1, "2010年には").is_none());
    }

    #[test]
    fn an_accepted_correction_is_followed_by_one_more_look_at_its_window() {
        use super::{FocusCandidate, Job, MAX_WINDOWS, Preview, Segment, scored_windows};
        // A model whose registration allows a second accepted spelling per window.
        let policy = &Preview {
            rounds: 2,
            ..super::TEST_POLICY
        };
        let option = |value: &str| FocusCandidate {
            reading: String::new(),
            annotation: String::new(),
            value: value.into(),
            transliteration: false,
            history_deletable: false,
        };
        let parts: Vec<_> = [
            ("しんこうと", "進行と"),
            ("しぜん", "自然"),
            ("かんの", "感の"),
        ]
        .iter()
        .map(|(reading, value)| Segment {
            reading: (*reading).into(),
            value: (*value).into(),
            ..Default::default()
        })
        .collect();
        let lists = [
            vec![option("進行と"), option("信仰と"), option("侵攻と")],
            vec![option("自然")],
            vec![option("感の"), option("観の"), option("間の")],
        ];
        let job = Job {
            context: "古代の".into(),
            reading: "シンコウトシゼンカンノ".into(),
            prefix: String::new(),
            suffix: String::new(),
            candidates: vec![],
        };
        let found = scored_windows(&parts, &lists, &job, MAX_WINDOWS, policy, |_, _| Vec::new());
        let first = &found[0];
        let accepted = "信仰と自然感の".to_owned();
        let index = first
            .job
            .candidates
            .iter()
            .position(|c| *c == accepted)
            .unwrap();
        // The accepted spelling becomes the display that the next candidates change.
        let second = first.next_round(index).unwrap();
        assert_eq!((first.round, second.round), (1, 2));
        assert_eq!(second.job.candidates[0], accepted);
        assert!(second.job.candidates.contains(&"信仰と自然観の".to_owned()));
        assert_eq!(second.job.context, first.job.context);
        assert_eq!(second.job.reading, first.job.reading);
        assert_eq!(second.render(0), accepted);
        // No further look after two accepted spellings, or when nothing changed.
        assert!(second.next_round(1).is_none());
        assert!(first.next_round(0).is_none());
    }

    #[test]
    fn a_spoken_number_is_one_alternative_in_two_notations() {
        use super::{FocusCandidate, Job, MAX_WINDOWS, Preview, Segment, scored_windows};
        let policy = &super::TEST_POLICY;
        let option = |value: &str| FocusCandidate {
            reading: String::new(),
            annotation: String::new(),
            value: value.into(),
            transliteration: false,
            history_deletable: false,
        };
        let segments = |words: &[(&str, &str)]| -> Vec<Segment> {
            words
                .iter()
                .map(|(reading, value)| Segment {
                    reading: (*reading).into(),
                    value: (*value).into(),
                    ..Default::default()
                })
                .collect()
        };
        let parts = segments(&[
            ("せんしゅは", "選手は"),
            ("はち", "八"),
            ("いち", "市"),
            ("しあい", "試合"),
        ]);
        let lists = [
            vec![option("選手は")],
            vec![option("八"), option("鉢")],
            vec![option("市"), option("一"), option("位置")],
            vec![option("試合"), option("仕合")],
        ];
        let job = Job {
            context: "昨季の".into(),
            reading: "センシュハハチイチシアイ".into(),
            prefix: String::new(),
            suffix: String::new(),
            candidates: vec![],
        };
        let windows = |policy: &Preview| {
            scored_windows(&parts, &lists, &job, MAX_WINDOWS, policy, |_, _| Vec::new())
        };
        let found = windows(policy);
        let first = &found[0];
        // After the displayed text come the number's kanji numerals and its digits.
        assert_eq!(
            first.job.candidates[..3],
            ["選手は八市試合", "選手は八一試合", "選手は81試合"]
        );
        assert!(first.original_count > 2);
        let scores = |kanji: f32, digits: f32| {
            let mut scores = vec![Some(-60.0); first.job.candidates.len()];
            scores[..3].copy_from_slice(&[Some(-40.0), Some(kanji), Some(digits)]);
            scores
        };
        // Close scores of the two notations do not hold the number back. The
        // digits stand for it with their lead over the kanji numerals.
        let led = scores(-10.0 - policy.digits, -10.0);
        assert_eq!(first.winner(&scores(-12.0, -10.0), ""), Some(1));
        assert_eq!(first.winner(&led, ""), Some(2));
        // Committed digits settle a tie.
        assert_eq!(
            first.winner(&scores(-10.0, -10.0), "昨季は30試合。"),
            Some(2)
        );
        // The better notation still needs the lead over the displayed words.
        assert_eq!(first.winner(&scores(-37.0, -36.0), ""), Some(0));
        // Two kanji become digits here, which would keep the display of a name.
        assert!(!preserves_name_spelling(
            &first.render(0),
            &first.render(2),
            policy.katakana
        ));

        // Weights that look at a window again settle its words around the
        // kanji numerals, although the digits lead.
        let again = Preview {
            rounds: 2,
            ..*policy
        };
        let found = windows(&again);
        let first = &found[0];
        assert_eq!(first.winner(&led, ""), Some(1));
        let second = first.next_round(1).unwrap();
        assert_eq!(second.job.candidates[0], "選手は八一試合");
        let lattice = second.lattice.as_ref().unwrap();
        let cut: Vec<_> = lattice
            .parts
            .iter()
            .map(|s| (s.reading.as_str(), s.value.as_str()))
            .collect();
        // The number is one segment with one spelling from here on.
        assert_eq!(
            cut,
            [
                ("せんしゅは", "選手は"),
                ("はちいち", "八一"),
                ("しあい", "試合")
            ]
        );
        assert!(second.numbers.is_empty());
        assert!(second.job.candidates.contains(&"選手は八一仕合".to_owned()));
        assert!(second.job.candidates.iter().all(|c| !c.contains("81")));
        // With the words settled, its notation is compared like that of every
        // number, although no counter follows it.
        assert_eq!(second.undecided, ["八一"]);
        let notation = second.numeral_choice(0, "").unwrap();
        assert_eq!(notation.job.candidates, ["選手は八一試合", "選手は81試合"]);

        // Weights that keep kanji beside a long katakana name keep these too.
        let parts = segments(&[
            ("ぶるーさんだーすの", "ブルーサンダースの"),
            ("はち", "八"),
            ("いち", "市"),
            ("しあい", "試合"),
        ]);
        let lists: Vec<_> = parts.iter().map(|p| vec![option(&p.value)]).collect();
        let job = Job {
            reading: "ブルーサンダースノハチイチシアイ".into(),
            ..job
        };
        let offered = |policy: &Preview| {
            let found =
                scored_windows(&parts, &lists, &job, MAX_WINDOWS, policy, |_, _| Vec::new());
            found.first().map_or(0, |item| item.numbers.len())
        };
        assert_eq!(offered(policy), 0);
        assert_eq!(
            offered(&Preview {
                katakana: 0,
                beam: 0,
                change: 0.0,
                dot: -1.0,
                ..*policy
            }),
            1
        );
    }

    #[test]
    fn the_digits_of_a_number_are_compared_with_the_display_in_digits() {
        use super::{FocusCandidate, Job, MAX_WINDOWS, Segment, scored_windows};
        let policy = &super::TEST_POLICY;
        let option = |value: &str| FocusCandidate {
            reading: String::new(),
            annotation: String::new(),
            value: value.into(),
            transliteration: false,
            history_deletable: false,
        };
        // 四級, the fourth grade, reads like forty-nine.
        let parts: Vec<_> = [
            ("よん", "四"),
            ("きゅうから", "級から"),
            ("しょだんまで", "初段まで"),
        ]
        .iter()
        .map(|(reading, value)| Segment {
            reading: (*reading).into(),
            value: (*value).into(),
            ..Default::default()
        })
        .collect();
        let job = Job {
            context: "検定は".into(),
            reading: "ヨンキュウカラショダンマデ".into(),
            prefix: String::new(),
            suffix: String::new(),
            candidates: vec![],
        };
        // `digit` adds the converter's own candidate that writes 四 as 4.
        let windows = |digit: bool| {
            let mut grade = vec![option("四")];
            grade.extend(digit.then(|| option("4")));
            let lists = [
                grade,
                vec![option("級から"), option("球から")],
                vec![option("初段まで")],
            ];
            scored_windows(&parts, &lists, &job, MAX_WINDOWS, policy, |_, _| Vec::new())
        };
        let found = windows(true);
        let first = &found[0];
        let index = |text: &str| first.job.candidates.iter().position(|c| c == text).unwrap();
        let (kanji, digits) = (index("四九から初段まで"), index("49から初段まで"));
        let shown = index("4級から初段まで");
        assert_eq!(
            first.numbers[0].shown_digits.as_deref(),
            Some("4級から初段まで")
        );
        let scores = |number: f32, display: f32| {
            let mut scores = vec![Some(-60.0); first.job.candidates.len()];
            scores[0] = Some(-30.0);
            scores[kanji] = Some(-50.0);
            scores[digits] = Some(number);
            scores[shown] = Some(display);
            scores
        };
        // 49 leads 四級 by far, only because it has digits. It does not lead
        // 4級, the converter's own candidate, which is accepted as it was
        // without the number.
        assert!(first.references.is_empty());
        assert_eq!(first.winner(&scores(-10.0, -11.0), ""), Some(shown));
        // With the lead over 4級 as well, the number is read.
        assert_eq!(
            first.winner(&scores(-10.0, -10.0 - policy.sentence), ""),
            Some(digits)
        );

        // Where the converter does not offer 4級, it is scored all the same,
        // only to compare the digits with. It is never chosen itself.
        let found = windows(false);
        let first = &found[0];
        let index = |text: &str| first.job.candidates.iter().position(|c| c == text).unwrap();
        let (kanji, digits) = (index("四九から初段まで"), index("49から初段まで"));
        let shown = index("4級から初段まで");
        assert_eq!(first.references, [shown]);
        assert!(shown < first.original_count);
        let scores = |kanji_score: f32, display: f32| {
            let mut scores = vec![Some(-60.0); first.job.candidates.len()];
            scores[0] = Some(-30.0);
            scores[kanji] = Some(kanji_score);
            scores[digits] = Some(-10.0);
            scores[shown] = Some(display);
            scores
        };
        assert_eq!(first.winner(&scores(-50.0, -11.0), ""), Some(0));
        assert_eq!(
            first.winner(&scores(-50.0, -10.0 - policy.sentence), ""),
            Some(digits)
        );
        // The kanji numerals are compared with the kanji display.
        assert_eq!(first.winner(&scores(-20.0, -11.0), ""), Some(kanji));
    }

    #[test]
    fn a_comparison_spelling_leaves_the_first_alternatives_their_places() {
        use super::{FocusCandidate, Job, Segment, contextual_proposal, spoken};
        let policy = &super::TEST_POLICY;
        let option = |value: &str| FocusCandidate {
            reading: String::new(),
            annotation: String::new(),
            value: value.into(),
            transliteration: false,
            history_deletable: false,
        };
        // Seven segments, each with one alternative. `more` adds a second
        // alternative of the first segment.
        let words = [
            ("よん", "四", "読ん"),
            ("きゅうから", "級から", "球から"),
            ("しょだんまで", "初段まで", "書壇まで"),
            ("ぜんぶ", "全部", "ぜんぶ"),
            ("おなじ", "同じ", "おなじ"),
            ("きじゅんで", "基準で", "規準で"),
            ("はかる", "測る", "計る"),
        ];
        let window = |count: usize, more: bool, after: &str| {
            let parts: Vec<_> = words[..count]
                .iter()
                .map(|(reading, value, _)| Segment {
                    reading: (*reading).into(),
                    value: (*value).into(),
                    ..Default::default()
                })
                .collect();
            let mut lists: Vec<_> = words[..count]
                .iter()
                .map(|(_, value, other)| vec![option(value), option(other)])
                .collect();
            lists[0].extend(more.then(|| option("詠ん")));
            let job = Job {
                context: "検定は".into(),
                reading: "ヨンキュウカラショダンマデゼンブオナジキジュンデハカル".into(),
                prefix: String::new(),
                suffix: String::new(),
                candidates: vec![],
            };
            let numbers = spoken::numbers(&parts, &lists);
            contextual_proposal(&parts, &lists, job, policy, &numbers, "", after)
        };
        let places = |item: &super::Proposal| {
            let index = |text: &str| item.job.candidates.iter().position(|c| c == text);
            let tail = &item.job.candidates[0]["四級から".len()..];
            (
                index(&format!("四九から{tail}")),
                index(&format!("49から{tail}")),
                index(&format!("4級から{tail}")),
            )
        };

        // With room among the nine, 4級から… is scored behind the alternatives.
        let item = window(5, false, "");
        assert_eq!(places(&item), (Some(1), Some(2), Some(8)));
        assert_eq!(item.references, [8]);
        // It takes the place of a second alternative, not of a first one.
        let item = window(5, true, "");
        assert_eq!(places(&item), (Some(1), Some(2), Some(8)));
        assert_eq!(item.job.candidates[7], "四級から初段まで全部おなじ");
        assert_eq!(item.job.candidates[9], "詠ん級から初段まで全部同じ");

        // The displayed text, the number twice and six first alternatives
        // fill the nine places. The kanji numerals give theirs to 4級から….
        let item = window(7, false, "");
        assert_eq!(places(&item), (Some(9), Some(1), Some(8)));
        assert_eq!(item.references, [8]);
        assert_eq!(item.original_count, 9);
        assert_eq!(item.job.candidates[7], "四級から初段まで全部同じ規準で測る");
        let (kanji, digits, shown) = (9, 1, 8);
        let scores = |kanji_score: Option<f32>, display: f32| {
            let mut scores = vec![Some(-60.0); item.job.candidates.len()];
            scores[0] = Some(-30.0);
            scores[kanji] = kanji_score;
            scores[digits] = Some(-10.0);
            scores[shown] = Some(display);
            scores
        };
        // The digits are not weighed against the kanji display.
        assert_eq!(item.winner(&scores(None, -11.0), ""), Some(0));
        // With their lead over 4級から…, the number is read. Its notation is
        // still to be compared: the kanji numerals were not scored.
        assert_eq!(item.winner(&scores(None, -40.0), ""), Some(kanji));
        let notation = item.numeral_choice(kanji, "").unwrap();
        assert_eq!(
            notation.job.candidates,
            [
                "四九から初段まで全部同じ基準で測る",
                "49から初段まで全部同じ基準で測る"
            ]
        );
        // Shortlisted kanji numerals are compared at once.
        assert_eq!(item.winner(&scores(Some(-50.0), -40.0), ""), Some(digits));

        // Digits that the safeguards refuse are not worth the place: a
        // transliterated name follows, and the weights keep 四級 beside it.
        let item = window(7, false, "、アレクサンダー・ミラー、");
        assert_eq!(places(&item), (Some(1), Some(2), None));
        assert!(item.references.is_empty());
    }

    #[test]
    fn digits_that_the_safeguards_refuse_leave_the_kanji_numerals_to_speak() {
        use super::{FocusCandidate, Job, MAX_WINDOWS, Segment, scored_windows};
        // Weights that keep kanji as displayed beside eight katakana characters.
        let policy = &super::TEST_POLICY;
        let option = |value: &str| FocusCandidate {
            reading: String::new(),
            annotation: String::new(),
            value: value.into(),
            transliteration: false,
            history_deletable: false,
        };
        let parts: Vec<_> = [("ろく", "ロク"), ("なな", "七"), ("しーずん", "シーズン")]
            .iter()
            .map(|(reading, value)| Segment {
                reading: (*reading).into(),
                value: (*value).into(),
                ..Default::default()
            })
            .collect();
        let lists = [
            vec![option("ロク"), option("六")],
            vec![option("七")],
            vec![option("シーズン")],
        ];
        let job = Job {
            context: "加入2年目の".into(),
            reading: "ロクナナシーズン".into(),
            prefix: String::new(),
            suffix: String::new(),
            candidates: vec![],
        };
        let mut found =
            scored_windows(&parts, &lists, &job, MAX_WINDOWS, policy, |_, _| Vec::new());
        let index = |text: &str| {
            let candidates = &found[0].job.candidates;
            candidates.iter().position(|c| c == text).unwrap()
        };
        let (kanji, digits) = (index("六七シーズン"), index("67シーズン"));
        let mut scores = vec![Some(-90.0); found[0].job.candidates.len()];
        scores[0] = Some(-60.0);
        scores[kanji] = Some(-50.0);
        scores[digits] = Some(-20.0);
        assert_eq!(found[0].winner(&scores, "2015年の"), Some(digits));
        // A transliterated name follows. With that much katakana the 七 of the
        // display is kept, so the digits cannot replace ロク七. The kanji
        // numerals replace only ロク and still stand for the number; the
        // comparison of notations writes 67 afterwards.
        found[0].after = "、アレクサンダー・ミラー、".into();
        assert_eq!(found[0].winner(&scores, "2015年の"), Some(kanji));
    }

    #[test]
    fn the_numbers_of_a_clause_are_scored_whole_and_carried_into_the_next_look() {
        use super::{FocusCandidate, Job, MAX_WINDOWS, Preview, Segment, scored_windows};
        let policy = &Preview {
            rounds: 2,
            ..super::TEST_POLICY
        };
        let option = |value: &str| FocusCandidate {
            reading: String::new(),
            annotation: String::new(),
            value: value.into(),
            transliteration: false,
            history_deletable: false,
        };
        let segments = |words: &[(&str, &str)]| -> Vec<Segment> {
            words
                .iter()
                .map(|(reading, value)| Segment {
                    reading: (*reading).into(),
                    value: (*value).into(),
                    ..Default::default()
                })
                .collect()
        };
        let job = |reading: &str| Job {
            context: "昨季の".into(),
            reading: reading.into(),
            prefix: String::new(),
            suffix: String::new(),
            candidates: vec![],
        };

        // Eleven segments. The last eight would begin at the last word of 三十三.
        let mut words = vec![
            ("まえは", "前は"),
            ("さん", "三"),
            ("じゅう", "重"),
            ("さん", "三"),
        ];
        words.extend([("かきく", "書き区"); 7]);
        let parts = segments(&words);
        let lists: Vec<_> = parts
            .iter()
            .map(|p| vec![option(&p.value), option("柿苦")])
            .collect();
        let reading = format!("マエハサンジュウサン{}", "カキク".repeat(7));
        let found = scored_windows(
            &parts,
            &lists,
            &job(&reading),
            MAX_WINDOWS,
            policy,
            |_, _| Vec::new(),
        );
        // That window ends up one segment shorter, and the next one has the number.
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].before, "前は三重三");
        assert_eq!(found[0].lattice.as_ref().unwrap().parts.len(), 7);
        assert!(found[0].numbers.is_empty());
        assert_eq!(found[1].after, "書き区".repeat(7));
        assert_eq!(
            found[1].job.candidates[..3],
            ["前は三重三", "前は三十三", "前は33"]
        );

        // Two numbers in one window.
        let parts = segments(&[
            ("せんしゅは", "選手は"),
            ("はち", "八"),
            ("いち", "市"),
            ("しあいで", "試合で"),
            ("に", "二"),
            ("ご", "語"),
            ("てん", "点"),
        ]);
        let lists = [
            vec![option("選手は")],
            vec![option("八"), option("鉢")],
            vec![option("市")],
            vec![option("試合で")],
            vec![option("二")],
            vec![option("語"), option("後")],
            vec![option("点")],
        ];
        let found = scored_windows(
            &parts,
            &lists,
            &job("センシュハハチイチシアイデニゴテン"),
            MAX_WINDOWS,
            policy,
            |_, _| Vec::new(),
        );
        let first = &found[0];
        assert_eq!(
            first.job.candidates[..5],
            [
                "選手は八市試合で二語点",
                "選手は八一試合で二語点",
                "選手は81試合で二語点",
                "選手は八市試合で二五点",
                "選手は八市試合で25点"
            ]
        );
        // With the first number accepted, the second is still offered, now
        // one segment earlier.
        let second = first.next_round(1).unwrap();
        assert_eq!(
            second.job.candidates[..3],
            [
                "選手は八一試合で二語点",
                "選手は八一試合で二五点",
                "選手は八一試合で25点"
            ]
        );
        // A segment that was respelled is no longer the display in which a
        // number was read. The other number stays.
        let respelled = "選手は八市試合で二後点".to_owned();
        let index = first
            .job
            .candidates
            .iter()
            .position(|c| *c == respelled)
            .unwrap();
        let second = first.next_round(index).unwrap();
        assert_eq!(second.numbers.len(), 1);
        assert_eq!(
            second.job.candidates[..3],
            [
                "選手は八市試合で二後点",
                "選手は八一試合で二後点",
                "選手は81試合で二後点"
            ]
        );
    }

    #[test]
    fn a_calendar_year_is_one_fixed_segment_among_the_scored_ones() {
        use super::{FocusCandidate, Segment, calendar, with_years};
        let option = |value: &str| FocusCandidate {
            reading: String::new(),
            annotation: String::new(),
            value: value.into(),
            transliteration: false,
            history_deletable: false,
        };
        let parts: Vec<_> = [
            ("せん", "船"),
            ("きゅうひゃく", "九百"),
            ("きゅうじゅう", "九十"),
            ("さんねん", "三年"),
            ("さんがつ", "３月"),
            ("ばしょに", "場所に"),
        ]
        .iter()
        .map(|(reading, value)| Segment {
            reading: (*reading).into(),
            value: (*value).into(),
            ..Default::default()
        })
        .collect();
        let lists: Vec<_> = parts
            .iter()
            .map(|p| vec![option(&p.value), option("別")])
            .collect();
        let spans = calendar::years(&parts, "").unwrap();
        let (segments, choices) = with_years(&parts, &lists, &spans);
        let values: Vec<_> = segments.iter().map(|s| s.value.as_str()).collect();
        assert_eq!(values, ["1993年", "３月", "場所に"]);
        assert_eq!(segments[0].reading, "せんきゅうひゃくきゅうじゅうさんねん");
        assert_eq!(choices[0].len(), 1);
        assert_eq!(choices[1].len(), 2);
    }

    #[test]
    fn ending_keeps_exactly_one_terminal_mark() {
        use super::{Ending, Segment};
        let make = |reading: &str, value: &str| Segment {
            reading: reading.to_owned(),
            value: value.to_owned(),
            ..Default::default()
        };
        let base = make("のりものに", "乗り物に");
        for mark in ["、", "。", "，", "．"] {
            let attached = make(&format!("のります{mark}"), &format!("乗ります{mark}"));
            for parts in [
                vec![base.clone(), attached],
                vec![base.clone(), make("のります", "乗ります"), make(mark, mark)],
            ] {
                let span = Ending::parse(&parts).unwrap();
                assert_eq!(
                    (span.prefix.len(), span.displayed, span.mark),
                    (1, "乗ります", mark)
                );
            }
        }
        assert!(Ending::parse(&[base.clone(), make("のります。", "乗ります．")]).is_none());
        assert!(
            Ending::parse(&[
                base.clone(),
                make("、", "、"),
                make("のります。", "乗ります。")
            ])
            .is_none()
        );
        assert!(Ending::parse(&[base, make("のります", "乗ります"), make("。", "…")]).is_none());
    }

    #[test]
    fn strong_context_scores_preserve_writing_inside_names() {
        for (shown, proposed) in [
            ("アリス・ミラーの作品", "アリスミラーの作品"),
            ("旧西山町に着く", "旧にしやまちょうに着く"),
            ("オレゴン州に移る", "乙州に移る"),
            ("ブルーサンダース東山ブルー", "ブルーサンダース頭ブルー"),
        ] {
            assert!(!preserves_name_spelling(shown, proposed, 8));
        }
        assert!(preserves_name_spelling(
            "検討がつかない",
            "見当がつかない",
            8
        ));
        assert!(preserves_name_spelling(
            "掲載・検討が必要",
            "掲載・見当が必要",
            8
        ));
        assert!(preserves_name_spelling(
            "木の下に経っている",
            "木の下に立っている",
            8
        ));
        // Weights registered without a katakana limit may respell a word beside
        // a long transliterated name. Names themselves stay as displayed.
        let (shown, proposed) = ("ブルーサンダースの講演", "ブルーサンダースの公演");
        assert!(!preserves_name_spelling(shown, proposed, 8));
        assert!(preserves_name_spelling(shown, proposed, 9));
        assert!(preserves_name_spelling(shown, proposed, 0));
        for (shown, proposed) in [
            ("アリス・ミラーの作品", "アリスミラーの作品"),
            ("旧西山町に着く", "旧にしやまちょうに着く"),
            ("オレゴン州に移る", "乙州に移る"),
            ("ブルーサンダース東山ブルー", "ブルーサンダース頭ブルー"),
        ] {
            assert!(!preserves_name_spelling(shown, proposed, 0));
        }
    }
}
