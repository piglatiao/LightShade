use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, ERROR_NOT_FOUND, GetLastError, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, COLOR_BACKGROUND, CreateSolidBrush, DeleteObject, EndPaint, FillRect,
    GetMonitorInfoW, GetSysColor, HDC, InvalidateRect, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, PAINTSTRUCT, ScreenToClient, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, PCWSTR, Result, w};

use crate::picture::Picture;

const CLASS: PCWSTR = w!("LightShade.VideoHost");
const RAISE_DESKTOP: u32 = 0x052c;

pub fn background_color() -> COLORREF {
    COLORREF(unsafe { GetSysColor(COLOR_BACKGROUND) })
}

struct DesktopLayer {
    parent: HWND,
    background: HWND,
    icons: Option<HWND>,
}

impl DesktopLayer {
    fn find() -> Result<Self> {
        // Explorer uses a separate WorkerW on older layouts. New layouts use layered Progman
        // children, so the video window goes between the icon view and the system background.
        // See https://github.com/lively-community/lively/issues/2074.
        unsafe {
            let progman =
                FindWindowW(w!("Progman"), PCWSTR::null()).map_err(|_| missing_layer())?;
            if let Ok(layer) = Self::find_in_shell(progman) {
                return Ok(layer);
            }

            // Ask Explorer to create the background layer only when it is missing.
            SendMessageTimeoutW(
                progman,
                RAISE_DESKTOP,
                WPARAM(0x0d),
                LPARAM(1),
                SMTO_ABORTIFHUNG,
                500,
                None,
            );
            Self::find_in_shell(progman)
        }
    }

    fn find_in_shell(progman: HWND) -> Result<Self> {
        unsafe {
            if GetWindowLongPtrW(progman, GWL_EXSTYLE) as u32 & WS_EX_NOREDIRECTIONBITMAP.0 != 0 {
                let icons =
                    FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null())
                        .map_err(|_| missing_layer())?;
                let background =
                    FindWindowExW(Some(progman), Some(icons), w!("WorkerW"), PCWSTR::null())
                        .map_err(|_| missing_layer())?;
                return Ok(Self {
                    parent: progman,
                    background,
                    icons: Some(icons),
                });
            }

            let mut background = HWND::default();
            // EnumWindows returns failure when our callback terminates it after finding the layer.
            let _ = EnumWindows(
                Some(find_classic_background),
                LPARAM(&mut background as *mut HWND as isize),
            );
            if background.is_invalid() {
                return Err(missing_layer());
            }
            Ok(Self {
                parent: background,
                background,
                icons: None,
            })
        }
    }
}

unsafe extern "system" fn find_classic_background(
    window: HWND,
    data: LPARAM,
) -> windows::core::BOOL {
    unsafe {
        if FindWindowExW(Some(window), None, w!("SHELLDLL_DefView"), PCWSTR::null()).is_ok()
            && let Ok(background) = FindWindowExW(None, Some(window), w!("WorkerW"), PCWSTR::null())
        {
            *(data.0 as *mut HWND) = background;
            return false.into();
        }
    }
    true.into()
}

pub struct DesktopWindow {
    hwnd: HWND,
    layer: DesktopLayer,
    picture: Option<Box<Picture>>,
    visible: std::cell::Cell<bool>,
    bounds: Option<RECT>,
}

impl DesktopWindow {
    pub fn for_monitor(bounds: RECT) -> Result<Self> {
        Self::create(DesktopLayer::find()?, None, false, Some(bounds))
    }

    pub fn preview(picture: Picture) -> Result<Self> {
        let shell = unsafe { GetShellWindow() };
        if shell.is_invalid() {
            return Err(missing_layer());
        }
        // A static preview should never ask Explorer to rearrange the desktop.
        Self::create(
            DesktopLayer::find_in_shell(shell)?,
            Some(Box::new(picture)),
            true,
            None,
        )
    }

    fn create(
        layer: DesktopLayer,
        picture: Option<Box<Picture>>,
        visible: bool,
        bounds: Option<RECT>,
    ) -> Result<Self> {
        unsafe {
            let module = GetModuleHandleW(PCWSTR::null())?;
            let instance = HINSTANCE(module.0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                cbWndExtra: size_of::<isize>() as i32,
                hInstance: instance,
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(Error::from_thread());
            }

            let mut style = WS_EX_NOACTIVATE | WS_EX_NOPARENTNOTIFY | WS_EX_TRANSPARENT;
            if layer.icons.is_some() {
                style |= WS_EX_LAYERED;
            }
            let hwnd = CreateWindowExW(
                style,
                CLASS,
                PCWSTR::null(),
                WS_CHILD | WS_CLIPCHILDREN,
                0,
                0,
                1,
                1,
                Some(layer.parent),
                None,
                Some(instance),
                None,
            )?;
            let window = Self {
                hwnd,
                layer,
                picture,
                visible: std::cell::Cell::new(visible),
                bounds,
            };
            window.set_background(background_color());
            if let Some(picture) = window.picture.as_deref() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, std::ptr::from_ref(picture) as isize);
            }
            if window.layer.icons.is_some() {
                // An opaque layered child supports DX blt presentation on the raised desktop.
                SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)?;
            }
            window.resize()?;
            if window.picture.is_some() {
                let _ = UpdateWindow(hwnd);
            }
            Ok(window)
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn background(&self) -> COLORREF {
        COLORREF(unsafe { GetWindowLongPtrW(self.hwnd, WINDOW_LONG_PTR_INDEX(0)) } as u32)
    }

    pub fn set_background(&self, color: COLORREF) {
        unsafe {
            SetWindowLongPtrW(self.hwnd, WINDOW_LONG_PTR_INDEX(0), color.0 as isize);
            let _ = InvalidateRect(Some(self.hwnd), None, true);
        }
    }

    pub fn show(&self) -> Result<()> {
        self.visible.set(true);
        self.resize()
    }

    pub fn is_alive(&self) -> bool {
        unsafe {
            IsWindow(Some(self.hwnd)).as_bool()
                && GetParent(self.hwnd).ok() == Some(self.layer.parent)
                && IsWindow(Some(self.layer.background)).as_bool()
                && self
                    .layer
                    .icons
                    .is_none_or(|icons| IsWindow(Some(icons)).as_bool())
        }
    }

    pub fn resize(&self) -> Result<()> {
        if !self.is_alive() {
            return Err(missing_layer());
        }
        unsafe {
            let primary = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
            let mut monitor = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            GetMonitorInfoW(primary, &mut monitor).ok()?;
            let bounds = self.bounds.unwrap_or(monitor.rcMonitor);
            let mut origin = POINT {
                x: bounds.left,
                y: bounds.top,
            };
            ScreenToClient(self.layer.parent, &mut origin).ok()?;

            let mut flags = SWP_NOACTIVATE;
            if self.visible.get() {
                flags |= SWP_SHOWWINDOW;
            }
            if self.layer.icons.is_none() {
                flags |= SWP_NOZORDER;
            }
            SetWindowPos(
                self.hwnd,
                self.layer.icons,
                origin.x,
                origin.y,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                flags,
            )
        }
    }
}

impl Drop for DesktopWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => unsafe {
            if GetWindowLongPtrW(hwnd, GWLP_USERDATA) == 0 {
                paint_background(hwnd, HDC(wparam.0 as _));
            }
            LRESULT(1)
        },
        WM_PAINT | WM_PRINTCLIENT => unsafe {
            let picture = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Picture;
            let paint_content = |dc| {
                if let Some(picture) = picture.as_ref() {
                    picture.paint(dc);
                } else {
                    paint_background(hwnd, dc);
                }
            };
            if message == WM_PRINTCLIENT {
                paint_content(HDC(wparam.0 as _));
            } else {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                if !dc.is_invalid() {
                    paint_content(dc);
                }
                let _ = EndPaint(hwnd, &paint);
            }
            LRESULT(0)
        },
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, message, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn paint_background(hwnd: HWND, dc: HDC) {
    unsafe {
        let mut client = RECT::default();
        if dc.is_invalid() || GetClientRect(hwnd, &mut client).is_err() {
            return;
        }
        let color = COLORREF(GetWindowLongPtrW(hwnd, WINDOW_LONG_PTR_INDEX(0)) as u32);
        let brush = CreateSolidBrush(color);
        if !brush.is_invalid() {
            let _ = FillRect(dc, &client, brush);
            let _ = DeleteObject(brush.into());
        }
    }
}

fn missing_layer() -> Error {
    Error::new(ERROR_NOT_FOUND.to_hresult(), "找不到 Windows 桌面壁纸层")
}
