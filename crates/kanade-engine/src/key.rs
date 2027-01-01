// SPDX-License-Identifier: MIT
//! Key handling after request dispatch. Observations, previews and suggestions
//! may finish a key without dispatching it to the converter.
use super::*;

impl Session {
    // reply まで直前の文節位置を保持し、一覧は複製せずに引き継ぐ。
    pub(super) fn take_displayed_snapshot(&mut self) -> Snapshot {
        let candidates = std::mem::take(&mut self.snapshot.candidates);
        Snapshot {
            candidates,
            ..self.snapshot.clone()
        }
    }
}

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
        // Shift + Enter commits like Enter. The backend would commit what it
        // holds itself, and the text can show another candidate.
        let unshifted;
        let input = if was_composing
            && input.special() == SpecialKey::Enter
            && input.modifiers == MOD_SHIFT
        {
            unshifted = Key {
                modifiers: 0,
                ..input.clone()
            };
            &unshifted
        } else {
            input
        };
        // Resolve stale keypad ownership from the worker's applied settings.
        let passed = key.passed_through
            || (frontend::is_keypad(input)
                && !self.key_policy(was_composing, false).would_consume(input));
        let live_preview = session.live == live::State::Showing && same_context;
        let open_live = live_preview
            && !passed
            && (frontend::is_plain_space(input)
                || (input.special() == SpecialKey::Henkan && input.modifiers == 0));
        if open_live {
            session.live = live::State::Idle;
            if session.snapshot.synthetic_preview {
                return self.open_live_sentence(session, key.event_seq);
            }
        } else if let Some((snapshot, automatic)) =
            self.preview_or_suggestion(session, input, same_context, passed)?
        {
            return self.reply(session, key.event_seq, snapshot, automatic);
        }

        let was_converting = session.snapshot.converting && !open_live;
        let withdrawn = self.displays_withdrawn(session);
        let history_delete = frontend::is_history_delete(input);
        let overlay = if history_delete {
            Some(self.delete_selected_history(session, key.passed_through)?)
        } else {
            self.candidate_key(session, input)?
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
                ..session.take_displayed_snapshot()
            },
            None => self.send_key(session, input, was_composing, same_context)?,
        };
        // edit_live 判定後に読みで判定し直すと、仮表示の末尾が数字だったことを失う。
        // 使えなくなった候補を取り下げたときは、句読点でも何も確定しない。
        if !history_delete && !live_preview && !withdrawn {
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
            && snapshot.converting
            && !snapshot.synthetic_preview
            && snapshot.commit.is_none();
        let mut reply = self.reply(session, key.event_seq, snapshot, session.automatic)?;
        if reply.commit.is_some() && !input.text.is_empty() {
            // A reading left by typing on starts with this key.
            session.typed_in = session.privacy;
        }
        live::schedule(
            &self.settings,
            session,
            input,
            context.surrounding_available,
            &mut reply,
        );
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
    ) -> Result<Option<(Snapshot, bool)>, Code> {
        if session.live == live::State::Showing {
            return self.edit_live(session, input, same_context, passed);
        }
        if passed {
            // Mozc can consume even an unbound shortcut during composition.
            // Keep the displayed selection without submitting or editing it.
            // 文脈が変われば合成候補を元に戻す。候補本体は reply に引き継ぐ。
            let mut snapshot = if !same_context && let Some(base) = session.preview_base.take() {
                base
            } else {
                session.take_displayed_snapshot()
            };
            snapshot.consumed = false;
            if !same_context || (snapshot.suggesting && !self.suggestions_enabled(session)) {
                self.refresh_choices(session, &snapshot);
            }
            return Ok(Some((snapshot, session.automatic)));
        }
        // Only Kanade knows the displayed order and page size. A reading,
        // a suggestion list or a single page has nowhere to move.
        if input.special().is_conversion_key() {
            let composing = !session.snapshot.preedit.segments.is_empty();
            // 使えなくなった候補を表示しているときは、1ページだけでも移る。
            let can_page = session.displayed_page_size != 0
                && (session.choices.len() > session.displayed_page_size
                    || self.displays_withdrawn(session));
            if !composing || (input.special().is_page_key() && !can_page) {
                self.withdraw(session, 0);
                let mut snapshot = session.take_displayed_snapshot();
                snapshot.consumed = composing;
                return Ok(Some((snapshot, session.automatic)));
            }
        }
        if let Some(action) = suggestions::action(session, input) {
            return Ok(Some((self.apply_suggestion(session, action)?, false)));
        }
        Ok(None)
    }

    fn send_key(
        &mut self,
        session: &mut Session,
        input: &Key,
        was_composing: bool,
        same_context: bool,
    ) -> Result<Snapshot, Code> {
        // An idle halfwidth Space belongs to the application.
        if !was_composing && frontend::is_plain_space(input) && !self.input.fullwidth_idle_space() {
            return Ok(Snapshot::default());
        }
        if session.snapshot.converting
            && !input.text.is_empty()
            && input.modifiers & !MOD_SHIFT == 0
            && (session.snapshot.synthetic_preview || self.starts_next_reading(input))
        {
            return self.continue_conversion(session, input);
        }
        let snapshot = self.dispatch_key(session, input, &session.preceding)?;
        if same_context && !frontend::is_conversion_control(input) {
            candidates::observe_navigation(session, &snapshot);
        }
        // Segment movement/resizing and cancellation end a synthetic preview.
        session.preview_base = None;
        Ok(snapshot)
    }

    fn starts_next_reading(&self, input: &Key) -> bool {
        // 候補番号と最終ページの空き番号は candidate_key で処理済み。
        // 残った数字も先に変換を確定し、Mozc に画面外の候補を選ばせない。
        // テンキーの直接入力だけは Mozc が変換と一緒に確定する。
        !self.configured_keypad(input)
            || self.input.numpad != kanade_session::NumpadCharacterForm::DirectInput
    }

    pub(super) fn punctuation_marks(&self, input: &Key) -> Option<[char; 2]> {
        (self.settings.punctuation_commit && !self.configured_keypad(input))
            .then(|| self.input.punctuation.marks())
    }

    fn commit_punctuation(
        &mut self,
        id: SessionId,
        input: &Key,
        snapshot: &mut Snapshot,
    ) -> Result<(), Code> {
        let Some(marks) = self.punctuation_marks(input) else {
            return Ok(());
        };
        if snapshot.commit.as_ref().is_some_and(|c| !c.synthetic) || snapshot.converting {
            return Ok(());
        }
        let value = surface(&snapshot.preedit);
        let mut chars = value.chars().rev();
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
        // 直前の確定と同じキーで次の読みが始まることもある。変換や
        // 確定に進む前に、未確定文字の直前に残った語を一度だけ登録する。
        let continuing = !input.text.is_empty()
            || (!session.snapshot.preedit.segments.is_empty()
                && matches!(input.special(), SpecialKey::Space | SpecialKey::Enter));
        if continuing
            && self.input.suggestions.history
            && self.settings.use_history_suggest
            && let Some(visible) = session.visible.as_mut()
            && !visible.deleting
            && let Some(word) = &visible.history_word
            && visible.remaining_in(&session.preceding) == Some(visible.remaining)
        {
            match self.backend.add_history(&word.reading, &word.value) {
                Ok(()) | Err(kanade_session::Error::HistoryRejected) => visible.history_word = None,
                Err(_) => return Err(Code::Unavailable),
            }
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
