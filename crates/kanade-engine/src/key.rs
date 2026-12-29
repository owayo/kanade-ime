// SPDX-License-Identifier: MIT
//! Key handling after request dispatch. Observations, previews and suggestions
//! may finish a key without dispatching it to the converter.
use super::*;

fn validate_key(request: &KeyRequest) -> Result<(&Key, &Context), Code> {
    let key = request.key.as_ref().ok_or(Code::Invalid)?;
    let context = request.context.as_ref().ok_or(Code::Invalid)?;
    if key.text.len() > 32
        || key.text.contains('\0')
        || context.preceding_text.len() > MAX_CONTEXT
        || context.app.len() > MAX_APP_BYTES
        || key.modifiers > 15
        || SpecialKey::try_from(key.special).is_err()
        || (key.special != SpecialKey::None as i32 && !key.text.is_empty())
        || (key.special == SpecialKey::None as i32 && key.text.is_empty())
    {
        return Err(Code::Invalid);
    }
    Ok((key, context))
}

impl<C: ConversionEngine> Engine<C> {
    pub(super) fn process_key(
        &mut self,
        session: &mut Session,
        key: &KeyRequest,
    ) -> Result<KeyReply, Code> {
        let (input, context) = validate_key(key)?;
        if session.version < CONVERSION_KEYS_VERSION && input.special().is_conversion_key() {
            return Err(Code::Invalid);
        }
        session.check_edit(key.revision, key.event_seq)?;
        // Any new event ends a background reordering of the old list.
        refine::cancel(self.llm.as_deref(), session);
        session.live.cancel_timer();
        let same_context = self.begin_input(session, context)?;
        self.observe_input(session, input, context.surrounding_available)?;

        let was_composing = !session.snapshot.preedit.segments.is_empty();
        // A passed keypad event is only an observation, even during a
        // composition. Preserve the displayed selection and leave the
        // one physical keystroke to the application. Resolve stale
        // frontend ownership from the worker's applied settings.
        let pass_keypad = frontend::is_keypad(input)
            && (key.passed_through || !self.key_policy(was_composing, false).would_consume(input));
        let open_live = session.live == live::State::Showing
            && same_context
            && !key.passed_through
            && (frontend::is_plain_space(input)
                || (input.special() == SpecialKey::Henkan && input.modifiers == 0));
        if open_live {
            session.live = live::State::Idle;
        } else if let Some((snapshot, automatic)) = self.preview_or_suggestion(
            session,
            input,
            same_context,
            key.passed_through,
            pass_keypad,
        )? {
            return self.reply(session, key.event_seq, snapshot, automatic);
        }

        let was_converting = session.snapshot.converting && !open_live;
        let history_delete = frontend::is_history_delete(input);
        let overlay = if history_delete {
            Some(self.delete_selected_history(session, key.passed_through)?)
        } else if !key.passed_through {
            self.candidate_key(session, input)?
        } else {
            None
        };
        let navigating = overlay.is_some()
            && same_context
            && !history_delete
            && matches!(
                input.special(),
                SpecialKey::Up
                    | SpecialKey::Down
                    | SpecialKey::Space
                    | SpecialKey::Henkan
                    | SpecialKey::PageUp
                    | SpecialKey::PageDown
            );
        // Candidate navigation, digits and Enter are manual choices.
        session.manual |= overlay.is_some() && !history_delete;
        let mut snapshot = match overlay {
            Some(snapshot) => snapshot,
            // Open the live conversion without advancing or converting twice.
            None if open_live => Snapshot {
                consumed: true,
                ..session.snapshot.clone()
            },
            None => self.send_key(session, input, was_composing, key.passed_through)?,
        };
        if key.passed_through && (snapshot.consumed || snapshot.commit.is_some()) {
            return Err(Code::Unavailable);
        }
        if !history_delete {
            self.commit_punctuation(session.id, input, &mut snapshot)?;
        }

        if !was_converting && snapshot.converting && !open_live {
            session.automatic = false;
        }
        if was_converting && (input.special != SpecialKey::Enter as i32 || !input.text.is_empty()) {
            session.automatic = false;
        }
        let prefer_initial = !was_converting
            && snapshot.converting
            && !key.passed_through
            && !history_delete
            && !frontend::is_conversion_control(input)
            && input.special() != SpecialKey::Muhenkan
            && snapshot.commit.is_none();
        english::update_literal(
            &mut session.literal_spelling,
            &session.snapshot,
            &snapshot,
            input,
        );
        let reused = navigating && self.can_reuse_choices(session, &snapshot);
        if !snapshot.synthetic_preview && !reused {
            self.prepare_choices(session, &mut snapshot, prefer_initial)?;
        }
        if !snapshot.converting {
            session.manual = false;
        }

        let refinable = context.surrounding_available
            && !key.passed_through
            && snapshot.converting
            && !snapshot.synthetic_preview
            && snapshot.commit.is_none();
        let mut reply = self.reply(session, key.event_seq, snapshot, session.automatic)?;
        if !key.passed_through {
            live::schedule(&self.settings, session, input, &mut reply);
        }
        if refinable {
            self.schedule_refinement(session, &mut reply, was_converting);
        }
        Ok(reply)
    }

    fn preview_or_suggestion(
        &mut self,
        session: &mut Session,
        input: &Key,
        same_context: bool,
        passed: bool,
        pass_keypad: bool,
    ) -> Result<Option<(Snapshot, bool)>, Code> {
        if session.live == live::State::Showing {
            return self.edit_live(session, input, same_context, passed || pass_keypad);
        }
        // Only Kanade knows the displayed order and page size. A reading,
        // a suggestion list or a single page has nowhere to move.
        if input.special().is_conversion_key() {
            let composing = !session.snapshot.preedit.segments.is_empty();
            let can_page = session.displayed_page_size != 0
                && session.choices.len() > session.displayed_page_size;
            if passed || !composing || (input.special().is_page_key() && !can_page) {
                let snapshot = Snapshot {
                    consumed: composing && !passed,
                    ..session.snapshot.clone()
                };
                return Ok(Some((snapshot, session.automatic)));
            }
        }
        if pass_keypad || (same_context && passed && session.snapshot.synthetic_preview) {
            // Only Kanade knows the preview. Asking Mozc about a shortcut
            // would restore the worker's underlying candidate instead.
            return Ok(Some((
                Snapshot {
                    consumed: false,
                    ..session.snapshot.clone()
                },
                session.automatic,
            )));
        }
        if !passed && let Some(action) = suggestions::action(session, input) {
            return Ok(Some((self.apply_suggestion(session, action)?, false)));
        }
        Ok(None)
    }

    fn send_key(
        &mut self,
        session: &mut Session,
        input: &Key,
        was_composing: bool,
        passed: bool,
    ) -> Result<Snapshot, Code> {
        // An idle halfwidth Space belongs to the application.
        if !was_composing
            && (passed || (frontend::is_plain_space(input) && !self.input.fullwidth_idle_space()))
        {
            return Ok(Snapshot::default());
        }
        let snapshot = self.dispatch_key(session, input, &session.preceding)?;
        // Segment movement/resizing and cancellation end a synthetic preview.
        session.preview_base = None;
        Ok(snapshot)
    }

    fn commit_punctuation(
        &mut self,
        id: SessionId,
        input: &Key,
        snapshot: &mut Snapshot,
    ) -> Result<(), Code> {
        if !self.settings.punctuation_commit
            || self.configured_keypad(input)
            || snapshot.commit.as_ref().is_some_and(|c| !c.synthetic)
            || snapshot.converting
        {
            return Ok(());
        }
        let value = surface(&snapshot.preedit);
        let mut chars = value.chars().rev();
        // Use the worker's applied punctuation while a settings change waits.
        let marks = self.input.punctuation.marks();
        if chars
            .next()
            .is_some_and(|c| marks.contains(&c) || matches!(c, '？' | '！' | '?' | '!'))
            && !chars.next().is_some_and(char::is_numeric)
            && snapshot.preedit.cursor_utf16 == utf16_len(&value)
        {
            let prefix = snapshot.commit.take();
            *snapshot = self.backend.submit(id).map_err(|_| Code::Unavailable)?;
            if let Some(prefix) = prefix {
                snapshot.commit = Some(candidates::append_commit(prefix, snapshot.commit.take()));
            }
        }
        Ok(())
    }

    fn observe_input(
        &mut self,
        session: &mut Session,
        input: &Key,
        surrounding_available: bool,
    ) -> Result<(), Code> {
        if session.privacy != Privacy::Normal {
            session.detector.cancel();
            session.visible = None;
            return Ok(());
        }
        if !surrounding_available {
            self.observe_weak_deletion(session, input);
            return Ok(());
        }
        if self.input.suggestions.history
            && self.settings.use_history_suggest
            && !input.text.is_empty()
            && session.snapshot.preedit.segments.is_empty()
            && let Some(visible) = session.visible.as_mut()
            && !visible.deleting
            && let Some(reading) = visible.history_reading.as_deref()
            && visible.remaining_in(&session.preceding) == Some(visible.remaining)
        {
            self.backend
                .add_history(reading, &visible.value)
                .map_err(|_| Code::Unavailable)?;
            visible.history_reading = None;
        }
        self.observe_deletion(session, input);
        Ok(())
    }

    fn observe_deletion(&self, session: &mut Session, key: &Key) {
        let Some(visible) = session.visible.as_mut() else {
            return;
        };
        let backspace = key.special == SpecialKey::Backspace as i32;
        if visible.deleting || backspace {
            // The first Backspace must still be at the acknowledged commit.
            // Subsequent observations may keep or shorten it, never extend it.
            let Some(remaining) = visible
                .remaining_in(&session.preceding)
                .filter(|&n| n == visible.remaining || (visible.deleting && n < visible.remaining))
            else {
                session.detector.cancel();
                session.visible = None;
                return;
            };
            if remaining < visible.remaining {
                session.detector.deletion(
                    session.revision.context,
                    remaining,
                    Evidence::Strong,
                    self.started.elapsed().as_millis() as u64,
                );
                visible.remaining = remaining;
                if let Some(learning) = &self.learning {
                    learning.undo(visible.receipt);
                }
            }
        }
        if backspace {
            visible.deleting = true;
        } else if (key.text.is_empty() && session.snapshot.preedit.segments.is_empty())
            || key.modifiers & (MOD_CONTROL | MOD_ALT | MOD_META) != 0
        {
            session.detector.cancel();
            session.visible = None;
        }
    }

    fn observe_weak_deletion(&self, session: &mut Session, key: &Key) {
        let composing = !session.snapshot.preedit.segments.is_empty();
        if key.modifiers != 0
            || (!composing && key.text.is_empty() && key.special != SpecialKey::Backspace as i32)
        {
            session.detector.cancel();
            session.visible = None;
            return;
        }
        let Some(visible) = session.visible.as_mut() else {
            return;
        };
        if key.special == SpecialKey::Backspace as i32 && !composing {
            if visible.remaining == 0
                || !visible
                    .value
                    .chars()
                    .all(|c| matches!(c,'ぁ'..='ゖ'|'ァ'..='ヶ'|'一'..='龯'))
            {
                session.detector.cancel();
                session.visible = None;
                return;
            }
            visible.remaining -= 1;
            visible.deleting = true;
            let receipt = session.detector.deletion(
                session.revision.context,
                visible.remaining,
                Evidence::Weak,
                self.started.elapsed().as_millis() as u64,
            );
            if let Some(receipt) = receipt
                && let Some(learning) = &self.learning
            {
                learning.undo(receipt);
            }
        }
    }
}
