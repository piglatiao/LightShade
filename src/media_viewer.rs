use crate::{
    media_surface::{VideoSurface, draw_text},
    picture::{self, CropRect, Picture},
};
use std::{cell::RefCell, path::Path, rc::Rc};
use windows::{
    Win32::{
        Foundation::{
            COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM,
        },
        Graphics::Gdi::*,
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            LibraryLoader::GetModuleHandleW,
        },
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::{Error, PCWSTR, Result, w},
};

const CLASS: PCWSTR = w!("LightShade.MediaViewer.1");
const BACKGROUND: COLORREF = COLORREF(0x272B24);
const CANVAS: COLORREF = COLORREF(0xF6F7F5);
const TEXT: COLORREF = COLORREF(0x626751);
const STATUS_TIMER: usize = 1;
struct ComApartment;
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}
struct State {
    picture: RefCell<Option<Picture>>,
    video: RefCell<Option<VideoSurface>>,
    status: RefCell<String>,
    _com: ComApartment,
}

/// Open a modeless, resizable local preview; this never changes wallpaper or configuration.
/// Must be called on the application's Win32 UI thread. The window owns all preview resources.
pub fn open(owner: HWND, path: &Path, volume: u8, mute: bool) -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let com = ComApartment;
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
        let title = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        let title: Vec<u16> = format!("{title} — 媒体查看")
            .encode_utf16()
            .chain([0])
            .collect();
        let dpi = GetDpiForWindow(owner).max(96);
        let scale = |n: i32| (n * dpi as i32 + 48) / 96;
        let monitor = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info).ok()?;
        let work = info.rcWork;
        let width = scale(1040).min((work.right - work.left - scale(40)).max(320));
        let height = scale(740).min((work.bottom - work.top - scale(40)).max(240));
        let state = Rc::new(State {
            picture: RefCell::new(None),
            video: RefCell::new(None),
            status: RefCell::new("正在加载…".into()),
            _com: com,
        });
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            CLASS,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            work.left + (work.right - work.left - width) / 2,
            work.top + (work.bottom - work.top - height) / 2,
            width,
            height,
            Some(owner),
            None,
            Some(instance.into()),
            Some((&state as *const Rc<State>).cast()),
        )?;
        let is_video = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"));
        if is_video {
            match VideoSurface::for_viewer(hwnd, path, content_rect(hwnd), volume.min(100), mute) {
                Ok(video) => {
                    *state.status.borrow_mut() = video.status();
                    *state.video.borrow_mut() = Some(video);
                    if SetTimer(Some(hwnd), STATUS_TIMER, 200, None) == 0 {
                        // Playback remains fully functional if the optional status timer fails.
                        *state.status.borrow_mut() = "视频预览 · 空格暂停/继续 · Esc 关闭".into();
                    }
                }
                Err(error) => *state.status.borrow_mut() = format!("无法打开视频：{error}"),
            }
        } else {
            // Decode once to a bounded preview (at most 25 MiB); resize reuses those pixels.
            match Picture::load_preview(path, (2560, 2560), BACKGROUND, true) {
                Ok(picture) => {
                    let size = picture.source_size();
                    *state.status.borrow_mut() =
                        format!("{} × {} · 完整画面 · Esc 关闭", size.0, size.1);
                    *state.picture.borrow_mut() = Some(picture);
                }
                Err(error) => *state.status.borrow_mut() = format!("无法打开图片：{error}"),
            }
        }
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = InvalidateRect(Some(hwnd), None, false);
        let _ = SetForegroundWindow(hwnd);
        Ok(())
    }
}

fn footer_height(hwnd: HWND) -> i32 {
    unsafe { (38 * GetDpiForWindow(hwnd).max(96) as i32 + 48) / 96 }
}
fn content_rect(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rect);
    }
    rect.bottom = (rect.bottom - footer_height(hwnd)).max(1);
    rect
}
fn footer_rect(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rect);
    }
    rect.top = (rect.bottom - footer_height(hwnd)).max(0);
    rect
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(lp.0 as *const CREATESTRUCTW) };
        let state = unsafe { &*(create.lpCreateParams as *const Rc<State>) }.clone();
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(Box::new(state)) as isize);
        }
        return LRESULT(1);
    }
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Rc<State>;
    if pointer.is_null() {
        return unsafe { DefWindowProcW(hwnd, message, wp, lp) };
    }
    let state = unsafe { &*pointer }.clone();
    match message {
        WM_KEYDOWN if wp.0 == 0x1B => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_KEYDOWN if wp.0 == 0x20 => {
            if lp.0 & (1 << 30) == 0 {
                if let Some(video) = state.video.borrow().as_ref() {
                    *state.status.borrow_mut() = match video.toggle_paused() {
                        Ok(()) => video.status(),
                        Err(error) => format!("无法暂停/继续：{error}"),
                    };
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), Some(&footer_rect(hwnd)), false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_SHOWWINDOW => {
            // Owned windows are hidden (rather than minimized) when their gallery owner
            // minimizes. Keep that suspension separate from the user pause selection.
            if let Some(video) = state.video.borrow().as_ref() {
                let suspended = wp.0 == 0 || unsafe { IsIconic(hwnd).as_bool() };
                if let Err(error) = video.set_suspended(suspended) {
                    *state.status.borrow_mut() = format!("无法调整视频状态：{error}");
                }
            }
            unsafe { DefWindowProcW(hwnd, message, wp, lp) }
        }
        WM_SIZE => {
            if let Some(video) = state.video.borrow().as_ref() {
                let minimized = wp.0 == SIZE_MINIMIZED as usize;
                let result = video.set_suspended(minimized).and_then(|()| {
                    if minimized {
                        Ok(())
                    } else {
                        video.set_bounds(content_rect(hwnd))
                    }
                });
                if let Err(error) = result {
                    *state.status.borrow_mut() = format!("无法调整视频状态：{error}");
                }
            }
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == STATUS_TIMER => {
            if let Some(video) = state.video.borrow().as_ref() {
                let status = video.status();
                if *state.status.borrow() != status {
                    *state.status.borrow_mut() = status;
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), Some(&footer_rect(hwnd)), false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let info = unsafe { &mut *(lp.0 as *mut MINMAXINFO) };
            let dpi = unsafe { GetDpiForWindow(hwnd).max(96) } as i32;
            info.ptMinTrackSize.x = 360 * dpi / 96;
            info.ptMinTrackSize.y = 260 * dpi / 96;
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let rect = unsafe { &*(lp.0 as *const RECT) };
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if let Some(video) = state.video.borrow().as_ref() {
                if let Err(error) = video.set_bounds(content_rect(hwnd)) {
                    *state.status.borrow_mut() = format!("无法调整视频画面：{error}");
                }
            }
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let content = content_rect(hwnd);
                if let Some(picture) = state.picture.borrow().as_ref() {
                    picture.paint_crop(dc, CropRect::FULL, content);
                } else {
                    picture::fill(dc, content, BACKGROUND);
                    if state.video.borrow().is_none() {
                        let mut rect = content;
                        rect.left += 24;
                        rect.right -= 24;
                        draw_text(
                            hwnd,
                            dc,
                            &state.status.borrow(),
                            &mut rect,
                            COLORREF(0xF6F7F5),
                            DT_LEFT,
                        );
                    }
                }
                let mut footer = footer_rect(hwnd);
                picture::fill(dc, footer, CANVAS);
                footer.left += (16 * GetDpiForWindow(hwnd).max(96) as i32 + 48) / 96;
                footer.right -= 12;
                draw_text(hwnd, dc, &state.status.borrow(), &mut footer, TEXT, DT_LEFT);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), STATUS_TIMER);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            // Children may already be destroyed; VideoSurface tracks that and never destroys a recycled HWND.
            state.video.borrow_mut().take();
            state.picture.borrow_mut().take();
            unsafe {
                drop(Box::from_raw(pointer as *mut Rc<State>));
                DefWindowProcW(hwnd, message, wp, lp)
            }
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wp, lp) },
    }
}
