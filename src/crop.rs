use crate::{
    crop_geometry::{CropRect, from_points, normalized_aspect},
    picture::{self, Picture},
};
use std::path::{Path, PathBuf};
use windows::{
    Win32::{
        Foundation::{
            COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT,
            WPARAM,
        },
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow},
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture},
            WindowsAndMessaging::*,
        },
    },
    core::{Error, PCWSTR, Result, w},
};
const CLASS: PCWSTR = w!("LightShade.CropPreview.2B2703D7");

#[derive(Clone)]
pub struct Target {
    pub id: String,
    pub size: (u32, u32),
    pub name: String,
    pub all_screens: bool,
}
pub fn primary_target() -> Result<Target> {
    let list = crate::monitors::enumerate()?;
    let monitor = crate::monitors::target(&list, None)
        .ok_or_else(|| Error::new(windows::Win32::Foundation::E_FAIL, "没有可用显示器。"))?;
    Ok(Target {
        id: monitor.id.clone(),
        size: monitor.size(),
        name: monitor.name.clone(),
        all_screens: true,
    })
}

#[derive(Clone)]
pub struct Selection {
    pub path: PathBuf,
    pub crop: CropRect,
    pub lock_ratio: bool,
    pub source_id: String,
    pub target: Target,
    pub mode: crate::config::ImageDisplayMode,
}
pub struct CropWindow {
    hwnd: HWND,
    state: Box<State>,
}
struct State {
    owner: HWND,
    path: PathBuf,
    picture: Picture,
    source_id: String,
    target: Target,
    mode: crate::config::ImageDisplayMode,
    crop: CropRect,
    drag: Option<Drag>,
    lock_ratio: bool,
    font: HFONT,
    heading: HFONT,
    dpi: u32,
    result: Option<Selection>,
}
#[derive(Clone, Copy)]
enum Drag {
    Move {
        start: (f32, f32),
        initial: CropRect,
    },
    Resize {
        anchor: (f32, f32),
    },
}
#[derive(Clone, Copy)]
struct Layout {
    image: RECT,
    desktop: RECT,
    footer: i32,
}
impl State {
    fn scale(&self, n: i32) -> i32 {
        (n * self.dpi as i32 + 48) / 96
    }
    fn ratio(&self) -> f32 {
        normalized_aspect(self.picture.source_size(), self.target.size)
    }
    fn reset(&mut self) {
        self.crop = if self.lock_ratio {
            CropRect::FULL.fit_aspect(self.ratio())
        } else {
            CropRect::FULL
        };
    }
    fn layout(&self, hwnd: HWND) -> Layout {
        let mut rect = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rect);
        }
        let pad = self.scale(24);
        let footer = rect.bottom - self.scale(64);
        let available = (rect.right - 3 * pad).max(3);
        let left_width = available * 2 / 3;
        let image = fitted(
            RECT {
                left: pad,
                top: self.scale(106),
                right: pad + left_width,
                bottom: footer - self.scale(24),
            },
            self.picture.source_size(),
        );
        let desktop = fitted(
            RECT {
                left: 2 * pad + left_width,
                top: self.scale(106),
                right: rect.right - pad,
                bottom: footer - self.scale(24),
            },
            self.target.size,
        );
        Layout {
            image,
            desktop,
            footer,
        }
    }
    fn point(&self, hwnd: HWND, point: POINT, clamp: bool) -> Option<(f32, f32)> {
        let rect = self.layout(hwnd).image;
        if !clamp && !in_rect(rect, point) {
            return None;
        }
        Some((
            (point.x - rect.left) as f32 / (rect.right - rect.left).max(1) as f32,
            (point.y - rect.top) as f32 / (rect.bottom - rect.top).max(1) as f32,
        ))
        .map(|(x, y)| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
    }
    fn selection_rect(&self, hwnd: HWND) -> RECT {
        let bounds = self.layout(hwnd).image;
        let width = (bounds.right - bounds.left) as f32;
        let height = (bounds.bottom - bounds.top) as f32;
        RECT {
            left: bounds.left + (self.crop.x * width).round() as i32,
            top: bounds.top + (self.crop.y * height).round() as i32,
            right: bounds.left + ((self.crop.x + self.crop.width) * width).round() as i32,
            bottom: bounds.top + ((self.crop.y + self.crop.height) * height).round() as i32,
        }
    }
    fn hit_corner(&self, hwnd: HWND, point: POINT) -> Option<(f32, f32)> {
        let rect = self.selection_rect(hwnd);
        let tolerance = self.scale(9);
        let right = self.crop.x + self.crop.width;
        let bottom = self.crop.y + self.crop.height;
        for ((x, y), anchor) in [
            ((rect.left, rect.top), (right, bottom)),
            ((rect.right, rect.top), (self.crop.x, bottom)),
            ((rect.left, rect.bottom), (right, self.crop.y)),
            ((rect.right, rect.bottom), (self.crop.x, self.crop.y)),
        ] {
            if (point.x - x).abs() <= tolerance && (point.y - y).abs() <= tolerance {
                return Some(anchor);
            }
        }
        None
    }
    fn move_pointer(&mut self, hwnd: HWND, point: POINT) {
        let Some(end) = self.point(hwnd, point, true) else {
            return;
        };
        match self.drag {
            Some(Drag::Move { start, initial }) => {
                self.crop = initial.moved(end.0 - start.0, end.1 - start.1)
            }
            Some(Drag::Resize { anchor }) => {
                if let Some(crop) = from_points(anchor, end, self.lock_ratio.then(|| self.ratio()))
                {
                    let (w, h) = self.picture.source_size();
                    if crop.width * w as f32 >= 1.0 && crop.height * h as f32 >= 1.0 {
                        self.crop = crop;
                    }
                }
            }
            None => return,
        }
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
    fn recreate_fonts(&mut self, hwnd: HWND) {
        let old = [self.font, self.heading];
        self.font = font(self.scale(14), 400);
        self.heading = font(self.scale(20), 600);
        unsafe {
            for id in [301, 302, 303, 304, 305] {
                if let Ok(control) = GetDlgItem(Some(hwnd), id) {
                    SendMessageW(
                        control,
                        WM_SETFONT,
                        Some(WPARAM(self.font.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
            }
            for font in old {
                if !font.is_invalid() {
                    let _ = DeleteObject(font.into());
                }
            }
        }
    }
    fn position_controls(&self, hwnd: HWND) {
        let mut rect = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rect);
        }
        let y = self.layout(hwnd).footer + self.scale(14);
        unsafe {
            if let Ok(combo) = GetDlgItem(Some(hwnd), 305) {
                let _ = SetWindowPos(
                    combo,
                    None,
                    rect.right - self.scale(216),
                    self.scale(18),
                    self.scale(192),
                    self.scale(200),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        let button_width = self.scale(104);
        for (id, x, width) in [
            (301, self.scale(24), button_width),
            (302, self.scale(140), self.scale(170)),
            (304, rect.right - self.scale(244), button_width),
            (303, rect.right - self.scale(128), button_width),
        ] {
            unsafe {
                if let Ok(control) = GetDlgItem(Some(hwnd), id) {
                    let _ = SetWindowPos(
                        control,
                        None,
                        x,
                        y,
                        width,
                        self.scale(36),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        }
    }
    fn refresh_target(&mut self, hwnd: HWND) {
        if let Ok(monitors) = crate::monitors::enumerate()
            && let Some(monitor) = monitors.iter().find(|m| m.id == self.target.id)
        {
            self.target.size = monitor.size();
            self.target.name = monitor.name.clone();
            if self.lock_ratio {
                self.crop = self.crop.fit_aspect(self.ratio());
            }
            self.drag = None;
            unsafe {
                let _ = ReleaseCapture();
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }
}
impl Drop for State {
    fn drop(&mut self) {
        unsafe {
            for f in [self.font, self.heading] {
                if !f.is_invalid() {
                    let _ = DeleteObject(f.into());
                }
            }
        }
    }
}

impl CropWindow {
    pub fn open(
        owner: HWND,
        path: &Path,
        initial: Option<CropRect>,
        lock_ratio: bool,
        background: COLORREF,
        target: Target,
        mode: crate::config::ImageDisplayMode,
    ) -> Result<Self> {
        let source_id = picture::source_identity(path)?;
        let picture = Picture::load(
            path,
            (1600, 1200),
            windows::Win32::UI::Shell::DWPOS_FIT,
            background,
        )?;
        if source_id != picture::source_identity(path)? {
            return Err(Error::new(
                windows::Win32::Foundation::E_FAIL,
                "图片已更改，请重新打开裁剪。",
            ));
        }
        let mut crop = initial
            .and_then(CropRect::clamped)
            .unwrap_or(CropRect::FULL);
        if lock_ratio {
            crop = crop.fit_aspect(normalized_aspect(picture.source_size(), target.size));
        }
        let mut state = Box::new(State {
            owner,
            path: path.to_path_buf(),
            picture,
            source_id,
            target,
            mode,
            crop,
            drag: None,
            lock_ratio,
            dpi: 96,
            font: HFONT::default(),
            heading: HFONT::default(),
            result: None,
        });
        unsafe {
            let instance = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(Error::from_thread());
            }
            let hwnd = CreateWindowExW(
                WS_EX_CONTROLPARENT,
                CLASS,
                w!("LightShade · 裁剪图片"),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                1000,
                650,
                Some(owner),
                None,
                Some(instance),
                None,
            )?;
            state.dpi = GetDpiForWindow(hwnd).max(96);
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                std::ptr::from_mut(&mut *state) as isize,
            );
            let window = Self { hwnd, state };
            for (id, label) in [
                (301, w!("重置选区")),
                (
                    302,
                    if lock_ratio {
                        w!("比例：锁定屏幕")
                    } else {
                        w!("比例：自由")
                    },
                ),
                (304, w!("取消")),
                (303, w!("确认应用")),
            ] {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("BUTTON"),
                    label,
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | WINDOW_STYLE(if id == 303 {
                            BS_DEFPUSHBUTTON
                        } else {
                            BS_PUSHBUTTON
                        } as u32),
                    0,
                    0,
                    1,
                    1,
                    Some(hwnd),
                    Some(HMENU(id as *mut _)),
                    Some(instance),
                    None,
                )?;
            }
            let combo = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("COMBOBOX"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
                0,
                0,
                1,
                1,
                Some(hwnd),
                Some(HMENU(305 as *mut _)),
                Some(instance),
                None,
            )?;
            for label in ["填充", "适应", "拉伸", "手动裁剪"] {
                let wide: Vec<u16> = label.encode_utf16().chain([0]).collect();
                SendMessageW(
                    combo,
                    CB_ADDSTRING,
                    None,
                    Some(LPARAM(wide.as_ptr() as isize)),
                );
            }
            let index = match window.state.mode {
                crate::config::ImageDisplayMode::Fit => 1,
                crate::config::ImageDisplayMode::Stretch => 2,
                crate::config::ImageDisplayMode::Crop => 3,
                _ => 0,
            };
            SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(index)), None);
            let state = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State);
            state.recreate_fonts(hwnd);
            let mut bounds = RECT {
                right: state.scale(960),
                bottom: state.scale(600),
                ..Default::default()
            };
            AdjustWindowRectExForDpi(
                &mut bounds,
                WS_OVERLAPPEDWINDOW,
                false,
                WS_EX_CONTROLPARENT,
                state.dpi,
            )?;
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
            state.position_controls(hwnd);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = UpdateWindow(hwnd);
            Ok(window)
        }
    }
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }
    pub fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(self.hwnd);
        }
    }
    pub fn take_result(&mut self) -> Option<Selection> {
        self.state.result.take()
    }
}
impl Drop for CropWindow {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State };
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    }
    // Keep references scoped to each event; calls that pump messages use the stable Box pointer.
    match message {
        WM_PAINT => unsafe {
            let state = &*state_ptr;
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            if !dc.is_invalid() {
                paint_buffered(hwnd, dc, state);
            }
            let _ = EndPaint(hwnd, &paint);
            LRESULT(0)
        },
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
            unsafe {
                (&*state_ptr).position_controls(hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => unsafe {
            let info = &mut *(lparam.0 as *mut MINMAXINFO);
            info.ptMinTrackSize = POINT {
                x: (&*state_ptr).scale(720),
                y: (&*state_ptr).scale(460),
            };
            LRESULT(0)
        },
        WM_DPICHANGED => unsafe {
            let state = &mut *state_ptr;
            state.dpi = wparam.0 as u16 as u32;
            state.recreate_fonts(hwnd);
            let rect = *(lparam.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                None,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            LRESULT(0)
        },
        WM_DISPLAYCHANGE => {
            unsafe {
                (&mut *state_ptr).refresh_target(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => unsafe {
            let state = &mut *state_ptr;
            if state.mode != crate::config::ImageDisplayMode::Crop {
                return LRESULT(0);
            }
            let point = client_point(lparam);
            if let Some(anchor) = state.hit_corner(hwnd, point) {
                state.drag = Some(Drag::Resize { anchor });
            } else if let Some(start) = state.point(hwnd, point, false) {
                state.drag = Some(if state.crop.contains(start) {
                    Drag::Move {
                        start,
                        initial: state.crop,
                    }
                } else {
                    Drag::Resize { anchor: start }
                });
            }
            if state.drag.is_some() {
                let _ = SetCapture(hwnd);
            }
            LRESULT(0)
        },
        WM_MOUSEMOVE => {
            unsafe {
                (&mut *state_ptr).move_pointer(hwnd, client_point(lparam));
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => unsafe {
            (&mut *state_ptr).move_pointer(hwnd, client_point(lparam));
            (&mut *state_ptr).drag = None;
            let _ = ReleaseCapture();
            LRESULT(0)
        },
        WM_CAPTURECHANGED => {
            unsafe {
                (&mut *state_ptr).drag = None;
            }
            LRESULT(0)
        }
        WM_SETCURSOR if lparam.0 as u16 as u32 == HTCLIENT => unsafe {
            let mut point = POINT::default();
            let _ = GetCursorPos(&mut point);
            let _ = ScreenToClient(hwnd, &mut point);
            let state = &*state_ptr;
            let cursor = if state.mode != crate::config::ImageDisplayMode::Crop {
                IDC_ARROW
            } else if state.hit_corner(hwnd, point).is_some() {
                IDC_SIZENWSE
            } else if state
                .point(hwnd, point, false)
                .is_some_and(|p| state.crop.contains(p))
            {
                IDC_SIZEALL
            } else {
                IDC_ARROW
            };
            if let Ok(cursor) = LoadCursorW(None, cursor) {
                SetCursor(Some(cursor));
            }
            LRESULT(1)
        },
        WM_COMMAND => {
            if wparam.0 & 0xffff == 305 && wparam.0 >> 16 == CBN_SELCHANGE as usize {
                unsafe {
                    if let Ok(combo) = GetDlgItem(Some(hwnd), 305) {
                        let index = SendMessageW(combo, CB_GETCURSEL, None, None).0;
                        (*state_ptr).mode = match index {
                            1 => crate::config::ImageDisplayMode::Fit,
                            2 => crate::config::ImageDisplayMode::Stretch,
                            3 => crate::config::ImageDisplayMode::Crop,
                            _ => crate::config::ImageDisplayMode::Fill,
                        };
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                return LRESULT(0);
            }
            if wparam.0 >> 16 != BN_CLICKED as usize {
                return LRESULT(0);
            }
            let state = unsafe { &mut *state_ptr };
            match match wparam.0 & 0xffff {
                1 => 303,
                2 => 304,
                id => id,
            } {
                301 => state.reset(),
                302 => {
                    state.lock_ratio = !state.lock_ratio;
                    if state.lock_ratio {
                        state.crop = state.crop.fit_aspect(state.ratio());
                    }
                    unsafe {
                        if let Ok(button) = GetDlgItem(Some(hwnd), 302) {
                            let _ = SetWindowTextW(
                                button,
                                if state.lock_ratio {
                                    w!("比例：锁定屏幕")
                                } else {
                                    w!("比例：自由")
                                },
                            );
                        }
                    }
                }
                303 => {
                    state.result = Some(Selection {
                        path: state.path.clone(),
                        crop: state.crop,
                        lock_ratio: state.lock_ratio,
                        source_id: state.source_id.clone(),
                        target: state.target.clone(),
                        mode: state.mode.clone(),
                    });
                    notify(state.owner, hwnd, 1);
                }
                304 => notify(state.owner, hwnd, 0),
                _ => {}
            }
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            notify(unsafe { (*state_ptr).owner }, hwnd, 0);
            LRESULT(0)
        }
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, message, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}
fn notify(owner: HWND, window: HWND, result: usize) {
    unsafe {
        let _ = PostMessageW(
            Some(owner),
            crate::CROP_COMPLETE_MESSAGE,
            WPARAM(result),
            LPARAM(window.0 as isize),
        );
    }
}
fn client_point(value: LPARAM) -> POINT {
    POINT {
        x: value.0 as u16 as i16 as i32,
        y: (value.0 >> 16) as u16 as i16 as i32,
    }
}
fn in_rect(r: RECT, p: POINT) -> bool {
    p.x >= r.left && p.x <= r.right && p.y >= r.top && p.y <= r.bottom
}
fn fitted(bounds: RECT, size: (u32, u32)) -> RECT {
    let fit = picture::fit_inside(
        (bounds.right - bounds.left, bounds.bottom - bounds.top),
        (size.0 as i32, size.1 as i32),
    );
    RECT {
        left: bounds.left + fit.X,
        top: bounds.top + fit.Y,
        right: bounds.left + fit.X + fit.Width,
        bottom: bounds.top + fit.Y + fit.Height,
    }
}
fn font(height: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Microsoft YaHei UI"),
        )
    }
}
fn text_at(dc: HDC, font: HFONT, text: &str, rect: RECT, color: COLORREF) {
    unsafe {
        let previous = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, color);
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut bounds = rect;
        DrawTextW(
            dc,
            &mut wide,
            &mut bounds,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(dc, previous);
    }
}
fn paint_window(hwnd: HWND, dc: HDC, state: &State) {
    let mut bounds = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut bounds);
    }
    let layout = state.layout(hwnd);
    picture::fill(dc, bounds, COLORREF(0x00fa_faf8));
    let row = |top, height| RECT {
        left: state.scale(24),
        top: state.scale(top),
        right: bounds.right - state.scale(24),
        bottom: state.scale(top + height),
    };
    text_at(
        dc,
        state.heading,
        "裁剪图片",
        row(16, 30),
        COLORREF(0x002c_2925),
    );
    text_at(
        dc,
        state.font,
        &format!(
            "{} · {} × {} · {}",
            state.target.name,
            state.target.size.0,
            state.target.size.1,
            if state.target.all_screens {
                "应用到全部屏幕，按各屏比例生成"
            } else {
                "仅应用到此屏幕"
            }
        ),
        row(50, 24),
        COLORREF(0x006e_6964),
    );
    text_at(
        dc,
        state.font,
        "原图与选区",
        row(80, 24),
        COLORREF(0x002c_2925),
    );
    let mut right_label = row(80, 24);
    right_label.left = layout.desktop.left;
    text_at(
        dc,
        state.font,
        "桌面效果",
        right_label,
        COLORREF(0x002c_2925),
    );
    state.picture.paint_crop(dc, CropRect::FULL, layout.image);
    let (position, crop) = match state.mode {
        crate::config::ImageDisplayMode::Fit => {
            (windows::Win32::UI::Shell::DWPOS_FIT, CropRect::FULL)
        }
        crate::config::ImageDisplayMode::Stretch => {
            (windows::Win32::UI::Shell::DWPOS_STRETCH, CropRect::FULL)
        }
        crate::config::ImageDisplayMode::Crop => (windows::Win32::UI::Shell::DWPOS_FIT, state.crop),
        _ => (windows::Win32::UI::Shell::DWPOS_FILL, CropRect::FULL),
    };
    state.picture.paint_mode(dc, crop, layout.desktop, position);
    let selected = state.selection_rect(hwnd);
    // An outline and four handles keep both bright and dark pictures readable.
    unsafe {
        let dark = CreateSolidBrush(COLORREF(0x003a_3028));
        let light = CreateSolidBrush(COLORREF(0x00ff_ffff));
        if state.mode == crate::config::ImageDisplayMode::Crop
            && !dark.is_invalid()
            && !light.is_invalid()
        {
            FrameRect(dc, &selected, dark);
            let inset = RECT {
                left: selected.left + 1,
                top: selected.top + 1,
                right: selected.right - 1,
                bottom: selected.bottom - 1,
            };
            FrameRect(dc, &inset, light);
            let half = state.scale(4);
            for (x, y) in [
                (selected.left, selected.top),
                (selected.right, selected.top),
                (selected.left, selected.bottom),
                (selected.right, selected.bottom),
            ] {
                let rect = RECT {
                    left: x - half,
                    top: y - half,
                    right: x + half,
                    bottom: y + half,
                };
                FillRect(dc, &rect, light);
                FrameRect(dc, &rect, dark);
            }
        }
        if !dark.is_invalid() {
            let _ = DeleteObject(dark.into());
        }
        if !light.is_invalid() {
            let _ = DeleteObject(light.into());
        }
    }
    let note = RECT {
        left: state.scale(24),
        top: layout.footer - state.scale(22),
        right: bounds.right - state.scale(24),
        bottom: layout.footer,
    };
    text_at(
        dc,
        state.font,
        "透明区域使用桌面背景色；自由比例保留选区比例，空余区域留边。",
        note,
        COLORREF(0x006e_6964),
    );
}

fn paint_buffered(hwnd: HWND, dc: HDC, state: &State) {
    unsafe {
        let mut rect = RECT::default();
        if GetClientRect(hwnd, &mut rect).is_err() || rect.right <= 0 || rect.bottom <= 0 {
            return;
        }
        let buffer = CreateCompatibleDC(Some(dc));
        if buffer.is_invalid() {
            paint_window(hwnd, dc, state);
            return;
        }
        let bitmap = CreateCompatibleBitmap(dc, rect.right, rect.bottom);
        if bitmap.is_invalid() {
            let _ = DeleteDC(buffer);
            paint_window(hwnd, dc, state);
            return;
        }
        let old = SelectObject(buffer, bitmap.into());
        paint_window(hwnd, buffer, state);
        let _ = BitBlt(
            dc,
            0,
            0,
            rect.right,
            rect.bottom,
            Some(buffer),
            0,
            0,
            SRCCOPY,
        );
        SelectObject(buffer, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(buffer);
    }
}
