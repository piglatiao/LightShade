use crate::{
    media_surface::{VideoSurface, draw_text},
    picture::{self, CropRect, Picture},
};
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
};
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
    ratio_applied: Cell<bool>,
    last_size: Cell<(i32, i32)>,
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
            ratio_applied: Cell::new(false),
            last_size: Cell::new((width, height)),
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

fn window_size(hwnd: HWND) -> (i32, i32) {
    let mut bounds = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut bounds);
    }
    (
        (bounds.right - bounds.left).max(1),
        (bounds.bottom - bounds.top).max(1),
    )
}

fn frame_size(hwnd: HWND) -> (i32, i32) {
    let mut outer = RECT::default();
    let mut client = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut outer);
        let _ = GetClientRect(hwnd, &mut client);
    }
    (
        (outer.right - outer.left - client.right + client.left).max(0),
        (outer.bottom - outer.top - client.bottom + client.top).max(0),
    )
}

fn resize_for_ratio(hwnd: HWND, bounds: &mut RECT, edge: usize, ratio: f64, old_size: (i32, i32)) {
    if !ratio.is_finite() || ratio <= 0.0 {
        return;
    }
    let requested_width = (bounds.right - bounds.left).max(1);
    let requested_height = (bounds.bottom - bounds.top).max(1);
    let (frame_width, frame_height) = frame_size(hwnd);
    let footer = footer_height(hwnd);
    let dpi = unsafe { GetDpiForWindow(hwnd).max(96) } as i32;
    let minimum_video_width = (320 * dpi / 96).max(1);
    let width_edge = matches!(edge, 1 | 2);
    let height_edge = matches!(edge, 3 | 6);
    let width_driven = if width_edge {
        true
    } else if height_edge {
        false
    } else {
        (requested_width - old_size.0).abs() >= (requested_height - old_size.1).abs()
    };
    let (old_left, old_top, old_right, old_bottom) =
        (bounds.left, bounds.top, bounds.right, bounds.bottom);
    let left_edge = matches!(edge, 1 | 4 | 7);
    let right_edge = matches!(edge, 2 | 5 | 8);
    let top_edge = matches!(edge, 3 | 4 | 5);
    let bottom_edge = matches!(edge, 6 | 7 | 8);
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let (available_width, available_height) =
        if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            let work = info.rcWork;
            let center_x = old_left + (old_right - old_left) / 2;
            let center_y = old_top + (old_bottom - old_top) / 2;
            let horizontal = if left_edge {
                old_right - work.left
            } else if right_edge {
                work.right - old_left
            } else {
                2 * (center_x - work.left).min(work.right - center_x)
            };
            let vertical = if top_edge {
                old_bottom - work.top
            } else if bottom_edge {
                work.bottom - old_top
            } else {
                2 * (center_y - work.top).min(work.bottom - center_y)
            };
            (
                (horizontal - frame_width).max(1),
                (vertical - frame_height - footer).max(1),
            )
        } else {
            (i32::MAX, i32::MAX)
        };
    let maximum_video_width = (available_width as f64)
        .min(available_height as f64 * ratio)
        .floor()
        .max(1.0);
    let minimum_video_width = (minimum_video_width as f64).min(maximum_video_width);
    let requested_video_width = if width_driven {
        (requested_width - frame_width) as f64
    } else {
        (requested_height - frame_height - footer).max(1) as f64 * ratio
    };
    let video_width = requested_video_width
        .clamp(minimum_video_width, maximum_video_width)
        .round() as i32;
    let video_height = (video_width as f64 / ratio).ceil() as i32;
    let width = video_width + frame_width;
    let height = video_height + footer + frame_height;
    if left_edge {
        bounds.left = old_right - width;
        bounds.right = old_right;
    } else if right_edge {
        bounds.left = old_left;
        bounds.right = old_left + width;
    } else {
        let center = old_left + (old_right - old_left) / 2;
        bounds.left = center - width / 2;
        bounds.right = bounds.left + width;
    }
    if top_edge {
        bounds.top = old_bottom - height;
        bounds.bottom = old_bottom;
    } else if bottom_edge {
        bounds.top = old_top;
        bounds.bottom = old_top + height;
    } else {
        let center = old_top + (old_bottom - old_top) / 2;
        bounds.top = center - height / 2;
        bounds.bottom = bounds.top + height;
    }
}

fn fit_initial_ratio(hwnd: HWND, ratio: f64) -> Option<(i32, i32)> {
    if !ratio.is_finite() || ratio <= 0.0 {
        return None;
    }
    let mut outer = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut outer) }.is_err() {
        return None;
    }
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return None;
    }
    let (frame_width, frame_height) = frame_size(hwnd);
    let footer = footer_height(hwnd);
    let work = info.rcWork;
    let margin = (24 * unsafe { GetDpiForWindow(hwnd) }.max(96) as i32 + 48) / 96;
    let available_width = (work.right - work.left - frame_width - margin).max(1);
    let available_height = (work.bottom - work.top - frame_height - footer - margin).max(1);
    let current_client_width = (outer.right - outer.left - frame_width).max(1);
    let video_width = (current_client_width as f64)
        .min(available_width as f64)
        .min(available_height as f64 * ratio)
        .floor()
        .max(1.0) as i32;
    let video_height = (video_width as f64 / ratio).round().max(1.0) as i32;
    let width = video_width + frame_width;
    let height = video_height + footer + frame_height;
    let left = work.left + (work.right - work.left - width) / 2;
    let top = work.top + (work.bottom - work.top - height) / 2;
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            left,
            top,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .ok()?;
    }
    Some((width, height))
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
            state.last_size.set(window_size(hwnd));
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
            let ratio = state
                .video
                .borrow()
                .as_ref()
                .and_then(VideoSurface::aspect_ratio);
            if !state.ratio_applied.get() {
                if let Some(ratio) = ratio {
                    if let Some(size) = fit_initial_ratio(hwnd, ratio) {
                        state.last_size.set(size);
                    }
                    state.ratio_applied.set(true);
                }
            }
            let status = state.video.borrow().as_ref().map(VideoSurface::status);
            if let Some(status) = status {
                if *state.status.borrow() != status {
                    *state.status.borrow_mut() = status;
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), Some(&footer_rect(hwnd)), false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_SIZING => {
            if let Some(ratio) = state
                .video
                .borrow()
                .as_ref()
                .and_then(VideoSurface::aspect_ratio)
            {
                let bounds = unsafe { &mut *(lp.0 as *mut RECT) };
                resize_for_ratio(hwnd, bounds, wp.0, ratio, state.last_size.get());
                state.last_size.set((
                    (bounds.right - bounds.left).max(1),
                    (bounds.bottom - bounds.top).max(1),
                ));
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, message, wp, lp) }
        }
        WM_GETMINMAXINFO => {
            let info = unsafe { &mut *(lp.0 as *mut MINMAXINFO) };
            let dpi = unsafe { GetDpiForWindow(hwnd).max(96) } as i32;
            let (frame_width, frame_height) = frame_size(hwnd);
            let mut minimum_video_width = 320 * dpi / 96;
            let mut minimum_video_height = state
                .video
                .borrow()
                .as_ref()
                .and_then(VideoSurface::aspect_ratio)
                .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
                .map_or(220 * dpi / 96, |ratio| {
                    (minimum_video_width as f64 / ratio).ceil() as i32
                });
            let ratio = state
                .video
                .borrow()
                .as_ref()
                .and_then(VideoSurface::aspect_ratio)
                .filter(|ratio| ratio.is_finite() && *ratio > 0.0);
            if let Some(ratio) = ratio {
                let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                let mut monitor_info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if unsafe { GetMonitorInfoW(monitor, &mut monitor_info) }.as_bool() {
                    let work = monitor_info.rcWork;
                    let available_width = (work.right - work.left - frame_width).max(1);
                    let available_height =
                        (work.bottom - work.top - frame_height - footer_height(hwnd)).max(1);
                    minimum_video_width = minimum_video_width
                        .min(available_width)
                        .min((available_height as f64 * ratio).floor().max(1.0) as i32);
                    minimum_video_height = (minimum_video_width as f64 / ratio).ceil() as i32;
                }
            }
            info.ptMinTrackSize.x = minimum_video_width + frame_width;
            info.ptMinTrackSize.y = minimum_video_height + footer_height(hwnd) + frame_height;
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
            if let Some(ratio) = state
                .video
                .borrow()
                .as_ref()
                .and_then(VideoSurface::aspect_ratio)
            {
                let mut bounds = RECT::default();
                if unsafe { GetWindowRect(hwnd, &mut bounds) }.is_ok() {
                    resize_for_ratio(hwnd, &mut bounds, 0, ratio, state.last_size.get());
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            bounds.left,
                            bounds.top,
                            bounds.right - bounds.left,
                            bounds.bottom - bounds.top,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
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
