// SPDX-License-Identifier: MIT
#![cfg_attr(
    not(test),
    deny(
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_types
    )
)]
//! Optional local reranking of existing conversion candidates.
//!
//! The default build contains model management, qualification and a bounded
//! background service. Inference runs only in the separate `kanade-llm-worker`
//! process, built with the `llama` feature. Input text is never logged or stored.
//!
//! Every model-specific rule belongs to a registered [`profile::Profile`]:
//! vocabulary, tokenizer overrides, prompt format, start and end token,
//! corpora and gates. A model is imported, served, scored and qualified with
//! the one profile this build registers for it.
use kanade_ipc::{Privacy, Revision};

pub mod cpu;
pub mod frame;
pub mod manager;
pub mod memory;
pub mod process;
pub mod profile;
pub mod prompt;
pub mod qualify;
pub mod service;
pub mod store;

pub use manager::Manager;
pub use service::{Poll, Rerank, Service};

/// Fixed bounds shared by the engine, the service and the worker.
pub mod limits {
    /// Left context sent to the worker, in characters. No profile uses more.
    pub const CONTEXT_CHARS: usize = 40;
    /// ASCII characters in a row, with no space between them, that make a
    /// context look like it holds a credential. No word is that long.
    pub const UNBROKEN_ASCII: usize = 32;
    pub const READING_CHARS: usize = 64;
    pub const CANDIDATES: usize = 9;
    /// Full-sentence pool, shortlisted before neural scoring.
    pub const SENTENCE_POOL: usize = 96;
    pub const CANDIDATE_CHARS: usize = 32;
    /// Unfocused segments before or after the focused one, in characters.
    pub const SURROUND_CHARS: usize = 64;
    /// Upper bound of any text field on the worker pipe.
    pub const TEXT_BYTES: usize = 256;
    pub const PROMPT_TOKENS: usize = 192;
    pub const CONTINUATION_TOKENS: usize = 112;
    pub const CONTEXT_TOKENS: u32 = 320;
    pub const THREADS: u8 = 4;
    /// Inference budget enforced inside the worker.
    pub const BUDGET_MS: u32 = 500;
    /// The parent kills a worker that has not answered by this time.
    pub const HARD_TIMEOUT_MS: u64 = 900;
    /// A result older than this is never applied to a displayed candidate list.
    pub const RESULT_TTL_MS: u64 = 700;
    pub const QUEUE: usize = 2;
    pub const CACHE: usize = 32;
    /// Segments of one searched window.
    pub const SEARCH_SEGMENTS: usize = 8;
    /// Spellings of one segment that a search reads, the displayed one first.
    pub const SEARCH_CHOICES: usize = 64;
    /// Spellings that replace a run of segments in one search.
    pub const SEARCH_SPANS: usize = 16;
    /// Paths that a search returns, the displayed one first.
    pub const SEARCH_PATHS: usize = 9;
}

/// Marks a step of a [`Path`] that took a [`Span`]; the other bits are its index.
pub const SPAN_STEP: u16 = 0x8000;

/// A spelling that replaces the segments `first..end` of a [`Lattice`], as a
/// number read across them or another division of their reading does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub first: u8,
    pub end: u8,
    pub text: String,
}

/// One window of a conversion with every spelling the search may combine.
/// The worker finds the likeliest combinations itself, sharing what they have
/// in common, instead of scoring combinations that the engine lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lattice {
    /// Trailing document context. Empty where the window begins a field.
    pub context: String,
    /// Katakana reading of the window.
    pub reading: String,
    /// Spellings of each segment in dictionary order, the displayed one first.
    pub segments: Vec<Vec<String>>,
    pub spans: Vec<Span>,
}
impl Lattice {
    /// The text that the window displays.
    pub fn shown(&self) -> String {
        self.segments
            .iter()
            .filter_map(|choices| choices.first().map(String::as_str))
            .collect()
    }
    pub fn valid(&self) -> bool {
        let chars = |s: &str| s.chars().count();
        let clean = |s: &str| !s.chars().any(char::is_control);
        let spelling = |s: &str| {
            (1..=limits::CANDIDATE_CHARS).contains(&chars(s))
                && clean(s)
                && s.len() <= limits::TEXT_BYTES
        };
        chars(&self.context) <= limits::CONTEXT_CHARS
            && clean(&self.context)
            && self.context.len() <= limits::TEXT_BYTES
            && (2..=limits::READING_CHARS).contains(&chars(&self.reading))
            && self
                .reading
                .chars()
                .all(|c| matches!(c, 'ァ'..='ヺ' | 'ー'))
            && (1..=limits::SEARCH_SEGMENTS).contains(&self.segments.len())
            && self.segments.iter().all(|choices| {
                (1..=limits::SEARCH_CHOICES).contains(&choices.len())
                    && choices
                        .iter()
                        .enumerate()
                        .all(|(index, value)| spelling(value) && !choices[..index].contains(value))
            })
            && chars(&self.shown()) <= limits::CANDIDATE_CHARS
            && self.spans.len() <= limits::SEARCH_SPANS
            && self.spans.iter().all(|span| {
                span.first < span.end
                    && usize::from(span.end) <= self.segments.len()
                    && spelling(&span.text)
            })
    }
}

impl Lattice {
    /// The spellings that a path takes, in order. `None` unless its steps
    /// lead from the first segment to the last through spellings of this
    /// lattice.
    pub fn spellings(&self, path: &Path) -> Option<Vec<&str>> {
        let mut at = 0;
        let mut taken = Vec::with_capacity(path.steps.len());
        for step in &path.steps {
            let index = usize::from(step & !SPAN_STEP);
            if step & SPAN_STEP == 0 {
                taken.push(self.segments.get(at)?.get(index)?.as_str());
                at += 1;
            } else {
                let span = self.spans.get(index)?;
                if usize::from(span.first) != at {
                    return None;
                }
                taken.push(span.text.as_str());
                at = usize::from(span.end);
            }
        }
        (at == self.segments.len()).then_some(taken)
    }
    /// Whether a path is made of spellings of this lattice, with nothing
    /// added to them but middle dots between katakana. The katakana before a
    /// dot at the beginning is the end of the context. A worker cannot have
    /// anything else displayed.
    pub fn admits(&self, path: &Path) -> bool {
        let Some(taken) = self.spellings(path) else {
            return false;
        };
        let katakana = |c: Option<char>| c.is_some_and(|c| matches!(c, 'ァ'..='ヺ' | 'ー'));
        let spelled: Vec<char> = taken.concat().chars().collect();
        let (mut at, mut dotted) = (0, false);
        for c in path.text.chars() {
            if spelled.get(at) == Some(&c) {
                at += 1;
                dotted = false;
                continue;
            }
            let before = match at.checked_sub(1) {
                Some(index) => spelled.get(index).copied(),
                None => self.context.chars().last(),
            };
            if c != '・' || dotted || !katakana(before) || !katakana(spelled.get(at).copied()) {
                return false;
            }
            dotted = true;
        }
        at == spelled.len()
    }
    /// Whether these are the paths of a search of this lattice: the displayed
    /// text first, as it is, and no text twice.
    pub fn answered_by(&self, paths: &[Path]) -> bool {
        paths.first().is_some_and(|shown| {
            shown.text == self.shown() && shown.steps.iter().all(|step| *step == 0)
        }) && paths.len() <= limits::SEARCH_PATHS
            && paths.iter().enumerate().all(|(index, path)| {
                self.admits(path) && !paths[..index].iter().any(|other| other.text == path.text)
            })
    }
}

/// One combination that a search found. `steps` names, for each spelling
/// taken in order, its place among the segment's spellings, or a span with
/// [`SPAN_STEP`]. `text` can hold middle dots that no spelling carries.
#[derive(Clone, Debug, PartialEq)]
pub struct Path {
    pub score: f32,
    pub text: String,
    pub steps: Vec<u16>,
}

/// One reranking request. All fields are bounded and free of control
/// characters. Markers, space handling and reading script are applied by the
/// active profile in the worker; a job carries plain text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    /// Trailing document context. A composition prefix also supplies context.
    pub context: String,
    /// Katakana reading of the whole composition.
    pub reading: String,
    /// Displayed surface before and after the focused segment.
    pub prefix: String,
    pub suffix: String,
    /// Alternative surfaces of the focused segment, in display order.
    pub candidates: Vec<String>,
}
impl Job {
    pub fn valid(&self) -> bool {
        self.valid_for(false)
    }
    pub fn valid_for(&self, sentence: bool) -> bool {
        let limit = if sentence
            && !self.context.is_empty()
            && self.prefix.is_empty()
            && self.suffix.is_empty()
        {
            limits::SENTENCE_POOL
        } else {
            limits::CANDIDATES
        };
        let chars = |s: &str| s.chars().count();
        let clean = |s: &str| !s.chars().any(char::is_control);
        (!self.context.is_empty() || !self.prefix.trim().is_empty())
            && chars(&self.context) <= limits::CONTEXT_CHARS
            && clean(&self.context)
            && (2..=limits::READING_CHARS).contains(&chars(&self.reading))
            && self
                .reading
                .chars()
                .all(|c| matches!(c, 'ァ'..='ヺ' | 'ー'))
            && chars(&self.prefix) <= limits::SURROUND_CHARS
            && chars(&self.suffix) <= limits::SURROUND_CHARS
            && clean(&self.prefix)
            && clean(&self.suffix)
            && (2..=limit).contains(&self.candidates.len())
            && self.candidates.iter().enumerate().all(|(index, value)| {
                (1..=limits::CANDIDATE_CHARS).contains(&chars(value))
                    && clean(value)
                    && !self.candidates[..index].contains(value)
            })
            && [&self.context, &self.reading, &self.prefix, &self.suffix]
                .into_iter()
                .chain(&self.candidates)
                .all(|s| s.len() <= limits::TEXT_BYTES)
    }
}

/// The engine's default location: next to its own executable.
pub fn default_worker() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("KANADE_LLM_WORKER") {
        return path.into();
    }
    let name = if cfg!(windows) {
        "kanade-llm-worker.exe"
    } else {
        "kanade-llm-worker"
    };
    std::env::current_exe()
        .map(|exe| exe.with_file_name(name))
        .unwrap_or_else(|_| name.into())
}

/// A reading is sent only from a normal context, before any manual selection.
pub fn eligible(privacy: Privacy, reading: &str, manually_selected: bool) -> bool {
    privacy == Privacy::Normal
        && !manually_selected
        && (2..=limits::READING_CHARS).contains(&reading.chars().count())
        && reading
            .chars()
            .all(|c| matches!(c, 'ぁ'..='ゖ'|'ァ'..='ヺ'|'ー'))
}
pub fn current_result(request: Revision, current: Revision, manually_selected: bool) -> bool {
    request == current && !manually_selected
}
/// Rejects text that looks like an address, a path, a URL or a credential:
/// text with `@`, `/`, `\` or `:`, and text with [`limits::UNBROKEN_ASCII`]
/// ASCII characters in a row. Japanese is written without spaces, so such a
/// run counts wherever it stands, also directly between kana or kanji.
pub fn safe_context(text: &str) -> bool {
    !text.contains(['@', '/', '\\', ':'])
        && !text
            .split(|c: char| !c.is_ascii_graphic())
            .any(|run| run.len() >= limits::UNBROKEN_ASCII)
}
/// Builds the bounded left context. It is empty when nothing may be sent,
/// and the conversion is then scored as at the beginning of a field: from
/// its reading alone.
///
/// Only the returned window leaves the engine thread, so the safety check
/// covers that window plus the text it may have been cut from. Where that
/// text fails, no part of it is sent. Writing without spaces does not show
/// where an address or a path ends, and the value of a label stands after
/// it, so the text behind the offending part is not taken either.
pub fn context_window(preceding: &str) -> String {
    // Count from the caret. Dropped line breaks must not push a rejected
    // character out of the safety check, even across a long pasted document.
    let tail = |text: &str, limit| {
        text.char_indices()
            .rev()
            .filter(|(_, c)| !matches!(c, '\n' | '\r'))
            .nth(limit)
            .map_or(0, |(start, c)| start + c.len_utf8())
    };
    // Examine as much again as is sent: an unbroken run that reaches into
    // the window from further back shows at least `CONTEXT_CHARS + 1`
    // characters here, which is more than `UNBROKEN_ASCII`.
    let suffix = &preceding[tail(preceding, limits::CONTEXT_CHARS * 2)..];
    let normalized;
    let examined = if suffix.contains(['\r', '\n']) {
        normalized = suffix.replace(['\r', '\n'], "");
        normalized.as_str()
    } else {
        suffix
    };
    if !safe_context(examined) || examined.chars().any(char::is_control) {
        return String::new();
    }
    let window = &examined[tail(examined, limits::CONTEXT_CHARS)..];
    if window.trim_matches([' ', '\u{3000}']).is_empty() {
        return String::new();
    }
    window.to_owned()
}
pub fn katakana(reading: &str) -> String {
    reading
        .chars()
        .map(|c| match c {
            'ぁ'..='ゖ' => char::from_u32(c as u32 + 0x60).unwrap_or(c),
            _ => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_stale_and_sensitive_requests_are_rejected() {
        assert!(!eligible(Privacy::Private, "にほん", false));
        assert!(!eligible(Privacy::Unknown, "にほん", false));
        assert!(!eligible(Privacy::Password, "にほん", false));
        assert!(!eligible(Privacy::Normal, "にほん", true));
        assert!(!eligible(Privacy::Normal, "に", false));
        assert!(!eligible(Privacy::Normal, "にほん1", false));
        assert!(eligible(Privacy::Normal, "にほん", false));
        assert!(!safe_context("https://example.com/"));
        assert!(!safe_context("you@example.com"));
        assert!(!current_result(
            Revision {
                connection: 1,
                context: 1,
                composition: 1
            },
            Revision {
                connection: 1,
                context: 2,
                composition: 1
            },
            false
        ));
    }
    #[test]
    fn context_window_is_bounded_and_fails_closed() {
        assert_eq!(context_window(""), "");
        assert_eq!(context_window("  \n "), "");
        assert_eq!(context_window("\u{3000} \r\n"), "");
        assert_eq!(context_window("see https://example.com/ あ"), "");
        assert_eq!(context_window("you@example.com へ"), "");
        assert_eq!(context_window("あ\u{7}い"), "");
        assert_eq!(context_window("\t字下げした行を"), "");
        let long = "あ".repeat(100) + "今日は\nいい 天気";
        let window = context_window(&long);
        assert_eq!(window.chars().count(), limits::CONTEXT_CHARS);
        // Spaces are left to the profile; the model sees what it saw before.
        assert!(window.ends_with("今日はいい 天気"));
        assert!(
            profile::CATALOG[0]
                .profile
                .prompt
                .normalize(&window)
                .ends_with("今日はいい\u{3000}天気")
        );
        // A long credential-like token is refused even when only its tail would be sent.
        let token = "a".repeat(60);
        assert_eq!(context_window(&format!("鍵 {token}")), "");
    }
    #[test]
    fn context_limits_count_scalars_after_line_break_removal() {
        let visible = "春😀".repeat(limits::CONTEXT_CHARS / 2);
        let left = "字\r\n".repeat(limits::CONTEXT_CHARS - 1);
        let prefix = "長い前置き".repeat(300);
        assert_eq!(context_window(&format!("{prefix}@{left}{visible}")), "");
        assert_eq!(
            context_window(&format!("{prefix}@字{left}{visible}")),
            visible
        );
        let run = "a\r\n".repeat(limits::UNBROKEN_ASCII);
        assert_eq!(context_window(&format!("{prefix}{run}{visible}")), "");
        assert_eq!(context_window(&format!("{prefix}{visible}\r\n")), visible);
    }
    #[test]
    fn nothing_behind_an_unsafe_part_is_sent_either() {
        // Where an address, a path or the value of a label ends cannot be
        // told, so the text that follows is no context.
        for preceding in [
            "明日の10:30に駅で",
            "2026/11/29の会議は",
            "時速60km/hで",
            "password: hunter2 を",
            "password:\r\n  hunter2 を",
            "C:\\資料\\見積、改訂版.xlsxを開いて",
            "https://ja.example.org/wiki/東京都 を参照して、次に",
            "// 設定を読み込んで",
            "@yamada さん、資料を",
        ] {
            assert_eq!(context_window(preceding), "", "{preceding}");
        }
        // The part is looked for in as much text again as is sent.
        let far = |gap: usize| format!("注:{}", "あ".repeat(gap));
        let sent = limits::CONTEXT_CHARS;
        for gap in [0, sent - 1, sent, sent + 1, 2 * sent - 1] {
            assert_eq!(context_window(&far(gap)), "", "{gap}");
        }
        assert_eq!(context_window(&far(2 * sent)), "あ".repeat(sent));
        // Wide forms are ordinary Japanese punctuation.
        assert_eq!(context_window("注：これは"), "注：これは");
    }
    #[test]
    fn a_long_unbroken_ascii_run_is_a_credential_wherever_it_stands() {
        let run = |length: usize| "k".repeat(length);
        let edge = limits::UNBROKEN_ASCII;
        // Japanese is written without spaces around such a run.
        let beside = |length: usize| format!("トークンは{}です", run(length));
        assert_eq!(context_window(&beside(edge - 1)), beside(edge - 1));
        assert_eq!(context_window(&beside(edge)), "");
        assert_eq!(context_window(&beside(edge + 1)), "");
        // Signs that a key or an encoded value holds do not break the run.
        for sign in ['_', '-', '=', '+', '.', '~', '%'] {
            let key = format!("{}{sign}{}", run(edge / 2), run(edge / 2));
            assert_eq!(context_window(&format!("鍵は{key}です")), "", "{sign}");
        }
        // A space does, and so do kana.
        let words = format!("{} {}", run(edge - 1), run(edge - 1));
        assert_eq!(
            context_window(&words),
            &words[words.len() - limits::CONTEXT_CHARS..]
        );
        // A run that reaches into the window from further back shows more
        // than the limit of itself, however long it is.
        for length in [edge, 2 * limits::CONTEXT_CHARS, 300] {
            for tail in [0, 1, limits::CONTEXT_CHARS - 1] {
                let text = format!("{}{}", run(length), "あ".repeat(tail));
                assert_eq!(context_window(&text), "", "{length} {tail}");
            }
        }
        // Behind the window it is not sent, and nothing else is refused for it.
        let behind = format!("{}{}", run(edge - 1), "あ".repeat(limits::CONTEXT_CHARS));
        assert_eq!(context_window(&behind), "あ".repeat(limits::CONTEXT_CHARS));
    }
    #[test]
    fn a_context_is_sent_as_before_or_not_at_all() {
        // What the window is cut from, and the rule that this one replaced.
        // That rule refused the whole conversion where it sent no context.
        fn examined(preceding: &str) -> String {
            let normalized: Vec<char> = preceding
                .chars()
                .filter(|c| !matches!(c, '\n' | '\r'))
                .collect();
            let start = normalized.len().saturating_sub(limits::CONTEXT_CHARS * 2);
            normalized[start..].iter().collect()
        }
        fn former(preceding: &str) -> Option<String> {
            let examined = examined(preceding);
            let safe = !examined.contains(['@', '/', '\\', ':'])
                && !examined.split_whitespace().any(|s| {
                    s.len() >= 32
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'='))
                });
            if !safe || examined.chars().any(char::is_control) {
                return None;
            }
            let total = examined.chars().count();
            let window: String = examined
                .chars()
                .skip(total.saturating_sub(limits::CONTEXT_CHARS))
                .collect();
            (!window.trim_matches([' ', '\u{3000}']).is_empty()).then_some(window)
        }
        // Every text of up to four of these pieces in a row.
        let key = "k".repeat(limits::UNBROKEN_ASCII);
        let dotted = format!("{}.{}", &key[..16], &key[..16]);
        let wide = "あ".repeat(limits::CONTEXT_CHARS);
        let pieces = [
            "今日は",
            "天気がいい。",
            " ",
            "\u{3000}",
            "\n",
            "\t",
            "10:30",
            "km/h",
            "you@example.com",
            "C:\\",
            "abc",
            &key,
            &dotted,
            &wide,
        ];
        let mut texts = vec![String::new()];
        let mut last = texts.clone();
        for _ in 0..4 {
            last = last
                .iter()
                .flat_map(|text| pieces.iter().map(move |piece| format!("{text}{piece}")))
                .collect();
            texts.extend(last.iter().cloned());
        }
        let mut stricter = 0;
        for text in &texts {
            let (now, before) = (context_window(text), former(text));
            match before {
                // What was refused is not sent now.
                None => assert_eq!(now, "", "{text:?}"),
                // What was sent is sent unchanged. The one exception is a
                // text with an unbroken run that the former rule let pass:
                // beside kana, or with a sign in it.
                Some(_) if now.is_empty() => {
                    assert!(!safe_context(&examined(text)), "{text:?}");
                    stricter += 1;
                }
                Some(window) => assert_eq!(now, window, "{text:?}"),
            }
        }
        assert!(stricter > 0);
    }
    #[test]
    fn a_path_is_made_of_spellings_of_its_lattice_and_dots() {
        let lattice = Lattice {
            context: "決勝には".into(),
            reading: katakana("じょんすみすがひゃくにんでた"),
            segments: vec![
                vec!["ジョンスミスが".into(), "ジョン隅須が".into()],
                vec!["百".into(), "１００".into()],
                vec!["人".into(), "任".into()],
                vec!["出た".into(), "でた".into()],
            ],
            spans: vec![Span {
                first: 1,
                end: 3,
                text: "百人".into(),
            }],
        };
        assert!(lattice.valid());
        assert_eq!(lattice.shown(), "ジョンスミスが百人出た");
        let path = |text: &str, steps: &[u16]| Path {
            score: -1.0,
            text: text.into(),
            steps: steps.to_vec(),
        };
        let shown = path("ジョンスミスが百人出た", &[0, 0, 0, 0]);
        let spanned = path("ジョン・スミスが百人でた", &[0, SPAN_STEP, 1]);
        assert_eq!(
            lattice.spellings(&spanned).unwrap(),
            ["ジョンスミスが", "百人", "でた"]
        );
        assert!(lattice.admits(&shown) && lattice.admits(&spanned));
        assert!(lattice.answered_by(&[shown.clone(), spanned.clone()]));
        for bad in [
            // Another word, a step outside the lists, a span from the wrong
            // segment, and paths that end early or late.
            path("ジョンスミスが百人来た", &[0, 0, 0, 0]),
            path("ジョンスミスが百人出た", &[0, 0, 0, 2]),
            path("ジョンスミスが百人出た", &[SPAN_STEP, 0, 0]),
            path("ジョンスミスが百人出た", &[0, SPAN_STEP | 1, 0]),
            path("ジョンスミスが百人", &[0, 0, 0]),
            path("ジョンスミスが百人出た出た", &[0, 0, 0, 0, 0]),
            // A dot beside anything but katakana, and two dots in a row.
            path("ジョンスミス・が百人出た", &[0, 0, 0, 0]),
            path("ジョンスミスが・百人出た", &[0, 0, 0, 0]),
            path("・ジョンスミスが百人出た", &[0, 0, 0, 0]),
            path("ジョン・・スミスが百人出た", &[0, 0, 0, 0]),
        ] {
            assert!(!lattice.admits(&bad), "{bad:?}");
            assert!(!lattice.answered_by(&[shown.clone(), bad]));
        }
        // A dot at the beginning stands after katakana of the context.
        let mut after_name = lattice.clone();
        after_name.context = "決勝にはトム".into();
        assert!(after_name.admits(&path("・ジョンスミスが百人出た", &[0, 0, 0, 0])));
        // The displayed text comes first and unchanged, and no text twice.
        assert!(!lattice.answered_by(&[]));
        assert!(!lattice.answered_by(&[spanned.clone(), shown.clone()]));
        assert!(!lattice.answered_by(&[path("ジョン・スミスが百人出た", &[0, 0, 0, 0])]));
        assert!(!lattice.answered_by(&[shown.clone(), spanned.clone(), spanned]));
        let many = vec![shown; limits::SEARCH_PATHS + 1];
        assert!(!lattice.answered_by(&many));
    }
    #[test]
    fn job_bounds() {
        let job = Job {
            context: "今日は".into(),
            reading: katakana("こうえん"),
            prefix: String::new(),
            suffix: String::new(),
            candidates: vec!["公園".into(), "講演".into()],
        };
        assert!(job.valid());
        assert_eq!(job.reading, "コウエン");
        for edit in [
            |j: &mut Job| j.context.clear(),
            |j: &mut Job| j.context = "あ".repeat(limits::CONTEXT_CHARS + 1),
            |j: &mut Job| j.reading = "こうえん".into(),
            |j: &mut Job| j.reading = "コ".into(),
            |j: &mut Job| j.candidates.truncate(1),
            |j: &mut Job| j.candidates.push("公園".into()),
            |j: &mut Job| j.candidates.push("\u{1b}".into()),
            |j: &mut Job| j.candidates = vec!["あ".into(); limits::CANDIDATES + 1],
            |j: &mut Job| j.prefix = "あ".repeat(limits::SURROUND_CHARS + 1),
            |j: &mut Job| j.candidates.push("あ".repeat(limits::CANDIDATE_CHARS + 1)),
        ] {
            let mut bad = job.clone();
            edit(&mut bad);
            assert!(!bad.valid());
        }
    }
}
