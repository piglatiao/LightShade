use crate::{
    config::{
        CropRect, ImageDisplayMode, ImageSettings, MediaEntry, MediaKind, Settings, VideoTarget,
    },
    image_assignment,
    monitors::{self, Monitor},
    picture::{self, Picture},
    thumbnail::Worker,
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
                SetWindowSubclass,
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
const CARD_FIRST: u32 = 550;
const MONITOR_FIRST: u32 = 570;
const MAX_CARDS: usize = 6;
const MONITOR_CARDS: usize = 3;
const HOVER_MESSAGE: u32 = WM_APP + 1;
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
    pub mute: bool,
    pub looping: bool,
}

pub enum Action {
    Import,
    Drop(Vec<PathBuf>),
    Apply(Selection),
    Crop(Selection),
    AddToSlideshow(PathBuf),
    RemoveRecent(PathBuf),
    ClearRecent,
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
    pan: Option<Pan>,
    hovered: Option<u32>,
    actions: Vec<Action>,
    worker: Option<Worker>,
    thumbnails: HashMap<PathBuf, Option<Picture>>,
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
                pan: None,
                hovered: None,
                actions: Vec::new(),
                worker: Worker::new(hwnd).ok(),
                thumbnails: HashMap::new(),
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

    pub fn add_imports(&mut self, paths: Vec<PathBuf>) {
        let mut state = self.state.borrow_mut();
        let usable: Vec<_> = paths
            .into_iter()
            .filter(|path| {
                (crate::slideshow::is_image(path) || crate::is_video(path)) && path.is_file()
            })
            .take(20)
            .collect();
        if let Some(first) = usable.first() {
            for path in &usable {
                state.thumbnails.remove(path);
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

    pub fn set_crop(&mut self, path: &Path, crop: CropRect, lock: bool, target: Option<&str>) {
        let mut state = self.state.borrow_mut();
        if state.target.as_deref() == target
            && let Some(draft) = state.draft.as_mut()
            && same_path(&draft.path, path)
        {
            draft.mode = ImageDisplayMode::Crop;
            draft.crop = Some(crop);
            draft.crop_lock = lock;
            state.message = "裁剪已更新。".into();
            state.sync(self.hwnd);
        }
    }
}

impl Drop for Gallery {
    fn drop(&mut self) {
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
    let button = WINDOW_STYLE(BS_OWNERDRAW as u32) | WS_TABSTOP;
    let combo = WINDOW_STYLE(CBS_DROPDOWNLIST as u32) | WS_TABSTOP | WS_VSCROLL;
    let check = WINDOW_STYLE(BS_AUTOCHECKBOX as u32) | WS_TABSTOP;
    let controls = [
        (IMPORT, w!("BUTTON"), w!("导入文件"), button),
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
        (DETAILS, w!("BUTTON"), w!("文件详情"), button),
        (
            PATH,
            w!("EDIT"),
            w!(""),
            WINDOW_STYLE((ES_READONLY | ES_AUTOHSCROLL) as u32) | WS_TABSTOP,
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
                WS_CHILD | style,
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
    let media = settings.current_media.as_ref();
    if let Some(entry) = media.filter(|entry| entry.kind == MediaKind::Video) {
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
    let assignment = settings
        .per_monitor_images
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
    Selection {
        path,
        target,
        mode: if image.mode == ImageDisplayMode::System {
            ImageDisplayMode::Fill
        } else {
            image.mode
        },
        crop: image.crop,
        crop_lock: image.crop_lock_to_monitor,
        mute: settings.video.mute,
        looping: settings.video.loop_playback,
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

fn screen_crop(source_size: (u32, u32), monitor_size: (u32, u32), draft: &Selection) -> CropRect {
    let crop = draft
        .crop
        .and_then(CropRect::clamped)
        .unwrap_or(CropRect::FULL);
    if draft.crop_lock {
        crop.fit_aspect(crate::crop_geometry::normalized_aspect(
            source_size,
            monitor_size,
        ))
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
            screen_crop(picture.source_size(), monitor_size, draft),
            DWPOS_FIT,
        ),
        _ => (CropRect::FULL, DWPOS_FILL),
    }
}

fn zoom_crop(crop: CropRect, wheel: i16) -> CropRect {
    let amount = 1.14_f32.powf(-f32::from(wheel) / 120.0);
    let max = 1.0 / f32::max(crop.width, crop.height);
    let min = (0.04 / f32::min(crop.width, crop.height)).min(max);
    let scale = amount.clamp(min, max);
    let width = (crop.width * scale).min(1.0);
    let height = (crop.height * scale).min(1.0);
    CropRect {
        x: (crop.x + (crop.width - width) * 0.5).clamp(0.0, 1.0 - width),
        y: (crop.y + (crop.height - height) * 0.5).clamp(0.0, 1.0 - height),
        width,
        height,
    }
}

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
            (height(detail) - self.px(244)).max(1),
        );
        Layout {
            bounds,
            library,
            detail,
            preview,
        }
    }

    fn assign_fonts(&self, hwnd: HWND) {
        for id in [TARGET, TARGET_LABEL, MODE, MODE_LABEL, MUTE, LOOP, PATH] {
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
        if draft.mode != ImageDisplayMode::Crop || crate::is_video(&draft.path) {
            return None;
        }
        let image = self.picture(&draft.path)?;
        let target = self.preview_size();
        let frame = aspect_frame(self.layout(hwnd).preview, target);
        if (frame.left..frame.right).contains(&cursor.x)
            && (frame.top..frame.bottom).contains(&cursor.y)
        {
            Some((frame, screen_crop(image.source_size(), target, draft)))
        } else {
            None
        }
    }

    fn pan_preview(&mut self, hwnd: HWND, cursor: POINT) {
        if let Some(pan) = &self.pan
            && let Some(draft) = self.draft.as_mut()
        {
            let dx = (pan.start.x - cursor.x) as f32 / width(pan.frame).max(1) as f32;
            let dy = (pan.start.y - cursor.y) as f32 / height(pan.frame).max(1) as f32;
            let crop = pan.crop.moved(dx * pan.crop.width, dy * pan.crop.height);
            if draft.crop != Some(crop) {
                draft.crop = Some(crop);
                redraw(hwnd);
            }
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

    fn queue_thumbnails(&self) {
        let Some(worker) = &self.worker else {
            return;
        };
        let start = self.page * self.page_size;
        let paths = self
            .draft
            .iter()
            .map(|draft| draft.path.as_path())
            .chain(
                self.recent
                    .iter()
                    .skip(start)
                    .take(self.page_size)
                    .map(|media| Path::new(&media.path)),
            )
            .chain(
                self.monitors
                    .iter()
                    .filter_map(|m| current_on(&self.settings, &self.monitors, m))
                    .map(Path::new),
            );
        for path in paths {
            if !self.thumbnails.contains_key(path) {
                worker.request(path.to_owned());
            }
        }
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

    fn sync(&mut self, hwnd: HWND) {
        self.sync_controls(hwnd);
        self.queue_thumbnails();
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
            (SLIDESHOW, 316, 68),
            (SETTINGS, 240, 68),
            (IMPORT, 164, 144),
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
        positions.push((BACK, Some(small(l.left + px(16), bottom - px(64), px(76)))));
        positions.push((NEXT, Some(small(l.left + px(100), bottom - px(64), px(76)))));
        positions.push((
            CLEAR,
            Some(small(l.right - px(96), bottom - px(64), px(80))),
        ));
        let draft = self.draft.as_ref();
        let video = draft.is_some_and(|d| crate::is_video(&d.path));
        let image = draft.is_some() && !video;
        positions.push((MODE_LABEL, image.then(|| rect(left, row, px(78), px(28)))));
        positions.push((
            MODE,
            image.then(|| rect(left + px(78), row - px(3), px(106), px(156))),
        ));
        positions.push((
            CROP,
            (image && draft.is_some_and(|d| d.mode == ImageDisplayMode::Crop))
                .then(|| small(left + px(190), row - px(5), px(98))),
        ));
        positions.push((MUTE, video.then(|| small(left, row - px(5), px(76)))));
        positions.push((
            LOOP,
            video.then(|| small(left + px(84), row - px(5), px(108))),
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
            (draft.is_some() && self.details).then(|| {
                rect(
                    left + px(98),
                    bottom - px(101),
                    right - left - px(98),
                    px(24),
                )
            }),
        ));
        positions.push((
            ADD_TO_SLIDESHOW,
            (image && !self.details).then(|| small(left + px(98), bottom - px(108), px(106))),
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
        let page_size = if height(layout.library) >= self.px(660) {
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
        enable(hwnd, APPLY, draft.is_some() && !self.monitors.is_empty());
        enable(hwnd, TARGET, !self.monitors.is_empty());
        enable(hwnd, CLEAR, !self.settings.recent_media.is_empty());
        let target = self
            .target
            .as_ref()
            .and_then(|id| self.monitors.iter().position(|m| &m.id == id))
            .map_or(0, |i| i + 1);
        send(hwnd, TARGET, CB_SETCURSEL, target);
        if let Some(draft) = draft {
            send(
                hwnd,
                MODE,
                CB_SETCURSEL,
                MODES
                    .iter()
                    .position(|mode| mode == &draft.mode)
                    .unwrap_or(0),
            );
            send(hwnd, MUTE, BM_SETCHECK, usize::from(draft.mute));
            send(hwnd, LOOP, BM_SETCHECK, usize::from(draft.looping));
            label(hwnd, PATH, &draft.path.to_string_lossy());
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
        if self.monitors.is_empty() {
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
                        && let Some(mode) = MODES.get(index)
                        && let Some(draft) = self.draft.as_mut()
                    {
                        draft.mode = mode.clone();
                        self.message.clear();
                    }
                }
                _ => return,
            }
        } else if code == BN_CLICKED as u32 {
            match id {
                IMPORT => self.request(Action::Import),
                SLIDESHOW => self.request(Action::Slideshow),
                SETTINGS => self.request(Action::Settings),
                DETAILS => self.details = !self.details,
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
    let inner = picture::fit_inside(
        (width(bounds), height(bounds)),
        (aspect.0 as i32, aspect.1 as i32),
    );
    rect(
        bounds.left + inner.X,
        bounds.top + inner.Y,
        inner.Width,
        inner.Height,
    )
}

impl State {
    fn picture(&self, path: &Path) -> Option<&Picture> {
        self.thumbnails.get(path).and_then(Option::as_ref)
    }

    fn draw_thumbnail(&self, dc: HDC, path: &Path, bounds: RECT) {
        if let Some(image) = self.picture(path) {
            image.paint_mode(dc, CropRect::FULL, bounds, DWPOS_FILL);
        } else {
            picture::fill(dc, bounds, SELECTED);
            let text = if self.thumbnails.contains_key(path) || self.worker.is_none() {
                "预览不可用"
            } else {
                "正在读取"
            };
            paint_text(dc, self.fonts.caption, text, bounds, MUTED, true);
        }
    }

    fn draw_main(&self, hwnd: HWND, dc: HDC) {
        let l = self.layout(hwnd);
        unsafe {
            let buffer = CreateCompatibleDC(Some(dc));
            if buffer.is_invalid() {
                self.draw_content(dc, &l);
                return;
            }
            let bitmap =
                CreateCompatibleBitmap(dc, width(l.bounds).max(1), height(l.bounds).max(1));
            if bitmap.is_invalid() {
                let _ = DeleteDC(buffer);
                self.draw_content(dc, &l);
                return;
            }
            let old = SelectObject(buffer, bitmap.into());
            self.draw_content(buffer, &l);
            let _ = BitBlt(
                dc,
                0,
                0,
                width(l.bounds),
                height(l.bounds),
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
        picture::fill(dc, l.preview, IMAGE_SURFACE);
        if let Some(draft) = &self.draft {
            let video = crate::is_video(&draft.path);
            if let Some(picture) = self.picture(&draft.path) {
                let monitor_aspect = self.preview_size();
                let screen = aspect_frame(l.preview, monitor_aspect);
                let (crop, position) = preview_transform(picture, draft, monitor_aspect);
                picture.paint_mode(dc, crop, screen, position);
            } else {
                let label = if self.thumbnails.contains_key(&draft.path) || self.worker.is_none() {
                    "无法读取预览"
                } else {
                    "正在读取预览"
                };
                paint_text(dc, self.fonts.body, label, l.preview, PANEL, true);
            }
            if let Some(monitor) = self.preview_monitor() {
                let (w, h) = monitor.size();
                let detail = if !video && draft.mode == ImageDisplayMode::Crop {
                    format!("{w} × {h} · 拖动或滚动调整裁剪")
                } else if self.target.is_none() {
                    format!("全部屏幕 · 以{}为预览 · {w} × {h}", screen_name(monitor))
                } else {
                    format!(
                        "{w} × {h} · {}",
                        if video {
                            "视频首帧"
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
            let meta = if self.in_use(path) {
                format!("{kind} · 当前使用")
            } else {
                kind.into()
            };
            paint_text(
                dc,
                self.fonts.caption,
                &meta,
                rect(text.left, bounds.bottom - px(22), width(text), px(17)),
                if self.in_use(path) { ACCENT } else { MUTED },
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
                    let (crop, position) = preview_transform(picture, &applied, monitor.size());
                    picture.paint_mode(dc, crop, frame, position);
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
        for i in 0..count.min(20) {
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
        HOVER_MESSAGE => {
            let next = if lparam.0 != 0 {
                Some(wparam.0 as u32)
            } else {
                state.hovered.filter(|id| *id != wparam.0 as u32)
            };
            if state.hovered != next {
                state.hovered = next;
                redraw(hwnd);
            }
        }
        WM_CLOSE => state.request(Action::Close),
        WM_COMMAND => state.command(
            hwnd,
            (wparam.0 & 0xffff) as u32,
            (wparam.0 >> 16 & 0xffff) as u32,
        ),
        WM_DROPFILES => state.request(Action::Drop(paths_from_drop(HDROP(wparam.0 as *mut _)))),
        crate::THUMBNAIL_MESSAGE => {
            if let Some(worker) = &state.worker {
                let updates = worker.take();
                state.thumbnails.extend(updates);
                state.queue_thumbnails();
                redraw(hwnd);
            }
        }
        WM_SIZE => state.sync(hwnd),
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
            if let Some((_, crop)) = state.current_crop(hwnd, cursor)
                && let Some(draft) = state.draft.as_mut()
            {
                draft.crop = Some(zoom_crop(crop, (wparam.0 >> 16) as i16));
                redraw(hwnd);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;
    use windows::Win32::{
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        UI::Controls::ODT_BUTTON,
    };

    struct Apartment;
    impl Apartment {
        fn new() -> Self {
            unsafe {
                CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            }
            Self
        }
    }
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe {
                CoUninitialize();
            }
        }
    }

    struct Surface {
        dc: HDC,
        bitmap: HBITMAP,
        old: HGDIOBJ,
        bits: *mut std::ffi::c_void,
        size: (u32, u32),
    }
    impl Surface {
        fn new(size: (u32, u32)) -> Self {
            unsafe {
                let dc = CreateCompatibleDC(None);
                assert!(!dc.is_invalid());
                let info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: size.0 as i32,
                        biHeight: -(size.1 as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits = ptr::null_mut();
                let bitmap =
                    CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
                Self {
                    dc,
                    bitmap,
                    old: SelectObject(dc, bitmap.into()),
                    bits,
                    size,
                }
            }
        }
        fn pixels(&self) -> Vec<u8> {
            unsafe {
                GdiFlush().ok().unwrap();
                let mut pixels = std::slice::from_raw_parts(
                    self.bits as *const u8,
                    (self.size.0 * self.size.1 * 4) as usize,
                )
                .to_vec();
                for pixel in pixels.chunks_exact_mut(4) {
                    pixel[3] = 255;
                }
                pixels
            }
        }
        fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
            self.pixels()[((y * self.size.0 + x) * 4) as usize..][..4]
                .try_into()
                .unwrap()
        }
        fn save(&self, path: &Path) {
            Picture::from_preview_pixels(self.pixels(), self.size, self.size, CANVAS)
                .unwrap()
                .write_png(path)
                .unwrap();
        }
    }
    impl Drop for Surface {
        fn drop(&mut self) {
            unsafe {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(self.bitmap.into());
                let _ = DeleteDC(self.dc);
            }
        }
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }
    fn screens() -> Vec<Monitor> {
        [
            ("A", "显示器 1 · 横屏", (1920, 1080), true),
            ("B", "显示器 2 · 竖屏", (1080, 1920), false),
        ]
        .into_iter()
        .map(|(id, name, size, primary)| Monitor {
            id: id.into(),
            name: name.into(),
            bounds: rect(0, 0, size.0, size.1),
            primary,
            dpi: 96,
        })
        .collect()
    }
    fn state(dpi: u32) -> State {
        let path = fixture("two-colors.png");
        let media = MediaEntry {
            path: path.to_string_lossy().into_owned(),
            kind: MediaKind::Image,
        };
        let settings = Settings {
            current_media: Some(media.clone()),
            main_image: Some(media.path.clone()),
            recent_media: vec![media],
            image: ImageSettings {
                mode: ImageDisplayMode::Fill,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut state = State {
            owner: HWND::default(),
            dpi,
            fonts: Fonts::new(dpi),
            draft: Some(draft_for(&settings, path, Some("A".into()))),
            settings,
            monitors: screens(),
            recent: Vec::new(),
            target: Some("A".into()),
            page: 0,
            page_size: 4,
            details: false,
            message: String::new(),
            pan: None,
            hovered: None,
            actions: Vec::new(),
            worker: None,
            thumbnails: HashMap::new(),
        };
        state.rebuild_recent();
        state
    }
    fn load_pictures(state: &mut State) {
        for entry in &state.recent {
            let path = PathBuf::from(&entry.path);
            let image = Picture::load(&path, (640, 480), DWPOS_FIT, COLORREF(0)).unwrap();
            state.thumbnails.insert(path, Some(image));
        }
    }

    #[test]
    fn caption_close_allows_reopening_and_stale_handles_are_rejected() {
        crate::test_support::on_private_desktop(|| unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            let class = w!("LightShade.Test.GalleryClose");
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(window_proc),
                    hInstance: instance.into(),
                    lpszClassName: class,
                    ..Default::default()
                }),
                0
            );
            let new_gallery = || {
                let hwnd = CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    class,
                    w!("Gallery close regression"),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    1040,
                    672,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .unwrap();
                let gallery = Gallery {
                    hwnd,
                    state: Box::new(RefCell::new(state(96))),
                };
                SetWindowLongPtrW(
                    hwnd,
                    GWLP_USERDATA,
                    std::ptr::from_ref(&*gallery.state) as isize,
                );
                assert!(!IsWindowVisible(hwnd).as_bool());
                gallery
            };
            for message in [WM_SYSCOMMAND, WM_CLOSE, WM_SYSCOMMAND] {
                let mut gallery = new_gallery();
                let hwnd = gallery.hwnd;
                SendMessageW(
                    hwnd,
                    message,
                    Some(WPARAM(SC_CLOSE as usize)),
                    Some(LPARAM(0)),
                );
                assert!(
                    gallery.is_alive(),
                    "caption close bypassed owner cleanup and left a stale gallery handle"
                );
                assert!(matches!(gallery.take_actions().as_slice(), [Action::Close]));
                drop(gallery);
                assert!(!IsWindow(Some(hwnd)).as_bool());
            }

            let mut stale = new_gallery();
            DestroyWindow(stale.hwnd).unwrap();
            assert!(!stale.show());
            let replacement = new_gallery();
            // Model Windows reusing the old numeric handle for a different window.
            stale.hwnd = replacement.hwnd;
            assert!(!stale.show());
            drop(stale);
            assert!(
                replacement.is_alive(),
                "stale owner destroyed the replacement"
            );
            drop(replacement);
            UnregisterClassW(class, Some(instance.into())).unwrap();
        });
    }

    #[test]
    fn draft_and_target_changes_do_not_change_applied_media_and_crop_applies_directly() {
        let mut state = state(96);
        let before = state.settings.clone();
        state.select(fixture("rotated.jpg"));
        state.select_target(Some("B".into()));
        let draft = state.draft.as_mut().unwrap();
        draft.mode = ImageDisplayMode::Crop;
        draft.crop = None;
        assert_eq!(
            state.button_caption(APPLY).as_deref(),
            Some("应用到显示器 2")
        );
        assert!(
            matches!(state.apply_action(false),Some(Action::Apply(selection)) if selection.mode==ImageDisplayMode::Crop)
        );
        assert!(matches!(state.apply_action(true), Some(Action::Crop(_))));
        state.select_target(None);
        assert_eq!(
            state.button_caption(APPLY).as_deref(),
            Some("应用到全部屏幕")
        );
        assert_eq!(state.settings, before);
        let draft = state.draft.as_ref().unwrap();
        let crop = screen_crop((1000, 2000), (1920, 1080), draft);
        assert!((crop.width * 1000.0 / (crop.height * 2000.0) - 1920.0 / 1080.0).abs() < 0.001);
        assert!(crop.width <= 1.0 && crop.height <= 1.0);
        let zoomed = zoom_crop(crop, 240);
        assert!(zoomed.width < crop.width);
        assert!((zoomed.width / zoomed.height - crop.width / crop.height).abs() < 0.001);
        for wheel in [i16::MIN, i16::MAX] {
            let result = zoom_crop(crop, wheel);
            assert!(result.clamped().is_some());
        }
        state.monitors.clear();
        assert!(state.apply_action(false).is_none());
    }

    #[test]
    fn switching_targets_restores_saved_modes_but_keeps_unsaved_edits() {
        let mut state = state(96);
        let path = state.draft.as_ref().unwrap().path.clone();
        image_assignment::begin_independent(&mut state.settings, &state.monitors).unwrap();
        state.settings.per_monitor_images = true;
        let portrait = ImageSettings {
            mode: ImageDisplayMode::Crop,
            crop: Some(CropRect {
                x: 0.5,
                y: 0.0,
                width: 0.5,
                height: 1.0,
            }),
            ..Default::default()
        };
        image_assignment::assign(
            &mut state.settings.monitor_assignments,
            &state.monitors,
            Some("B"),
            &path,
            &portrait,
        )
        .unwrap();
        state.select_target(Some("B".into()));
        assert_eq!(state.draft.as_ref().unwrap().crop, portrait.crop);
        state.select_target(Some("A".into()));
        assert_eq!(state.draft.as_ref().unwrap().mode, ImageDisplayMode::Fill);
        state.draft.as_mut().unwrap().mode = ImageDisplayMode::Fit;
        state.select_target(Some("B".into()));
        assert_eq!(state.draft.as_ref().unwrap().mode, ImageDisplayMode::Fit);
        state.settings.current_media = Some(MediaEntry {
            path: "movie.mp4".into(),
            kind: MediaKind::Video,
        });
        state.settings.video.target = VideoTarget::Monitor("B".into());
        assert_eq!(
            current_on(&state.settings, &state.monitors, &state.monitors[1]),
            Some("movie.mp4")
        );
        assert_ne!(
            current_on(&state.settings, &state.monitors, &state.monitors[0]),
            Some("movie.mp4")
        );
    }

    #[test]
    fn monitor_thumbnail_paints_the_committed_crop_instead_of_the_current_draft() {
        let _com = Apartment::new();
        let mut state = state(96);
        let path = state.draft.as_ref().unwrap().path.clone();
        image_assignment::begin_independent(&mut state.settings, &state.monitors).unwrap();
        state.settings.per_monitor_images = true;
        let applied = ImageSettings {
            mode: ImageDisplayMode::Crop,
            crop: Some(CropRect {
                x: 0.5,
                y: 0.0,
                width: 0.5,
                height: 1.0,
            }),
            crop_lock_to_monitor: false,
            ..Default::default()
        };
        image_assignment::assign(
            &mut state.settings.monitor_assignments,
            &state.monitors,
            Some("A"),
            &path,
            &applied,
        )
        .unwrap();
        state.draft.as_mut().unwrap().crop = Some(CropRect {
            x: 0.0,
            y: 0.0,
            width: 0.5,
            height: 1.0,
        });
        load_pictures(&mut state);
        let surface = Surface::new((174, 60));
        state.draw_control(&DRAWITEMSTRUCT {
            CtlType: ODT_BUTTON,
            CtlID: MONITOR_FIRST,
            hDC: surface.dc,
            rcItem: rect(0, 0, 174, 60),
            ..Default::default()
        });
        let color = surface.pixel(35, 30);
        assert!(
            color[0] > 245 && color[2] < 10,
            "committed right half must be blue: {color:?}"
        );
        state.settings.monitor_assignments[0].crop = Some(CropRect {
            x: 0.0,
            y: 0.0,
            width: 0.5,
            height: 1.0,
        });
        state.draw_control(&DRAWITEMSTRUCT {
            CtlType: ODT_BUTTON,
            CtlID: MONITOR_FIRST,
            hDC: surface.dc,
            rcItem: rect(0, 0, 174, 60),
            ..Default::default()
        });
        let color = surface.pixel(35, 30);
        assert!(
            color[2] > 245 && color[0] < 10,
            "updated committed crop must be red: {color:?}"
        );
    }

    #[test]
    fn native_layout_fits_and_controls_do_not_overlap_at_supported_sizes_and_dpi() {
        for dpi in [96, 120, 144, 192] {
            let mut state = state(dpi);
            for size in [(764, 506), (1040, 672), (1440, 900)] {
                let layout = state.layout_in(rect(0, 0, state.px(size.0), state.px(size.1)));
                for variant in 0..4 {
                    state.details = variant == 1;
                    state.draft.as_mut().unwrap().mode = if variant == 2 {
                        ImageDisplayMode::Crop
                    } else {
                        ImageDisplayMode::Fill
                    };
                    state.draft.as_mut().unwrap().path = if variant == 3 {
                        PathBuf::from("movie.mp4")
                    } else {
                        fixture("two-colors.png")
                    };
                    let controls: Vec<_> = state
                        .placements(&layout)
                        .into_iter()
                        .filter_map(|(id, bounds)| {
                            bounds.map(|mut r| {
                                if id == TARGET || id == MODE {
                                    r.bottom = r.top + state.px(30);
                                }
                                (id, r)
                            })
                        })
                        .collect();
                    for (index, (id, bounds)) in controls.iter().enumerate() {
                        assert!(
                            bounds.left >= 0
                                && bounds.top >= 0
                                && bounds.right <= layout.bounds.right
                                && bounds.bottom <= layout.bounds.bottom,
                            "control {id}, size {size:?}, dpi {dpi}: {bounds:?}"
                        );
                        for (other, rect) in controls.iter().skip(index + 1) {
                            assert!(
                                bounds.right <= rect.left
                                    || rect.right <= bounds.left
                                    || bounds.bottom <= rect.top
                                    || rect.bottom <= bounds.top,
                                "controls {id} and {other} overlap, size {size:?}, dpi {dpi}"
                            );
                        }
                    }
                    let screen = aspect_frame(layout.preview, state.preview_size());
                    assert!(
                        (width(screen) as f32 / height(screen) as f32 - 1920.0 / 1080.0).abs()
                            < 0.05
                    );
                }
            }
        }
    }

    #[test]
    fn render_native_gallery_components_offscreen_at_100_and_150_percent() {
        let _com = Apartment::new();
        let output = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/ui-review");
        std::fs::create_dir_all(&output).unwrap();
        for dpi in [96, 144] {
            let mut state = state(dpi);
            for name in ["rotated.jpg", "transparent.png", "two-colors.bmp"] {
                state.settings.recent_media.push(MediaEntry {
                    path: fixture(name).to_string_lossy().into_owned(),
                    kind: MediaKind::Image,
                });
            }
            state.rebuild_recent();
            load_pictures(&mut state);
            let size = (scale(1040, dpi) as u32, scale(672, dpi) as u32);
            let surface = Surface::new(size);
            for font in [state.fonts.title, state.fonts.heading, state.fonts.body] {
                unsafe {
                    let old = SelectObject(surface.dc, font.into());
                    let mut face = [0u16; 128];
                    let count = GetTextFaceW(surface.dc, Some(&mut face));
                    let actual =
                        String::from_utf16_lossy(&face[..count.saturating_sub(1) as usize]);
                    assert!(!actual.is_empty());
                    SelectObject(surface.dc, old);
                }
            }
            let layout = state.layout_in(rect(0, 0, size.0 as i32, size.1 as i32));
            state.draw_content(surface.dc, &layout);
            for (id, bounds) in state.placements(&layout) {
                let Some(bounds) = bounds else { continue };
                if state.button_caption(id).is_some() || id >= CARD_FIRST {
                    // Use the production owner-draw renderer; no HWND or screen DC is created.
                    state.draw_control(&DRAWITEMSTRUCT {
                        CtlType: ODT_BUTTON,
                        CtlID: id,
                        hDC: surface.dc,
                        rcItem: bounds,
                        ..Default::default()
                    });
                }
            }
            surface.save(&output.join(format!("gallery-components-{dpi}.png")));
            let crop = surface.pixel(
                (layout.preview.left + width(layout.preview) / 2) as u32,
                (layout.preview.top + height(layout.preview) / 2) as u32,
            );
            assert!(crop[0] > 220 || crop[2] > 220);
        }
    }
}
