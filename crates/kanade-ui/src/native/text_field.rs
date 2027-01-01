// SPDX-License-Identifier: Apache-2.0
// Adapted from gpui-pre 0.3.12, examples/input.rs. See ../../LICENSE-APACHE.
// Selection, marked text and candidate placement use the native UTF-16 contract.
use crate::edit_buffer::EditBuffer;
use std::ops::{Deref, DerefMut, Range};

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, FocusHandle, Focusable, GlobalElementId, KeyBinding, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ShapedLine,
    SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill, hsla,
    point, prelude::*, px, relative, rgb, rgba, size, white,
};
use unicode_segmentation::*;

actions!(
    kanade_text_field,
    [
        Backspace,
        NextField,
        PreviousField,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        ShowCharacterPalette,
        Paste,
        Cut,
        Copy,
    ]
);

pub(super) struct TextField {
    focus_handle: FocusHandle,
    buffer: EditBuffer,
    placeholder: SharedString,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
    scroll_x: Pixels,
    was_focused: bool,
}

impl TextField {
    fn next_field(&mut self, _: &NextField, window: &mut Window, cx: &mut Context<Self>) {
        window.focus_next(cx);
    }
    fn previous_field(&mut self, _: &PreviousField, window: &mut Window, cx: &mut Context<Self>) {
        window.focus_prev(cx);
    }
    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.start, window, cx)
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), window, cx);
        } else {
            self.move_to(self.selected_range.end, window, cx)
        }
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.content.len(), window, cx)
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                window.play_system_bell();
                return;
            }
            self.select_to(prev, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if self.cursor_offset() == next {
                window.play_system_bell();
                return;
            }
            self.select_to(next, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.enabled {
            return;
        }
        window.focus(&self.focus_handle, cx);
        self.is_selecting = true;
        window.request_virtual_keyboard();

        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), window, cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text.replace("\n", " "), window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        self.copy_selection(cx);
    }
    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.copy_selection(cx) {
            self.replace_text_in_range(None, "", window, cx)
        }
    }
    fn copy_selection(&self, cx: &mut Context<Self>) -> bool {
        let text = self.selected_text();
        if text.is_empty() {
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        true
    }

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        let offset = self.clamp(offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify()
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }

        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        line.closest_index_for_x(position.x - bounds.left() + self.scroll_x)
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        let offset = self.clamp(offset);
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify()
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }
}

impl EntityInputHandler for TextField {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.buffer.replace(range_utf16, new_text, None) {
            return;
        }
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .buffer
            .replace(range_utf16, new_text, Some(new_selected_range_utf16))
        {
            return;
        }
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        if last_layout.text.as_ref() != self.content.as_str() {
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(
                bounds.left() + last_layout.x_for_index(range.start) - self.scroll_x,
                bounds.top(),
            ),
            point(
                bounds.left() + last_layout.x_for_index(range.end) - self.scroll_x,
                bounds.bottom(),
            ),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let last_layout = self.last_layout.as_ref()?;

        if last_layout.text.as_ref() != self.content.as_str() {
            return None;
        }
        let utf8_index = last_layout.closest_index_for_x(line_point.x + self.scroll_x);
        Some(self.offset_to_utf16(utf8_index))
    }
}

/// Whether a composition ends when the focus leaves its field. On Windows
/// GPUI has the input method end it once no field takes text, and the string
/// that comes back finds no field. On macOS nobody tells the input method: it
/// goes on with the composition when the field has the focus again, so the
/// field keeps its mark for the next string to replace.
const COMPOSITION_ENDS_WITH_FOCUS: bool = cfg!(windows);

/// The windows whose input method still holds a composition that a field left
/// behind. Windows hands the string of it to the next field that takes text.
/// GPUI ends the composition after a frame in which no field does, and has no
/// other call for it, so the fields of these windows wait for such a frame.
#[derive(Default)]
struct EndingCompositions(Vec<gpui::WindowId>);
impl gpui::Global for EndingCompositions {}

fn composition_is_ending(window: &Window, cx: &App) -> bool {
    cx.try_global::<EndingCompositions>()
        .is_some_and(|ending| ending.0.contains(&window.window_handle().window_id()))
}
fn end_composition(window: &Window, cx: &mut App) {
    if composition_is_ending(window, cx) {
        return;
    }
    let id = window.window_handle().window_id();
    cx.default_global::<EndingCompositions>().0.push(id);
    // A callback runs as a frame of the platform begins. GPUI also paints on
    // its own before it handles a key, so only the second callback is sure to
    // follow a whole frame.
    window.on_next_frame(move |window, _| {
        window.on_next_frame(move |window, cx| {
            cx.default_global::<EndingCompositions>()
                .0
                .retain(|window| *window != id);
            window.refresh();
        });
    });
}

struct TextElement {
    input: Entity<TextField>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
    scroll_x: Pixels,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let (newly_focused, left_composing) = self.input.update(cx, |input, _| {
            let has_focus = input.focus_handle.is_focused(window);
            let focused = input.enabled && has_focus;
            let newly_focused = focused && !input.was_focused;
            input.was_focused = focused;
            // What the field shows is its text from now on.
            let left_composing =
                COMPOSITION_ENDS_WITH_FOCUS && !has_focus && input.marked_range.take().is_some();
            (newly_focused, left_composing)
        });
        if newly_focused {
            window.request_autoscroll(bounds.dilate(px(6.)));
        }
        if left_composing {
            end_composition(window, cx);
            // This frame was laid out while the field counted as composing,
            // and no entity can be notified before it is painted.
            let input = self.input.clone();
            window.defer(cx, move |_, cx| input.update(cx, |_, cx| cx.notify()));
        }
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let style = window.text_style();

        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), hsla(0., 0., 0., 0.2))
        } else {
            (SharedString::from(content), style.color)
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked_range) = input.marked_range.as_ref() {
            vec![
                TextRun {
                    len: marked_range.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked_range.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        let cursor_pos = line.x_for_index(cursor);
        let visible = (bounds.size.width - px(3.)).max(px(1.));
        let scroll_x = input
            .scroll_x
            .max(cursor_pos - visible)
            .min(cursor_pos)
            .max(px(0.));
        let cursor_pos = cursor_pos - scroll_x;
        let (selection, cursor) = if selected_range.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + cursor_pos, bounds.top()),
                        size(px(2.), bounds.bottom() - bounds.top()),
                    ),
                    gpui::blue(),
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        point(
                            bounds.left() + line.x_for_index(selected_range.start) - scroll_x,
                            bounds.top(),
                        ),
                        point(
                            bounds.left() + line.x_for_index(selected_range.end) - scroll_x,
                            bounds.bottom(),
                        ),
                    ),
                    rgba(0x3311ff30),
                )),
                None,
            )
        };
        PrepaintState {
            line: Some(line),
            cursor,
            selection,
            scroll_x,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        if !composition_is_ending(window, cx) {
            window.handle_input(
                &focus_handle,
                ElementInputHandler::new(bounds, self.input.clone()),
                cx,
            );
        }
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection)
        }
        let line = prepaint.line.take().unwrap();
        let _ = line.paint(
            point(bounds.left() - prepaint.scroll_x, bounds.top()),
            window.line_height(),
            gpui::TextAlign::Left,
            None,
            window,
            cx,
        );

        if self.input.read(cx).enabled
            && focus_handle.is_focused(window)
            && let Some(cursor) = prepaint.cursor.take()
        {
            window.paint_quad(cursor);
        }

        self.input.update(cx, |input, _cx| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
            input.scroll_x = prepaint.scroll_x;
        });
    }
}

impl Render for TextField {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id(("text-field", cx.entity_id()))
            .role(gpui::Role::TextInput)
            .aria_label(self.placeholder.clone())
            .aria_value(SharedString::from(self.content.clone()))
            .min_w_0()
            .w_full()
            .overflow_hidden()
            .border_1()
            .border_color(rgb(0xd9dde5))
            .rounded_md()
            .flex()
            .key_context("KanadeTextField")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::next_field))
            .on_action(cx.listener(Self::previous_field))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .debug_selector({
                let label = self.placeholder.clone();
                move || label.to_string()
            })
            .bg(white())
            .focus(|style| style.border_color(rgb(0x315fcd)))
            .when(!self.enabled, |field| {
                field
                    .aria_description("この項目は編集できません。")
                    .text_color(rgb(0x657080))
                    .cursor_default()
            })
            .line_height(px(24.))
            .text_size(px(15.))
            .child(
                div()
                    .h(px(24. + 6. * 2.))
                    .w_full()
                    .p(px(6.))
                    .bg(white())
                    .child(TextElement { input: cx.entity() }),
            )
    }
}

impl Focusable for TextField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextField {
    pub(super) fn new(label: &'static str, value: String, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle().tab_index(0).tab_stop(true),
            buffer: EditBuffer::new(value),
            placeholder: label.into(),
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
            scroll_x: px(0.),
            was_focused: false,
        }
    }

    pub(super) fn text(&self) -> String {
        self.content.to_string()
    }
    pub(super) fn composing(&self) -> bool {
        self.marked_range.is_some()
    }
    pub(super) fn enable(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.enabled = enabled;
        self.focus_handle = self.focus_handle.clone().tab_stop(enabled);
        cx.notify();
    }
}

pub(super) fn init(cx: &mut App) {
    let context = Some("KanadeTextField");
    cx.bind_keys([
        KeyBinding::new("tab", NextField, context),
        KeyBinding::new("shift-tab", PreviousField, context),
        KeyBinding::new("backspace", Backspace, context),
        KeyBinding::new("delete", Delete, context),
        KeyBinding::new("left", Left, context),
        KeyBinding::new("right", Right, context),
        KeyBinding::new("shift-left", SelectLeft, context),
        KeyBinding::new("shift-right", SelectRight, context),
        KeyBinding::new("home", Home, context),
        KeyBinding::new("end", End, context),
        KeyBinding::new("cmd-a", SelectAll, context),
        KeyBinding::new("cmd-c", Copy, context),
        KeyBinding::new("cmd-x", Cut, context),
        KeyBinding::new("cmd-v", Paste, context),
        KeyBinding::new("ctrl-a", SelectAll, context),
        KeyBinding::new("ctrl-c", Copy, context),
        KeyBinding::new("ctrl-x", Cut, context),
        KeyBinding::new("ctrl-v", Paste, context),
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, context),
    ]);
}

impl Deref for TextField {
    type Target = EditBuffer;
    fn deref(&self) -> &EditBuffer {
        &self.buffer
    }
}
impl DerefMut for TextField {
    fn deref_mut(&mut self) -> &mut EditBuffer {
        &mut self.buffer
    }
}

/// Windows asks for a frame only when no input message waits, so a key and a
/// click that are queued together are handled with nothing painted between
/// them. Handing both to the window inside one update gives that order; the
/// test platform paints after the update.
#[cfg(all(test, feature = "window-tests"))]
mod tests {
    use super::{
        super::testing::{press, release},
        *,
    };
    use gpui::{
        KeyDownEvent, Keystroke, Modifiers, PlatformInput, TestAppContext, VisualTestContext,
    };

    struct Host {
        field: Entity<TextField>,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().w(px(320.)).child(self.field.clone())
        }
    }
    fn open<'a>(
        cx: &'a mut TestAppContext,
        text: &str,
    ) -> (Entity<TextField>, &'a mut VisualTestContext) {
        cx.update(init);
        let (host, cx) = cx.add_window_view(|_, cx| Host {
            field: cx.new(|cx| TextField::new("field", text.into(), cx)),
        });
        (host.read_with(cx, |host, _| host.field.clone()), cx)
    }
    /// Where byte `index` is on the line as it was last painted.
    fn painted(
        field: &Entity<TextField>,
        cx: &mut VisualTestContext,
        index: usize,
    ) -> Point<Pixels> {
        field.read_with(cx, |field, _| {
            let bounds = field.last_bounds.unwrap();
            let x = field.last_layout.as_ref().unwrap().x_for_index(index);
            point(bounds.left() + x - field.scroll_x, bounds.center().y)
        })
    }
    fn key(name: &'static str) -> PlatformInput {
        PlatformInput::KeyDown(KeyDownEvent {
            keystroke: Keystroke::parse(name).unwrap(),
            is_held: false,
            prefer_character_input: false,
        })
    }
    fn state(field: &Entity<TextField>, cx: &mut VisualTestContext) -> (String, Range<usize>) {
        field.read_with(cx, |field, _| (field.text(), field.selected_range.clone()))
    }

    #[gpui::test]
    fn a_click_before_the_next_paint_stays_inside_the_text(cx: &mut TestAppContext) {
        let (field, cx) = open(cx, "かなもじ");
        let end = painted(&field, cx, 12);
        let delete_and_click = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                window.dispatch_event(key("backspace"), cx);
                window.dispatch_event(press(end, Modifiers::none()), cx);
                window.dispatch_event(release(end), cx);
            });
        };
        cx.simulate_click(end, Modifiers::none());
        assert_eq!(state(&field, cx), ("かなもじ".into(), 12..12));
        delete_and_click(cx);
        assert_eq!(state(&field, cx), ("かなも".into(), 9..9));
        cx.simulate_input("x");
        assert_eq!(state(&field, cx), ("かなもx".into(), 10..10));
        // Backspace held down goes on deleting.
        delete_and_click(cx);
        delete_and_click(cx);
        cx.simulate_keystrokes("backspace");
        assert_eq!(state(&field, cx), ("か".into(), 3..3));
    }

    #[gpui::test]
    fn a_click_before_the_next_paint_lands_between_characters(cx: &mut TestAppContext) {
        let (field, cx) = open(cx, "abcdefgh");
        let end = painted(&field, cx, 8);
        let fourth = painted(&field, cx, 4);
        cx.simulate_click(end, Modifiers::none());
        cx.update(|window, cx| {
            window.dispatch_event(key("ctrl-a"), cx);
            // The input method commits two characters of three bytes each.
            field.update(cx, |field, cx| {
                field.replace_text_in_range(None, "奏者", window, cx)
            });
            window.dispatch_event(press(fourth, Modifiers::none()), cx);
            window.dispatch_event(release(fourth), cx);
        });
        assert_eq!(state(&field, cx), ("奏者".into(), 3..3));
        cx.simulate_input("x");
        assert_eq!(state(&field, cx), ("奏x者".into(), 4..4));
    }

    #[gpui::test]
    fn a_selection_up_to_the_old_end_is_copied_and_cut(cx: &mut TestAppContext) {
        let (field, cx) = open(cx, "かなもじ");
        let end = painted(&field, cx, 12);
        let second = painted(&field, cx, 3);
        cx.simulate_click(second, Modifiers::none());
        cx.update(|window, cx| {
            window.dispatch_event(key("delete"), cx);
            window.dispatch_event(press(end, Modifiers::shift()), cx);
            window.dispatch_event(release(end), cx);
        });
        assert_eq!(state(&field, cx), ("かもじ".into(), 3..9));
        for (keys, left) in [("ctrl-c", "かもじ"), ("ctrl-x", "か")] {
            cx.write_to_clipboard(ClipboardItem::new_string(String::new()));
            cx.simulate_keystrokes(keys);
            let copied = cx.read_from_clipboard().and_then(|item| item.text());
            assert_eq!(copied.as_deref(), Some("もじ"), "{keys}");
            assert_eq!(state(&field, cx).0, left);
        }
    }

    #[gpui::test]
    fn a_click_after_a_paint_keeps_its_place(cx: &mut TestAppContext) {
        let (field, cx) = open(cx, "かなもじ");
        let (middle, end) = (painted(&field, cx, 6), painted(&field, cx, 12));
        cx.simulate_click(middle, Modifiers::none());
        assert_eq!(state(&field, cx), ("かなもじ".into(), 6..6));
        cx.simulate_click(end, Modifiers::none());
        cx.simulate_keystrokes("backspace");
        cx.simulate_click(end, Modifiers::none());
        assert_eq!(state(&field, cx), ("かなも".into(), 9..9));
        cx.simulate_click(middle, Modifiers::none());
        cx.simulate_input("x");
        assert_eq!(state(&field, cx), ("かなxも".into(), 7..7));
    }
}
