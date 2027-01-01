//! Runs the settings in a window that nobody sees, on GPUI's test platform,
//! which the feature `window-tests` brings in.
//! That platform has no input method, and it paints whenever an update leaves
//! the window changed. No test reaches an engine: see `crate::no_engine`.
use super::{text_field::TextField, *};
use gpui::{
    Entity, EntityInputHandler, Focusable, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent,
    PlatformInput, Point, TestAppContext, VisualTestContext,
};

/// The settings on `page`, as they are after an engine has answered.
pub(super) fn open(
    cx: &mut TestAppContext,
    page: SettingsPage,
) -> (Entity<Settings>, &mut VisualTestContext) {
    crate::no_engine::asked();
    cx.update(|cx| {
        text_field::init(cx);
        control::init(cx);
    });
    cx.add_window_view(|_, cx| {
        let mut settings = Settings::new(cx);
        settings.page = page;
        settings.settings_loaded = true;
        settings
    })
}

/// Where a control is, by its element ID, or a text field, by its label.
pub(super) fn center(name: &'static str, cx: &mut VisualTestContext) -> Point<gpui::Pixels> {
    cx.debug_bounds(name)
        .unwrap_or_else(|| panic!("{name} is not on screen"))
        .center()
}

pub(super) fn click(name: &'static str, cx: &mut VisualTestContext) {
    let position = center(name, cx);
    cx.simulate_click(position, Modifiers::none());
}

/// A click whose handlers run and nothing after them: the work they start in
/// the background waits, as it does while the thread of the window is theirs.
#[cfg(windows)]
pub(super) fn click_only(name: &'static str, cx: &mut VisualTestContext) {
    let position = center(name, cx);
    cx.update(|window, cx| {
        window.dispatch_event(press(position, Modifiers::none()), cx);
        window.dispatch_event(release(position), cx);
    });
}

/// What an input method is composing, and below what it commits. The platform
/// hands both to the field that has the focus.
pub(super) fn compose(field: &Entity<TextField>, text: &str, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        assert!(field.read(cx).focus_handle(cx).is_focused(window));
        field.update(cx, |field, cx| {
            field.replace_and_mark_text_in_range(None, text, None, window, cx)
        })
    });
}
pub(super) fn commit(field: &Entity<TextField>, text: &str, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        assert!(field.read(cx).focus_handle(cx).is_focused(window));
        field.update(cx, |field, cx| {
            field.replace_text_in_range(None, text, window, cx)
        })
    });
}

pub(super) fn press(position: Point<gpui::Pixels>, modifiers: Modifiers) -> PlatformInput {
    PlatformInput::MouseDown(MouseDownEvent {
        button: MouseButton::Left,
        position,
        modifiers,
        click_count: 1,
        first_mouse: false,
    })
}

pub(super) fn release(position: Point<gpui::Pixels>) -> PlatformInput {
    PlatformInput::MouseUp(MouseUpEvent {
        button: MouseButton::Left,
        position,
        modifiers: Modifiers::none(),
        click_count: 1,
    })
}
