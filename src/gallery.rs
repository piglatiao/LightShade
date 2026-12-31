use crate::{
    config::{
        CropRect, ImageDisplayMode, ImageSettings, MediaEntry, MediaKind, Settings,
        VideoDisplayMode, VideoTarget,
    },
    image_assignment,
    monitors::{self, Monitor},
    picture::{self, Picture},
    thumbnail::{FailureKind, ThumbJob, ThumbPurpose, Worker},
};
use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::{
            COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT,
            POINT, RECT, WPARAM,
        },
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED, WM_MOUSELEAVE},
            HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow},
            Input::KeyboardAndMouse::{
                EnableWindow, GetCapture, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT,
                TrackMouseEvent,
            },
            Shell::{
                DESKTOP_WALLPAPER_POSITION, DWPOS_FILL, DWPOS_FIT, DWPOS_STRETCH, DefSubclassProc,
                DragAcceptFiles, DragFinish, DragQueryFileW, HDROP, RemoveWindowSubclass,
                SetWindowSubclass, ShellExecuteW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Error, PCWSTR, Result, w},
};

const CLASS: PCWSTR = w!("LightShade.WallpaperGallery");
const IMPORT: u32 = 501;
const SLIDESHOW: u32 = 502;
const SETTINGS: u32 = 503;
const BACK: u32 = 504;
const NEXT: u32 = 505;
const TARGET: u32 = 506;
const MODE: u32 = 507;
const CROP: u32 = 508;
const MUTE: u32 = 509;
const LOOP: u32 = 510;
const APPLY: u32 = 511;
const DETAILS: u32 = 512;
const PATH: u32 = 513;
const ADD_TO_SLIDESHOW: u32 = 514;
const TARGET_LABEL: u32 = 515;
const MODE_LABEL: u32 = 516;
const REMOVE: u32 = 517;
const CLEAR: u32 = 518;
const IMPORT_FOLDER: u32 = 519;
const VOLUME: u32 = 520;
const AUDIO: u32 = 521;
const RELINK: u32 = 522;
const CLEAR_INVALID: u32 = 523;
const SHOW_IN_EXPLORER: u32 = 524;
const CARD_FIRST: u32 = 550;
const MONITOR_FIRST: u32 = 570;
const MAX_CARDS: usize = 6;
const MONITOR_CARDS: usize = 3;
const HOVER_MESSAGE: u32 = WM_APP + 1;
const OPEN_MEDIA_MESSAGE: u32 = WM_APP + 2;
const HOVER_TIMER: usize = 2;
const CANVAS: COLORREF = COLORREF(0xF6F7F5);
const PANEL: COLORREF = COLORREF(0xFFFFFF);
const TEXT: COLORREF = COLORREF(0x242618);
const MUTED: COLORREF = COLORREF(0x626751);
const BORDER: COLORREF = COLORREF(0xE1E5DB);
const ACCENT: COLORREF = COLORREF(0x58650B);
const ACCENT_PRESSED: COLORREF = COLORREF(0x425007);
const ACCENT_HOVER: COLORREF = COLORREF(0x67791D);
const SELECTED: COLORREF = COLORREF(0xEFF4E5);
const IMAGE_SURFACE: COLORREF = COLORREF(0x272B24);

#[derive(Clone, Debug, PartialEq)]
pub struct Selection {
    pub path: PathBuf,
    pub target: Option<String>,
    pub mode: ImageDisplayMode,
    pub crop: Option<CropRect>,
    pub crop_lock: bool,
    pub video_crop_source_id: Option<String>,
    /// 当前视频草稿中已配置的逐显示器选区。
    pub video_crops: HashMap<String, CropRect>,
    pub mute: bool,
    pub looping: bool,
    pub video_mode: VideoDisplayMode,
    pub volume: u8,
    pub audio_monitor: Option<String>,
}

pub enum Action {
    Import,
    ImportFolder,
    Drop(Vec<PathBuf>),
    Apply(Selection),
    Crop(Selection),
    AddToSlideshow(PathBuf),
    RemoveRecent(PathBuf),
    ClearRecent,
    Relink(PathBuf),
    ClearInvalid,
    Slideshow,
    Settings,
    Close,
}

pub struct Gallery {
    hwnd: HWND,
    state: Box<RefCell<State>>,
}

struct Fonts {
    title: HFONT,
    heading: HFONT,
    body: HFONT,
    caption: HFONT,
}

impl Fonts {
    fn new(dpi: u32) -> Self {
        let make = |height, weight| unsafe {
            CreateFontW(
                -scale(height, dpi),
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
                DEFAULT_PITCH.0 as u32,
                w!("Microsoft YaHei UI"),
            )
        };
        Self {
            title: make(27, 700),
            heading: make(17, 600),
            body: make(14, 400),
            caption: make(12, 400),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for font in [self.title, self.heading, self.body, self.caption] {
            if !font.is_invalid() {
                unsafe {
                    let _ = DeleteObject(font.into());
                }
            }
        }
    }
}

struct State {
    owner: HWND,
    dpi: u32,
    fonts: Fonts,
    settings: Settings,
    monitors: Vec<Monitor>,
    recent: Vec<MediaEntry>,
    draft: Option<Selection>,
    target: Option<String>,
    page: usize,
    page_size: usize,
    details: bool,
    message: String,
    importing: bool,
    pan: Option<Pan>,
    hovered: Option<u32>,
    hover_preview: Option<HoverPreview>,
    main_video: Option<MainVideo>,
    actions: Vec<Action>,
    worker: Option<Worker>,
    thumbnails: HashMap<PathBuf, Option<Picture>>,
    selected_preview: Option<(ThumbJob, Option<Picture>)>,
    failures: HashMap<PathBuf, FailureKind>,
    failure_times: HashMap<PathBuf, std::time::Instant>,
    source_stamps: HashMap<PathBuf, Option<(u64, std::time::SystemTime)>>,
}

struct MainVideo {
    path: PathBuf,
    stamp: Option<(u64, std::time::SystemTime)>,
    surface: Option<crate::media_surface::VideoSurface>,
}

struct HoverPreview {
    id: u32,
    path: PathBuf,
    surface: crate::media_surface::VideoSurface,
}

struct Pan {
    start: POINT,
    frame: RECT,
    crop: CropRect,
}

impl Gallery {
    pub fn open(owner: HWND, settings: &Settings) -> Result<Self> {
        let instance = unsafe { GetModuleHandleW(None)? };
        let class = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
            hIcon: unsafe { HICON(GetClassLongPtrW(owner, GCLP_HICON) as *mut _) },
            lpszClassName: CLASS,
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0
            && unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS
        {
            return Err(Error::from_thread());
        }
        let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        let extended = WS_EX_CONTROLPARENT | WS_EX_APPWINDOW;
        let hwnd = unsafe {
            CreateWindowExW(
                extended,
                CLASS,
                w!("LightShade · 我的壁纸"),
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                1060,
                720,
                Some(owner),
                None,
                Some(instance.into()),
                None,
            )?
        };
        let dpi = unsafe { GetDpiForWindow(hwnd).max(96) };
        let screens = monitors::enumerate().unwrap_or_default();
        let target = monitors::target(&screens, None).map(|m| m.id.clone());
        let draft = settings
            .current_media
            .as_ref()
            .or_else(|| settings.recent_media.first())
            .map(|entry| draft_for(settings, PathBuf::from(&entry.path), target.clone()));
        let mut gallery = Self {
            hwnd,
            state: Box::new(RefCell::new(State {
                owner,
                dpi,
                fonts: Fonts::new(dpi),
                settings: settings.clone(),
                monitors: screens,
                recent: Vec::new(),
                draft,
                target,
                page: 0,
                page_size: 4,
                details: false,
                message: String::new(),
                importing: false,
                pan: None,
                hovered: None,
                hover_preview: None,
                main_video: None,
                actions: Vec::new(),
                worker: Worker::new(hwnd).ok(),
                thumbnails: HashMap::new(),
                selected_preview: None,
                failures: HashMap::new(),
                failure_times: HashMap::new(),
                source_stamps: HashMap::new(),
            })),
        };
        unsafe {
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                std::ptr::from_mut(&mut *gallery.state) as isize,
            );
            DragAcceptFiles(hwnd, true);
        }
        create_controls(hwnd, instance.into())?;
        unsafe {
            SetTimer(Some(hwnd), 1, 1_000, None);
        }
        {
            let mut state = gallery.state.borrow_mut();
            state.rebuild_recent();
            state.update_target_options(hwnd);
            state.assign_fonts(hwnd);
            state.sync(hwnd);
        }
        let area = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(area, &mut info) }.as_bool() {
            info.rcWork = rect(0, 0, 1250, 800);
        }
        let mut size = rect(0, 0, scale(1040, dpi), scale(672, dpi));
        unsafe {
            AdjustWindowRectExForDpi(&mut size, style, false, extended, dpi)?;
            let work = info.rcWork;
            let w = width(work).min(width(size));
            let h = height(work).min(height(size));
            SetWindowPos(
                hwnd,
                None,
                work.left + (width(work) - w) / 2,
                work.top + (height(work) - h) / 2,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        gallery.show();
        Ok(gallery)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    fn is_alive(&self) -> bool {
        unsafe {
            IsWindow(Some(self.hwnd)).as_bool()
                && GetWindowLongPtrW(self.hwnd, GWLP_USERDATA)
                    == std::ptr::from_ref(&*self.state) as isize
        }
    }

    pub fn show(&self) -> bool {
        if !self.is_alive() {
            return false;
        }
        unsafe {
            let _ = ShowWindow(
                self.hwnd,
                if IsIconic(self.hwnd).as_bool() {
                    SW_RESTORE
                } else {
                    SW_SHOW
                },
            );
            let _ = SetForegroundWindow(self.hwnd);
        }
        true
    }

    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.state.borrow_mut().actions)
    }

    pub fn refresh_monitors(&mut self) {
        let mut state = self.state.borrow_mut();
        if let Ok(monitors) = monitors::enumerate()
            && state.monitors != monitors
        {
            state.monitors = monitors;
            if state
                .target
                .as_ref()
                .is_some_and(|id| !state.monitors.iter().any(|m| &m.id == id))
            {
                let primary = monitors::target(&state.monitors, None).map(|m| m.id.clone());
                state.select_target(primary);
                state.message = "显示器已断开，请确认应用目标。".into();
            }
            state.update_target_options(self.hwnd);
            state.rebuild_recent();
            state.sync(self.hwnd);
        }
    }

    pub fn invalidate_sources(&mut self) {
        let mut state = self.state.borrow_mut();
        state.stop_hover_preview(self.hwnd);
        state.thumbnails.clear();
        state.failures.clear();
        state.failure_times.clear();
        state.source_stamps.clear();
        state.selected_preview = None;
        state.sync(self.hwnd);
    }

    pub fn refresh(&mut self, settings: &Settings) {
        let mut state = self.state.borrow_mut();
        let refresh = state.settings.current_media != settings.current_media
            || state.settings.main_image != settings.main_image
            || state.settings.recent_media != settings.recent_media
            || state.settings.monitor_assignments != settings.monitor_assignments
            || state.settings.per_monitor_images != settings.per_monitor_images
            || state.settings.video != settings.video
            || state.settings.image != settings.image;
        if refresh {
            state.settings = settings.clone();
            state.rebuild_recent();
            state.sync(self.hwnd);
        }
    }

    pub fn feedback(&mut self, text: &str) {
        self.state.borrow_mut().message = text.to_owned();
        redraw(self.hwnd);
    }

    pub fn set_importing(&mut self, importing: bool) {
        let mut state = self.state.borrow_mut();
        state.importing = importing;
        for id in [IMPORT, IMPORT_FOLDER] {
            enable(self.hwnd, id, !importing);
        }
        redraw(self.hwnd);
    }

    pub fn add_imports(&mut self, paths: Vec<PathBuf>) {
        let mut state = self.state.borrow_mut();
        let usable: Vec<_> = paths
            .into_iter()
            .filter(|path| {
                (crate::slideshow::is_image(path) || crate::is_video(path)) && path.is_file()
            })
            .take(100)
            .collect();
        if let Some(first) = usable.first() {
            for path in &usable {
                state.thumbnails.remove(path);
                state.failures.remove(path);
            }
            state.select(first.clone());
            state.rebuild_recent();
            state.message = format!("已添加 {} 个文件。", usable.len());
            state.sync(self.hwnd);
        } else {
            state.message = "请选择 JPG、PNG、BMP 图片或 MP4 视频。".into();
            redraw(self.hwnd);
        }
    }

    /// 将裁切结果写回当前草稿，并记录视频来源和逐屏选区以便应用时复核。
    pub fn set_crop(
        &mut self,
        path: &Path,
        crop: CropRect,
        lock: bool,
        target: Option<&str>,
        source_id: &str,
        video_crops: &HashMap<String, CropRect>,
    ) {
        let mut state = self.state.borrow_mut();
        let primary_id = state
            .monitors
            .iter()
            .find(|monitor| monitor.primary)
            .map(|monitor| monitor.id.clone());
        if state.target.as_deref() == target
            && let Some(draft) = state.draft.as_mut()
            && same_path(&draft.path, path)
        {
            if crate::is_video(path) {
                draft.video_mode = VideoDisplayMode::Manual;
                draft.video_crops.clone_from(video_crops);
                if let Some(id) = target {
                    draft.video_crops.insert(id.to_owned(), crop);
                    draft.crop = Some(crop);
                } else {
                    draft.crop = primary_id
                        .as_ref()
                        .and_then(|id| draft.video_crops.get(id).copied())
                        .or(Some(crop));
                }
            } else {
                draft.mode = ImageDisplayMode::Crop;
                draft.crop = Some(crop);
            }
            draft.crop_lock = lock;
            draft.video_crop_source_id = crate::is_video(path).then(|| source_id.to_owned());
            state.message = "裁剪已更新。".into();
            state.sync(self.hwnd);
        }
    }
}

impl Drop for Gallery {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
        state.stop_hover_preview(self.hwnd);
        state.main_video = None;
        drop(state);
        if !self.is_alive() {
            return;
        }
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            DragAcceptFiles(self.hwnd, false);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

fn create_controls(hwnd: HWND, instance: HINSTANCE) -> Result<()> {
    crate::volume_slider::register(instance)?;
    let button = WINDOW_STYLE(BS_OWNERDRAW as u32) | WS_TABSTOP;
    let combo = WINDOW_STYLE(CBS_DROPDOWNLIST as u32) | WS_TABSTOP | WS_VSCROLL;
    let check = WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP;
    let controls = [
        (IMPORT, w!("BUTTON"), w!("导入文件"), button),
        (IMPORT_FOLDER, w!("BUTTON"), w!("导入文件夹…"), button),
        (SLIDESHOW, w!("BUTTON"), w!("轮播"), button),
        (SETTINGS, w!("BUTTON"), w!("设置"), button),
        (BACK, w!("BUTTON"), w!("上一页"), button),
        (NEXT, w!("BUTTON"), w!("下一页"), button),
        (TARGET_LABEL, w!("STATIC"), w!("目标屏幕"), WINDOW_STYLE(0)),
        (TARGET, w!("COMBOBOX"), w!(""), combo),
        (MODE_LABEL, w!("STATIC"), w!("显示方式"), WINDOW_STYLE(0)),
        (MODE, w!("COMBOBOX"), w!(""), combo),
        (CROP, w!("BUTTON"), w!("调整裁剪"), button),
        (MUTE, w!("BUTTON"), w!("静音"), check),
        (LOOP, w!("BUTTON"), w!("循环播放"), check),
        (VOLUME, crate::volume_slider::CLASS, w!("音量"), WS_TABSTOP),
        (AUDIO, w!("COMBOBOX"), w!(""), combo),
        (RELINK, w!("BUTTON"), w!("重新关联…"), button),
        (CLEAR_INVALID, w!("BUTTON"), w!("清理失效"), button),
        (DETAILS, w!("BUTTON"), w!("文件详情"), button),
        (
            PATH,
            w!("EDIT"),
            w!(""),
            WINDOW_STYLE((ES_READONLY | ES_MULTILINE | ES_AUTOVSCROLL) as u32)
                | WS_TABSTOP
                | WS_VSCROLL,
        ),
        (ADD_TO_SLIDESHOW, w!("BUTTON"), w!("加入轮播"), button),
        (APPLY, w!("BUTTON"), w!("应用"), button),
        (REMOVE, w!("BUTTON"), w!("移除记录"), button),
        (CLEAR, w!("BUTTON"), w!("清空记录"), button),
    ];
    for (id, class, label, style) in controls
        .into_iter()
        .chain(
            (0..MONITOR_CARDS)
                .map(|i| (MONITOR_FIRST + i as u32, w!("BUTTON"), w!("显示器"), button)),
        )
        .chain((0..MAX_CARDS).map(|i| (CARD_FIRST + i as u32, w!("BUTTON"), w!("壁纸"), button)))
    {
        unsafe {
            let child = CreateWindowExW(
                if id == PATH {
                    WS_EX_CLIENTEDGE
                } else {
                    WINDOW_EX_STYLE(0)
                },
                class,
                label,
                WS_CHILD | style | WS_CLIPCHILDREN,
                0,
                0,
                0,
                0,
                Some(hwnd),
                Some(HMENU(id as usize as _)),
                Some(instance),
                None,
            )?;
            if style.0 & BS_TYPEMASK as u32 == BS_OWNERDRAW as u32 {
                SetWindowSubclass(child, Some(button_proc), id as usize, 0).ok()?;
            }
        }
    }
    if let Some(mode) = control(hwnd, MODE) {
        for label in ["填充", "适应", "拉伸", "手动裁剪"] {
            combo_add(mode, label);
        }
    }
    Ok(())
}

fn scale(value: i32, dpi: u32) -> i32 {
    (i64::from(value) * i64::from(dpi) / 96) as i32
}

fn rect(x: i32, y: i32, width: i32, height: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + width,
        bottom: y + height,
    }
}

fn width(r: RECT) -> i32 {
    r.right - r.left
}
fn height(r: RECT) -> i32 {
    r.bottom - r.top
}
fn inset(r: RECT, n: i32) -> RECT {
    rect(
        r.left + n,
        r.top + n,
        (width(r) - 2 * n).max(0),
        (height(r) - 2 * n).max(0),
    )
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn control(hwnd: HWND, id: u32) -> Option<HWND> {
    unsafe { GetDlgItem(Some(hwnd), id as i32).ok() }
}

fn redraw(hwnd: HWND) {
    unsafe {
        let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ALLCHILDREN);
    }
}

fn redraw_control(hwnd: HWND, id: u32) {
    if let Some(item) = control(hwnd, id) {
        unsafe {
            let _ = InvalidateRect(Some(item), None, false);
        }
    }
}

#[inline(never)]
pub(crate) fn paint_buffered(dc: HDC, bounds: RECT, draw: &mut dyn FnMut(HDC)) {
    unsafe {
        let buffer = CreateCompatibleDC(Some(dc));
        if buffer.is_invalid() {
            draw(dc);
            return;
        }
        let bitmap = CreateCompatibleBitmap(dc, width(bounds).max(1), height(bounds).max(1));
        if bitmap.is_invalid() {
            let _ = DeleteDC(buffer);
            draw(dc);
            return;
        }
        let old = SelectObject(buffer, bitmap.into());
        let _ = SetWindowOrgEx(buffer, bounds.left, bounds.top, None);
        draw(buffer);
        let _ = BitBlt(
            dc,
            bounds.left,
            bounds.top,
            width(bounds),
            height(bounds),
            Some(buffer),
            bounds.left,
            bounds.top,
            SRCCOPY,
        );
        SelectObject(buffer, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(buffer);
    }
}

fn label(hwnd: HWND, id: u32, text: &str) {
    if let Some(item) = control(hwnd, id) {
        let text = wide(text);
        unsafe {
            let _ = SetWindowTextW(item, PCWSTR(text.as_ptr()));
        }
    }
}

fn combo_add(hwnd: HWND, text: &str) {
    let text = wide(text);
    unsafe {
        SendMessageW(
            hwnd,
            CB_ADDSTRING,
            None,
            Some(LPARAM(text.as_ptr() as isize)),
        );
    }
}

fn send(hwnd: HWND, id: u32, msg: u32, value: usize) -> isize {
    control(hwnd, id).map_or(-1, |item| unsafe {
        SendMessageW(item, msg, Some(WPARAM(value)), None).0
    })
}

fn place(hwnd: HWND, id: u32, bounds: Option<RECT>) {
    if let Some(item) = control(hwnd, id) {
        unsafe {
            if let Some(bounds) = bounds {
                let _ = SetWindowPos(
                    item,
                    None,
                    bounds.left,
                    bounds.top,
                    width(bounds),
                    height(bounds),
                    SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
                );
            } else {
                let _ = ShowWindow(item, SW_HIDE);
            }
        }
    }
}

fn enable(hwnd: HWND, id: u32, enabled: bool) {
    if let Some(item) = control(hwnd, id) {
        unsafe {
            let _ = EnableWindow(item, enabled);
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
}
fn format_modified(time: std::time::SystemTime) -> String {
    use windows::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::Time::FileTimeToSystemTime,
    };
    let Ok(elapsed) = time.duration_since(std::time::UNIX_EPOCH) else {
        return "未知".into();
    };
    let ticks = (u128::from(elapsed.as_secs()) + 11_644_473_600) * 10_000_000
        + u128::from(elapsed.subsec_nanos() / 100);
    let Ok(ticks) = u64::try_from(ticks) else {
        return "未知".into();
    };
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut result = SYSTEMTIME::default();
    if unsafe { FileTimeToSystemTime(&file, &mut result) }.is_err() {
        return "未知".into();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        result.wYear, result.wMonth, result.wDay, result.wHour, result.wMinute, result.wSecond
    )
}

fn file_stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let metadata = path.metadata().ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

fn failure_caption(failure: FailureKind) -> &'static str {
    match failure {
        FailureKind::Missing => "已移动或删除",
        FailureKind::AccessDenied => "无权读取",
        FailureKind::Unsupported => "不支持的媒体",
        FailureKind::Decode => "无法解码",
        FailureKind::Changed => "文件已变化，请重试",
    }
}

fn filename(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
fn screen_name(monitor: &Monitor) -> &str {
    monitor.name.split(" · ").next().unwrap_or(&monitor.name)
}

fn current_on<'a>(
    settings: &'a Settings,
    screens: &[Monitor],
    monitor: &Monitor,
) -> Option<&'a str> {
    if let Some(path) = settings
        .monitor_assignments
        .iter()
        .find(|assignment| assignment.id == monitor.id)
        .and_then(|assignment| assignment.media_path.as_deref())
        .filter(|path| settings.per_monitor_images || crate::is_video(Path::new(path)))
    {
        return Some(path);
    }
    let media = settings.current_media.as_ref();
    if let Some(entry) = media.filter(|entry| {
        entry.kind == MediaKind::Video
            && !settings
                .monitor_assignments
                .iter()
                .any(|assignment| assignment.video.is_some())
    }) {
        let running_here = match &settings.video.target {
            VideoTarget::All => true,
            VideoTarget::Primary => monitor.primary,
            VideoTarget::Monitor(id) => {
                monitor.id == *id
                    || (!screens.iter().any(|screen| screen.id == *id) && monitor.primary)
            }
        };
        if running_here {
            return Some(&entry.path);
        }
    }
    if settings.per_monitor_images
        && let Some(path) = settings
            .monitor_assignments
            .iter()
            .find(|item| item.id == monitor.id)
            .and_then(|item| item.media_path.as_deref())
    {
        return Some(path);
    }
    settings.main_image.as_deref().or_else(|| {
        (!settings.per_monitor_images)
            .then_some(media)
            .flatten()
            .filter(|entry| entry.kind == MediaKind::Image)
            .map(|entry| entry.path.as_str())
    })
}

fn draft_for(settings: &Settings, path: PathBuf, target: Option<String>) -> Selection {
    let video_file = crate::is_video(&path);
    let assignment = (settings.per_monitor_images || crate::is_video(&path))
        .then(|| {
            settings.monitor_assignments.iter().find(|a| {
                target.as_deref() == Some(a.id.as_str())
                    && a.media_path
                        .as_deref()
                        .is_some_and(|p| same_path(Path::new(p), &path))
            })
        })
        .flatten();
    let matches_global = settings
        .main_image
        .as_deref()
        .or_else(|| {
            settings
                .current_media
                .as_ref()
                .filter(|entry| entry.kind == MediaKind::Image)
                .map(|entry| entry.path.as_str())
        })
        .is_some_and(|old| same_path(Path::new(old), &path));
    let image = if let Some(a) = assignment {
        image_assignment::settings(a)
    } else if matches_global && !settings.per_monitor_images {
        settings.image.clone()
    } else {
        ImageSettings {
            mode: ImageDisplayMode::Fill,
            ..Default::default()
        }
    };
    let video = assignment
        .and_then(|assignment| assignment.video.as_ref())
        .unwrap_or(&settings.video);
    let source_id = video_file
        .then(|| crate::picture::source_identity(&path).ok())
        .flatten();
    let mut video_crops = HashMap::new();
    if let Some(source_id) = source_id.as_deref() {
        if video.crop_source_id.as_deref() == Some(source_id) {
            video_crops.extend(
                video
                    .crop_overrides
                    .iter()
                    .filter_map(|(id, crop)| crop.clamped().map(|crop| (id.clone(), crop))),
            );
        }
        for assignment in &settings.monitor_assignments {
            let Some(saved) = assignment.video.as_ref() else {
                continue;
            };
            if assignment
                .media_path
                .as_deref()
                .is_some_and(|saved_path| same_path(Path::new(saved_path), &path))
                && saved.crop_source_id.as_deref() == Some(source_id)
                && let Some(crop) = saved.crop.and_then(CropRect::clamped)
            {
                video_crops.insert(assignment.id.clone(), crop);
            }
        }
    }
    let video_crop = source_id
        .as_deref()
        .zip(video.crop_source_id.as_deref())
        .filter(|(current, saved)| current == saved)
        .and(video.crop);
    let video_mode = if video.display_mode == VideoDisplayMode::Manual
        && video_crop.is_none()
        && video_crops.is_empty()
    {
        VideoDisplayMode::Fill
    } else {
        video.display_mode
    };
    Selection {
        path,
        target,
        mode: if image.mode == ImageDisplayMode::System {
            ImageDisplayMode::Fill
        } else {
            image.mode
        },
        crop: if video_file { video_crop } else { image.crop },
        crop_lock: if video_file {
            video.crop_lock_to_monitor
        } else {
            image.crop_lock_to_monitor
        },
        video_crop_source_id: (video_mode == VideoDisplayMode::Manual)
            .then(|| source_id.clone())
            .flatten(),
        video_crops,
        mute: video.mute,
        looping: video.loop_playback,
        video_mode,
        volume: video.volume,
        audio_monitor: video.audio_monitor.clone(),
    }
}

fn retarget(settings: &Settings, mut draft: Selection, target: Option<String>) -> Selection {
    if draft == draft_for(settings, draft.path.clone(), draft.target.clone()) {
        return draft_for(settings, draft.path, target);
    }
    draft.target = target;
    draft
}

fn apply_caption(target: Option<&str>, monitors: &[Monitor]) -> String {
    match target {
        None => "应用到全部屏幕".into(),
        Some(id) => monitors
            .iter()
            .find(|monitor| monitor.id == id)
            .map_or_else(
                || "应用壁纸".into(),
                |monitor| format!("应用到{}", screen_name(monitor)),
            ),
    }
}

fn screen_crop(
    source_size: (u32, u32),
    monitor_size: (u32, u32),
    draft: &Selection,
    source_aspect: Option<f64>,
) -> CropRect {
    let crop = draft
        .crop
        .and_then(CropRect::clamped)
        .unwrap_or(CropRect::FULL);
    if draft.crop_lock {
        let aspect = source_aspect
            .filter(|aspect| aspect.is_finite() && *aspect > 0.0)
            .map_or_else(
                || crate::crop_geometry::normalized_aspect(source_size, monitor_size),
                |source| {
                    (monitor_size.0.max(1) as f64 / monitor_size.1.max(1) as f64 / source) as f32
                },
            );
        crop.fit_aspect(aspect)
    } else {
        crop
    }
}

fn preview_transform(
    picture: &Picture,
    draft: &Selection,
    monitor_size: (u32, u32),
) -> (CropRect, DESKTOP_WALLPAPER_POSITION) {
    match draft.mode {
        _ if crate::is_video(&draft.path) => (CropRect::FULL, DWPOS_FILL),
        ImageDisplayMode::Fit => (CropRect::FULL, DWPOS_FIT),
        ImageDisplayMode::Stretch => (CropRect::FULL, DWPOS_STRETCH),
        ImageDisplayMode::Crop => (
            screen_crop(picture.source_size(), monitor_size, draft, None),
            DWPOS_FIT,
        ),
        _ => (CropRect::FULL, DWPOS_FILL),
    }
}

fn paint_preview(
    dc: HDC,
    picture: &Picture,
    draft: &Selection,
    frame: RECT,
    target: (u32, u32),
    source_aspect: Option<f64>,
) {
    if crate::is_video(&draft.path) {
        picture::fill(dc, frame, crate::desktop::background_color());
        let source_size = picture.source_size();
        if draft.video_mode == VideoDisplayMode::Manual {
            let crop = screen_crop(source_size, target, draft, source_aspect);
            let source_aspect = source_aspect
                .filter(|aspect| aspect.is_finite() && *aspect > 0.0)
                .unwrap_or_else(|| source_size.0.max(1) as f64 / source_size.1.max(1) as f64);
            let crop_aspect = crop.width as f64 / crop.height as f64 * source_aspect;
            picture.paint_mode(
                dc,
                crop,
                aspect_frame_ratio(frame, crop_aspect),
                DWPOS_STRETCH,
            );
            return;
        }
        if let Some((source, dest)) = crate::video::layout_rects(
            rect(0, 0, target.0 as i32, target.1 as i32),
            source_size.0,
            source_size.1,
            source_size.0,
            source_size.1,
            draft.video_mode,
        ) {
            let map_x = |x: i32| {
                frame.left
                    + (i64::from(x) * i64::from(width(frame)) / i64::from(target.0.max(1))) as i32
            };
            let map_y = |y: i32| {
                frame.top
                    + (i64::from(y) * i64::from(height(frame)) / i64::from(target.1.max(1))) as i32
            };
            picture.paint_mode(
                dc,
                CropRect {
                    x: source.left,
                    y: source.top,
                    width: source.right - source.left,
                    height: source.bottom - source.top,
                },
                RECT {
                    left: map_x(dest.left),
                    top: map_y(dest.top),
                    right: map_x(dest.right),
                    bottom: map_y(dest.bottom),
                },
                DWPOS_STRETCH,
            );
        }
    } else {
        let (crop, mode) = preview_transform(picture, draft, target);
        picture.paint_mode(dc, crop, frame, mode);
    }
}

fn zoom_crop(crop: CropRect, wheel: i16, anchor: (f32, f32)) -> CropRect {
    let amount = 1.14_f32.powf(-f32::from(wheel) / 120.0);
    let max = 1.0 / f32::max(crop.width, crop.height);
    let min = (0.04 / f32::min(crop.width, crop.height)).min(max);
    let scale = amount.clamp(min, max);
    let width = (crop.width * scale).min(1.0);
    let height = (crop.height * scale).min(1.0);
    let horizontal = ((anchor.0 - crop.x) / crop.width).clamp(0.0, 1.0);
    let vertical = ((anchor.1 - crop.y) / crop.height).clamp(0.0, 1.0);
    CropRect {
        x: (anchor.0 - horizontal * width).clamp(0.0, 1.0 - width),
        y: (anchor.1 - vertical * height).clamp(0.0, 1.0 - height),
        width,
        height,
    }
}

const VIDEO_MODES: [VideoDisplayMode; 5] = [
    VideoDisplayMode::Fill,
    VideoDisplayMode::Fit,
    VideoDisplayMode::Center,
    VideoDisplayMode::Stretch,
    VideoDisplayMode::Manual,
];

const MODES: [ImageDisplayMode; 4] = [
    ImageDisplayMode::Fill,
    ImageDisplayMode::Fit,
    ImageDisplayMode::Stretch,
    ImageDisplayMode::Crop,
];

struct Layout {
    bounds: RECT,
    library: RECT,
    detail: RECT,
    preview: RECT,
}
impl State {
    fn px(&self, n: i32) -> i32 {
        scale(n, self.dpi)
    }

    fn layout(&self, hwnd: HWND) -> Layout {
        let mut bounds = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut bounds);
        }
        self.layout_in(bounds)
    }

    fn layout_in(&self, bounds: RECT) -> Layout {
        let gap = self.px(20);
        let top = self.px(156);
        let content_width = (width(bounds) - 3 * gap).max(2);
        let content_height = (height(bounds) - top - gap).max(1);
        let left_width = content_width * 53 / 100;
        let library = rect(gap, top, left_width, content_height);
        let detail = rect(
            library.right + gap,
            top,
            content_width - left_width,
            content_height,
        );
        let preview = rect(
            detail.left + self.px(16),
            detail.top + self.px(78),
            (width(detail) - self.px(32)).max(1),
            (height(detail) - self.px(286)).max(1),
        );
        Layout {
            bounds,
            library,
            detail,
            preview,
        }
    }

    fn assign_fonts(&self, hwnd: HWND) {
        for id in [
            TARGET,
            TARGET_LABEL,
            MODE,
            MODE_LABEL,
            MUTE,
            LOOP,
            VOLUME,
            AUDIO,
            PATH,
        ] {
            send(hwnd, id, WM_SETFONT, self.fonts.body.0 as usize);
        }
    }

    fn preview_monitor(&self) -> Option<&Monitor> {
        monitors::target(&self.monitors, self.target.as_deref())
    }

    fn preview_size(&self) -> (u32, u32) {
        self.preview_monitor().map_or((16, 9), Monitor::size)
    }

    fn current_crop(&self, hwnd: HWND, cursor: POINT) -> Option<(RECT, CropRect)> {
        let draft = self.draft.as_ref()?;
        let video = crate::is_video(&draft.path);
        if (video && draft.video_mode != VideoDisplayMode::Manual)
            || (!video && draft.mode != ImageDisplayMode::Crop)
        {
            return None;
        }
        let source_aspect = if video {
            Some(self.main_video.as_ref()?.surface.as_ref()?.aspect_ratio()?)
        } else {
            None
        };
        let source_size = self
            .picture(&draft.path)
            .map(Picture::source_size)
            .or_else(|| video.then_some((16, 9)))?;
        let mut preview_draft = draft.clone();
        if video
            && let Some(crop) = self
                .preview_monitor()
                .and_then(|monitor| draft.video_crops.get(&monitor.id).copied())
        {
            preview_draft.crop = Some(crop);
        }
        let target = self.preview_size();
        let frame = aspect_frame(self.layout(hwnd).preview, target);
        if (frame.left..frame.right).contains(&cursor.x)
            && (frame.top..frame.bottom).contains(&cursor.y)
        {
            Some((
                frame,
                screen_crop(source_size, target, &preview_draft, source_aspect),
            ))
        } else {
            None
        }
    }

    /// 更新当前预览的裁剪草稿，视频按显示器隔离并立即刷新画面。
    fn set_preview_crop(&mut self, hwnd: HWND, crop: CropRect) {
        let Some(draft) = self.draft.as_ref() else {
            return;
        };
        let video = crate::is_video(&draft.path);
        let monitor_id = self.preview_monitor().map(|monitor| monitor.id.clone());
        let current = if video {
            monitor_id
                .as_ref()
                .and_then(|id| draft.video_crops.get(id).copied())
                .or(draft.crop)
        } else {
            draft.crop
        };
        if current == Some(crop) {
            return;
        }
        let source_id = if video && draft.video_crop_source_id.is_none() {
            match picture::source_identity(&draft.path) {
                Ok(source_id) => Some(source_id),
                Err(_) => {
                    self.message = "视频文件无法读取，请重新选择。".into();
                    redraw(hwnd);
                    return;
                }
            }
        } else {
            None
        };
        let source_aspect = self
            .main_video
            .as_ref()
            .and_then(|video| video.surface.as_ref())
            .and_then(crate::media_surface::VideoSurface::aspect_ratio);
        let source_size = self
            .picture(&draft.path)
            .map(Picture::source_size)
            .unwrap_or((16, 9));
        let other_crops: Vec<_> = if video {
            self.monitors
                .iter()
                .filter(|monitor| !draft.video_crops.contains_key(&monitor.id))
                .map(|monitor| {
                    (
                        monitor.id.clone(),
                        screen_crop(source_size, monitor.size(), draft, source_aspect),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let draft = self.draft.as_mut().unwrap();
        draft.crop = Some(crop);
        if video {
            draft.video_crops.extend(other_crops);
            if let Some(id) = monitor_id {
                draft.video_crops.insert(id, crop);
            }
            if source_id.is_some() {
                draft.video_crop_source_id = source_id;
            }
            if let Some(surface) = self
                .main_video
                .as_ref()
                .and_then(|video| video.surface.as_ref())
            {
                let _ = surface.set_crop(Some(crop));
            }
        }
        redraw(hwnd);
    }

    fn pan_preview(&mut self, hwnd: HWND, cursor: POINT) {
        if let Some(pan) = &self.pan {
            let dx = (pan.start.x - cursor.x) as f32 / width(pan.frame).max(1) as f32;
            let dy = (pan.start.y - cursor.y) as f32 / height(pan.frame).max(1) as f32;
            let crop = pan.crop.moved(dx * pan.crop.width, dy * pan.crop.height);
            self.set_preview_crop(hwnd, crop);
        }
    }

    fn select(&mut self, path: PathBuf) {
        if self
            .draft
            .as_ref()
            .is_some_and(|d| same_path(&d.path, &path))
        {
            return;
        }
        self.draft = Some(draft_for(&self.settings, path, self.target.clone()));
        self.message.clear();
        self.pan = None;
    }

    fn select_target(&mut self, id: Option<String>) {
        if self.target == id {
            return;
        }
        self.target = id;
        if let Some(draft) = self.draft.take() {
            self.draft = Some(retarget(&self.settings, draft, self.target.clone()));
        }
        self.message.clear();
        self.pan = None;
    }

    fn page_count(&self) -> usize {
        self.recent.len().div_ceil(self.page_size).max(1)
    }
    fn selected_page(&self) -> Option<usize> {
        let path = &self.draft.as_ref()?.path;
        self.recent
            .iter()
            .position(|item| same_path(Path::new(&item.path), path))
            .map(|index| index / self.page_size)
    }

    fn rebuild_recent(&mut self) {
        self.recent.clear();
        for entry in self
            .settings
            .recent_media
            .iter()
            .chain(self.settings.current_media.iter())
        {
            if !self
                .recent
                .iter()
                .any(|item| same_path(Path::new(&item.path), Path::new(&entry.path)))
            {
                self.recent.push(entry.clone());
            }
        }
        for monitor in &self.monitors {
            if let Some(active) = current_on(&self.settings, &self.monitors, monitor)
                && !self
                    .recent
                    .iter()
                    .any(|item| same_path(Path::new(&item.path), Path::new(active)))
            {
                self.recent.push(MediaEntry {
                    path: active.to_owned(),
                    kind: if crate::is_video(Path::new(active)) {
                        MediaKind::Video
                    } else {
                        MediaKind::Image
                    },
                });
            }
        }
        if self.draft.is_none()
            && let Some(first) = self.recent.first()
        {
            self.draft = Some(draft_for(
                &self.settings,
                PathBuf::from(&first.path),
                self.target.clone(),
            ));
        }
        self.page = self
            .selected_page()
            .unwrap_or_else(|| self.page.min(self.page_count() - 1));
        self.thumbnails.retain(|path, _| {
            self.recent
                .iter()
                .any(|entry| same_path(Path::new(&entry.path), path))
        });
    }

    fn queue_thumbnails(&mut self, hwnd: HWND) {
        let Some(worker) = &self.worker else {
            return;
        };
        if let Some(draft) = &self.draft {
            let bounds = self.layout(hwnd).preview;
            let video = crate::is_video(&draft.path);
            let crop = !video && draft.mode == ImageDisplayMode::Crop;
            let limit = if video {
                1920
            } else if crop {
                2048
            } else {
                2560
            };
            let raw = if crop {
                (2048u32, 2048u32)
            } else {
                (width(bounds).max(1) as u32, height(bounds).max(1) as u32)
            };
            let edge = raw.0.max(raw.1).max(limit);
            let size = (
                ((u64::from(raw.0) * u64::from(limit)) / u64::from(edge)).max(1) as u32,
                ((u64::from(raw.1) * u64::from(limit)) / u64::from(edge)).max(1) as u32,
            );
            let purpose = if crop {
                ThumbPurpose::CropInspect
            } else {
                ThumbPurpose::SelectedPreview
            };
            let job = ThumbJob {
                path: draft.path.clone(),
                size,
                purpose,
            };
            if !self.selected_preview.as_ref().is_some_and(|(old, _)| {
                old.path == job.path && old.size == job.size && old.purpose == job.purpose
            }) && worker.request_job(job.clone())
            {
                self.selected_preview = Some((job, None));
            }
        } else {
            self.selected_preview = None;
        }
        let paths = self.wanted_cards();
        self.thumbnails.retain(|path, _| paths.contains(path));
        self.source_stamps.retain(|path, _| {
            paths.contains(path) || self.draft.as_ref().is_some_and(|draft| draft.path == *path)
        });
        if let Some(draft) = &self.draft {
            self.source_stamps
                .entry(draft.path.clone())
                .or_insert_with(|| file_stamp(&draft.path));
        }
        for path in paths {
            self.source_stamps
                .entry(path.clone())
                .or_insert_with(|| file_stamp(&path));
            if !self.thumbnails.contains_key(&path) {
                worker.request(path);
            }
        }
    }

    fn wanted_cards(&self) -> std::collections::HashSet<PathBuf> {
        let mut wanted = std::collections::HashSet::new();
        for path in self
            .monitors
            .iter()
            .skip(self.monitor_start())
            .take(MONITOR_CARDS)
            .filter_map(|monitor| current_on(&self.settings, &self.monitors, monitor))
            .map(Path::new)
            .chain(
                self.recent
                    .iter()
                    .skip(self.page * self.page_size)
                    .take(self.page_size)
                    .map(|media| Path::new(&media.path)),
            )
        {
            if wanted.len() >= 6 {
                break;
            }
            wanted.insert(path.to_owned());
        }
        wanted
    }

    fn update_target_options(&self, hwnd: HWND) {
        if let Some(combo) = control(hwnd, TARGET) {
            send(hwnd, TARGET, CB_RESETCONTENT, 0);
            combo_add(combo, "全部屏幕");
            for monitor in &self.monitors {
                combo_add(combo, &monitor.label());
            }
        }
    }

    fn monitor_start(&self) -> usize {
        let current = self
            .target
            .as_ref()
            .and_then(|id| self.monitors.iter().position(|m| &m.id == id))
            .unwrap_or(0);
        current
            .saturating_sub(MONITOR_CARDS - 1)
            .min(self.monitors.len().saturating_sub(MONITOR_CARDS))
    }

    fn in_use(&self, path: &Path) -> bool {
        self.monitors.iter().any(|m| {
            current_on(&self.settings, &self.monitors, m)
                .is_some_and(|p| same_path(Path::new(p), path))
        })
    }

    fn media_path(&self, id: u32) -> Option<PathBuf> {
        if (CARD_FIRST..CARD_FIRST + self.page_size as u32).contains(&id) {
            self.recent
                .get(self.page * self.page_size + (id - CARD_FIRST) as usize)
                .map(|entry| PathBuf::from(&entry.path))
        } else if (MONITOR_FIRST..MONITOR_FIRST + MONITOR_CARDS as u32).contains(&id) {
            self.monitors
                .get(self.monitor_start() + (id - MONITOR_FIRST) as usize)
                .and_then(|monitor| current_on(&self.settings, &self.monitors, monitor))
                .map(PathBuf::from)
        } else {
            None
        }
    }

    fn hover_candidate(&self) -> Option<(u32, PathBuf)> {
        let id = self.hovered?;
        let path = self.media_path(id)?;
        crate::is_video(&path).then_some((id, path))
    }

    fn hover_bounds(&self, card: HWND) -> Option<RECT> {
        let mut bounds = RECT::default();
        unsafe { GetClientRect(card, &mut bounds).ok()? };
        if let Some(id) = self.hovered
            && (MONITOR_FIRST..MONITOR_FIRST + MONITOR_CARDS as u32).contains(&id)
        {
            let monitor = self
                .monitors
                .get(self.monitor_start() + (id - MONITOR_FIRST) as usize)?;
            return Some(aspect_frame(
                rect(
                    self.px(8),
                    self.px(8),
                    self.px(61),
                    (height(bounds) - self.px(16)).max(1),
                ),
                monitor.size(),
            ));
        }
        Some(rect(
            self.px(6),
            self.px(6),
            (width(bounds) - self.px(12)).max(1),
            (height(bounds) - self.px(53)).max(1),
        ))
    }

    fn stop_hover_preview(&mut self, hwnd: HWND) {
        unsafe {
            let _ = KillTimer(Some(hwnd), HOVER_TIMER);
        }
        if let Some(preview) = self.hover_preview.take() {
            let id = preview.id;
            drop(preview);
            redraw_control(hwnd, id);
        }
    }

    fn sync_hover_preview(&mut self, hwnd: HWND) {
        let candidate = self.hover_candidate();
        if let Some(preview) = &self.hover_preview
            && candidate
                .as_ref()
                .is_some_and(|(id, path)| *id == preview.id && *path == preview.path)
        {
            if let Some(card) = control(hwnd, preview.id)
                && let Some(bounds) = self.hover_bounds(card)
            {
                let _ = preview.surface.set_bounds(bounds);
            }
            return;
        }
        self.stop_hover_preview(hwnd);
        if candidate.is_some() {
            // Avoid opening a decoder while the pointer just travels across a card.
            unsafe {
                SetTimer(Some(hwnd), HOVER_TIMER, 200, None);
            }
        }
    }

    fn start_hover_preview(&mut self, hwnd: HWND) {
        unsafe {
            let _ = KillTimer(Some(hwnd), HOVER_TIMER);
        }
        let Some((id, path)) = self.hover_candidate() else {
            return;
        };
        let Some(card) = control(hwnd, id) else {
            return;
        };
        let mut cursor = POINT::default();
        let mut bounds = RECT::default();
        unsafe {
            if !IsWindowVisible(card).as_bool()
                || IsIconic(hwnd).as_bool()
                || GetCursorPos(&mut cursor).is_err()
                || GetWindowRect(card, &mut bounds).is_err()
                || !(bounds.left..bounds.right).contains(&cursor.x)
                || !(bounds.top..bounds.bottom).contains(&cursor.y)
            {
                return;
            }
        }
        if let Some(bounds) = self.hover_bounds(card)
            && let Ok(surface) = crate::media_surface::VideoSurface::new(card, &path, bounds)
        {
            self.hover_preview = Some(HoverPreview { id, path, surface });
            redraw_control(hwnd, id);
        }
    }

    fn open_media(&mut self, hwnd: HWND, path: PathBuf) {
        self.stop_hover_preview(hwnd);
        // Opening an owned window pumps WM_ACTIVATE while Gallery is borrowed.
        // Pause explicitly before that reentrant message can be skipped.
        if let Some(surface) = self
            .main_video
            .as_ref()
            .and_then(|video| video.surface.as_ref())
        {
            let _ = surface.set_suspended(true);
        }
        self.hovered = None;
        let selection = self
            .draft
            .as_ref()
            .filter(|draft| same_path(&draft.path, &path))
            .cloned()
            .unwrap_or_else(|| draft_for(&self.settings, path.clone(), self.target.clone()));
        if let Err(error) = crate::media_viewer::open(hwnd, &path, selection.volume, selection.mute)
        {
            self.message = format!("无法打开媒体预览：{error}");
            self.sync_main_video(hwnd);
            redraw(hwnd);
        }
    }

    fn sync_main_video(&mut self, hwnd: HWND) {
        let selection = self
            .draft
            .as_ref()
            .filter(|draft| crate::is_video(&draft.path))
            .cloned();
        let visible = unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() };
        let Some(draft) = selection.filter(|_| visible) else {
            self.main_video = None;
            return;
        };
        let stamp = file_stamp(&draft.path);
        let replace = self
            .main_video
            .as_ref()
            .is_none_or(|video| video.path != draft.path || video.stamp != stamp);
        let preview_bounds = self.layout(hwnd).preview;
        let bounds = aspect_frame(preview_bounds, self.preview_size());
        if replace {
            // Release the old decoder before creating the next selected preview.
            self.main_video = None;
            let surface = crate::media_surface::VideoSurface::for_viewer(
                hwnd,
                &draft.path,
                bounds,
                draft.volume,
                draft.mute,
            )
            .ok();
            // Retain a failed attempt until selection/source changes, avoiding retry loops.
            self.main_video = Some(MainVideo {
                path: draft.path.clone(),
                stamp,
                surface,
            });
        }
        if let Some(surface) = self
            .main_video
            .as_ref()
            .and_then(|video| video.surface.as_ref())
        {
            let _ = surface.set_bounds(bounds);
            let _ = surface.configure(draft.volume, draft.mute, draft.looping);
            let crop = if draft.video_mode == VideoDisplayMode::Manual {
                let monitor_size = self.preview_size();
                let source_size = self
                    .picture(&draft.path)
                    .map(Picture::source_size)
                    .unwrap_or((16, 9));
                let mut preview_draft = draft.clone();
                if let Some(crop) = self
                    .preview_monitor()
                    .and_then(|monitor| draft.video_crops.get(&monitor.id).copied())
                {
                    preview_draft.crop = Some(crop);
                }
                Some(screen_crop(
                    source_size,
                    monitor_size,
                    &preview_draft,
                    surface.aspect_ratio(),
                ))
            } else {
                None
            };
            let _ = surface.set_layout(draft.video_mode, crop, Some(self.preview_size()));
            // An inactive gallery yields its audio to the desktop or enlarged viewer.
            let _ = surface.set_suspended(unsafe { GetForegroundWindow() != hwnd });
        }
    }

    fn sync(&mut self, hwnd: HWND) {
        self.sync_controls(hwnd);
        self.sync_main_video(hwnd);
        self.queue_thumbnails(hwnd);
        self.sync_hover_preview(hwnd);
        redraw(hwnd);
    }

    fn placements(&self, layout: &Layout) -> Vec<(u32, Option<RECT>)> {
        let mut positions = Vec::new();
        let d = layout.detail;
        let l = layout.library;
        let bottom = layout.bounds.bottom;
        let px = |n| self.px(n);
        let small = |x, y, w| rect(x, y, w, px(34));
        let left = d.left + px(16);
        let right = d.right - px(16);
        let row = bottom - px(142);
        for (id, offset, w) in [
            (IMPORT, 392, 96),
            (IMPORT_FOLDER, 288, 116),
            (SLIDESHOW, 164, 68),
            (SETTINGS, 88, 68),
        ] {
            positions.push((
                id,
                Some(small(layout.bounds.right - px(offset), px(28), px(w))),
            ));
        }
        positions.push((
            TARGET_LABEL,
            Some(rect(left, d.top + px(48), px(70), px(28))),
        ));
        positions.push((
            TARGET,
            Some(rect(
                left + px(76),
                d.top + px(44),
                right - left - px(76),
                px(216),
            )),
        ));
        positions.push((BACK, Some(small(l.left + px(16), bottom - px(64), px(64)))));
        positions.push((NEXT, Some(small(l.left + px(88), bottom - px(64), px(64)))));
        positions.push((
            CLEAR,
            Some(small(l.right - px(96), bottom - px(64), px(80))),
        ));
        let draft = self.draft.as_ref();
        let video = draft.is_some_and(|d| crate::is_video(&d.path));
        let image = draft.is_some() && !video;
        let video_crop = video && draft.is_some_and(|d| d.video_mode == VideoDisplayMode::Manual);
        let mode_row = if video { row - px(40) } else { row };
        positions.push((
            MODE_LABEL,
            draft
                .is_some()
                .then(|| rect(left, mode_row, px(78), px(28))),
        ));
        positions.push((
            MODE,
            draft
                .is_some()
                .then(|| rect(left + px(78), mode_row - px(3), px(106), px(156))),
        ));
        positions.push((
            CROP,
            (image && draft.is_some_and(|d| d.mode == ImageDisplayMode::Crop) || video_crop).then(
                || {
                    if video_crop {
                        small(left + px(214), bottom - px(108), px(98))
                    } else {
                        small(left + px(190), row - px(5), px(98))
                    }
                },
            ),
        ));
        positions.push((MUTE, video.then(|| small(left, row - px(5), px(76)))));
        positions.push((
            LOOP,
            video.then(|| small(left + px(84), row - px(5), px(108))),
        ));
        positions.push((
            VOLUME,
            video.then(|| {
                rect(
                    left + px(196),
                    mode_row - px(3),
                    (right - left - px(196)).max(1),
                    px(28),
                )
            }),
        ));
        positions.push((
            AUDIO,
            video.then(|| {
                rect(
                    left + px(196),
                    row - px(3),
                    (right - left - px(196)).max(1),
                    px(220),
                )
            }),
        ));
        positions.push((
            RELINK,
            draft
                .filter(|draft| self.failures.contains_key(&draft.path))
                .map(|_| small(left + px(98), bottom - px(108), px(112))),
        ));
        positions.push((
            CLEAR_INVALID,
            Some(small(l.right - px(208), bottom - px(64), px(104))),
        ));
        positions.push((APPLY, Some(small(left, bottom - px(66), right - left))));
        positions.push((
            DETAILS,
            draft
                .is_some()
                .then(|| small(left, bottom - px(108), px(90))),
        ));
        positions.push((
            PATH,
            (draft.is_some() && self.details).then_some(layout.preview),
        ));
        positions.push((
            ADD_TO_SLIDESHOW,
            (image
                && !self.details
                && !draft.is_some_and(|draft| self.failures.contains_key(&draft.path)))
            .then(|| small(left + px(98), bottom - px(108), px(106))),
        ));
        positions.push((
            REMOVE,
            (draft.is_some() && !self.details)
                .then(|| small(right - px(80), bottom - px(108), px(80))),
        ));
        let gap = px(12);
        let card_width = (width(l) - px(32) - gap) / 2;
        let rows = (self.page_size / 2) as i32;
        let card_height = ((bottom - px(76) - l.top - px(72) - gap * (rows - 1)) / rows).max(1);
        for index in 0..MAX_CARDS {
            let visible = index < self.page_size
                && self
                    .recent
                    .get(self.page * self.page_size + index)
                    .is_some();
            positions.push((
                CARD_FIRST + index as u32,
                visible.then(|| {
                    rect(
                        l.left + px(16) + (index % 2) as i32 * (card_width + gap),
                        l.top + px(72) + (index / 2) as i32 * (card_height + gap),
                        card_width,
                        card_height,
                    )
                }),
            ));
        }
        for index in 0..MONITOR_CARDS {
            positions.push((
                MONITOR_FIRST + index as u32,
                (self.monitor_start() + index < self.monitors.len())
                    .then(|| rect(px(104) + index as i32 * px(184), px(80), px(174), px(60))),
            ));
        }
        positions
    }

    fn sync_controls(&mut self, hwnd: HWND) {
        let layout = self.layout(hwnd);
        if width(layout.bounds) < self.px(240) || height(layout.bounds) < self.px(280) {
            return;
        }
        let monitor_sources = self
            .monitors
            .iter()
            .skip(self.monitor_start())
            .take(MONITOR_CARDS)
            .filter_map(|monitor| current_on(&self.settings, &self.monitors, monitor))
            .collect::<std::collections::HashSet<_>>()
            .len();
        // Two-column pages reserve cache slots for every visible monitor preview.
        let page_size = if monitor_sources >= 3 {
            2
        } else if monitor_sources > 0 {
            4
        } else if height(layout.library) >= self.px(660) {
            6
        } else {
            4
        };
        if self.page_size != page_size {
            self.page_size = page_size;
            self.page = self
                .selected_page()
                .unwrap_or_else(|| self.page.min(self.page_count() - 1));
        }
        for (id, bounds) in self.placements(&layout) {
            place(hwnd, id, bounds);
            if let Some(caption) = self.button_caption(id) {
                label(hwnd, id, &caption);
            }
        }
        let draft = self.draft.as_ref();
        enable(hwnd, BACK, self.page > 0);
        enable(hwnd, NEXT, self.page + 1 < self.page_count());
        let usable = draft.is_some_and(|draft| !self.failures.contains_key(&draft.path));
        enable(hwnd, APPLY, usable && !self.monitors.is_empty());
        enable(hwnd, CROP, usable);
        enable(
            hwnd,
            ADD_TO_SLIDESHOW,
            usable && draft.is_some_and(|draft| !crate::is_video(&draft.path)),
        );
        enable(hwnd, TARGET, !self.monitors.is_empty());
        enable(hwnd, CLEAR, !self.settings.recent_media.is_empty());
        let target = self
            .target
            .as_ref()
            .and_then(|id| self.monitors.iter().position(|m| &m.id == id))
            .map_or(0, |i| i + 1);
        send(hwnd, TARGET, CB_SETCURSEL, target);
        if let Some(draft) = draft {
            let video = crate::is_video(&draft.path);
            send(hwnd, MODE, CB_RESETCONTENT, 0);
            if let Some(mode) = control(hwnd, MODE) {
                for caption in if video {
                    &(["填充", "适应", "居中", "拉伸", "手动裁剪"] as [&str; 5])[..]
                } else {
                    &(["填充", "适应", "拉伸", "手动裁剪"] as [&str; 4])[..]
                } {
                    combo_add(mode, caption);
                }
            }
            send(hwnd, AUDIO, CB_RESETCONTENT, 0);
            if let Some(audio) = control(hwnd, AUDIO) {
                combo_add(audio, "声音：主屏优先");
                for monitor in &self.monitors {
                    combo_add(audio, &format!("声音：{}", screen_name(monitor)));
                }
            }
            let audio = draft
                .audio_monitor
                .as_ref()
                .and_then(|id| self.monitors.iter().position(|monitor| &monitor.id == id))
                .map_or(0, |index| index + 1);
            send(hwnd, AUDIO, CB_SETCURSEL, audio);
            if let Some(volume) = control(hwnd, VOLUME) {
                crate::volume_slider::set_value(volume, draft.volume);
            }
            send(
                hwnd,
                MODE,
                CB_SETCURSEL,
                if video {
                    VIDEO_MODES
                        .iter()
                        .position(|mode| mode == &draft.video_mode)
                        .unwrap_or(0)
                } else {
                    MODES
                        .iter()
                        .position(|mode| mode == &draft.mode)
                        .unwrap_or(0)
                },
            );
            send(hwnd, MUTE, BM_SETCHECK, usize::from(draft.mute));
            send(hwnd, LOOP, BM_SETCHECK, usize::from(draft.looping));
            if self.details {
                label(hwnd, PATH, &self.detail_text(draft));
            }
        }
        for index in 0..MAX_CARDS {
            let id = CARD_FIRST + index as u32;
            if index < self.page_size
                && let Some(entry) = self.recent.get(self.page * self.page_size + index)
            {
                let path = Path::new(&entry.path);
                let mut name = filename(path);
                if self.in_use(path) {
                    name.push_str("，当前使用");
                }
                name.push_str(if entry.kind == MediaKind::Video {
                    "，悬停静音预览，双击放大"
                } else {
                    "，双击放大"
                });
                label(hwnd, id, &name);
            }
        }
        let start = self.monitor_start();
        for index in 0..MONITOR_CARDS {
            let id = MONITOR_FIRST + index as u32;
            if let Some(monitor) = self.monitors.get(start + index) {
                let name = current_on(&self.settings, &self.monitors, monitor)
                    .map(|p| filename(Path::new(p)));
                label(
                    hwnd,
                    id,
                    &format!(
                        "{}，{}",
                        monitor.label(),
                        name.as_deref().unwrap_or("尚无壁纸记录")
                    ),
                );
            }
        }
    }

    fn button_caption(&self, id: u32) -> Option<String> {
        Some(
            match id {
                IMPORT => "导入文件",
                IMPORT_FOLDER => "导入文件夹…",
                SLIDESHOW => "轮播",
                SETTINGS => "设置",
                BACK => "上一页",
                NEXT => "下一页",
                CROP => "调整裁剪",
                DETAILS if self.details => "收起详情",
                DETAILS => "文件详情",
                ADD_TO_SLIDESHOW => "加入轮播",
                REMOVE => "移除记录",
                CLEAR => "清空记录",
                RELINK => "重新关联…",
                CLEAR_INVALID => "清理失效",
                APPLY => return Some(apply_caption(self.target.as_deref(), &self.monitors)),
                _ => return None,
            }
            .into(),
        )
    }

    fn request(&mut self, action: Action) {
        self.actions.push(action);
        unsafe {
            let _ = PostMessageW(
                Some(self.owner),
                crate::GALLERY_MESSAGE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    fn apply_action(&self, edit_crop: bool) -> Option<Action> {
        if self.monitors.is_empty()
            || self
                .draft
                .as_ref()
                .is_some_and(|draft| self.failures.contains_key(&draft.path))
        {
            return None;
        }
        self.draft.clone().map(|draft| {
            if edit_crop {
                Action::Crop(draft)
            } else {
                Action::Apply(draft)
            }
        })
    }

    fn context_menu(&mut self, hwnd: HWND, source: HWND, mut point: POINT) {
        // Popup menus run a nested message loop while this state is borrowed.
        // Stop first so a deferred WM_MOUSELEAVE cannot keep a decoder alive.
        let previous = self.hovered.take();
        self.stop_hover_preview(hwnd);
        if let Some(id) = previous {
            redraw_control(hwnd, id);
        }
        let Some(index) = (0..self.page_size)
            .find(|index| control(hwnd, CARD_FIRST + *index as u32) == Some(source))
        else {
            return;
        };
        let Some(entry) = self.recent.get(self.page * self.page_size + index) else {
            return;
        };
        self.select(PathBuf::from(&entry.path));
        self.sync_controls(hwnd);
        self.queue_thumbnails(hwnd);
        let Some(draft) = &self.draft else {
            return;
        };
        let failed = self.failures.contains_key(&draft.path);
        let image = !crate::is_video(&draft.path);
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            for (id, caption, enabled) in [
                (
                    APPLY,
                    "应用到目标屏幕",
                    !failed && !self.monitors.is_empty(),
                ),
                (ADD_TO_SLIDESHOW, "加入图片轮播", image && !failed),
                (SHOW_IN_EXPLORER, "在资源管理器中显示", draft.path.exists()),
                (REMOVE, "移除记录", true),
                (DETAILS, "文件详情", true),
                (RELINK, "重新定位文件", failed),
            ] {
                let text = wide(caption);
                let flags = MF_STRING | if enabled { MF_ENABLED } else { MF_GRAYED };
                let _ = AppendMenuW(menu, flags, id as usize, PCWSTR(text.as_ptr()));
            }
            if point.x == -1 && point.y == -1 {
                let mut bounds = RECT::default();
                let _ = GetWindowRect(source, &mut bounds);
                point = POINT {
                    x: bounds.left,
                    y: bounds.bottom,
                };
            }
            let selected = TrackPopupMenuEx(
                menu,
                (TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON).0,
                point.x,
                point.y,
                hwnd,
                None,
            )
            .0 as u32;
            let _ = DestroyMenu(menu);
            if selected != 0 {
                self.command(hwnd, selected, BN_CLICKED as u32);
            }
        }
        redraw(hwnd);
    }

    fn command(&mut self, hwnd: HWND, id: u32, code: u32) {
        if code == CBN_SELCHANGE as u32 {
            match id {
                TARGET => {
                    let index = send(hwnd, TARGET, CB_GETCURSEL, 0);
                    if let Ok(index) = usize::try_from(index) {
                        let target = index
                            .checked_sub(1)
                            .and_then(|i| self.monitors.get(i))
                            .map(|m| m.id.clone());
                        self.select_target(target);
                    }
                }
                MODE => {
                    let index = send(hwnd, MODE, CB_GETCURSEL, 0);
                    if let Ok(index) = usize::try_from(index)
                        && let Some(draft) = self.draft.as_mut()
                    {
                        if crate::is_video(&draft.path) {
                            if let Some(mode) = VIDEO_MODES.get(index) {
                                draft.video_mode = *mode;
                            }
                        } else if let Some(mode) = MODES.get(index) {
                            draft.mode = mode.clone();
                        }
                        self.message.clear();
                    }
                }
                AUDIO => {
                    let index = send(hwnd, AUDIO, CB_GETCURSEL, 0);
                    if let Ok(index) = usize::try_from(index)
                        && let Some(draft) = self.draft.as_mut()
                    {
                        draft.audio_monitor = index
                            .checked_sub(1)
                            .and_then(|index| self.monitors.get(index))
                            .map(|monitor| monitor.id.clone());
                    }
                }
                _ => return,
            }
        } else if code == BN_CLICKED as u32 {
            match id {
                IMPORT if !self.importing => self.request(Action::Import),
                IMPORT_FOLDER if !self.importing => self.request(Action::ImportFolder),
                SLIDESHOW => self.request(Action::Slideshow),
                SETTINGS => self.request(Action::Settings),
                RELINK => {
                    if let Some(draft) = &self.draft {
                        self.request(Action::Relink(draft.path.clone()));
                    }
                }
                CLEAR_INVALID => self.request(Action::ClearInvalid),
                DETAILS => self.details = !self.details,
                SHOW_IN_EXPLORER => {
                    if let Some(draft) = &self.draft {
                        let parameters = wide(&format!("/select,\"{}\"", draft.path.display()));
                        let result = unsafe {
                            ShellExecuteW(
                                Some(hwnd),
                                w!("open"),
                                w!("explorer.exe"),
                                PCWSTR(parameters.as_ptr()),
                                None,
                                SW_SHOWNORMAL,
                            )
                        };
                        if result.0 as isize <= 32 {
                            self.message = "无法在资源管理器中显示此文件。".into();
                        }
                    }
                }
                BACK => self.page = self.page.saturating_sub(1),
                NEXT => self.page = (self.page + 1).min(self.page_count() - 1),
                MUTE | LOOP => {
                    let checked = send(hwnd, id, BM_GETCHECK, 0) == 1;
                    if let Some(draft) = self.draft.as_mut() {
                        if id == MUTE {
                            draft.mute = checked;
                        } else {
                            draft.looping = checked;
                        }
                    }
                }
                ADD_TO_SLIDESHOW => {
                    if let Some(draft) = &self.draft {
                        self.request(Action::AddToSlideshow(draft.path.clone()));
                    }
                }
                REMOVE => {
                    if let Some(path) = self.draft.take().map(|draft| draft.path) {
                        self.settings
                            .recent_media
                            .retain(|item| !same_path(Path::new(&item.path), &path));
                        self.rebuild_recent();
                        self.request(Action::RemoveRecent(path));
                    }
                }
                CLEAR => {
                    self.settings.recent_media.clear();
                    self.draft = None;
                    self.rebuild_recent();
                    self.request(Action::ClearRecent);
                }
                APPLY | CROP => {
                    if let Some(action) = self.apply_action(id == CROP) {
                        self.request(action);
                    }
                }
                id if (CARD_FIRST..CARD_FIRST + MAX_CARDS as u32).contains(&id) => {
                    let index = self.page * self.page_size + (id - CARD_FIRST) as usize;
                    if let Some(entry) = self.recent.get(index) {
                        self.select(PathBuf::from(&entry.path));
                    }
                }
                id if (MONITOR_FIRST..MONITOR_FIRST + MONITOR_CARDS as u32).contains(&id) => {
                    let index = self.monitor_start() + (id - MONITOR_FIRST) as usize;
                    if let Some(monitor) = self.monitors.get(index) {
                        self.select_target(Some(monitor.id.clone()));
                    }
                }
                _ => return,
            }
        } else {
            return;
        }
        self.sync(hwnd);
    }
}

fn paint_text(dc: HDC, font: HFONT, text: &str, mut bounds: RECT, color: COLORREF, center: bool) {
    if text.is_empty() || width(bounds) <= 0 || height(bounds) <= 0 {
        return;
    }
    let mut text: Vec<_> = text.encode_utf16().collect();
    unsafe {
        let old = SelectObject(dc, font.into());
        SetTextColor(dc, color);
        SetBkMode(dc, TRANSPARENT);
        DrawTextW(
            dc,
            &mut text,
            &mut bounds,
            DT_VCENTER
                | DT_SINGLELINE
                | DT_END_ELLIPSIS
                | DT_NOPREFIX
                | if center { DT_CENTER } else { DT_LEFT },
        );
        SelectObject(dc, old);
    }
}

fn boxed(dc: HDC, bounds: RECT, background: COLORREF, edge: COLORREF, thickness: i32) {
    picture::fill(dc, bounds, edge);
    picture::fill(dc, inset(bounds, thickness), background);
}

fn aspect_frame(bounds: RECT, aspect: (u32, u32)) -> RECT {
    aspect_frame_ratio(bounds, aspect.0.max(1) as f64 / aspect.1.max(1) as f64)
}

fn aspect_frame_ratio(bounds: RECT, aspect: f64) -> RECT {
    if width(bounds) <= 0 || height(bounds) <= 0 || !aspect.is_finite() || aspect <= 0.0 {
        return rect(bounds.left, bounds.top, width(bounds), height(bounds));
    }
    let (frame_width, frame_height) = if width(bounds) as f64 / height(bounds) as f64 > aspect {
        (height(bounds) as f64 * aspect, height(bounds) as f64)
    } else {
        (width(bounds) as f64, width(bounds) as f64 / aspect)
    };
    let frame_width = (frame_width.round() as i32).clamp(1, width(bounds));
    let frame_height = (frame_height.round() as i32).clamp(1, height(bounds));
    rect(
        bounds.left + (width(bounds) - frame_width) / 2,
        bounds.top + (height(bounds) - frame_height) / 2,
        frame_width,
        frame_height,
    )
}

impl State {
    fn detail_text(&self, draft: &Selection) -> String {
        let metadata = draft.path.metadata().ok();
        let picture = self
            .selected_preview
            .as_ref()
            .filter(|(job, _)| job.path == draft.path)
            .and_then(|(_, picture)| picture.as_ref())
            .or_else(|| self.picture(&draft.path));
        let state = if let Some(failure) = self.failures.get(&draft.path) {
            failure_caption(*failure)
        } else if metadata.is_none() {
            "文件已移动或删除"
        } else if picture.is_some() {
            "可用"
        } else {
            "正在读取"
        };
        let size = metadata
            .as_ref()
            .map_or_else(|| "未知".into(), |info| format!("{} 字节", info.len()));
        let dimensions = picture.map_or_else(
            || "未知".into(),
            |picture| {
                let (w, h) = picture.source_size();
                format!("{w} × {h}")
            },
        );
        let duration = picture.and_then(Picture::duration_100ns).map(|time| {
            let seconds = time / 10_000_000;
            format!(
                "{}:{:02}:{:02}",
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60
            )
        });
        let modified = metadata
            .and_then(|info| info.modified().ok())
            .map_or_else(|| "未知".into(), format_modified);
        format!(
            "状态：{state}\r\n\r\n完整路径：{}\r\n\r\n文件大小：{size}\r\n分辨率：{dimensions}{}\r\n修改时间：{modified}",
            draft.path.display(),
            duration.map_or_else(String::new, |duration| format!("\r\n时长：{duration}"))
        )
    }

    fn picture(&self, path: &Path) -> Option<&Picture> {
        self.thumbnails.get(path).and_then(Option::as_ref)
    }

    fn draw_thumbnail(&self, dc: HDC, path: &Path, bounds: RECT) {
        if let Some(image) = self.picture(path) {
            image.paint_mode(dc, CropRect::FULL, bounds, DWPOS_FILL);
        } else {
            picture::fill(dc, bounds, SELECTED);
            let text = if let Some(failure) = self.failures.get(path) {
                failure_caption(*failure)
            } else if self.thumbnails.contains_key(path) || self.worker.is_none() {
                "预览不可用"
            } else {
                "正在读取"
            };
            paint_text(dc, self.fonts.caption, text, bounds, MUTED, true);
        }
    }

    fn draw_main(&self, hwnd: HWND, dc: HDC) {
        let l = self.layout(hwnd);
        paint_buffered(dc, l.bounds, &mut |buffer| self.draw_content(buffer, &l));
    }

    fn draw_content(&self, dc: HDC, l: &Layout) {
        let px = |n| self.px(n);
        picture::fill(dc, l.bounds, CANVAS);
        boxed(dc, l.library, PANEL, BORDER, px(1));
        boxed(dc, l.detail, PANEL, BORDER, px(1));
        paint_text(
            dc,
            self.fonts.title,
            "我的壁纸",
            rect(px(20), px(16), px(320), px(42)),
            TEXT,
            false,
        );
        paint_text(
            dc,
            self.fonts.caption,
            "显示器",
            rect(px(20), px(80), px(74), px(30)),
            MUTED,
            false,
        );
        if self.monitors.is_empty() {
            paint_text(
                dc,
                self.fonts.body,
                "未检测到可用显示器",
                rect(px(104), px(80), px(300), px(60)),
                MUTED,
                false,
            );
        }
        let left = l.library.left + px(16);
        paint_text(
            dc,
            self.fonts.heading,
            "最近使用",
            rect(left, l.library.top + px(10), px(144), px(28)),
            TEXT,
            false,
        );
        let hint = if self.recent.is_empty() {
            "拖入图片或 MP4 视频，或点击「导入文件」"
        } else {
            "拖入图片或视频以添加壁纸"
        };
        paint_text(
            dc,
            self.fonts.caption,
            hint,
            rect(
                left,
                l.library.top + px(42),
                width(l.library) - px(32),
                px(22),
            ),
            MUTED,
            false,
        );
        let pages = format!("{} / {}", self.page + 1, self.page_count());
        paint_text(
            dc,
            self.fonts.caption,
            &pages,
            rect(left + px(173), l.bounds.bottom - px(64), px(49), px(34)),
            MUTED,
            true,
        );

        let right = l.detail.left + px(16);
        let content_width = width(l.detail) - px(32);
        let title = self.draft.as_ref().map(|d| filename(&d.path));
        paint_text(
            dc,
            self.fonts.heading,
            title.as_deref().unwrap_or("壁纸预览"),
            rect(right, l.detail.top + px(10), content_width, px(28)),
            TEXT,
            false,
        );
        let manual_video = self.draft.as_ref().is_some_and(|draft| {
            crate::is_video(&draft.path) && draft.video_mode == VideoDisplayMode::Manual
        });
        picture::fill(
            dc,
            l.preview,
            if manual_video { PANEL } else { IMAGE_SURFACE },
        );
        if manual_video {
            picture::fill(
                dc,
                aspect_frame(l.preview, self.preview_size()),
                IMAGE_SURFACE,
            );
        }
        if let Some(draft) = &self.draft {
            let video = crate::is_video(&draft.path);
            if let Some(picture) = self
                .selected_preview
                .as_ref()
                .filter(|(job, _)| same_path(&job.path, &draft.path))
                .and_then(|(_, picture)| picture.as_ref())
                .or_else(|| self.picture(&draft.path))
            {
                let monitor_aspect = self.preview_size();
                let screen = aspect_frame(l.preview, monitor_aspect);
                let mut preview_draft = draft.clone();
                if video
                    && let Some(crop) = self
                        .preview_monitor()
                        .and_then(|monitor| draft.video_crops.get(&monitor.id).copied())
                {
                    preview_draft.crop = Some(crop);
                }
                let source_aspect = self
                    .main_video
                    .as_ref()
                    .and_then(|video| video.surface.as_ref())
                    .and_then(crate::media_surface::VideoSurface::aspect_ratio);
                paint_preview(
                    dc,
                    picture,
                    &preview_draft,
                    screen,
                    monitor_aspect,
                    source_aspect,
                );
                if self
                    .selected_preview
                    .as_ref()
                    .is_some_and(|(_, picture)| picture.is_none())
                {
                    paint_text(
                        dc,
                        self.fonts.caption,
                        "正在生成高清预览",
                        rect(screen.left, screen.top, width(screen), px(22)),
                        TEXT,
                        true,
                    );
                }
            } else {
                let label = if let Some(failure) = self.failures.get(&draft.path) {
                    failure_caption(*failure)
                } else if self.thumbnails.contains_key(&draft.path) || self.worker.is_none() {
                    "无法读取预览"
                } else {
                    "正在读取预览"
                };
                paint_text(dc, self.fonts.body, label, l.preview, PANEL, true);
            }
            if let Some(monitor) = self.preview_monitor() {
                let (w, h) = monitor.size();
                let detail = if (!video && draft.mode == ImageDisplayMode::Crop)
                    || (video && draft.video_mode == VideoDisplayMode::Manual)
                {
                    format!("{w} × {h} · 滚轮缩放 · 拖动位置")
                } else if self.target.is_none() {
                    format!("全部屏幕 · 以{}为预览 · {w} × {h}", screen_name(monitor))
                } else {
                    format!(
                        "{w} × {h} · {}",
                        if video {
                            if self
                                .main_video
                                .as_ref()
                                .and_then(|video| video.surface.as_ref())
                                .is_some_and(|surface| !surface.failed())
                            {
                                "视频预览 · 双击放大"
                            } else {
                                "视频首帧 · 双击放大"
                            }
                        } else {
                            "桌面预览"
                        }
                    )
                };
                paint_text(
                    dc,
                    self.fonts.caption,
                    &detail,
                    rect(right, l.preview.bottom + px(3), content_width, px(19)),
                    MUTED,
                    false,
                );
            }
        } else {
            paint_text(dc, self.fonts.body, "选择一张壁纸", l.preview, PANEL, true);
        }
        paint_text(
            dc,
            self.fonts.caption,
            &self.message,
            rect(right, l.bounds.bottom - px(31), content_width, px(18)),
            MUTED,
            false,
        );
    }

    fn draw_control(&self, item: &DRAWITEMSTRUCT) {
        paint_buffered(item.hDC, item.rcItem, &mut |dc| {
            let mut buffered = *item;
            buffered.hDC = dc;
            self.draw_control_content(&buffered);
        });
    }

    fn draw_control_content(&self, item: &DRAWITEMSTRUCT) {
        let bounds = item.rcItem;
        let dc = item.hDC;
        let id = item.CtlID;
        let px = |n| self.px(n);
        let down = item.itemState.0 & ODS_SELECTED.0 != 0;
        let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
        let hovered = self.hovered == Some(id) && !disabled;
        if (CARD_FIRST..CARD_FIRST + MAX_CARDS as u32).contains(&id) {
            let index = self.page * self.page_size + (id - CARD_FIRST) as usize;
            let Some(entry) = self.recent.get(index) else {
                return;
            };
            let path = Path::new(&entry.path);
            let selected = self
                .draft
                .as_ref()
                .is_some_and(|draft| same_path(path, &draft.path));
            boxed(
                dc,
                bounds,
                if selected { SELECTED } else { PANEL },
                if selected || hovered { ACCENT } else { BORDER },
                px(if selected { 2 } else { 1 }),
            );
            let photo = rect(
                bounds.left + px(6),
                bounds.top + px(6),
                width(bounds) - px(12),
                (height(bounds) - px(53)).max(1),
            );
            self.draw_thumbnail(dc, path, photo);
            let text = rect(
                bounds.left + px(10),
                bounds.bottom - px(44),
                width(bounds) - px(20),
                px(23),
            );
            paint_text(dc, self.fonts.body, &filename(path), text, TEXT, false);
            let kind = if entry.kind == MediaKind::Video {
                "视频"
            } else {
                "图片"
            };
            let meta = if self
                .hover_preview
                .as_ref()
                .is_some_and(|preview| preview.id == id)
            {
                "静音预览 · 双击放大".into()
            } else if let Some(failure) = self.failures.get(path) {
                failure_caption(*failure).into()
            } else if self.in_use(path) {
                format!("{kind} · 当前使用")
            } else {
                kind.into()
            };
            paint_text(
                dc,
                self.fonts.caption,
                &meta,
                rect(text.left, bounds.bottom - px(22), width(text), px(17)),
                if self.failures.contains_key(path) {
                    COLORREF(0x4050C0)
                } else if self.in_use(path) {
                    ACCENT
                } else {
                    MUTED
                },
                false,
            );
        } else if (MONITOR_FIRST..MONITOR_FIRST + MONITOR_CARDS as u32).contains(&id) {
            let index = self.monitor_start() + (id - MONITOR_FIRST) as usize;
            let Some(monitor) = self.monitors.get(index) else {
                return;
            };
            let selected = self.target.as_deref() == Some(monitor.id.as_str());
            boxed(
                dc,
                bounds,
                if selected { SELECTED } else { PANEL },
                if selected || hovered { ACCENT } else { BORDER },
                px(if selected { 2 } else { 1 }),
            );
            let image = rect(
                bounds.left + px(8),
                bounds.top + px(8),
                px(61),
                height(bounds) - px(16),
            );
            picture::fill(dc, image, CANVAS);
            if let Some(path) = current_on(&self.settings, &self.monitors, monitor) {
                let frame = aspect_frame(image, monitor.size());
                if let Some(picture) = self.picture(Path::new(path)) {
                    let applied = draft_for(&self.settings, path.into(), Some(monitor.id.clone()));
                    let source_aspect = self
                        .main_video
                        .as_ref()
                        .filter(|video| same_path(&video.path, Path::new(path)))
                        .and_then(|video| video.surface.as_ref())
                        .and_then(crate::media_surface::VideoSurface::aspect_ratio);
                    paint_preview(dc, picture, &applied, frame, monitor.size(), source_aspect);
                } else {
                    self.draw_thumbnail(dc, Path::new(path), frame);
                }
            }
            let left = image.right + px(8);
            let size = monitor.size();
            let title = format!(
                "{}{}",
                screen_name(monitor),
                if monitor.primary { " · 主屏" } else { "" }
            );
            paint_text(
                dc,
                self.fonts.caption,
                &title,
                rect(
                    left,
                    bounds.top + px(9),
                    bounds.right - left - px(5),
                    px(22),
                ),
                TEXT,
                false,
            );
            paint_text(
                dc,
                self.fonts.caption,
                &format!("{} × {}", size.0, size.1),
                rect(
                    left,
                    bounds.top + px(31),
                    bounds.right - left - px(5),
                    px(20),
                ),
                MUTED,
                false,
            );
        } else {
            let primary = id == APPLY && !disabled;
            let fill = if primary {
                if down {
                    ACCENT_PRESSED
                } else if hovered {
                    ACCENT_HOVER
                } else {
                    ACCENT
                }
            } else if down || hovered {
                SELECTED
            } else {
                PANEL
            };
            boxed(dc, bounds, fill, if primary { fill } else { BORDER }, px(1));
            let label = self.button_caption(id).unwrap_or_default();
            paint_text(
                dc,
                self.fonts.body,
                &label,
                inset(bounds, px(3)),
                if primary {
                    PANEL
                } else if disabled {
                    MUTED
                } else {
                    TEXT
                },
                true,
            );
        }
        if item.itemState.0 & ODS_FOCUS.0 != 0 {
            unsafe {
                let _ = DrawFocusRect(dc, &inset(bounds, px(4)));
            }
        }
    }
}

fn paths_from_drop(drop: HDROP) -> Vec<PathBuf> {
    let mut files = Vec::new();
    unsafe {
        let count = DragQueryFileW(drop, u32::MAX, None);
        for i in 0..count.min(10_000) {
            let size = DragQueryFileW(drop, i, None) as usize;
            let mut text = vec![0; size + 1];
            let actual = DragQueryFileW(drop, i, Some(&mut text)) as usize;
            if actual > 0 {
                files.push(PathBuf::from(OsString::from_wide(&text[..actual])));
            }
        }
        DragFinish(drop);
    }
    files
}

fn cursor_from_param(lparam: LPARAM) -> POINT {
    POINT {
        x: i32::from(lparam.0 as i16),
        y: i32::from((lparam.0 >> 16) as i16),
    }
}

unsafe extern "system" fn button_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    unsafe {
        // Owner-drawn controls paint their complete surface in one buffered pass.
        if msg == WM_ERASEBKGND {
            return LRESULT(1);
        }
        if msg == WM_LBUTTONDBLCLK
            && ((CARD_FIRST..CARD_FIRST + MAX_CARDS as u32).contains(&(id as u32))
                || (MONITOR_FIRST..MONITOR_FIRST + MONITOR_CARDS as u32).contains(&(id as u32)))
        {
            if let Ok(parent) = GetParent(hwnd) {
                SendMessageW(parent, OPEN_MEDIA_MESSAGE, Some(WPARAM(id)), None);
            }
            return LRESULT(0);
        }
        if msg == WM_CONTEXTMENU {
            if let Ok(parent) = GetParent(hwnd) {
                return SendMessageW(parent, msg, Some(WPARAM(hwnd.0 as usize)), Some(lparam));
            }
        }
        if msg == WM_MOUSEMOVE || msg == WM_MOUSELEAVE {
            if let Ok(parent) = GetParent(hwnd) {
                SendMessageW(
                    parent,
                    HOVER_MESSAGE,
                    Some(WPARAM(id)),
                    Some(LPARAM(isize::from(msg == WM_MOUSEMOVE))),
                );
            }
            if msg == WM_MOUSEMOVE {
                let _ = TrackMouseEvent(&mut TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    ..Default::default()
                });
            }
        } else if msg == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(button_proc), id);
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<State>;
    let Some(state) = (unsafe { pointer.as_ref() }) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    if msg == WM_NCDESTROY {
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let Ok(mut state) = state.try_borrow_mut() else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_CONTEXTMENU => {
            state.context_menu(hwnd, HWND(wparam.0 as *mut _), cursor_from_param(lparam))
        }
        HOVER_MESSAGE => {
            let next = if lparam.0 != 0 {
                Some(wparam.0 as u32)
            } else {
                state.hovered.filter(|id| *id != wparam.0 as u32)
            };
            if state.hovered != next {
                let previous = state.hovered;
                state.hovered = next;
                state.sync_hover_preview(hwnd);
                for id in previous.into_iter().chain(next) {
                    redraw_control(hwnd, id);
                }
            }
        }
        OPEN_MEDIA_MESSAGE => {
            if let Some(path) = state.media_path(wparam.0 as u32) {
                state.open_media(hwnd, path);
            }
        }
        crate::volume_slider::CHANGED => {
            if control(hwnd, VOLUME).is_some_and(|volume| volume.0 as isize == lparam.0)
                && wparam.0 <= 100
                && let Some(draft) = state.draft.as_mut()
            {
                draft.volume = wparam.0 as u8;
                state.sync_main_video(hwnd);
            }
        }
        WM_CLOSE => {
            state.main_video = None;
            state.stop_hover_preview(hwnd);
            state.request(Action::Close);
        }
        WM_COMMAND => state.command(
            hwnd,
            (wparam.0 & 0xffff) as u32,
            (wparam.0 >> 16 & 0xffff) as u32,
        ),
        WM_DROPFILES => state.request(Action::Drop(paths_from_drop(HDROP(wparam.0 as *mut _)))),
        crate::THUMBNAIL_MESSAGE => {
            if let Some(worker) = &state.worker {
                let updates = worker.take_jobs();
                for result in updates {
                    let path = result.job.path.clone();
                    let card = result.job.purpose == ThumbPurpose::Card;
                    let relevant = if card {
                        state.wanted_cards().contains(&path)
                    } else {
                        state.selected_preview.as_ref().is_some_and(|(job, _)| {
                            job.path == result.job.path
                                && job.size == result.job.size
                                && job.purpose == result.job.purpose
                        })
                    };
                    if !relevant {
                        continue;
                    }
                    if result.source_stamp != file_stamp(&path) {
                        state.thumbnails.remove(&path);
                        if !card {
                            state.selected_preview = None;
                        }
                        continue;
                    }
                    let success = result.picture.is_some();
                    let has_success = state.thumbnails.get(&path).is_some_and(Option::is_some)
                        || state
                            .selected_preview
                            .as_ref()
                            .is_some_and(|(job, picture)| job.path == path && picture.is_some());
                    if success {
                        state.failures.remove(&path);
                        state.failure_times.remove(&path);
                    } else if !has_success && let Some(failure) = result.failure {
                        state.failures.insert(path.clone(), failure);
                        state
                            .failure_times
                            .entry(path.clone())
                            .or_insert_with(std::time::Instant::now);
                    }
                    if card {
                        state.thumbnails.insert(path, result.picture);
                    } else if let Some((_, picture)) = state.selected_preview.as_mut() {
                        *picture = result.picture;
                    }
                }
                state.sync_controls(hwnd);
                state.queue_thumbnails(hwnd);
                redraw(hwnd);
            }
        }
        WM_TIMER if wparam.0 == HOVER_TIMER => state.start_hover_preview(hwnd),
        WM_TIMER if wparam.0 == 1 => {
            if let Some(video) = state.main_video.as_mut()
                && video
                    .surface
                    .as_ref()
                    .is_some_and(|surface| surface.failed())
            {
                let message = video
                    .surface
                    .as_ref()
                    .map_or_else(String::new, |surface| surface.status());
                video.surface = None;
                state.message = message;
                redraw(hwnd);
            }
            if state
                .hover_preview
                .as_ref()
                .is_some_and(|preview| preview.surface.failed())
            {
                state.stop_hover_preview(hwnd);
            }
            let changed: Vec<_> = state
                .source_stamps
                .iter()
                .filter_map(|(path, stamp)| {
                    (file_stamp(path) != *stamp
                        || state.failure_times.get(path).is_some_and(|time| {
                            time.elapsed() >= std::time::Duration::from_secs(10)
                        }))
                    .then_some(path.clone())
                })
                .collect();
            if changed.is_empty() {
                return LRESULT(0);
            }
            if state
                .hover_preview
                .as_ref()
                .is_some_and(|preview| changed.contains(&preview.path))
            {
                state.stop_hover_preview(hwnd);
            }
            for path in changed {
                state.source_stamps.insert(path.clone(), file_stamp(&path));
                state.thumbnails.remove(&path);
                state.failures.remove(&path);
                state.failure_times.remove(&path);
                if state
                    .selected_preview
                    .as_ref()
                    .is_some_and(|(job, _)| same_path(&job.path, &path))
                {
                    state.selected_preview = None;
                }
            }
            state.sync(hwnd);
        }
        WM_SIZE => {
            if wparam.0 == SIZE_MINIMIZED as usize {
                state.stop_hover_preview(hwnd);
                state.hovered = None;
            }
            state.sync(hwnd);
        }
        WM_ACTIVATE => {
            if wparam.0 & 0xffff == WA_INACTIVE as usize {
                let previous = state.hovered.take();
                state.stop_hover_preview(hwnd);
                if let Some(id) = previous {
                    redraw_control(hwnd, id);
                }
            }
            state.sync_main_video(hwnd);
        }
        WM_SHOWWINDOW => {
            if wparam.0 == 0 {
                state.main_video = None;
                state.stop_hover_preview(hwnd);
                state.hovered = None;
            } else {
                state.sync_main_video(hwnd);
            }
        }
        WM_LBUTTONDBLCLK => {
            let cursor = cursor_from_param(lparam);
            let preview = state.layout(hwnd).preview;
            if (preview.left..preview.right).contains(&cursor.x)
                && (preview.top..preview.bottom).contains(&cursor.y)
                && let Some(draft) = &state.draft
            {
                let path = draft.path.clone();
                state.open_media(hwnd, path);
            }
        }
        WM_LBUTTONDOWN => {
            let cursor = cursor_from_param(lparam);
            if let Some((frame, crop)) = state.current_crop(hwnd, cursor) {
                state.pan = Some(Pan {
                    start: cursor,
                    frame,
                    crop,
                });
                unsafe {
                    SetCapture(hwnd);
                }
            }
        }
        WM_MOUSEMOVE => state.pan_preview(hwnd, cursor_from_param(lparam)),
        WM_LBUTTONUP => {
            if state.pan.take().is_some() && unsafe { GetCapture() } == hwnd {
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
        }
        WM_CAPTURECHANGED => state.pan = None,
        WM_MOUSEWHEEL => {
            let mut cursor = cursor_from_param(lparam);
            unsafe {
                let _ = ScreenToClient(hwnd, &mut cursor);
            }
            if let Some((frame, crop)) = state.current_crop(hwnd, cursor) {
                let anchor = (
                    (cursor.x - frame.left) as f32 / width(frame).max(1) as f32,
                    (cursor.y - frame.top) as f32 / height(frame).max(1) as f32,
                );
                let anchor = (
                    crop.x + anchor.0 * crop.width,
                    crop.y + anchor.1 * crop.height,
                );
                state.set_preview_crop(hwnd, zoom_crop(crop, (wparam.0 >> 16) as i16, anchor));
            }
        }
        WM_GETMINMAXINFO if lparam.0 != 0 => {
            let info = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            info.ptMinTrackSize = POINT {
                x: state.px(780).min(info.ptMaxTrackSize.x),
                y: state.px(545).min(info.ptMaxTrackSize.y),
            };
        }
        WM_DPICHANGED if lparam.0 != 0 => {
            state.dpi = (wparam.0 & 0xffff) as u32;
            let old = std::mem::replace(&mut state.fonts, Fonts::new((wparam.0 & 0xffff) as u32));
            state.assign_fonts(hwnd);
            drop(old);
            let bounds = unsafe { *(lparam.0 as *const RECT) };
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    bounds.left,
                    bounds.top,
                    width(bounds),
                    height(bounds),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            state.sync(hwnd);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(hwnd, &mut paint) };
            if !dc.is_invalid() {
                state.draw_main(hwnd, dc);
            }
            unsafe {
                let _ = EndPaint(hwnd, &paint);
            }
        }
        WM_DRAWITEM if lparam.0 != 0 => {
            state.draw_control(unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) });
            return LRESULT(1);
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => unsafe {
            let dc = HDC(wparam.0 as *mut _);
            SetTextColor(dc, TEXT);
            SetBkColor(dc, PANEL);
            return LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize);
        },
        _ => {
            // Default handling can synchronously dispatch WM_CLOSE (e.g. SC_CLOSE).
            // Let that nested message borrow the state and notify the owner.
            drop(state);
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
    }
    LRESULT(0)
}
