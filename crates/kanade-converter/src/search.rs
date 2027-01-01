//! Exact n-best conversion of one reading.
//!
//! Every dictionary word that reads a span of the input becomes a node of a
//! lattice, together with one unknown node per character, so that some path
//! always covers the reading. A backward pass prices each boundary with the
//! exact cost of reaching the end of the sentence. A forward best-first search
//! then completes sentences in order of total cost. Paths that spell the same
//! surface up to the same boundary are one state, so the many segmentations of
//! a surface do not multiply the work.

use crate::{Dictionary, Word};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fmt;
use std::ops::Range;

const MAX_READING_CHARS: usize = 256;
pub(crate) const MAX_LIMIT: usize = 9;
/// The connection ID of both ends of the sentence. Unknown characters share it.
const BOUNDARY_ID: u16 = 0;
const UNKNOWN_COST: i16 = 30_000;

/// Work limits of one request. Reaching any of them sets
/// [`Conversion::truncated`].
struct Budget {
    /// Dictionary words examined for the lattice.
    nodes: usize,
    /// Bytes of surfaces on any one path, and separately of prefixes expanded by
    /// the search. Counting nodes alone does not bound output size.
    surface_bytes: usize,
    /// Connection lookups spent on pricing the lattice.
    transitions: usize,
    /// Queue pops of the search.
    pops: usize,
    /// Ranked successors kept by the search.
    ranked: usize,
}

const BUDGET: Budget = Budget {
    nodes: 1 << 18,
    surface_bytes: 1 << 18,
    transitions: 1 << 24,
    pops: 1 << 18,
    ranked: 1 << 21,
};

/// Sentences in order of cost. Like the dictionary, the results have no
/// `Debug`, so that their text cannot reach diagnostic output by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Conversion {
    /// Never empty.
    pub candidates: Vec<Candidate>,
    /// A work limit was reached. Every candidate still covers the reading, but
    /// dictionary words were left out of the lattice, or the search stopped
    /// before it found every requested candidate.
    pub truncated: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Candidate {
    pub surface: String,
    /// The costs of the words and of each connection between neighbours,
    /// including both ends of the sentence.
    pub cost: i64,
    pub segments: Vec<Segment>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Segment {
    /// The UTF-8 bytes of the reading that this word covers.
    pub range: Range<usize>,
    pub surface: String,
    /// A character that is kept as read instead of a dictionary word.
    pub unknown: bool,
}

/// Why a request was rejected. It never holds the text of the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchError {
    EmptyReading,
    ReadingTooLong,
    InvalidLimit,
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EmptyReading => "reading is empty",
            Self::ReadingTooLong => "reading is longer than 256 characters",
            Self::InvalidLimit => "candidate limit is not between 1 and 9",
        })
    }
}

impl std::error::Error for SearchError {}

/// Converts `reading` into up to `limit` sentences with distinct surfaces,
/// cheapest first.
///
/// The cost of a sentence is the sum of its word costs and of the connections
/// between neighbours, both ends of the sentence included. A surface appears
/// once, with its cheapest segmentation. A character that no word covers at a
/// lower cost stays as it was read. Sentences of equal cost keep one order for
/// the same dictionary and reading.
///
/// `limit` must be 1 to 9, and `reading` must have 1 to 256 characters.
pub fn convert(
    dictionary: &Dictionary,
    reading: &str,
    limit: usize,
) -> Result<Conversion, SearchError> {
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(SearchError::InvalidLimit);
    }
    convert_within(dictionary, reading, limit, &BUDGET)
}

/// Short readings often have several homophones on both sides of a particle.
/// Give the ranker one extra page to find collocations across that boundary.
/// The public exact search still accepts at most one page.
pub(super) fn ranking_pool(
    dictionary: &Dictionary,
    reading: &str,
) -> Result<Conversion, SearchError> {
    // Only an interior character can connect two parts of a phrase.
    let len = reading.chars().take(10).count();
    let widen = (4..=9).contains(&len)
        && reading
            .chars()
            .skip(1)
            .take(len - 2)
            .any(|c| matches!(c, 'を' | 'に' | 'で' | 'が'));
    let limit = if widen { 2 * MAX_LIMIT } else { MAX_LIMIT };
    convert_within(dictionary, reading, limit, &BUDGET)
}

fn convert_within(
    dictionary: &Dictionary,
    reading: &str,
    limit: usize,
    budget: &Budget,
) -> Result<Conversion, SearchError> {
    if !(1..=2 * MAX_LIMIT).contains(&limit) {
        return Err(SearchError::InvalidLimit);
    }
    if reading.is_empty() {
        return Err(SearchError::EmptyReading);
    }
    if reading.chars().nth(MAX_READING_CHARS).is_some() {
        return Err(SearchError::ReadingTooLong);
    }
    Ok(Lattice::build(dictionary, reading, budget).search(dictionary, limit, budget))
}

/// A dictionary word, or one unknown character, on a span of the reading.
struct Node<'a> {
    start: usize,
    end: usize,
    surface: &'a str,
    left: u16,
    right: u16,
    cost: i64,
    unknown: bool,
    /// Index of the boundary `(end, right)`, set once every node exists.
    bound: usize,
}

impl<'a> Node<'a> {
    fn segment(&self) -> Segment {
        Segment {
            range: self.start..self.end,
            surface: self.surface.to_owned(),
            unknown: self.unknown,
        }
    }

    /// A word reads at least one character, so `end` is after `start`.
    fn new(start: usize, word: Word<'a>, unknown: bool) -> Self {
        Self {
            start,
            end: start + word.reading.len(),
            surface: word.surface,
            left: word.left,
            right: word.right,
            cost: i64::from(word.cost),
            unknown,
            bound: 0,
        }
    }
}

/// An offset of the reading, seen from the words of one right ID that end there.
struct Bound {
    end: usize,
    right: u16,
    /// The lowest cost of all that follows, up to the end of the sentence.
    rest: i64,
}

/// The cheapest path that spells one surface and ends at one boundary.
struct State {
    /// The surface so far, as a node of the trie of all spelled surfaces.
    spelled: usize,
    bound: usize,
    /// The cost up to the boundary, without the connection that leaves it.
    cost: i64,
    parent: usize,
    /// The last node of the path.
    node: usize,
}

struct Lattice<'a> {
    nodes: Vec<Node<'a>>,
    /// The nodes that start at each byte offset: the unknown character, then
    /// the words in dictionary order. Only the end of the reading has none.
    spans: Vec<Range<usize>>,
    /// In order of `(end, right)`, so that the start of the sentence is first.
    bounds: Vec<Bound>,
    truncated: bool,
}

impl<'a> Lattice<'a> {
    fn build(dictionary: &'a Dictionary, reading: &'a str, budget: &Budget) -> Self {
        let mut nodes = Vec::new();
        let mut spans = vec![0..0; reading.len() + 1];
        let mut truncated = false;
        let mut words = 0;
        let mut remaining = budget.surface_bytes;
        for (start, c) in reading.char_indices() {
            let first = nodes.len();
            let rest = &reading[start..];
            let itself = &rest[..c.len_utf8()];
            let unknown = Word {
                reading: itself,
                surface: itself,
                left: BOUNDARY_ID,
                right: BOUNDARY_ID,
                cost: UNKNOWN_COST,
            };
            nodes.push(Node::new(start, unknown, true));
            // A path uses at most one word starting here. Mutually exclusive
            // homophones share this reservation, even on long readings.
            let mut widest = 0;
            dictionary.visit_prefixes(rest, |word| {
                if words == budget.nodes {
                    truncated = true;
                    return false;
                }
                words += 1;
                if word.surface.len() > remaining {
                    truncated = true;
                    return true;
                }
                widest = widest.max(word.surface.len());
                nodes.push(Node::new(start, word, false));
                true
            });
            remaining -= widest;
            spans[start] = first..nodes.len();
        }

        // Nodes that end at one offset with one right ID share a boundary. No
        // node ends at offset 0, so the start of the sentence keeps its own.
        let mut ends: Vec<_> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| (node.end, node.right, index))
            .collect();
        ends.sort_unstable();
        let mut bounds = vec![Bound {
            end: 0,
            right: BOUNDARY_ID,
            rest: 0,
        }];
        for (end, right, index) in ends {
            let open = &bounds[bounds.len() - 1];
            if (open.end, open.right) != (end, right) {
                bounds.push(Bound {
                    end,
                    right,
                    rest: 0,
                });
            }
            nodes[index].bound = bounds.len() - 1;
        }

        let mut lattice = Self {
            nodes,
            spans,
            bounds,
            truncated,
        };
        lattice.price(dictionary, budget.transitions);
        lattice
    }

    /// Prices every boundary, from the end of the reading backwards. Nodes of
    /// one left ID share their connections, so an offset takes one lookup for
    /// each pair of a right ID that ends there and a left ID that starts there.
    fn price(&mut self, dictionary: &Dictionary, mut budget: usize) {
        // The lowest cost through the nodes of each left ID at one offset.
        let mut row: Vec<(u16, i64)> = Vec::new();
        let mut last = self.bounds.len();
        while last > 0 {
            let end = self.bounds[last - 1].end;
            let first = self.bounds[..last].partition_point(|bound| bound.end < end);
            let rights = last - first;
            let span = self.spans[end].clone();
            let priced = |node: &Node<'_>| (node.left, node.cost + self.bounds[node.bound].rest);
            row.clear();
            row.extend(self.nodes[span.clone()].iter().map(priced));
            // In sorted order, the first entry of a left ID is its cheapest.
            row.sort_unstable();
            row.dedup_by_key(|entry| entry.0);
            if row.len() > 1 && rights.saturating_mul(row.len()) > budget {
                // Too dense to price: only the unknown character leaves this offset.
                row.clear();
                row.push(priced(&self.nodes[span.start]));
                self.spans[end] = span.start..span.start + 1;
                self.truncated = true;
            }
            if row.is_empty() {
                // Only the end of the sentence follows the whole reading.
                row.push((BOUNDARY_ID, 0));
            }
            budget = budget.saturating_sub(rights.saturating_mul(row.len()));
            for bound in &mut self.bounds[first..last] {
                let through = |&(left, rest): &(u16, i64)| {
                    i64::from(dictionary.connection(bound.right, left)) + rest
                };
                bound.rest = row.iter().map(through).fold(i64::MAX, i64::min);
            }
            last = first;
        }
    }

    fn through(&self, dictionary: &Dictionary, right: u16, index: usize) -> i64 {
        let node = &self.nodes[index];
        let link = i64::from(dictionary.connection(right, node.left));
        link + node.cost + self.bounds[node.bound].rest
    }

    // The first minimum in span order is also the first successor in the
    // queue. A single result needs no sorting, trie or branching history.
    fn best(&self, dictionary: &Dictionary) -> Option<Candidate> {
        let mut bound = &self.bounds[0];
        let mut segments = Vec::new();
        while !self.spans[bound.end].is_empty() {
            let index = self.spans[bound.end]
                .clone()
                .find(|&i| self.through(dictionary, bound.right, i) == bound.rest)?;
            let node = &self.nodes[index];
            segments.push(node.segment());
            bound = &self.bounds[node.bound];
        }
        Some(Candidate {
            surface: segments.iter().map(|s| s.surface.as_str()).collect(),
            cost: self.bounds[0].rest,
            segments,
        })
    }

    /// The nodes that can follow `bound`, each with the lowest cost from the
    /// boundary through that node to the end of the sentence, cheapest first.
    fn successors(&self, dictionary: &Dictionary, bound: usize) -> Vec<(i64, usize)> {
        let Bound { end, right, .. } = self.bounds[bound];
        let through = |index| (self.through(dictionary, right, index), index);
        let mut ranked: Vec<_> = self.spans[end].clone().map(through).collect();
        ranked.sort_unstable();
        ranked
    }

    /// Completes sentences in order of cost until `limit` surfaces are found.
    ///
    /// An entry of the queue is one successor of a state, with the lowest cost
    /// of a sentence through both. That cost never decreases from an entry to
    /// the entries it adds, so the first sentence to spell a surface is the
    /// cheapest one that does.
    fn search(&self, dictionary: &Dictionary, limit: usize, budget: &Budget) -> Conversion {
        if limit == 1
            && let Some(candidate) = self.best(dictionary)
        {
            return Conversion {
                candidates: vec![candidate],
                truncated: self.truncated,
            };
        }
        // No path returns to the start of the sentence, so index 0 also ends
        // the chain of parents.
        let mut states = vec![State {
            spelled: 0,
            bound: 0,
            cost: 0,
            parent: 0,
            node: 0,
        }];
        // The cheapest entry comes first. Among equals the newest state goes on,
        // so that sentences of one cost are completed one after another.
        let mut queue: BinaryHeap<(Reverse<i64>, usize, Reverse<usize>)> = BinaryHeap::new();
        queue.push((Reverse(self.bounds[0].rest), 0, Reverse(0)));
        // The successors of each boundary that a state has reached.
        let mut ranked = vec![Vec::new(); self.bounds.len()];
        let mut kept = 0;
        // Surfaces by character. A path that spells one is at one trie node,
        // however its words divide the surface.
        let mut trie = HashMap::new();
        let mut closed = HashSet::new();
        let mut emitted = HashSet::new();
        let mut conversion = Conversion {
            candidates: Vec::new(),
            truncated: self.truncated,
        };
        let mut pops = 0;
        let mut remaining = budget.surface_bytes;
        while let Some((Reverse(total), state, Reverse(rank))) = queue.pop() {
            // The cheapest sentence takes one pop for each of its words, and is
            // found whatever the budget.
            let found = !conversion.candidates.is_empty();
            if found && (pops >= budget.pops || kept >= budget.ranked) {
                conversion.truncated = true;
                break;
            }
            pops += 1;
            let State {
                spelled,
                bound,
                cost,
                ..
            } = states[state];
            let successors = &mut ranked[bound];
            if successors.is_empty() {
                *successors = self.successors(dictionary, bound);
                kept += successors.len();
            }
            if let Some(&(through, _)) = successors.get(rank + 1) {
                queue.push((Reverse(cost + through), state, Reverse(rank + 1)));
            }
            let Some(&(_, index)) = successors.get(rank) else {
                continue;
            };
            let node = &self.nodes[index];
            // The first path fits the admitted surfaces plus at most one
            // copy of the reading for unknowns. Never return a partial path.
            if found && node.surface.len() > remaining {
                conversion.truncated = true;
                break;
            }
            remaining = remaining.saturating_sub(node.surface.len());
            let spelled = node.surface.chars().fold(spelled, |prefix, c| {
                let next = trie.len() + 1;
                *trie.entry((prefix, c)).or_insert(next)
            });
            if !closed.insert((spelled, node.bound)) {
                continue;
            }
            let reached = states.len();
            states.push(State {
                spelled,
                bound: node.bound,
                cost: total - self.bounds[node.bound].rest,
                parent: state,
                node: index,
            });
            if !self.spans[node.end].is_empty() {
                queue.push((Reverse(total), reached, Reverse(0)));
            } else if emitted.insert(spelled) {
                let candidate = self.candidate(&states, reached, total);
                conversion.candidates.push(candidate);
                if conversion.candidates.len() == limit {
                    break;
                }
            }
        }
        conversion
    }

    /// The sentence that `state` completes.
    fn candidate(&self, states: &[State], mut state: usize, cost: i64) -> Candidate {
        let mut segments = Vec::new();
        while state != 0 {
            let State { parent, node, .. } = states[state];
            segments.push(self.nodes[node].segment());
            state = parent;
        }
        segments.reverse();
        Candidate {
            surface: segments.iter().map(|s| s.surface.as_str()).collect(),
            cost,
            segments,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Row<'a> = (&'a str, u16, u16, i16, &'a str);

    /// 1 is a noun and 2 a particle. A link is `(right, left, cost)`.
    const LINKS: &[(u16, u16, i16)] = &[(0, 1, 5), (1, 1, 40), (1, 2, 10), (1, 0, 7), (2, 0, 3)];
    const KYOTO: &[Row<'_>] = &[
        ("きょう", 1, 1, 100, "今日"),
        ("きょうと", 1, 1, 250, "京都"),
        ("と", 2, 2, 50, "と"),
        ("と", 1, 1, 200, "都"),
    ];

    /// A dictionary of `size` IDs. Connections cost 0 unless a link names them.
    fn dictionary(size: u16, links: &[(u16, u16, i16)], rows: &[Row<'_>]) -> Dictionary {
        let mut matrix = format!("{size}\n");
        for right in 0..size {
            for left in 0..size {
                let link = links.iter().find(|link| (link.0, link.1) == (right, left));
                matrix.push_str(&format!("{}\n", link.map_or(0, |link| link.2)));
            }
        }
        let rows: String = rows
            .iter()
            .map(|(reading, left, right, cost, surface)| {
                format!("{reading}\t{left}\t{right}\t{cost}\t{surface}\n")
            })
            .collect();
        Dictionary::parse(&matrix, &[&rows]).unwrap()
    }

    fn ranking(conversion: &Conversion) -> Vec<(&str, i64)> {
        let candidates = conversion.candidates.iter();
        candidates.map(|c| (c.surface.as_str(), c.cost)).collect()
    }

    fn segments(candidate: &Candidate) -> Vec<(Range<usize>, &str, bool)> {
        let segments = candidate.segments.iter();
        segments
            .map(|s| (s.range.clone(), s.surface.as_str(), s.unknown))
            .collect()
    }

    #[test]
    fn a_request_outside_the_limits_is_rejected() {
        let dictionary = dictionary(1, &[], &[]);
        let rejection = |reading: &str, limit| convert(&dictionary, reading, limit).err();
        assert_eq!(rejection("あ", 0), Some(SearchError::InvalidLimit));
        assert_eq!(rejection("あ", 10), Some(SearchError::InvalidLimit));
        assert_eq!(rejection("", 1), Some(SearchError::EmptyReading));
        let longest = "あ".repeat(256);
        assert_eq!(rejection(&longest, 9), None);
        let longer = format!("{longest}a");
        assert_eq!(rejection(&longer, 9), Some(SearchError::ReadingTooLong));
        let message = SearchError::ReadingTooLong.to_string();
        assert_eq!(message, "reading is longer than 256 characters");
    }

    #[test]
    fn segmentations_are_ranked_by_word_and_connection_costs() {
        let dictionary = dictionary(3, LINKS, KYOTO);
        let conversion = convert(&dictionary, "きょうと", 9).unwrap();
        // Unknown characters cost 30000 each, and connect like a sentence end.
        let expected = [
            ("今日と", 5 + 100 + 10 + 50 + 3),
            ("京都", 5 + 250 + 7),
            ("今日都", 5 + 100 + 40 + 200 + 7),
            ("きょうと", 90_000 + 50 + 3),
            ("きょう都", 90_000 + 5 + 200 + 7),
        ];
        assert_eq!(ranking(&conversion), expected);
        assert!(!conversion.truncated);
        let words = [(0..9, "今日", false), (9..12, "と", false)];
        assert_eq!(segments(&conversion.candidates[0]), words);
        let kept = [
            (0..3, "き", true),
            (3..6, "ょ", true),
            (6..9, "う", true),
            (9..12, "と", false),
        ];
        assert_eq!(segments(&conversion.candidates[3]), kept);

        let fewer = convert(&dictionary, "きょうと", 2).unwrap();
        assert_eq!(ranking(&fewer), expected[..2]);
        assert!(!fewer.truncated);
    }

    #[test]
    fn both_ends_of_the_sentence_connect_to_their_words() {
        let rows = [("はし", 1, 1, 100, "橋"), ("はし", 2, 2, 100, "箸")];
        let at_the_end = dictionary(3, &[(1, 0, 50), (2, 0, 20)], &rows);
        let conversion = convert(&at_the_end, "はし", 2).unwrap();
        assert_eq!(ranking(&conversion), [("箸", 120), ("橋", 150)]);
        let at_the_start = dictionary(3, &[(0, 2, 40)], &rows);
        let conversion = convert(&at_the_start, "はし", 2).unwrap();
        assert_eq!(ranking(&conversion), [("橋", 100), ("箸", 140)]);
    }

    #[test]
    fn unknown_characters_fill_what_no_word_covers() {
        let links = [(0, 0, 2), (0, 1, 5), (1, 0, 7)];
        let dictionary = dictionary(2, &links, &[("ねこ", 1, 1, 100, "猫")]);
        let conversion = convert(&dictionary, "ねこ@だ", 9).unwrap();
        let expected = [
            ("猫@だ", 5 + 100 + 7 + 30_000 + 2 + 30_000 + 2),
            ("ねこ@だ", 4 * 30_000 + 5 * 2),
        ];
        assert_eq!(ranking(&conversion), expected);
        assert!(!conversion.truncated);
        let mixed = [(0..6, "猫", false), (6..7, "@", true), (7..10, "だ", true)];
        assert_eq!(segments(&conversion.candidates[0]), mixed);
        let kept = [
            (0..3, "ね", true),
            (3..6, "こ", true),
            (6..7, "@", true),
            (7..10, "だ", true),
        ];
        assert_eq!(segments(&conversion.candidates[1]), kept);
    }

    #[test]
    fn a_surface_appears_once_with_its_cheapest_segmentation() {
        // The IDs of a word, or an unknown character, can spell the same surface.
        let rows = [("の", 1, 1, 100, "の"), ("の", 2, 2, 50, "の")];
        let particle = dictionary(3, &[(0, 2, 10), (2, 0, 10)], &rows);
        let conversion = convert(&particle, "の", 9).unwrap();
        assert_eq!(ranking(&conversion), [("の", 10 + 50 + 10)]);
        assert!(!conversion.truncated);

        // So can words that divide the surface at other places.
        for (whole, cost, pieces) in [(150, 150, 1), (200, 60 + 30 + 90, 2)] {
            let rows = [
                ("とうきょうと", 1, 1, whole, "東京都"),
                ("とうきょう", 1, 1, 100, "東京"),
                ("と", 1, 1, 80, "都"),
                ("とう", 1, 1, 60, "東"),
                ("きょうと", 1, 1, 90, "京都"),
            ];
            let dictionary = dictionary(2, &[(1, 1, 30)], &rows);
            let conversion = convert(&dictionary, "とうきょうと", 9).unwrap();
            let ranking = ranking(&conversion);
            assert_eq!(ranking[0], ("東京都", cost));
            assert_eq!(conversion.candidates[0].segments.len(), pieces);
            let surfaces: HashSet<_> = ranking.iter().map(|&(surface, _)| surface).collect();
            assert_eq!((ranking.len(), surfaces.len()), (9, 9));
            assert!(ranking.is_sorted_by_key(|&(_, cost)| cost));
        }
    }

    #[test]
    fn negative_costs_are_ranked_like_any_other() {
        let rows = [
            ("あ", 1, 1, -500, "亜"),
            ("い", 1, 1, -300, "胃"),
            ("あい", 1, 1, -700, "愛"),
        ];
        let dictionary = dictionary(2, &[(1, 1, -200)], &rows);
        let conversion = convert(&dictionary, "あい", 9).unwrap();
        let expected = [
            ("亜胃", -500 - 200 - 300),
            ("愛", -700),
            ("亜い", -500 + 30_000),
            ("あ胃", 30_000 - 300),
            ("あい", 60_000),
        ];
        assert_eq!(ranking(&conversion), expected);
        assert!(!conversion.truncated);
    }

    #[test]
    fn equal_costs_keep_one_order_whatever_the_order_of_the_source() {
        let first = "あ\t1\t1\t10\t亜\nい\t1\t1\t10\t胃\n";
        let second = "あ\t1\t1\t10\t阿\nい\t1\t1\t10\t井\n";
        let converted = |shards: &[&str]| {
            let dictionary = Dictionary::parse("2\n0\n0\n0\n0\n", shards).unwrap();
            convert(&dictionary, "あい", 3).unwrap()
        };
        let conversion = converted(&[first, second]);
        assert!(conversion == converted(&[second, first]));
        assert!(conversion == converted(&[first, second]));
        let ranking = ranking(&conversion);
        assert_eq!(ranking.iter().map(|r| r.1).collect::<Vec<_>>(), [20; 3]);
        let surfaces: HashSet<_> = ranking.iter().map(|r| r.0).collect();
        assert_eq!(surfaces.len(), 3);
    }

    #[test]
    fn countless_segmentations_of_one_surface_are_searched_once() {
        let rows = [
            ("あ", 1, 1, 100, "あ"),
            ("ああ", 1, 1, 150, "ああ"),
            ("あ", 1, 1, 130, "亜"),
        ];
        let reading = "あ".repeat(256);
        // More paths than 2^170 spell the reading itself, and nothing else.
        let conversion = convert(&dictionary(2, &[], &rows[..2]), &reading, 9).unwrap();
        assert_eq!(ranking(&conversion), [(reading.as_str(), 128 * 150)]);
        assert!(!conversion.truncated);

        // One 亜 replaces a pair by two single characters, wherever it stands.
        let conversion = convert(&dictionary(2, &[], &rows), &reading, 9).unwrap();
        let ranking = ranking(&conversion);
        assert_eq!(ranking[0], (reading.as_str(), 128 * 150));
        let costs: Vec<_> = ranking[1..].iter().map(|r| r.1).collect();
        assert_eq!(costs, [127 * 150 + 100 + 130; 8]);
        let surfaces: HashSet<_> = ranking.iter().map(|r| r.0).collect();
        assert_eq!(surfaces.len(), 9);
        assert!(!conversion.truncated);
    }

    #[test]
    fn a_lattice_over_its_budget_keeps_the_reading_covered() {
        let dictionary = dictionary(3, LINKS, KYOTO);
        let converted = |budget| convert_within(&dictionary, "きょうと", 9, &budget).unwrap();

        // Shorter readings come first, so only 今日 enters the lattice.
        let conversion = converted(Budget { nodes: 1, ..BUDGET });
        let expected = [("今日と", 5 + 100 + 7 + 30_000), ("きょうと", 120_000)];
        assert_eq!(ranking(&conversion), expected);
        assert!(conversion.truncated);

        // Pricing starts at the end: と and 都 take 3 and 6 lookups, which
        // leaves none for the two left IDs at the start of the reading.
        let conversion = converted(Budget {
            transitions: 9,
            ..BUDGET
        });
        let expected = [
            ("きょうと", 90_000 + 50 + 3),
            ("きょう都", 90_000 + 5 + 200 + 7),
        ];
        assert_eq!(ranking(&conversion), expected);
        assert!(conversion.truncated);

        let conversion = converted(Budget {
            transitions: 0,
            ..BUDGET
        });
        assert_eq!(ranking(&conversion), [("きょうと", 120_000)]);
        assert!(conversion.truncated);
        let conversion = converted(Budget {
            transitions: 13,
            ..BUDGET
        });
        assert_eq!(conversion.candidates.len(), 5);
        assert!(!conversion.truncated);
    }

    #[test]
    fn many_alternatives_at_each_position_do_not_spend_the_first_path_budget() {
        let words: String = (0..300)
            .map(|i| format!("あ\t0\t0\t{i}\t字{i:03}\n"))
            .collect();
        let dict = Dictionary::parse("1\n0\n", &[&words]).unwrap();
        let reading = "あ".repeat(MAX_READING_CHARS);
        let full = convert(&dict, &reading, 9).unwrap();
        assert!(!full.truncated);
        assert_eq!(full.candidates.len(), 9);
        let first = convert(&dict, &reading, 1).unwrap();
        assert!(!first.truncated);
        assert!(full.candidates[0] == first.candidates[0]);
    }

    #[test]
    fn surface_limit_bounds_both_the_first_path_and_repeated_expansion() {
        let dict = dictionary(1, &[], &[("あ", 0, 0, 1, "亜")]);
        let budget = Budget {
            surface_bytes: 3,
            ..BUDGET
        };
        for limit in [1, 9] {
            let partial = convert_within(&dict, "ああ", limit, &budget).unwrap();
            assert!(partial.truncated);
            assert_eq!(ranking(&partial), [("亜あ", 30_001)]);
        }
        let first = convert_within(&dict, "あ", 1, &budget).unwrap();
        assert!(!first.truncated);
        let stopped = convert_within(&dict, "あ", 9, &budget).unwrap();
        assert!(stopped.truncated);
        assert!(stopped.candidates == first.candidates);
    }

    #[test]
    fn a_search_over_its_budget_still_returns_the_cheapest_sentence() {
        let dictionary = dictionary(3, LINKS, KYOTO);
        let converted = |limit, budget| convert_within(&dictionary, "きょうと", limit, &budget);
        let stopped = [
            Budget { pops: 0, ..BUDGET },
            Budget {
                ranked: 0,
                ..BUDGET
            },
        ];
        for budget in stopped {
            let conversion = converted(9, budget).unwrap();
            assert_eq!(ranking(&conversion), [("今日と", 168)]);
            assert!(conversion.truncated);
        }
        // Two pops reach 今日と, and the third one completes 京都.
        let conversion = converted(9, Budget { pops: 3, ..BUDGET }).unwrap();
        assert_eq!(ranking(&conversion), [("今日と", 168), ("京都", 262)]);
        assert!(conversion.truncated);

        // Nothing is missing from a request that asked for no more.
        let conversion = converted(1, Budget { pops: 0, ..BUDGET }).unwrap();
        assert_eq!(ranking(&conversion), [("今日と", 168)]);
        assert!(!conversion.truncated);
    }
}
