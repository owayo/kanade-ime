use super::*;
use std::{cell::OnceCell, sync::Mutex};
use windows::{
    Win32::{
        Graphics::{
            Direct2D::{Common::*, *},
            DirectWrite::*,
            Gdi::*,
        },
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};
static CLASS_USERS: Mutex<usize> = Mutex::new(0);
const CLASS: PCWSTR = w!("KanadeCandidateWindow");
const ROW_INSET: f32 = 8.0;
const FOOTER_INSET: f32 = 10.0;
const BADGE_SPACE: f32 = 40.0;

pub struct CandidateWindow {
    hwnd: HWND,
    owner: HWND,
    state: Rc<Paint>,
}
struct RenderResources {
    target: ID2D1HwndRenderTarget,
    ink: ID2D1SolidColorBrush,
    accent: ID2D1SolidColorBrush,
}

impl RenderResources {
    fn resize(&self, dimensions: LPARAM) -> Result<()> {
        // WM_SIZE packs the client width and height in pixels, independent of DPI.
        let size = D2D_SIZE_U {
            width: (dimensions.0 as u32 & 0xffff).max(1),
            height: (dimensions.0 as u32 >> 16).max(1),
        };
        unsafe { self.target.Resize(&size) }
    }
}

#[derive(Clone, Default)]
struct DisplayRow {
    number: Option<u32>,
    value: String,
    annotation: String,
    label: Vec<u16>,
    // DirectWrite measures in DIPs. Moving to a new monitor only changes the pixel scale.
    measured: Cell<Option<(f32, f32)>>,
    ai_recommended: bool,
    handle: Option<ipc::CandidateHandle>,
}

impl DisplayRow {
    fn update(&mut self, item: &ipc::CandidateItem, suggestion: bool) {
        // Handles expire with each revision, even when the label is identical.
        self.handle = item.handle;
        self.ai_recommended = item.ai_recommended;
        let number = (!suggestion).then_some(item.number);
        let annotation = match item.annotation.as_str() {
            "ひらがな" | "カタカナ" | "アルファベット" => "",
            other => other,
        };
        if !self.label.is_empty()
            && self.number == number
            && self.value == item.value
            && self.annotation == annotation
        {
            return;
        }
        self.number = number;
        self.value.clone_from(&item.value);
        annotation.clone_into(&mut self.annotation);
        self.label.clear();
        self.measured.set(None);
        if let Some(number) = number {
            self.label.extend(number.to_string().encode_utf16());
            self.label.extend("  ".encode_utf16());
        }
        self.label.extend(item.value.encode_utf16());
        self.label.extend("   ".encode_utf16());
        self.label.extend(annotation.encode_utf16());
        #[cfg(test)]
        tests::record(|stats| stats.labels += 1);
    }
}

#[derive(Clone, Default)]
struct DisplayPage {
    rows: Vec<DisplayRow>,
    highlighted: Option<u32>,
    footer: Vec<u16>,
}

impl DisplayPage {
    fn update(&mut self, page: &ipc::CandidatePage) {
        self.rows.resize_with(page.items.len(), DisplayRow::default);
        for (row, item) in self.rows.iter_mut().zip(&page.items) {
            row.update(item, page.suggestion);
        }
        self.highlighted = page.highlighted_row();
        self.footer.clear();
        self.footer.extend(page.status_line().encode_utf16());
        #[cfg(test)]
        tests::record(|stats| stats.footers += 1);
    }

    fn preferred_width(&self, drawing: &CandidateDrawing) -> Result<f32> {
        let font = drawing.font_size.get();
        let format = drawing.text.try_borrow().map_err(|_| failure())?;
        // Both native frontends allow up to 30 em, including padding and the badge.
        let limit = 30.0 * font;
        let mut width = drawing
            .measure(&self.footer, &drawing.footer)
            .unwrap_or(limit)
            + 2.0 * FOOTER_INSET;
        for row in &self.rows {
            let label = match row.measured.get() {
                Some((size, width)) if size == font => width,
                _ => {
                    let Ok(width) = drawing.measure(&row.label, &format) else {
                        return Ok(limit);
                    };
                    row.measured.set(Some((font, width)));
                    width
                }
            };
            let badge = if row.ai_recommended { BADGE_SPACE } else { 0.0 };
            width = width.max(label + 2.0 * ROW_INSET + badge);
        }
        Ok(width.ceil().max(200.0).min(limit))
    }
}

struct Paint {
    page: RefCell<Option<Rc<DisplayPage>>>,
    pressed: Cell<Option<ipc::CandidateHandle>>,
    drawing: Rc<OnceCell<CandidateDrawing>>,
    target: RefCell<Option<RenderResources>>,
    paint_failed: Cell<bool>,
    select: Box<dyn Fn(ipc::CandidateHandle)>,
    poll: Box<dyn Fn(bool)>,
    polls: Cell<u8>,
    timer: Cell<usize>,
    once: Cell<bool>,
    // Last: the DLL may be unloaded once this is gone.
    _guard: ModuleGuard,
}

// These resources belong to the TSF thread, not to a particular owner HWND.
// Keep them only as long as the popup chain, so they drop before DLL unload.
struct CandidateDrawing {
    factory: ID2D1Factory,
    fonts: IDWriteFactory,
    text: RefCell<IDWriteTextFormat>,
    font_size: Cell<f32>,
    footer: IDWriteTextFormat,
    badge: IDWriteTextFormat,
}

impl CandidateDrawing {
    fn measure(&self, label: &[u16], format: &IDWriteTextFormat) -> Result<f32> {
        let mut metrics = DWRITE_TEXT_METRICS::default();
        unsafe {
            let layout = self
                .fonts
                .CreateTextLayout(label, format, f32::MAX, 100.0)?;
            layout.GetMetrics(&mut metrics)?;
        }
        Ok(metrics.widthIncludingTrailingWhitespace)
    }

    fn new() -> Result<Self> {
        let factory =
            unsafe { D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
        let fonts: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };
        let font_size = 17.0;
        let text = text_format(&fonts, font_size)?;
        let footer = text_format(&fonts, 13.0)?;
        let badge = text_format(&fonts, 13.0)?;
        unsafe {
            badge.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            badge.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        Ok(Self {
            factory,
            fonts,
            text: RefCell::new(text),
            font_size: Cell::new(font_size),
            footer,
            badge,
        })
    }
}

fn text_format(fonts: &IDWriteFactory, size: f32) -> Result<IDWriteTextFormat> {
    unsafe {
        let format = fonts.CreateTextFormat(
            w!("Yu Gothic UI"),
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("ja-JP"),
        )?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let sign = fonts.CreateEllipsisTrimmingSign(&format)?;
        format.SetTrimming(
            &DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                ..Default::default()
            },
            &sign,
        )?;
        Ok(format)
    }
}
impl CandidateWindow {
    pub fn new(
        owner: HWND,
        previous: Option<Self>,
        select: impl Fn(ipc::CandidateHandle) + 'static,
        poll: impl Fn(bool) + 'static,
    ) -> Result<Self> {
        // Drop the old window before locking CLASS_USERS. Its destructor locks it too.
        let drawing = match previous {
            Some(window) => window.state.drawing.clone(),
            None => Rc::default(),
        };
        let module = HINSTANCE(MODULE.load(Ordering::Acquire) as *mut c_void);
        let mut users = CLASS_USERS.lock().map_err(|_| failure())?;
        if *users == 0 {
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: module,
                lpszClassName: CLASS,
                ..Default::default()
            };
            if unsafe { RegisterClassW(&class) } == 0
                && unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS
            {
                return Err(Error::from_thread());
            }
        }
        let state = Rc::new(Paint {
            _guard: ModuleGuard::new(),
            page: RefCell::default(),
            pressed: Cell::new(None),
            drawing,
            target: RefCell::new(None),
            paint_failed: Cell::new(false),
            select: Box::new(select),
            poll: Box::new(poll),
            polls: Cell::new(0),
            timer: Cell::new(0),
            once: Cell::new(false),
        });
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                480,
                100,
                Some(owner),
                None,
                Some(module),
                Some(Rc::as_ptr(&state).cast()),
            )?
        };
        *users += 1;
        Ok(Self { hwnd, owner, state })
    }
    #[cfg(test)]
    pub(super) fn handle(&self) -> HWND {
        self.hwnd
    }
    pub fn owned_by(&self, owner: HWND) -> bool {
        self.owner == owner && unsafe { IsWindow(Some(self.hwnd)) }.as_bool()
    }
    pub fn show(&mut self, page: &ipc::CandidatePage, caret: RECT) -> Result<()> {
        let font_size = page.font_size.clamp(12.0, 40.0);
        // ライブ変換のタイマーとホスト側の表示には HWND だけで足りる。
        // 作成失敗を記憶せず、次の表示で再試行する。
        if self.state.drawing.get().is_none() {
            let _ = self.state.drawing.set(CandidateDrawing::new()?);
        }
        let drawing = self.state.drawing()?;
        if drawing.font_size.get() != font_size {
            let text = text_format(&drawing.fonts, font_size)?;
            *drawing.text.try_borrow_mut().map_err(|_| failure())? = text;
            drawing.font_size.set(font_size);
        }
        let width = self.state.update_page(page)?.preferred_width(drawing)?;
        let dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(96);
        let height = page.items.len() as f64 * (f64::from(font_size) + 19.0) + 34.0;
        if self.place(caret, width, height, dpi)? {
            // Moving the popup to the caret's monitor can change its effective DPI.
            let moved_dpi = unsafe { GetDpiForWindow(self.hwnd) }.max(96);
            if moved_dpi != dpi {
                self.place(caret, width, height, moved_dpi)?;
            }
        }
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
        Ok(())
    }

    fn place(&self, caret: RECT, width: f32, height: f64, dpi: u32) -> Result<bool> {
        let scale = f64::from(dpi) / 96.0;
        let mut width = (f64::from(width) * scale).ceil() as i32;
        let height = (height * scale) as i32;
        let mut x = caret.left;
        let mut y = caret.bottom + 4;
        let monitor = unsafe { MonitorFromRect(&caret, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            width = width.min((info.rcWork.right - info.rcWork.left).max(1));
            x = x
                .max(info.rcWork.left)
                .min((info.rcWork.right - width).max(info.rcWork.left));
            if y + height > info.rcWork.bottom {
                y = (caret.top - height - 4).max(info.rcWork.top);
            }
        }
        unsafe {
            let mut current = RECT::default();
            if IsWindowVisible(self.hwnd).as_bool()
                && GetWindowRect(self.hwnd, &mut current).is_ok()
                && current.left == x
                && current.top == y
                && current.right - current.left == width
                && current.bottom - current.top == height
            {
                return Ok(false);
            }
            #[cfg(test)]
            tests::record(|stats| stats.positions += 1);
            // The owner keeps its place among the windows. Moving it along
            // would first ask the owner's window, and when that window
            // belongs to another thread the call waits until that thread
            // handles the message.
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER,
            )?;
        }
        Ok(true)
    }
    pub fn hide(&self) {
        self.state.clear_page();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }
    pub fn stop_refinement(&self) {
        let id = self.state.timer.get();
        // KillTimer does not remove a WM_TIMER that is already queued.
        self.state.timer.set(id.wrapping_add(1).max(1));
        unsafe {
            let _ = KillTimer(Some(self.hwnd), id);
        }
    }
    pub fn schedule_refinement(&self, page: &ipc::CandidatePage) {
        self.stop_refinement();
        self.state.polls.set(0);
        self.state.once.set(page.live_delay_ms != 0);
        if let Some(interval) = page.poll_interval_ms() {
            // Window-owned timer messages cannot call an unloaded TIMERPROC.
            unsafe {
                SetTimer(Some(self.hwnd), self.state.timer.get(), interval, None);
            }
        }
    }
}
impl Drop for CandidateWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
        if let Ok(mut users) = CLASS_USERS.lock() {
            *users = users.saturating_sub(1);
            if *users == 0 {
                unsafe {
                    let _ = UnregisterClassW(
                        CLASS,
                        Some(HINSTANCE(MODULE.load(Ordering::Acquire) as *mut c_void)),
                    );
                }
            }
        }
    }
}
unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // The system's own answer also ends a request to paint, which comes again
    // and again as long as nobody handles it.
    guarded_or(
        || unsafe { DefWindowProcW(hwnd, msg, w, l) },
        || unsafe { handle_message(hwnd, msg, w, l) },
    )
}
unsafe fn handle_message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = l.0 as *const CREATESTRUCTW;
        if !create.is_null() {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*create).lpCreateParams as _);
            }
        }
    }
    let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Paint;
    match msg {
        WM_TIMER if !state.is_null() && w.0 == unsafe { (*state).timer.get() } => {
            // A refresh can synchronously replace/destroy the native window.
            // Hold its state and module reference until the callback returns.
            unsafe {
                Rc::increment_strong_count(state);
            }
            let state = unsafe { Rc::from_raw(state) };
            let expired = state.polls.get() + 1 >= ipc::CandidatePage::REFINEMENT_POLLS;
            if expired || state.once.get() {
                unsafe {
                    let _ = KillTimer(Some(hwnd), w.0);
                }
            } else {
                state.polls.set(state.polls.get() + 1);
            }
            (state.poll)(expired);
            return LRESULT(0);
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            // Keep the state alive across native calls that can reenter the window.
            let state = (!state.is_null()).then(|| unsafe {
                Rc::increment_strong_count(state);
                Rc::from_raw(state)
            });
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
            }
            let retry = state.as_ref().is_some_and(|state| {
                let failed = state.draw(hwnd).is_err();
                let failed_before = state.paint_failed.replace(failed);
                failed && !failed_before
            });
            unsafe {
                let _ = EndPaint(hwnd, &ps);
                if retry {
                    // Request a fresh target once, without looping on a persistent failure.
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            return LRESULT(0);
        }
        WM_SHOWWINDOW if w.0 == 0 => {
            if let Some(state) = unsafe { state.as_ref() } {
                state.clear_page();
            }
        }
        WM_SIZE | WM_DPICHANGED if !state.is_null() => {
            // Keep the state alive across the native resize, as in WM_PAINT.
            unsafe { Rc::increment_strong_count(state) };
            let state = unsafe { Rc::from_raw(state) };
            if let Ok(mut target) = state.target.try_borrow_mut()
                && let Some(resources) = target.as_ref()
                && (msg == WM_DPICHANGED || resources.resize(l).is_err())
            {
                target.take();
            }
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP => {
            if !state.is_null() {
                // A click can synchronously replace the window and its paint state.
                unsafe { Rc::increment_strong_count(state) };
                let state = unsafe { Rc::from_raw(state) };
                let scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f64 / 96.0;
                let Some(drawing) = state.drawing.get() else {
                    return LRESULT(0);
                };
                let row_height = f64::from(drawing.font_size.get()) + 19.0;
                let row = (((l.0 >> 16) & 0xffff) as f64 / scale / row_height) as usize;
                let handle = state
                    .page
                    .try_borrow()
                    .ok()
                    .and_then(|p| p.as_ref()?.rows.get(row)?.handle);
                if msg == WM_LBUTTONDOWN {
                    state.pressed.set(handle);
                    // Let a suggestion click finish before any delayed change
                    // to the marked text could retire the pressed row.
                    if handle.is_some() && state.once.get() {
                        let id = state.timer.get();
                        state.timer.set(id.wrapping_add(1).max(1));
                        unsafe {
                            let _ = KillTimer(Some(hwnd), id);
                        }
                    }
                } else if let Some(clicked) = state.pressed.take()
                    && Some(clicked) == handle
                {
                    (state.select)(clicked);
                }
            }
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}
impl Paint {
    fn drawing(&self) -> Result<&CandidateDrawing> {
        self.drawing.get().ok_or_else(failure)
    }

    fn update_page(&self, page: &ipc::CandidatePage) -> Result<Rc<DisplayPage>> {
        let mut current = self.page.try_borrow_mut().map_err(|_| failure())?;
        let display = current.get_or_insert_default();
        Rc::make_mut(display).update(page);
        self.paint_failed.set(false);
        Ok(display.clone())
    }

    fn clear_page(&self) {
        self.pressed.set(None);
        self.page.take();
    }

    fn target_properties(dpi: f32) -> D2D1_RENDER_TARGET_PROPERTIES {
        D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            dpiX: dpi,
            dpiY: dpi,
            ..Default::default()
        }
    }

    fn create_target(&self, hwnd: HWND) -> Result<RenderResources> {
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
        self.create_target_with(hwnd, Self::target_properties(dpi))
    }

    fn create_target_with(
        &self,
        hwnd: HWND,
        properties: D2D1_RENDER_TARGET_PROPERTIES,
    ) -> Result<RenderResources> {
        let mut rect = RECT::default();
        unsafe {
            GetClientRect(hwnd, &mut rect)?;
        }
        let target = unsafe {
            self.drawing()?.factory.CreateHwndRenderTarget(
                &properties,
                &D2D1_HWND_RENDER_TARGET_PROPERTIES {
                    hwnd,
                    pixelSize: D2D_SIZE_U {
                        width: (rect.right - rect.left).max(1) as u32,
                        height: (rect.bottom - rect.top).max(1) as u32,
                    },
                    presentOptions: D2D1_PRESENT_OPTIONS_NONE,
                },
            )?
        };
        #[cfg(test)]
        tests::record(|stats| stats.targets += 1);
        let ink = unsafe {
            target.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.12,
                    g: 0.15,
                    b: 0.2,
                    a: 1.0,
                },
                None,
            )?
        };
        let accent = unsafe {
            target.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.9,
                    g: 0.94,
                    b: 1.0,
                    a: 1.0,
                },
                None,
            )?
        };
        #[cfg(test)]
        tests::record(|stats| stats.brushes += 2);
        Ok(RenderResources {
            target,
            ink,
            accent,
        })
    }

    fn draw(&self, hwnd: HWND) -> Result<()> {
        // Native drawing may reenter hide. Keep this frame alive without blocking a clear.
        let Some(page) = self.page.try_borrow().map_err(|_| failure())?.clone() else {
            return Ok(());
        };
        let mut target = self.target.try_borrow_mut().map_err(|_| failure())?;
        if target.is_none() {
            *target = Some(self.create_target(hwnd)?);
        }
        let resources = target.as_ref().ok_or_else(failure)?;
        let drawing = self.drawing()?;
        let text = drawing.text.try_borrow().map_err(|_| failure())?;
        unsafe { resources.target.BeginDraw() };
        drawing.draw_page(resources, &page, &text);
        let result = unsafe { resources.target.EndDraw(None, None) };
        if result.is_err() {
            target.take();
        }
        result
    }
}

impl CandidateDrawing {
    fn draw_page(&self, resources: &RenderResources, page: &DisplayPage, text: &IDWriteTextFormat) {
        let RenderResources {
            target: rt,
            ink,
            accent,
        } = resources;
        let row_height = self.font_size.get() + 19.0;
        let width = unsafe { rt.GetSize() }.width;
        unsafe {
            rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.99,
                g: 0.99,
                b: 1.0,
                a: 1.0,
            }));
        }
        for (row, item) in page.rows.iter().enumerate() {
            let top = row as f32 * row_height;
            let mut rect = D2D_RECT_F {
                left: ROW_INSET,
                top,
                right: width - ROW_INSET,
                bottom: top + row_height - 1.0,
            };
            if page.highlighted == Some(row as u32) {
                unsafe {
                    rt.FillRectangle(&rect, accent);
                }
            }
            if item.ai_recommended {
                let center = top + row_height / 2.0;
                let badge = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: rect.right - 34.0,
                        top: center - 10.0,
                        right: rect.right - 4.0,
                        bottom: center + 10.0,
                    },
                    radiusX: 5.0,
                    radiusY: 5.0,
                };
                unsafe {
                    rt.DrawRoundedRectangle(&badge, ink, 1.0, None);
                    rt.DrawText(
                        &[b'A' as u16, b'I' as u16],
                        &self.badge,
                        &badge.rect,
                        ink,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
                rect.right -= BADGE_SPACE;
            }
            unsafe {
                rt.DrawText(
                    &item.label,
                    text,
                    &rect,
                    ink,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
        }
        let top = page.rows.len() as f32 * row_height;
        unsafe {
            rt.DrawText(
                &page.footer,
                &self.footer,
                &D2D_RECT_F {
                    left: FOOTER_INSET,
                    top,
                    right: width - FOOTER_INSET,
                    bottom: top + 32.0,
                },
                ink,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

#[cfg(test)]
#[test]
fn a_mouse_click_uses_the_handle_from_the_pressed_page() -> Result<()> {
    let clicked = Rc::new(Cell::new(None));
    let capture = clicked.clone();
    let window =
        CandidateWindow::new(HWND::default(), None, move |h| capture.set(Some(h)), |_| {})?;
    // Simulate a visible page without showing a popup on the test desktop.
    let _ = window.state.drawing.set(CandidateDrawing::new()?);
    let mut handle = ipc::CandidateHandle {
        session_epoch: 1,
        candidate_revision: 1,
        slot: 0,
    };
    let current = |handle| ipc::CandidatePage {
        suggestion: true,
        items: vec![ipc::CandidateItem {
            handle: Some(handle),
            ..Default::default()
        }],
        ..Default::default()
    };
    window.state.update_page(&current(handle))?;
    unsafe { SendMessageW(window.hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), None) };
    handle.candidate_revision += 1;
    window.state.update_page(&current(handle))?;
    unsafe { SendMessageW(window.hwnd, WM_LBUTTONUP, None, None) };
    assert_eq!(clicked.get(), None);
    unsafe {
        SendMessageW(window.hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), None);
        SendMessageW(window.hwnd, WM_LBUTTONUP, None, None);
    }
    assert_eq!(clicked.get(), Some(handle));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct Stats {
        pub(super) labels: usize,
        pub(super) footers: usize,
        pub(super) targets: usize,
        pub(super) brushes: usize,
        pub(super) positions: usize,
    }

    thread_local! {
        static STATS: Cell<Stats> = Cell::default();
    }

    pub(super) fn record(update: impl FnOnce(&mut Stats)) {
        let mut stats = STATS.get();
        update(&mut stats);
        STATS.set(stats);
    }

    fn nine_rows() -> ipc::CandidatePage {
        ipc::CandidatePage {
            items: (1..=9)
                .map(|number| ipc::CandidateItem {
                    number,
                    value: format!("候補{number}"),
                    ..Default::default()
                })
                .collect(),
            total: 9,
            font_size: 17.0,
            ..Default::default()
        }
    }

    #[test]
    fn popup_fits_the_longest_label_and_badge_at_the_work_area_edge() -> Result<()> {
        host::hidden_desktop(|| unsafe {
            let mut window = CandidateWindow::new(HWND::default(), None, |_| {}, |_| {})?;
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let monitor = MonitorFromRect(&RECT::default(), MONITOR_DEFAULTTONEAREST);
            GetMonitorInfoW(monitor, &mut info).ok()?;
            let work = info.rcWork;
            let caret = RECT {
                left: work.right - 2,
                right: work.right - 1,
                top: work.top,
                bottom: work.top + 20,
            };
            let mut page = nine_rows();
            let mut rect = RECT::default();
            window.show(&page, caret)?;
            GetWindowRect(window.hwnd, &mut rect)?;
            let scale = f64::from(GetDpiForWindow(window.hwnd).max(96)) / 96.0;
            let available = work.right - work.left;
            assert_eq!(
                rect.right - rect.left,
                ((200.0 * scale).ceil() as i32).min(available)
            );

            let last = page.items.last_mut().ok_or_else(failure)?;
            last.value = "あ".repeat(20);
            last.ai_recommended = true;
            for size in [12.0, 17.0, 40.0] {
                page.font_size = size;
                window.show(&page, caret)?;
                window.state.draw(window.hwnd)?;
                GetWindowRect(window.hwnd, &mut rect)?;
                assert_eq!(rect.right, work.right);
                assert!(rect.left >= work.left);
                let drawing = window.state.drawing()?;
                let current = window.state.page.borrow();
                let row = current
                    .as_ref()
                    .and_then(|p| p.rows.last())
                    .ok_or_else(failure)?;
                let layout = drawing.fonts.CreateTextLayout(
                    &row.label,
                    &*drawing.text.borrow(),
                    4096.0,
                    100.0,
                )?;
                let mut metrics = DWRITE_TEXT_METRICS::default();
                layout.GetMetrics(&mut metrics)?;
                // Two 8-DIP insets plus 40 DIPs for the AI badge and its gap.
                let needed = (metrics.widthIncludingTrailingWhitespace + 56.0).ceil();
                let expected = (f64::from(needed) * scale).ceil() as i32;
                assert_eq!(rect.right - rect.left, expected.min(available));
            }

            page.items.last_mut().ok_or_else(failure)?.value = "あ".repeat(100);
            window.show(&page, caret)?;
            GetWindowRect(window.hwnd, &mut rect)?;
            assert_eq!(
                rect.right - rect.left,
                ((1200.0 * scale).ceil() as i32).min(available)
            );
            // Emulate a popup wider than the work area even on a large monitor.
            let dpi = GetDpiForWindow(window.hwnd).max(96);
            window.place(caret, available as f32 + 1.0, 80.0, dpi)?;
            GetWindowRect(window.hwnd, &mut rect)?;
            assert_eq!((rect.left, rect.right), (work.left, work.right));
            Ok(())
        })
    }

    #[test]
    fn popup_requests_software_rendering_at_each_dpi() {
        for dpi in [96.0, 192.0] {
            let properties = Paint::target_properties(dpi);
            assert_eq!(properties.r#type, D2D1_RENDER_TARGET_TYPE_SOFTWARE);
            assert_eq!((properties.dpiX, properties.dpiY), (dpi, dpi));
        }
    }

    #[test]
    fn a_live_timer_does_not_initialize_popup_drawing() -> Result<()> {
        host::hidden_desktop(|| {
            let shared = Shared::new();
            shared.show(&ipc::CandidatePage {
                live_delay_ms: 100,
                ..Default::default()
            });
            let (hwnd, timer, drawing) = {
                let slot = shared.window.borrow();
                let window = slot.as_ref().ok_or_else(failure)?;
                assert!(window.state.once.get());
                assert!(window.state.drawing.get().is_none());
                (
                    window.hwnd,
                    window.state.timer.get(),
                    window.state.drawing.clone(),
                )
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut message = MSG::default();
            while !unsafe { PeekMessageW(&mut message, Some(hwnd), WM_TIMER, WM_TIMER, PM_REMOVE) }
                .as_bool()
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "live timer did not fire"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(message.wParam.0, timer);
            unsafe { DispatchMessageW(&message) };
            assert!(drawing.get().is_none());
            shared.show(&nine_rows());
            assert!(drawing.get().is_some());
            shared.hide();
            Ok(())
        })
    }

    #[test]
    fn owner_change_keeps_factories_and_formats_but_replaces_the_target() -> Result<()> {
        host::hidden_desktop(|| {
            let owner = CandidateWindow::new(HWND::default(), None, |_| {}, |_| {})?;
            let shared = Shared::new();
            let mut page = nine_rows();
            page.font_size = 40.0;
            shared.show(&page);
            let (old_state, drawing, text, target) = {
                let slot = shared.window.borrow();
                let window = slot.as_ref().ok_or_else(failure)?;
                window.state.draw(window.hwnd)?;
                let state = &window.state;
                (
                    Rc::downgrade(state),
                    state.drawing.clone(),
                    state.drawing()?.text.borrow().clone(),
                    state
                        .target
                        .borrow()
                        .as_ref()
                        .ok_or_else(failure)?
                        .target
                        .clone(),
                )
            };
            shared.owner.set(owner.hwnd);
            shared.show(&page);
            assert!(old_state.upgrade().is_none());
            let slot = shared.window.borrow();
            let window = slot.as_ref().ok_or_else(failure)?;
            assert!(window.owned_by(owner.hwnd));
            let after = &window.state;
            after.draw(window.hwnd)?;
            assert!(Rc::ptr_eq(&drawing, &after.drawing));
            assert_eq!(text, *after.drawing()?.text.borrow());
            assert_ne!(
                target,
                after.target.borrow().as_ref().ok_or_else(failure)?.target,
            );
            Ok(())
        })
    }

    /// A window that stands in for one of an application. It is never shown
    /// or activated: a window that gets the focus starts the text services
    /// of the computer on its thread, and those keep their own windows on
    /// the desktop of the test until the process ends.
    unsafe fn plain_window(style: Option<WINDOW_EX_STYLE>) -> Result<HWND> {
        unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | style.unwrap_or_default(),
                w!("STATIC"),
                None,
                WS_POPUP,
                0,
                0,
                200,
                200,
                None,
                None,
                None,
                None,
            )
        }
    }

    /// How long a thread that handles no message waits to be told to go on.
    /// A call that waits for that thread returns only when this is over.
    const PATIENCE: Duration = Duration::from_secs(10);

    enum Order {
        Rest,
        Resume,
        Leave,
    }

    /// A top-level window of another thread of this desktop. Its thread
    /// handles messages only while it is told to, like an application that
    /// is busy with something else.
    struct Elsewhere {
        window: usize,
        orders: mpsc::Sender<Order>,
        /// True: the thread was told to go on. False: it gave up waiting.
        resumed: mpsc::Receiver<bool>,
        resting: mpsc::Receiver<()>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Elsewhere {
        fn start() -> Result<Self> {
            use windows::Win32::System::{
                StationsAndDesktops::{GetThreadDesktop, HDESK, SetThreadDesktop},
                Threading::GetCurrentThreadId,
            };
            let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId())? }.0 as usize;
            let (orders, ordered) = mpsc::channel();
            let (created, window) = mpsc::channel();
            let (rests, resting) = mpsc::channel();
            let (resumes, resumed) = mpsc::channel();
            let thread = std::thread::spawn(move || unsafe {
                let window =
                    SetThreadDesktop(HDESK(desktop as _)).and_then(|()| plain_window(None));
                let _ = created.send(window.as_ref().map_or(0, |window| window.0 as usize));
                let Ok(window) = window else {
                    return;
                };
                loop {
                    let mut message = MSG::default();
                    while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&message);
                    }
                    match ordered.recv_timeout(Duration::from_millis(1)) {
                        Ok(Order::Rest) => {
                            let _ = rests.send(());
                            // Nothing is handled here, not even a message
                            // that another thread sent and is waiting for.
                            let told = matches!(ordered.recv_timeout(PATIENCE), Ok(Order::Resume));
                            let _ = resumes.send(told);
                        }
                        Ok(Order::Resume) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Ok(Order::Leave) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                let _ = DestroyWindow(window);
            });
            let window = window.recv().map_err(|_| failure())?;
            if window == 0 {
                return Err(failure());
            }
            Ok(Self {
                window,
                orders,
                resumed,
                resting,
                thread: Some(thread),
            })
        }

        fn window(&self) -> HWND {
            HWND(self.window as *mut c_void)
        }

        /// Returns once the thread has stopped handling messages.
        fn rest(&self) -> Result<()> {
            self.orders.send(Order::Rest).map_err(|_| failure())?;
            self.resting.recv().map_err(|_| failure())
        }

        /// Lets the thread handle messages again. False if it had given up
        /// waiting for this: something waited for that thread meanwhile.
        fn resume(&self) -> Result<bool> {
            self.orders.send(Order::Resume).map_err(|_| failure())?;
            self.resumed.recv().map_err(|_| failure())
        }
    }

    impl Drop for Elsewhere {
        fn drop(&mut self) {
            let _ = self.orders.send(Order::Leave);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Shows the popup and moves it while the thread of `busy` handles no
    /// message. False if either waited for that thread.
    fn shown_without_waiting(busy: &Elsewhere, owner: HWND) -> Result<bool> {
        busy.rest()?;
        let mut window = CandidateWindow::new(owner, None, |_| {}, |_| {})?;
        let mut caret = RECT::default();
        window.show(&nine_rows(), caret)?;
        caret.left += 40;
        caret.right += 40;
        window.show(&nine_rows(), caret)?;
        let told = busy.resume()?;
        // Whatever its owner was given as, the popup belongs to that window.
        assert!(unsafe { GetWindow(window.hwnd, GW_OWNER)? } == busy.window());
        Ok(told)
    }

    #[test]
    fn popup_does_not_wait_for_an_owner_of_another_thread() -> Result<()> {
        host::hidden_desktop(|| {
            let owner = Elsewhere::start()?;
            assert!(
                shown_without_waiting(&owner, owner.window())?,
                "showing the popup waited for the owner's thread"
            );
            Ok(())
        })
    }

    #[test]
    fn popup_does_not_wait_for_the_thread_of_the_window_around_its_view() -> Result<()> {
        host::hidden_desktop(|| unsafe {
            let parent = Elsewhere::start()?;
            // The view that a text store names can be a child of a window
            // that another thread owns. Windows then makes that window the
            // owner of the popup.
            let view = CreateWindowExW(
                WS_EX_NOPARENTNOTIFY,
                w!("STATIC"),
                None,
                WS_CHILD,
                0,
                0,
                100,
                100,
                Some(parent.window()),
                None,
                None,
                None,
            )?;
            let told = shown_without_waiting(&parent, view);
            DestroyWindow(view)?;
            assert!(
                told?,
                "showing the popup waited for the thread of the view's parent"
            );
            Ok(())
        })
    }

    /// The named windows of this desktop, front first.
    fn front_to_back(named: &[(&'static str, HWND)]) -> Vec<&'static str> {
        let mut order = Vec::new();
        let mut next = unsafe { GetTopWindow(None) }.ok();
        while let Some(window) = next {
            order.extend(
                named
                    .iter()
                    .filter(|(_, known)| *known == window)
                    .map(|(name, _)| *name),
            );
            next = unsafe { GetWindow(window, GW_HWNDNEXT) }.ok();
        }
        order
    }

    #[test]
    fn popup_stays_in_front_and_leaves_its_owner_where_it_is() -> Result<()> {
        host::hidden_desktop(|| unsafe {
            // Puts a window right behind another and leaves every other
            // window where it is. Windows honours that for every thread;
            // raising a window to the front it only does for the thread in
            // the foreground, which a test is not.
            let behind = |window, front| {
                let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
                SetWindowPos(window, Some(front), 0, 0, 0, 0, keep)
            };
            // The application that is typed into is in front of another one,
            // or behind it. Showing its candidates does not change that.
            for (in_front, applications) in [
                (true, ["application", "other"]),
                (false, ["other", "application"]),
            ] {
                let application = plain_window(None)?;
                let other = plain_window(None)?;
                let pinned = plain_window(Some(WS_EX_TOPMOST))?;
                if in_front {
                    behind(other, application)?;
                } else {
                    behind(application, other)?;
                }
                let mut window = CandidateWindow::new(application, None, |_| {}, |_| {})?;
                let named = [
                    ("candidates", window.hwnd),
                    ("application", application),
                    ("other", other),
                    ("pinned", pinned),
                ];
                let expected = [["candidates", "pinned"], applications].concat();
                let mut caret = RECT::default();
                let mut show = |window: &mut CandidateWindow| {
                    // A new place, so that the popup is positioned again.
                    caret.left += 40;
                    caret.right += 40;
                    window.show(&nine_rows(), caret)
                };
                show(&mut window)?;
                assert_eq!(front_to_back(&named), expected);
                show(&mut window)?;
                assert_eq!(front_to_back(&named), expected);
                // A window that is always on top got in front of them.
                behind(window.hwnd, pinned)?;
                assert_eq!(front_to_back(&named).first(), Some(&"pinned"));
                show(&mut window)?;
                assert_eq!(front_to_back(&named), expected);
                window.hide();
                behind(window.hwnd, pinned)?;
                show(&mut window)?;
                assert_eq!(front_to_back(&named), expected);
                let style = GetWindowLongPtrW(window.hwnd, GWL_EXSTYLE) as u32;
                assert_ne!(style & WS_EX_TOPMOST.0, 0);
                assert!(GetWindow(window.hwnd, GW_OWNER)? == application);
                drop(window);
                for window in [application, other, pinned] {
                    DestroyWindow(window)?;
                }
            }
            Ok(())
        })
    }

    #[test]
    fn labels_track_only_visible_text_and_leave_selection_and_badges_live() -> Result<()> {
        STATS.take();
        let mut page = nine_rows();
        page.items.first_mut().ok_or_else(failure)?.value = "🧑‍💻".into();
        page.items.first_mut().ok_or_else(failure)?.annotation = "ひらがな".into();
        let mut display = DisplayPage::default();
        display.update(&page);
        assert_eq!(
            String::from_utf16(&display.rows.first().ok_or_else(failure)?.label)
                .map_err(|_| failure())?,
            "1  🧑‍💻   "
        );
        page.items.first_mut().ok_or_else(failure)?.annotation = "カタカナ".into();
        page.items.first_mut().ok_or_else(failure)?.ai_recommended = true;
        page.selected = 1;
        page.refinement_pending = true;
        display.update(&page);
        assert_eq!(STATS.get().labels, 9);
        assert!(display.rows.first().ok_or_else(failure)?.ai_recommended);
        assert_eq!(display.highlighted, Some(1));
        assert_eq!(
            String::from_utf16(&display.footer).map_err(|_| failure())?,
            "2 / 9　AI 評価中…"
        );

        page.items.first_mut().ok_or_else(failure)?.annotation = "絵文字".into();
        page.items.get_mut(1).ok_or_else(failure)?.number = 10;
        page.items.get_mut(2).ok_or_else(failure)?.value = "変更".into();
        display.update(&page);
        assert_eq!(STATS.get().labels, 12);
        assert_eq!(
            String::from_utf16(&display.rows.first().ok_or_else(failure)?.label)
                .map_err(|_| failure())?,
            "1  🧑‍💻   絵文字"
        );
        page.suggestion = true;
        page.items.truncate(1);
        page.selected = 0;
        display.update(&page);
        assert_eq!(display.rows.len(), 1);
        assert_eq!(display.highlighted, None);
        assert_eq!(
            String::from_utf16(&display.rows.first().ok_or_else(failure)?.label)
                .map_err(|_| failure())?,
            "🧑‍💻   絵文字"
        );
        page.suggestion_selected = true;
        page.items.first_mut().ok_or_else(failure)?.number += 1;
        display.update(&page);
        assert_eq!(STATS.get().labels, 13);
        assert_eq!(display.highlighted, Some(0));
        assert_eq!(
            String::from_utf16(&display.footer).map_err(|_| failure())?,
            page.status_line()
        );
        Ok(())
    }

    #[test]
    fn popup_reuses_brushes_across_resizes_until_dpi_change_or_draw_failure() -> Result<()> {
        host::hidden_desktop(|| unsafe {
            let mut window = CandidateWindow::new(HWND::default(), None, |_| {}, |_| {})?;
            let mut page = nine_rows();
            page.items.truncate(2);
            let mut caret = RECT::default();
            STATS.take();
            window.show(&page, caret)?;
            window.state.draw(window.hwnd)?;
            assert_eq!((STATS.get().targets, STATS.get().brushes), (1, 2));
            STATS.take();
            page.selected = 1;
            window.show(&page, caret)?;
            window.state.draw(window.hwnd)?;
            assert_eq!(STATS.get().positions, 0);
            assert_eq!(STATS.get().brushes, 0);
            assert_eq!(STATS.get().labels, 0);

            caret.bottom += 30;
            window.show(&page, caret)?;
            assert_eq!(STATS.get().positions, 1);
            page.font_size = 24.0;
            window.show(&page, caret)?;
            window.state.draw(window.hwnd)?;
            assert_eq!(window.state.drawing()?.text.borrow().GetFontSize(), 24.0);
            assert_eq!((STATS.get().targets, STATS.get().brushes), (0, 0));
            assert_eq!(STATS.get().labels, 0);

            let mut larger = nine_rows();
            larger.items.first_mut().ok_or_else(failure)?.value = "漢".repeat(20);
            for next in [&larger, &page, &larger, &page] {
                window.show(next, caret)?;
                window.state.draw(window.hwnd)?;
            }
            assert_eq!((STATS.get().targets, STATS.get().brushes), (0, 0));
            STATS.take();

            let mut rect = RECT::default();
            GetWindowRect(window.hwnd, &mut rect)?;
            SendMessageW(
                window.hwnd,
                WM_DPICHANGED,
                Some(WPARAM(144 | (144 << 16))),
                Some(LPARAM((&rect as *const RECT) as isize)),
            );
            assert!(window.state.target.borrow().is_none());
            window.state.draw(window.hwnd)?;
            assert_eq!((STATS.get().targets, STATS.get().brushes), (1, 2));

            // A second BeginDraw before EndDraw makes Direct2D report a drawing error.
            window
                .state
                .target
                .borrow()
                .as_ref()
                .ok_or_else(failure)?
                .target
                .BeginDraw();
            assert!(window.state.draw(window.hwnd).is_err());
            assert!(window.state.target.borrow().is_none());
            window.state.draw(window.hwnd)?;
            assert_eq!((STATS.get().targets, STATS.get().brushes), (2, 4));

            window.hide();
            assert!(window.state.page.borrow().is_none());
            window.show(&page, caret)?;
            assert!(IsWindowVisible(window.hwnd).as_bool());
            assert_eq!(STATS.get().labels, 2);
            Ok(())
        })
    }

    #[test]
    fn popup_discards_a_target_that_cannot_resize() -> Result<()> {
        host::hidden_desktop(|| unsafe {
            let mut window = CandidateWindow::new(HWND::default(), None, |_| {}, |_| {})?;
            let mut page = nine_rows();
            window.show(&page, RECT::default())?;
            window.state.draw(window.hwnd)?;
            let target = window
                .state
                .target
                .borrow()
                .as_ref()
                .ok_or_else(failure)?
                .target
                .clone();
            // Direct2D cannot resize a target in the middle of a drawing operation.
            target.BeginDraw();
            page.items.truncate(1);
            window.show(&page, RECT::default())?;
            let _ = target.EndDraw(None, None);
            assert!(window.state.target.borrow().is_none());
            window.state.draw(window.hwnd)?;
            assert!(window.state.target.borrow().is_some());
            Ok(())
        })
    }

    fn fail_pending_paint(window: &CandidateWindow) -> Result<()> {
        let target = window.state.create_target(window.hwnd)?;
        unsafe {
            // A nested BeginDraw makes the real WM_PAINT fail at EndDraw.
            target.target.BeginDraw();
            window.state.target.replace(Some(target));
            assert!(GetUpdateRect(window.hwnd, None, false).as_bool());
            assert!(UpdateWindow(window.hwnd).as_bool());
        }
        assert!(window.state.target.borrow().is_none());
        Ok(())
    }

    #[test]
    fn popup_repaints_after_one_draw_failure_without_a_page_update() -> Result<()> {
        host::hidden_desktop(|| unsafe {
            let mut window = CandidateWindow::new(HWND::default(), None, |_| {}, |_| {})?;
            window.show(&nine_rows(), RECT::default())?;
            fail_pending_paint(&window)?;
            assert!(GetUpdateRect(window.hwnd, None, false).as_bool());
            assert!(UpdateWindow(window.hwnd).as_bool());
            assert!(window.state.target.borrow().is_some());
            assert!(!GetUpdateRect(window.hwnd, None, false).as_bool());
            Ok(())
        })
    }

    #[test]
    fn popup_stops_after_two_draw_failures_and_retries_on_a_new_page() -> Result<()> {
        host::hidden_desktop(|| unsafe {
            let mut window = CandidateWindow::new(HWND::default(), None, |_| {}, |_| {})?;
            let mut page = nine_rows();
            window.show(&page, RECT::default())?;
            fail_pending_paint(&window)?;
            fail_pending_paint(&window)?;
            assert!(!GetUpdateRect(window.hwnd, None, false).as_bool());

            page.selected = 1;
            window.show(&page, RECT::default())?;
            fail_pending_paint(&window)?;
            assert!(GetUpdateRect(window.hwnd, None, false).as_bool());
            Ok(())
        })
    }

    #[implement(ITfUIElementMgr)]
    struct UiHost {
        updates: Rc<Cell<u32>>,
    }

    impl ITfUIElementMgr_Impl for UiHost_Impl {
        fn BeginUIElement(
            &self,
            _: Ref<ITfUIElement>,
            native: *mut BOOL,
            id: *mut u32,
        ) -> Result<()> {
            unsafe {
                *native = false.into();
                *id = 1;
            }
            Ok(())
        }
        fn UpdateUIElement(&self, id: u32) -> Result<()> {
            if id == 1 {
                self.updates.set(self.updates.get() + 1);
            }
            Ok(())
        }
        fn EndUIElement(&self, _: u32) -> Result<()> {
            Ok(())
        }
        fn GetUIElement(&self, _: u32) -> Result<ITfUIElement> {
            Err(E_NOTIMPL.into())
        }
        fn EnumUIElements(&self) -> Result<IEnumTfUIElements> {
            Err(E_NOTIMPL.into())
        }
    }

    #[test]
    fn uiless_host_still_gets_selection_and_status_updates_without_a_popup() -> Result<()> {
        let shared = Shared::new();
        let updates = Rc::new(Cell::new(0));
        shared.ui_manager.replace(Some(
            UiHost {
                updates: updates.clone(),
            }
            .into(),
        ));
        let mut page = nine_rows();
        shared.show(&page);
        let element = shared
            .ui_element
            .borrow()
            .as_ref()
            .ok_or_else(failure)?
            .1
            .cast::<ITfCandidateListUIElement>()?;
        for row in (1..9).chain((0..8).rev()) {
            page.selected = row;
            shared.show(&page);
            assert_eq!(unsafe { element.GetSelection()? }, row);
            assert!(
                unsafe { element.GetDescription()? }
                    .to_string()
                    .ends_with(&page.status_line())
            );
        }
        assert_eq!(updates.get(), 16);
        assert!(shared.window.borrow().is_none());
        shared.hide();
        Ok(())
    }

    fn resources() -> Result<(u32, u32)> {
        use windows::Win32::System::Threading::{
            GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources, GetProcessHandleCount,
        };
        let process = unsafe { GetCurrentProcess() };
        let mut handles = 0;
        unsafe { GetProcessHandleCount(process, &mut handles)? };
        Ok((unsafe { GetGuiResources(process, GR_GDIOBJECTS) }, handles))
    }

    // Read the synthetic drawing surface directly. A hidden desktop may not present it.
    fn pixels(source: HDC, width: i32, height: i32) -> Result<Vec<[u8; 4]>> {
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![[0; 4]; (width * height) as usize];
        unsafe {
            let memory = CreateCompatibleDC(Some(source));
            let bitmap = CreateCompatibleBitmap(source, width, height);
            let old = SelectObject(memory, bitmap.into());
            let copied = BitBlt(memory, 0, 0, width, height, Some(source), 0, 0, SRCCOPY);
            SelectObject(memory, old);
            let lines = GetDIBits(
                memory,
                bitmap,
                0,
                height as u32,
                Some(pixels.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            );
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(memory);
            copied?;
            assert_eq!(lines, height);
        }
        Ok(pixels)
    }

    fn popup_pixels(
        window: &CandidateWindow,
        properties: D2D1_RENDER_TARGET_PROPERTIES,
        width: i32,
        height: i32,
    ) -> Result<Vec<[u8; 4]>> {
        let state = &window.state;
        let resources = state.create_target_with(window.hwnd, properties)?;
        draw_pixels(state, &resources, width, height)
    }

    fn draw_pixels(
        state: &Paint,
        resources: &RenderResources,
        width: i32,
        height: i32,
    ) -> Result<Vec<[u8; 4]>> {
        let interop: ID2D1GdiInteropRenderTarget = resources.target.cast()?;
        let current = state.page.borrow().clone().ok_or_else(failure)?;
        unsafe {
            resources.target.BeginDraw();
            let drawing = state.drawing()?;
            drawing.draw_page(resources, &current, &drawing.text.borrow());
            let image = interop.GetDC(D2D1_DC_INITIALIZE_MODE_COPY).and_then(|dc| {
                let image = pixels(dc, width, height);
                interop.ReleaseDC(None)?;
                image
            });
            resources.target.EndDraw(None, None)?;
            image
        }
    }

    #[test]
    fn resized_popup_matches_a_fresh_target_after_shrinking_and_growing() -> Result<()> {
        host::hidden_desktop(|| unsafe {
            let mut window = CandidateWindow::new(HWND::default(), None, |_| {}, |_| {})?;
            let mut large = nine_rows();
            large.items.truncate(4);
            let first = large.items.first_mut().ok_or_else(failure)?;
            first.value = "漢".repeat(20);
            first.ai_recommended = true;
            let mut small = nine_rows();
            small.items.truncate(1);
            small.font_size = 12.0;

            window.show(&large, RECT::default())?;
            let properties = D2D1_RENDER_TARGET_PROPERTIES {
                usage: D2D1_RENDER_TARGET_USAGE_GDI_COMPATIBLE,
                ..Paint::target_properties(GetDpiForWindow(window.hwnd).max(96) as f32)
            };
            let initial = window.state.create_target_with(window.hwnd, properties)?;
            window.state.target.replace(Some(initial));
            for page in [&small, &large] {
                window.show(page, RECT::default())?;
                let mut rect = RECT::default();
                GetClientRect(window.hwnd, &mut rect)?;
                let (width, height) = (rect.right, rect.bottom);
                let target = window.state.target.borrow();
                let resources = target.as_ref().ok_or_else(failure)?;
                let size = resources.target.GetPixelSize();
                assert_eq!((size.width as i32, size.height as i32), (width, height));
                let resized = draw_pixels(&window.state, resources, width, height)?;
                let fresh = popup_pixels(&window, properties, width, height)?;
                assert!(
                    fresh
                        .iter()
                        .any(|[b, g, r, _]| *b < 120 && *g < 120 && *r < 120)
                );
                assert!(resized == fresh);
            }
            Ok(())
        })
    }

    #[test]
    fn popup_paints_the_twentieth_character_next_to_the_badge() -> Result<()> {
        host::hidden_desktop(|| {
            let mut page = nine_rows();
            page.items.truncate(2);
            page.suggestion = true;
            for (item, ending) in page.items.iter_mut().zip(['い', 'う']) {
                item.value = format!("{}{ending}", "漢".repeat(19));
                item.ai_recommended = true;
            }
            let mut window = CandidateWindow::new(HWND::default(), None, |_| {}, |_| {})?;
            let properties = D2D1_RENDER_TARGET_PROPERTIES {
                usage: D2D1_RENDER_TARGET_USAGE_GDI_COMPATIBLE,
                ..Paint::target_properties(96.0)
            };
            for size in [12, 17, 40] {
                page.font_size = size as f32;
                window.show(&page, RECT::default())?;
                let state = &window.state;
                let width = state
                    .page
                    .borrow()
                    .as_ref()
                    .ok_or_else(failure)?
                    .preferred_width(state.drawing()?)? as i32;
                let height = (size + 19) * 2;
                // Give the synthetic 96-DPI surface enough room even on a narrow monitor.
                unsafe {
                    SetWindowPos(
                        window.hwnd,
                        None,
                        0,
                        0,
                        width,
                        height,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOZORDER,
                    )?;
                }
                let image = popup_pixels(&window, properties, width, height)?;
                let (first, second) = image.split_at(image.len() / 2);
                // Only the last glyph differs. Ellipsis would make the rows identical.
                assert!(first != second);
            }
            Ok(())
        })
    }

    #[test]
    #[ignore = "compares default and software Direct2D rendering on a hidden Windows desktop"]
    fn compare_popup_pixels() -> Result<()> {
        host::hidden_desktop(|| {
            let mut page = nine_rows();
            page.items.truncate(2);
            let first = page.items.first_mut().ok_or_else(failure)?;
            first.value = "😀".into();
            first.annotation = "絵文字".into();
            first.ai_recommended = true;
            page.selected = 0;
            let mut window = CandidateWindow::new(HWND::default(), None, |_| {}, |_| {})?;
            for size in [12, 17, 40] {
                page.font_size = size as f32;
                window.show(&page, RECT::default())?;
                for scale in [1, 2] {
                    let row = (size + 19) * scale;
                    // Keep the comparison surface fixed for the pixel-difference threshold.
                    let width = 520 * scale;
                    let height = 2 * row + 34 * scale;
                    unsafe {
                        SetWindowPos(
                            window.hwnd,
                            Some(HWND_TOPMOST),
                            0,
                            0,
                            width,
                            height,
                            SWP_NOACTIVATE,
                        )?;
                    }
                    let render = |properties| popup_pixels(&window, properties, width, height);
                    let software = D2D1_RENDER_TARGET_PROPERTIES {
                        usage: D2D1_RENDER_TARGET_USAGE_GDI_COMPATIBLE,
                        ..Paint::target_properties((96 * scale) as f32)
                    };
                    let default = render(D2D1_RENDER_TARGET_PROPERTIES {
                        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                        ..software
                    })?;
                    let actual = render(software)?;
                    let delta =
                        default
                            .iter()
                            .zip(&actual)
                            .map(|([b, g, r, _], [bb, gg, rr, _])| {
                                b.abs_diff(*bb).max(g.abs_diff(*gg)).max(r.abs_diff(*rr))
                            });
                    let changed = delta.clone().filter(|d| *d > 0).count();
                    let above_one = delta.clone().filter(|d| *d > 1).count();
                    let max = delta.max().unwrap_or_default();
                    eprintln!(
                        "font={size} scale={scale} changed={changed}/{} above_one={above_one} max={max}",
                        actual.len()
                    );
                    // Allow a rounding step in solid fills and limited differences
                    // at antialiased edges (at most 0.2% of all pixels).
                    assert!(above_one * 500 <= actual.len() && max <= 32);

                    // Identical images are insufficient if the surface came back blank.
                    let selected = actual.iter().take((row * width) as usize);
                    let yellow = selected
                        .clone()
                        .filter(|[b, g, r, _]| *r > 200 && *g > 120 && *b < 100)
                        .count();
                    let blue = selected
                        .clone()
                        .filter(|[b, g, r, _]| *b > 248 && *g > 230 && *r < 238)
                        .count();
                    let badge_ink = selected
                        .enumerate()
                        .filter(|(i, [b, g, r, _])| {
                            let x = *i as i32 % width;
                            let y = *i as i32 / width;
                            (x - (width - 27 * scale)).abs() <= 10 * scale
                                && (y - row / 2).abs() <= 6 * scale
                                && *r < 120
                                && *g < 120
                                && *b < 120
                        })
                        .count();
                    assert!(yellow > 0 && blue > (row * width / 2) as usize && badge_ink > 0);
                }
            }
            Ok(())
        })
    }

    fn measure_popup_creation(legacy: bool) -> Result<()> {
        use std::time::Instant;
        host::hidden_desktop(move || {
            let page = nine_rows();
            let display = |owner, mut previous: Option<CandidateWindow>| -> Result<_> {
                let start = Instant::now();
                if legacy {
                    drop(previous.take());
                }
                let mut window = CandidateWindow::new(owner, previous, |_| {}, |_| {})?;
                window.show(&page, RECT::default())?;
                assert!(window.state.target.borrow().is_none());
                if legacy {
                    let dpi = unsafe { GetDpiForWindow(window.hwnd) }.max(96) as f32;
                    let target = window.state.create_target_with(
                        window.hwnd,
                        D2D1_RENDER_TARGET_PROPERTIES {
                            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                            ..Paint::target_properties(dpi)
                        },
                    )?;
                    window.state.target.replace(Some(target));
                }
                window.state.draw(window.hwnd)?;
                Ok((window, start.elapsed()))
            };
            let (window, first) = display(HWND::default(), None)?;
            let owner = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    None,
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    None,
                    None,
                )?
            };
            let result = display(owner, Some(window)).map(|(_, elapsed)| elapsed);
            unsafe { DestroyWindow(owner)? };
            eprintln!("legacy={legacy} first={first:?} owner_change={:?}", result?);
            Ok(())
        })
    }

    #[test]
    #[ignore = "run alone in a fresh release test process to measure cold initialization"]
    fn measure_default_popup_creation() -> Result<()> {
        measure_popup_creation(true)
    }

    #[test]
    #[ignore = "run alone in a fresh release test process to measure cold initialization"]
    fn measure_software_popup_creation() -> Result<()> {
        measure_popup_creation(false)
    }

    #[test]
    #[ignore = "measures a real Direct2D popup on a hidden Windows desktop; run alone in release mode"]
    fn measure_nine_row_selection() -> Result<()> {
        use std::time::Instant;
        host::hidden_desktop(|| {
            let mut window = CandidateWindow::new(HWND::default(), None, |_| {}, |_| {})?;
            let mut page = nine_rows();
            let caret = RECT::default();
            let mut show = Duration::ZERO;
            let mut draw = Duration::ZERO;
            let mut frames = 0;
            window.show(&page, caret)?;
            window.state.draw(window.hwnd)?;
            let warmup = STATS.take();
            let before = resources()?;
            for _ in 0..10 {
                for row in (1..9).chain((0..8).rev()) {
                    page.selected = row;
                    let start = Instant::now();
                    window.show(&page, caret)?;
                    show += start.elapsed();
                    let start = Instant::now();
                    window.state.draw(window.hwnd)?;
                    draw += start.elapsed();
                    frames += 1;
                }
            }
            let after = resources()?;
            let stats = STATS.take();
            eprintln!(
                "frames={frames} show/frame={:?} draw/frame={:?} warmup={warmup:?} measured={stats:?} gdi={}→{} handles={}→{}",
                show / frames,
                draw / frames,
                before.0,
                after.0,
                before.1,
                after.1
            );
            assert_eq!(stats.labels, 0);
            assert_eq!(stats.brushes, 0);
            assert_eq!(stats.positions, 0);
            assert_eq!(stats.footers, frames as usize);
            Ok(())
        })
    }
}
