use crate::config::{
    FolderSort, FolderSource, MediaKind, Settings, SlideshowScope, SlideshowSettings,
};
use crate::media_status::{self, MediaAvailability};
use crate::monitors::Monitor;
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    path::Path,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED},
            HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow},
            Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled},
            WindowsAndMessaging::*,
        },
    },
    core::{Error, PCWSTR, Result, w},
};

const CLASS: PCWSTR = w!("LightShade.Slideshow");
const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 | WS_CLIPCHILDREN.0);
const EXTENDED: WINDOW_EX_STYLE = WS_EX_CONTROLPARENT;
const CANVAS: COLORREF = COLORREF(0x00f6f7f5);
const PANEL: COLORREF = COLORREF(0x00ffffff);
const TEXT: COLORREF = COLORREF(0x00242618);
const MUTED: COLORREF = COLORREF(0x00626751);
const ACCENT: COLORREF = COLORREF(0x0058650b);
const SELECTED: COLORREF = COLORREF(0x00eff4e5);
const BORDER: COLORREF = COLORREF(0x00e1e5db);

const TITLE: i32 = 400;
const STATUS: i32 = 401;
const ORDER_LABEL: i32 = 402;
const PLAYLIST: i32 = 403;
const RECENT_LABEL: i32 = 404;
const RECENT: i32 = 405;
const INTERVAL_LABEL: i32 = 406;
const INTERVAL: i32 = 407;
const RANDOM: i32 = 408;
const ADD_FILES: i32 = 420;
const MOVE_UP: i32 = 421;
const MOVE_DOWN: i32 = 422;
const REMOVE: i32 = 423;
const ADD_RECENT: i32 = 424;
const SAVE: i32 = 425;
const PLAY: i32 = 426;
const NEXT: i32 = 427;
const PAUSE: i32 = 428;
const TARGET_LABEL: i32 = 430;
const TARGET: i32 = 431;
const SCOPE_LABEL: i32 = 432;
const SCOPE: i32 = 433;
const SOURCE_LABEL: i32 = 434;
const SOURCE: i32 = 435;
const FOLDER_PATH: i32 = 436;
const CHOOSE_FOLDER: i32 = 437;
const REFRESH_FOLDER: i32 = 438;
const RECURSIVE: i32 = 439;
const SORT: i32 = 440;
const INCLUDE_HIDDEN: i32 = 441;
const INHERIT_INTERVAL: i32 = 442;
const SOURCE_STATUS: i32 = 443;
const MIN_WIDTH: i32 = 830;
const MIN_HEIGHT: i32 = 590;

#[derive(Clone, Copy)]
pub enum Direction {
    Up,
    Down,
}

impl Direction {
    fn destination(self, index: usize, count: usize) -> Option<usize> {
        let target = match self {
            Self::Up => index.checked_sub(1),
            Self::Down => index.checked_add(1),
        }?;
        (target < count).then_some(target)
    }
}

pub fn move_slide(settings: &mut SlideshowSettings, path: &str, direction: Direction) -> bool {
    let Some(index) = settings.paths.iter().position(|item| item == path) else {
        return false;
    };
    let Some(target) = direction.destination(index, settings.paths.len()) else {
        return false;
    };

    let current = settings
        .last_path
        .as_ref()
        .and_then(|current| settings.paths.iter().position(|item| item == current))
        .unwrap_or(settings.current_index);
    settings.paths.swap(index, target);
    settings.current_index = match current {
        value if value == index => target,
        value if value == target => index,
        value => value.min(settings.paths.len() - 1),
    };
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    All,
    Monitor(String),
}

pub enum TargetEdit {
    AddFiles,
    AddRecent(Vec<String>),
    RemoveSlides(Vec<String>),
    MoveSlide {
        path: String,
        direction: Direction,
    },
    Configure {
        interval: String,
        inherit_interval: bool,
        random: bool,
        start: bool,
        folder: Option<FolderSource>,
    },
    ChooseFolder {
        source: FolderSource,
    },
    RefreshFolder {
        source: FolderSource,
    },
    SetSource(Option<FolderSource>),
    Pause,
    Next,
}

pub enum Action {
    SetScope(SlideshowScope),
    Edit {
        target: Target,
        edit: TargetEdit,
    },
    AddFiles,
    AddRecent(Vec<String>),
    RemoveSlides(Vec<String>),
    MoveSlide {
        path: String,
        direction: Direction,
    },
    Configure {
        interval: String,
        random: bool,
        start: bool,
    },
    Pause,
    Next,
    Close,
}

#[derive(Clone, PartialEq)]
struct Row {
    path: String,
    label: String,
    available: bool,
    availability: MediaAvailability,
    failed: bool,
    current: bool,
}

#[derive(Clone, PartialEq)]
struct ViewOptions {
    target: Target,
    interval: Option<u64>,
    random: bool,
    folder: Option<FolderSource>,
}

struct SourceView {
    target: Target,
    paths: Vec<String>,
    status: String,
    scanning: bool,
}

struct FailureView {
    target: Target,
    paths: HashSet<String>,
}

struct State {
    owner: HWND,
    playlist: RefCell<Vec<Row>>,
    recent: RefCell<Vec<Row>>,
    actions: RefCell<Vec<Action>>,
    status: RefCell<String>,
    playing: Cell<bool>,
    running: Cell<bool>,
    options: RefCell<Option<ViewOptions>>,
    target: RefCell<Target>,
    monitors: RefCell<Vec<Monitor>>,
    settings: RefCell<Option<Settings>>,
    video: Cell<bool>,
    targeted: Cell<bool>,
    sources: RefCell<Vec<SourceView>>,
    failures: RefCell<Vec<FailureView>>,
    scanning: Cell<bool>,
    next_check: Cell<Instant>,
    dpi: Cell<u32>,
    body: Cell<HFONT>,
    title: Cell<HFONT>,
    canvas: HBRUSH,
    panel: HBRUSH,
}

impl State {
    fn new(owner: HWND, dpi: u32) -> Self {
        Self {
            owner,
            playlist: RefCell::new(Vec::new()),
            recent: RefCell::new(Vec::new()),
            actions: RefCell::new(Vec::new()),
            status: RefCell::new(String::new()),
            playing: Cell::new(false),
            running: Cell::new(false),
            options: RefCell::new(None),
            target: RefCell::new(Target::All),
            monitors: RefCell::new(Vec::new()),
            settings: RefCell::new(None),
            video: Cell::new(false),
            targeted: Cell::new(false),
            sources: RefCell::new(Vec::new()),
            failures: RefCell::new(Vec::new()),
            scanning: Cell::new(false),
            next_check: Cell::new(Instant::now()),
            dpi: Cell::new(dpi),
            body: Cell::new(font(dpi, 15, 400)),
            title: Cell::new(font(dpi, 26, 600)),
            canvas: unsafe { CreateSolidBrush(CANVAS) },
            panel: unsafe { CreateSolidBrush(PANEL) },
        }
    }

    fn update_fonts(&self, hwnd: HWND, dpi: u32) {
        self.dpi.set(dpi);
        let body = self.body.replace(font(dpi, 15, 400));
        let title = self.title.replace(font(dpi, 26, 600));
        for control in controls() {
            set_control_font(hwnd, control.id, self.control_font(control.id));
        }
        unsafe {
            let _ = DeleteObject(body.into());
            let _ = DeleteObject(title.into());
        }
    }

    fn control_font(&self, id: i32) -> HFONT {
        if id == TITLE {
            self.title.get()
        } else {
            self.body.get()
        }
    }

    fn post(&self, action: Action) {
        self.actions.borrow_mut().push(action);
        unsafe {
            let _ = PostMessageW(
                Some(self.owner),
                crate::LIBRARY_MESSAGE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.body.get().into());
            let _ = DeleteObject(self.title.get().into());
            let _ = DeleteObject(self.canvas.into());
            let _ = DeleteObject(self.panel.into());
        }
    }
}

pub struct Window {
    hwnd: HWND,
    state: Box<State>,
}

impl Window {
    pub fn open(owner: HWND, settings: &Settings) -> Result<Self> {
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
                EXTENDED,
                CLASS,
                w!("LightShade · 图片轮播"),
                STYLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                830,
                550,
                Some(owner),
                None,
                Some(instance),
                None,
            )?;
            let dpi = GetDpiForWindow(hwnd).max(96);
            let mut window = Self {
                hwnd,
                state: Box::new(State::new(owner, dpi)),
            };
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                std::ptr::from_mut(&mut *window.state) as isize,
            );
            for control in controls() {
                CreateWindowExW(
                    control.ex_style,
                    control.class,
                    control.text,
                    WS_CHILD | WS_VISIBLE | control.style,
                    0,
                    0,
                    0,
                    0,
                    Some(hwnd),
                    Some(HMENU(control.id as usize as *mut _)),
                    Some(instance),
                    None,
                )?;
                set_control_font(hwnd, control.id, window.state.control_font(control.id));
            }
            set_combo(hwnd, SCOPE, &["全部屏幕同步", "每屏独立轮播"], 0);
            set_combo(hwnd, SOURCE, &["手动列表", "文件夹"], 0);
            set_combo(
                hwnd,
                SORT,
                &["名称（自然排序）", "修改时间（新到旧）", "大小（大到小）"],
                0,
            );
            refresh_targets(hwnd, &window.state);
            position_initial_window(hwnd, dpi)?;
            window.refresh(
                settings,
                settings
                    .current_media
                    .as_ref()
                    .is_some_and(|media| media.kind == MediaKind::Video),
            );
            window.show();
            Ok(window)
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn show(&self) {
        unsafe {
            let command = if IsIconic(self.hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            let _ = ShowWindow(self.hwnd, command);
            let _ = SetForegroundWindow(self.hwnd);
        }
    }

    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(self.state.actions.get_mut())
    }

    pub fn target(&self) -> Target {
        self.state.target.borrow().clone()
    }

    /// Enable target-aware actions and refresh the connected display list.
    pub fn refresh_with_monitors(
        &mut self,
        settings: &Settings,
        monitors: &[Monitor],
        video: bool,
    ) {
        if !self.state.targeted.replace(true) {
            self.state.next_check.set(Instant::now());
        }
        if *self.state.monitors.borrow() != monitors {
            self.state.monitors.replace(monitors.to_vec());
            if let Target::Monitor(id) = self.target()
                && !monitors.iter().any(|monitor| monitor.id == id)
            {
                self.state.target.replace(Target::All);
            }
            refresh_targets(self.hwnd, &self.state);
            self.state.next_check.set(Instant::now());
        }
        self.refresh(settings, video);
    }

    /// Feed a background snapshot back to its target, including failures and truncation notices.
    pub fn refresh_source(
        &mut self,
        target: &Target,
        paths: &[String],
        status: &str,
        scanning: bool,
    ) {
        let mut sources = self.state.sources.borrow_mut();
        if let Some(view) = sources.iter_mut().find(|view| view.target == *target) {
            if view.paths == paths && view.status == status && view.scanning == scanning {
                return;
            }
            view.paths = paths.to_vec();
            view.status = status.to_owned();
            view.scanning = scanning;
        } else {
            sources.push(SourceView {
                target: target.clone(),
                paths: paths.to_vec(),
                status: status.to_owned(),
                scanning,
            });
        }
        drop(sources);
        if self.target() == *target {
            render(self.hwnd, &self.state);
        }
    }

    /// Show failures reported by this target's rotation runtime without decoding files.
    pub fn refresh_failures(&mut self, target: &Target, paths: &[String]) {
        let paths = paths.iter().map(|path| path.to_ascii_lowercase()).collect();
        let mut failures = self.state.failures.borrow_mut();
        if let Some(view) = failures.iter_mut().find(|view| view.target == *target) {
            if view.paths == paths {
                return;
            }
            view.paths = paths;
        } else {
            failures.push(FailureView {
                target: target.clone(),
                paths,
            });
        }
        drop(failures);
        if self.target() == *target {
            render(self.hwnd, &self.state);
        }
    }

    pub fn refresh(&mut self, settings: &Settings, video: bool) {
        let changed = self.state.settings.borrow().as_ref() != Some(settings);
        if !changed
            && self.state.video.get() == video
            && Instant::now() < self.state.next_check.get()
        {
            return;
        }
        if changed {
            self.state.settings.replace(Some(settings.clone()));
        }
        self.state.video.set(video);
        render(self.hwnd, &self.state);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Control {
    id: i32,
    class: PCWSTR,
    text: PCWSTR,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
}

fn controls() -> Vec<Control> {
    let label = |id, text, style| Control {
        id,
        class: w!("STATIC"),
        text,
        style,
        ex_style: WINDOW_EX_STYLE(0),
    };
    let button = |id, text, style| Control {
        id,
        class: w!("BUTTON"),
        text,
        style: WS_TABSTOP | WINDOW_STYLE(style as u32),
        ex_style: WINDOW_EX_STYLE(0),
    };
    let list = |id| Control {
        id,
        class: w!("LISTBOX"),
        text: w!(""),
        style: WS_TABSTOP
            | WS_VSCROLL
            | WINDOW_STYLE(
                (LBS_NOTIFY
                    | LBS_EXTENDEDSEL
                    | LBS_HASSTRINGS
                    | LBS_OWNERDRAWFIXED
                    | LBS_NOINTEGRALHEIGHT) as u32,
            ),
        ex_style: WS_EX_CLIENTEDGE,
    };
    let combo = |id| Control {
        id,
        class: w!("COMBOBOX"),
        text: w!(""),
        style: WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        ex_style: WINDOW_EX_STYLE(0),
    };
    vec![
        label(TITLE, w!("图片轮播"), WINDOW_STYLE(0)),
        label(STATUS, w!(""), WINDOW_STYLE(0)),
        label(TARGET_LABEL, w!("目标"), WINDOW_STYLE(0)),
        combo(TARGET),
        label(SCOPE_LABEL, w!("轮播范围"), WINDOW_STYLE(0)),
        combo(SCOPE),
        label(SOURCE_LABEL, w!("来源"), WINDOW_STYLE(0)),
        combo(SOURCE),
        Control {
            id: FOLDER_PATH,
            class: w!("EDIT"),
            text: w!(""),
            style: WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            ex_style: WS_EX_CLIENTEDGE,
        },
        button(CHOOSE_FOLDER, w!("选择文件夹…"), BS_PUSHBUTTON),
        button(REFRESH_FOLDER, w!("刷新列表"), BS_PUSHBUTTON),
        button(RECURSIVE, w!("包含子文件夹"), BS_AUTOCHECKBOX),
        combo(SORT),
        button(INCLUDE_HIDDEN, w!("包含隐藏文件"), BS_AUTOCHECKBOX),
        button(INHERIT_INTERVAL, w!("继承全局"), BS_AUTOCHECKBOX),
        label(
            SOURCE_STATUS,
            w!("仅图片参与轮播；视频仍可在壁纸库中手动应用。"),
            WINDOW_STYLE(0),
        ),
        label(ORDER_LABEL, w!("播放顺序"), WINDOW_STYLE(0)),
        list(PLAYLIST),
        button(ADD_FILES, w!("添加图片…"), BS_PUSHBUTTON),
        button(MOVE_UP, w!("上移"), BS_PUSHBUTTON),
        button(MOVE_DOWN, w!("下移"), BS_PUSHBUTTON),
        button(REMOVE, w!("移除"), BS_PUSHBUTTON),
        label(RECENT_LABEL, w!("最近使用的图片"), WINDOW_STYLE(0)),
        list(RECENT),
        button(ADD_RECENT, w!("加入轮播"), BS_PUSHBUTTON),
        label(INTERVAL_LABEL, w!("间隔（秒）"), WINDOW_STYLE(0)),
        Control {
            id: INTERVAL,
            class: w!("EDIT"),
            text: w!(""),
            style: WS_TABSTOP | WINDOW_STYLE((ES_NUMBER | ES_AUTOHSCROLL) as u32),
            ex_style: WS_EX_CLIENTEDGE,
        },
        button(RANDOM, w!("随机播放"), BS_AUTOCHECKBOX),
        button(SAVE, w!("保存"), BS_PUSHBUTTON),
        button(PAUSE, w!("暂停"), BS_PUSHBUTTON),
        button(NEXT, w!("下一张"), BS_PUSHBUTTON),
        button(PLAY, w!("开始轮播"), BS_OWNERDRAW),
    ]
}

fn set_combo(hwnd: HWND, id: i32, values: &[&str], selected: usize) {
    unsafe {
        if let Ok(control) = GetDlgItem(Some(hwnd), id) {
            SendMessageW(control, CB_RESETCONTENT, None, None);
            for value in values {
                let value = wide(value);
                SendMessageW(
                    control,
                    CB_ADDSTRING,
                    None,
                    Some(LPARAM(value.as_ptr() as isize)),
                );
            }
            SendMessageW(control, CB_SETCURSEL, Some(WPARAM(selected)), None);
        }
    }
}

fn select_combo(hwnd: HWND, id: i32, selected: usize) {
    unsafe {
        if let Ok(control) = GetDlgItem(Some(hwnd), id) {
            if SendMessageW(control, CB_GETCURSEL, None, None).0 != selected as isize {
                SendMessageW(control, CB_SETCURSEL, Some(WPARAM(selected)), None);
            }
        }
    }
}

fn combo_index(hwnd: HWND, id: i32) -> usize {
    unsafe {
        GetDlgItem(Some(hwnd), id).map_or(0, |control| {
            SendMessageW(control, CB_GETCURSEL, None, None).0.max(0) as usize
        })
    }
}

fn checked(hwnd: HWND, id: i32) -> bool {
    unsafe {
        GetDlgItem(Some(hwnd), id)
            .is_ok_and(|control| SendMessageW(control, BM_GETCHECK, None, None).0 != 0)
    }
}

fn check(hwnd: HWND, id: i32, value: bool) {
    unsafe {
        if let Ok(control) = GetDlgItem(Some(hwnd), id) {
            SendMessageW(control, BM_SETCHECK, Some(WPARAM(usize::from(value))), None);
        }
    }
}

fn refresh_targets(hwnd: HWND, state: &State) {
    let monitors = state.monitors.borrow();
    let target = state.target.borrow();
    let mut labels = vec!["全部屏幕".to_string()];
    labels.extend(monitors.iter().map(Monitor::label));
    let selected = match &*target {
        Target::All => 0,
        Target::Monitor(id) => monitors
            .iter()
            .position(|monitor| &monitor.id == id)
            .map_or(0, |index| index + 1),
    };
    let labels: Vec<_> = labels.iter().map(String::as_str).collect();
    set_combo(hwnd, TARGET, &labels, selected);
}

fn image_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| {
            ["jpg", "jpeg", "png", "bmp"]
                .iter()
                .any(|ext| value.eq_ignore_ascii_case(ext))
        })
}

fn folder_draft(hwnd: HWND) -> FolderSource {
    FolderSource {
        path: text(hwnd, FOLDER_PATH).trim().to_string(),
        recursive: checked(hwnd, RECURSIVE),
        sort: match combo_index(hwnd, SORT) {
            1 => FolderSort::Modified,
            2 => FolderSort::Size,
            _ => FolderSort::Name,
        },
        include_hidden: checked(hwnd, INCLUDE_HIDDEN),
    }
}

fn render(hwnd: HWND, state: &State) {
    let settings = state.settings.borrow();
    let Some(settings) = settings.as_ref() else {
        return;
    };
    let target = state.target.borrow().clone();
    let assignment = match &target {
        Target::All => None,
        Target::Monitor(id) => settings
            .monitor_assignments
            .iter()
            .find(|item| &item.id == id),
    };
    let rotation = assignment.and_then(|item| item.rotation.as_ref());
    let global = matches!(target, Target::All);
    let slide = &settings.slideshow;
    let paths = if global {
        slide.paths.as_slice()
    } else {
        rotation.map_or(&[][..], |item| item.paths.as_slice())
    };
    let folder = if global {
        slide.folder.as_ref()
    } else {
        rotation.and_then(|item| item.folder.as_ref())
    };
    let interval = if global {
        Some(slide.interval_seconds)
    } else {
        rotation.and_then(|item| item.interval_seconds)
    };
    let random = if global {
        slide.random_order
    } else {
        rotation.is_some_and(|item| item.random_order)
    };
    let running = if global {
        slide.running
    } else {
        rotation.is_some_and(|item| item.running)
    };
    let last = if global {
        slide.last_path.as_deref()
    } else {
        rotation.and_then(|item| item.last_path.as_deref())
    };
    // The caller supplies actual playback occupancy for the selected target.
    let video = state.video.get();
    let current = if video {
        None
    } else if global {
        settings
            .current_media
            .as_ref()
            .filter(|media| media.kind == MediaKind::Image)
            .map(|media| media.path.as_str())
    } else {
        last
    };
    let active_scope = matches!(
        (&target, slide.scope),
        (Target::All, SlideshowScope::AllScreens)
            | (Target::Monitor(_), SlideshowScope::PerMonitor)
    );
    state.running.set(running);
    let playing = running && active_scope && !video;
    if state.playing.replace(playing) != playing {
        set_text(hwnd, PLAY, if playing { "轮播中" } else { "开始轮播" });
    }
    let options = ViewOptions {
        target: target.clone(),
        interval,
        random,
        folder: folder.cloned(),
    };
    if state.options.borrow().as_ref() != Some(&options) {
        set_text(
            hwnd,
            INTERVAL,
            &interval.map(|value| value.to_string()).unwrap_or_default(),
        );
        check(hwnd, RANDOM, random);
        check(hwnd, INHERIT_INTERVAL, !global && interval.is_none());
        select_combo(hwnd, SOURCE, usize::from(folder.is_some()));
        set_text(
            hwnd,
            FOLDER_PATH,
            folder.map_or("", |item| item.path.as_str()),
        );
        check(hwnd, RECURSIVE, folder.is_some_and(|item| item.recursive));
        check(
            hwnd,
            INCLUDE_HIDDEN,
            folder.is_some_and(|item| item.include_hidden),
        );
        select_combo(
            hwnd,
            SORT,
            match folder.map(|item| item.sort).unwrap_or_default() {
                FolderSort::Name => 0,
                FolderSort::Modified => 1,
                FolderSort::Size => 2,
            },
        );
        state.options.replace(Some(options));
    }
    select_combo(
        hwnd,
        SCOPE,
        usize::from(slide.scope == SlideshowScope::PerMonitor),
    );
    let now = Instant::now();
    let recheck = now >= state.next_check.get();
    if recheck {
        state.next_check.set(now + Duration::from_secs(2));
    }
    let sources = state.sources.borrow();
    let source = sources.iter().find(|source| source.target == target);
    state
        .scanning
        .set(folder.is_some() && source.is_some_and(|source| source.scanning));
    let display_paths = if folder.is_some() {
        source.map_or(&[][..], |source| source.paths.as_slice())
    } else {
        paths
    };
    let failures = state.failures.borrow();
    let empty = HashSet::new();
    let failures = failures
        .iter()
        .find(|view| view.target == target)
        .map_or(&empty, |view| &view.paths);
    replace_rows(
        hwnd,
        PLAYLIST,
        &state.playlist,
        display_paths
            .iter()
            .map(String::as_str)
            .filter(|path| image_path(path)),
        current,
        recheck,
        folder.is_some(),
        failures,
    );
    replace_rows(
        hwnd,
        RECENT,
        &state.recent,
        settings
            .recent_media
            .iter()
            .filter(|media| media.kind == MediaKind::Image && image_path(&media.path))
            .map(|media| media.path.as_str()),
        None,
        recheck,
        false,
        failures,
    );
    set_text(
        hwnd,
        ORDER_LABEL,
        if folder.is_some() {
            "文件夹图片（只读）"
        } else {
            "播放顺序"
        },
    );
    let source_status = if state.scanning.get() {
        "正在扫描图片…"
    } else if folder.is_some() {
        source.map_or(
            "选择文件夹后刷新列表；仅 JPG / JPEG / PNG / BMP 参与轮播。",
            |source| source.status.as_str(),
        )
    } else {
        "仅图片参与轮播；视频仍可在壁纸库中手动应用。"
    };
    set_text(hwnd, SOURCE_STATUS, source_status);
    let rows = state.playlist.borrow();
    let available = rows.iter().filter(|row| row.available).count();
    let label = if global {
        "全部屏幕"
    } else {
        "当前屏幕"
    };
    let phase = if !active_scope {
        "配置已保留，当前范围未启用此目标"
    } else if video {
        "视频壁纸中，图片轮播已挂起"
    } else if playing {
        "轮播中"
    } else {
        "已暂停"
    };
    let summary = format!(
        "{label} · {phase} · {available} 张可用 / {} 张失效 · 全局间隔 {} 秒",
        rows.len() - available,
        slide.interval_seconds
    );
    drop(rows);
    if *state.status.borrow() != summary {
        set_text(hwnd, STATUS, &summary);
        state.status.replace(summary);
    }
    update_controls(hwnd, state);
}

fn work_area(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info)
            .as_bool()
            .then_some(info.rcWork)
    }
}

fn position_initial_window(hwnd: HWND, dpi: u32) -> Result<()> {
    let mut initial = RECT {
        right: scale(830, dpi),
        bottom: scale(680, dpi),
        ..Default::default()
    };
    unsafe {
        AdjustWindowRectExForDpi(&mut initial, STYLE, false, EXTENDED, dpi)?;
        let mut width = initial.right - initial.left;
        let mut height = initial.bottom - initial.top;
        let (x, y, position_flags) = if let Some(bounds) = work_area(hwnd) {
            let available_width = bounds.right - bounds.left;
            let available_height = bounds.bottom - bounds.top;
            width = width.min(available_width);
            height = height.min(available_height);
            (
                bounds.left + (available_width - width) / 2,
                bounds.top + (available_height - height) / 2,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        } else {
            (0, 0, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE)
        };
        SetWindowPos(hwnd, None, x, y, width, height, position_flags)
    }
}

fn layout(hwnd: HWND, dpi: u32) {
    unsafe {
        let mut rect = RECT::default();
        if GetClientRect(hwnd, &mut rect).is_err() || rect.bottom == 0 {
            return;
        }
        let width = rect.right * 96 / dpi as i32;
        let height = rect.bottom * 96 / dpi as i32;
        let side = (width / 3).clamp(216, 300);
        let side_x = width - 24 - side;
        let list_height = (height - 388).max(60);
        let line = height - 108;
        let footer = height - 58;
        let positions = [
            (TITLE, 24, 16, width - 48, 38),
            (STATUS, 24, 58, width - 48, 24),
            (TARGET_LABEL, 24, 97, 46, 24),
            (TARGET, 74, 91, side_x - 94, 250),
            (SCOPE_LABEL, side_x, 97, 78, 24),
            (SCOPE, side_x + 82, 91, side - 82, 180),
            (SOURCE_LABEL, 24, 139, 46, 24),
            (SOURCE, 74, 133, 136, 150),
            (FOLDER_PATH, 220, 133, width - 472, 29),
            (CHOOSE_FOLDER, width - 244, 131, 126, 34),
            (REFRESH_FOLDER, width - 110, 131, 86, 34),
            (RECURSIVE, 74, 171, 138, 30),
            (SORT, 220, 171, 192, 180),
            (INCLUDE_HIDDEN, 428, 171, 146, 30),
            (SOURCE_STATUS, 24, 210, width - 48, 24),
            (ORDER_LABEL, 24, 241, 200, 23),
            (PLAYLIST, 24, 268, side_x - 44, list_height),
            (ADD_FILES, 24, line, 102, 36),
            (MOVE_UP, 134, line, 58, 36),
            (MOVE_DOWN, 200, line, 58, 36),
            (REMOVE, 266, line, 64, 36),
            (RECENT_LABEL, side_x, 241, side, 23),
            (RECENT, side_x, 268, side, list_height),
            (ADD_RECENT, side_x, line, 112, 36),
            (INTERVAL_LABEL, 24, footer + 9, 82, 28),
            (INTERVAL, 108, footer + 5, 64, 29),
            (INHERIT_INTERVAL, 180, footer + 5, 102, 34),
            (RANDOM, 286, footer + 5, 94, 34),
            (SAVE, 388, footer, 64, 38),
            (PAUSE, width - 262, footer, 64, 38),
            (NEXT, width - 190, footer, 70, 38),
            (PLAY, width - 112, footer, 88, 38),
        ];
        for (id, x, y, width, height) in positions {
            if let Ok(control) = GetDlgItem(Some(hwnd), id) {
                let _ = SetWindowPos(
                    control,
                    None,
                    scale(x, dpi),
                    scale(y, dpi),
                    scale(width, dpi),
                    scale(height, dpi),
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
        }
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

fn scale(value: i32, dpi: u32) -> i32 {
    (value * dpi as i32 + 48) / 96
}

fn font(dpi: u32, size: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -scale(size, dpi),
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

fn set_control_font(hwnd: HWND, id: i32, font: HFONT) {
    unsafe {
        if let Ok(control) = GetDlgItem(Some(hwnd), id) {
            SendMessageW(
                control,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );
        }
    }
}

fn name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

fn set_text(hwnd: HWND, id: i32, value: &str) {
    if text(hwnd, id) == value {
        return;
    }
    unsafe {
        if let Ok(control) = GetDlgItem(Some(hwnd), id) {
            let text = wide(value);
            let _ = SetWindowTextW(control, PCWSTR(text.as_ptr()));
            let _ = InvalidateRect(Some(control), None, true);
        }
    }
}

fn text(hwnd: HWND, id: i32) -> String {
    unsafe {
        let Ok(control) = GetDlgItem(Some(hwnd), id) else {
            return String::new();
        };
        let mut text = vec![0; GetWindowTextLengthW(control).max(0) as usize + 1];
        let length = GetWindowTextW(control, &mut text).max(0) as usize;
        String::from_utf16_lossy(&text[..length])
    }
}

fn media_row(
    path: &str,
    index: usize,
    numbered: bool,
    current: bool,
    availability: MediaAvailability,
    failed: bool,
) -> Row {
    let prefix = if numbered {
        format!("{:02}   ", index + 1)
    } else {
        String::new()
    };
    let mut status = Vec::new();
    if current {
        status.push("当前");
    }
    match availability {
        MediaAvailability::Ok => {}
        MediaAvailability::Missing => status.push("文件缺失"),
        MediaAvailability::Unsupported => status.push("不支持的格式"),
        MediaAvailability::DecodeFailed => status.push("无法解码"),
        MediaAvailability::AccessDenied => status.push("无访问权限"),
        MediaAvailability::IoError => status.push("无法读取文件"),
        MediaAvailability::Changed => status.push("文件已变化"),
    }
    if failed {
        status.push("解码/应用失败");
    }
    let status = if status.is_empty() {
        String::new()
    } else {
        format!("{}  ·  ", status.join(" / "))
    };
    Row {
        path: path.to_string(),
        label: format!("{prefix}{status}{}", name(path)),
        available: availability == MediaAvailability::Ok && !failed,
        availability,
        failed,
        current,
    }
}

fn replace_rows<'a>(
    hwnd: HWND,
    id: i32,
    rows: &RefCell<Vec<Row>>,
    paths: impl Iterator<Item = &'a str> + Clone,
    current: Option<&str>,
    check: bool,
    snapshot: bool,
    failures: &HashSet<String>,
) {
    let Ok(list) = (unsafe { GetDlgItem(Some(hwnd), id) }) else {
        return;
    };
    let old = rows.borrow();
    if !check
        && paths.clone().eq(old.iter().map(|row| row.path.as_str()))
        && old.iter().all(|row| {
            row.current == current.is_some_and(|active| active.eq_ignore_ascii_case(&row.path))
                && row.failed == failures.contains(&row.path.to_ascii_lowercase())
        })
    {
        return;
    }
    let next: Vec<_> = paths
        .enumerate()
        .map(|(index, path)| {
            let failed = failures.contains(&path.to_ascii_lowercase());
            // Trust a folder worker snapshot; only runtime failures need fresh native preflight.
            // Manual rows retain the periodic metadata-only availability check.
            let availability = old
                .get(index)
                .filter(|row| row.path == path && !check && row.failed == failed)
                .map_or_else(
                    || {
                        if snapshot && !failed {
                            MediaAvailability::Ok
                        } else {
                            media_status::availability(Path::new(path))
                        }
                    },
                    |row| row.availability,
                );
            media_row(
                path,
                index,
                id == PLAYLIST,
                current.is_some_and(|active| active.eq_ignore_ascii_case(path)),
                availability,
                failed,
            )
        })
        .collect();
    if next == *old {
        return;
    }
    let selected: Vec<_> = selected_indices(list)
        .into_iter()
        .filter_map(|index| old.get(index).map(|row| row.path.clone()))
        .collect();
    let top = unsafe { SendMessageW(list, LB_GETTOPINDEX, None, None).0 };
    drop(old);

    // Owner-draw callbacks access the model synchronously while the list is updated.
    let labels: Vec<_> = next.iter().map(|row| wide(&row.label)).collect();
    let selection: Vec<_> = next
        .iter()
        .enumerate()
        .filter(|(_, row)| selected.contains(&row.path))
        .map(|(index, _)| index)
        .collect();
    rows.replace(next);
    unsafe {
        SendMessageW(list, WM_SETREDRAW, Some(WPARAM(0)), None);
        SendMessageW(list, LB_RESETCONTENT, None, None);
        for label in &labels {
            SendMessageW(
                list,
                LB_ADDSTRING,
                None,
                Some(LPARAM(label.as_ptr() as isize)),
            );
        }
        SendMessageW(
            list,
            LB_SETTOPINDEX,
            Some(WPARAM(top.max(0) as usize)),
            None,
        );
        for index in selection {
            SendMessageW(
                list,
                LB_SETSEL,
                Some(WPARAM(1)),
                Some(LPARAM(index as isize)),
            );
            SendMessageW(list, LB_SETCARETINDEX, Some(WPARAM(index)), None);
        }
        SendMessageW(list, WM_SETREDRAW, Some(WPARAM(1)), None);
        let _ = InvalidateRect(Some(list), None, true);
    }
}

fn selected_indices(list: HWND) -> Vec<usize> {
    unsafe {
        let count = SendMessageW(list, LB_GETSELCOUNT, None, None).0;
        if count <= 0 {
            return Vec::new();
        }
        let mut indices = vec![0i32; count as usize];
        let read = SendMessageW(
            list,
            LB_GETSELITEMS,
            Some(WPARAM(indices.len())),
            Some(LPARAM(indices.as_mut_ptr() as isize)),
        )
        .0;
        indices
            .into_iter()
            .take(read.max(0) as usize)
            .map(|i| i as usize)
            .collect()
    }
}

fn selections(hwnd: HWND, id: i32) -> Vec<usize> {
    unsafe { GetDlgItem(Some(hwnd), id).map_or_else(|_| Vec::new(), selected_indices) }
}

fn enabled(hwnd: HWND, id: i32, value: bool) {
    unsafe {
        if let Ok(control) = GetDlgItem(Some(hwnd), id) {
            if IsWindowEnabled(control).as_bool() != value {
                let _ = EnableWindow(control, value);
                let _ = InvalidateRect(Some(control), None, true);
            }
        }
    }
}

fn update_controls(hwnd: HWND, state: &State) {
    let selected = selections(hwnd, PLAYLIST);
    let count = state.playlist.borrow().len();
    let single = selected.first().copied().filter(|_| selected.len() == 1);
    let has_available = state.playlist.borrow().iter().any(|row| row.available);
    let folder = combo_index(hwnd, SOURCE) == 1;
    let global = matches!(*state.target.borrow(), Target::All);
    enabled(
        hwnd,
        MOVE_UP,
        !folder && single.is_some_and(|index| index > 0),
    );
    enabled(
        hwnd,
        MOVE_DOWN,
        !folder && single.is_some_and(|index| index + 1 < count),
    );
    enabled(hwnd, REMOVE, !folder && !selected.is_empty());
    enabled(hwnd, ADD_FILES, !folder);
    enabled(
        hwnd,
        ADD_RECENT,
        !folder && !picked(hwnd, RECENT, &state.recent, true).is_empty(),
    );
    for id in [FOLDER_PATH, CHOOSE_FOLDER, RECURSIVE, SORT, INCLUDE_HIDDEN] {
        enabled(hwnd, id, folder);
    }
    enabled(hwnd, REFRESH_FOLDER, folder && !state.scanning.get());
    enabled(hwnd, INHERIT_INTERVAL, !global);
    enabled(hwnd, INTERVAL, global || !checked(hwnd, INHERIT_INTERVAL));
    enabled(
        hwnd,
        PLAY,
        (has_available || folder) && !state.playing.get(),
    );
    enabled(hwnd, PAUSE, state.running.get());
    enabled(hwnd, NEXT, has_available);
}

fn push_edit(hwnd: HWND, state: &State, edit: TargetEdit) {
    let _ = hwnd;
    state.post(Action::Edit {
        target: state.target.borrow().clone(),
        edit,
    });
}

fn picked(hwnd: HWND, id: i32, rows: &RefCell<Vec<Row>>, available_only: bool) -> Vec<String> {
    let selected = selections(hwnd, id);
    let rows = rows.borrow();
    selected
        .into_iter()
        .filter_map(|index| rows.get(index))
        .filter(|row| !available_only || row.available)
        .map(|row| row.path.clone())
        .collect()
}

fn command(hwnd: HWND, state: &State, value: usize) {
    let id = (value & 0xffff) as i32;
    let notice = ((value >> 16) & 0xffff) as u32;
    if notice == CBN_SELCHANGE {
        match id {
            TARGET => {
                let target = combo_index(hwnd, TARGET)
                    .checked_sub(1)
                    .and_then(|index| {
                        state
                            .monitors
                            .borrow()
                            .get(index)
                            .map(|monitor| Target::Monitor(monitor.id.clone()))
                    })
                    .unwrap_or(Target::All);
                state.target.replace(target);
                state.options.replace(None);
                state.next_check.set(Instant::now());
                render(hwnd, state);
            }
            SCOPE => state.post(Action::SetScope(if combo_index(hwnd, SCOPE) == 0 {
                SlideshowScope::AllScreens
            } else {
                SlideshowScope::PerMonitor
            })),
            SOURCE => {
                let source = (combo_index(hwnd, SOURCE) == 1).then(|| folder_draft(hwnd));
                push_edit(hwnd, state, TargetEdit::SetSource(source));
                update_controls(hwnd, state);
            }
            SORT => push_edit(hwnd, state, TargetEdit::SetSource(Some(folder_draft(hwnd)))),
            _ => {}
        }
        return;
    }
    if notice == LBN_SELCHANGE && matches!(id, PLAYLIST | RECENT) {
        update_controls(hwnd, state);
        return;
    }
    if notice != BN_CLICKED {
        return;
    }
    if id == 2 {
        state.post(Action::Close);
        return;
    }
    if id == INHERIT_INTERVAL {
        if checked(hwnd, INHERIT_INTERVAL) {
            set_text(hwnd, INTERVAL, "");
        }
        update_controls(hwnd, state);
        return;
    }
    if matches!(id, RECURSIVE | INCLUDE_HIDDEN) {
        push_edit(hwnd, state, TargetEdit::SetSource(Some(folder_draft(hwnd))));
        return;
    }
    let folder = combo_index(hwnd, SOURCE) == 1;
    let edit = match id {
        CHOOSE_FOLDER => Some(TargetEdit::ChooseFolder {
            source: folder_draft(hwnd),
        }),
        REFRESH_FOLDER => Some(TargetEdit::RefreshFolder {
            source: folder_draft(hwnd),
        }),
        ADD_FILES if !folder => Some(TargetEdit::AddFiles),
        ADD_RECENT if !folder => {
            let paths = picked(hwnd, RECENT, &state.recent, true);
            (!paths.is_empty()).then_some(TargetEdit::AddRecent(paths))
        }
        REMOVE if !folder => {
            let paths = picked(hwnd, PLAYLIST, &state.playlist, false);
            (!paths.is_empty()).then_some(TargetEdit::RemoveSlides(paths))
        }
        MOVE_UP | MOVE_DOWN if !folder => {
            let paths = picked(hwnd, PLAYLIST, &state.playlist, false);
            (paths.len() == 1).then(|| TargetEdit::MoveSlide {
                path: paths[0].clone(),
                direction: if id == MOVE_UP {
                    Direction::Up
                } else {
                    Direction::Down
                },
            })
        }
        SAVE | PLAY => Some(TargetEdit::Configure {
            interval: text(hwnd, INTERVAL),
            inherit_interval: !matches!(*state.target.borrow(), Target::All)
                && (checked(hwnd, INHERIT_INTERVAL) || text(hwnd, INTERVAL).trim().is_empty()),
            random: checked(hwnd, RANDOM),
            start: id == PLAY,
            folder: folder.then(|| folder_draft(hwnd)),
        }),
        PAUSE => Some(TargetEdit::Pause),
        NEXT => Some(TargetEdit::Next),
        _ => None,
    };
    if let Some(edit) = edit {
        if state.targeted.get() || matches!(id, CHOOSE_FOLDER | REFRESH_FOLDER) {
            push_edit(hwnd, state, edit);
        } else {
            let legacy = match edit {
                TargetEdit::AddFiles => Some(Action::AddFiles),
                TargetEdit::AddRecent(paths) => Some(Action::AddRecent(paths)),
                TargetEdit::RemoveSlides(paths) => Some(Action::RemoveSlides(paths)),
                TargetEdit::MoveSlide { path, direction } => {
                    Some(Action::MoveSlide { path, direction })
                }
                TargetEdit::Configure {
                    interval,
                    random,
                    start,
                    ..
                } => Some(Action::Configure {
                    interval,
                    random,
                    start,
                }),
                TargetEdit::Pause => Some(Action::Pause),
                TargetEdit::Next => Some(Action::Next),
                _ => None,
            };
            if let Some(action) = legacy {
                state.post(action);
            }
        }
    }
}

fn fill(dc: HDC, rect: &RECT, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

fn draw_control(state: &State, item: &DRAWITEMSTRUCT) -> bool {
    let id = item.CtlID as i32;
    if !matches!(id, PLAYLIST | RECENT | PLAY) {
        return false;
    }
    let mut bounds = item.rcItem;
    let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
    let selected = item.itemState.0 & ODS_SELECTED.0 != 0;
    let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
    let (label, bg, fg, align) = if id == PLAY {
        let title = if state.playing.get() {
            "轮播中"
        } else {
            "开始轮播"
        };
        let color = if disabled {
            BORDER
        } else if selected {
            COLORREF(0x00495008)
        } else {
            ACCENT
        };
        (
            title.to_string(),
            color,
            if disabled { MUTED } else { PANEL },
            DT_CENTER,
        )
    } else {
        let rows = if id == PLAYLIST {
            state.playlist.borrow()
        } else {
            state.recent.borrow()
        };
        let Some(row) = rows.get(item.itemID as usize) else {
            return true;
        };
        let background = if selected || row.current {
            SELECTED
        } else {
            PANEL
        };
        let text = if !row.available {
            MUTED
        } else if row.current {
            ACCENT
        } else {
            TEXT
        };
        (row.label.clone(), background, text, DT_LEFT)
    };
    fill(item.hDC, &bounds, bg);
    let inset = scale(10, state.dpi.get());
    bounds.left += inset;
    bounds.right -= inset;
    unsafe {
        let old = SelectObject(item.hDC, state.body.get().into());
        SetBkMode(item.hDC, TRANSPARENT);
        SetTextColor(item.hDC, fg);
        DrawTextW(
            item.hDC,
            &mut label.encode_utf16().collect::<Vec<_>>(),
            &mut bounds,
            align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(item.hDC, old);
        if focused {
            let mut focus = item.rcItem;
            focus.left += 3;
            focus.top += 3;
            focus.right -= 3;
            focus.bottom -= 3;
            let _ = DrawFocusRect(item.hDC, &focus);
        }
    }
    true
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const State };
    let Some(state) = (unsafe { ptr.as_ref() }) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_COMMAND => {
            command(hwnd, state, wparam.0);
            LRESULT(0)
        }
        WM_CLOSE => {
            state.post(Action::Close);
            LRESULT(0)
        }
        WM_SIZE => {
            layout(hwnd, state.dpi.get());
            LRESULT(0)
        }
        WM_GETMINMAXINFO => unsafe {
            let info = &mut *(lparam.0 as *mut MINMAXINFO);
            let dpi = state.dpi.get();
            let mut rect = RECT {
                right: scale(MIN_WIDTH, dpi),
                bottom: scale(MIN_HEIGHT, dpi),
                ..Default::default()
            };
            let _ = AdjustWindowRectExForDpi(&mut rect, STYLE, false, EXTENDED, dpi);
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            if let Some(bounds) = work_area(hwnd) {
                info.ptMinTrackSize.x = width.min(bounds.right - bounds.left);
                info.ptMinTrackSize.y = height.min(bounds.bottom - bounds.top);
            } else {
                info.ptMinTrackSize.x = width;
                info.ptMinTrackSize.y = height;
            }
            LRESULT(0)
        },
        WM_DPICHANGED => unsafe {
            let dpi = (wparam.0 as u16 as u32).max(96);
            state.update_fonts(hwnd, dpi);
            for id in [PLAYLIST, RECENT] {
                if let Ok(list) = GetDlgItem(Some(hwnd), id) {
                    SendMessageW(
                        list,
                        LB_SETITEMHEIGHT,
                        None,
                        Some(LPARAM(scale(36, dpi) as isize)),
                    );
                }
            }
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
        WM_MEASUREITEM => unsafe {
            let measure = &mut *(lparam.0 as *mut windows::Win32::UI::Controls::MEASUREITEMSTRUCT);
            measure.itemHeight = scale(36, state.dpi.get()) as u32;
            LRESULT(1)
        },
        WM_DRAWITEM if unsafe { draw_control(state, &*(lparam.0 as *const DRAWITEMSTRUCT)) } => {
            LRESULT(1)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => unsafe {
            let dc = HDC(wparam.0 as _);
            let id = GetDlgCtrlID(HWND(lparam.0 as _));
            SetTextColor(dc, if id == STATUS { MUTED } else { TEXT });
            if msg == WM_CTLCOLORSTATIC {
                SetBkMode(dc, TRANSPARENT);
                LRESULT(state.canvas.0 as isize)
            } else {
                SetBkColor(dc, PANEL);
                LRESULT(state.panel.0 as isize)
            }
        },
        WM_ERASEBKGND => unsafe {
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            FillRect(HDC(wparam.0 as _), &rect, state.canvas);
            LRESULT(1)
        },
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
