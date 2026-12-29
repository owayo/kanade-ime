use kanade_ipc::{CandidateItem, CandidatePage};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, rc::Retained, runtime::AnyObject, sel};
use objc2_app_kit::{
    NSBackgroundColorAttributeName, NSBox, NSBoxType, NSButton, NSColor, NSFont,
    NSFontAttributeName, NSForegroundColorAttributeName, NSLineBreakMode, NSPanel, NSScreen,
    NSTextAlignment, NSTextField, NSView,
};
use objc2_foundation::{
    NSAttributedString, NSDictionary, NSMutableAttributedString, NSPoint, NSRange, NSRect, NSSize,
    NSString,
};

fn text(value: &str, font: &NSFont, color: &NSColor) -> Retained<NSAttributedString> {
    let attributes = NSDictionary::from_slices(
        &[unsafe { NSFontAttributeName }, unsafe {
            NSForegroundColorAttributeName
        }],
        &[font as &AnyObject, color as &AnyObject],
    );
    // The dictionary contains the documented NSFont and NSColor attribute values.
    unsafe {
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &NSString::from_str(value),
            Some(&attributes),
        )
    }
}

fn annotation(item: &CandidateItem) -> &str {
    match item.annotation.as_str() {
        "ひらがな" | "カタカナ" | "アルファベット" => "",
        value => value,
    }
}

fn same_label(a: &CandidateItem, b: &CandidateItem, suggestion: bool) -> bool {
    (suggestion || a.number == b.number)
        && a.ai_recommended == b.ai_recommended
        && a.value == b.value
        && annotation(a) == annotation(b)
}

struct Row {
    button: Retained<NSButton>,
    normal: Retained<NSMutableAttributedString>,
    selected: Retained<NSMutableAttributedString>,
    width: f64,
}

impl Row {
    fn select(&self, selected: bool) {
        self.button.setAttributedTitle(if selected {
            &self.selected
        } else {
            &self.normal
        });
    }

    fn new(
        button: Retained<NSButton>,
        item: &CandidateItem,
        suggestion: bool,
        font_size: f64,
        selected: bool,
    ) -> Self {
        let font = NSFont::systemFontOfSize(font_size);
        let small = NSFont::systemFontOfSize((font_size * 0.78).max(11.0));
        let secondary = NSColor::secondaryLabelColor();
        let title = NSMutableAttributedString::new();
        if !suggestion {
            title.appendAttributedString(&text(&format!("{}   ", item.number), &small, &secondary));
        }
        let badge = item.ai_recommended.then(|| {
            let badge = text(" AI ", &small, &NSColor::textBackgroundColor());
            let range = NSRange::new(title.length(), badge.length());
            title.appendAttributedString(&badge);
            unsafe {
                title.addAttribute_value_range(
                    NSBackgroundColorAttributeName,
                    &NSColor::labelColor(),
                    range,
                );
            }
            title.appendAttributedString(&text("  ", &small, &secondary));
            range
        });
        title.appendAttributedString(&text(&item.value, &font, &NSColor::labelColor()));
        let note = annotation(item);
        if !note.is_empty() {
            title.appendAttributedString(&text(&format!("   {note}"), &small, &secondary));
        }

        // Both states share the same glyphs and metrics. AppKit ranges count UTF-16 units.
        let focused = NSMutableAttributedString::new();
        focused.appendAttributedString(&title);
        unsafe {
            focused.addAttribute_value_range(
                NSForegroundColorAttributeName,
                &NSColor::whiteColor(),
                NSRange::new(0, title.length()),
            );
            if let Some(range) = badge {
                focused.addAttribute_value_range(
                    NSForegroundColorAttributeName,
                    &NSColor::textBackgroundColor(),
                    range,
                );
            }
        }
        let mut row = Self {
            button,
            normal: title,
            selected: focused,
            width: 0.0,
        };
        row.select(selected);
        row.width = row.button.fittingSize().width + 32.0;
        row
    }
}

pub(super) struct Content {
    pub(super) view: Retained<NSView>,
    pub(super) size: NSSize,
    rows: Vec<Row>,
    highlight: Retained<NSBox>,
    footer: Retained<NSTextField>,
    footer_width: f64,
}

const FOOTER_HEIGHT: f64 = 25.0;

fn font_size(page: &CandidatePage) -> f64 {
    f64::from(page.font_size.clamp(12.0, 40.0))
}

fn visible_width(mtm: MainThreadMarker) -> f64 {
    // Use the same screen as the controller when it places the panel at the caret.
    NSScreen::mainScreen(mtm).map_or(f64::INFINITY, |screen| screen.visibleFrame().size.width)
}

fn panel_width(required: f64, font: f64, available: f64) -> f64 {
    // Both native frontends allow up to 30 em, including padding and the badge.
    required.ceil().max(200.0).min(30.0 * font).min(available)
}

impl Content {
    pub(super) fn new(
        page: &CandidatePage,
        target: Option<&AnyObject>,
        mtm: MainThreadMarker,
    ) -> Self {
        let view = NSView::initWithFrame(NSView::alloc(mtm), NSRect::default());
        let highlight = NSBox::initWithFrame(NSBox::alloc(mtm), NSRect::default());
        highlight.setBoxType(NSBoxType::Custom);
        highlight.setBorderWidth(0.0);
        highlight.setCornerRadius(4.0);
        highlight.setFillColor(&NSColor::selectedContentBackgroundColor());
        view.addSubview(&highlight);
        let mut rows = Vec::with_capacity(page.items.len());
        for (row, item) in page.items.iter().enumerate() {
            let button = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::new(),
                    target,
                    target.map(|_| sel!(chooseCandidate:)),
                    mtm,
                )
            };
            button.setTag(row as isize);
            button.setBordered(false);
            button.setAlignment(NSTextAlignment::Left);
            button.setUsesSingleLineMode(true);
            button.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            view.addSubview(&button);
            rows.push(Row::new(
                button,
                item,
                page.suggestion,
                font_size(page),
                page.highlighted_row() == Some(row as u32),
            ));
        }
        let footer = NSTextField::labelWithString(&NSString::new(), mtm);
        footer.setTextColor(Some(&NSColor::secondaryLabelColor()));
        footer.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        view.addSubview(&footer);
        let mut content = Self {
            view,
            size: NSSize::default(),
            rows,
            highlight,
            footer,
            footer_width: 0.0,
        };
        content.update(None, page);
        content
    }

    pub(super) fn choice(
        &self,
        page: &CandidatePage,
        button: &NSButton,
    ) -> Option<kanade_ipc::CandidateHandle> {
        let row = usize::try_from(button.tag()).ok()?;
        if !std::ptr::eq(&*self.rows.get(row)?.button, button) {
            return None;
        }
        page.items.get(row)?.handle
    }

    fn update(&mut self, previous: Option<&CandidatePage>, page: &CandidatePage) {
        let selected = page.highlighted_row();
        let old_selected = previous.and_then(CandidatePage::highlighted_row);
        let font = font_size(page);
        let new_font = previous.is_none_or(|old| font_size(old) != font);
        if let Some(old) = previous {
            for (index, (row, item)) in self.rows.iter_mut().zip(&page.items).enumerate() {
                let current = Some(index as u32);
                if new_font || !same_label(&old.items[index], item, page.suggestion) {
                    *row = Row::new(
                        row.button.clone(),
                        item,
                        page.suggestion,
                        font,
                        selected == current,
                    );
                } else if selected != old_selected
                    && (current == old_selected || current == selected)
                {
                    row.select(selected == current);
                }
            }
        }
        let measure_footer = previous.is_none_or(|old| {
            !page.suggestion
                && (old.total != page.total
                    || old.refinement_pending != page.refinement_pending
                    || old.refinement_outcome != page.refinement_outcome)
        });
        if measure_footer {
            // Reserve space for every index up to the total, including transitions like 9 → 10.
            let sample = if page.suggestion {
                CandidatePage {
                    suggestion: true,
                    ..Default::default()
                }
                .status_line()
            } else {
                let digits = page.total.max(1).ilog10() as usize + 1;
                let status = page.status_line();
                let suffix = status.trim_start_matches(|c: char| c.is_ascii_digit());
                format!("{}{suffix}", "0".repeat(digits))
            };
            self.footer.setStringValue(&NSString::from_str(&sample));
            self.footer_width = self.footer.fittingSize().width + 24.0;
        }
        if measure_footer
            || previous.is_some_and(|old| {
                if page.suggestion {
                    old.suggestion_selected != page.suggestion_selected
                } else {
                    old.selected != page.selected
                }
            })
        {
            self.footer
                .setStringValue(&NSString::from_str(&page.status_line()));
        }

        let row_height = font + 12.0;
        let height = self.rows.len() as f64 * row_height + FOOTER_HEIGHT + 8.0;
        let y = |row: usize| height - 4.0 - row_height * (row as f64 + 1.0);
        let required = self
            .rows
            .iter()
            .fold(self.footer_width, |width, row| width.max(row.width));
        let width = panel_width(required, font, visible_width(self.view.mtm()));
        let layout = self.size != NSSize::new(width, height);
        if layout {
            self.size = NSSize::new(width, height);
            self.view.setFrame(NSRect::new(NSPoint::ZERO, self.size));
            for (row, entry) in self.rows.iter().enumerate() {
                entry.button.setFrame(NSRect::new(
                    NSPoint::new(12.0, y(row)),
                    NSSize::new(width - 24.0, row_height),
                ));
            }
            self.footer.setFrame(NSRect::new(
                NSPoint::new(12.0, 5.0),
                NSSize::new(width - 24.0, FOOTER_HEIGHT - 5.0),
            ));
        }
        if layout || selected != old_selected {
            self.highlight
                .setFrame(selected.map_or_else(NSRect::default, |row| {
                    NSRect::new(
                        NSPoint::new(4.0, y(row as usize)),
                        NSSize::new(self.size.width - 8.0, row_height),
                    )
                }));
        }
    }
}

pub(super) fn present(
    slot: &mut Option<Content>,
    panel: &NSPanel,
    previous: Option<&CandidatePage>,
    page: &CandidatePage,
    target: Option<&AnyObject>,
    mtm: MainThreadMarker,
) -> NSSize {
    if let (Some(content), Some(old)) = (slot.as_mut(), previous)
        && old.start == page.start
        && old.suggestion == page.suggestion
        && old.items.len() == page.items.len()
    {
        content.update(Some(old), page);
        content.size
    } else {
        // Detach obsolete buttons so a queued action from a previous page cannot select a new row.
        let content = Content::new(page, target, mtm);
        panel.setContentView(Some(&content.view));
        slot.insert(content).size
    }
}

pub(super) fn hide(slot: &mut Option<Content>, panel: &NSPanel) {
    panel.orderOut(None);
    panel.setContentView(None);
    slot.take();
}

// The packaged --check and the synthetic benchmark run this on the AppKit main thread.
pub(super) fn check(mtm: MainThreadMarker) {
    let mut page = CandidatePage {
        items: vec![
            CandidateItem {
                value: "候補".into(),
                number: 1,
                ..Default::default()
            },
            CandidateItem {
                value: "👩‍💻".into(),
                number: 2,
                ai_recommended: true,
                ..Default::default()
            },
        ],
        suggestion: true,
        total: 2,
        ..Default::default()
    };
    let mut content = Content::new(&page, None, mtm);
    let first = content.rows[0].button.clone();
    let second = content.rows[1].button.clone();
    let label = content.rows[0].normal.clone();
    let footer = content.footer.clone();
    let size = content.size;
    assert_eq!(first.attributedTitle().string().to_string(), "候補");
    assert_eq!(first.tag(), 0);
    assert_eq!(content.highlight.frame().size.height, 0.0);
    for selected in [0, 1, 0] {
        let old = page.clone();
        page.suggestion_selected = true;
        page.selected = selected;
        page.items[0].handle = Some(kanade_ipc::CandidateHandle {
            candidate_revision: u64::from(selected) + 1,
            ..Default::default()
        });
        content.update(Some(&old), &page);
        assert!(std::ptr::eq(&*first, &*content.rows[0].button));
        assert!(std::ptr::eq(&*second, &*content.rows[1].button));
        assert!(std::ptr::eq(&*label, &*content.rows[0].normal));
        assert!(std::ptr::eq(&*footer, &*content.footer));
        assert_eq!(content.choice(&page, &first), page.items[0].handle);
        assert_eq!(footer.stringValue().to_string(), page.status_line());
        assert_eq!(content.size, size);
        assert_eq!(
            content.highlight.frame().origin.y,
            content.rows[selected as usize].button.frame().origin.y
        );
        assert_eq!(second.attributedTitle().string().to_string(), " AI   👩‍💻");
    }
    let old = page.clone();
    page.items[1].annotation = "注釈".into();
    page.items[1].ai_recommended = false;
    content.update(Some(&old), &page);
    assert_eq!(second.attributedTitle().string().to_string(), "👩‍💻   注釈");
    assert!(std::ptr::eq(&*label, &*content.rows[0].normal));
    let old = page.clone();
    page.font_size = 40.0;
    content.update(Some(&old), &page);
    assert!(content.size.height > size.height);
    page.items.truncate(1);
    page.suggestion = false;
    let replacement = Content::new(&page, None, mtm);
    assert!(replacement.choice(&page, &first).is_none());
    assert_eq!(
        replacement.rows[0]
            .button
            .attributedTitle()
            .string()
            .to_string(),
        "1   候補"
    );

    let screen = visible_width(mtm);
    assert!(replacement.size.width <= 200.0);
    let mut content = replacement;
    for font in [12.0, 17.0, 40.0] {
        let old = page.clone();
        page.font_size = font;
        page.items[0].value = "あ".repeat(20);
        page.items[0].ai_recommended = true;
        content.update(Some(&old), &page);
        let row = &content.rows[0];
        assert_eq!(content.size.width, row.width.ceil().min(screen));
        if row.width <= screen {
            assert!(row.button.frame().size.width >= row.button.fittingSize().width);
        }
    }
}

#[test]
fn width_tracks_the_font_and_never_exceeds_the_visible_frame() {
    for font in [12.0, 17.0, 40.0] {
        let required = 20.0 * font + 96.0;
        assert_eq!(panel_width(required, font, 1920.0), required);
        assert_eq!(panel_width(100.0, font, 1920.0), 200.0);
        assert_eq!(panel_width(2000.0, font, 1920.0), 30.0 * font);
        assert_eq!(panel_width(required, font, 320.0), 320.0);
        assert_eq!(panel_width(100.0, font, 180.0), 180.0);
    }
}
