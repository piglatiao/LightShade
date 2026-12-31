use crate::{
    crop_geometry::{CropRect, from_points, normalized_aspect},
    picture::{self, Picture},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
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
            Input::KeyboardAndMouse::{
                EnableWindow, GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_DOWN, VK_LEFT,
                VK_RIGHT, VK_SHIFT, VK_SPACE, VK_UP,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Error, PCWSTR, Result, w},
};
const CLASS: PCWSTR = w!("LightShade.CropPreview.2B2703D7");
const OVERLAY_CLASS: PCWSTR = w!("LightShade.CropOverlay.2B2703D7");
const VIDEO_SYNC_TIMER: usize = 4;
const TOGGLE_PREVIEW: u32 = 305;
const TARGET_COMBO: u32 = 306;
const ZOOM_FACTOR: f32 = 0.85;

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
    /// 用户确认后收集的逐显示器裁切草稿。
    pub monitor_crops: HashMap<String, CropRect>,
}
pub struct CropWindow {
    hwnd: HWND,
    state: Box<State>,
}
struct State {
    controller: HWND,
    path: PathBuf,
    picture: Picture,
    source_id: String,
    target: Target,
    targets: Vec<Target>,
    monitor_crops: HashMap<String, CropRect>,
    crop: CropRect,
    drag: Option<Drag>,
    source_video: Option<crate::media_surface::VideoSurface>,
    result_video: Option<crate::media_surface::VideoSurface>,
    overlay: HWND,
    video_paused: bool,
    seeking: bool,
    video_started_at: Option<Instant>,
    preview_error: Option<String>,
    video_aspect: Option<f64>,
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
        crop_ratio(self.target.size, self.source_aspect())
    }
    fn fit_ratio(&self, crop: CropRect) -> CropRect {
        if crate::is_video(&self.path) {
            fit_crop_aspect(crop, self.ratio())
        } else {
            crop.fit_aspect(self.ratio())
        }
    }
    fn reset(&mut self) {
        self.crop = if self.lock_ratio {
            self.fit_ratio(CropRect::FULL)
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
        let footer = rect.bottom - self.scale(if crate::is_video(&self.path) { 104 } else { 64 });
        let available = (rect.right - 3 * pad).max(3);
        let left_width = available * 2 / 3;
        let image_bounds = RECT {
            left: pad,
            top: self.scale(106),
            right: pad + left_width,
            bottom: footer - self.scale(24),
        };
        let image = if crate::is_video(&self.path) {
            fitted_aspect(image_bounds, self.source_aspect())
        } else {
            fitted(image_bounds, self.picture.source_size())
        };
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

    /// 优先使用播放器读取的显示比例，未就绪时回退到首帧尺寸。
    fn source_aspect(&self) -> f64 {
        self.source_video
            .as_ref()
            .and_then(crate::media_surface::VideoSurface::aspect_ratio)
            .filter(|aspect| aspect.is_finite() && *aspect > 0.0)
            .unwrap_or_else(|| {
                let size = self.picture.source_size();
                size.0.max(1) as f64 / size.1.max(1) as f64
            })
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
            if !self.overlay.0.is_null() {
                let _ = InvalidateRect(Some(self.overlay), None, false);
            }
        }
        self.update_video_surfaces(hwnd);
    }

    /// 围绕光标位置缩放选区，并限制在视频原画面内。
    fn zoom_crop(&mut self, hwnd: HWND, anchor: (f32, f32), factor: f32) {
        let Some(crop) = self.crop.clamped() else {
            return;
        };
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let source = self.picture.source_size();
        let max_scale = (1.0 / crop.width).min(1.0 / crop.height);
        let min_scale = (1.0 / source.0.max(1) as f32 / crop.width)
            .max(1.0 / source.1.max(1) as f32 / crop.height)
            .min(max_scale);
        let scale = factor.clamp(min_scale, max_scale);
        let width = crop.width * scale;
        let height = crop.height * scale;
        let anchor = (anchor.0.clamp(0.0, 1.0), anchor.1.clamp(0.0, 1.0));
        let horizontal = ((anchor.0 - crop.x) / crop.width).clamp(0.0, 1.0);
        let vertical = ((anchor.1 - crop.y) / crop.height).clamp(0.0, 1.0);
        self.crop = CropRect {
            x: (anchor.0 - horizontal * width).clamp(0.0, 1.0 - width),
            y: (anchor.1 - vertical * height).clamp(0.0, 1.0 - height),
            width,
            height,
        };
        self.update_video_surfaces(hwnd);
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    fn update_video_surfaces(&self, hwnd: HWND) {
        let layout = self.layout(hwnd);
        if let Some(surface) = &self.source_video {
            let _ = surface.set_bounds(layout.image);
        }
        if let Some(surface) = &self.result_video {
            let _ = surface.set_bounds(layout.desktop);
            let _ = surface.set_crop(Some(self.crop));
        }
        if !self.overlay.0.is_null() {
            let _ = unsafe { InvalidateRect(Some(self.overlay), None, false) };
        }
    }

    fn seek_preview(&self, fraction: f64) {
        let Some(source) = &self.source_video else {
            return;
        };
        let Some(duration) = source.duration() else {
            return;
        };
        let position = fraction.clamp(0.0, 1.0) * duration;
        let _ = source.seek(position);
        if let Some(result) = &self.result_video {
            let _ = result.seek(position);
        }
    }

    fn sync_preview(&self) {
        let (Some(source), Some(result)) = (&self.source_video, &self.result_video) else {
            return;
        };
        let (Some(source_time), Some(result_time)) = (source.current_time(), result.current_time())
        else {
            return;
        };
        if (source_time - result_time).abs() > 0.2 {
            let _ = result.seek(source_time);
        }
    }

    fn update_preview_state(&mut self, hwnd: HWND) {
        let source_ready = self
            .source_video
            .as_ref()
            .is_some_and(crate::media_surface::VideoSurface::is_ready);
        let result_ready = self
            .result_video
            .as_ref()
            .is_some_and(crate::media_surface::VideoSurface::is_ready);
        let preview_ready = source_ready && result_ready;
        let source_aspect = self
            .source_video
            .as_ref()
            .and_then(crate::media_surface::VideoSurface::aspect_ratio);
        let aspect_changed = source_aspect.is_some_and(|aspect| self.video_aspect != Some(aspect));
        if aspect_changed {
            self.video_aspect = source_aspect;
            for target in &self.targets {
                let ratio = crop_ratio(target.size, source_aspect.unwrap_or(1.0));
                let default = if self.lock_ratio {
                    fit_crop_aspect(CropRect::FULL, ratio)
                } else {
                    CropRect::FULL
                };
                let crop = self
                    .monitor_crops
                    .get(&target.id)
                    .copied()
                    .unwrap_or(default);
                self.monitor_crops.insert(
                    target.id.clone(),
                    if self.lock_ratio {
                        fit_crop_aspect(crop, ratio)
                    } else {
                        crop
                    },
                );
            }
            self.crop = self
                .monitor_crops
                .get(&self.target.id)
                .copied()
                .unwrap_or(self.crop);
            self.update_video_surfaces(hwnd);
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
        let failed = self.preview_error.is_some()
            || self
                .source_video
                .as_ref()
                .is_some_and(crate::media_surface::VideoSurface::failed)
            || self
                .result_video
                .as_ref()
                .is_some_and(crate::media_surface::VideoSurface::failed);
        if failed && self.preview_error.is_none() {
            self.preview_error = Some("视频预览失败，请检查文件后重新打开裁剪。".into());
        } else if !preview_ready
            && !failed
            && self
                .video_started_at
                .is_some_and(|started| started.elapsed() >= Duration::from_secs(30))
        {
            self.preview_error = Some("视频加载超时，请检查本地文件和视频编码。".into());
            self.source_video = None;
            self.result_video = None;
        }
        let failed = failed || self.preview_error.is_some();
        let ready = source_ready && result_ready && !failed;
        unsafe {
            if failed {
                let _ = KillTimer(Some(hwnd), VIDEO_SYNC_TIMER);
            }
            if let Ok(save) = GetDlgItem(Some(hwnd), 303) {
                let _ = EnableWindow(save, ready);
            }
            if let Ok(toggle) = GetDlgItem(Some(hwnd), TOGGLE_PREVIEW as i32) {
                let _ = EnableWindow(toggle, !failed);
            }
            if let Ok(target) = GetDlgItem(Some(hwnd), TARGET_COMBO as i32) {
                let _ = EnableWindow(target, source_ready && !failed);
            }
        }
        if failed && !self.video_paused {
            self.video_paused = true;
            if let Some(surface) = &self.source_video {
                let _ = surface.set_paused(true);
            }
            if let Some(surface) = &self.result_video {
                let _ = surface.set_paused(true);
            }
            if let Ok(button) = unsafe { GetDlgItem(Some(hwnd), TOGGLE_PREVIEW as i32) } {
                let _ = unsafe { SetWindowTextW(button, w!("预览不可用")) };
            }
        }
    }

    fn toggle_preview(&mut self, hwnd: HWND) {
        if self.preview_error.is_some()
            || self
                .source_video
                .as_ref()
                .is_some_and(crate::media_surface::VideoSurface::failed)
            || self
                .result_video
                .as_ref()
                .is_some_and(crate::media_surface::VideoSurface::failed)
        {
            return;
        }
        self.video_paused = !self.video_paused;
        if let Some(surface) = &self.source_video {
            let _ = surface.set_paused(self.video_paused);
        }
        if let Some(surface) = &self.result_video {
            let _ = surface.set_paused(self.video_paused);
        }
        if let Ok(button) = unsafe { GetDlgItem(Some(hwnd), TOGGLE_PREVIEW as i32) } {
            let _ = unsafe {
                SetWindowTextW(
                    button,
                    if self.video_paused {
                        w!("继续预览")
                    } else {
                        w!("暂停预览")
                    },
                )
            };
        }
    }

    /// 切换预览显示器并保留每台显示器各自的选区草稿。
    fn select_target(&mut self, hwnd: HWND, index: usize) {
        let Some(target) = self.targets.get(index).cloned() else {
            return;
        };
        if self.target.id == target.id {
            return;
        }
        self.monitor_crops.insert(self.target.id.clone(), self.crop);
        self.target = target;
        let default = || {
            if self.lock_ratio {
                self.fit_ratio(CropRect::FULL)
            } else {
                CropRect::FULL
            }
        };
        self.crop = self
            .monitor_crops
            .get(&self.target.id)
            .copied()
            .unwrap_or_else(default);
        if self.lock_ratio {
            self.crop = self.fit_ratio(self.crop);
        }
        self.monitor_crops.insert(self.target.id.clone(), self.crop);
        self.update_video_surfaces(hwnd);
        sync_target_combo(hwnd, &self.targets, &self.target.id);
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
            if !self.overlay.0.is_null() {
                let _ = InvalidateRect(Some(self.overlay), None, false);
            }
        }
    }

    fn recreate_fonts(&mut self, hwnd: HWND) {
        let old = [self.font, self.heading];
        self.font = font(self.scale(14), 400);
        self.heading = font(self.scale(20), 600);
        unsafe {
            for id in [
                301,
                302,
                303,
                304,
                TOGGLE_PREVIEW as i32,
                TARGET_COMBO as i32,
            ] {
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
        let video = crate::is_video(&self.path);
        let y = self.layout(hwnd).footer + self.scale(if video { 58 } else { 14 });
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
        if let Ok(control) = unsafe { GetDlgItem(Some(hwnd), TOGGLE_PREVIEW as i32) } {
            if video {
                let _ = unsafe {
                    SetWindowPos(
                        control,
                        None,
                        self.scale(324),
                        y,
                        button_width,
                        self.scale(36),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                };
            }
            let _ = unsafe { ShowWindow(control, if video { SW_SHOW } else { SW_HIDE }) };
        }
        if let Ok(control) = unsafe { GetDlgItem(Some(hwnd), TARGET_COMBO as i32) } {
            let show = video && self.target.all_screens;
            let combo_width = self.scale(222);
            let combo_x = (rect.right - self.scale(246))
                .max(self.scale(500))
                .min((rect.right - self.scale(24) - combo_width).max(0));
            let _ = unsafe {
                SetWindowPos(
                    control,
                    None,
                    combo_x,
                    self.scale(45),
                    combo_width,
                    self.scale(180),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
            let _ = unsafe { ShowWindow(control, if show { SW_SHOW } else { SW_HIDE }) };
        }
    }
    fn refresh_target(&mut self, hwnd: HWND) {
        let Ok(monitors) = crate::monitors::enumerate() else {
            return;
        };
        if self.target.all_screens {
            self.targets = monitors
                .iter()
                .map(|monitor| Target {
                    id: monitor.id.clone(),
                    size: monitor.size(),
                    name: monitor.name.clone(),
                    all_screens: true,
                })
                .collect();
        } else {
            self.targets = monitors
                .iter()
                .filter(|monitor| monitor.id == self.target.id)
                .map(|monitor| Target {
                    id: monitor.id.clone(),
                    size: monitor.size(),
                    name: monitor.name.clone(),
                    all_screens: false,
                })
                .collect();
        }
        if let Some(source_aspect) = self.video_aspect {
            for target in &self.targets {
                let ratio = crop_ratio(target.size, source_aspect);
                let default = if self.lock_ratio {
                    fit_crop_aspect(CropRect::FULL, ratio)
                } else {
                    CropRect::FULL
                };
                self.monitor_crops
                    .entry(target.id.clone())
                    .or_insert(default);
            }
        }
        let target = monitors
            .iter()
            .find(|monitor| monitor.id == self.target.id)
            .or_else(|| {
                self.target
                    .all_screens
                    .then(|| crate::monitors::target(&monitors, None))
                    .flatten()
            });
        if let Some(monitor) = target {
            let changed = monitor.id != self.target.id;
            if changed {
                self.monitor_crops.insert(self.target.id.clone(), self.crop);
            }
            self.target.id = monitor.id.clone();
            self.target.size = monitor.size();
            self.target.name = monitor.name.clone();
            if changed {
                self.crop = self
                    .monitor_crops
                    .get(&monitor.id)
                    .copied()
                    .unwrap_or_else(|| {
                        if self.lock_ratio {
                            self.fit_ratio(CropRect::FULL)
                        } else {
                            CropRect::FULL
                        }
                    });
            }
            if self.lock_ratio {
                self.crop = self.fit_ratio(self.crop);
            }
            self.drag = None;
            self.update_video_surfaces(hwnd);
            sync_target_combo(hwnd, &self.targets, &self.target.id);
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
    /// 创建图片或视频裁切窗口，并接收目标屏幕及已有的逐屏选区。
    pub fn open(
        owner: HWND,
        controller: HWND,
        path: &Path,
        initial: Option<CropRect>,
        lock_ratio: bool,
        background: COLORREF,
        target: Target,
        targets: Vec<Target>,
        monitor_crops: HashMap<String, CropRect>,
    ) -> Result<Self> {
        let source_id = picture::source_identity(path)?;
        let picture = if crate::is_video(path) {
            crate::thumbnail::video_frame(path)?
        } else {
            Picture::load(
                path,
                (1600, 1200),
                windows::Win32::UI::Shell::DWPOS_FIT,
                background,
            )?
        };
        if source_id != picture::source_identity(path)? {
            return Err(Error::new(
                windows::Win32::Foundation::E_FAIL,
                "源文件已更改，请重新打开裁剪。",
            ));
        }
        let mut crop = initial
            .and_then(CropRect::clamped)
            .unwrap_or(CropRect::FULL);
        let targets = if targets.is_empty() {
            vec![target.clone()]
        } else {
            targets
        };
        let mut monitor_crops = monitor_crops;
        monitor_crops.entry(target.id.clone()).or_insert(crop);
        if lock_ratio && !crate::is_video(path) {
            crop = crop.fit_aspect(normalized_aspect(picture.source_size(), target.size));
        }
        let mut state = Box::new(State {
            controller,
            path: path.to_path_buf(),
            picture,
            source_id,
            target,
            targets,
            monitor_crops,
            crop,
            drag: None,
            source_video: None,
            result_video: None,
            overlay: HWND::default(),
            video_paused: false,
            seeking: false,
            video_started_at: crate::is_video(path).then(Instant::now),
            preview_error: None,
            video_aspect: None,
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
                if crate::is_video(path) {
                    w!("LightShade · 裁剪视频")
                } else {
                    w!("LightShade · 裁剪图片")
                },
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN | WS_TABSTOP,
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
                (303, w!("保存裁剪")),
                (TOGGLE_PREVIEW as i32, w!("暂停预览")),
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
            let target_style = WINDOW_STYLE(CBS_DROPDOWNLIST as u32) | WS_TABSTOP | WS_VSCROLL;
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("COMBOBOX"),
                w!(""),
                WS_CHILD | target_style,
                0,
                0,
                1,
                1,
                Some(hwnd),
                Some(HMENU(TARGET_COMBO as *mut _)),
                Some(instance),
                None,
            )?;
            let state = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State);
            sync_target_combo(hwnd, &state.targets, &state.target.id);
            if crate::is_video(path) {
                let layout = state.layout(hwnd);
                state.source_video = Some(crate::media_surface::VideoSurface::for_viewer(
                    hwnd,
                    path,
                    layout.image,
                    0,
                    true,
                )?);
                let result = crate::media_surface::VideoSurface::for_viewer(
                    hwnd,
                    path,
                    layout.desktop,
                    0,
                    true,
                )?;
                result.set_crop(Some(state.crop))?;
                state.result_video = Some(result);
                if let Some(surface) = &state.source_video {
                    let _ = surface.set_suspended(true);
                }
                if let Some(surface) = &state.result_video {
                    let _ = surface.set_suspended(true);
                }
                let overlay_class = WNDCLASSW {
                    lpfnWndProc: Some(overlay_proc),
                    hInstance: instance,
                    lpszClassName: OVERLAY_CLASS,
                    ..Default::default()
                };
                if RegisterClassW(&overlay_class) == 0
                    && GetLastError() != ERROR_CLASS_ALREADY_EXISTS
                {
                    return Err(Error::from_thread());
                }
                let mut bounds = RECT::default();
                GetClientRect(hwnd, &mut bounds)?;
                state.overlay = CreateWindowExW(
                    WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
                    OVERLAY_CLASS,
                    w!("裁切选区"),
                    WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS,
                    0,
                    0,
                    bounds.right,
                    bounds.bottom,
                    Some(hwnd),
                    None,
                    Some(instance),
                    Some(hwnd.0 as *const _),
                )?;
                SetWindowPos(
                    state.overlay,
                    Some(HWND_TOP),
                    0,
                    0,
                    bounds.right,
                    bounds.bottom,
                    SWP_NOACTIVATE,
                )?;
                if SetTimer(Some(hwnd), VIDEO_SYNC_TIMER, 100, None) == 0 {
                    return Err(Error::from_thread());
                }
                if let Ok(save) = GetDlgItem(Some(hwnd), 303) {
                    let _ = EnableWindow(save, false);
                }
            }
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
            let _ = SetFocus(Some(hwnd));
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
                let state = &*state_ptr;
                let suspended =
                    wparam.0 == SIZE_MINIMIZED as usize || !IsWindowVisible(hwnd).as_bool();
                for surface in [state.source_video.as_ref(), state.result_video.as_ref()]
                    .into_iter()
                    .flatten()
                {
                    let _ = surface.set_suspended(suspended);
                }
                state.position_controls(hwnd);
                state.update_video_surfaces(hwnd);
                if !state.overlay.0.is_null() {
                    let mut rect = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rect);
                    let _ = SetWindowPos(
                        state.overlay,
                        Some(HWND_TOP),
                        0,
                        0,
                        rect.right,
                        rect.bottom,
                        SWP_NOACTIVATE,
                    );
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_SHOWWINDOW => {
            let suspended = wparam.0 == 0 || unsafe { IsIconic(hwnd).as_bool() };
            unsafe {
                let state = &*state_ptr;
                for surface in [state.source_video.as_ref(), state.result_video.as_ref()]
                    .into_iter()
                    .flatten()
                {
                    let _ = surface.set_suspended(suspended);
                }
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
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
            state.update_video_surfaces(hwnd);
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
            let _ = SetFocus(Some(hwnd));
            let point = client_point(lparam);
            let layout = state.layout(hwnd);
            if crate::is_video(&state.path)
                && point.y >= layout.footer + state.scale(22)
                && point.y <= layout.footer + state.scale(42)
            {
                let mut bounds = RECT::default();
                let _ = GetClientRect(hwnd, &mut bounds);
                let left = state.scale(24);
                let right = bounds.right - state.scale(24);
                state.seek_preview((point.x - left) as f64 / (right - left).max(1) as f64);
                state.seeking = true;
                let _ = SetCapture(hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
                return LRESULT(0);
            }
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
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_SPACE.0
                && lparam.0 & (1 << 30) == 0
                && unsafe { (&*state_ptr).source_video.is_some() }
            {
                unsafe { (&mut *state_ptr).toggle_preview(hwnd) };
                let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
                return LRESULT(0);
            }
            let step = if unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0 {
                0.05
            } else {
                0.01
            };
            let (dx, dy) = match wparam.0 as u16 {
                key if key == VK_LEFT.0 => (-step, 0.0),
                key if key == VK_RIGHT.0 => (step, 0.0),
                key if key == VK_UP.0 => (0.0, -step),
                key if key == VK_DOWN.0 => (0.0, step),
                _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
            };
            unsafe {
                let state = &mut *state_ptr;
                state.crop = state.crop.moved(dx, dy);
                let _ = InvalidateRect(Some(hwnd), None, false);
                state.update_video_surfaces(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            unsafe {
                let state = &mut *state_ptr;
                if state.seeking && wparam.0 & 1 != 0 {
                    let point = client_point(lparam);
                    let mut bounds = RECT::default();
                    let _ = GetClientRect(hwnd, &mut bounds);
                    let left = state.scale(24);
                    let right = bounds.right - state.scale(24);
                    state.seek_preview((point.x - left) as f64 / (right - left).max(1) as f64);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                } else {
                    state.move_pointer(hwnd, client_point(lparam));
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => unsafe {
            let state = &mut *state_ptr;
            if state.seeking {
                let point = client_point(lparam);
                let mut bounds = RECT::default();
                let _ = GetClientRect(hwnd, &mut bounds);
                let left = state.scale(24);
                let right = bounds.right - state.scale(24);
                state.seek_preview((point.x - left) as f64 / (right - left).max(1) as f64);
                state.seeking = false;
            } else {
                state.move_pointer(hwnd, client_point(lparam));
                state.drag = None;
            }
            let _ = ReleaseCapture();
            LRESULT(0)
        },
        WM_MOUSEWHEEL => unsafe {
            let state = &mut *state_ptr;
            let raw = lparam.0 as i32;
            let mut point = POINT {
                x: (raw as u16 as i16) as i32,
                y: ((raw >> 16) as u16 as i16) as i32,
            };
            let _ = ScreenToClient(hwnd, &mut point);
            if let Some(anchor) = state.point(hwnd, point, false) {
                let delta = ((wparam.0 >> 16) as u16 as i16) as f32 / 120.0;
                if delta != 0.0 {
                    state.zoom_crop(hwnd, anchor, ZOOM_FACTOR.powf(delta));
                }
            }
            LRESULT(0)
        },
        WM_CAPTURECHANGED => {
            unsafe {
                let state = &mut *state_ptr;
                state.drag = None;
                state.seeking = false;
            }
            LRESULT(0)
        }
        WM_SETCURSOR if lparam.0 as u16 as u32 == HTCLIENT => unsafe {
            let mut point = POINT::default();
            let _ = GetCursorPos(&mut point);
            let _ = ScreenToClient(hwnd, &mut point);
            let state = &*state_ptr;
            let cursor = if state.hit_corner(hwnd, point).is_some() {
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
            let control_id = wparam.0 & 0xffff;
            let notification = wparam.0 >> 16;
            if control_id == TARGET_COMBO as usize && notification == CBN_SELCHANGE as usize {
                let index = unsafe {
                    GetDlgItem(Some(hwnd), TARGET_COMBO as i32)
                        .map(|control| SendMessageW(control, CB_GETCURSEL, None, None).0)
                        .unwrap_or(-1)
                };
                if let Ok(index) = usize::try_from(index) {
                    unsafe { (&mut *state_ptr).select_target(hwnd, index) };
                }
                return LRESULT(0);
            }
            if notification != BN_CLICKED as usize {
                return LRESULT(0);
            }
            let state = unsafe { &mut *state_ptr };
            match match control_id {
                1 => 303,
                2 => 304,
                id => id,
            } {
                301 => state.reset(),
                302 => {
                    state.lock_ratio = !state.lock_ratio;
                    if state.lock_ratio {
                        state.crop = state.fit_ratio(state.crop);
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
                id if id == TOGGLE_PREVIEW as usize => state.toggle_preview(hwnd),
                303 => {
                    let mut monitor_crops = state.monitor_crops.clone();
                    monitor_crops.insert(state.target.id.clone(), state.crop);
                    state.result = Some(Selection {
                        path: state.path.clone(),
                        crop: state.crop,
                        lock_ratio: state.lock_ratio,
                        source_id: state.source_id.clone(),
                        target: state.target.clone(),
                        monitor_crops,
                    });
                    notify(state.controller, hwnd, 1);
                }
                304 => notify(state.controller, hwnd, 0),
                _ => {}
            }
            unsafe {
                state.update_video_surfaces(hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == VIDEO_SYNC_TIMER => {
            let state = unsafe { &mut *state_ptr };
            state.update_preview_state(hwnd);
            state.sync_preview();
            let mut rect = RECT::default();
            let _ = unsafe { GetClientRect(hwnd, &mut rect) };
            rect.top = state.layout(hwnd).footer;
            let _ = unsafe { InvalidateRect(Some(hwnd), Some(&rect), false) };
            LRESULT(0)
        }
        WM_CLOSE => {
            notify(unsafe { (*state_ptr).controller }, hwnd, 0);
            LRESULT(0)
        }
        WM_NCDESTROY => unsafe {
            let _ = KillTimer(Some(hwnd), VIDEO_SYNC_TIMER);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, message, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

unsafe extern "system" fn overlay_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        return LRESULT(1);
    }
    let parent = HWND(unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut _);
    let state_ptr = unsafe { GetWindowLongPtrW(parent, GWLP_USERDATA) as *const State };
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    }
    match message {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => unsafe {
            let state = &*state_ptr;
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            if !dc.is_invalid() {
                let layout = state.layout(parent);
                let selected = state.selection_rect(parent);
                let shade = CreateHatchBrush(HS_DIAGCROSS, COLORREF(0x003C403C));
                if !shade.is_invalid() {
                    let background_mode = SetBkMode(dc, OPAQUE);
                    let background_color = SetBkColor(dc, COLORREF(0x00181614));
                    let regions = [
                        RECT {
                            left: layout.image.left,
                            top: layout.image.top,
                            right: layout.image.right,
                            bottom: selected.top,
                        },
                        RECT {
                            left: layout.image.left,
                            top: selected.bottom,
                            right: layout.image.right,
                            bottom: layout.image.bottom,
                        },
                        RECT {
                            left: layout.image.left,
                            top: selected.top,
                            right: selected.left,
                            bottom: selected.bottom,
                        },
                        RECT {
                            left: selected.right,
                            top: selected.top,
                            right: layout.image.right,
                            bottom: selected.bottom,
                        },
                    ];
                    for region in regions {
                        if region.right > region.left && region.bottom > region.top {
                            let _ = FillRect(dc, &region, shade);
                        }
                    }
                    let _ = SetBkColor(dc, background_color);
                    let _ = SetBkMode(dc, BACKGROUND_MODE(background_mode as u32));
                    let _ = DeleteObject(shade.into());
                }
                let dark = CreateSolidBrush(COLORREF(0x003a_3028));
                let light = CreateSolidBrush(COLORREF(0x00ff_ffff));
                if !dark.is_invalid() && !light.is_invalid() {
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
                        let handle = RECT {
                            left: x - half,
                            top: y - half,
                            right: x + half,
                            bottom: y + half,
                        };
                        FillRect(dc, &handle, light);
                        FrameRect(dc, &handle, dark);
                    }
                }
                if !dark.is_invalid() {
                    let _ = DeleteObject(dark.into());
                }
                if !light.is_invalid() {
                    let _ = DeleteObject(light.into());
                }
            }
            let _ = EndPaint(hwnd, &paint);
            LRESULT(0)
        },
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

/// 在可用区域内按视频显示比例居中排布源画面。
fn fitted_aspect(bounds: RECT, aspect: f64) -> RECT {
    let width = (bounds.right - bounds.left).max(1);
    let height = (bounds.bottom - bounds.top).max(1);
    let aspect = if aspect.is_finite() && aspect > 0.0 {
        aspect
    } else {
        1.0
    };
    let (fitted_width, fitted_height) = if width as f64 / height as f64 > aspect {
        ((height as f64 * aspect).round() as i32, height)
    } else {
        (width, (width as f64 / aspect).round() as i32)
    };
    let fitted_width = fitted_width.clamp(1, width);
    let fitted_height = fitted_height.clamp(1, height);
    let left = bounds.left + (width - fitted_width) / 2;
    let top = bounds.top + (height - fitted_height) / 2;
    RECT {
        left,
        top,
        right: left + fitted_width,
        bottom: top + fitted_height,
    }
}

/// 调整到目标比例时尽量保留原选区，并将其中心限制在视频画面内。
fn fit_crop_aspect(crop: CropRect, aspect: f32) -> CropRect {
    let Some(crop) = crop.clamped() else {
        return CropRect::FULL;
    };
    if !aspect.is_finite() || aspect <= f32::EPSILON {
        return crop;
    }
    let (base_width, base_height) = if aspect >= 1.0 {
        (1.0, 1.0 / aspect)
    } else {
        (aspect, 1.0)
    };
    let scale = (crop.width / base_width)
        .max(crop.height / base_height)
        .clamp(0.0, 1.0);
    let width = base_width * scale;
    let height = base_height * scale;
    let center_x = crop.x + crop.width * 0.5;
    let center_y = crop.y + crop.height * 0.5;
    let x = (center_x - width * 0.5).clamp(0.0, 1.0 - width);
    let y = (center_y - height * 0.5).clamp(0.0, 1.0 - height);
    CropRect {
        x,
        y,
        width,
        height,
    }
}

fn crop_ratio(target: (u32, u32), source_aspect: f64) -> f32 {
    (target.0.max(1) as f64
        / target.1.max(1) as f64
        / if source_aspect.is_finite() && source_aspect > 0.0 {
            source_aspect
        } else {
            1.0
        }) as f32
}

/// 刷新预览显示器列表并选中当前目标。
fn sync_target_combo(hwnd: HWND, targets: &[Target], selected: &str) {
    let Ok(control) = (unsafe { GetDlgItem(Some(hwnd), TARGET_COMBO as i32) }) else {
        return;
    };
    unsafe {
        let _ = SendMessageW(control, CB_RESETCONTENT, None, None);
        for target in targets {
            let label = format!("{} · {} × {}", target.name, target.size.0, target.size.1);
            let mut wide: Vec<u16> = label.encode_utf16().chain([0]).collect();
            let _ = SendMessageW(
                control,
                CB_ADDSTRING,
                None,
                Some(LPARAM(wide.as_mut_ptr() as isize)),
            );
        }
        let index = targets
            .iter()
            .position(|target| target.id == selected)
            .unwrap_or(0);
        let _ = SendMessageW(control, CB_SETCURSEL, Some(WPARAM(index)), None);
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
        if crate::is_video(&state.path) {
            "裁剪视频"
        } else {
            "裁剪图片"
        },
        row(16, 30),
        COLORREF(0x002c_2925),
    );
    let mut target_label = row(50, 24);
    if crate::is_video(&state.path) && state.target.all_screens {
        target_label.right -= state.scale(260);
    }
    text_at(
        dc,
        state.font,
        &format!(
            "{} · {} × {} · {}",
            state.target.name,
            state.target.size.0,
            state.target.size.1,
            if state.target.all_screens {
                "全部屏幕 · 可切换预览"
            } else {
                "单屏预览"
            }
        ),
        target_label,
        COLORREF(0x006e_6964),
    );
    if crate::is_video(&state.path) && state.target.all_screens {
        text_at(
            dc,
            state.font,
            "预览显示器",
            RECT {
                left: bounds.right - state.scale(330),
                top: state.scale(50),
                right: bounds.right - state.scale(252),
                bottom: state.scale(74),
            },
            COLORREF(0x006e_6964),
        );
    }
    text_at(
        dc,
        state.font,
        if crate::is_video(&state.path) {
            "原画面 · 滚轮缩放 · 拖动选区"
        } else {
            "原图与选区"
        },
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
    if !crate::is_video(&state.path) {
        state.picture.paint_crop(dc, CropRect::FULL, layout.image);
        state.picture.paint_crop(dc, state.crop, layout.desktop);
    }
    let selected = state.selection_rect(hwnd);
    unsafe {
        let shade = CreateHatchBrush(HS_DIAGCROSS, COLORREF(0x003C403C));
        if !shade.is_invalid() {
            let background_mode = SetBkMode(dc, OPAQUE);
            let background_color = SetBkColor(dc, COLORREF(0x00181614));
            let regions = [
                RECT {
                    left: layout.image.left,
                    top: layout.image.top,
                    right: layout.image.right,
                    bottom: selected.top,
                },
                RECT {
                    left: layout.image.left,
                    top: selected.bottom,
                    right: layout.image.right,
                    bottom: layout.image.bottom,
                },
                RECT {
                    left: layout.image.left,
                    top: selected.top,
                    right: selected.left,
                    bottom: selected.bottom,
                },
                RECT {
                    left: selected.right,
                    top: selected.top,
                    right: layout.image.right,
                    bottom: selected.bottom,
                },
            ];
            for region in regions {
                if region.right > region.left && region.bottom > region.top {
                    let _ = FillRect(dc, &region, shade);
                }
            }
            let _ = SetBkColor(dc, background_color);
            let _ = SetBkMode(dc, BACKGROUND_MODE(background_mode as u32));
            let _ = DeleteObject(shade.into());
        }
    }
    // An outline and four handles keep both bright and dark pictures readable.
    unsafe {
        let dark = CreateSolidBrush(COLORREF(0x003a_3028));
        let light = CreateSolidBrush(COLORREF(0x00ff_ffff));
        if !dark.is_invalid() && !light.is_invalid() {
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
    if crate::is_video(&state.path) {
        let left = state.scale(24);
        let right = bounds.right - state.scale(24);
        let duration = state
            .source_video
            .as_ref()
            .and_then(crate::media_surface::VideoSurface::duration)
            .unwrap_or(0.0);
        let position = state
            .source_video
            .as_ref()
            .and_then(crate::media_surface::VideoSurface::current_time)
            .unwrap_or(0.0)
            .clamp(0.0, duration);
        let preview_ready = state
            .source_video
            .as_ref()
            .is_some_and(crate::media_surface::VideoSurface::is_ready)
            && state
                .result_video
                .as_ref()
                .is_some_and(crate::media_surface::VideoSurface::is_ready);
        let status = state.preview_error.as_deref().map_or_else(
            || {
                if !preview_ready {
                    "正在加载视频预览，请稍候…".into()
                } else {
                    format!(
                        "{} / {} · 拖动进度条定位 · 空格播放/暂停 · 方向键微调",
                        clock_text(position),
                        clock_text(duration)
                    )
                }
            },
            str::to_owned,
        );
        text_at(
            dc,
            state.font,
            &status,
            RECT {
                left,
                top: layout.footer + state.scale(2),
                right,
                bottom: layout.footer + state.scale(22),
            },
            COLORREF(0x006e_6964),
        );
        let track = RECT {
            left,
            top: layout.footer + state.scale(28),
            right,
            bottom: layout.footer + state.scale(34),
        };
        unsafe {
            let background = CreateSolidBrush(COLORREF(0x00d8_dbd2));
            let progress = CreateSolidBrush(COLORREF(0x0058_650b));
            if !background.is_invalid() {
                let _ = FillRect(dc, &track, background);
                let _ = DeleteObject(background.into());
            }
            if !progress.is_invalid() {
                let played = if duration > 0.0 {
                    ((right - left) as f64 * position / duration).round() as i32
                } else {
                    0
                };
                if played > 0 {
                    let fill = RECT {
                        right: left + played,
                        ..track
                    };
                    let _ = FillRect(dc, &fill, progress);
                }
                let _ = DeleteObject(progress.into());
            }
        }
    } else {
        text_at(
            dc,
            state.font,
            "透明区域使用桌面背景色；自由比例保留选区比例，空余区域留边。",
            note,
            COLORREF(0x006e_6964),
        );
    }
}

fn clock_text(seconds: f64) -> String {
    let seconds = seconds.max(0.0).min(u64::MAX as f64) as u64;
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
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
