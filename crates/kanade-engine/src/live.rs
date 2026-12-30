// SPDX-License-Identifier: MIT
//! A live spelling is marked text. Only explicit conversion exposes candidate
//! shortcuts, and the next edit always starts from the original composer.
use super::*;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum State {
    Idle,
    Waiting(Instant),
    Showing,
}

impl State {
    /// A timer delayed by a stalled host must not change the spelling long
    /// after the user has stopped typing. Discard it after one IPC deadline.
    pub(super) fn due(self, now: Instant) -> bool {
        matches!(self, Self::Waiting(due)
            if now.checked_duration_since(due).is_some_and(|late| late <= KEY_TIMEOUT))
    }

    pub(super) fn cancel_timer(&mut self) {
        if matches!(self, Self::Waiting(_)) {
            *self = Self::Idle;
        }
    }
}

fn eligible(preedit: &Preedit, minimum: u32) -> bool {
    // Do not convert a pending roman consonant, a literal, a transliteration,
    // or the prefix of a reading being edited in the middle.
    let mut count = 0;
    let mut core = 0;
    for segment in &preedit.segments {
        if segment.reading != segment.value {
            return false;
        }
        for ch in segment.reading.chars() {
            if !matches!(ch, 'ぁ'..='ゖ' | 'ー') || count >= 96 || (count == 0 && ch == 'ー') {
                return false;
            }
            count += 1;
            if ch != 'ー' {
                core = count;
            }
        }
    }
    // A decorative tail must not turn a single interjection into a word.
    core >= minimum && count == preedit.cursor_utf16
}

pub(super) fn schedule(
    config: &config::Config,
    session: &mut Session,
    key: &Key,
    reply: &mut KeyReply,
) {
    if !config.live_conversion
        || session.version < LIVE_VERSION
        || session.privacy != Privacy::Normal
        || !reply.consumed
        || reply.commit.is_some()
        || key.text.is_empty()
        || key.modifiers != 0
        || session.snapshot.converting
        || !eligible(&session.snapshot.preedit, config.live_min_chars)
    {
        return;
    }
    let page = reply.candidates.get_or_insert_with(|| CandidatePage {
        candidate_revision: session.candidate_revision,
        ..Default::default()
    });
    page.live_delay_ms = config.live_delay_ms;
    session.live =
        State::Waiting(Instant::now() + Duration::from_millis(config.live_delay_ms.into()));
}

fn special(key: SpecialKey) -> Key {
    Key {
        special: key as i32,
        ..Default::default()
    }
}

impl<C: ConversionEngine> Engine<C> {
    /// Called once by the focused frontend after the reading's ACK. The caller
    /// has matched both revisions and the next event sequence.
    pub(super) fn preview_live(
        &mut self,
        session: &mut Session,
        seq: u64,
    ) -> Result<KeyReply, Code> {
        session.live = State::Idle;
        // Another session may have changed the worker's global privacy mode.
        self.backend
            .set_privacy(session.privacy)
            .map_err(|_| Code::Unavailable)?;
        let mut snapshot = self
            .backend
            .key_with_suggestions(
                session.id,
                &special(SpecialKey::Space),
                &session.preceding,
                false,
            )
            .map_err(|_| Code::Unavailable)?;
        session.automatic = false;
        let original = reading(&session.snapshot.preedit);
        let valid = |s: &Snapshot| {
            s.commit.is_none() && s.consumed && s.converting && reading(&s.preedit) == original
        };
        if self.learning.is_some() && valid(&snapshot) {
            self.prepare_live(session, &mut snapshot, &original)?;
        }
        // A timer may never insert text, even if a backend violates the
        // conversion contract. Hold the last acknowledged reading on failure.
        if !valid(&snapshot) {
            if snapshot.undo_mozc_commit {
                let _ = self.backend.undo_learning(session.id);
            }
            return Err(Code::Unavailable);
        }
        snapshot.preedit.cursor_utf16 = snapshot
            .preedit
            .segments
            .iter()
            .map(|s| utf16_len(&s.value))
            .sum();
        session.choices.clear();
        session.selected_choice = 0;
        session.suggestion_selected = false;
        session.live = State::Showing;
        self.reply(session, seq, snapshot, true)
    }

    fn live_punctuation(&self, input: &Key, preedit: &Preedit) -> Option<char> {
        let marks = self.punctuation_marks(input)?;
        if input.modifiers & !MOD_SHIFT != 0 {
            return None;
        }
        let mark = match input.text.parse::<char>().ok()? {
            ',' => marks[0],
            '.' => marks[1],
            '?' | '？' => '？',
            '!' | '！' => '！',
            ch if marks.contains(&ch) => ch,
            _ => return None,
        };
        let last = preedit
            .segments
            .iter()
            .rev()
            .find_map(|s| s.value.chars().next_back());
        (!last.is_some_and(char::is_numeric)).then_some(mark)
    }

    pub(super) fn edit_live(
        &mut self,
        session: &mut Session,
        input: &Key,
        same_context: bool,
        passed: bool,
    ) -> Result<Option<(Snapshot, bool)>, Code> {
        // Disabling the timer must not change what Enter submits for an
        // already acknowledged preview. A privacy or app change ends it.
        let accept = same_context && session.privacy == Privacy::Normal;
        let paging = input.special().is_page_key();
        if accept && (passed || paging || frontend::is_history_delete(input)) {
            return Ok(Some((
                Snapshot {
                    consumed: !passed,
                    ..session.take_displayed_snapshot()
                },
                false,
            )));
        }
        session.live = State::Idle;
        session.automatic = false;
        session.frozen = None;
        session.date_candidates = None;
        let enter =
            input.special() == SpecialKey::Enter && matches!(input.modifiers, 0 | MOD_CONTROL);
        let mark = self.live_punctuation(input, &session.snapshot.preedit);
        if accept && (enter || mark.is_some()) {
            let mut submitted = self
                .backend
                .submit(session.id)
                .map_err(|_| Code::Unavailable)?;
            if !submitted.consumed
                || submitted
                    .commit
                    .as_ref()
                    .is_none_or(|c| c.value != surface(&session.snapshot.preedit))
                || !submitted.preedit.segments.is_empty()
            {
                if submitted.undo_mozc_commit {
                    let _ = self.backend.undo_learning(session.id);
                }
                return Err(Code::Unavailable);
            }
            // 句読点を別に確定すると、文書が編集を拒否したときに Mozc が
            // 取り消せるのは句読点だけになる。表示語の確定に記号を添えて返す。
            if let (Some(commit), Some(mark)) = (&mut submitted.commit, mark) {
                commit.value.push(mark);
                commit.reading.push(mark);
            }
            return Ok(Some((submitted, true)));
        }
        // Cancel conversion inside Mozc before dispatching the physical key.
        // This preserves the romaji composer, including F9/F10 spelling, and
        // prevents digits or subsequent typing from submitting a hidden row.
        let mut base = self
            .backend
            .key_with_suggestions(session.id, &special(SpecialKey::Escape), "", false)
            .map_err(|_| Code::Unavailable)?;
        let original = reading(&session.snapshot.preedit);
        if !base.consumed
            || base.commit.is_some()
            || base.converting
            || reading(&base.preedit) != original
            || surface(&base.preedit) != original
            || base.preedit.cursor_utf16 != utf16_len(&original)
        {
            if base.undo_mozc_commit {
                let _ = self.backend.undo_learning(session.id);
            }
            return Err(Code::Unavailable);
        }
        base.suggesting = false;
        base.candidates.clear();
        if passed || paging || *input == special(SpecialKey::Escape) {
            base.consumed = !passed;
            return Ok(Some((base, false)));
        }
        session.snapshot = base;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_late_and_cancelled_timers_cannot_convert() {
        let now = Instant::now();
        let mut timer = State::Waiting(now + Duration::from_millis(300));
        assert!(!timer.due(now));
        assert!(timer.due(now + Duration::from_millis(300)));
        assert!(!timer.due(now + Duration::from_secs(3)));
        timer.cancel_timer();
        assert!(!timer.due(now + Duration::from_millis(301)));
    }
}
