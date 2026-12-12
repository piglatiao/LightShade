//! Native UI-thread volume control. Programmatic changes never notify the parent.
use windows::{
    Win32::{
        Foundation::{
            COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT,
            RECT, WPARAM,
        },
        Graphics::Gdi::*,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                GetCapture, GetFocus, IsWindowEnabled, ReleaseCapture, SetCapture, SetFocus,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Error, PCWSTR, Result, w},
};

pub const CLASS: PCWSTR = w!("LightShade.VolumeSlider");
pub const CHANGED: u32 = WM_APP + 0x75;
const SET_VALUE: u32 = WM_USER + 1;
const GET_VALUE: u32 = WM_USER + 2;
const ACCENT: COLORREF = COLORREF(0x58650B);
const TEXT: COLORREF = COLORREF(0x242618);
const MUTED: COLORREF = COLORREF(0x626751);
const TRACK: COLORREF = COLORREF(0xE1E5DB);
const WHITE: COLORREF = COLORREF(0xFFFFFF);

struct State {
    percent: u8,
    dragging: bool,
    dpi: u32,
    font: HFONT,
    owns_font: bool,
}

impl State {
    fn new(hwnd: HWND) -> Self {
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        Self {
            percent: 100,
            dragging: false,
            dpi,
            font: make_font(dpi),
            owns_font: true,
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        if self.owns_font && !self.font.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.font.into());
            }
        }
    }
}

pub fn register(instance: HINSTANCE) -> Result<()> {
    let class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        hCursor: unsafe { LoadCursorW(None, IDC_HAND)? },
        lpszClassName: CLASS,
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0
        && unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS
    {
        return Err(Error::from_thread());
    }
    Ok(())
}

/// Change the displayed value without notifying the parent.
pub fn set_value(hwnd: HWND, percent: u8) {
    unsafe {
        SendMessageW(
            hwnd,
            SET_VALUE,
            Some(WPARAM(percent.min(100) as usize)),
            None,
        );
    }
}

pub fn value(hwnd: HWND) -> u8 {
    unsafe { SendMessageW(hwnd, GET_VALUE, None, None).0.clamp(0, 100) as u8 }
}

fn scale(value: i32, dpi: u32) -> i32 {
    ((value as i64 * dpi as i64 + 48) / 96) as i32
}

fn make_font(dpi: u32) -> HFONT {
    unsafe {
        CreateFontW(
            -scale(13, dpi),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            w!("Microsoft YaHei UI"),
        )
    }
}

fn state(hwnd: HWND) -> *mut State {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State }
}

fn invalidate(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn bounds(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rect);
    }
    rect
}

fn track_bounds(rect: RECT, dpi: u32) -> (i32, i32) {
    // Fixed-width text at both sides; the track takes all remaining room.
    let left = scale(42, dpi).min((rect.right - scale(12, dpi)).max(0));
    let right = (rect.right - scale(48, dpi)).max(left + 1);
    (left, right)
}

fn change(hwnd: HWND, percent: u8, notify: bool) {
    let ptr = state(hwnd);
    if ptr.is_null() {
        return;
    }
    let percent = percent.min(100);
    unsafe {
        if (*ptr).percent == percent {
            return;
        }
        (*ptr).percent = percent;
    }
    invalidate(hwnd);
    // Hold no State reference over the synchronous parent callback: it may set
    // a new value, disable the control, or destroy the entire window.
    if notify {
        if let Ok(parent) = unsafe { GetParent(hwnd) } {
            unsafe {
                SendMessageW(
                    parent,
                    CHANGED,
                    Some(WPARAM(percent as usize)),
                    Some(LPARAM(hwnd.0 as isize)),
                );
            }
        }
    }
}

fn mouse_change(hwnd: HWND, lparam: LPARAM) {
    let ptr = state(hwnd);
    if ptr.is_null() {
        return;
    }
    let x = lparam.0 as u16 as i16 as i32;
    let (left, right) = track_bounds(bounds(hwnd), unsafe { (*ptr).dpi });
    let percent =
        (((x - left).clamp(0, right - left) * 100 + (right - left) / 2) / (right - left)) as u8;
    change(hwnd, percent, true);
}

fn rounded(dc: HDC, rect: RECT, radius: i32, color: COLORREF) {
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    unsafe {
        let brush = SelectObject(dc, GetStockObject(DC_BRUSH));
        let pen = SelectObject(dc, GetStockObject(NULL_PEN));
        SetDCBrushColor(dc, color);
        let _ = RoundRect(
            dc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        );
        SelectObject(dc, pen);
        SelectObject(dc, brush);
    }
}

fn text(
    dc: HDC,
    font: HFONT,
    label: &str,
    mut rect: RECT,
    color: COLORREF,
    align: DRAW_TEXT_FORMAT,
) {
    let mut label: Vec<u16> = label.encode_utf16().collect();
    unsafe {
        let old = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, color);
        DrawTextW(
            dc,
            &mut label,
            &mut rect,
            DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | align,
        );
        SelectObject(dc, old);
    }
}

fn draw(hwnd: HWND, dc: HDC, rect: RECT) {
    let ptr = state(hwnd);
    if ptr.is_null() {
        return;
    }
    let (percent, dpi, font) = unsafe { ((*ptr).percent, (*ptr).dpi, (*ptr).font) };
    let enabled = unsafe { IsWindowEnabled(hwnd).as_bool() };
    let foreground = if enabled { TEXT } else { MUTED };
    let accent = if enabled { ACCENT } else { MUTED };
    unsafe {
        FillRect(dc, &rect, GetSysColorBrush(COLOR_WINDOW));
    }
    let (left, right) = track_bounds(rect, dpi);
    let center = (rect.bottom + rect.top) / 2;
    let thick = scale(4, dpi).max(2);
    let radius = scale(6, dpi).max(3);
    let x = left + ((right - left) * percent as i32 + 50) / 100;
    rounded(
        dc,
        RECT {
            left,
            top: center - thick / 2,
            right,
            bottom: center - thick / 2 + thick,
        },
        thick,
        TRACK,
    );
    rounded(
        dc,
        RECT {
            left,
            top: center - thick / 2,
            right: x,
            bottom: center - thick / 2 + thick,
        },
        thick,
        accent,
    );
    rounded(
        dc,
        RECT {
            left: x - radius,
            top: center - radius,
            right: x + radius + 1,
            bottom: center + radius + 1,
        },
        radius * 2 + 1,
        accent,
    );
    let inner = (radius - scale(2, dpi)).max(1);
    rounded(
        dc,
        RECT {
            left: x - inner,
            top: center - inner,
            right: x + inner + 1,
            bottom: center + inner + 1,
        },
        inner * 2 + 1,
        WHITE,
    );
    text(
        dc,
        font,
        "音量",
        RECT {
            left: scale(4, dpi),
            right: left - scale(10, dpi),
            ..rect
        },
        foreground,
        DT_LEFT,
    );
    text(
        dc,
        font,
        &format!("{percent}%"),
        RECT {
            left: right + scale(12, dpi),
            right: rect.right - scale(4, dpi),
            ..rect
        },
        foreground,
        DT_RIGHT,
    );
    if enabled && unsafe { GetFocus() } == hwnd {
        let inset = scale(1, dpi);
        let focus = RECT {
            left: inset,
            top: inset,
            right: rect.right - inset,
            bottom: rect.bottom - inset,
        };
        unsafe {
            let _ = DrawFocusRect(dc, &focus);
        }
    }
}

fn paint(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        if !dc.is_invalid() {
            let rect = bounds(hwnd);
            // Buffer only this small child; no parent invalidation or erase.
            crate::gallery::paint_buffered(dc, rect, &mut |buffer| draw(hwnd, buffer, rect));
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCCREATE => {
            let ptr = Box::into_raw(Box::new(State::new(hwnd)));
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
            }
            return LRESULT(1);
        }
        WM_NCDESTROY => {
            let ptr = state(hwnd);
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            if !ptr.is_null() {
                unsafe {
                    drop(Box::from_raw(ptr));
                }
            }
        }
        SET_VALUE => {
            change(hwnd, wparam.0.min(100) as u8, false);
            return LRESULT(0);
        }
        GET_VALUE => {
            let ptr = state(hwnd);
            return LRESULT(if ptr.is_null() {
                0
            } else {
                unsafe { (*ptr).percent as isize }
            });
        }
        WM_PRINTCLIENT => {
            if wparam.0 != 0 {
                draw(hwnd, HDC(wparam.0 as *mut _), bounds(hwnd));
            }
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            paint(hwnd);
            return LRESULT(0);
        }
        WM_GETDLGCODE => return LRESULT(DLGC_WANTARROWS as isize),
        WM_SETFOCUS | WM_KILLFOCUS => {
            invalidate(hwnd);
        }
        WM_ENABLE => {
            if wparam.0 == 0 {
                let ptr = state(hwnd);
                if !ptr.is_null() {
                    unsafe {
                        (*ptr).dragging = false;
                    }
                }
                if unsafe { GetCapture() } == hwnd {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
            }
            invalidate(hwnd);
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            if unsafe { IsWindowEnabled(hwnd).as_bool() } {
                unsafe {
                    let _ = SetFocus(Some(hwnd));
                }
                let ptr = state(hwnd);
                if !ptr.is_null() {
                    unsafe {
                        (*ptr).dragging = true;
                        SetCapture(hwnd);
                    }
                    mouse_change(hwnd, lparam);
                }
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let ptr = state(hwnd);
            if !ptr.is_null()
                && unsafe {
                    (*ptr).dragging && IsWindowEnabled(hwnd).as_bool() && GetCapture() == hwnd
                }
            {
                mouse_change(hwnd, lparam);
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let ptr = state(hwnd);
            if !ptr.is_null() && unsafe { (*ptr).dragging } {
                unsafe {
                    (*ptr).dragging = false;
                }
                // Release first: the parent notification may destroy this window.
                if unsafe { GetCapture() } == hwnd {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
                if unsafe { IsWindowEnabled(hwnd).as_bool() } {
                    mouse_change(hwnd, lparam);
                }
            }
            return LRESULT(0);
        }
        WM_CANCELMODE | WM_CAPTURECHANGED => {
            let ptr = state(hwnd);
            if !ptr.is_null() {
                unsafe {
                    (*ptr).dragging = false;
                }
            }
            if message == WM_CANCELMODE && unsafe { GetCapture() } == hwnd {
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            if unsafe { IsWindowEnabled(hwnd).as_bool() } {
                let current = value(hwnd);
                let next = match wparam.0 {
                    0x25 | 0x28 => current.saturating_sub(1), // Left / Down
                    0x26 | 0x27 => current.saturating_add(1).min(100), // Up / Right
                    0x21 => current.saturating_add(10).min(100), // Page Up
                    0x22 => current.saturating_sub(10),       // Page Down
                    0x24 => 0,                                // Home
                    0x23 => 100,                              // End
                    _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
                };
                change(hwnd, next, true);
            }
            return LRESULT(0);
        }
        WM_SETFONT => {
            let ptr = state(hwnd);
            if !ptr.is_null() {
                unsafe {
                    if (*ptr).owns_font && !(*ptr).font.is_invalid() {
                        let _ = DeleteObject((*ptr).font.into());
                    }
                    (*ptr).font = HFONT(wparam.0 as *mut _);
                    (*ptr).owns_font = false;
                }
            }
            if lparam.0 != 0 {
                invalidate(hwnd);
            }
            return LRESULT(0);
        }
        WM_GETFONT => {
            let ptr = state(hwnd);
            return LRESULT(if ptr.is_null() {
                0
            } else {
                unsafe { (*ptr).font.0 as isize }
            });
        }
        WM_DPICHANGED | 0x02E3 => {
            // WM_DPICHANGED_AFTERPARENT for child windows
            let ptr = state(hwnd);
            if !ptr.is_null() {
                let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
                unsafe {
                    (*ptr).dpi = dpi;
                    if (*ptr).owns_font {
                        let replacement = make_font(dpi);
                        if !(*ptr).font.is_invalid() {
                            let _ = DeleteObject((*ptr).font.into());
                        }
                        (*ptr).font = replacement;
                    }
                }
            }
            invalidate(hwnd);
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}
