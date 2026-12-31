//! Independent oracle for small lattices. Deliberately no prefix index,
//! pruning, priority queue or shared cost code with the production search.
use kanade_converter::{Dictionary, convert};
use std::{collections::BTreeMap, fmt::Write};

type Token = (&'static str, &'static str, usize, usize, i64);

const WORDS: &[Token] = &[
    ("あ", "亜", 1, 2, 4),
    ("あ", "阿", 2, 2, 3),
    ("あ", "亜", 2, 1, 6),
    ("い", "井", 1, 1, -2),
    ("い", "伊", 1, 2, 4),
    ("あい", "愛", 1, 1, 3),
    ("あい", "亜井", 1, 1, -3),
    ("いあ", "居合", 2, 2, 1),
    ("ああ", "嗚呼", 2, 1, 0),
    ("あいあ", "愛亜", 1, 2, 2),
];
const COST: [[i64; 3]; 3] = [[0, 2, -3], [-1, 3, -5], [6, -4, 2]];

fn enumerate(rest: &str, prev: usize, cost: i64, text: &str, best: &mut BTreeMap<String, i64>) {
    let Some(c) = rest.chars().next() else {
        let cost = cost + COST[prev][0];
        let slot = best.entry(text.to_owned()).or_insert(cost);
        *slot = (*slot).min(cost);
        return;
    };
    for &(reading, surface, left, right, word) in WORDS {
        if let Some(tail) = rest.strip_prefix(reading) {
            enumerate(
                tail,
                right,
                cost + COST[prev][left] + word,
                &format!("{text}{surface}"),
                best,
            );
        }
    }
    enumerate(
        &rest[c.len_utf8()..],
        0,
        cost + COST[prev][0] + 30_000,
        &format!("{text}{c}"),
        best,
    );
}

#[test]
fn distinct_surfaces_have_their_global_minimum_cost() {
    let mut matrix = String::from("3\n");
    for cost in COST.into_iter().flatten() {
        writeln!(matrix, "{cost}").unwrap();
    }
    let mut tsv = String::new();
    for &(key, surface, left, right, cost) in WORDS {
        writeln!(tsv, "{key}\t{left}\t{right}\t{cost}\t{surface}").unwrap();
    }
    let dictionary = Dictionary::parse(&matrix, &[&tsv]).unwrap();
    for length in 1..=4 {
        for mut bits in 0..3_usize.pow(length) {
            let input: String = (0..length)
                .map(|_| {
                    let c = ['あ', 'い', '🌱'][bits % 3];
                    bits /= 3;
                    c
                })
                .collect();
            let mut best = BTreeMap::new();
            enumerate(&input, 0, 0, "", &mut best);
            let mut expected: Vec<_> = best.values().copied().collect();
            expected.sort_unstable();
            let full = convert(&dictionary, &input, 9).unwrap();
            for limit in 1..=9 {
                let result = convert(&dictionary, &input, limit).unwrap();
                assert!(!result.truncated);
                let candidates = result.candidates;
                assert!(candidates == full.candidates[..limit.min(full.candidates.len())]);
                let costs: Vec<_> = candidates.iter().map(|c| c.cost).collect();
                assert_eq!(costs, expected[..limit.min(expected.len())]);
                for (i, c) in candidates.iter().enumerate() {
                    assert_eq!(best.get(&c.surface), Some(&c.cost));
                    assert!(
                        candidates[..i]
                            .iter()
                            .all(|prior| prior.surface != c.surface)
                    );
                    let mut offset = 0;
                    let mut surface = String::new();
                    for segment in &c.segments {
                        assert_eq!(segment.range.start, offset);
                        let part = &input[segment.range.clone()];
                        assert!(!part.is_empty());
                        if segment.unknown {
                            assert!(part == segment.surface);
                        } else {
                            assert!(
                                WORDS.iter().any(
                                    |&(key, value, ..)| key == part && value == segment.surface
                                )
                            );
                        }
                        surface.push_str(&segment.surface);
                        offset = segment.range.end;
                    }
                    assert_eq!(offset, input.len());
                    assert!(surface == c.surface);
                }
            }
        }
    }
}

#[test]
fn simultaneous_searches_do_not_share_input_or_selection() {
    let dict = Dictionary::parse(
        "1\n0\n",
        &["あ\t0\t0\t1\t阿\nあ\t0\t0\t2\t亜\nい\t0\t0\t3\t井\n"],
    )
    .unwrap();
    std::thread::scope(|scope| {
        let dictionary = &dict;
        for id in 0..32 {
            scope.spawn(move || {
                for step in 0..32 {
                    let suffix = format!("{id}-{step}");
                    let reading = format!("あい{suffix}");
                    let result = convert(dictionary, &reading, 2).unwrap();
                    assert!(!result.truncated);
                    assert_eq!(result.candidates.len(), 2);
                    assert!(result.candidates[0].surface == format!("阿井{suffix}"));
                    assert!(result.candidates[1].surface == format!("亜井{suffix}"));
                }
            });
        }
    });
}
