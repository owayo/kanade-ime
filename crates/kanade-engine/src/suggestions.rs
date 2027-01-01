// SPDX-License-Identifier: MIT
use super::*;

const MAX_READING_CHARS: usize = 20;

fn reading_chars(preedit: &Preedit) -> impl Iterator<Item = char> {
    preedit.segments.iter().flat_map(|s| s.reading.chars())
}

pub(super) fn within_limit(preedit: &Preedit) -> bool {
    reading_chars(preedit).nth(MAX_READING_CHARS).is_none()
}

pub(super) fn request_for_key(snapshot: &Snapshot, key: &Key) -> bool {
    let mut chars = reading_chars(&snapshot.preedit);
    if key.text.is_empty() {
        let deleting = matches!(key.special(), SpecialKey::Backspace | SpecialKey::Delete);
        return chars
            .nth(MAX_READING_CHARS + usize::from(deleting))
            .is_none();
    }
    // Continued typing has already submitted the conversion, so the new
    // reading starts empty regardless of the length of the previous one.
    if snapshot.converting || chars.nth(MAX_READING_CHARS - 1).is_none() {
        return true;
    }
    // Pending romaji just before the caret may collapse into one kana, even
    // in the middle of the reading. Account for both ASCII and full-width pending letters.
    let mut offset = 0;
    let mut pending = 0;
    for (i, ch) in reading_chars(&snapshot.preedit).enumerate() {
        offset += ch.len_utf16() as u32;
        if offset <= snapshot.preedit.cursor_utf16 {
            pending = if ch.is_ascii_lowercase() || ('ａ'..='ｚ').contains(&ch) {
                pending + 1
            } else {
                0
            };
        }
        if pending > 8 || i + 1 - pending >= MAX_READING_CHARS {
            return false;
        }
    }
    true
}

pub(super) enum Action {
    Highlight(usize),
    Dismiss,
    Submit(usize),
}

pub(super) fn action(session: &Session, key: &Key) -> Option<Action> {
    if !session.snapshot.suggesting {
        return None;
    }
    if let Some(highlighted) = session.withdrawn {
        // The list is still on display. What is meant for it, such as Enter on
        // a highlighted row, closes it and leaves the reading alone.
        let listed = action_on(1, highlighted.then_some(0), key);
        return listed.map(|_| Action::Dismiss);
    }
    let selected = session
        .suggestion_selected
        .then_some(session.selected_choice);
    action_on(session.choices.len(), selected, key)
}

/// What a key does to a list of `count` rows.
fn action_on(count: usize, selected: Option<usize>, key: &Key) -> Option<Action> {
    if count == 0 {
        return None;
    }
    match (key.special(), key.modifiers) {
        (SpecialKey::Tab | SpecialKey::Down, 0) => {
            Some(Action::Highlight(selected.map_or(0, |i| (i + 1) % count)))
        }
        (SpecialKey::Tab, MOD_SHIFT) | (SpecialKey::Up, 0) => Some(Action::Highlight(
            selected.map_or(count - 1, |i| (i + count - 1) % count),
        )),
        (SpecialKey::Enter, 0) => selected.map(Action::Submit),
        (SpecialKey::Escape, 0) => Some(Action::Dismiss),
        _ => None,
    }
}

impl<C: ConversionEngine> Engine<C> {
    pub(super) fn suggestions_enabled(&self, session: &Session) -> bool {
        session.version >= SUGGESTION_VERSION
            && session.privacy == Privacy::Normal
            && session.origin.may_learn(&session.app, &self.settings)
            && self.input.suggestions.dictionary
    }

    pub(super) fn apply_suggestion(
        &mut self,
        session: &mut Session,
        action: Action,
    ) -> Result<Snapshot, Code> {
        if !matches!(action, Action::Dismiss) && !self.suggestions_enabled(session) {
            return Err(Code::Stale);
        }
        match action {
            Action::Highlight(slot) => {
                session.selected_choice = slot;
                session.suggestion_selected = true;
            }
            Action::Dismiss => {
                session.choices.clear();
                session.suggestion_selected = false;
                session.snapshot.suggesting = false;
                session.snapshot.candidates.clear();
            }
            Action::Submit(slot) => {
                let choice = session.choices.get(slot).ok_or(Code::Stale)?;
                let snapshot = self
                    .backend
                    .submit_suggestion(session.id, &choice.value)
                    .map_err(|e| match e {
                        kanade_session::Error::StaleCandidate => Code::Stale,
                        _ => Code::Unavailable,
                    })?;
                let choice = choice.clone();
                candidates::remember_selection(session, &choice);
                // A partial suggestion commits its prefix and leaves a reading.
                self.refresh_choices(session, &snapshot);
                return Ok(snapshot);
            }
        }
        let mut snapshot = session.take_displayed_snapshot();
        snapshot.consumed = true;
        Ok(snapshot)
    }
}
