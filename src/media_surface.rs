use crate::{
    config::{CropRect, VideoDisplayMode},
    picture,
    video::{self, Video},
};
use std::{
    cell::{Cell, RefCell},
    marker::PhantomData,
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

const CLASS: PCWSTR = w!("LightShade.MediaSurface.1");
const BACKGROUND: COLORREF = COLORREF(0x272B24);
const LOAD_TIMER: usize = 1;
const LOAD_TIMEOUT_MS: u32 = 30_000;

// Both the window and its Rust handle retain this state. Parent destruction clears hwnd before
// a surviving handle can be dropped, so a recycled HWND can never be destroyed by that handle.
struct State {
    hwnd: Cell<HWND>,
    player: RefCell<Option<Video>>,
    ready: Cell<bool>,
    paused: Cell<bool>,
    suspended: Cell<bool>,
    looping: Cell<bool>,
    mode: Cell<VideoDisplayMode>,
    crop: Cell<Option<CropRect>>,
    target_size: Cell<Option<(u32, u32)>>,
    audio: String,
    error: RefCell<Option<String>>,
    _com: ComApartment,
}

struct ComApartment(PhantomData<Rc<()>>);
impl ComApartment {
    fn new() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
        Ok(Self(PhantomData))
    }
}
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

/// A UI-thread-owned native video child. Public construction always loops silently.
/// Drop it before replacing a card or leaving its hover region.
pub struct VideoSurface {
    state: Rc<State>,
}
impl VideoSurface {
    pub fn new(parent: HWND, path: &Path, bounds: RECT) -> Result<Self> {
        Self::create(parent, path, bounds, 0, true)
    }

    pub(crate) fn for_viewer(
        parent: HWND,
        path: &Path,
        bounds: RECT,
        volume: u8,
        mute: bool,
    ) -> Result<Self> {
        Self::create(parent, path, bounds, volume, mute)
    }

    fn create(parent: HWND, path: &Path, bounds: RECT, volume: u8, mute: bool) -> Result<Self> {
        let com = ComApartment::new()?;
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(Error::from_thread());
            }
            let state = Rc::new(State {
                hwnd: Cell::new(HWND::default()),
                player: RefCell::new(None),
                ready: Cell::new(false),
                paused: Cell::new(false),
                suspended: Cell::new(false),
                looping: Cell::new(true),
                mode: Cell::new(VideoDisplayMode::Fit),
                crop: Cell::new(None),
                target_size: Cell::new(None),
                audio: if mute || volume == 0 {
                    "静音".into()
                } else {
                    format!("音量 {}%", volume.min(100))
                },
                error: RefCell::new(None),
                _com: com,
            });
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE,
                CLASS,
                w!("视频预览"),
                WS_CHILD | WS_VISIBLE | WS_DISABLED,
                bounds.left,
                bounds.top,
                (bounds.right - bounds.left).max(1),
                (bounds.bottom - bounds.top).max(1),
                Some(parent),
                None,
                Some(instance.into()),
                Some((&state as *const Rc<State>).cast()),
            )?;
            let surface = Self { state };
            // Any setup error drops surface, which destroys the child and shuts its player down.
            let player = Video::new(hwnd, path, hwnd, true, mute)?;
            player.set_volume(volume)?;
            *surface.state.player.borrow_mut() = Some(player);
            if SetTimer(Some(hwnd), LOAD_TIMER, LOAD_TIMEOUT_MS, None) == 0 {
                return Err(Error::from_thread());
            }
            Ok(surface)
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.state.hwnd.get()
    }

    pub fn set_bounds(&self, bounds: RECT) -> Result<()> {
        let hwnd = self.hwnd();
        if hwnd.0.is_null() {
            return Ok(());
        }
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                bounds.left,
                bounds.top,
                (bounds.right - bounds.left).max(1),
                (bounds.bottom - bounds.top).max(1),
                SWP_NOACTIVATE | SWP_NOZORDER,
            )?;
        }
        Ok(())
    }

    pub(crate) fn configure(&self, volume: u8, mute: bool, looping: bool) -> Result<()> {
        self.state.looping.set(looping);
        if let Some(player) = self.state.player.borrow().as_ref() {
            player.set_volume(volume)?;
            player.configure(looping, mute)?;
        }
        Ok(())
    }

    /// Asynchronous decode errors allow the gallery to restore its cached thumbnail.
    pub fn failed(&self) -> bool {
        self.state.error.borrow().is_some()
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.state.ready.get() && self.state.error.borrow().is_none()
    }

    pub(crate) fn toggle_paused(&self) -> Result<()> {
        if !self.state.ready.get() || self.state.error.borrow().is_some() {
            return Ok(());
        }
        let paused = !self.state.paused.get();
        if let Some(player) = self.state.player.borrow().as_ref() {
            player.set_paused(paused || self.state.suspended.get())?;
        }
        self.state.paused.set(paused);
        Ok(())
    }

    // Window suspension is separate from the user pause selection. READY/ENDED also honor it.
    pub(crate) fn set_suspended(&self, suspended: bool) -> Result<()> {
        if self.state.suspended.get() == suspended {
            return Ok(());
        }
        if self.state.ready.get() {
            if let Some(player) = self.state.player.borrow().as_ref() {
                player.set_paused(suspended || self.state.paused.get())?;
            }
        }
        self.state.suspended.set(suspended);
        Ok(())
    }

    pub(crate) fn status(&self) -> String {
        if let Some(error) = self.state.error.borrow().as_ref() {
            return error.clone();
        }
        if !self.state.ready.get() {
            "正在加载视频…".into()
        } else if self.state.paused.get() {
            format!("已暂停 · {} · 空格继续 · Esc 关闭", self.state.audio)
        } else {
            format!("正在播放 · {} · 空格暂停 · Esc 关闭", self.state.audio)
        }
    }

    /// 返回已就绪视频的显示比例，供查看窗口计算客户区尺寸。
    pub(crate) fn aspect_ratio(&self) -> Option<f64> {
        if !self.state.ready.get() {
            return None;
        }
        self.state
            .player
            .borrow()
            .as_ref()
            .and_then(Video::display_aspect_ratio)
            .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
    }

    /// 更新裁切预览选区，保留原有显示比例。
    pub(crate) fn set_crop(&self, crop: Option<CropRect>) -> Result<()> {
        let crop = crop.and_then(CropRect::clamped);
        let mode = if crop.is_some() {
            VideoDisplayMode::Manual
        } else {
            VideoDisplayMode::Fit
        };
        self.set_layout(mode, crop, self.state.target_size.get())
    }

    /// 设置预览模式、裁切选区和目标屏幕尺寸，复用壁纸布局计算。
    pub(crate) fn set_layout(
        &self,
        mode: VideoDisplayMode,
        crop: Option<CropRect>,
        target_size: Option<(u32, u32)>,
    ) -> Result<()> {
        self.state.crop.set(crop.and_then(CropRect::clamped));
        self.state.mode.set(mode);
        self.state.target_size.set(target_size);
        if let Err(error) = self.state.layout() {
            self.state.fail(&error);
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn current_time(&self) -> Option<f64> {
        self.state
            .player
            .borrow()
            .as_ref()
            .filter(|_| self.state.ready.get())
            .map(Video::current_time)
    }

    pub(crate) fn duration(&self) -> Option<f64> {
        self.state
            .player
            .borrow()
            .as_ref()
            .filter(|_| self.state.ready.get())
            .map(Video::duration)
            .filter(|duration| duration.is_finite() && *duration > 0.0)
    }

    pub(crate) fn seek(&self, seconds: f64) -> Result<()> {
        if let Some(player) = self.state.player.borrow().as_ref() {
            player.seek(seconds)?;
        }
        Ok(())
    }

    pub(crate) fn set_paused(&self, paused: bool) -> Result<()> {
        if self.state.ready.get() {
            if let Some(player) = self.state.player.borrow().as_ref() {
                player.set_paused(paused || self.state.suspended.get())?;
            }
        }
        self.state.paused.set(paused);
        Ok(())
    }
}
impl Drop for VideoSurface {
    fn drop(&mut self) {
        self.state.ready.set(false);
        let hwnd = self.state.hwnd.replace(HWND::default());
        let player = self.state.player.borrow_mut().take();
        // Shutdown can pump messages; never retain a RefMut across it.
        drop(player);
        if !hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

impl State {
    fn fail(&self, error: impl std::fmt::Display) {
        *self.error.borrow_mut() = Some(format!("无法播放视频：{error}"));
        self.ready.set(false);
        unsafe {
            let _ = KillTimer(Some(self.hwnd.get()), LOAD_TIMER);
        }
        let player = self.player.borrow_mut().take();
        drop(player);
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd.get()), None, false);
        }
    }
    fn layout(&self) -> Result<()> {
        if self.ready.get() {
            if let Some(player) = self.player.borrow().as_ref() {
                if self.mode.get() == VideoDisplayMode::Manual {
                    if let Some(crop) = self.crop.get() {
                        player.update_layout_with_crop(self.hwnd.get(), crop, BACKGROUND)?;
                    } else {
                        player.update_layout_with(
                            self.hwnd.get(),
                            VideoDisplayMode::Fit,
                            BACKGROUND,
                        )?;
                    }
                } else {
                    player.update_layout_with_target(
                        self.hwnd.get(),
                        self.mode.get(),
                        BACKGROUND,
                        self.target_size.get(),
                    )?;
                }
            }
        }
        Ok(())
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(lp.0 as *const CREATESTRUCTW) };
        let state = unsafe { &*(create.lpCreateParams as *const Rc<State>) }.clone();
        state.hwnd.set(hwnd);
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(Box::new(state)) as isize);
        }
        return LRESULT(1);
    }
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Rc<State>;
    if pointer.is_null() {
        return unsafe { DefWindowProcW(hwnd, message, wp, lp) };
    }
    // Retain across nested messages, including WM_NCDESTROY.
    let state = unsafe { &*pointer }.clone();
    match message {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        video::VIDEO_READY | video::VIDEO_ERROR | video::VIDEO_ENDED => {
            let current = state.player.borrow().as_ref().map(Video::id);
            if current != Some(wp.0) {
                return LRESULT(0);
            }
            let result = if message == video::VIDEO_READY {
                unsafe {
                    let _ = KillTimer(Some(hwnd), LOAD_TIMER);
                }
                state.ready.set(true);
                state.layout().and_then(|()| {
                    state
                        .player
                        .borrow()
                        .as_ref()
                        .unwrap()
                        .set_paused(state.paused.get() || state.suspended.get())
                })
            } else if message == video::VIDEO_ENDED && !state.looping.get() {
                Ok(())
            } else if message == video::VIDEO_ENDED {
                let player = state.player.borrow();
                let player = player.as_ref().unwrap();
                player
                    .restart()
                    .and_then(|()| player.set_paused(state.paused.get() || state.suspended.get()))
            } else {
                Err(Error::new(
                    windows::core::HRESULT(lp.0 as i32),
                    "请检查文件或视频编码。",
                ))
            };
            if let Err(error) = result {
                state.fail(error);
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == LOAD_TIMER => {
            if !state.ready.get() && state.error.borrow().is_none() {
                state.fail("视频加载超时，请重新打开预览。");
            }
            LRESULT(0)
        }
        WM_SIZE => {
            if let Err(error) = state.layout() {
                state.fail(error);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                if !state.ready.get() {
                    let mut rect = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rect);
                    picture::fill(dc, rect, BACKGROUND);
                    let text = state
                        .error
                        .borrow()
                        .clone()
                        .unwrap_or_else(|| "正在加载视频…".into());
                    rect.left += 12;
                    rect.right -= 12;
                    draw_text(hwnd, dc, &text, &mut rect, COLORREF(0xF6F7F5), DT_CENTER);
                }
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), LOAD_TIMER);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            state.ready.set(false);
            state.hwnd.set(HWND::default());
            let player = state.player.borrow_mut().take();
            drop(player);
            unsafe {
                drop(Box::from_raw(pointer as *mut Rc<State>));
                DefWindowProcW(hwnd, message, wp, lp)
            }
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wp, lp) },
    }
}

// Shared by the viewer and hover surface. The temporary font is restored before deletion.
pub(crate) fn draw_text(
    hwnd: HWND,
    dc: HDC,
    text: &str,
    rect: &mut RECT,
    color: COLORREF,
    align: DRAW_TEXT_FORMAT,
) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let font = CreateFontW(
            -(9 * dpi + 36) / 72,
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
            w!("Segoe UI"),
        );
        let object = if font.0.is_null() {
            GetStockObject(DEFAULT_GUI_FONT)
        } else {
            HGDIOBJ(font.0)
        };
        let old = SelectObject(dc, object);
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, color);
        DrawTextW(
            dc,
            &mut wide,
            rect,
            align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(dc, old);
        if !font.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
    }
}
