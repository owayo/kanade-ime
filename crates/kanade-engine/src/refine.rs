// SPDX-License-Identifier: MIT
//! 表示中の Mozc 候補をバックグラウンドで並べ替える。
//!
//! キー処理では上限のあるキューへの投入と結果の照会だけを行う。
//! 文書の文脈による並べ替えは未選択の候補だけを対象とし、文全体のプレビューは
//! sentence モジュールで扱う。
use super::*;
use kanade_llm::{Job, Poll, Rerank, limits};
use std::collections::HashMap;
use std::time::Duration;

/// 表示中の候補よりモデルの評価が高い候補に添える注釈。
const HINT: &str = "文脈";

pub(super) struct Refinement {
    job: u64,
    revision: Revision,
    candidate_revision: u64,
    /// 評価中に設定が変わっても、表示済みの文字サイズを保つ。
    font_size: f32,
    /// 採点を依頼した時点の候補の位置と表記。
    slots: Vec<usize>,
    values: Vec<String>,
    submitted: Instant,
}
/// 照会を繰り返しても同じ応答を返せるように直前の更新を保持する。
pub(super) struct Applied {
    revision: Revision,
    previous: u64,
    page: CandidatePage,
}
/// 同じ候補を表示している間は、選択を移動しても適用済みの順序を保つ。
pub(super) struct Frozen {
    segment: usize,
    reading: String,
    values: Vec<String>,
    sentence: Option<Box<FrozenSentence>>,
    /// 仮表示から一覧を開くまでの間だけ、表示順の決定に使う情報を保つ。
    pub(super) live: Option<Box<candidates::LiveOrder>>,
    pub(super) hint: Option<String>,
    pub(super) evaluated: bool,
}
/// 全文候補は Mozc の文節候補と別に保ち、元の文節ごとの読みで照合する。
struct FrozenSentence {
    readings: Vec<String>,
    choice: candidates::Choice,
}
impl Frozen {
    pub(super) fn capture(snapshot: &Snapshot, choices: &[candidates::Choice]) -> Option<Self> {
        Some(Self {
            segment: snapshot.focused_segment,
            reading: snapshot
                .preedit
                .segments
                .get(snapshot.focused_segment)?
                .reading
                .clone(),
            values: choices.iter().map(|c| c.value.clone()).collect(),
            sentence: None,
            live: None,
            hint: None,
            evaluated: false,
        })
    }
    pub(super) fn set_sentence(&mut self, snapshot: &Snapshot, choice: &candidates::Choice) {
        self.evaluated = choice.source == CandidateSource::Llm;
        self.sentence = Some(Box::new(FrozenSentence {
            readings: snapshot
                .preedit
                .segments
                .iter()
                .map(|s| s.reading.clone())
                .collect(),
            choice: choice.clone(),
        }));
    }
    /// 一覧から外した行を除く。残りの順序は変えない。
    pub(super) fn forget<'a>(&mut self, rows: impl Iterator<Item = &'a candidates::Choice>) {
        for row in rows {
            let sentence = self.sentence();
            if sentence.is_some_and(|s| s.source == row.source && s.value == row.value) {
                self.sentence = None;
            } else {
                self.values.retain(|value| *value != row.value);
            }
        }
    }
    pub(super) fn sentence(&self) -> Option<&candidates::Choice> {
        self.sentence.as_ref().map(|s| &s.choice)
    }
    /// 表示中と同じ文節・読み・候補の組み合わせにだけ順序と注釈を復元する。
    pub(super) fn restore(&self, snapshot: &Snapshot, choices: &mut [candidates::Choice]) -> bool {
        if snapshot.focused_segment != self.segment
            || snapshot
                .preedit
                .segments
                .get(self.segment)
                .is_none_or(|s| s.reading != self.reading)
            || self.sentence.as_ref().is_some_and(|sentence| {
                snapshot.commit.is_some()
                    || !sentence.readings.iter().eq(snapshot
                        .preedit
                        .segments
                        .iter()
                        .map(|s| &s.reading))
            })
        {
            return false;
        }
        // 選択中の表記から新たに見つかった絵文字は insert_emoji が末尾に足す。
        // 追加分を除き、初めからあった絵文字も含めて元の並びを復元する。
        let Some((choices, added)) = choices.split_at_mut_checked(self.values.len()) else {
            return false;
        };
        if added.iter().any(|c| c.source != CandidateSource::Emoji) {
            return false;
        }
        if !self.values.iter().eq(choices.iter().map(|c| &c.value))
            && !self.reorder_choices(choices)
        {
            return false;
        }
        if let Some(hint) = &self.hint
            && let Some(choice) = choices.iter_mut().find(|c| c.value == *hint)
            && choice.annotation.is_empty()
        {
            choice.annotation = HINT.into();
        }
        true
    }

    fn reorder_choices(&self, choices: &mut [candidates::Choice]) -> bool {
        // 表記は候補生成時に重複を除いている。全件の移動先が一意に決まるまでは
        // 元の一覧に触れず、候補が入れ替わっていたら新しい一覧をそのまま返す。
        let mut positions: HashMap<_, _> = self
            .values
            .iter()
            .enumerate()
            .map(|(i, value)| (value, i))
            .collect();
        let mut targets = Vec::with_capacity(choices.len());
        for choice in choices.iter() {
            let Some(index) = positions.remove(&choice.value) else {
                return false;
            };
            targets.push(index);
        }
        // 候補と移動先を対にして交換すると、毎回少なくとも一つの位置が確定する。
        for i in 0..targets.len() {
            while targets[i] != i {
                let next = targets[i];
                choices.swap(i, next);
                targets.swap(i, next);
            }
        }
        true
    }
}

/// Why nothing was scored. A model that waits for the user in the settings,
/// as after an update that changed the bundled model, is told apart from one
/// that is merely unavailable: the candidate window asks for the settings.
/// On a machine that cannot run the model the window says nothing of it.
pub(super) fn unscored(llm: Option<&(dyn Rerank + Sync)>) -> RefinementOutcome {
    match llm {
        Some(llm) if llm.unsupported() => RefinementOutcome::Unspecified,
        Some(llm) if llm.setup_required() => RefinementOutcome::SetupRequired,
        _ => RefinementOutcome::Unavailable,
    }
}

/// Drops a queued or running job and forgets a delivered update.
pub(super) fn cancel(llm: Option<&(dyn Rerank + Sync)>, session: &mut Session) {
    if let Some(sentence) = session.sentence.take() {
        sentence.cancel(llm);
    }
    if let Some(refinement) = session.refinement.take()
        && let Some(llm) = llm
    {
        llm.cancel(refinement.job);
    }
    session.applied = None;
}

impl Session {
    /// A completed job may update the cached reply only for the displayed page.
    fn cached_page_mut(&mut self, poll: &CandidatePoll) -> Option<&mut CandidatePage> {
        let reply = &mut self.last_event.as_mut()?.reply;
        if reply.revision != poll.revision {
            return None;
        }
        reply
            .candidates
            .as_mut()
            .filter(|page| page.candidate_revision == poll.candidate_revision)
    }
}

impl<C: ConversionEngine> Engine<C> {
    pub(super) fn schedule_refinement(
        &self,
        session: &mut Session,
        reply: &mut KeyReply,
        was_converting: bool,
    ) {
        if !self.settings.llm || session.privacy != Privacy::Normal || session.manual {
            return;
        }
        // Both jobs see the same checked suffix of the committed text.
        let context = kanade_llm::context_window(&session.preceding);
        // Live conversion has only marked text. A hidden page schedules
        // sentence polling after its ACK, never a segment list or a date shortcut.
        if session.live == live::State::Showing {
            if let Some(llm) = self.llm.as_deref()
                && !llm.setup_required()
                && !llm.paused()
                && let Some(pending) = sentence::Pending::prepare(session, context, false)
            {
                session.sentence = Some(pending);
                reply.candidates = Some(CandidatePage {
                    candidate_revision: session.candidate_revision,
                    refinement_pending: true,
                    ..Default::default()
                });
            }
            return;
        }
        let pending = if !was_converting && self.llm.is_some() {
            sentence::Pending::prepare(session, context.clone(), self.settings.calculated_dates)
        } else {
            None
        };
        self.refine_segment(session, reply, &context, pending.is_some());
        let (Some(mut pending), Some(llm), Some(page)) =
            (pending, self.llm.as_deref(), &mut reply.candidates)
        else {
            return;
        };

        // A refused segment job also rules out a sentence search. When there
        // was no segment job, check the service here. Calendar years need no model.
        if pending.needs_model() {
            if matches!(
                page.refinement_outcome(),
                RefinementOutcome::Unavailable | RefinementOutcome::SetupRequired
            ) {
                return;
            }
            if !page.refinement_pending && (llm.setup_required() || llm.paused()) {
                page.refinement_outcome = unscored(Some(llm)) as i32;
                return;
            }
        }
        pending.segment = session.refinement.as_ref().map(|refinement| refinement.job);
        session.sentence = Some(pending);
        page.refinement_pending = true;
    }

    /// Queues a job for the list in `reply`, if every privacy and size gate
    /// passes. Copies a few short strings; never waits.
    fn refine_segment(
        &self,
        session: &mut Session,
        reply: &mut KeyReply,
        context: &str,
        fallback: bool,
    ) {
        let Some(page) = reply.candidates.as_mut() else {
            return;
        };
        if !session.snapshot.converting || session.selected_choice >= limits::CANDIDATES {
            return;
        }
        let preedit = &session.snapshot.preedit;
        let whole = reading(preedit);
        // Password input never reaches this point; private and unknown contexts
        // and excluded applications are not `Normal`.
        if !kanade_llm::eligible(session.privacy, &whole, session.manual) {
            return;
        }
        // The focused segment is compared in its context. Where none may be
        // sent, as behind an address, the list keeps the converter's order.
        if context.is_empty() {
            return;
        }
        let focused = session.snapshot.focused_segment;
        if focused >= preedit.segments.len() {
            return;
        }
        let surface = |segments: &[Segment]| -> String {
            segments.iter().map(|s| s.value.as_str()).collect()
        };
        let (slots, values): (Vec<usize>, Vec<String>) = session
            .choices
            .iter()
            .enumerate()
            .take(limits::CANDIDATES)
            .skip(page.start as usize)
            .take(page.items.len())
            .filter(|(_, c)| {
                c.source == CandidateSource::Mozc
                    && (1..=limits::CANDIDATE_CHARS).contains(&c.value.chars().count())
            })
            .map(|(slot, c)| (slot, c.value.clone()))
            .unzip();
        let job = Job {
            context: context.to_owned(),
            reading: kanade_llm::katakana(&whole),
            prefix: surface(&preedit.segments[..focused]),
            suffix: surface(&preedit.segments[focused + 1..]),
            candidates: values.clone(),
        };
        if !job.valid() {
            return;
        }
        let Some(job) = self.llm.as_deref().and_then(|llm| {
            if fallback {
                llm.reserve(job)
            } else {
                llm.submit(job)
            }
        }) else {
            page.refinement_outcome = unscored(self.llm.as_deref()) as i32;
            return;
        };
        session.refinement = Some(Refinement {
            job,
            revision: session.revision,
            candidate_revision: session.candidate_revision,
            font_size: page.font_size,
            slots,
            values,
            submitted: Instant::now(),
        });
        page.refinement_pending = true;
    }

    /// A poll can produce a document edit or just update candidate ordering.
    /// Only the former consumes the proposed event sequence.
    pub(super) fn poll_candidates(
        &mut self,
        session: &mut Session,
        poll: &CandidatePoll,
    ) -> Result<response::Body, Code> {
        let Some(seq) = poll.preview_event_seq else {
            return self.poll_segment(session, poll);
        };
        if poll.revision == Some(session.revision)
            && poll.candidate_revision == session.candidate_revision
            && session.pending.is_none()
            && session.live.due(Instant::now())
        {
            session.check_revision(poll.revision, seq)?;
            return self.preview_live(session, seq).map(response::Body::Key);
        }
        if session.sentence.is_none() {
            return self.poll_segment(session, poll);
        }
        let result = self.poll_sentence(session, poll, seq)?;
        let response::Body::Candidates(update) = &result else {
            return Ok(result);
        };
        // Fall back to the focused segment if the whole reading was unchanged.
        if session.refinement.is_some() && session.sentence.is_none() {
            return self.poll_segment(session, poll);
        }
        if !update.pending
            && update.revision == poll.revision
            && poll.revision == Some(session.revision)
            && let Some(page) = session.cached_page_mut(poll)
        {
            page.refinement_pending = false;
            page.refinement_outcome = update.refinement_outcome;
        }
        Ok(result)
    }

    /// Stale, early or unknown polls leave the current candidate list alone.
    fn poll_segment(
        &mut self,
        session: &mut Session,
        poll: &CandidatePoll,
    ) -> Result<response::Body, Code> {
        let revision = poll.revision.ok_or(Code::Invalid)?;
        let answer =
            |candidates: Option<CandidatePage>, pending: bool, outcome: RefinementOutcome| {
                Ok(response::Body::Candidates(CandidateUpdate {
                    revision: Some(revision),
                    candidates,
                    pending,
                    refinement_outcome: outcome as i32,
                }))
            };
        if revision != session.revision {
            return answer(None, false, RefinementOutcome::Unspecified);
        }
        if let Some(applied) = &session.applied
            && applied.revision == revision
            && applied.previous == poll.candidate_revision
            && applied.page.candidate_revision == session.candidate_revision
        {
            return answer(
                Some(applied.page.clone()),
                false,
                RefinementOutcome::Evaluated,
            );
        }
        if poll.candidate_revision != session.candidate_revision {
            return answer(None, false, RefinementOutcome::Unspecified);
        }
        // A client asking only for the segment order has no preview event.
        // Retire the sentence before a new order can replace its handles.
        if poll.preview_event_seq.is_none()
            && session.pending.is_none()
            && let Some(sentence) = session.sentence.take()
        {
            sentence.cancel(self.llm.as_deref());
        }
        let Some(refinement) = session.refinement.as_ref() else {
            let outcome = session
                .last_event
                .as_ref()
                .filter(|last| last.reply.revision == Some(revision))
                .and_then(|last| last.reply.candidates.as_ref())
                .filter(|page| {
                    page.candidate_revision == poll.candidate_revision && !page.refinement_pending
                })
                .map(CandidatePage::refinement_outcome)
                .unwrap_or_default();
            return answer(None, false, outcome);
        };
        let llm = self.llm.as_deref();
        let current = self.settings.llm
            && !session.manual
            && session.snapshot.converting
            && refinement.revision == session.revision
            && refinement.candidate_revision == session.candidate_revision;
        let expired = refinement.submitted.elapsed() > Duration::from_millis(limits::RESULT_TTL_MS);
        let (page, outcome) = if !current || expired {
            cancel(llm, session);
            (
                None,
                if current {
                    RefinementOutcome::TimedOut
                } else {
                    RefinementOutcome::Unspecified
                },
            )
        } else if session.pending.is_some() {
            // The frontend has not acknowledged the event that built this list.
            return answer(None, true, RefinementOutcome::Unspecified);
        } else {
            match llm.map_or(Poll::Gone, |llm| llm.take(refinement.job)) {
                Poll::Pending => return answer(None, true, RefinementOutcome::Unspecified),
                // A segment job is scored, never searched: paths answer nothing here.
                Poll::Gone | Poll::Found(_) => {
                    session.refinement = None;
                    // The service may have stopped for good with this job.
                    (None, unscored(llm))
                }
                Poll::Ready(scores) => {
                    let refinement = session.refinement.take().ok_or(Code::Invalid)?;
                    match self.reorder(session, &refinement, &scores) {
                        Ok(page) => (page, RefinementOutcome::Evaluated),
                        Err(()) => (None, RefinementOutcome::Unavailable),
                    }
                }
            }
        };
        if let Some(displayed) = session.cached_page_mut(poll) {
            if let Some(updated) = &page {
                *displayed = updated.clone();
            } else {
                displayed.refinement_pending = false;
                displayed.refinement_outcome = outcome as i32;
            }
        }
        answer(page, false, outcome)
    }

    /// Applies scores to the current list. Returns the new page, or `None`
    /// for valid scores that leave the order as it is.
    fn reorder(
        &self,
        session: &mut Session,
        refinement: &Refinement,
        scores: &[Option<f32>],
    ) -> Result<Option<CandidatePage>, ()> {
        if scores.iter().all(Option::is_none)
            || scores.len() != refinement.slots.len()
            || scores.iter().flatten().any(|score| !score.is_finite())
        {
            return Err(());
        }
        // Every scored choice must still be the same Mozc choice in the same slot.
        for (slot, value) in refinement.slots.iter().zip(&refinement.values) {
            let choice = session.choices.get(*slot).ok_or(())?;
            if choice.source != CandidateSource::Mozc || choice.value != *value {
                return Err(());
            }
        }
        let selected = session.selected_choice;
        let mut selected_score = None;
        let mut movable = Vec::with_capacity(scores.len());
        for (slot, score) in refinement.slots.iter().zip(scores) {
            match score {
                Some(score) if *slot == selected => selected_score = Some(*score),
                Some(score) => movable.push((*slot, *score)),
                None => {}
            }
        }
        // The stable sort keeps Mozc's order between equal scores.
        let mut ranked = movable.clone();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        if movable.len() < 2 || ranked.iter().map(|r| r.0).eq(movable.iter().map(|m| m.0)) {
            if session.frozen.is_none() {
                session.frozen = Frozen::capture(&session.snapshot, &session.choices);
            }
            if let Some(order) = &mut session.frozen {
                order.evaluated = true;
            }
            return Ok(None);
        }
        let next_revision = session.candidate_revision.checked_add(1).ok_or(())?;
        let segment = session.snapshot.focused_segment;
        let reading = session
            .snapshot
            .preedit
            .segments
            .get(segment)
            .ok_or(())?
            .reading
            .clone();
        let previous = session.choices.clone();
        for ((target, _), (source, _)) in movable.iter().zip(&ranked) {
            session.choices[*target] = previous[*source].clone();
        }
        let mut hint = None;
        if selected_score.is_none_or(|score| ranked[0].1 > score) {
            let best = &mut session.choices[movable[0].0];
            hint = Some(best.value.clone());
            if best.annotation.is_empty() {
                best.annotation = HINT.into();
            }
        }
        // Old handles name other slots now; a new revision retires them.
        session.candidate_revision = next_revision;
        session.frozen = Some(Frozen {
            segment,
            reading,
            evaluated: true,
            sentence: None,
            live: None,
            values: session.choices.iter().map(|c| c.value.clone()).collect(),
            hint,
        });
        let page = self
            .page(session, &session.snapshot, refinement.font_size)
            .ok_or(())?;
        session.applied = Some(Applied {
            revision: session.revision,
            previous: refinement.candidate_revision,
            page: page.clone(),
        });
        Ok(Some(page))
    }
}
