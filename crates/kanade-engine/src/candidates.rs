use super::*;
use std::sync::Arc;

/// Inputs to the supplemental rows. The project catalogue is immutable and
/// date formatting and dictionary lookups can wait for an actual page.
struct ChoiceSources {
    vocabulary: Vec<String>,
    projects: Option<Arc<kanade_indexer::Catalog>>,
    date: Option<dates::Date>,
    emoji: bool,
}

impl ChoiceSources {
    fn same_as(&self, other: &Self) -> bool {
        self.vocabulary == other.vocabulary
            && self.date == other.date
            && self.emoji == other.emoji
            && match (&self.projects, &other.projects) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

/// A live spelling freezes a whole composition without exposing any rows.
/// Keep the bounded learning order, including an empty one. A later
/// publication must not change it unless the set of surfaces changed.
pub(super) struct LiveOrder {
    preferences: Vec<String>,
    sources: ChoiceSources,
    before_selection: Option<Snapshot>,
}

#[derive(Clone)]
pub(super) struct Choice {
    pub value: String,
    pub reading: String,
    pub annotation: String,
    pub source: CandidateSource,
    history_deletable: bool,
    whole_reading: bool,
    transliteration: bool,
}
impl Choice {
    fn insert_spellings(
        choices: &mut Vec<Self>,
        reading: &str,
        words: &str,
        whole: bool,
        position: usize,
    ) {
        for value in words.split('\t').rev() {
            let slot = choices.iter().position(|c| c.value == value);
            if slot == Some(0)
                || slot.is_some_and(|i| i < position && choices[i].whole_reading == whole)
            {
                continue;
            }
            // 同じ範囲を置き換えるときは元の選択方法と学習の扱いを保つ。
            let choice = match slot.map(|i| choices.remove(i)) {
                Some(existing) if existing.whole_reading == whole => existing,
                _ => Self {
                    value: value.into(),
                    reading: reading.into(),
                    annotation: "英字".into(),
                    source: CandidateSource::English,
                    history_deletable: false,
                    whole_reading: whole,
                    transliteration: false,
                },
            };
            choices.insert(choices.len().min(position), choice);
        }
    }

    pub(super) fn sentence(value: String, reading: String, source: CandidateSource) -> Self {
        Self {
            value,
            reading,
            source,
            annotation: if source == CandidateSource::Date {
                "西暦"
            } else {
                "文脈"
            }
            .into(),
            history_deletable: false,
            whole_reading: true,
            transliteration: false,
        }
    }

    pub(super) fn prepend_sentence(self, snapshot: &Snapshot, choices: &mut Vec<Self>) {
        if self.source == CandidateSource::Llm && snapshot.preedit.segments.len() == 1 {
            choices.retain(|c| c.source != CandidateSource::Mozc || c.value != self.value);
        }
        choices.insert(0, self);
    }
}
fn mozc_choices(snapshot: &Snapshot, limit: usize) -> Vec<Choice> {
    matching_choices(snapshot, limit, |_, _| true)
}

fn matching_choices(
    snapshot: &Snapshot,
    limit: usize,
    include: impl Fn(usize, &str) -> bool,
) -> Vec<Choice> {
    let mut surfaces = std::collections::BTreeSet::new();
    snapshot
        .candidates
        .iter()
        .enumerate()
        .filter(|(index, c)| include(*index, &c.value) && surfaces.insert(c.value.as_str()))
        .map(|(_, c)| c)
        .take(limit)
        .map(|c| Choice {
            value: c.value.clone(),
            reading: c.reading.clone(),
            annotation: c.annotation.clone(),
            source: CandidateSource::Mozc,
            history_deletable: c.history_deletable,
            whole_reading: false,
            transliteration: c.transliteration,
        })
        .collect()
}

fn insert_terms(
    choices: &mut Vec<Choice>,
    values: impl DoubleEndedIterator<Item = String>,
    reading: &str,
    annotation: &str,
    source: CandidateSource,
    whole_reading: bool,
) {
    // 先頭候補を残し、同じ表記がすでにあれば選択方法も出所も変えない。
    for value in values.rev() {
        if !choices.iter().any(|c| c.value == value) {
            choices.insert(
                choices.len().min(1),
                Choice {
                    value,
                    reading: reading.into(),
                    annotation: annotation.into(),
                    source,
                    history_deletable: false,
                    whole_reading,
                    transliteration: false,
                },
            );
        }
    }
}

/// Only an exact amount can displace the converter's default. A bare number
/// can also be a word. Keep both spellings just behind that word.
fn insert_numerals(choices: &mut Vec<Choice>, snapshot: &Snapshot, whole: &str) {
    if snapshot.focused_segment != 0 || choices.is_empty() {
        return;
    }
    // A doubled n followed by e can be the start of ね or the boundary in 千円.
    // Offer both spellings of the amount without displacing a duration in 年.
    let amount = sentence::amount(whole);
    let alternate = || {
        let root = whole.strip_suffix("ねん")?;
        if !root.ends_with("せん") && !root.ends_with("ぜん") {
            return None;
        }
        sentence::amount(&format!("{root}えん"))
    };
    let unambiguous = amount.is_some();
    let Some((mut values, counter)) = amount.or_else(alternate) else {
        return;
    };
    let segments = &snapshot.preedit.segments;
    // A separate counter stays with Mozc. A number split across several
    // words needs a whole-reading choice to avoid a partial replacement.
    let separate =
        matches!(segments.as_slice(), [_, unit] if !counter.is_empty() && unit.value == counter);
    let whole_reading = !separate && segments.len() > 1;
    let reading = if separate {
        &segments[0].reading
    } else {
        whole
    };
    if !separate {
        for value in &mut values {
            value.push_str(counter);
        }
    }
    let displayed = if whole_reading {
        surface(&snapshot.preedit)
    } else {
        segments[0].value.clone()
    };
    let counted = unambiguous && !counter.is_empty() && !values.contains(&displayed);
    // Reuse existing Mozc rows, including their selection and learning
    // semantics. A missing counted form can be previewed immediately.
    let mut missing = Vec::new();
    for value in values {
        if whole_reading && value == displayed {
            continue;
        }
        if let Some(index) = choices.iter().position(|c| c.value == value) {
            if index > 1 {
                choices[1..=index].rotate_right(1);
            }
            continue;
        }
        missing.push(Choice {
            value,
            reading: reading.into(),
            annotation: "数詞".into(),
            source: CandidateSource::Numeral,
            history_deletable: false,
            whole_reading,
            transliteration: false,
        });
    }
    let at = usize::from(!counted);
    choices.splice(at..at, missing);
}

fn emoji_matches<'a>(
    catalog: &'a kanade_emoji::Catalog,
    reading: &str,
    value: &str,
) -> Vec<&'a str> {
    let mut hits = catalog.lookup(reading);
    if value != reading {
        hits.extend(catalog.lookup(value));
    }
    hits
}

fn emoji_terms<'a, 'b>(
    catalog: &'a kanade_emoji::Catalog,
    snapshot: &'b Snapshot,
    whole: &'b str,
) -> Option<(Vec<&'a str>, &'b str, bool)> {
    let segments = &snapshot.preedit.segments;
    let values = match segments.as_slice() {
        [only] => emoji_matches(catalog, whole, &only.value),
        _ => emoji_matches(catalog, whole, &surface(&snapshot.preedit)),
    };
    if !values.is_empty() {
        return Some((values, whole, true));
    }
    // 1 文節なら全体と同じ検索になる。短い文節は意味を絞り込めない。
    let segment = segments.get(snapshot.focused_segment)?;
    if segments.len() == 1 || segment.reading.chars().nth(2).is_none() {
        return None;
    }
    let values = emoji_matches(catalog, &segment.reading, &segment.value);
    (!values.is_empty()).then_some((values, &segment.reading, false))
}

fn displayed_choices<'a>(session: &'a Session, snapshot: &Snapshot) -> &'a [Choice] {
    // 全文の仮表示が複数文節を一つにまとめていても、元の文節境界で比較する。
    let base = session.preview_base.as_ref().unwrap_or(&session.snapshot);
    if base.converting
        && !base.synthetic_preview
        && snapshot.commit.is_none()
        && base.focused_segment == snapshot.focused_segment
        && base.preedit.segments.iter().map(|s| &s.reading).eq(snapshot
            .preedit
            .segments
            .iter()
            .map(|s| &s.reading))
    {
        &session.choices
    } else {
        &[]
    }
}

fn insert_emoji(
    choices: &mut Vec<Choice>,
    catalog: &kanade_emoji::Catalog,
    snapshot: &Snapshot,
    whole: &str,
    displayed: &[Choice],
) {
    // 表記から見つけた絵文字も、同じ文節の一覧を開いている間は残す。
    // 既存の置換範囲は変えず、追加分と合わせて最大 32 件に収める。
    let retained = displayed
        .iter()
        .enumerate()
        .filter(|(_, c)| c.source == CandidateSource::Emoji);
    let mut slots = std::collections::BTreeMap::new();
    let mut extra = Vec::new();
    for (_, choice) in retained.clone() {
        slots.insert(kanade_emoji::identity(&choice.value), extra.len());
        extra.push(Some(choice.clone()));
    }
    if extra.len() < kanade_emoji::LIMIT
        && let Some((values, choice_reading, whole_reading)) = emoji_terms(catalog, snapshot, whole)
    {
        for value in values {
            let std::collections::btree_map::Entry::Vacant(slot) =
                slots.entry(kanade_emoji::identity(value))
            else {
                continue;
            };
            slot.insert(extra.len());
            extra.push(Some(Choice {
                value: value.into(),
                reading: choice_reading.into(),
                annotation: String::new(),
                source: CandidateSource::Emoji,
                history_deletable: false,
                whole_reading,
                transliteration: false,
            }));
            if extra.len() == kanade_emoji::LIMIT {
                break;
            }
        }
    }
    if extra.is_empty() {
        return;
    }

    // 異体字セレクタだけが違う候補は最後の位置を残し、辞書の表記で確定する。
    let mut duplicates = false;
    for choice in choices.iter_mut().rev() {
        if let Some(&slot) = slots.get(&kanade_emoji::identity(&choice.value)) {
            if let Some(hit) = extra[slot].take() {
                *choice = hit;
            } else {
                duplicates = true;
            }
        }
    }
    if duplicates {
        choices.retain(|c| {
            c.source == CandidateSource::Emoji
                || !slots.contains_key(&kanade_emoji::identity(&c.value))
        });
    }
    let mut extra = extra.into_iter();
    for (index, _) in retained {
        if let Some(choice) = extra.next().flatten() {
            choices.insert(index.min(choices.len()), choice);
        }
    }
    // 初回は通常候補の先頭 6 件を優先。移動中の追加で表示済みの番号をずらさない。
    let position = if displayed.is_empty() {
        choices.len().min(6)
    } else {
        choices.len()
    };
    choices.splice(position..position, extra.flatten());
}

// Only the focused spelling (and therefore the cursor) may have moved.
// FocusCandidate equality includes order, annotations, the reading and both
// transliteration and history-deletion flags, including off-page duplicates.
fn same_conversion(before: &Snapshot, after: &Snapshot) -> bool {
    let ordinary =
        |s: &Snapshot| s.converting && !s.suggesting && !s.synthetic_preview && s.commit.is_none();
    ordinary(before)
        && ordinary(after)
        && after.consumed
        && before.focused_segment == after.focused_segment
        && before.preedit.segments.len() == after.preedit.segments.len()
        && before
            .preedit
            .segments
            .iter()
            .zip(&after.preedit.segments)
            .enumerate()
            .all(|(i, (old, new))| {
                if i == after.focused_segment {
                    old.focused == new.focused && old.reading == new.reading
                } else {
                    old == new
                }
            })
        && before.candidates == after.candidates
}

// Tab や Shift+Space は Mozc が直接候補を動かす。表示順は Mozc の
// 順序と違うことがあるので、移動先は文節の表記から探す。
pub(super) fn observe_navigation(session: &mut Session, after: &Snapshot) {
    let before = session.preview_base.as_ref().unwrap_or(&session.snapshot);
    let focus = after.focused_segment;
    if before.converting
        && let Some(old) = before.preedit.segments.get(focus)
        && let Some(segment) = after.preedit.segments.get(focus)
        && old.value != segment.value
        && same_conversion(before, after)
        && let Some(choice) = session
            .choices
            .iter()
            .find(|c| c.source == CandidateSource::Mozc && c.value == segment.value)
            .cloned()
    {
        session.manual = true;
        remember_selection(session, &choice);
    }
}

pub(super) fn remember_selection(session: &mut Session, choice: &Choice) {
    if session.privacy != Privacy::Normal
        || choice.source != CandidateSource::Mozc
        || choice.transliteration
    {
        return;
    }
    // 変換候補の読みは自立語だけでも、表記は助詞などを含む文節全体。
    // 入力中の予測候補は、確定する範囲が未確定文字列と異なることがある。
    let base = session.preview_base.as_ref().unwrap_or(&session.snapshot);
    let reading = if base.suggesting {
        &choice.reading
    } else {
        let Some(segment) = base.preedit.segments.get(base.focused_segment) else {
            return;
        };
        &segment.reading
    };
    session
        .selection_intents
        .retain(|word| word.reading != *reading);
    if session.selection_intents.len() < 32 {
        session.selection_intents.push(Word {
            reading: reading.clone(),
            value: choice.value.clone(),
        });
    }
}

// Mozc は選択した一文節を複数の語に分けて確定することがある。
// 連結文字列を作らず、読みと表記を同じ語境界から同時に照合する。
pub(super) fn contains_selection(words: &[Word], selection: &Word) -> bool {
    for start in 0..words.len() {
        let mut reading = selection.reading.as_str();
        let mut value = selection.value.as_str();
        for word in &words[start..] {
            if word.reading.is_empty() || word.value.is_empty() {
                break;
            }
            let (Some(rest_reading), Some(rest_value)) = (
                reading.strip_prefix(&word.reading),
                value.strip_prefix(&word.value),
            ) else {
                break;
            };
            if rest_reading.is_empty() && rest_value.is_empty() {
                return true;
            }
            reading = rest_reading;
            value = rest_value;
        }
    }
    false
}

fn apply_preferences(choices: &mut [Choice], preferences: &[String]) -> Option<String> {
    // Stable promotion within the ordinary slots only. Each preferred surface
    // occurs at most once after deduplication. Leave all other sources in place.
    let mut next = 0;
    let mut preferred = None;
    for value in preferences {
        let ordinary = |c: &Choice| c.source == CandidateSource::Mozc && !c.transliteration;
        let Some(offset) = choices[next..]
            .iter()
            .position(|c| ordinary(c) && c.value == *value)
        else {
            continue;
        };
        preferred.get_or_insert_with(|| value.clone());
        let mut slot = next + offset;
        for i in (next..slot).rev() {
            if ordinary(&choices[i]) {
                choices.swap(i, slot);
                slot = i;
            }
        }
        // An explicit preference still outranks an inferred amount.
        if next == 0 && choices[0].source == CandidateSource::Numeral {
            choices[..=slot].rotate_right(1);
            slot = 0;
        }
        next = slot + 1;
    }
    preferred
}

impl<C: ConversionEngine> Engine<C> {
    /// Whether a candidate on display is still one to choose. The setting that
    /// it depends on can have been switched off since the list was built, and
    /// the approval of its project can have been taken back.
    fn offered(&self, app: &str, choice: &Choice) -> bool {
        match choice.source {
            CandidateSource::Emoji => self.settings.emoji_dictionary,
            CandidateSource::Date => self.settings.calculated_dates,
            CandidateSource::Project => {
                self.settings.project_dictionary
                    && self
                        .projects
                        .lookup(app, &choice.reading)
                        .contains(&choice.value)
            }
            _ => true,
        }
    }

    /// The text shows a candidate that is not one to choose any more.
    pub(super) fn displays_withdrawn(&self, session: &Session) -> bool {
        let selected = session.choices.get(session.selected_choice);
        session.snapshot.synthetic_preview
            && selected.is_some_and(|choice| !self.offered(&session.app, choice))
    }

    /// Takes all such rows out of the list and leaves the others in their
    /// order. Returns how many of the first `slot` rows stay. The numbers on
    /// display are those of the list as it was, so a caller finds out before
    /// this which row a key or a click meant.
    pub(super) fn withdraw(&self, session: &mut Session, slot: usize) -> usize {
        let Session {
            app,
            choices,
            frozen,
            selected_choice,
            ..
        } = session;
        let offered = |choice: &Choice| self.offered(app, choice);
        if choices.iter().all(offered) {
            return slot;
        }
        let stay = |slot| choices.iter().take(slot).filter(|c| offered(c)).count();
        let (slot, selected) = (stay(slot), stay(*selected_choice));
        *selected_choice = selected;
        if let Some(frozen) = frozen {
            frozen.forget(choices.iter().filter(|c| !offered(c)));
        }
        choices.retain(offered);
        slot
    }

    /// The answer to a key or a click that met such a candidate, or no row at
    /// all. Nothing is committed, and the list goes on without such rows. What
    /// is displayed stays, if it can still be chosen. Otherwise the conversion
    /// is back that it covered.
    fn refuse_choice(&self, session: &mut Session) -> Snapshot {
        let stays = session
            .choices
            .get(session.selected_choice)
            .is_some_and(|choice| self.offered(&session.app, choice));
        self.withdraw(session, 0);
        if !stays && let Some(base) = session.preview_base.take() {
            session.snapshot = base;
        }
        let mut snapshot = session.take_displayed_snapshot();
        snapshot.consumed = true;
        snapshot
    }

    fn navigation_slot(&self, session: &mut Session, key: &Key) -> Option<usize> {
        let up = matches!(key.special(), SpecialKey::Up | SpecialKey::PageUp)
            || (key.special() == SpecialKey::Henkan && key.modifiers == MOD_SHIFT);
        // 上移動では選択行の手前、下移動では直後を起点にする。設定変更や承認の
        // 解除で選択行や移動先の候補が消えても、同じ方向の次の候補に進む。
        let boundary = if key.special().is_page_key() {
            // Mozc と同じく、先頭と末尾で循環し、移動先の先頭行を選ぶ。
            // 短い最終ページでも設定変更前に表示したページ幅を使う。
            let size = session.displayed_page_size;
            let pages = session.choices.len().div_ceil(size);
            let current = session.selected_choice / size;
            let page = if up {
                (current + pages - 1) % pages
            } else {
                (current + 1) % pages
            };
            page * size + usize::from(up)
        } else {
            session.selected_choice + usize::from(!up)
        };
        let boundary = self.withdraw(session, boundary);
        let count = session.choices.len();
        (count != 0).then(|| (boundary + count - usize::from(up)) % count)
    }

    fn choice_sources(&self, vocabulary: Vec<String>, date: Option<dates::Date>) -> ChoiceSources {
        ChoiceSources {
            vocabulary,
            projects: self
                .settings
                .project_dictionary
                .then(|| self.projects.clone()),
            date: if self.settings.calculated_dates {
                date.or_else(|| self.date.as_ref().and_then(dates::Calendar::current))
            } else {
                None
            },
            emoji: self.settings.emoji_dictionary,
        }
    }

    fn add_spellings(
        &self,
        session: &Session,
        snapshot: &Snapshot,
        whole: &str,
        choices: &mut Vec<Choice>,
    ) {
        let Some(segment) = snapshot.preedit.segments.get(snapshot.focused_segment) else {
            return;
        };
        let multi = snapshot.preedit.segments.len() > 1;
        let literal = session
            .literal_spelling
            .as_deref()
            .and_then(|s| self.spellings.literal(s));
        // かなに変わったローマ字が英単語と一致したら、同音の英字候補も
        // Mozc の後ろに置く。英字が残る入力と読みだけの一致は従来の2番目。
        let latin = |c: char| c.is_ascii_alphabetic() || matches!(c, 'Ａ'..='Ｚ' | 'ａ'..='ｚ');
        let position = if literal.is_some() && !whole.contains(latin) {
            choices.len()
        } else {
            1
        };
        if let Some(words) = self.spellings.lookup(whole) {
            Choice::insert_spellings(choices, whole, words, multi, position);
        } else if multi && let Some(words) = self.spellings.lookup(&segment.reading) {
            Choice::insert_spellings(choices, &segment.reading, words, false, position);
        }
        if let Some(word) = literal {
            Choice::insert_spellings(choices, whole, word, multi, position);
        }
    }

    /// 英字と絵文字だけが同じ表記の Mozc 候補を置き換え得る。
    /// 英字が先頭を上書きしない規則を保つため、先頭と学習済み表記だけを残す。
    fn live_preferred(
        &self,
        session: &Session,
        snapshot: &Snapshot,
        whole: &str,
        preferences: &[String],
    ) -> Option<String> {
        if preferences.is_empty() {
            return None;
        }
        let mut choices = matching_choices(snapshot, usize::MAX, |index, value| {
            index == 0 || preferences.iter().any(|p| p == value)
        });
        self.add_spellings(session, snapshot, whole, &mut choices);
        if self.settings.emoji_dictionary {
            insert_emoji(&mut choices, self.emoji, snapshot, whole, &[]);
        }
        apply_preferences(&mut choices, preferences)
    }

    pub(super) fn prepare_live(
        &mut self,
        session: &mut Session,
        snapshot: &mut Snapshot,
        whole: &str,
    ) -> Result<(), Code> {
        session.frozen = None;
        let Some(learning) = &self.learning else {
            return Ok(());
        };
        if session.privacy != Privacy::Normal
            || !session.origin.may_learn(&session.app, &self.settings)
        {
            return Ok(());
        }
        let Some(focused) = snapshot.preedit.segments.get(snapshot.focused_segment) else {
            return Ok(());
        };
        let (preferences, vocabulary) = learning
            .read(|store| {
                (
                    store.preferences(&focused.reading),
                    store.vocabulary(&focused.reading),
                )
            })
            .unwrap_or_default();
        let sources = self.choice_sources(vocabulary, None);
        let mut before_selection = None;
        if let Some(value) = self.live_preferred(session, snapshot, whole, &preferences) {
            if focused.value != value {
                let selected = self
                    .backend
                    .select(session.id, &value)
                    .map_err(|_| Code::Unavailable)?;
                // 選択で文節や候補が変わることがある。元の応答を複製せず移して
                // Space を受けた場合だけ、選択前の一覧と照合する。
                before_selection = Some(std::mem::replace(snapshot, selected));
            }
            session.automatic = true;
        }
        if let Some(mut frozen) = refine::Frozen::capture(snapshot, &[]) {
            frozen.live = Some(Box::new(LiveOrder {
                preferences,
                sources,
                before_selection,
            }));
            session.frozen = Some(frozen);
        }
        Ok(())
    }

    fn build_choices(
        &self,
        session: &mut Session,
        snapshot: &Snapshot,
        sources: ChoiceSources,
    ) -> Vec<Choice> {
        let focused = snapshot.preedit.segments.get(snapshot.focused_segment);
        let mut choices = mozc_choices(snapshot, usize::MAX);
        let whole = reading(&snapshot.preedit);
        if let Some(segment) = focused {
            let multi = snapshot.preedit.segments.len() > 1;
            self.add_spellings(session, snapshot, &whole, &mut choices);
            if !sources.vocabulary.is_empty() {
                insert_terms(
                    &mut choices,
                    sources.vocabulary.into_iter().take(16),
                    &segment.reading,
                    "学習した語",
                    CandidateSource::Learned,
                    false,
                );
            }
            if let Some(projects) = sources.projects {
                let mut values = projects.lookup(&session.app, &whole);
                let whole_reading = !values.is_empty();
                if !whole_reading && multi {
                    values = projects.lookup(&session.app, &segment.reading);
                }
                insert_terms(
                    &mut choices,
                    values.into_iter(),
                    if whole_reading {
                        &whole
                    } else {
                        &segment.reading
                    },
                    "プロジェクトの語",
                    CandidateSource::Project,
                    whole_reading,
                );
            }
        }
        if let Some(date) = sources.date {
            let values = date.candidates(&whole);
            session.date_candidates = (!values.is_empty()).then(|| (whole.clone(), date));
            insert_terms(
                &mut choices,
                values.into_iter(),
                &whole,
                "日付",
                CandidateSource::Date,
                true,
            );
        } else {
            session.date_candidates = None;
        }
        if sources.emoji {
            insert_emoji(
                &mut choices,
                self.emoji,
                snapshot,
                &whole,
                displayed_choices(session, snapshot),
            );
        }
        if focused.is_some() {
            insert_numerals(&mut choices, snapshot, &whole);
        }
        choices
    }

    /// A successful Mozc selection already moved selected_choice. Keep the
    /// displayed order only when rebuilding would produce exactly these rows.
    /// A change of app or permissions drops frozen before dispatch.
    pub(super) fn can_reuse_choices(&self, session: &Session, snapshot: &Snapshot) -> bool {
        let Some(segment) = snapshot.preedit.segments.get(snapshot.focused_segment) else {
            return false;
        };
        if session.privacy != Privacy::Normal
            || session
                .frozen
                .as_ref()
                .is_none_or(|f| f.live.is_some() || f.sentence().is_some())
            || session.date_candidates.is_some()
            || session
                .choices
                .get(session.selected_choice)
                .is_none_or(|c| c.source != CandidateSource::Mozc || c.value != segment.value)
            || !same_conversion(&session.snapshot, snapshot)
        {
            return false;
        }
        let mut emoji_count = 0;
        for choice in &session.choices {
            match choice.source {
                CandidateSource::Mozc | CandidateSource::English => {}
                CandidateSource::Emoji if self.settings.emoji_dictionary => emoji_count += 1,
                _ => return false,
            }
        }

        // English spellings depend only on unchanged readings and literal
        // typing, which a consumed conversion key preserves. Vocabulary and
        // project permissions, by contrast, can change between two keys.
        if self.learning.as_ref().is_some_and(|learning| {
            learning.read(|s| s.vocabulary(&segment.reading).is_empty()) != Some(true)
        }) {
            return false;
        }
        let whole = match snapshot.preedit.segments.as_slice() {
            [only] => std::borrow::Cow::Borrowed(only.reading.as_str()),
            _ => std::borrow::Cow::Owned(reading(&snapshot.preedit)),
        };
        if self.settings.project_dictionary
            && (!self.projects.lookup(&session.app, &whole).is_empty()
                || (snapshot.preedit.segments.len() > 1
                    && !self
                        .projects
                        .lookup(&session.app, &segment.reading)
                        .is_empty()))
        {
            return false;
        }
        if self.settings.calculated_dates
            && self
                .date
                .as_ref()
                .and_then(dates::Calendar::current)
                .is_some_and(|date| !date.candidates(&whole).is_empty())
        {
            return false;
        }
        // 表記が変わっても既存の絵文字は残る。新しい行が入るときだけ作り直す。
        !self.settings.emoji_dictionary
            || emoji_count == kanade_emoji::LIMIT
            || emoji_terms(self.emoji, snapshot, &whole).is_none_or(|(hits, _, _)| {
                hits.into_iter().all(|value| {
                    session
                        .choices
                        .iter()
                        .any(|c| c.source == CandidateSource::Emoji && c.value == value)
                })
            })
    }

    /// Live and explicit conversion share the same first choice. Freeze the
    /// preference snapshot before selecting it so opening the page cannot
    /// replace the spelling the user just saw.
    pub(super) fn prepare_choices(
        &mut self,
        session: &mut Session,
        snapshot: &mut Snapshot,
        prefer_initial: bool,
    ) -> Result<(), Code> {
        let preferred = self.refresh_choices(session, snapshot);
        if prefer_initial
            && self.settings.learning
            && session.privacy == Privacy::Normal
            && let Some(value) = preferred
            && let Some(focused) = snapshot.preedit.segments.get(snapshot.focused_segment)
        {
            if focused.value != value {
                *snapshot = self
                    .backend
                    .select(session.id, &value)
                    .map_err(|_| Code::Unavailable)?;
                let _ = self.refresh_choices(session, snapshot);
            }
            // Mozc の初期表示と一致しても、学習で優先した表記は再採点で置き換えない。
            session.automatic = true;
        } else if prefer_initial
            && let Some(first) = session.choices.first()
            && first.source == CandidateSource::Numeral
        {
            let choice = first.clone();
            session.preview_base = Some(std::mem::take(snapshot));
            *snapshot = self.choose(session, &choice, false)?;
            session.selected_choice = 0;
            session.automatic = true;
        }
        Ok(())
    }

    pub(super) fn refresh_choices(
        &self,
        session: &mut Session,
        snapshot: &Snapshot,
    ) -> Option<String> {
        session.suggestion_selected = false;
        if !snapshot.converting {
            session.choices = if snapshot.suggesting
                && snapshot.consumed
                && !snapshot.preedit.segments.is_empty()
                && self.suggestions_enabled(session)
                // Only Mozc knows how many characters a romaji key produced.
                && suggestions::within_limit(&snapshot.preedit)
            {
                mozc_choices(snapshot, self.input.suggestions.size.clamp(1, 9) as usize)
            } else {
                Vec::new()
            };
            session.date_candidates = None;
            session.selected_choice = 0;
            session.frozen = None;
            return None;
        }
        let mut preferred = None;
        let focused = snapshot.preedit.segments.get(snapshot.focused_segment);
        let selected = focused.map(|s| s.value.as_str()).unwrap_or("");
        let live = session.frozen.as_mut().and_then(|f| f.live.take());
        let vocabulary = focused
            .filter(|_| self.settings.learning && session.privacy == Privacy::Normal)
            .and_then(|segment| {
                self.learning
                    .as_ref()?
                    .read(|s| s.vocabulary(&segment.reading))
            })
            .unwrap_or_default();
        let date = live
            .as_ref()
            .and_then(|order| order.sources.date)
            .or_else(|| {
                session
                    .date_candidates
                    .as_ref()
                    .filter(|(old, _)| *old == reading(&snapshot.preedit))
                    .map(|(_, date)| *date)
            });
        let sources = self.choice_sources(vocabulary, date);
        let mut deferred = None;
        if let Some(order) = live {
            session.frozen = None;
            if order.before_selection.is_none() && order.sources.same_as(&sources) {
                // Same list: materialize it once with the original preferences.
                deferred = Some(order.preferences);
            } else {
                // A settings change need not change the set of surfaces.
                // Compare through the same all-or-nothing restore as navigation.
                let before = order.before_selection.as_ref().unwrap_or(snapshot);
                let mut old = self.build_choices(session, before, order.sources);
                apply_preferences(&mut old, &order.preferences);
                session.frozen = refine::Frozen::capture(before, &old);
            }
        }
        let mut choices = self.build_choices(session, snapshot, sources);
        if let Some(preferences) = deferred {
            apply_preferences(&mut choices, &preferences);
            session.frozen = refine::Frozen::capture(snapshot, &choices);
        }
        // 同じ一覧を表示している間は、バックグラウンドで決めた順序を保つ。
        let restored = session
            .frozen
            .as_ref()
            .filter(|frozen| {
                frozen.sentence().is_none_or(|sentence| {
                    session.manual
                        && self.settings.llm
                        && (sentence.source != CandidateSource::Date
                            || self.settings.calculated_dates)
                })
            })
            .is_some_and(|frozen| frozen.restore(snapshot, &mut choices));
        if !restored {
            session.frozen = None;
            if self.settings.learning
                && session.privacy == Privacy::Normal
                && let Some(segment) = focused
            {
                let preferences = self
                    .learning
                    .as_ref()
                    .and_then(|l| l.read(|s| s.preferences(&segment.reading)))
                    .unwrap_or_default();
                preferred = apply_preferences(&mut choices, &preferences);
                session.frozen = super::refine::Frozen::capture(snapshot, &choices);
            }
        }
        // 全文候補は文節候補の順序を戻した後に加える。表記が文節と同じでも
        // Mozc が選択したのは文節なので、選択位置はその後ろから探す。
        let sentence = session.frozen.as_ref().and_then(|f| f.sentence());
        if let Some(sentence) = sentence {
            sentence.clone().prepend_sentence(snapshot, &mut choices);
        }
        let offset = usize::from(sentence.is_some());
        session.selected_choice = choices[offset..]
            .iter()
            .position(|c| {
                c.value == selected
                    || (c.source == CandidateSource::Emoji
                        && kanade_emoji::identity(&c.value) == kanade_emoji::identity(selected))
            })
            .map_or(0, |index| index + offset);
        session.choices = choices;
        preferred
    }
    pub(super) fn choose(
        &mut self,
        session: &mut Session,
        choice: &Choice,
        submit: bool,
    ) -> Result<Snapshot, Code> {
        if !self.offered(&session.app, choice) {
            return Err(Code::Stale);
        }
        if choice.source == CandidateSource::Mozc {
            // 文節の比較が終わるまで元の構成を残す。reply で破棄する。
            return if submit {
                self.backend
                    .submit_selected(session.id, &session.snapshot, &choice.value)
            } else {
                self.backend.select(session.id, &choice.value)
            }
            .map_err(|_| Code::Unavailable);
        }
        let base = session.preview_base.as_ref().unwrap_or(&session.snapshot);
        let transient = matches!(
            choice.source,
            CandidateSource::Date
                | CandidateSource::Emoji
                | CandidateSource::Llm
                | CandidateSource::English
                | CandidateSource::Numeral
        );
        // 候補一覧は session.choices から描く。元の Mozc 候補は復帰用に一組だけ残す。
        let (preedit, focused_segment) = if choice.whole_reading {
            if reading(&base.preedit) != choice.reading {
                return Err(Code::Stale);
            }
            let width = utf16_len(&choice.value);
            (
                Preedit {
                    segments: vec![Segment {
                        reading: choice.reading.clone(),
                        value: choice.value.clone(),
                        focused: true,
                        value_utf16: width,
                    }],
                    cursor_utf16: width,
                },
                0,
            )
        } else {
            let mut preedit = base.preedit.clone();
            let segment = preedit
                .segments
                .get_mut(base.focused_segment)
                .ok_or(Code::Stale)?;
            if segment.reading != choice.reading {
                return Err(Code::Stale);
            }
            segment.value.clone_from(&choice.value);
            segment.value_utf16 = utf16_len(&segment.value);
            preedit.cursor_utf16 = preedit.segments.iter().map(|s| s.value_utf16).sum();
            (preedit, base.focused_segment)
        };
        if submit {
            let words: Vec<_> = preedit
                .segments
                .into_iter()
                .map(|s| Word {
                    reading: s.reading,
                    value: s.value,
                })
                .collect();
            let commit = Commit {
                reading: words.iter().map(|w| w.reading.as_str()).collect(),
                value: words.iter().map(|w| w.value.as_str()).collect(),
                words,
                synthetic: true,
                transient,
            };
            self.backend
                .reset(session.id)
                .map_err(|_| Code::Unavailable)?;
            session.preview_base = None;
            return Ok(Snapshot {
                consumed: true,
                commit: Some(commit),
                ..Default::default()
            });
        }
        Ok(Snapshot {
            preedit,
            focused_segment,
            selected: base.selected,
            converting: base.converting,
            suggesting: base.suggesting,
            consumed: true,
            synthetic_preview: true,
            ..Default::default()
        })
    }
    pub(super) fn select_slot(
        &mut self,
        session: &mut Session,
        slot: usize,
        submit: bool,
    ) -> Result<Snapshot, Code> {
        let choice = session.choices.get(slot).cloned().ok_or(Code::Stale)?;
        if !self.offered(&session.app, &choice) {
            return Ok(self.refuse_choice(session));
        }
        let slot = self.withdraw(session, slot);
        // 数字とクリックで確定するのは、選んだ候補が変換範囲全体を覆うときだけ。
        // 全文候補の仮表示で文節が一つにまとまっていても元の文節数で判定する。
        let base = session.preview_base.as_ref().unwrap_or(&session.snapshot);
        let submit = submit && (choice.whole_reading || base.preedit.segments.len() == 1);
        let snapshot = self.choose(session, &choice, submit)?;
        remember_selection(session, &choice);
        session.selected_choice = slot;
        Ok(snapshot)
    }

    pub(super) fn candidate_key(
        &mut self,
        session: &mut Session,
        key: &Key,
    ) -> Result<Option<Snapshot>, Code> {
        if !session.snapshot.converting
            || session.choices.is_empty()
            || (key.modifiers != 0
                && !(key.modifiers == MOD_SHIFT && key.special().is_conversion_key()))
        {
            return Ok(None);
        }
        let digit = key
            .text
            .parse::<usize>()
            .ok()
            .filter(|_| !self.configured_keypad(key))
            .filter(|n| (1..=PAGE_SIZE).contains(n));
        // 設定変更後も、次の描画までは最後に返したページの番号で選ぶ。
        let reserved = session
            .displayed_page_size
            .max(self.settings.page_size as usize);
        let (slot, submit) = if let Some(digit) = digit
            && let Some(page) = session
                .last_event
                .as_ref()
                .and_then(|last| last.reply.candidates.as_ref())
            && page.candidate_revision == session.candidate_revision
            && digit <= page.items.len()
        {
            (page.start as usize + digit - 1, true)
        } else if digit.is_some_and(|n| n <= reserved) {
            // 最終ページの空き番号や、件数を増やしてもまだ表示していない番号。
            return Ok(Some(self.refuse_choice(session)));
        } else {
            match SpecialKey::try_from(key.special).map_err(|_| Code::Invalid)? {
                SpecialKey::Enter => return self.submit_choice(session).map(Some),
                SpecialKey::Space
                | SpecialKey::Down
                | SpecialKey::Up
                | SpecialKey::Henkan
                | SpecialKey::PageDown
                | SpecialKey::PageUp => {
                    let Some(slot) = self.navigation_slot(session, key) else {
                        return Ok(None);
                    };
                    (slot, false)
                }
                _ => return Ok(None),
            }
        };
        let result = self.select_slot(session, slot, submit)?;
        session.automatic = false;
        Ok(Some(result))
    }

    // Enter は表示中の候補を確定するだけで、新たな選択として学習しない。
    // 使えなくなった候補は確定せず、元の変換に戻す。
    fn submit_choice(&mut self, session: &mut Session) -> Result<Snapshot, Code> {
        let choice = session
            .choices
            .get(session.selected_choice)
            .ok_or(Code::Stale)?;
        if choice.source == CandidateSource::Mozc
            && !choice.transliteration
            && !session.snapshot.synthetic_preview
        {
            return self
                .backend
                .submit_selected(session.id, &session.snapshot, &choice.value)
                .map_err(|_| Code::Unavailable);
        }
        if !self.offered(&session.app, choice) {
            return Ok(self.refuse_choice(session));
        }
        let choice = choice.clone();
        self.choose(session, &choice, true)
    }

    pub(super) fn continue_conversion(
        &mut self,
        session: &mut Session,
        key: &Key,
    ) -> Result<Snapshot, Code> {
        if self.displays_withdrawn(session) {
            return self.continue_reading(session, key);
        }
        // Mozc は次の読みを始めるとき、直前の文脈に確定表記が含まれないと
        // 学習の取り消しに必要な履歴を捨てる。文書への反映は一度だけ行う。
        let submitted = if session.snapshot.synthetic_preview {
            self.submit_choice(session)?
        } else {
            self.backend
                .submit(session.id)
                .map_err(|_| Code::Unavailable)?
        };
        let mut committed = submitted.commit.ok_or(Code::Unavailable)?;
        if self.input.numpad == kanade_session::NumpadCharacterForm::DirectInput
            && frontend::is_keypad_character(key)
        {
            // 合成候補の確定でワーカーは待機状態に戻る。テンキーの直接入力が
            // アプリに素通りしないよう、確定とキー入力を一度の編集で反映する。
            committed.value.push_str(&key.text);
            committed.reading.push_str(&key.text);
            committed.transient = true;
            return Ok(Snapshot {
                consumed: true,
                commit: Some(committed),
                ..Default::default()
            });
        }
        let mut context = String::new();
        if session.privacy == Privacy::Normal {
            context.push_str(&session.preceding);
            context.push_str(&committed.value);
            if context.len() > MAX_CONTEXT {
                let mut start = context.len() - MAX_CONTEXT;
                while !context.is_char_boundary(start) {
                    start += 1;
                }
                context.drain(..start);
            }
        }
        let mut next = self.dispatch_key(session, key, &context).inspect_err(|_| {
            // ACK を待つ前に失敗した場合も、先に確定した変換を取り消す。
            if submitted.undo_backend_commit && self.backend.healthy() {
                let _ = self.backend.undo_learning(session.id);
            }
        })?;
        next.undo_backend_commit |= submitted.undo_backend_commit;
        next.commit = Some(append_commit(committed, next.commit.take()));
        Ok(next)
    }
    /// The same where the text shows a candidate that is not one to choose any
    /// more. The user did not choose what is under it, and does not see it, so
    /// nothing is committed. What is typed goes on with the reading instead.
    fn continue_reading(&mut self, session: &mut Session, key: &Key) -> Result<Snapshot, Code> {
        session.snapshot = self.cancel_conversion(session, |_| true)?;
        session.preview_base = None;
        if self.input.numpad == kanade_session::NumpadCharacterForm::DirectInput
            && frontend::is_keypad_character(key)
        {
            // テンキーの直接入力は、前の文字の確定を伴う。ここで確定するものは
            // ないので、本体側のキーで打った文字と同じように読みへ足す。
            let typed = Key {
                keypad: 0,
                ..key.clone()
            };
            return self.dispatch_key(session, &typed, &session.preceding);
        }
        self.dispatch_key(session, key, &session.preceding)
    }

    pub(super) fn delete_selected_history(
        &mut self,
        session: &mut Session,
        passed: bool,
    ) -> Result<Snapshot, Code> {
        let mut unchanged = session.snapshot.clone();
        unchanged.consumed = !passed;
        // 非表示・非公開・合成の候補や、アプリに渡したキーで Mozc の履歴を消さない。
        if passed || session.privacy != Privacy::Normal || !session.snapshot.converting {
            return Ok(unchanged);
        }
        let Some(choice) = session
            .choices
            .get(session.selected_choice)
            .filter(|c| c.source == CandidateSource::Mozc && c.history_deletable)
            .cloned()
        else {
            return Ok(unchanged);
        };
        let snapshot = match self
            .backend
            .delete_candidate_history(session.id, &choice.value)
        {
            Ok(snapshot) => snapshot,
            Err(kanade_session::Error::StaleCandidate) => return Ok(unchanged),
            Err(_) => return Err(Code::Unavailable),
        };
        // 遅延登録で削除した語を復活させない。他の確定や訂正の記録は残す。
        let forget_pending = |s: &mut Session| {
            if let Some(visible) = s.visible.as_mut()
                && let Some(word) = &visible.history_word
                && word.value == choice.value
                && word.reading == choice.reading
            {
                visible.history_word = None;
            }
        };
        for other in self.sessions.values_mut() {
            forget_pending(other);
        }
        forget_pending(session);
        Ok(snapshot)
    }
}

pub(super) fn append_commit(mut prefix: Commit, suffix: Option<Commit>) -> Commit {
    if let Some(suffix) = suffix {
        prefix.reading.push_str(&suffix.reading);
        prefix.value.push_str(&suffix.value);
        prefix.words.extend(suffix.words);
        prefix.transient |= suffix.transient;
    }
    prefix
}

#[cfg(test)]
mod tests;
