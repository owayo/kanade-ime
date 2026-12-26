use super::*;
use std::sync::Mutex;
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
pub struct CandidateWindow {
    hwnd: HWND,
    owner: HWND,
    state: Rc<Paint>,
}
struct Paint {
    _guard: ModuleGuard,
    page: RefCell<ipc::CandidatePage>,
    pressed: Cell<Option<ipc::CandidateHandle>>,
    factory: ID2D1Factory,
    text: RefCell<IDWriteTextFormat>,
    footer: IDWriteTextFormat,
    badge: IDWriteTextFormat,
    fonts: IDWriteFactory,
    target: RefCell<Option<ID2D1HwndRenderTarget>>,
    select: Box<dyn Fn(ipc::CandidateHandle)>,
    poll: Box<dyn Fn(bool)>,
    polls: Cell<u8>,
    timer: Cell<usize>,
    once: Cell<bool>,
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
        select: impl Fn(ipc::CandidateHandle) + 'static,
        poll: impl Fn(bool) + 'static,
    ) -> Result<Self> {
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
        let factory =
            unsafe { D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
        let fonts: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };
        let text = text_format(&fonts, 17.0)?;
        let footer = text_format(&fonts, 13.0)?;
        let badge = text_format(&fonts, 13.0)?;
        unsafe {
            badge.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            badge.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        let state = Rc::new(Paint {
            _guard: ModuleGuard::new(),
            page: RefCell::new(ipc::CandidatePage::default()),
            pressed: Cell::new(None),
            factory,
            text: RefCell::new(text),
            footer,
            badge,
            fonts,
            target: RefCell::new(None),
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
    pub fn owned_by(&self, owner: HWND) -> bool {
        self.owner == owner && unsafe { IsWindow(Some(self.hwnd)) }.as_bool()
    }
    pub fn show(&mut self, page: &ipc::CandidatePage, caret: RECT) -> Result<()> {
        let old_size = self
            .state
            .page
            .try_borrow()
            .map_err(|_| failure())?
            .font_size;
        if old_size != page.font_size {
            let text = text_format(&self.state.fonts, page.font_size.clamp(12.0, 40.0))?;
            *self.state.text.try_borrow_mut().map_err(|_| failure())? = text;
        }
        if let Ok(mut current) = self.state.page.try_borrow_mut() {
            *current = page.clone();
        }
        let scale = unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f64 / 96.0;
        let width = (520.0 * scale) as i32;
        let height = ((page.items.len() as f64
            * (f64::from(page.font_size.clamp(12.0, 40.0)) + 19.0)
            + 34.0)
            * scale) as i32;
        let mut x = caret.left;
        let mut y = caret.bottom + 4;
        let monitor = unsafe { MonitorFromRect(&caret, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            x = x
                .max(info.rcWork.left)
                .min((info.rcWork.right - width).max(info.rcWork.left));
            if y + height > info.rcWork.bottom {
                y = (caret.top - height - 4).max(info.rcWork.top);
            }
        }
        unsafe {
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )?;
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
        Ok(())
    }
    pub fn hide(&self) {
        self.state.pressed.set(None);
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
            let expired = state.polls.get() >= 12;
            if expired || state.once.get() {
                unsafe {
                    let _ = KillTimer(Some(hwnd), w.0);
                }
            } else {
                state.polls.set(state.polls.get() + 1);
            }
            let _ =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (state.poll)(expired)));
            return LRESULT(0);
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let _ = BeginPaint(hwnd, &mut ps);
            }
            if let Some(state) = unsafe { state.as_ref() } {
                let _ = state.draw(hwnd);
            }
            unsafe {
                let _ = EndPaint(hwnd, &ps);
            }
            return LRESULT(0);
        }
        WM_SIZE => {
            if let Some(state) = unsafe { state.as_ref() }
                && let Ok(mut target) = state.target.try_borrow_mut()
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
                let row_height = state
                    .page
                    .try_borrow()
                    .map(|p| f64::from(p.font_size.clamp(12.0, 40.0)) + 19.0)
                    .unwrap_or(36.0);
                let row = (((l.0 >> 16) & 0xffff) as f64 / scale / row_height) as usize;
                let handle = state
                    .page
                    .try_borrow()
                    .ok()
                    .and_then(|p| p.items.get(row).and_then(|c| c.handle));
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
    fn draw(&self, hwnd: HWND) -> Result<()> {
        let mut target = self.target.try_borrow_mut().map_err(|_| failure())?;
        if target.is_none() {
            let mut rect = RECT::default();
            unsafe {
                GetClientRect(hwnd, &mut rect)?;
            }
            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
            *target = Some(unsafe {
                self.factory.CreateHwndRenderTarget(
                    &D2D1_RENDER_TARGET_PROPERTIES {
                        dpiX: dpi,
                        dpiY: dpi,
                        ..Default::default()
                    },
                    &D2D1_HWND_RENDER_TARGET_PROPERTIES {
                        hwnd,
                        pixelSize: D2D_SIZE_U {
                            width: (rect.right - rect.left).max(1) as u32,
                            height: (rect.bottom - rect.top).max(1) as u32,
                        },
                        presentOptions: D2D1_PRESENT_OPTIONS_NONE,
                    },
                )?
            });
        }
        let rt = target.as_ref().ok_or_else(failure)?;
        let page = self.page.try_borrow().map_err(|_| failure())?;
        let text_format = self.text.try_borrow().map_err(|_| failure())?;
        let row_height = page.font_size.clamp(12.0, 40.0) + 19.0;
        let ink = unsafe {
            rt.CreateSolidColorBrush(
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
            rt.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.9,
                    g: 0.94,
                    b: 1.0,
                    a: 1.0,
                },
                None,
            )?
        };
        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.99,
                g: 0.99,
                b: 1.0,
                a: 1.0,
            }));
        }
        for (row, item) in page.items.iter().enumerate() {
            let top = row as f32 * row_height;
            let mut rect = D2D_RECT_F {
                left: 8.0,
                top,
                right: 512.0,
                bottom: top + row_height - 1.0,
            };
            if page.highlighted_row() == Some(row as u32) {
                unsafe {
                    rt.FillRectangle(&rect, &accent);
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
                    rt.DrawRoundedRectangle(&badge, &ink, 1.0, None);
                    rt.DrawText(
                        &[b'A' as u16, b'I' as u16],
                        &self.badge,
                        &badge.rect,
                        &ink,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
                rect.right = badge.rect.left - 6.0;
            }
            let annotation = match item.annotation.as_str() {
                "ひらがな" | "カタカナ" | "アルファベット" => "",
                other => other,
            };
            let label = if page.suggestion {
                format!("{}   {}", item.value, annotation)
            } else {
                format!("{}  {}   {}", item.number, item.value, annotation)
            };
            let text: Vec<u16> = label.encode_utf16().collect();
            unsafe {
                rt.DrawText(
                    &text,
                    &*text_format,
                    &rect,
                    &ink,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
        }
        let footer: Vec<u16> = page.status_line().encode_utf16().collect();
        let top = page.items.len() as f32 * row_height;
        unsafe {
            rt.DrawText(
                &footer,
                &self.footer,
                &D2D_RECT_F {
                    left: 10.0,
                    top,
                    right: 510.0,
                    bottom: top + 32.0,
                },
                &ink,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
        if unsafe { rt.EndDraw(None, None) }.is_err() {
            target.take();
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn a_mouse_click_uses_the_handle_from_the_pressed_page() -> Result<()> {
    let clicked = Rc::new(Cell::new(None));
    let capture = clicked.clone();
    let window = CandidateWindow::new(HWND::default(), move |h| capture.set(Some(h)), |_| {})?;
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
    window.state.page.replace(current(handle));
    unsafe { SendMessageW(window.hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), None) };
    handle.candidate_revision += 1;
    window.state.page.replace(current(handle));
    unsafe { SendMessageW(window.hwnd, WM_LBUTTONUP, None, None) };
    assert_eq!(clicked.get(), None);
    unsafe {
        SendMessageW(window.hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), None);
        SendMessageW(window.hwnd, WM_LBUTTONUP, None, None);
    }
    assert_eq!(clicked.get(), Some(handle));
    Ok(())
}
