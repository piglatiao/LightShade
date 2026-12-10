use crate::config::{MediaKind, Settings, SlideshowSettings};
use std::{
    cell::{Cell, RefCell},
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
const MIN_WIDTH: i32 = 740;
const MIN_HEIGHT: i32 = 414;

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

pub enum Action {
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
    current: bool,
}

struct State {
    owner: HWND,
    playlist: RefCell<Vec<Row>>,
    recent: RefCell<Vec<Row>>,
    actions: RefCell<Vec<Action>>,
    status: RefCell<String>,
    playing: Cell<bool>,
    running: Cell<bool>,
    options: Cell<Option<(u64, bool)>>,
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
            options: Cell::new(None),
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

    pub fn refresh(&mut self, settings: &Settings, video: bool) {
        let state = &self.state;
        let slide = &settings.slideshow;
        let current = if video {
            None
        } else {
            settings
                .current_media
                .as_ref()
                .filter(|media| media.kind == MediaKind::Image)
                .map(|media| media.path.as_str())
        };
        let now = Instant::now();
        let check = now >= state.next_check.get();
        if check {
            state.next_check.set(now + Duration::from_secs(2));
        }
        replace_rows(
            self.hwnd,
            PLAYLIST,
            &state.playlist,
            slide.paths.iter().map(String::as_str),
            current,
            check,
        );
        replace_rows(
            self.hwnd,
            RECENT,
            &state.recent,
            settings
                .recent_media
                .iter()
                .filter(|media| media.kind == MediaKind::Image)
                .map(|media| media.path.as_str()),
            None,
            check,
        );

        let playing = slide.running && !video;
        state.running.set(slide.running);
        if state.playing.replace(playing) != playing {
            set_text(self.hwnd, PLAY, if playing { "轮播中" } else { "开始轮播" });
        }
        let options = (slide.interval_seconds, slide.random_order);
        if state.options.replace(Some(options)) != Some(options) {
            set_text(self.hwnd, INTERVAL, &options.0.to_string());
            if let Ok(toggle) = unsafe { GetDlgItem(Some(self.hwnd), RANDOM) } {
                unsafe {
                    SendMessageW(
                        toggle,
                        BM_SETCHECK,
                        Some(WPARAM(usize::from(options.1))),
                        None,
                    );
                }
            }
        }
        let rows = state.playlist.borrow();
        let active = rows.iter().find(|row| row.current);
        let summary = if rows.is_empty() {
            "添加图片后即可开始轮播。".to_string()
        } else if video {
            "当前使用视频壁纸 · 开始轮播可切回图片".to_string()
        } else if let Some(item) = active {
            format!(
                "{} · 当前图片 {}",
                if playing { "播放中" } else { "已暂停" },
                name(&item.path)
            )
        } else if let Some(last) = slide.last_path.as_deref() {
            format!(
                "{} · 上次轮播 {}",
                if playing { "播放中" } else { "已暂停" },
                name(last)
            )
        } else {
            (if playing {
                "轮播已开启"
            } else {
                "轮播已暂停"
            })
            .to_string()
        };
        drop(rows);
        if *state.status.borrow() != summary {
            set_text(self.hwnd, STATUS, &summary);
            state.status.replace(summary);
        }
        update_controls(self.hwnd, state);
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

fn controls() -> [Control; 18] {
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
    [
        label(TITLE, w!("图片轮播"), WINDOW_STYLE(0)),
        label(STATUS, w!(""), WINDOW_STYLE(0)),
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
        bottom: scale(550, dpi),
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
        let list_height = (height - 236).max(80);
        let line = height - 108;
        let footer = height - 58;
        let positions = [
            (TITLE, 24, 20, width - 48, 38),
            (STATUS, 24, 63, width - 48, 24),
            (ORDER_LABEL, 24, 104, 140, 23),
            (PLAYLIST, 24, 131, side_x - 44, list_height),
            (ADD_FILES, 24, line, 102, 36),
            (MOVE_UP, 134, line, 58, 36),
            (MOVE_DOWN, 200, line, 58, 36),
            (REMOVE, 266, line, 64, 36),
            (RECENT_LABEL, side_x, 104, side, 23),
            (RECENT, side_x, 131, side, list_height),
            (ADD_RECENT, side_x, line, 112, 36),
            (INTERVAL_LABEL, 24, footer + 9, 82, 28),
            (INTERVAL, 108, footer + 5, 64, 29),
            (RANDOM, 185, footer + 5, 94, 34),
            (SAVE, 286, footer, 64, 38),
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
        let mut text = [0; 48];
        let length = GetWindowTextW(control, &mut text).max(0) as usize;
        String::from_utf16_lossy(&text[..length])
    }
}

fn replace_rows<'a>(
    hwnd: HWND,
    id: i32,
    rows: &RefCell<Vec<Row>>,
    paths: impl Iterator<Item = &'a str> + Clone,
    current: Option<&str>,
    check: bool,
) {
    let Ok(list) = (unsafe { GetDlgItem(Some(hwnd), id) }) else {
        return;
    };
    let old = rows.borrow();
    if !check
        && paths.clone().eq(old.iter().map(|row| row.path.as_str()))
        && old.iter().all(|row| {
            row.current == current.is_some_and(|active| active.eq_ignore_ascii_case(&row.path))
        })
    {
        return;
    }
    let next: Vec<_> = paths
        .enumerate()
        .map(|(index, path)| {
            let available = old
                .get(index)
                .filter(|row| row.path == path && !check)
                .map_or_else(|| Path::new(path).is_file(), |row| row.available);
            let current = current.is_some_and(|active| active.eq_ignore_ascii_case(path));
            let prefix = if id == PLAYLIST {
                format!("{:02}   ", index + 1)
            } else {
                String::new()
            };
            let state = if current && !available {
                "当前 / 文件缺失  ·  "
            } else if current {
                "当前  ·  "
            } else if !available {
                "文件缺失  ·  "
            } else {
                ""
            };
            Row {
                path: path.to_string(),
                label: format!("{prefix}{state}{}", name(path)),
                available,
                current,
            }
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
    let selection = selections(hwnd, PLAYLIST);
    let count = state.playlist.borrow().len();
    let movable = |direction: Direction| match &selection[..] {
        [index] => direction.destination(*index, count).is_some(),
        _ => false,
    };
    enabled(hwnd, MOVE_UP, movable(Direction::Up));
    enabled(hwnd, MOVE_DOWN, movable(Direction::Down));
    enabled(hwnd, REMOVE, !selection.is_empty());
    let recent_available = selections(hwnd, RECENT).into_iter().any(|index| {
        state
            .recent
            .borrow()
            .get(index)
            .is_some_and(|row| row.available)
    });
    enabled(hwnd, ADD_RECENT, recent_available);
    let playable = state.playlist.borrow().iter().any(|row| row.available);
    enabled(hwnd, PLAY, playable && !state.playing.get());
    enabled(hwnd, PAUSE, state.running.get());
    enabled(hwnd, NEXT, playable);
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

fn action(hwnd: HWND, state: &State, id: i32) -> Option<Action> {
    Some(match id {
        ADD_FILES => Action::AddFiles,
        REMOVE => Action::RemoveSlides(picked(hwnd, PLAYLIST, &state.playlist, false)),
        ADD_RECENT => Action::AddRecent(picked(hwnd, RECENT, &state.recent, true)),
        MOVE_UP | MOVE_DOWN => {
            let paths = picked(hwnd, PLAYLIST, &state.playlist, false);
            let [path] = paths.as_slice() else {
                return None;
            };
            Action::MoveSlide {
                path: path.clone(),
                direction: if id == MOVE_UP {
                    Direction::Up
                } else {
                    Direction::Down
                },
            }
        }
        SAVE | PLAY => {
            let random = unsafe {
                GetDlgItem(Some(hwnd), RANDOM)
                    .is_ok_and(|toggle| SendMessageW(toggle, BM_GETCHECK, None, None).0 != 0)
            };
            Action::Configure {
                interval: text(hwnd, INTERVAL),
                random,
                start: id == PLAY,
            }
        }
        PAUSE => Action::Pause,
        NEXT => Action::Next,
        2 => Action::Close,
        _ => return None,
    })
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
            let id = (wparam.0 & 0xffff) as i32;
            let code = (wparam.0 >> 16) as u32;
            if matches!(id, PLAYLIST | RECENT) && code == LBN_SELCHANGE {
                update_controls(hwnd, state);
            } else if code == BN_CLICKED
                && let Some(action) = action(hwnd, state, id)
            {
                state.post(action);
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_slides_keeps_the_current_image_and_respects_edges() {
        let mut settings = SlideshowSettings {
            paths: vec!["A.jpg".into(), "B.png".into(), "C.bmp".into()],
            current_index: 1,
            last_path: Some("B.png".into()),
            ..SlideshowSettings::default()
        };
        assert!(move_slide(&mut settings, "C.bmp", Direction::Up));
        assert_eq!(settings.paths, ["A.jpg", "C.bmp", "B.png"]);
        assert_eq!(settings.current_index, 2);
        assert_eq!(settings.last_path.as_deref(), Some("B.png"));
        assert!(!move_slide(&mut settings, "B.png", Direction::Down));
        assert!(!move_slide(&mut settings, "A.jpg", Direction::Up));
        assert!(!move_slide(&mut settings, "missing.jpg", Direction::Up));
        assert!(move_slide(&mut settings, "B.png", Direction::Up));
        assert_eq!(settings.paths, ["A.jpg", "B.png", "C.bmp"]);
        assert_eq!(settings.current_index, 1);
    }
}
