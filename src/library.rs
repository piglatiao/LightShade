use crate::config::{MediaEntry, Settings};
use std::path::Path;
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow},
            WindowsAndMessaging::*,
        },
    },
    core::{Error, PCWSTR, Result, w},
};
const CLASS: PCWSTR = w!("LightShade.Library");
const RECENT: i32 = 400;
const PLAYLIST: i32 = 401;
const INTERVAL: i32 = 402;
const RANDOM: i32 = 403;

pub enum Action {
    Use(String),
    RemoveRecent(Vec<String>),
    ClearRecent,
    AddFiles,
    AddRecent(Vec<String>),
    RemoveSlides(Vec<String>),
    Configure {
        interval: String,
        random: bool,
        start: bool,
    },
    Pause,
    Next,
    Close,
    MonitorVideo(Option<String>),
    MonitorImage {
        target: Option<String>,
        choose: bool,
    },
}
pub struct Window {
    hwnd: HWND,
    state: Box<State>,
}
struct State {
    owner: HWND,
    recent: Vec<MediaEntry>,
    slides: Vec<String>,
    actions: Vec<Action>,
    font: HFONT,
    dpi: u32,
    availability: Vec<bool>,
    monitors: Vec<crate::monitors::Monitor>,
}
impl Drop for State {
    fn drop(&mut self) {
        unsafe {
            if !self.font.is_invalid() {
                let _ = DeleteObject(self.font.into());
            }
        }
    }
}
impl Window {
    pub fn open(owner: HWND, settings: &Settings) -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hbrBackground: GetSysColorBrush(COLOR_WINDOW),
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(Error::from_thread());
            }
            let hwnd = CreateWindowExW(
                WS_EX_CONTROLPARENT,
                CLASS,
                w!("LightShade · 最近使用与轮播"),
                WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                940,
                580,
                Some(owner),
                None,
                Some(instance),
                None,
            )?;
            let dpi = GetDpiForWindow(hwnd).max(96);
            let state = Box::new(State {
                owner,
                recent: Vec::new(),
                slides: Vec::new(),
                actions: Vec::new(),
                font: font(dpi),
                dpi,
                availability: Vec::new(),
                monitors: Vec::new(),
            });
            let mut window = Self { hwnd, state };
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                std::ptr::from_mut(&mut *window.state) as isize,
            );
            for (id, class, text, style, rect) in controls() {
                let scale = |n| (n * dpi as i32 + 48) / 96;
                let text = wide(text);
                let control = CreateWindowExW(
                    if id == RECENT || id == PLAYLIST || id == INTERVAL {
                        WS_EX_CLIENTEDGE
                    } else {
                        WINDOW_EX_STYLE::default()
                    },
                    class,
                    PCWSTR(text.as_ptr()),
                    WS_CHILD | WS_VISIBLE | style,
                    scale(rect.0),
                    scale(rect.1),
                    scale(rect.2),
                    scale(rect.3),
                    Some(hwnd),
                    Some(HMENU(id as *mut _)),
                    Some(instance),
                    None,
                )?;
                SendMessageW(
                    control,
                    WM_SETFONT,
                    Some(WPARAM(window.state.font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
            let interval = wide(&settings.slideshow.interval_seconds.to_string());
            SetWindowTextW(GetDlgItem(Some(hwnd), INTERVAL)?, PCWSTR(interval.as_ptr()))?;
            SendMessageW(
                GetDlgItem(Some(hwnd), RANDOM)?,
                BM_SETCHECK,
                Some(WPARAM(usize::from(settings.slideshow.random_order))),
                None,
            );
            window.refresh_monitors();
            window.refresh(settings, false);
            window.resize_for_dpi(dpi)?;
            window.show();
            Ok(window)
        }
    }
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }
    pub fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
        }
    }
    pub fn refresh_monitors(&mut self) {
        unsafe {
            if let Ok(list) = GetDlgItem(Some(self.hwnd), 414) {
                let index = SendMessageW(list, LB_GETCURSEL, None, None).0;
                let previous = usize::try_from(index)
                    .ok()
                    .and_then(|i| self.state.monitors.get(i))
                    .map(|m| m.id.clone());
                self.state.monitors = crate::monitors::enumerate().unwrap_or_default();
                SendMessageW(list, LB_RESETCONTENT, None, None);
                for monitor in &self.state.monitors {
                    let label = wide(&monitor.label());
                    SendMessageW(
                        list,
                        LB_ADDSTRING,
                        None,
                        Some(LPARAM(label.as_ptr() as isize)),
                    );
                }
                let index = previous
                    .and_then(|id| self.state.monitors.iter().position(|m| m.id == id))
                    .unwrap_or(0);
                if !self.state.monitors.is_empty() {
                    SendMessageW(list, LB_SETCURSEL, Some(WPARAM(index)), None);
                }
            }
        }
    }
    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.state.actions)
    }
    pub fn refresh(&mut self, settings: &Settings, video: bool) {
        let availability: Vec<_> = settings
            .recent_media
            .iter()
            .map(|item| Path::new(&item.path).is_file())
            .chain(
                settings
                    .slideshow
                    .paths
                    .iter()
                    .map(|path| Path::new(path).is_file()),
            )
            .collect();
        let changed = availability != self.state.availability;
        self.state.availability = availability;
        if changed || self.state.recent != settings.recent_media {
            self.state.recent = settings.recent_media.clone();
            set_list(
                self.hwnd,
                RECENT,
                self.state.recent.iter().map(|item| item.path.as_str()),
            );
        }
        if changed || self.state.slides != settings.slideshow.paths {
            self.state.slides = settings.slideshow.paths.clone();
            set_list(
                self.hwnd,
                PLAYLIST,
                self.state.slides.iter().map(String::as_str),
            );
        }
        let status = if settings.slideshow.running && video {
            "视频播放期间暂停轮播，点击“开始”恢复图片。"
        } else if settings.slideshow.running {
            "轮播正在运行；失效图片会自动跳过。"
        } else {
            "轮播已暂停。手动更换图片会暂停轮播。"
        };
        unsafe {
            if let Ok(label) = GetDlgItem(Some(self.hwnd), 404) {
                let current = settings
                    .slideshow
                    .last_path
                    .as_deref()
                    .and_then(|path| Path::new(path).file_name())
                    .map_or(String::new(), |name| {
                        format!(" 当前项：{}", name.to_string_lossy())
                    });
                let text = wide(&format!("{status}{current}"));
                let _ = SetWindowTextW(label, PCWSTR(text.as_ptr()));
            }
        }
    }
    fn resize_for_dpi(&self, dpi: u32) -> Result<()> {
        let mut rect = RECT {
            right: (912 * dpi / 96) as i32,
            bottom: (660 * dpi / 96) as i32,
            ..Default::default()
        };
        unsafe {
            AdjustWindowRectExForDpi(
                &mut rect,
                WS_CAPTION | WS_SYSMENU,
                false,
                WS_EX_CONTROLPARENT,
                dpi,
            )?;
            SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        }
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
fn controls() -> Vec<(
    i32,
    PCWSTR,
    &'static str,
    WINDOW_STYLE,
    (i32, i32, i32, i32),
)> {
    let button = WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32);
    let list = WS_TABSTOP
        | WS_VSCROLL
        | WS_HSCROLL
        | WINDOW_STYLE((LBS_EXTENDEDSEL | LBS_HASSTRINGS | LBS_NOINTEGRALHEIGHT) as u32);
    vec![
        (
            410,
            w!("STATIC"),
            "最近使用（最多 20 项）",
            WINDOW_STYLE::default(),
            (24, 20, 410, 28),
        ),
        (
            411,
            w!("STATIC"),
            "图片轮播清单",
            WINDOW_STYLE::default(),
            (468, 20, 420, 28),
        ),
        (RECENT, w!("LISTBOX"), "", list, (24, 58, 420, 290)),
        (PLAYLIST, w!("LISTBOX"), "", list, (468, 58, 420, 290)),
        (501, w!("BUTTON"), "使用选中项", button, (24, 362, 120, 34)),
        (502, w!("BUTTON"), "移除记录", button, (154, 362, 110, 34)),
        (503, w!("BUTTON"), "清空记录", button, (274, 362, 110, 34)),
        (504, w!("BUTTON"), "添加图片…", button, (468, 362, 126, 34)),
        (
            505,
            w!("BUTTON"),
            "从最近加入 →",
            button,
            (604, 362, 140, 34),
        ),
        (506, w!("BUTTON"), "移除选中项", button, (754, 362, 134, 34)),
        (
            412,
            w!("STATIC"),
            "间隔（5–86400 秒）",
            WINDOW_STYLE::default(),
            (24, 420, 170, 28),
        ),
        (
            INTERVAL,
            w!("EDIT"),
            "300",
            WS_TABSTOP | WINDOW_STYLE(ES_NUMBER as u32),
            (196, 420, 84, 28),
        ),
        (
            RANDOM,
            w!("BUTTON"),
            "随机顺序",
            WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            (298, 420, 122, 28),
        ),
        (507, w!("BUTTON"), "保存间隔", button, (468, 414, 96, 34)),
        (508, w!("BUTTON"), "开始", button, (574, 414, 96, 34)),
        (509, w!("BUTTON"), "暂停", button, (680, 414, 96, 34)),
        (510, w!("BUTTON"), "下一张", button, (786, 414, 102, 34)),
        (
            404,
            w!("STATIC"),
            "",
            WINDOW_STYLE::default(),
            (24, 466, 864, 24),
        ),
        (
            413,
            w!("STATIC"),
            "可按 Ctrl / Shift 多选；移除和清空只修改列表，不删除原文件。",
            WINDOW_STYLE::default(),
            (24, 500, 864, 24),
        ),
        (
            415,
            w!("STATIC"),
            "已连接的显示器",
            WINDOW_STYLE::default(),
            (24, 546, 864, 26),
        ),
        (
            414,
            w!("LISTBOX"),
            "",
            WS_VSCROLL | WINDOW_STYLE(LBS_NOINTEGRALHEIGHT as u32),
            (24, 580, 864, 86),
        ),
        (
            520,
            w!("BUTTON"),
            "为此屏幕选图…",
            button,
            (24, 680, 180, 34),
        ),
        (
            521,
            w!("BUTTON"),
            "编辑此屏幕图片…",
            button,
            (218, 680, 180, 34),
        ),
        (
            522,
            w!("BUTTON"),
            "为全部屏幕选图…",
            button,
            (412, 680, 180, 34),
        ),
        (523, w!("BUTTON"), "本屏视频…", button, (606, 680, 136, 34)),
        (
            524,
            w!("BUTTON"),
            "全部屏视频…",
            button,
            (752, 680, 136, 34),
        ),
    ]
    .into_iter()
    .map(|(id, class, text, style, (x, y, w, h))| {
        (
            id,
            class,
            text,
            style,
            (
                x,
                if y >= 350 { y - 70 } else { y },
                w,
                if id == RECENT || id == PLAYLIST {
                    220
                } else {
                    h
                },
            ),
        )
    })
    .collect()
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
fn font(dpi: u32) -> HFONT {
    unsafe {
        CreateFontW(
            -((14 * dpi / 96) as i32),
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
            0,
            w!("Microsoft YaHei UI"),
        )
    }
}
fn set_list<'a>(hwnd: HWND, id: i32, paths: impl Iterator<Item = &'a str>) {
    unsafe {
        if let Ok(list) = GetDlgItem(Some(hwnd), id) {
            SendMessageW(list, WM_SETREDRAW, Some(WPARAM(0)), None);
            SendMessageW(list, LB_RESETCONTENT, None, None);
            for path in paths {
                let label = wide(&format!(
                    "{}{}",
                    if Path::new(path).is_file() {
                        ""
                    } else {
                        "[不可用] "
                    },
                    path
                ));
                SendMessageW(
                    list,
                    LB_ADDSTRING,
                    None,
                    Some(LPARAM(label.as_ptr() as isize)),
                );
            }
            SendMessageW(list, LB_SETHORIZONTALEXTENT, Some(WPARAM(3000)), None);
            SendMessageW(list, WM_SETREDRAW, Some(WPARAM(1)), None);
            let _ = InvalidateRect(Some(list), None, true);
        }
    }
}
fn selected(hwnd: HWND, id: i32) -> Vec<usize> {
    unsafe {
        let Ok(list) = GetDlgItem(Some(hwnd), id) else {
            return Vec::new();
        };
        let count = SendMessageW(list, LB_GETSELCOUNT, None, None).0;
        if count <= 0 {
            return Vec::new();
        }
        let mut indices = vec![0i32; count as usize];
        let count = SendMessageW(
            list,
            LB_GETSELITEMS,
            Some(WPARAM(indices.len())),
            Some(LPARAM(indices.as_mut_ptr() as isize)),
        )
        .0;
        indices
            .into_iter()
            .take(count.max(0) as usize)
            .map(|i| i as usize)
            .collect()
    }
}
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State };
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    match msg {
        WM_COMMAND if (wparam.0 >> 16) == BN_CLICKED as usize => {
            let state = unsafe { &mut *ptr };
            let action = match wparam.0 & 0xffff {
                501 | 502 | 505 => {
                    let paths: Vec<_> = selected(hwnd, RECENT)
                        .iter()
                        .filter_map(|&i| state.recent.get(i))
                        .map(|r| r.path.clone())
                        .collect();
                    match wparam.0 & 0xffff {
                        501 => paths.first().cloned().map(Action::Use),
                        502 => Some(Action::RemoveRecent(paths)),
                        _ => Some(Action::AddRecent(paths)),
                    }
                }
                520..=524 => {
                    let selected = unsafe {
                        GetDlgItem(Some(hwnd), 414)
                            .ok()
                            .map_or(-1, |list| SendMessageW(list, LB_GETCURSEL, None, None).0)
                    };
                    let target = if matches!(wparam.0 & 0xffff, 522 | 524) {
                        None
                    } else {
                        let Some(monitor) = usize::try_from(selected)
                            .ok()
                            .and_then(|i| state.monitors.get(i))
                        else {
                            return LRESULT(0);
                        };
                        Some(monitor.id.clone())
                    };
                    if matches!(wparam.0 & 0xffff, 523 | 524) {
                        Some(Action::MonitorVideo(target))
                    } else {
                        Some(Action::MonitorImage {
                            target,
                            choose: wparam.0 & 0xffff != 521,
                        })
                    }
                }
                503 => Some(Action::ClearRecent),
                504 => Some(Action::AddFiles),
                506 => Some(Action::RemoveSlides(
                    selected(hwnd, PLAYLIST)
                        .iter()
                        .filter_map(|&i| state.slides.get(i))
                        .cloned()
                        .collect(),
                )),
                507 | 508 => unsafe {
                    let mut text = [0u16; 32];
                    let length = GetDlgItem(Some(hwnd), INTERVAL)
                        .ok()
                        .map_or(0, |edit| GetWindowTextW(edit, &mut text))
                        as usize;
                    let random = GetDlgItem(Some(hwnd), RANDOM).ok().is_some_and(|control| {
                        SendMessageW(control, BM_GETCHECK, None, None).0 != 0
                    });
                    Some(Action::Configure {
                        interval: String::from_utf16_lossy(&text[..length]),
                        random,
                        start: wparam.0 & 0xffff == 508,
                    })
                },
                509 => Some(Action::Pause),
                510 => Some(Action::Next),
                2 => Some(Action::Close),
                _ => None,
            };
            if let Some(action) = action {
                state.actions.push(action);
                unsafe {
                    let _ = PostMessageW(
                        Some(state.owner),
                        crate::LIBRARY_MESSAGE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let state = unsafe { &mut *ptr };
            state.actions.push(Action::Close);
            unsafe {
                let _ = PostMessageW(
                    Some(state.owner),
                    crate::LIBRARY_MESSAGE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            LRESULT(0)
        }
        WM_CTLCOLORBTN | WM_CTLCOLORSTATIC => unsafe {
            let dc = HDC(wparam.0 as _);
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, COLORREF(0x00222222));
            LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
        },
        WM_DPICHANGED => unsafe {
            let state = &mut *ptr;
            state.dpi = wparam.0 as u16 as u32;
            let old = state.font;
            state.font = font(state.dpi);
            for (id, _, _, _, rect) in controls() {
                if let Ok(child) = GetDlgItem(Some(hwnd), id) {
                    let scale = |n| (n * state.dpi as i32 + 48) / 96;
                    SendMessageW(
                        child,
                        WM_SETFONT,
                        Some(WPARAM(state.font.0 as usize)),
                        Some(LPARAM(1)),
                    );
                    let _ = SetWindowPos(
                        child,
                        None,
                        scale(rect.0),
                        scale(rect.1),
                        scale(rect.2),
                        scale(rect.3),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            if !old.is_invalid() {
                let _ = DeleteObject(old.into());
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
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
