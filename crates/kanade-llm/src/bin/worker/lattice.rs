// SPDX-License-Identifier: MIT
//! Beam search over the spellings of a window's segments.
//!
//! The spellings of a window share most of their characters, and the weights
//! read a text one character at a time. Instead of scoring whole texts that
//! the engine lists, the search writes the window from the left: every
//! character is decoded once for all the texts that begin with it, and only
//! the likeliest beginnings are continued. A text that respells several
//! segments at once costs no more than one that respells a single segment.
use kanade_llm::frame::Fault;
use std::rc::Rc;

/// Log-probabilities of the token that follows a written text.
pub(super) type Next = Rc<[f32]>;

/// One token appended to a copy of the sequence `parent`. `at` counts the
/// tokens that the parent holds after the conditioning.
pub(super) struct Step {
    pub parent: i32,
    pub at: usize,
    pub token: i32,
}

/// A token that a later call will probably append to what a step or an
/// earlier guess wrote. `after` counts the steps and then the guesses.
pub(super) struct Guess {
    pub after: usize,
    pub token: i32,
}

/// What the search needs from the runtime. A sequence is a written text; the
/// runtime shares what sequences have in common.
pub(super) trait Decoder {
    /// Tokens that one call decodes at the cost of fewer. Only a call with
    /// fewer steps is given guesses.
    fn room(&self) -> usize;
    /// Returns, for each step in order, the new sequence and what follows it.
    /// A guess that is decoded along with the steps saves a later call. It
    /// changes no answer.
    fn extend(&mut self, steps: &[Step], guesses: &[Guess]) -> Result<Vec<(i32, Next)>, Fault>;
    /// A second sequence with the same text.
    fn copy(&mut self, sequence: i32) -> Result<i32, Fault>;
    fn release(&mut self, sequence: i32);
}

/// The tokens of a spelling, each with the character that it begins.
pub(super) type Tokens = Vec<(i32, Option<char>)>;

/// A spelling that leads from one segment boundary to a later one.
pub(super) struct Edge {
    pub to: usize,
    /// What a path reports for this spelling.
    pub step: u16,
    pub tokens: Tokens,
}

pub(super) struct Bounds {
    /// Texts continued past each segment boundary.
    pub beam: usize,
    /// Characters decoded at once, besides those of the displayed text.
    pub width: usize,
    /// A beginning this many nats below the best one is dropped.
    pub slack: f64,
    /// Texts returned, the displayed one included.
    pub paths: usize,
    /// Once this many tokens are decoded, only the best beginning and the
    /// displayed text are continued.
    pub tokens: usize,
    pub end: i32,
    /// The token of the middle dot, and the lead in nats that it needs over
    /// the likeliest katakana at its place. A reading has no key for the dot
    /// between the parts of a transliterated name.
    pub dot: Option<(i32, f32)>,
}

pub(super) struct Found {
    /// Log-likelihood of the text and the end token.
    pub neural: f64,
    pub text: String,
    pub steps: Vec<u16>,
}

// A text written up to a segment boundary.
struct Hyp {
    sequence: i32,
    length: usize,
    score: f64,
    next: Next,
    text: String,
    steps: Vec<u16>,
    /// The displayed text. It is continued whatever its score, so that every
    /// other text can be compared with it.
    shown: bool,
    last: Option<char>,
}

// A text written into the spellings that leave one boundary.
struct Item {
    hyp: usize,
    node: usize,
    sequence: i32,
    length: usize,
    score: f64,
    next: Next,
    text: String,
    last: Option<char>,
    /// A dot was just written; a second one does not follow it.
    dotted: bool,
    shown: bool,
}

#[derive(Default)]
struct Node {
    children: Vec<(i32, Option<char>, usize)>,
    /// Spellings that end here.
    ends: Vec<usize>,
    /// On the way of the displayed spelling.
    shown: bool,
}

fn katakana(c: char) -> bool {
    matches!(c, 'ァ'..='ヺ' | 'ー')
}

// The spellings that leave one boundary, merged where they begin alike. The
// first spelling is the displayed one.
fn trie(edges: &[Edge]) -> Vec<Node> {
    let mut nodes = vec![Node {
        shown: true,
        ..Default::default()
    }];
    for (index, edge) in edges.iter().enumerate() {
        let mut at = 0;
        for &(token, character) in &edge.tokens {
            // Different characters can share their first token. This branch
            // also writes the original character into the path.
            let known = nodes[at]
                .children
                .iter()
                .find(|child| child.0 == token && child.1 == character);
            at = match known {
                Some(child) => child.2,
                None => {
                    nodes.push(Node::default());
                    let child = nodes.len() - 1;
                    nodes[at].children.push((token, character, child));
                    child
                }
            };
            nodes[at].shown |= index == 0;
        }
        nodes[at].ends.push(index);
    }
    nodes
}

// A place in the spellings that a text has reached.
#[derive(Clone, Copy)]
struct Place {
    boundary: usize,
    node: usize,
    /// Only the displayed text leads here.
    shown: bool,
}

// The spellings of a window with those that leave each boundary merged.
struct Spellings<'a> {
    graph: &'a [Vec<Edge>],
    tries: Vec<Vec<Node>>,
}

impl Spellings<'_> {
    // The tokens that lead on from a place, also past a segment boundary.
    fn following(&self, place: Place) -> Vec<(i32, Place)> {
        let mut out = Vec::new();
        let mut leave = |boundary: usize, node: usize, shown: bool| {
            let trie = &self.tries[boundary];
            out.extend(trie[node].children.iter().map(|&(token, _, node)| {
                let shown = shown && trie[node].shown;
                (
                    token,
                    Place {
                        boundary,
                        node,
                        shown,
                    },
                )
            }));
        };
        leave(place.boundary, place.node, place.shown);
        for &edge in &self.tries[place.boundary][place.node].ends {
            let to = self.graph[place.boundary][edge].to;
            if to < self.graph.len() {
                leave(to, 0, place.shown && edge == 0);
            }
        }
        out
    }

    // What the search will probably ask for after the steps to `taken`, the
    // surest first. Each place comes with how many nats its text is below the
    // best. The displayed text is always continued. Of the others, those that
    // are likelier so far go on longer, and the engine lists the spellings that
    // it prefers first.
    fn guesses(&self, taken: &[(Place, f64)], most: usize) -> Vec<Guess> {
        // What a guessed token and each spelling listed before it count for, in
        // nats. Larger values save about as many calls and smaller ones fewer.
        const DEEPER: f64 = 4.0;
        const LATER: f64 = 12.0;
        struct Open {
            doubt: f64,
            after: usize,
            token: i32,
            place: Place,
        }
        let mut open: Vec<Open> = Vec::new();
        let mut guesses = Vec::new();
        let reach = |open: &mut Vec<Open>, after: usize, place: Place, doubt: f64| {
            let known = open.len();
            for (rank, (token, place)) in self.following(place).into_iter().enumerate() {
                // Characters that share their first token need it once.
                if open[known..].iter().any(|o| o.token == token) {
                    continue;
                }
                open.push(Open {
                    doubt: if place.shown {
                        0.0
                    } else {
                        doubt + DEEPER + LATER * rank as f64
                    },
                    after,
                    token,
                    place,
                });
            }
        };
        for (after, &(place, below)) in taken.iter().enumerate() {
            reach(&mut open, after, place, below);
        }
        while guesses.len() < most {
            let surest = (0..open.len()).min_by(|a, b| open[*a].doubt.total_cmp(&open[*b].doubt));
            let Some(surest) = surest else { break };
            let next = open.remove(surest);
            let after = taken.len() + guesses.len();
            guesses.push(Guess {
                after: next.after,
                token: next.token,
            });
            reach(&mut open, after, next.place, next.doubt);
        }
        guesses
    }
}

// Texts with the same characters are one text, however they were reached.
// A boundary holds the displayed text and the `keep` likeliest others: no more
// are continued or returned, and each one held costs a sequence.
fn arrive<D: Decoder>(decoder: &mut D, hyps: &mut Vec<Hyp>, new: Hyp, keep: usize) {
    if let Some(old) = hyps.iter_mut().find(|hyp| hyp.text == new.text) {
        if new.shown {
            old.shown = true;
            old.steps = new.steps;
        }
        decoder.release(new.sequence);
        return;
    }
    hyps.push(new);
    let others = hyps.iter().filter(|hyp| !hyp.shown).count();
    let last = hyps
        .iter()
        .enumerate()
        .filter(|(_, hyp)| !hyp.shown)
        .min_by(|a, b| a.1.score.total_cmp(&b.1.score))
        .map(|(index, _)| index);
    if others > keep
        && let Some(index) = last
    {
        decoder.release(hyps.swap_remove(index).sequence);
    }
}

// Write every spelling that leaves one boundary after each text that reached it.
fn expand<D: Decoder>(
    decoder: &mut D,
    hyps: &[Hyp],
    spellings: &Spellings,
    boundary: usize,
    bounds: &Bounds,
    arrivals: &mut [Vec<Hyp>],
    decoded: &mut usize,
) -> Result<(), Fault> {
    struct Want {
        item: usize,
        token: i32,
        character: Option<char>,
        /// `None` writes a dot and stays in place.
        child: Option<usize>,
        score: f64,
        shown: bool,
    }
    let edges = &spellings.graph[boundary];
    let trie = &spellings.tries[boundary];
    let mut frontier: Vec<Item> = hyps
        .iter()
        .enumerate()
        .map(|(index, hyp)| Item {
            hyp: index,
            node: 0,
            sequence: hyp.sequence,
            length: hyp.length,
            score: hyp.score,
            next: hyp.next.clone(),
            text: hyp.text.clone(),
            last: hyp.last,
            dotted: false,
            shown: hyp.shown,
        })
        .collect();
    while !frontier.is_empty() {
        let mut wants = Vec::new();
        for (index, item) in frontier.iter().enumerate() {
            let node = &trie[item.node];
            let value = |token: i32| item.next.get(token as usize).copied();
            for &(token, character, child) in &node.children {
                // A dot stands between katakana: only katakana is written after one.
                if item.dotted && !character.is_some_and(katakana) {
                    continue;
                }
                let Some(value) = value(token) else {
                    return Err(Fault::Internal);
                };
                wants.push(Want {
                    item: index,
                    token,
                    character,
                    child: Some(child),
                    score: item.score + f64::from(value),
                    shown: item.shown && trie[child].shown,
                });
            }
            if let Some((dot, lead)) = bounds.dot
                && !item.dotted
                && item.last.is_some_and(katakana)
                && let Some(dot_value) = value(dot)
            {
                let following = node
                    .children
                    .iter()
                    .filter(|child| child.1.is_some_and(katakana))
                    .filter_map(|child| value(child.0))
                    .fold(f32::NEG_INFINITY, f32::max);
                if following.is_finite() && dot_value - following >= lead {
                    wants.push(Want {
                        item: index,
                        token: dot,
                        character: Some('・'),
                        child: None,
                        score: item.score + f64::from(dot_value),
                        shown: false,
                    });
                }
            }
        }
        let best = wants
            .iter()
            .map(|want| want.score)
            .fold(f64::NEG_INFINITY, f64::max);
        let mut order: Vec<usize> = (0..wants.len()).collect();
        order.sort_by(|a, b| wants[*b].score.total_cmp(&wants[*a].score));
        let mut open = if *decoded >= bounds.tokens {
            1
        } else {
            bounds.width
        };
        let mut taken = Vec::new();
        for index in order {
            let want = &wants[index];
            if want.shown {
                taken.push(index);
            } else if open > 0 && want.score >= best - bounds.slack {
                taken.push(index);
                open -= 1;
            }
        }
        taken.sort_unstable();
        let steps: Vec<Step> = taken
            .iter()
            .map(|&index| {
                let item = &frontier[wants[index].item];
                Step {
                    parent: item.sequence,
                    at: item.length,
                    token: wants[index].token,
                }
            })
            .collect();
        let branches = if steps.is_empty() {
            Vec::new()
        } else {
            let room = decoder.room();
            let guesses = if steps.len() < room {
                let places: Vec<_> = taken
                    .iter()
                    .map(|&index| {
                        let want = &wants[index];
                        let place = Place {
                            boundary,
                            // A dot stays in place.
                            node: want.child.unwrap_or(frontier[want.item].node),
                            shown: want.shown,
                        };
                        (place, best - want.score)
                    })
                    .collect();
                // Some of them may be decoded already.
                spellings.guesses(&places, 2 * room)
            } else {
                Vec::new()
            };
            decoder.extend(&steps, &guesses)?
        };
        if branches.len() != steps.len() {
            return Err(Fault::Internal);
        }
        *decoded += steps.len();
        for item in &frontier {
            decoder.release(item.sequence);
        }
        let mut following = Vec::new();
        for (&index, (sequence, next)) in taken.iter().zip(branches) {
            let want = &wants[index];
            let parent = &frontier[want.item];
            let mut text = parent.text.clone();
            text.extend(want.character);
            let length = parent.length + 1;
            let Some(child) = want.child else {
                following.push(Item {
                    hyp: parent.hyp,
                    node: parent.node,
                    sequence,
                    length,
                    score: want.score,
                    next,
                    text,
                    last: Some('・'),
                    dotted: true,
                    shown: false,
                });
                continue;
            };
            let node = &trie[child];
            let last = want.character.or(parent.last);
            let continues = !node.children.is_empty();
            for (count, &edge) in node.ends.iter().enumerate() {
                let own = if !continues && count + 1 == node.ends.len() {
                    sequence
                } else {
                    decoder.copy(sequence)?
                };
                let mut steps = hyps[parent.hyp].steps.clone();
                steps.push(edges[edge].step);
                let hyp = Hyp {
                    sequence: own,
                    length,
                    score: want.score,
                    next: next.clone(),
                    text: text.clone(),
                    steps,
                    shown: want.shown && edge == 0,
                    last,
                };
                let keep = bounds.beam.max(bounds.paths.saturating_sub(1));
                arrive(decoder, &mut arrivals[edges[edge].to], hyp, keep);
            }
            if continues {
                following.push(Item {
                    hyp: parent.hyp,
                    node: child,
                    sequence,
                    length,
                    score: want.score,
                    next,
                    text,
                    last,
                    dotted: false,
                    shown: want.shown,
                });
            } else if node.ends.is_empty() {
                decoder.release(sequence);
            }
        }
        frontier = following;
    }
    Ok(())
}

/// Finds the likeliest texts of a window. `graph` holds the spellings that
/// leave each segment boundary, the displayed one first; `first` is what
/// follows the conditioning, which sequence zero holds, and `last` the
/// character before the window.
///
/// Returns the displayed text first and then the others, best first, with
/// the number of tokens decoded. Every sequence is released.
pub(super) fn search<D: Decoder>(
    decoder: &mut D,
    first: Next,
    last: Option<char>,
    graph: &[Vec<Edge>],
    bounds: &Bounds,
) -> Result<(Vec<Found>, u32), Fault> {
    let mut arrivals: Vec<Vec<Hyp>> = (0..=graph.len()).map(|_| Vec::new()).collect();
    arrivals[0].push(Hyp {
        sequence: 0,
        length: 0,
        score: 0.0,
        next: first,
        text: String::new(),
        steps: Vec::new(),
        shown: true,
        last,
    });
    let mut decoded = 0;
    let spellings = Spellings {
        graph,
        tries: graph.iter().map(|edges| trie(edges)).collect(),
    };
    for node in 0..graph.len() {
        let mut hyps = std::mem::take(&mut arrivals[node]);
        hyps.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut kept = Vec::new();
        for hyp in hyps {
            if kept.len() < bounds.beam || hyp.shown {
                kept.push(hyp);
            } else {
                decoder.release(hyp.sequence);
            }
        }
        // After a fault the runtime forgets every sequence when the search ends.
        expand(
            decoder,
            &kept,
            &spellings,
            node,
            bounds,
            &mut arrivals,
            &mut decoded,
        )?;
    }
    let mut found = Vec::new();
    let mut shown = None;
    for hyp in arrivals.pop().unwrap_or_default() {
        decoder.release(hyp.sequence);
        let Some(end) = hyp.next.get(bounds.end as usize) else {
            return Err(Fault::Internal);
        };
        let text = Found {
            neural: hyp.score + f64::from(*end),
            text: hyp.text,
            steps: hyp.steps,
        };
        if hyp.shown {
            shown = Some(text);
        } else {
            found.push(text);
        }
    }
    found.sort_by(|a, b| b.neural.total_cmp(&a.neural));
    found.truncate(bounds.paths.saturating_sub(1));
    found.insert(0, shown.ok_or(Fault::Internal)?);
    Ok((found, decoded as u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    const VOCAB: usize = 48;
    const END: i32 = 1;
    const DOT: i32 = 2;

    // A language model over a few tokens: what follows depends on the two
    // last tokens, with fixed pseudo-random preferences and chosen favorites.
    struct Toy {
        texts: HashMap<i32, Vec<i32>>,
        next: i32,
        favorites: Vec<(Vec<i32>, i32, f32)>,
        extended: usize,
        calls: usize,
        /// The most sequences held at once.
        peak: usize,
        /// Tokens that a call decodes, guesses included.
        room: usize,
        /// Texts written by guesses that no step has asked for.
        ahead: HashSet<Vec<i32>>,
    }
    impl Toy {
        fn new(favorites: Vec<(Vec<i32>, i32, f32)>) -> Self {
            Self {
                texts: HashMap::from([(0, Vec::new())]),
                next: 1,
                favorites,
                extended: 0,
                calls: 0,
                peak: 0,
                room: 0,
                ahead: HashSet::new(),
            }
        }
        fn following(&self, text: &[i32]) -> Next {
            let tail: Vec<i32> = text.iter().rev().take(2).copied().collect();
            let mut logits: Vec<f32> = (0..VOCAB as i32)
                .map(|token| {
                    let mut hash = 0x9e37_79b9u32;
                    for value in tail.iter().chain([&token]) {
                        hash = (hash ^ *value as u32)
                            .wrapping_mul(0x0100_0193)
                            .rotate_left(7);
                    }
                    (hash % 1000) as f32 / 250.0
                })
                .collect();
            for (before, token, bonus) in &self.favorites {
                if text.ends_with(before) {
                    logits[*token as usize] += bonus;
                }
            }
            let norm = logits.iter().map(|l| l.exp()).sum::<f32>().ln();
            logits.iter().map(|l| l - norm).collect()
        }
        fn likelihood(&self, text: &[i32]) -> f64 {
            let mut total = 0.0;
            for (index, token) in text.iter().chain([&END]).enumerate() {
                total += f64::from(self.following(&text[..index.min(text.len())])[*token as usize]);
            }
            total
        }
    }
    impl Decoder for Toy {
        fn room(&self) -> usize {
            self.room
        }
        fn extend(&mut self, steps: &[Step], guesses: &[Guess]) -> Result<Vec<(i32, Next)>, Fault> {
            self.extended += steps.len();
            let mut out = Vec::new();
            let mut written = Vec::new();
            let mut rows = 0;
            for step in steps {
                let mut text = self.texts.get(&step.parent).ok_or(Fault::Internal)?.clone();
                assert_eq!(text.len(), step.at, "a token continues its own text");
                text.push(step.token);
                rows += usize::from(!self.ahead.remove(&text));
                let following = self.following(&text);
                let id = self.next;
                self.next += 1;
                self.texts.insert(id, text.clone());
                self.peak = self.peak.max(self.texts.len());
                out.push((id, following));
                written.push(text);
            }
            self.calls += usize::from(rows > 0);
            assert!(guesses.is_empty() || steps.len() < self.room);
            for guess in guesses {
                if rows == 0 || rows >= self.room {
                    break;
                }
                // A guess follows a step or a guess that comes before it.
                let mut text: Vec<i32> = written[guess.after].clone();
                text.push(guess.token);
                rows += usize::from(self.ahead.insert(text.clone()));
                written.push(text);
            }
            Ok(out)
        }
        fn copy(&mut self, sequence: i32) -> Result<i32, Fault> {
            let text = self.texts.get(&sequence).ok_or(Fault::Internal)?.clone();
            let id = self.next;
            self.next += 1;
            self.texts.insert(id, text);
            self.peak = self.peak.max(self.texts.len());
            Ok(id)
        }
        fn release(&mut self, sequence: i32) {
            assert!(self.texts.remove(&sequence).is_some(), "released once");
        }
    }

    // Token `10 + n` is the n-th katakana after ア, token `30 + n` the n-th kanji.
    fn character(token: i32) -> char {
        match token {
            DOT => '・',
            10..30 => char::from_u32('ア' as u32 + (token - 10) as u32 * 2).unwrap(),
            _ => char::from_u32('亜' as u32 + (token - 30) as u32).unwrap(),
        }
    }
    fn edge(to: usize, step: u16, tokens: &[i32]) -> Edge {
        Edge {
            to,
            step,
            tokens: tokens.iter().map(|t| (*t, Some(character(*t)))).collect(),
        }
    }
    fn bounds(beam: usize, width: usize) -> Bounds {
        Bounds {
            beam,
            width,
            slack: 50.0,
            paths: 64,
            tokens: 10_000,
            end: END,
            dot: None,
        }
    }
    // Every text of the graph with its exact likelihood.
    fn every(toy: &Toy, graph: &[Vec<Edge>]) -> Vec<(Vec<u16>, Vec<i32>, f64)> {
        fn walk(
            graph: &[Vec<Edge>],
            node: usize,
            steps: &mut Vec<u16>,
            text: &mut Vec<i32>,
            out: &mut Vec<(Vec<u16>, Vec<i32>)>,
        ) {
            if node == graph.len() {
                out.push((steps.clone(), text.clone()));
                return;
            }
            for edge in &graph[node] {
                steps.push(edge.step);
                text.extend(edge.tokens.iter().map(|t| t.0));
                walk(graph, edge.to, steps, text, out);
                text.truncate(text.len() - edge.tokens.len());
                steps.pop();
            }
        }
        let mut out = Vec::new();
        walk(graph, 0, &mut Vec::new(), &mut Vec::new(), &mut out);
        out.into_iter()
            .map(|(steps, text)| {
                let score = toy.likelihood(&text);
                (steps, text, score)
            })
            .collect()
    }
    fn graph() -> Vec<Vec<Edge>> {
        vec![
            vec![
                edge(1, 0, &[30, 31]),
                edge(1, 1, &[30, 32]),
                edge(1, 2, &[33]),
                edge(3, 0x8000, &[34, 35, 36]),
            ],
            vec![
                edge(2, 0, &[37]),
                edge(2, 1, &[38, 39]),
                edge(2, 2, &[37, 40]),
            ],
            vec![edge(3, 0, &[41, 42]), edge(3, 1, &[43])],
            vec![edge(4, 0, &[44]), edge(4, 1, &[45, 44]), edge(4, 2, &[46])],
        ]
    }

    #[test]
    fn a_wide_search_scores_every_text_exactly_and_releases_every_sequence() {
        let mut toy = Toy::new(Vec::new());
        let graph = graph();
        let first = toy.following(&[]);
        let (found, decoded) = search(&mut toy, first, None, &graph, &bounds(64, 64)).unwrap();
        let mut all = every(&toy, &graph);
        assert_eq!(found.len(), all.len());
        assert_eq!(found[0].steps, [0, 0, 0, 0]);
        all.sort_by(|a, b| b.2.total_cmp(&a.2));
        let expected: Vec<_> = all.iter().filter(|t| t.0 != [0, 0, 0, 0]).collect();
        for (path, (steps, text, score)) in found[1..].iter().zip(expected) {
            assert_eq!(&path.steps, steps);
            assert_eq!(
                path.text,
                text.iter().map(|t| character(*t)).collect::<String>()
            );
            assert!(
                (path.neural - score).abs() < 1e-3,
                "{} {score}",
                path.neural
            );
        }
        let shown = all.iter().find(|t| t.0 == [0, 0, 0, 0]).unwrap();
        assert!((found[0].neural - shown.2).abs() < 1e-3);
        assert!(toy.texts.is_empty(), "no sequence is left");
        // Shared beginnings are decoded once: fewer tokens than all texts hold.
        let separately: usize = all.iter().map(|t| t.1.len()).sum();
        assert_eq!(decoded as usize, toy.extended);
        assert!(
            toy.extended * 2 < separately,
            "{} {separately}",
            toy.extended
        );
    }

    #[test]
    fn characters_sharing_a_first_token_keep_their_spelling_and_score() {
        let spelling = |step, tokens| Edge {
            to: 1,
            step,
            tokens,
        };
        let graph = [vec![
            spelling(0, vec![(30, Some('一')), (31, Some('番'))]),
            spelling(1, vec![(32, Some('①')), (33, None), (31, Some('番'))]),
            spelling(2, vec![(32, Some('Ⅰ')), (34, None), (31, Some('番'))]),
            spelling(3, vec![(32, Some('Ⅰ')), (34, None), (35, Some('号'))]),
        ]];
        let mut toy = Toy::new(Vec::new());
        let first = toy.following(&[]);
        let (found, decoded) = search(&mut toy, first, None, &graph, &bounds(8, 8)).unwrap();
        assert_eq!(found.len(), graph[0].len());
        for edge in &graph[0] {
            let path = found.iter().find(|path| path.steps == [edge.step]).unwrap();
            let text: String = edge.tokens.iter().filter_map(|t| t.1).collect();
            let tokens: Vec<_> = edge.tokens.iter().map(|t| t.0).collect();
            assert_eq!(path.text, text);
            assert!((path.neural - toy.likelihood(&tokens)).abs() < 1e-3);
        }
        // Both spellings beginning with Ⅰ share its two tokens.
        assert_eq!(decoded, 9);
        assert!(toy.texts.is_empty());
    }

    #[test]
    fn a_narrow_beam_finds_a_text_that_respells_every_segment_and_keeps_the_display() {
        // The best text takes the second spelling everywhere. The display is unlikely.
        let favorites = vec![
            (vec![], 30, 6.0),
            (vec![30], 32, 6.0),
            (vec![32], 38, 6.0),
            (vec![38], 39, 6.0),
            (vec![39], 43, 6.0),
            (vec![43], 45, 6.0),
            (vec![45], 44, 6.0),
            (vec![44], END, 6.0),
        ];
        let mut toy = Toy::new(favorites);
        let graph = graph();
        let first = toy.following(&[]);
        let mut narrow = bounds(2, 3);
        narrow.paths = 4;
        narrow.slack = 12.0;
        let (found, _) = search(&mut toy, first, None, &graph, &narrow).unwrap();
        assert_eq!(found[0].steps, [0, 0, 0, 0]);
        assert_eq!(found[1].steps, [1, 1, 1, 1]);
        assert!(found.len() <= 4);
        let all = every(&toy, &graph);
        let best = all.iter().map(|t| t.2).fold(f64::NEG_INFINITY, f64::max);
        assert!((found[1].neural - best).abs() < 1e-3);
        let shown = all.iter().find(|t| t.0 == [0, 0, 0, 0]).unwrap();
        assert!((found[0].neural - shown.2).abs() < 1e-3);
        assert!(
            found[0].neural < found[1].neural - 12.0,
            "the display is outside the slack"
        );
        assert!(toy.texts.is_empty());
        // The display costs its own characters; everything else stays within the width.
        assert!(toy.extended <= toy.calls * (3 + 1));
    }

    #[test]
    fn guesses_save_calls_and_change_no_answer() {
        let favorites = vec![
            (vec![], 30, 6.0),
            (vec![30], 32, 6.0),
            (vec![32], 38, 6.0),
            (vec![38], 39, 6.0),
            (vec![39], 43, 6.0),
        ];
        let graph = graph();
        let run = |room: usize, bounds: &Bounds| {
            let mut toy = Toy::new(favorites.clone());
            toy.room = room;
            let first = toy.following(&[]);
            let (found, decoded) = search(&mut toy, first, None, &graph, bounds).unwrap();
            assert!(toy.texts.is_empty());
            let found: Vec<_> = found
                .into_iter()
                .map(|path| (path.text, path.steps, path.neural.to_bits()))
                .collect();
            (found, decoded, toy.calls)
        };
        let mut narrow = bounds(2, 3);
        narrow.paths = 4;
        narrow.slack = 12.0;
        for (bounds, room) in [(narrow, 8), (bounds(4, 12), 24)] {
            let (found, decoded, calls) = run(0, &bounds);
            let (same, asked, fewer) = run(room, &bounds);
            assert_eq!(same, found);
            assert_eq!(asked, decoded, "guesses do not count as decoded");
            assert!(fewer < calls, "{fewer} {calls}");
        }
        // With nothing but the display, one call decodes all there is room for.
        let mut alone = bounds(1, 0);
        alone.slack = 0.0;
        let (_, decoded, calls) = run(0, &alone);
        assert_eq!((decoded, calls), (6, 6));
        assert_eq!(run(4, &alone).2, 2);
        assert_eq!(run(8, &alone).2, 1);
    }

    #[test]
    fn the_displayed_text_is_guessed_first_and_past_every_boundary() {
        let graph = graph();
        let spellings = Spellings {
            graph: &graph,
            tries: graph.iter().map(|edges| trie(edges)).collect(),
        };
        let root = |shown| Place {
            boundary: 0,
            node: 0,
            shown,
        };
        let guesses = |taken: &[(Place, f64)], most| -> Vec<(usize, i32)> {
            spellings
                .guesses(taken, most)
                .iter()
                .map(|guess| (guess.after, guess.token))
                .collect()
        };
        // 30 31 | 37 | 41 42 | 44, each after the one before.
        let display = [30, 31, 37, 41, 42, 44].into_iter().enumerate();
        assert_eq!(
            guesses(&[(root(true), 0.0)], 6),
            display.collect::<Vec<_>>()
        );
        // Of two other texts the likelier goes on first. The first spellings
        // of a boundary share the token 30.
        let others = guesses(&[(root(false), 9.0), (root(false), 0.5)], 3);
        assert_eq!(others[0], (1, 30));
        assert!(others.iter().all(|guess| guess.0 != 0), "{others:?}");
        assert!(guesses(&[(root(true), 0.0)], 100).len() <= 100);
    }

    #[test]
    fn a_dot_is_written_between_katakana_only_where_it_leads() {
        // ジョーパス as one segment, then a kanji. A dot is likely after token 11.
        let graph = vec![
            vec![edge(1, 0, &[10, 11, 12, 13]), edge(1, 1, &[10, 11, 14])],
            vec![edge(2, 0, &[30]), edge(2, 1, &[31])],
        ];
        let favorites = vec![
            (vec![10, 11], DOT, 9.0),
            (vec![], 10, 5.0),
            (vec![10], 11, 5.0),
            (vec![DOT], 12, 5.0),
            (vec![12], 13, 5.0),
            (vec![13], 30, 5.0),
            (vec![30], END, 5.0),
        ];
        let mut toy = Toy::new(favorites.clone());
        let first = toy.following(&[]);
        let mut dotted = bounds(4, 8);
        dotted.dot = Some((DOT, 1.0));
        let (found, _) = search(&mut toy, first, None, &graph, &dotted).unwrap();
        let text = |tokens: &[i32]| tokens.iter().map(|t| character(*t)).collect::<String>();
        assert_eq!(found[0].text, text(&[10, 11, 12, 13, 30]));
        assert_eq!(found[1].text, text(&[10, 11, DOT, 12, 13, 30]));
        assert_eq!(found[1].steps, [0, 0]);
        assert!(found[1].neural > found[0].neural + 1.0);
        let exact = toy.likelihood(&[10, 11, DOT, 12, 13, 30]);
        assert!((found[1].neural - exact).abs() < 1e-3);
        // No text has two dots in a row, a dot before a kanji or one at its end.
        for path in &found {
            assert!(!path.text.contains("・・") && !path.text.ends_with('・'));
            assert!(!path.text.contains(&format!("・{}", character(30))));
        }
        assert!(toy.texts.is_empty());
        // Where a katakana and a kanji spelling leave the same boundary, the dot
        // is tried for the katakana, and no kanji follows it however likely.
        let mixed = vec![
            vec![edge(1, 0, &[10, 11])],
            vec![edge(2, 0, &[30]), edge(2, 1, &[12])],
        ];
        let mut toy = Toy::new(vec![
            (vec![10, 11], DOT, 9.0),
            (vec![DOT], 30, 9.0),
            (vec![], 10, 5.0),
            (vec![10], 11, 5.0),
        ]);
        let first = toy.following(&[]);
        let (found, _) = search(&mut toy, first, None, &mixed, &dotted).unwrap();
        let texts: Vec<&str> = found.iter().map(|path| path.text.as_str()).collect();
        assert!(
            texts.contains(&text(&[10, 11, DOT, 12]).as_str()),
            "{texts:?}"
        );
        assert!(
            !texts.contains(&text(&[10, 11, DOT, 30]).as_str()),
            "{texts:?}"
        );
        assert!(toy.texts.is_empty());
        // Without the lead no dot is written, and without the setting none is tried.
        let mut toy = Toy::new(favorites.clone());
        let first = toy.following(&[]);
        dotted.dot = Some((DOT, 30.0));
        let (found, _) = search(&mut toy, first, None, &graph, &dotted).unwrap();
        assert!(found.iter().all(|path| !path.text.contains('・')));
        // A window that follows katakana can begin with a dot.
        dotted.dot = Some((DOT, 1.0));
        for (before, begins) in [('ア', true), ('亜', false)] {
            let mut toy = Toy::new(vec![(vec![], DOT, 9.0)]);
            let first = toy.following(&[]);
            let (found, _) = search(&mut toy, first, Some(before), &graph, &dotted).unwrap();
            assert_eq!(found.iter().any(|path| path.text.starts_with('・')), begins);
        }
    }

    #[test]
    fn a_spent_budget_still_completes_the_best_and_the_displayed_text() {
        let mut toy = Toy::new(Vec::new());
        let graph = graph();
        let first = toy.following(&[]);
        let mut spent = bounds(4, 8);
        spent.tokens = 0;
        let (found, decoded) = search(&mut toy, first, None, &graph, &spent).unwrap();
        assert_eq!(found[0].steps, [0, 0, 0, 0]);
        assert!(found.len() >= 2);
        // One other beginning beside the display at every character.
        assert!(decoded as usize <= 2 * 9, "{decoded}");
        assert!(toy.texts.is_empty());
    }

    #[test]
    fn a_boundary_holds_only_the_texts_that_can_go_on() {
        // Sixty spellings of one segment that end at six different lengths.
        let mut edges = vec![edge(1, 0, &[30, 31])];
        let mut step = 1;
        for length in 0..6 {
            for last in 0..10 {
                let mut tokens = vec![30; length];
                tokens.push(32 + last);
                if tokens != [30, 31] {
                    edges.push(edge(1, step, &tokens));
                    step += 1;
                }
            }
        }
        let graph = vec![edges, vec![edge(2, 0, &[44]), edge(2, 1, &[45])]];
        let mut toy = Toy::new(Vec::new());
        let first = toy.following(&[]);
        let mut product = bounds(2, 12);
        product.paths = 9;
        let (found, _) = search(&mut toy, first, None, &graph, &product).unwrap();
        assert_eq!(found[0].steps, [0, 0]);
        // Two texts and the displayed one go on, each with both last spellings.
        assert!((4..=6).contains(&found.len()), "{}", found.len());
        assert!(
            found[1..]
                .windows(2)
                .all(|pair| pair[0].neural >= pair[1].neural)
        );
        assert!(toy.texts.is_empty());
        // The displayed text and eight others at a boundary, the characters
        // being decoded and those they follow: far fewer than sixty.
        assert!(toy.peak <= 9 + 13 + 13, "{}", toy.peak);
    }

    #[test]
    fn equal_texts_are_one_text_and_the_display_keeps_its_steps() {
        // A span spells what the two displayed segments spell.
        let graph = vec![
            vec![
                edge(1, 0, &[30]),
                edge(2, 0x8000, &[30, 31]),
                edge(1, 1, &[32]),
            ],
            vec![edge(2, 0, &[31]), edge(2, 1, &[33])],
        ];
        let mut toy = Toy::new(Vec::new());
        let first = toy.following(&[]);
        let (found, _) = search(&mut toy, first, None, &graph, &bounds(8, 8)).unwrap();
        assert_eq!(found[0].steps, [0, 0]);
        assert_eq!(found.len(), 4);
        let mut texts: Vec<_> = found.iter().map(|path| path.text.clone()).collect();
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), 4);
        assert!(toy.texts.is_empty());
    }
}
