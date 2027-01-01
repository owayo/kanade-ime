// SPDX-License-Identifier: MIT
//! Calendar years whose spoken number crosses conversion segments.
use super::Segment;

const DIGITS: &[(&str, u16)] = &[
    ("いち", 1),
    ("に", 2),
    ("さん", 3),
    ("よん", 4),
    ("し", 4),
    ("ご", 5),
    ("ろく", 6),
    ("なな", 7),
    ("しち", 7),
    ("はち", 8),
    ("きゅう", 9),
    ("く", 9),
];
const HUNDREDS: &[(&str, u16)] = &[
    ("ひゃく", 100),
    ("にひゃく", 200),
    ("さんびゃく", 300),
    ("よんひゃく", 400),
    ("ごひゃく", 500),
    ("ろっぴゃく", 600),
    ("ななひゃく", 700),
    ("はっぴゃく", 800),
    ("きゅうひゃく", 900),
];

fn number(root: &str) -> Option<u16> {
    let (mut rest, mut year) = root
        .strip_prefix("にせん")
        .map(|s| (s, 2000))
        .or_else(|| root.strip_prefix("せん").map(|s| (s, 1000)))?;
    if let Some((tail, h)) = HUNDREDS
        .iter()
        .find_map(|(k, h)| rest.strip_prefix(k).map(|tail| (tail, h)))
    {
        year += h;
        rest = tail;
    }
    if let Some((tens, tail)) = rest.split_once("じゅう") {
        let n = if tens.is_empty() {
            1
        } else {
            DIGITS.iter().find(|(k, n)| *k == tens && *n > 1)?.1
        };
        year += 10 * n;
        rest = tail;
    }
    let unit = match rest {
        "" => 0,
        "よ" => 4,
        v => DIGITS.iter().find(|(k, _)| *k == v)?.1,
    };
    Some(year + unit)
}

fn calendar_year(phrase: &str) -> Option<(u16, &'static str, &str)> {
    let (root, suffix) = phrase.split_once("ねん")?;
    let year = number(root)?;
    let (unit, particle) = if let Some(rest) = suffix.strip_prefix("だい") {
        ("年代", rest)
    } else if let Some(rest) = suffix.strip_prefix("ど") {
        ("年度", rest)
    } else if !year.is_multiple_of(1000) {
        ("年", suffix)
    } else {
        return None;
    };
    matches!(
        particle,
        "" | "に" | "の" | "から" | "まで" | "で" | "は" | "には" | "も"
    )
    .then_some((year, unit, particle))
}

fn extends_number(segment: &Segment) -> bool {
    matches!(
        segment.reading.as_str(),
        "じゅう" | "ひゃく" | "せん" | "まん" | "おく"
    ) || segment.value.ends_with(['万', '億', '兆'])
}

/// The displayed text with every calendar year written in digits, when that
/// changes it.
pub(super) fn surface(parts: &[Segment], context: &str) -> Option<String> {
    let spans = years(parts, context)?;
    let mut result = String::new();
    let mut at = 0;
    for (start, end, year) in &spans {
        result.extend(parts[at..*start].iter().map(|s| s.value.as_str()));
        result.push_str(year);
        at = *end;
    }
    result.extend(parts[at..].iter().map(|s| s.value.as_str()));
    Some(result)
}

/// Segment ranges that spell a calendar year, with the year in digits. `None`
/// when no range would change the text or a year is part of a larger number.
pub(super) fn years(parts: &[Segment], context: &str) -> Option<Vec<(usize, usize, String)>> {
    if parts.len() > 16 {
        return None;
    }
    let mut spans = Vec::new();
    let mut changed = false;
    let mut start = 0;
    while start < parts.len() {
        let mut best = None;
        let mut joined = String::new();
        for (offset, part) in parts[start..].iter().take(8).enumerate() {
            joined.push_str(&part.reading);
            if !joined.starts_with(['に', 'せ']) {
                break;
            }
            if let Some((year, unit, particle)) = calendar_year(&joined) {
                // に before せん and an early year is more often the first digit
                // of 20xx, attached to the previous word as a particle. Both
                // readings are then left to the scored comparison of numbers.
                if start > 0
                    && joined.starts_with("せん")
                    && (DIGITS.iter().any(|(k, _)| *k == parts[start - 1].reading)
                        || (year < 1100 && parts[start - 1].reading.ends_with('に')))
                {
                    continue;
                }
                best = Some((
                    start + offset + 1,
                    format!("{year}{unit}{particle}"),
                    unit == "年" && particle.is_empty(),
                ));
            }
        }
        if let Some((end, replacement, bare)) = best {
            let approximate = match parts[..start].last() {
                Some(s) if extends_number(s) => return None,
                Some(s) => matches!(s.reading.as_str(), "すう" | "なん" | "やく" | "およそ"),
                None => ["およそ", "凡そ", "約", "数", "何"]
                    .iter()
                    .any(|s| context.ends_with(s)),
            };
            // 韓国 and 環境 also start with the reading of 間.
            if approximate || (bare && parts.get(end).is_some_and(|s| s.value.starts_with('間'))) {
                start = end;
                continue;
            }
            let original: String = parts[start..end].iter().map(|s| s.value.as_str()).collect();
            if original.chars().any(|c| !c.is_alphanumeric() && c != 'ー') {
                return None;
            }
            changed |= original != replacement;
            spans.push((start, end, replacement));
            start = end;
        } else {
            start += 1;
        }
    }
    changed.then_some(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parts(words: &[(&str, &str)]) -> Vec<Segment> {
        words
            .iter()
            .map(|(reading, value)| Segment {
                reading: reading.to_string(),
                value: value.to_string(),
                ..Default::default()
            })
            .collect()
    }
    #[test]
    fn years_preserve_dates_and_reject_durations() {
        let s = parts(&[
            ("にせん", "二千"),
            ("きゅうねんの", "九年の"),
            ("はる", "春"),
        ]);
        assert_eq!(surface(&s, "当時は").as_deref(), Some("2009年の春"));
        assert!(surface(&s, "およそ").is_none());
        let decade = parts(&[
            ("せんきゅう", "船級"),
            ("ひゃくはちじゅう", "ひゃくはちじゅう"),
            ("ねんだいに", "年代に"),
        ]);
        assert_eq!(surface(&decade, "").as_deref(), Some("1980年代に"));
        let fiscal = parts(&[("にせん", "二戦"), ("にじゅうねんどの", "二十年度の")]);
        assert_eq!(surface(&fiscal, "").as_deref(), Some("2020年度の"));
        let korea = parts(&[
            ("にせん", "にせん"),
            ("じゅうくねん", "重九年"),
            ("かんこくで", "韓国で"),
        ]);
        assert_eq!(surface(&korea, "").as_deref(), Some("2019年韓国で"));
        let environment = parts(&[
            ("にせん", "二戦"),
            ("ごねん", "五年"),
            ("かんきょうの", "環境の"),
        ]);
        assert_eq!(surface(&environment, "").as_deref(), Some("2005年環境の"));
        assert!(
            surface(
                &parts(&[("にせん", "二千"), ("きゅうねん", "九年"), ("かん", "間")]),
                ""
            )
            .is_none()
        );
        assert!(surface(&parts(&[("にせんねん", "二千年")]), "").is_none());
        assert!(surface(&parts(&[("にせんねん", "二千年")]), "およそ").is_none());
        assert!(surface(&parts(&[("にせん", "二、千"), ("きゅうねん", "九年")]), "").is_none());
        assert!(
            surface(
                &parts(&[
                    ("いちまん", "一万"),
                    ("にせん", "二千"),
                    ("きゅうねん", "九年")
                ]),
                ""
            )
            .is_none()
        );
        assert_eq!(number("せんきゅうひゃくはちじゅうよ"), Some(1984));
        assert!(number("にせんさんさん").is_none());
    }

    #[test]
    fn durations_and_estimates_leave_other_years_intact() {
        let mixed = parts(&[
            ("やく", "約"),
            ("にせんきゅうねん", "二千九年"),
            ("まえから", "前から"),
            ("にせんごねんまで", "二千五年まで"),
            ("の", "の"),
            ("にせん", "二千"),
            ("きゅうねん", "九年"),
            ("かんの", "間の"),
            ("きろく", "記録"),
        ]);
        assert_eq!(
            surface(&mixed, "").as_deref(),
            Some("約二千九年前から2005年までの二千九年間の記録")
        );
        let estimate = parts(&[
            ("にせんきゅうねん", "二千九年"),
            ("まえと", "前と"),
            ("にせんごねん", "二千五年"),
        ]);
        assert_eq!(
            surface(&estimate, "およそ").as_deref(),
            Some("二千九年前と2005年")
        );
    }

    #[test]
    fn part_of_a_larger_number_prevents_all_year_replacements() {
        let mixed = parts(&[
            ("にせんごねんに", "二千五年に"),
            ("いちまん", "一万"),
            ("にせん", "二千"),
            ("きゅうねん", "九年"),
        ]);
        assert!(surface(&mixed, "").is_none());
    }

    #[test]
    fn a_particle_that_could_begin_the_year_leaves_it_undecided() {
        // の and 2006, or のに and 1006.
        let s = parts(&[
            ("のに", "のに"),
            ("せん", "線"),
            ("ろく", "六"),
            ("ねんど", "年度"),
        ]);
        assert!(surface(&s, "").is_none());
        // に cannot begin 1990.
        let s = parts(&[
            ("すでに", "すでに"),
            ("せん", "線"),
            ("きゅうひゃく", "九百"),
            ("きゅうじゅうねんには", "九十年には"),
        ]);
        assert_eq!(surface(&s, "").as_deref(), Some("すでに1990年には"));
    }
}
