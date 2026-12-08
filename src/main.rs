#![windows_subsystem = "windows"]

mod cache;
mod config;
mod crop;
mod crop_geometry;
mod desktop;
mod image_assignment;
mod launch;
mod library;
mod monitors;
mod picture;
mod playback_state;
mod settings_update;
mod slideshow;
mod startup;
mod video;
mod video_events;
mod video_group;
mod wallpaper;

use std::cell::Cell;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use desktop::DesktopWindow;
use picture::Picture;
use video::{VIDEO_ENDED, VIDEO_ERROR, VIDEO_READY};
use video_group::Playback;
use windows::Win32::{
    Foundation::*,
    Graphics::{
        Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        Gdi::{
            CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_BACKGROUND, COLOR_WINDOW, CreateFontW,
            DEFAULT_CHARSET, DEFAULT_PITCH, DeleteObject, GetSysColor, GetSysColorBrush, HGDIOBJ,
            OUT_DEFAULT_PRECIS, UpdateWindow,
        },
    },
    System::{
        Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
        LibraryLoader::GetModuleHandleW,
        Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
        RemoteDesktop::{
            NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
            WTSUnRegisterSessionNotification,
        },
        Threading::CreateMutexW,
    },
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
            SetProcessDpiAwarenessContext,
        },
        Shell::{Common::COMDLG_FILTERSPEC, *},
        WindowsAndMessaging::*,
    },
};
use windows::core::{BOOL, Error, HRESULT, PCWSTR, Result, w};

const WINDOW_CLASS: PCWSTR = w!("LightShade.Control.2B2703D7");
const SETTINGS_CLASS: PCWSTR = w!("LightShade.Settings.2B2703D7");
const APP_NAME: PCWSTR = w!("LightShade");
const TRAY_MESSAGE: u32 = WM_APP + 1;
const CHOOSE_MESSAGE: u32 = WM_APP + 2;
const FOREGROUND_MESSAGE: u32 = WM_APP + 3;
const SETTINGS_MODE_MESSAGE: u32 = WM_APP + 4;
const CROP_COMPLETE_MESSAGE: u32 = WM_APP + 5;
const LIBRARY_MESSAGE: u32 = WM_APP + 6;
const SLIDESHOW_TIMER: usize = 3;
const TRAY_KEY_SELECT: u32 = NIN_SELECT | 1;
const TRAY_ICON_ID: u32 = 1;
const PICTURE_TIMER: usize = 1;
const VIDEO_TIMER: usize = 2;
const PICTURE_POLL_MS: u32 = 250;
const PICTURE_HANDOFF_GRACE: Duration = Duration::from_millis(750);
const PICTURE_MAX_LIFETIME: Duration = Duration::from_secs(12);

#[derive(Clone, Copy)]
struct Pending {
    choose: bool,
    menu_at: Option<POINT>,
    refresh: bool,
    shell_changed: bool,
    display_changed: bool,
    picture_timer: bool,
    video_timer: bool,
    slideshow_timer: bool,
    library_action: bool,
    image_mode: Option<usize>,
    crop_complete: Option<(usize, HWND)>,
}

impl Pending {
    const EMPTY: Self = Self {
        choose: false,
        menu_at: None,
        refresh: false,
        shell_changed: false,
        display_changed: false,
        picture_timer: false,
        video_timer: false,
        slideshow_timer: false,
        library_action: false,
        image_mode: None,
        crop_complete: None,
    };
}

thread_local! {
    static VIDEO_EVENTS: std::cell::RefCell<video_events::Queue> = const { std::cell::RefCell::new(video_events::Queue::new()) };
    static FORWARDED: std::cell::RefCell<Vec<launch::Command>> = const { std::cell::RefCell::new(Vec::new()) };
    static PENDING: Cell<Pending> = const { Cell::new(Pending::EMPTY) };
    static LOCKED: Cell<bool> = const { Cell::new(false) };
    static OWNER: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    static TRAY_MENU_BLOCKED: Cell<bool> = const { Cell::new(false) };
}

fn pending(update: impl FnOnce(&mut Pending)) {
    PENDING.with(|slot| {
        let mut events = slot.get();
        update(&mut events);
        slot.set(events);
    });
}

extern "system" fn owner_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_COPYDATA => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let data = unsafe {
                &*(lparam.0 as *const windows::Win32::System::DataExchange::COPYDATASTRUCT)
            };
            if data.dwData != launch::TAG
                || data.cbData as usize > launch::MAX_BYTES
                || data.cbData == 0
                || data.lpData.is_null()
            {
                return LRESULT(0);
            }
            let bytes = unsafe {
                std::slice::from_raw_parts(data.lpData as *const u8, data.cbData as usize)
            };
            let Some(command) = launch::decode(bytes) else {
                return LRESULT(0);
            };
            let accepted = FORWARDED.with(|queue| {
                let mut queue = queue.borrow_mut();
                if queue.len() >= 32 {
                    return false;
                }
                queue.push(command);
                true
            });
            if accepted {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
                }
                return LRESULT(1);
            }
            return LRESULT(0);
        }
        TRAY_MESSAGE => match lparam.0 as u32 & 0xffff {
            WM_CONTEXTMENU if !TRAY_MENU_BLOCKED.get() => unsafe {
                let mut point = POINT::default();
                let _ = GetCursorPos(&mut point);
                pending(|events| events.menu_at = Some(point));
                // A sent Shell callback can run while GetMessageW is still waiting for a queued message.
                let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            },
            NIN_SELECT | TRAY_KEY_SELECT | WM_LBUTTONDBLCLK => {
                pending(|events| events.choose = true)
            }
            _ => {}
        },
        CHOOSE_MESSAGE => pending(|events| events.choose = true),
        FOREGROUND_MESSAGE => pending(|events| events.refresh = true),
        SETTINGS_MODE_MESSAGE => pending(|events| events.image_mode = Some(wparam.0)),
        LIBRARY_MESSAGE => pending(|events| events.library_action = true),
        WM_TIMER if wparam.0 == SLIDESHOW_TIMER => pending(|events| events.slideshow_timer = true),
        CROP_COMPLETE_MESSAGE => {
            pending(|events| events.crop_complete = Some((wparam.0, HWND(lparam.0 as _))))
        }
        VIDEO_ERROR => VIDEO_EVENTS.with(|queue| {
            queue
                .borrow_mut()
                .push(video_events::Event::Failed(wparam.0, lparam.0 as i32))
        }),
        VIDEO_READY => VIDEO_EVENTS.with(|queue| {
            queue
                .borrow_mut()
                .push(video_events::Event::Ready(wparam.0))
        }),
        VIDEO_ENDED => VIDEO_EVENTS.with(|queue| {
            queue
                .borrow_mut()
                .push(video_events::Event::Ended(wparam.0))
        }),
        WM_DISPLAYCHANGE => pending(|events| events.display_changed = true),
        WM_POWERBROADCAST
            if matches!(
                wparam.0 as u32,
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND | PBT_APMRESUMECRITICAL
            ) =>
        {
            pending(|events| {
                events.display_changed = true;
                events.refresh = true;
            })
        }
        WM_TIMER if wparam.0 == PICTURE_TIMER => pending(|events| events.picture_timer = true),
        WM_TIMER if wparam.0 == VIDEO_TIMER => pending(|events| events.video_timer = true),
        WM_CLOSE => unsafe {
            let _ = EndMenu();
            PostQuitMessage(0);
        },
        WM_WTSSESSION_CHANGE => match wparam.0 as u32 {
            WTS_SESSION_LOCK | WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT => {
                LOCKED.set(true);
                pending(|events| events.refresh = true);
            }
            WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => {
                LOCKED.set(false);
                pending(|events| events.refresh = true);
            }
            _ => {}
        },
        _ if msg != 0 && msg == TASKBAR_CREATED.get() => {
            pending(|events| events.shell_changed = true);
        }
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}

extern "system" fn window_event(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if event == EVENT_OBJECT_LOCATIONCHANGE
        && (object != OBJID_WINDOW.0 || child != 0 || hwnd != unsafe { GetForegroundWindow() })
    {
        return;
    }
    unsafe {
        let _ = PostMessageW(Some(OWNER.get()), FOREGROUND_MESSAGE, WPARAM(0), LPARAM(0));
    }
}

struct Controller(HWND);

impl Controller {
    fn new(icon: HICON) -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(owner_proc),
                hInstance: instance,
                hIcon: icon,
                lpszClassName: WINDOW_CLASS,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return Err(Error::from_thread());
            }
            TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                WINDOW_CLASS,
                APP_NAME,
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )?;
            OWNER.set(hwnd);
            Ok(Self(hwnd))
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

struct Notifications {
    owner: HWND,
    foreground: HWINEVENTHOOK,
    geometry: HWINEVENTHOOK,
}

impl Notifications {
    fn new(owner: HWND) -> Self {
        unsafe {
            let _ = WTSRegisterSessionNotification(owner, NOTIFY_FOR_THIS_SESSION);
            let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
            let foreground = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(window_event),
                0,
                0,
                flags,
            );
            let geometry = SetWinEventHook(
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
                None,
                Some(window_event),
                0,
                0,
                flags,
            );
            Self {
                owner,
                foreground,
                geometry,
            }
        }
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWinEvent(self.geometry);
            let _ = UnhookWinEvent(self.foreground);
            let _ = WTSUnRegisterSessionNotification(self.owner);
        }
    }
}

struct Tray(NOTIFYICONDATAW);

struct BrandIcon(HICON);

impl Drop for BrandIcon {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyIcon(self.0);
        }
    }
}

fn load_brand_icon() -> Result<BrandIcon> {
    const ICO: &[u8] = include_bytes!("../assets/lightshade.ico");
    let count = u16::from_le_bytes(ICO[4..6].try_into().unwrap()) as usize;
    let entries_end = 6 + count * 16;
    let entry = ICO[6..entries_end]
        .chunks_exact(16)
        .find(|entry| entry[0] == 32 && entry[1] == 32)
        .ok_or_else(|| Error::new(E_FAIL, "LightShade 图标资源无效。"))?;
    let bytes = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
    let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
    let icon_data = ICO
        .get(offset..offset.checked_add(bytes).unwrap_or(usize::MAX))
        .ok_or_else(|| Error::new(E_FAIL, "LightShade 图标资源无效。"))?;
    unsafe {
        Ok(BrandIcon(CreateIconFromResourceEx(
            icon_data,
            true,
            0x0003_0000,
            32,
            32,
            LR_DEFAULTCOLOR,
        )?))
    }
}

impl Tray {
    fn new(hwnd: HWND, icon: HICON) -> Result<Self> {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: TRAY_MESSAGE,
            hIcon: icon,
            ..Default::default()
        };
        for (slot, code_unit) in data.szTip.iter_mut().zip("LightShade".encode_utf16()) {
            *slot = code_unit;
        }
        let mut tray = Self(data);
        tray.add()?;
        Ok(tray)
    }

    fn add(&mut self) -> Result<()> {
        unsafe {
            Shell_NotifyIconW(NIM_ADD, &self.0).ok()?;
            self.0.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &self.0).ok()?;
        }
        Ok(())
    }

    fn set_state(&mut self, state: playback_state::State) {
        let text = format!("LightShade · {}", state.text());
        let mut tip = [0u16; 128];
        for (out, code) in tip.iter_mut().take(127).zip(text.encode_utf16()) {
            *out = code;
        }
        if self.0.szTip != tip {
            self.0.szTip = tip;
            let flags = self.0.uFlags;
            self.0.uFlags = NIF_TIP;
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &self.0);
            }
            self.0.uFlags = flags;
        }
    }

    fn menu(
        &self,
        paused: Option<bool>,
        state: playback_state::State,
        fallback: POINT,
        settings: &config::Settings,
    ) -> Result<Action> {
        const CHOOSE: usize = 1;
        const TOGGLE: usize = 2;
        const SETTINGS: usize = 3;
        const EXIT: usize = 4;
        const LIBRARY: usize = 5;
        const NEXT: usize = 6;
        struct Menu(HMENU);
        impl Drop for Menu {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyMenu(self.0);
                }
            }
        }
        unsafe {
            let menu = Menu(CreatePopupMenu()?);
            AppendMenuW(menu.0, MF_STRING, CHOOSE, w!("更换壁纸…"))?;
            let recent = CreatePopupMenu()?;
            for (index, item) in settings.recent_media.iter().take(20).enumerate() {
                let available = Path::new(&item.path).is_file();
                let text: Vec<u16> = format!(
                    "{}{}",
                    if available { "" } else { "[不可用] " },
                    item.path.replace('&', "&&")
                )
                .encode_utf16()
                .chain([0])
                .collect();
                AppendMenuW(
                    recent,
                    if available {
                        MF_STRING
                    } else {
                        MF_STRING | MF_GRAYED
                    },
                    1000 + index,
                    PCWSTR(text.as_ptr()),
                )?;
            }
            if settings.recent_media.is_empty() {
                AppendMenuW(recent, MF_STRING | MF_GRAYED, 0, w!("暂无记录"))?;
            }
            AppendMenuW(menu.0, MF_POPUP, recent.0 as usize, w!("最近使用"))?;
            AppendMenuW(
                menu.0,
                if settings.slideshow.paths.is_empty() {
                    MF_STRING | MF_GRAYED
                } else {
                    MF_STRING
                },
                NEXT,
                w!("下一张图片"),
            )?;
            AppendMenuW(menu.0, MF_STRING, LIBRARY, w!("最近使用与轮播…"))?;
            let status: Vec<u16> = state.text().encode_utf16().chain([0]).collect();
            AppendMenuW(menu.0, MF_STRING | MF_GRAYED, 0, PCWSTR(status.as_ptr()))?;
            let toggle_text = if state == playback_state::State::Ended {
                w!("重新播放视频")
            } else if state == playback_state::State::Failed {
                w!("重试视频")
            } else if paused == Some(true) {
                w!("恢复视频")
            } else {
                w!("暂停视频")
            };
            let toggle_flags = if paused.is_some() {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            AppendMenuW(menu.0, toggle_flags, TOGGLE, toggle_text)?;
            AppendMenuW(menu.0, MF_SEPARATOR, 0, None)?;
            AppendMenuW(menu.0, MF_STRING, SETTINGS, w!("设置"))?;
            AppendMenuW(menu.0, MF_STRING, EXIT, w!("退出"))?;
            let icon = NOTIFYICONIDENTIFIER {
                cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
                hWnd: self.0.hWnd,
                uID: TRAY_ICON_ID,
                ..Default::default()
            };
            let placement = Shell_NotifyIconGetRect(&icon).ok().map(|rect| TPMPARAMS {
                cbSize: std::mem::size_of::<TPMPARAMS>() as u32,
                rcExclude: rect,
            });
            let point = placement.as_ref().map_or(fallback, |params| POINT {
                x: params.rcExclude.left + (params.rcExclude.right - params.rcExclude.left) / 2,
                y: params.rcExclude.top,
            });
            let _ = SetForegroundWindow(self.0.hWnd);
            TRAY_MENU_BLOCKED.set(true);
            let selected = TrackPopupMenuEx(
                menu.0,
                (TPM_RETURNCMD
                    | TPM_NONOTIFY
                    | TPM_RIGHTBUTTON
                    | TPM_NOANIMATION
                    | TPM_VERTICAL
                    | TPM_CENTERALIGN
                    | TPM_BOTTOMALIGN)
                    .0,
                point.x,
                point.y,
                self.0.hWnd,
                placement.as_ref().map(std::ptr::from_ref),
            );
            TRAY_MENU_BLOCKED.set(false);
            let _ = PostMessageW(Some(self.0.hWnd), WM_NULL, WPARAM(0), LPARAM(0));
            Ok(match selected.0 as usize {
                CHOOSE => Action::Choose,
                TOGGLE => Action::Toggle,
                SETTINGS => Action::Settings,
                EXIT => Action::Exit,
                LIBRARY => Action::Library,
                NEXT => Action::Next,
                id if (1000..1020).contains(&id) => Action::Recent(id - 1000),
                _ => Action::None,
            })
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.0);
        }
    }
}

enum Action {
    None,
    Choose,
    Toggle,
    Settings,
    Library,
    Next,
    Recent(usize),
    Exit,
}

fn choose_file(owner: HWND) -> Result<Option<PathBuf>> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetTitle(w!("选择桌面壁纸"))?;
        dialog.SetOptions(
            dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST,
        )?;
        dialog.SetFileTypes(&[
            COMDLG_FILTERSPEC {
                pszName: w!("壁纸文件"),
                pszSpec: w!("*.jpg;*.jpeg;*.png;*.bmp;*.mp4"),
            },
            COMDLG_FILTERSPEC {
                pszName: w!("图片"),
                pszSpec: w!("*.jpg;*.jpeg;*.png;*.bmp"),
            },
            COMDLG_FILTERSPEC {
                pszName: w!("视频 (MP4)"),
                pszSpec: w!("*.mp4"),
            },
        ])?;
        match dialog.Show(Some(owner)) {
            Err(error) if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => {
                return Ok(None);
            }
            result => result?,
        }
        let item = dialog.GetResult()?;
        let path = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let result = PathBuf::from(OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast()));
        Ok(Some(result))
    }
}

fn apply_picture(path: &Path, mode: &config::ImageDisplayMode) -> Result<()> {
    wallpaper::apply(path, mode)
}

thread_local! {
    static SETTINGS_WINDOW: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static SETTINGS_OWNER: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static SETTINGS_MODE: Cell<usize> = const { Cell::new(0) };
    static SETTINGS_STARTUP: Cell<bool> = const { Cell::new(false) };
    static SETTINGS_STARTUP_INFO: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static SETTINGS_LOOP: Cell<bool> = const { Cell::new(true) };
    static SETTINGS_MUTE: Cell<bool> = const { Cell::new(true) };
    static SETTINGS_FULLSCREEN: Cell<bool> = const { Cell::new(true) };
    static SETTINGS_LOCK: Cell<bool> = const { Cell::new(true) };
    static SETTINGS_DPI: Cell<u32> = const { Cell::new(96) };
    static SETTINGS_FONT: Cell<isize> = const { Cell::new(0) };
    static SETTINGS_HEADING_FONT: Cell<isize> = const { Cell::new(0) };
}

unsafe extern "system" fn settings_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CREATE => unsafe {
            let Ok(module) = GetModuleHandleW(PCWSTR::null()) else {
                return LRESULT(-1);
            };
            let instance = HINSTANCE(module.0);
            settings_fonts(GetDpiForWindow(hwnd).max(96));
            let _ = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("图片显示方式"),
                WS_CHILD | WS_VISIBLE,
                24,
                18,
                360,
                28,
                Some(hwnd),
                Some(HMENU(110 as *mut _)),
                Some(instance),
                None,
            );
            let _ = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("视频播放"),
                WS_CHILD | WS_VISIBLE,
                24,
                166,
                360,
                22,
                Some(hwnd),
                Some(HMENU(111 as *mut _)),
                Some(instance),
                None,
            );
            let _ = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!("手动裁剪…"),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                296,
                18,
                104,
                28,
                Some(hwnd),
                Some(HMENU(107 as *mut _)),
                Some(instance),
                None,
            );
            let options = [w!("跟随系统"), w!("填充"), w!("适应"), w!("拉伸")];
            for (index, label) in options.into_iter().enumerate() {
                let id = 101 + index;
                if let Ok(button) = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("BUTTON"),
                    label,
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_TABSTOP
                        | WINDOW_STYLE(BS_AUTORADIOBUTTON as u32)
                        | if index == 0 {
                            WS_GROUP
                        } else {
                            WINDOW_STYLE::default()
                        },
                    32 + (index % 2) as i32 * 180,
                    60 + (index / 2) as i32 * 42,
                    170,
                    32,
                    Some(hwnd),
                    Some(HMENU(id as *mut _)),
                    Some(instance),
                    None,
                ) {
                    if SETTINGS_MODE.get() == index {
                        let _ = SendMessageW(button, BM_SETCHECK, Some(WPARAM(1)), Some(LPARAM(0)));
                    }
                }
            }
            if let Ok(button) = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!("手动裁剪"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTORADIOBUTTON as u32),
                32,
                136,
                170,
                28,
                Some(hwnd),
                Some(HMENU(108 as *mut _)),
                Some(instance),
                None,
            ) {
                if SETTINGS_MODE.get() == 4 {
                    SendMessageW(button, BM_SETCHECK, Some(WPARAM(1)), Some(LPARAM(0)));
                }
            }
            let loop_check = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!("视频循环播放"),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                32,
                194,
                160,
                32,
                Some(hwnd),
                Some(HMENU(201 as *mut _)),
                Some(instance),
                None,
            );
            if let Ok(button) = loop_check {
                let _ = SendMessageW(
                    button,
                    BM_SETCHECK,
                    Some(WPARAM(u8::from(SETTINGS_LOOP.get()) as usize)),
                    Some(LPARAM(0)),
                );
            }
            let mute_check = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!("视频静音"),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                210,
                194,
                140,
                32,
                Some(hwnd),
                Some(HMENU(202 as *mut _)),
                Some(instance),
                None,
            );
            if let Ok(button) = mute_check {
                let _ = SendMessageW(
                    button,
                    BM_SETCHECK,
                    Some(WPARAM(u8::from(SETTINGS_MUTE.get()) as usize)),
                    Some(LPARAM(0)),
                );
            }
            let _ = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!("应用"),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                298,
                468,
                94,
                34,
                Some(hwnd),
                Some(HMENU(105 as *mut _)),
                Some(instance),
                None,
            );
            let _ = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!("取消"),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                194,
                468,
                94,
                34,
                Some(hwnd),
                Some(HMENU(106 as *mut _)),
                Some(instance),
                None,
            );
            for (id, label, x, checked) in [
                (203, w!("全屏时暂停"), 32, SETTINGS_FULLSCREEN.get()),
                (204, w!("锁屏时暂停"), 210, SETTINGS_LOCK.get()),
            ] {
                if let Ok(button) = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("BUTTON"),
                    label,
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                    x,
                    230,
                    170,
                    30,
                    Some(hwnd),
                    Some(HMENU(id as *mut _)),
                    Some(instance),
                    None,
                ) {
                    SendMessageW(
                        button,
                        BM_SETCHECK,
                        Some(WPARAM(usize::from(checked))),
                        None,
                    );
                }
            }
            for (id, label, y) in [
                (205, w!(""), 270),
                (206, w!("退出后视频停止，图片壁纸继续显示。"), 296),
            ] {
                let _ = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    label,
                    WS_CHILD | WS_VISIBLE,
                    24,
                    y,
                    384,
                    28,
                    Some(hwnd),
                    Some(HMENU(id as *mut _)),
                    Some(instance),
                    None,
                );
            }
            let _ = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!("最近与轮播…"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                24,
                468,
                150,
                34,
                Some(hwnd),
                Some(HMENU(109 as *mut _)),
                Some(instance),
                None,
            );
            if let Ok(button) = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!("登录 Windows 后自动启动"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                32,
                330,
                370,
                28,
                Some(hwnd),
                Some(HMENU(211 as *mut _)),
                Some(instance),
                None,
            ) {
                SendMessageW(
                    button,
                    BM_SETCHECK,
                    Some(WPARAM(usize::from(SETTINGS_STARTUP.get()))),
                    None,
                );
            }
            SETTINGS_STARTUP_INFO.with(|info| {
                let text: Vec<u16> = info.borrow().encode_utf16().chain([0]).collect();
                let _ = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    PCWSTR(text.as_ptr()),
                    WS_CHILD | WS_VISIBLE,
                    24,
                    364,
                    384,
                    38,
                    Some(hwnd),
                    Some(HMENU(212 as *mut _)),
                    Some(instance),
                    None,
                );
            });
            for (id, label, x) in [
                (213, w!("清理未使用缓存"), 24),
                (214, w!("重置应用设置…"), 220),
            ] {
                let _ = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("BUTTON"),
                    label,
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                    x,
                    414,
                    180,
                    34,
                    Some(hwnd),
                    Some(HMENU(id as *mut _)),
                    Some(instance),
                    None,
                );
            }
            let _ = EnumChildWindows(Some(hwnd), Some(style_settings_child), LPARAM(96));
            LRESULT(0)
        },
        WM_DPICHANGED => unsafe {
            let old_dpi = SETTINGS_DPI.get();
            let old_fonts = [SETTINGS_FONT.get(), SETTINGS_HEADING_FONT.get()];
            settings_fonts(wparam.0 as u16 as u32);
            let _ = EnumChildWindows(
                Some(hwnd),
                Some(style_settings_child),
                LPARAM(old_dpi as isize),
            );
            for font in old_fonts {
                if font != 0 {
                    let _ = DeleteObject(HGDIOBJ(font as _));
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
        WM_CTLCOLORBTN | WM_CTLCOLORSTATIC => unsafe {
            let hdc = windows::Win32::Graphics::Gdi::HDC(wparam.0 as _);
            let _ = windows::Win32::Graphics::Gdi::SetBkMode(
                hdc,
                windows::Win32::Graphics::Gdi::TRANSPARENT,
            );
            let _ = windows::Win32::Graphics::Gdi::SetTextColor(hdc, COLORREF(0x0022_2222));
            LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
        },
        WM_COMMAND => {
            if wparam.0 >> 16 != BN_CLICKED as usize {
                return LRESULT(0);
            }
            let id = match wparam.0 & 0xffff {
                1 => 105,
                2 => 106,
                id => id,
            };
            if (101..=104).contains(&id) {
                SETTINGS_MODE.set(id - 101);
            } else if id == 108 {
                SETTINGS_MODE.set(4);
            } else if id == 201 {
                SETTINGS_LOOP.set(!SETTINGS_LOOP.get());
            } else if id == 202 {
                SETTINGS_MUTE.set(!SETTINGS_MUTE.get());
            } else if id == 213 || id == 214 {
                unsafe {
                    let _ = PostMessageW(
                        Some(SETTINGS_OWNER.get()),
                        SETTINGS_MODE_MESSAGE,
                        WPARAM(if id == 213 { 1 << 15 } else { 1 << 16 }),
                        LPARAM(0),
                    );
                }
            } else if id == 211 {
                SETTINGS_STARTUP.set(!SETTINGS_STARTUP.get());
            } else if id == 203 {
                SETTINGS_FULLSCREEN.set(!SETTINGS_FULLSCREEN.get());
            } else if id == 204 {
                SETTINGS_LOCK.set(!SETTINGS_LOCK.get());
            } else if id == 105 {
                let flags = SETTINGS_MODE.get()
                    | (usize::from(SETTINGS_LOOP.get()) << 8)
                    | (usize::from(SETTINGS_MUTE.get()) << 9)
                    | (usize::from(SETTINGS_FULLSCREEN.get()) << 11)
                    | (usize::from(SETTINGS_LOCK.get()) << 12)
                    | (usize::from(SETTINGS_STARTUP.get()) << 14);
                unsafe {
                    let _ = PostMessageW(
                        Some(SETTINGS_OWNER.get()),
                        SETTINGS_MODE_MESSAGE,
                        WPARAM(flags),
                        LPARAM(0),
                    );
                    let _ = DestroyWindow(hwnd);
                }
            } else if id == 106 {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            } else if id == 109 {
                unsafe {
                    let _ = PostMessageW(
                        Some(SETTINGS_OWNER.get()),
                        SETTINGS_MODE_MESSAGE,
                        WPARAM(1 << 13),
                        LPARAM(0),
                    );
                    let _ = DestroyWindow(hwnd);
                }
            } else if id == 107 {
                unsafe {
                    let _ = PostMessageW(
                        Some(SETTINGS_OWNER.get()),
                        SETTINGS_MODE_MESSAGE,
                        WPARAM(1 << 10),
                        LPARAM(0),
                    );
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => unsafe {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        },
        WM_NCDESTROY => unsafe {
            SETTINGS_WINDOW.set(HWND::default());
            for handle in [SETTINGS_FONT.replace(0), SETTINGS_HEADING_FONT.replace(0)] {
                if handle != 0 {
                    let _ = DeleteObject(HGDIOBJ(handle as _));
                }
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

unsafe extern "system" fn style_settings_child(child: HWND, old_dpi: LPARAM) -> BOOL {
    unsafe {
        let mut bounds = RECT::default();
        if GetWindowRect(child, &mut bounds).is_ok()
            && let Ok(parent) = GetParent(child)
        {
            let mut point = POINT {
                x: bounds.left,
                y: bounds.top,
            };
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(parent, &mut point);
            let old = (old_dpi.0 as i32).max(1);
            let dpi = SETTINGS_DPI.get() as i32;
            let scale = |n: i32| (n * dpi + old / 2) / old;
            let _ = SetWindowPos(
                child,
                None,
                scale(point.x),
                scale(point.y),
                scale(bounds.right - bounds.left),
                scale(bounds.bottom - bounds.top),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        let id = GetDlgCtrlID(child);
        let font = if id == 110 || id == 111 {
            SETTINGS_HEADING_FONT.get()
        } else {
            SETTINGS_FONT.get()
        };
        if font != 0 {
            let _ = SendMessageW(
                child,
                WM_SETFONT,
                Some(WPARAM(font as usize)),
                Some(LPARAM(1)),
            );
        }
    }
    true.into()
}

fn settings_fonts(dpi: u32) {
    SETTINGS_DPI.set(dpi.max(96));
    unsafe {
        for (heading, points, weight) in [(false, 10, 400), (true, 11, 600)] {
            let font = CreateFontW(
                -((points * dpi as i32 + 36) / 72),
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
            );
            if heading {
                SETTINGS_HEADING_FONT.set(font.0 as isize)
            } else {
                SETTINGS_FONT.set(font.0 as isize)
            }
        }
    }
}

fn current_settings_window() -> Option<HWND> {
    let window = SETTINGS_WINDOW.get();
    (!window.is_invalid()).then_some(window)
}

fn open_settings_window(
    owner: HWND,
    mode: usize,
    video: &config::VideoSettings,
    startup_enabled: bool,
) -> Result<HWND> {
    unsafe {
        let module = GetModuleHandleW(PCWSTR::null())?;
        let instance = HINSTANCE(module.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(settings_proc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: SETTINGS_CLASS,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
        SETTINGS_OWNER.set(owner);
        SETTINGS_MODE.set(mode);
        SETTINGS_STARTUP.set(startup_enabled);
        SETTINGS_STARTUP_INFO.with(|slot| {
            *slot.borrow_mut() = startup::status()
                .map(|s| s.text().to_string())
                .unwrap_or_else(|e| format!("无法检查启动快捷方式：{e}"))
        });
        SETTINGS_LOOP.set(video.loop_playback);
        SETTINGS_MUTE.set(video.mute);
        SETTINGS_FULLSCREEN.set(video.pause_on_fullscreen);
        SETTINGS_LOCK.set(video.pause_on_lock);
        let window = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            SETTINGS_CLASS,
            w!("LightShade 设置"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            440,
            490,
            Some(owner),
            None,
            Some(instance),
            None,
        )?;
        SETTINGS_WINDOW.set(window);
        let dpi = GetDpiForWindow(window).max(96);
        let mut bounds = RECT {
            right: (424 * dpi / 96) as i32,
            bottom: (520 * dpi / 96) as i32,
            ..Default::default()
        };
        windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi(
            &mut bounds,
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            false,
            WS_EX_DLGMODALFRAME,
            dpi,
        )?;
        SetWindowPos(
            window,
            None,
            0,
            0,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )?;
        let _ = ShowWindow(window, SW_SHOW);
        let _ = UpdateWindow(window);
        Ok(window)
    }
}

fn desktop_setting(name: PCWSTR) -> Option<OsString> {
    let mut value = [0_u16; 1024];
    let mut bytes = size_of_val(&value) as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\Desktop"),
            name,
            RRF_RT_REG_SZ,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    let length = (bytes as usize / size_of::<u16>()).saturating_sub(1);
    (result == ERROR_SUCCESS && length < value.len()).then(|| OsString::from_wide(&value[..length]))
}

fn system_picture_matches(path: &Path) -> bool {
    desktop_setting(w!("Wallpaper"))
        .is_some_and(|setting| setting.eq_ignore_ascii_case(path.as_os_str()))
}

fn load_picture_preview(path: &Path) -> Option<Picture> {
    if unsafe { GetSystemMetrics(SM_CMONITORS) } != 1 {
        return None;
    }
    let style = desktop_setting(w!("WallpaperStyle"))?;
    let position = match style.to_str()? {
        "10" => DWPOS_FILL,
        "6" => DWPOS_FIT,
        "2" => DWPOS_STRETCH,
        _ => return None,
    };
    let (size, background) = unsafe {
        (
            (
                GetSystemMetrics(SM_CXSCREEN) as u32,
                GetSystemMetrics(SM_CYSCREEN) as u32,
            ),
            COLORREF(GetSysColor(COLOR_BACKGROUND)),
        )
    };
    Picture::load(path, size, position, background).ok()
}

fn show_notice(owner: HWND, message: &str) {
    let wide: Vec<u16> = message.encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(
            Some(owner),
            PCWSTR(wide.as_ptr()),
            APP_NAME,
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn show_error(owner: HWND, message: &str, error: &Error) {
    let wide: Vec<u16> = format!("{message}\n\n{error}")
        .encode_utf16()
        .chain([0])
        .collect();
    unsafe {
        MessageBoxW(
            Some(owner),
            PCWSTR(wide.as_ptr()),
            APP_NAME,
            MB_OK | MB_ICONERROR,
        );
    }
}

fn full_screen(owner: HWND) -> bool {
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground.is_invalid()
            || foreground == owner
            || foreground == GetShellWindow()
            || foreground == GetDesktopWindow()
            || IsIconic(foreground).as_bool()
        {
            return false;
        }
        let mut class = [0_u16; 32];
        let size = GetClassNameW(foreground, &mut class) as usize;
        if matches!(
            String::from_utf16_lossy(&class[..size]).as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            return false;
        }
        let mut cloaked = 0_u32;
        let _ = DwmGetWindowAttribute(
            foreground,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            4,
        );
        if cloaked != 0 {
            return false;
        }
        let mut rect = RECT::default();
        if DwmGetWindowAttribute(
            foreground,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
            && GetWindowRect(foreground, &mut rect).is_err()
        {
            return false;
        }
        let monitor = windows::Win32::Graphics::Gdi::MonitorFromRect(
            &rect,
            windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
        );
        let mut info = windows::Win32::Graphics::Gdi::MONITORINFO {
            cbSize: size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32,
            ..Default::default()
        };
        if !windows::Win32::Graphics::Gdi::GetMonitorInfoW(monitor, &mut info).as_bool() {
            return false;
        }
        rect.left <= info.rcMonitor.left
            && rect.top <= info.rcMonitor.top
            && rect.right >= info.rcMonitor.right
            && rect.bottom >= info.rcMonitor.bottom
    }
}

struct PendingVideo {
    playback: Playback,
    path: PathBuf,
    settings: config::Settings,
    started: Instant,
    restoring: bool,
}

struct PicturePreview {
    window: DesktopWindow,
    path: PathBuf,
    handoff_at: Option<Instant>,
    expires_at: Instant,
}

struct App {
    owner: HWND,
    settings: config::Settings,
    locations: Option<config::Paths>,
    crop_window: Option<crop::CropWindow>,
    library_window: Option<library::Window>,
    slide_clock: slideshow::Clock,
    random_seed: u64,
    video_path: Option<PathBuf>,
    playback: Option<Playback>,
    pending_video: Option<PendingVideo>,
    playback_fault: bool,
    needs_video_rebuild: bool,
    rebuild_attempts: u8,
    rebuild_after: Instant,
    picture_preview: Option<PicturePreview>,
    notifications: Option<Notifications>,
    paused: bool,
}

impl App {
    fn playback_state(&self) -> playback_state::State {
        use playback_state::State;
        if self.pending_video.is_some() {
            return State::Loading;
        }
        if self.video_path.is_none() {
            return State::Inactive;
        }
        if self.playback_fault {
            return State::Failed;
        }
        playback_state::state(
            self.paused,
            LOCKED.get(),
            full_screen(self.owner),
            self.playback.as_ref().is_some_and(|p| p.ended),
            &self.settings.video,
        )
    }

    fn stage_video(
        &mut self,
        path: PathBuf,
        candidate: config::Settings,
        restoring: bool,
    ) -> Result<()> {
        video::validate(&path)?;
        let connected = monitors::enumerate()?;
        let (playback, fallback) =
            Playback::new(self.owner, &path, &candidate.video, &connected, restoring)?;
        if unsafe { SetTimer(Some(self.owner), VIDEO_TIMER, 1000, None) } == 0 {
            return Err(Error::from_thread());
        }
        self.pending_video = Some(PendingVideo {
            playback,
            path,
            settings: candidate,
            started: Instant::now(),
            restoring,
        });
        self.notifications
            .get_or_insert_with(|| Notifications::new(self.owner));
        if fallback {
            show_error(
                self.owner,
                "视频显示器已断开，已回退到主屏。",
                &Error::new(E_FAIL, "原显示器设置已保留，重新连接后可自动恢复。"),
            );
        }
        Ok(())
    }

    fn update_playback(&mut self) -> Result<()> {
        if self.playback_fault {
            return Ok(());
        }
        let Some(path) = self.video_path.clone() else {
            return Ok(());
        };
        let should_pause = playback_state::state(
            self.paused,
            LOCKED.get(),
            full_screen(self.owner),
            self.playback.as_ref().is_some_and(|p| p.ended),
            &self.settings.video,
        )
        .should_pause();
        if let Some(playback) = &mut self.playback
            && playback.alive()
            && !self.needs_video_rebuild
        {
            if playback.ready && playback.paused != should_pause {
                playback.set_paused(should_pause)?;
                playback.paused = should_pause;
            }
            return Ok(());
        }
        if !self.playback_fault
            && self.pending_video.is_none()
            && Instant::now() >= self.rebuild_after
        {
            self.stage_video(path, self.settings.clone(), true)?;
            self.needs_video_rebuild = false;
            self.rebuild_attempts = 0;
        }
        Ok(())
    }

    fn update_or_pause(&mut self) {
        if let Err(error) = self.update_playback() {
            if self.needs_video_rebuild && self.rebuild_attempts < 5 {
                self.rebuild_attempts += 1;
                self.rebuild_after = Instant::now() + Duration::from_secs(2);
                return;
            }
            self.playback_fault = true;
            show_error(self.owner, "视频壁纸恢复失败。", &error);
        }
    }

    fn accept_video(&mut self, id: usize) {
        if !self
            .pending_video
            .as_ref()
            .is_some_and(|v| v.playback.contains(id))
        {
            return;
        }
        let was_ended = self.playback.as_ref().is_some_and(|p| p.ended);
        let result = (|| {
            let pending = self.pending_video.as_mut().unwrap();
            if !pending.playback.mark_ready(id)? {
                return Ok(None);
            }
            let manual = pending.restoring && self.paused;
            pending.playback.ended = pending.restoring && was_ended;
            let should_pause = playback_state::state(
                manual,
                LOCKED.get(),
                full_screen(self.owner),
                pending.playback.ended,
                &pending.settings.video,
            )
            .should_pause();
            pending.playback.set_paused(should_pause)?;
            pending.playback.show()?;
            Ok(Some(should_pause))
        })();
        match result {
            Ok(None) => {}
            Ok(Some(paused)) => {
                let mut candidate = self.pending_video.take().unwrap();
                candidate.playback.ready = true;
                candidate.playback.paused = paused;
                self.clear_picture_preview();
                self.playback = Some(candidate.playback);
                if !candidate.restoring {
                    self.paused = false;
                }
                self.playback_fault = false;
                self.needs_video_rebuild = false;
                self.rebuild_attempts = 0;
                self.video_path = Some(candidate.path.clone());
                // List edits made while this video was loading must survive the handoff.
                self.settings.video = candidate.settings.video;
                self.record_media(&candidate.path);
                self.save_settings();
            }
            Err(error) => self.video_error(id, error),
        }
    }

    fn video_error(&mut self, id: usize, error: Error) {
        if self
            .pending_video
            .as_ref()
            .is_some_and(|v| v.playback.contains(id))
        {
            let restoring = self.pending_video.take().unwrap().restoring;
            if restoring {
                self.playback_fault = true;
            }
            show_error(
                self.owner,
                "新视频无法播放，已保留之前的壁纸。请尝试本地 H.264 编码的 MP4。",
                &error,
            );
        } else if self.playback.as_ref().is_some_and(|v| v.contains(id)) {
            if let Some(active) = &mut self.playback {
                let _ = active.set_paused(true);
                active.paused = true;
            }
            self.playback_fault = true;
            show_error(
                self.owner,
                "视频播放中断。请检查文件或重新选择视频。",
                &error,
            );
        }
    }

    fn toggle_video(&mut self) {
        if self.playback_fault {
            self.playback_fault = false;
            self.playback = None;
            self.paused = false;
        } else if let Some(active) = &mut self.playback {
            if active.ended {
                let _ = active.restart();
                active.ended = false;
                self.paused = false;
            } else {
                self.paused = !self.paused;
            }
        } else {
            self.paused = !self.paused;
        }
        self.update_or_pause();
    }

    fn record_media(&mut self, path: &Path) {
        let entry = config::MediaEntry {
            path: path.to_string_lossy().into_owned(),
            kind: if is_video(path) {
                config::MediaKind::Video
            } else {
                config::MediaKind::Image
            },
        };
        config::remember_media(&mut self.settings, entry);
    }

    fn open_library(&mut self) {
        if let Some(window) = &self.library_window {
            window.show();
            return;
        }
        match library::Window::open(self.owner, &self.settings) {
            Ok(window) => self.library_window = Some(window),
            Err(error) => show_error(self.owner, "无法打开最近使用与轮播。", &error),
        }
    }

    fn library_actions(&mut self) {
        let actions = self
            .library_window
            .as_mut()
            .map_or_else(Vec::new, |window| window.take_actions());
        for action in actions {
            use library::Action;
            match action {
                Action::MonitorVideo(target) => {
                    let owner = self
                        .library_window
                        .as_ref()
                        .map_or(self.owner, |window| window.hwnd());
                    match choose_file(owner) {
                        Ok(Some(path)) if is_video(&path) => {
                            let mut candidate = self.settings.clone();
                            candidate.video.target = target
                                .map_or(config::VideoTarget::All, config::VideoTarget::Monitor);
                            if let Err(error) = self.apply_candidate(path, candidate) {
                                show_error(owner, "无法设置视频壁纸。", &error);
                            }
                        }
                        Ok(Some(_)) => show_error(
                            owner,
                            "请选择视频文件。",
                            &Error::new(E_INVALIDARG, "视频壁纸支持 MP4 文件。"),
                        ),
                        Err(error) => show_error(owner, "无法打开文件选择器。", &error),
                        _ => {}
                    }
                }
                Action::MonitorImage { target, choose } => self.edit_monitor_image(target, choose),
                Action::Close => {
                    self.library_window = None;
                    break;
                }
                Action::Use(path) => self.apply_manual(PathBuf::from(path)),
                Action::RemoveRecent(paths) => {
                    self.settings
                        .recent_media
                        .retain(|item| !paths.contains(&item.path));
                    self.save_settings();
                }
                Action::ClearRecent => {
                    self.settings.recent_media.clear();
                    self.save_settings();
                }
                Action::AddFiles => {
                    let owner = self
                        .library_window
                        .as_ref()
                        .map_or(self.owner, |window| window.hwnd());
                    match choose_images(owner) {
                        Ok(paths) => {
                            slideshow::add_paths(&mut self.settings.slideshow, paths);
                            self.save_settings();
                        }
                        Err(error) => show_error(owner, "无法添加轮播图片。", &error),
                    }
                }
                Action::AddRecent(paths) => {
                    slideshow::add_paths(&mut self.settings.slideshow, paths);
                    self.save_settings();
                }
                Action::RemoveSlides(paths) => {
                    self.settings
                        .slideshow
                        .paths
                        .retain(|item| !paths.contains(item));
                    if self.settings.slideshow.paths.is_empty() {
                        self.settings.slideshow.running = false;
                    }
                    if self
                        .settings
                        .slideshow
                        .last_path
                        .as_ref()
                        .is_some_and(|path| paths.contains(path))
                    {
                        self.settings.slideshow.last_path = None;
                    }
                    self.settings.slideshow.current_index = self
                        .settings
                        .current_media
                        .as_ref()
                        .and_then(|media| {
                            self.settings
                                .slideshow
                                .paths
                                .iter()
                                .position(|path| path == &media.path)
                        })
                        .unwrap_or(0);
                    self.slide_clock.reset(Instant::now());
                    self.save_settings();
                }
                Action::Configure {
                    interval,
                    random,
                    start,
                } => {
                    let Some(seconds) = interval.parse::<u64>().ok().filter(|n| {
                        (slideshow::MIN_INTERVAL..=slideshow::MAX_INTERVAL).contains(n)
                    }) else {
                        show_error(
                            self.owner,
                            "轮播间隔无效。",
                            &Error::new(E_INVALIDARG, "请输入 5 到 86400 之间的整数秒数。"),
                        );
                        continue;
                    };
                    let interval_changed = self.settings.slideshow.interval_seconds != seconds;
                    self.settings.slideshow.interval_seconds = seconds;
                    self.settings.slideshow.random_order = random;
                    if interval_changed {
                        self.slide_clock.reset(Instant::now());
                    }
                    if start {
                        self.settings.slideshow.running = true;
                        let current_in_list =
                            self.settings.current_media.as_ref().is_some_and(|media| {
                                media.kind == config::MediaKind::Image
                                    && Path::new(&media.path).is_file()
                                    && self.settings.slideshow.paths.contains(&media.path)
                            });
                        if !current_in_list
                            || self.video_path.is_some()
                            || self.pending_video.is_some()
                        {
                            if let Err(error) = self.advance_slide() {
                                show_error(self.owner, "无法开始轮播。", &error);
                            }
                        }
                    }
                    self.save_settings();
                }
                Action::Pause => {
                    self.settings.slideshow.running = false;
                    self.save_settings();
                }
                Action::Next => {
                    if let Err(error) = self.advance_slide() {
                        show_error(self.owner, "无法切换轮播图片。", &error);
                    }
                }
            }
        }
    }

    fn advance_slide(&mut self) -> Result<()> {
        let current = self
            .settings
            .current_media
            .as_ref()
            .map(|item| item.path.as_str())
            .filter(|path| self.settings.slideshow.paths.iter().any(|p| p == path))
            .or(self.settings.slideshow.last_path.as_deref());
        let order = slideshow::candidates(&self.settings.slideshow, current, &mut self.random_seed);
        let mut last_error = None;
        for index in order {
            let path = PathBuf::from(&self.settings.slideshow.paths[index]);
            if !slideshow::is_image(&path) || !path.is_file() {
                continue;
            }
            let mut candidate = self.settings.clone();
            candidate.slideshow.current_index = index;
            candidate.slideshow.last_path = Some(candidate.slideshow.paths[index].clone());
            if candidate.image.mode == config::ImageDisplayMode::Crop {
                candidate.image = config::ImageSettings {
                    mode: config::ImageDisplayMode::Fill,
                    ..Default::default()
                };
            }
            match self.apply_candidate(path, candidate) {
                Ok(()) => {
                    self.slide_clock.reset(Instant::now());
                    return Ok(());
                }
                Err(error) => last_error = Some(error),
            }
        }
        self.settings.slideshow.running = false;
        self.save_settings();
        Err(last_error.unwrap_or_else(|| {
            Error::new(E_FAIL, "轮播清单中没有可用图片，请添加图片或修复失效路径。")
        }))
    }

    fn sync_slideshow(&mut self) {
        let enabled = self.settings.slideshow.running
            && !self.settings.slideshow.paths.is_empty()
            && self.video_path.is_none()
            && self.pending_video.is_none();
        self.slide_clock.sync(
            enabled,
            self.settings.slideshow.interval_seconds,
            Instant::now(),
        );
    }

    fn apply_manual(&mut self, path: PathBuf) {
        self.apply_with_origin(path, true);
    }

    fn open_settings(&mut self) {
        if let Some(window) = current_settings_window() {
            unsafe {
                let _ = ShowWindow(window, SW_SHOW);
                let _ = SetForegroundWindow(window);
            }
            return;
        }
        let mode = match self.settings.image.mode {
            config::ImageDisplayMode::System => 0,
            config::ImageDisplayMode::Fill => 1,
            config::ImageDisplayMode::Fit => 2,
            config::ImageDisplayMode::Stretch => 3,
            config::ImageDisplayMode::Crop => 4,
        };
        match open_settings_window(
            self.owner,
            mode,
            &self.settings.video,
            self.settings.startup_enabled,
        ) {
            Ok(_) => {}
            Err(error) => show_error(self.owner, "无法打开设置窗口。", &error),
        }
    }

    fn begin_crop(&mut self) {
        if let Some(window) = &self.crop_window {
            window.show();
            return;
        }
        let Some(media) = self.settings.current_media.as_ref() else {
            show_error(
                self.owner,
                "请先选择图片壁纸。",
                &Error::new(E_INVALIDARG, "设置图片后即可手动裁剪。"),
            );
            return;
        };
        if media.kind == config::MediaKind::Video {
            show_error(
                self.owner,
                "当前壁纸不能裁剪。",
                &Error::new(E_INVALIDARG, "手动裁剪只适用于图片壁纸。"),
            );
            return;
        }
        let path = PathBuf::from(&media.path);
        let opened = (|| {
            let target = crop::primary_target()?;
            let identity = picture::source_identity(&path)?;
            let initial = (self.settings.image.crop_source_id.as_deref()
                == Some(identity.as_str()))
            .then_some(self.settings.image.crop)
            .flatten();
            crop::CropWindow::open(
                self.owner,
                &path,
                initial,
                self.settings.image.crop_lock_to_monitor,
                COLORREF(unsafe { GetSysColor(COLOR_BACKGROUND) }),
                target,
                config::ImageDisplayMode::Crop,
            )
        })();
        match opened {
            Ok(window) => self.crop_window = Some(window),
            Err(error) => show_error(self.owner, "无法打开裁剪预览。", &error),
        }
    }

    fn set_settings(&mut self, flags: usize) {
        let startup_enabled = flags & (1 << 14) != 0;
        let (candidate, effects) = settings_update::candidate(&self.settings, flags);
        let image_active = self
            .settings
            .current_media
            .as_ref()
            .is_some_and(|item| item.kind == config::MediaKind::Image);
        if effects.image_changed && image_active {
            let path = PathBuf::from(&self.settings.current_media.as_ref().unwrap().path);
            if let Err(error) = self.apply_candidate(path, candidate) {
                show_error(self.owner, "图片设置应用失败；保留原壁纸。", &error);
                return;
            }
        } else {
            if effects.video_changed
                && let Some(playback) = &self.playback
            {
                if let Err(error) =
                    playback.configure(candidate.video.loop_playback, candidate.video.mute)
                {
                    let _ = playback
                        .configure(self.settings.video.loop_playback, self.settings.video.mute);
                    show_error(self.owner, "视频设置应用失败。", &error);
                    return;
                }
            }
            if effects.video_changed
                && let Some(pending) = &mut self.pending_video
            {
                if let Err(error) = pending
                    .playback
                    .configure(candidate.video.loop_playback, candidate.video.mute)
                {
                    show_error(self.owner, "待播放视频设置应用失败。", &error);
                    if let Some(playback) = &self.playback {
                        let _ = playback
                            .configure(self.settings.video.loop_playback, self.settings.video.mute);
                    }
                    let _ = pending.playback.configure(
                        pending.settings.video.loop_playback,
                        pending.settings.video.mute,
                    );
                    return;
                }
                let target = pending.settings.video.target.clone();
                pending.settings.video = candidate.video.clone();
                pending.settings.video.target = target;
            }
            self.settings = candidate;
            self.save_settings();
            self.update_or_pause();
        }
        match startup::set_enabled(startup_enabled) {
            Ok(()) => {
                self.settings.startup_enabled = startup_enabled;
                self.save_settings();
            }
            Err(error) => show_error(self.owner, "开机启动设置失败，本次会话仍可继续。", &error),
        }
    }

    fn finish_crop(&mut self, outcome: usize, hwnd: HWND) {
        if !self
            .crop_window
            .as_ref()
            .is_some_and(|window| window.hwnd() == hwnd)
        {
            return;
        }
        if outcome == 0 {
            self.crop_window = None;
            return;
        }
        let selection = self
            .crop_window
            .as_mut()
            .and_then(|window| window.take_result());
        let Some(selection) = selection else {
            return;
        };
        let result = (|| {
            if picture::source_identity(&selection.path)? != selection.source_id {
                return Err(Error::new(E_FAIL, "源图已更改，请取消后重新打开裁剪。"));
            }
            let connected = monitors::enumerate()?;
            let monitor = connected
                .iter()
                .find(|monitor| monitor.id == selection.target.id)
                .ok_or_else(|| {
                    Error::new(E_FAIL, "预览的显示器已断开，请取消并重新选择显示器。")
                })?;
            if monitor.size() != selection.target.size {
                return Err(Error::new(
                    E_FAIL,
                    "显示器分辨率已改变，请根据更新后的预览重新确认。",
                ));
            }
            self.apply_monitor_selection(selection, &connected)
        })();
        match result {
            Ok(()) => self.crop_window = None,
            Err(error) => show_error(hwnd, "裁剪应用失败；当前壁纸保持不变。", &error),
        }
    }

    fn edit_monitor_image(&mut self, target: Option<String>, choose: bool) {
        if let Some(window) = &self.crop_window {
            window.show();
            return;
        }
        let result = (|| {
            let connected = monitors::enumerate()?;
            if let Some(id) = target.as_deref() {
                image_assignment::selected(&connected, Some(id))?;
            }
            let monitor = monitors::target(&connected, target.as_deref()).ok_or(E_FAIL)?;
            let assignment = self
                .settings
                .monitor_assignments
                .iter()
                .find(|entry| entry.id == monitor.id);
            let path = if choose {
                let owner = self
                    .library_window
                    .as_ref()
                    .map_or(self.owner, |window| window.hwnd());
                let Some(path) = choose_file(owner)? else {
                    return Ok(());
                };
                path
            } else {
                assignment
                    .and_then(|entry| entry.media_path.as_ref())
                    .cloned()
                    .or_else(|| {
                        self.settings
                            .current_media
                            .as_ref()
                            .filter(|item| item.kind == config::MediaKind::Image)
                            .map(|item| item.path.clone())
                    })
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        Error::new(
                            E_INVALIDARG,
                            "此屏幕尚无应用内的图片记录，请先为屏幕选择图片。",
                        )
                    })?
            };
            if !slideshow::is_image(&path) {
                return Err(Error::new(E_INVALIDARG, "请选择 JPG、PNG 或 BMP 图片。"));
            }
            let image = if choose {
                config::ImageSettings {
                    mode: config::ImageDisplayMode::Fill,
                    ..Default::default()
                }
            } else {
                assignment
                    .map(image_assignment::settings)
                    .unwrap_or_else(|| self.settings.image.clone())
            };
            let initial = (image.crop_source_id.as_deref()
                == Some(picture::source_identity(&path)?.as_str()))
            .then_some(image.crop)
            .flatten();
            let preview = crop::CropWindow::open(
                self.owner,
                &path,
                initial,
                image.crop_lock_to_monitor,
                COLORREF(unsafe { GetSysColor(COLOR_BACKGROUND) }),
                crop::Target {
                    id: monitor.id.clone(),
                    size: monitor.size(),
                    name: monitor.name.clone(),
                    all_screens: target.is_none(),
                },
                image.mode,
            )?;
            self.crop_window = Some(preview);
            Ok(())
        })();
        if let Err(error) = result {
            show_error(self.owner, "无法预览显示器图片。", &error);
        }
    }

    fn apply_monitor_selection(
        &mut self,
        selection: crop::Selection,
        connected: &[monitors::Monitor],
    ) -> Result<()> {
        let target = if selection.target.all_screens {
            None
        } else {
            Some(selection.target.id.as_str())
        };
        let image = config::ImageSettings {
            mode: selection.mode,
            crop: Some(selection.crop),
            crop_source_id: Some(selection.source_id),
            crop_monitor_id: Some(selection.target.id.clone()),
            crop_lock_to_monitor: selection.lock_ratio,
        };
        let locations = self
            .locations
            .as_ref()
            .ok_or_else(|| Error::new(E_FAIL, "用户缓存目录不可用，无法生成显示器图片。"))?;
        let mut candidate = self.settings.clone();
        if !candidate.per_monitor_images {
            candidate.monitor_assignments.clear();
        }
        image_assignment::assign(
            &mut candidate.monitor_assignments,
            connected,
            target,
            &selection.path,
            &image,
        )?;
        let mut outputs = Vec::new();
        for monitor in image_assignment::selected(connected, target)? {
            let assignment = candidate
                .monitor_assignments
                .iter_mut()
                .find(|entry| entry.id == monitor.id)
                .ok_or(E_FAIL)?;
            let output = image_assignment::prepare(
                assignment,
                monitor,
                &locations.cache_dir,
                COLORREF(unsafe { GetSysColor(COLOR_BACKGROUND) }),
            )?;
            outputs.push((monitor.id.clone(), output));
        }
        wallpaper::apply_targets(&outputs)?;
        self.clear_picture_preview();
        self.pending_video = None;
        self.playback = None;
        self.video_path = None;
        self.playback_fault = false;
        self.notifications = None;
        unsafe {
            let _ = KillTimer(Some(self.owner), VIDEO_TIMER);
        }
        candidate.per_monitor_images = true;
        candidate.image = image;
        candidate.slideshow.running = false;
        self.settings = candidate;
        self.record_media(&selection.path);
        self.save_settings();
        Ok(())
    }

    fn restore_monitor_images(&mut self) -> Result<Vec<String>> {
        let connected = monitors::enumerate()?;
        let locations = self
            .locations
            .as_ref()
            .ok_or_else(|| Error::new(E_FAIL, "用户缓存目录不可用。"))?;
        let mut candidate = self.settings.clone();
        let mut outputs = Vec::new();
        let mut warnings = Vec::new();
        let fallback = candidate
            .current_media
            .as_ref()
            .filter(|item| item.kind == config::MediaKind::Image && Path::new(&item.path).is_file())
            .map(|item| item.path.clone());
        for monitor in &connected {
            let found = candidate
                .monitor_assignments
                .iter()
                .position(|entry| entry.id == monitor.id);
            if found.is_none() {
                if let Some(path) = &fallback {
                    let image = config::ImageSettings {
                        mode: config::ImageDisplayMode::Fill,
                        ..Default::default()
                    };
                    image_assignment::assign(
                        &mut candidate.monitor_assignments,
                        &connected,
                        Some(&monitor.id),
                        Path::new(path),
                        &image,
                    )?;
                    warnings.push(format!("{} 是新显示器，已使用当前图片填充。", monitor.name));
                } else {
                    continue;
                }
            }
            let entry = candidate
                .monitor_assignments
                .iter_mut()
                .find(|entry| entry.id == monitor.id)
                .ok_or(E_FAIL)?;
            match image_assignment::prepare(
                entry,
                monitor,
                &locations.cache_dir,
                COLORREF(unsafe { GetSysColor(COLOR_BACKGROUND) }),
            ) {
                Ok(path) => outputs.push((monitor.id.clone(), path)),
                Err(error) => {
                    warnings.push(format!("{} 恢复失败，保留原壁纸：{error}", monitor.name))
                }
            }
        }
        for entry in &candidate.monitor_assignments {
            if !connected.iter().any(|monitor| monitor.id == entry.id) {
                warnings.push("一台已配置显示器已断开；保留其设置，连接后恢复。".into());
            }
        }
        if !outputs.is_empty() {
            wallpaper::apply_targets(&outputs)?;
        }
        self.settings = candidate;
        self.save_settings();
        Ok(warnings)
    }

    fn clean_cache(&mut self) {
        let result = (|| {
            let locations = self
                .locations
                .as_ref()
                .ok_or_else(|| Error::new(E_FAIL, "用户数据目录不可用。"))?;
            let mut protected = cache::protected_sources(&self.settings);
            protected.extend(wallpaper::current_paths()?);
            let report = cache::clean(&locations.cache_dir, &protected)
                .map_err(|e| Error::new(E_FAIL, e.to_string()))?;
            Ok::<_, Error>(report)
        })();
        match result {
            Ok(report) => {
                let message = format!(
                    "已清理 {} 个未使用缓存。保留 {} 个正在使用、无法确认归属或已修改的文件。{}",
                    report.removed,
                    report.retained,
                    if report.failures.is_empty() {
                        String::new()
                    } else {
                        format!("\n\n部分文件无法清理：\n{}", report.failures.join("\n"))
                    }
                );
                show_notice(current_settings_window().unwrap_or(self.owner), &message);
            }
            Err(error) => show_error(
                current_settings_window().unwrap_or(self.owner),
                "无法清理缓存。",
                &error,
            ),
        }
    }

    fn reset_settings(&mut self) {
        let owner = current_settings_window().unwrap_or(self.owner);
        let confirmed = unsafe {
            MessageBoxW(
                Some(owner),
                w!(
                    "恢复默认设置并清空应用中的最近记录、轮播和显示器分配？\n\n视频和轮播会停止，开机启动将关闭。当前系统图片壁纸和原始图片/视频文件会保留。"
                ),
                APP_NAME,
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
            ) == IDYES
        };
        if !confirmed {
            return;
        }
        let reset = (|| {
            let locations = self
                .locations
                .as_ref()
                .ok_or_else(|| Error::new(E_FAIL, "用户数据目录不可用。"))?;
            let previous = startup::status()?;
            startup::set_enabled(false)?;
            match config::reset(locations) {
                Ok(settings) => Ok(settings),
                Err(error) => {
                    if previous == startup::Status::Enabled {
                        let _ = startup::set_enabled(true);
                    }
                    Err(Error::new(E_FAIL, error.to_string()))
                }
            }
        })();
        match reset {
            Ok(settings) => {
                self.clear_picture_preview();
                self.crop_window = None;
                self.library_window = None;
                self.pending_video = None;
                self.playback = None;
                self.video_path = None;
                self.notifications = None;
                self.playback_fault = false;
                self.needs_video_rebuild = false;
                self.paused = false;
                self.slide_clock = slideshow::Clock::default();
                self.settings = settings;
                unsafe {
                    let _ = KillTimer(Some(self.owner), VIDEO_TIMER);
                }
                if let Some(window) = current_settings_window() {
                    unsafe {
                        let _ = DestroyWindow(window);
                    }
                }
                self.open_settings();
                show_notice(
                    current_settings_window().unwrap_or(self.owner),
                    "已恢复默认设置。原始文件和当前系统图片壁纸已保留。",
                );
            }
            Err(error) => show_error(owner, "重置设置失败；保留原设置。", &error),
        }
    }

    fn save_settings(&self) {
        let Some(locations) = &self.locations else {
            return;
        };
        if let Err(error) = config::save(locations, &self.settings) {
            let detail = Error::new(E_FAIL, error.to_string());
            show_error(
                self.owner,
                "无法保存 LightShade 配置；本次会话仍可继续。",
                &detail,
            );
        }
    }

    fn apply(&mut self, path: PathBuf) {
        if is_video(&path) {
            if let Err(error) = self.stage_video(path, self.settings.clone(), true) {
                show_error(self.owner, "无法恢复视频壁纸。", &error);
            }
        } else {
            self.apply_with_origin(path, false);
        }
    }

    fn apply_with_origin(&mut self, path: PathBuf, manual: bool) {
        let mut candidate = self.settings.clone();
        if manual && !is_video(&path) {
            candidate.slideshow.running = false;
        }
        let same_image = candidate
            .current_media
            .as_ref()
            .is_some_and(|media| Path::new(&media.path) == path);
        if !is_video(&path) && !same_image {
            candidate.image.crop = None;
            candidate.image.crop_source_id = None;
            candidate.image.crop_monitor_id = None;
            if candidate.image.mode == config::ImageDisplayMode::Crop {
                candidate.image.mode = config::ImageDisplayMode::Fill;
            }
        }
        if let Err(error) = self.apply_candidate(path, candidate) {
            show_error(self.owner, "无法应用壁纸；当前有效壁纸保持不变。", &error);
        }
    }

    fn apply_candidate(&mut self, path: PathBuf, mut candidate: config::Settings) -> Result<()> {
        if !path.is_file() {
            return Err(Error::new(
                E_INVALIDARG,
                "壁纸文件已移动或删除，请重新选择。",
            ));
        }
        if is_video(&path) {
            if self.video_path.as_ref() == Some(&path)
                && candidate.video.target == self.settings.video.target
                && let Some(playback) = &self.playback
            {
                if let Err(error) =
                    playback.configure(candidate.video.loop_playback, candidate.video.mute)
                {
                    let _ = playback
                        .configure(self.settings.video.loop_playback, self.settings.video.mute);
                    return Err(error);
                }
                self.pending_video = None;
                self.settings = candidate;
                self.save_settings();
                self.update_or_pause();
                return Ok(());
            }
            return self.stage_video(path, candidate, false);
        }
        let target = crop::primary_target()?;
        let background = COLORREF(unsafe { GetSysColor(COLOR_BACKGROUND) });
        let display_path = if candidate.image.mode == config::ImageDisplayMode::Crop {
            let crop = candidate
                .image
                .crop
                .ok_or_else(|| Error::new(E_INVALIDARG, "请先打开手动裁剪并确认选区。"))?;
            let crop = crop
                .clamped()
                .ok_or_else(|| Error::new(E_INVALIDARG, "裁剪参数无效，请重新裁剪。"))?;
            let locations = self
                .locations
                .as_ref()
                .ok_or_else(|| Error::new(E_FAIL, "用户缓存目录不可用。"))?;
            // Obtain source dimensions without allocating a full-size image.
            let preview = Picture::load(&path, (320, 240), DWPOS_FIT, background)?;
            let crop = if candidate.image.crop_lock_to_monitor {
                crop.fit_aspect(crop_geometry::normalized_aspect(
                    preview.source_size(),
                    target.size,
                ))
            } else {
                crop
            };
            drop(preview);
            let output =
                picture::crop_cache(&path, &locations.cache_dir, crop, target.size, background)?;
            candidate.image.crop = Some(crop);
            candidate.image.crop_source_id = Some(picture::source_identity(&path)?);
            candidate.image.crop_monitor_id = Some(target.id);
            output
        } else {
            path.clone()
        };
        // Validate decoding before changing the system position or stopping the existing video.
        let position = match candidate.image.mode {
            config::ImageDisplayMode::Fit => DWPOS_FIT,
            config::ImageDisplayMode::Stretch | config::ImageDisplayMode::Crop => DWPOS_STRETCH,
            _ => DWPOS_FILL,
        };
        let _validated = Picture::load(&display_path, (320, 240), position, background)?;
        apply_picture(&display_path, &candidate.image.mode)?;
        self.clear_picture_preview();
        self.playback = None;
        self.pending_video = None;
        self.playback_fault = false;
        unsafe {
            let _ = KillTimer(Some(self.owner), VIDEO_TIMER);
        }
        self.video_path = None;
        self.notifications = None;
        LOCKED.set(false);
        if let Some(picture) = load_picture_preview(&display_path)
            && let Ok(window) = DesktopWindow::preview(picture)
            && unsafe { SetTimer(Some(self.owner), PICTURE_TIMER, PICTURE_POLL_MS, None) } != 0
        {
            self.picture_preview = Some(PicturePreview {
                window,
                path: display_path,
                handoff_at: None,
                expires_at: Instant::now() + PICTURE_MAX_LIFETIME,
            });
        }
        candidate.per_monitor_images = false;
        self.settings = candidate;
        self.record_media(&path);
        self.save_settings();
        Ok(())
    }

    fn change(&mut self) {
        self.clear_picture_preview();
        TRAY_MENU_BLOCKED.set(true);
        let selection = choose_file(self.owner);
        TRAY_MENU_BLOCKED.set(false);
        match selection {
            Ok(Some(path)) => self.apply_manual(path),
            Ok(None) => {}
            Err(error) => show_error(self.owner, "无法打开文件选择器。", &error),
        }
        self.update_or_pause();
    }

    fn clear_picture_preview(&mut self) {
        if self.picture_preview.take().is_some() {
            unsafe {
                let _ = KillTimer(Some(self.owner), PICTURE_TIMER);
            }
        }
    }

    fn update_picture_preview(&mut self) {
        let Some(preview) = &mut self.picture_preview else {
            return;
        };
        let now = Instant::now();
        if now >= preview.expires_at
            || !preview.window.is_alive()
            || preview.handoff_at.is_some_and(|handoff| now >= handoff)
        {
            self.clear_picture_preview();
        } else if preview.handoff_at.is_none() && system_picture_matches(&preview.path) {
            preview.handoff_at = Some(now + PICTURE_HANDOFF_GRACE);
        }
    }
}

fn is_video(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
}

struct Instance(HANDLE);
impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct ComApartment;
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

fn run() -> Result<()> {
    let launch = launch::parse(std::env::args_os().skip(1))?;
    let instance =
        Instance(unsafe { CreateMutexW(None, false, w!("Local\\LightShade.2B2703D7"))? });
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let launch::Launch::Command(command) = &launch else {
            return Ok(());
        };
        for _ in 0..20 {
            if let Ok(owner) = unsafe { FindWindowW(WINDOW_CLASS, PCWSTR::null()) } {
                return launch::forward(owner, command);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        return Err(Error::new(E_FAIL, "已有实例正在启动，请稍后重试。"));
    }
    let _instance = instance;
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    }
    let _apartment = ComApartment;
    let icon = load_brand_icon()?;
    let controller = Controller::new(icon.0)?;
    let owner = controller.0;
    let interactive_choose = matches!(launch, launch::Launch::Command(launch::Command::Choose));
    let open_settings = matches!(launch, launch::Launch::Command(launch::Command::Settings));
    let path = if let launch::Launch::Command(launch::Command::File(path)) = launch {
        Some(path)
    } else {
        None
    };
    let (locations, load_result) = match config::load() {
        Ok((locations, result)) => (Some(locations), result),
        Err(error) => {
            let detail = Error::new(E_FAIL, error.to_string());
            show_error(
                owner,
                "无法读取 LightShade 配置；本次会话将使用默认设置。",
                &detail,
            );
            let locations = config::paths().ok();
            let settings = locations
                .as_ref()
                .map_or_else(config::Settings::default, |locations| {
                    config::defaults_for(&locations.data_dir)
                });
            (None, config::LoadResult::Loaded(settings))
        }
    };
    let locations = match locations {
        Some(locations) => match config::ensure_directories(locations.clone()) {
            Ok(directories) => Some(directories),
            Err(error) => {
                let detail = Error::new(E_FAIL, error.to_string());
                show_error(
                    owner,
                    "无法创建 LightShade 用户数据目录；本次会话将继续，但设置无法保存。",
                    &detail,
                );
                Some(locations)
            }
        },
        None => None,
    };
    let mut tray = Tray::new(owner, icon.0)?;
    let mut app = App {
        owner,
        settings: match &load_result {
            config::LoadResult::Missing(settings)
            | config::LoadResult::Loaded(settings)
            | config::LoadResult::Recovered(settings, _) => settings.clone(),
        },
        locations,
        crop_window: None,
        library_window: None,
        slide_clock: slideshow::Clock::default(),
        random_seed: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64),
        video_path: None,
        playback: None,
        pending_video: None,
        playback_fault: false,
        needs_video_rebuild: false,
        rebuild_attempts: 0,
        rebuild_after: Instant::now(),
        picture_preview: None,
        notifications: None,
        paused: false,
    };
    let first_run = matches!(load_result, config::LoadResult::Missing(_));
    if first_run {
        app.save_settings();
    }
    if let config::LoadResult::Recovered(_, message) = load_result {
        let detail = Error::new(E_FAIL, message);
        show_error(owner, "LightShade 配置需要恢复。", &detail);
    }
    match path {
        Some(path) => app.apply_manual(path),
        None if app.settings.per_monitor_images
            && app
                .settings
                .current_media
                .as_ref()
                .is_none_or(|media| media.kind == config::MediaKind::Image) =>
        {
            match app.restore_monitor_images() {
                Ok(warnings) if !warnings.is_empty() => show_error(
                    owner,
                    "显示器图片恢复提示。",
                    &Error::new(E_FAIL, warnings.join("\n")),
                ),
                Err(error) => show_error(owner, "无法恢复显示器图片。", &error),
                _ => {}
            }
        }
        None => {
            let restored = app
                .settings
                .current_media
                .as_ref()
                .map(|media| PathBuf::from(&media.path));
            if let Some(path) = restored.filter(|path| path.is_file()) {
                app.apply(path);
            } else if app.settings.slideshow.running {
                if let Err(error) = app.advance_slide() {
                    show_error(owner, "无法恢复轮播。", &error);
                }
            } else if first_run && interactive_choose {
                app.change();
            } else {
                if app.settings.current_media.is_some() {
                    let detail = Error::new(
                        E_INVALIDARG,
                        "上次使用的壁纸文件已移动或删除，请重新选择壁纸。",
                    );
                    show_error(owner, "无法恢复上次壁纸。", &detail);
                }
            }
        }
    }

    if app.settings.startup_enabled
        && startup::status().is_ok_and(|s| s != startup::Status::Enabled)
    {
        show_error(
            owner,
            "开机启动需要修复。",
            &Error::new(
                E_FAIL,
                "程序位置或启动快捷方式已改变。打开设置，保留勾选“登录 Windows 后自动启动”，点击应用即可修复。",
            ),
        );
    }
    if open_settings {
        app.open_settings();
    }
    app.sync_slideshow();
    unsafe {
        if SetTimer(Some(owner), SLIDESHOW_TIMER, 1000, None) == 0 {
            return Err(Error::from_thread());
        }
    }
    let mut message = MSG::default();
    loop {
        match unsafe { GetMessageW(&mut message, None, 0, 0) }.0 {
            -1 => return Err(Error::from_thread()),
            0 => return Ok(()),
            _ => unsafe {
                let settings_handled = current_settings_window()
                    .filter(|&hwnd| IsWindow(Some(hwnd)).as_bool())
                    .is_some_and(|hwnd| IsDialogMessageW(hwnd, &message).as_bool());
                let crop_handled = !settings_handled
                    && app
                        .crop_window
                        .as_ref()
                        .is_some_and(|window| IsDialogMessageW(window.hwnd(), &message).as_bool());
                let library_handled = !settings_handled
                    && !crop_handled
                    && app
                        .library_window
                        .as_ref()
                        .is_some_and(|window| IsDialogMessageW(window.hwnd(), &message).as_bool());
                if !settings_handled && !crop_handled && !library_handled {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            },
        }
        let commands = FORWARDED.with(|queue| std::mem::take(&mut *queue.borrow_mut()));
        for command in commands {
            match command {
                launch::Command::Choose => app.change(),
                launch::Command::File(path) => app.apply_manual(path),
                launch::Command::Settings => app.open_settings(),
            }
        }
        let events = PENDING.replace(Pending::EMPTY);
        let action = if let Some(point) = events.menu_at {
            tray.menu(
                app.video_path.as_ref().map(|_| app.paused),
                app.playback_state(),
                point,
                &app.settings,
            )?
        } else if events.choose {
            Action::Choose
        } else {
            Action::None
        };
        match action {
            Action::Exit => return Ok(()),
            Action::Choose => app.change(),
            Action::Settings => app.open_settings(),
            Action::Library => app.open_library(),
            Action::Next => {
                if let Err(error) = app.advance_slide() {
                    show_error(app.owner, "无法切换轮播图片。", &error);
                }
            }
            Action::Recent(index) => {
                if let Some(item) = app.settings.recent_media.get(index) {
                    app.apply_manual(PathBuf::from(&item.path));
                }
            }
            Action::Toggle if app.video_path.is_some() => app.toggle_video(),
            _ => {}
        }
        if events.library_action {
            app.library_actions();
        }
        if let Some(flags) = events.image_mode {
            if flags & (1 << 15) != 0 {
                app.clean_cache();
            } else if flags & (1 << 16) != 0 {
                app.reset_settings();
            } else if flags & (1 << 13) != 0 {
                app.open_library();
            } else if flags & (1 << 10) != 0 {
                app.begin_crop();
            } else {
                app.set_settings(flags);
            }
        }
        if let Some((result, window)) = events.crop_complete {
            app.finish_crop(result, window);
        }
        if events.shell_changed {
            let _ = tray.add();
            app.playback_fault = false;
        }
        if (events.display_changed || events.shell_changed)
            && app.settings.per_monitor_images
            && app.video_path.is_none()
            && app.pending_video.is_none()
        {
            match app.restore_monitor_images() {
                Ok(warnings) if !warnings.is_empty() => show_error(
                    owner,
                    "显示器布局已改变。",
                    &Error::new(E_FAIL, warnings.join("\n")),
                ),
                Err(error) => show_error(owner, "显示器图片恢复失败。", &error),
                _ => {}
            }
        }
        if events.display_changed
            && let Some(window) = &mut app.library_window
        {
            window.refresh_monitors();
        }
        if events.shell_changed || events.display_changed {
            app.clear_picture_preview();
        } else if events.picture_timer {
            app.update_picture_preview();
        }
        let video_events = VIDEO_EVENTS.with(|queue| queue.borrow_mut().drain());
        let video_changed = !video_events.is_empty();
        for event in video_events {
            match event {
                video_events::Event::Failed(id, code) => app.video_error(
                    id,
                    Error::from(if code < 0 { HRESULT(code) } else { E_FAIL }),
                ),
                video_events::Event::Ready(id) => app.accept_video(id),
                video_events::Event::Ended(id) => {
                    if !app.settings.video.loop_playback
                        && let Some(active) = &mut app.playback
                    {
                        active.mark_ended(id);
                    }
                }
            }
        }
        if events.display_changed || events.shell_changed {
            app.playback_fault = false;
            app.needs_video_rebuild = true;
            app.rebuild_attempts = 0;
            app.rebuild_after = Instant::now() + Duration::from_millis(500);
            if let Some(pending) = app.pending_video.take() {
                if let Err(error) =
                    app.stage_video(pending.path, pending.settings, pending.restoring)
                {
                    show_error(owner, "视频显示布局更新失败，保留之前的壁纸。", &error);
                }
            }
        }
        if events.video_timer {
            if let Some(pending) = &app.pending_video
                && pending.started.elapsed() > Duration::from_secs(30)
            {
                app.video_error(
                    pending.playback.id(),
                    Error::new(E_FAIL, "视频加载超时，请检查本地文件和编码。"),
                );
            }
        }
        if events.refresh
            || events.shell_changed
            || events.display_changed
            || events.video_timer
            || video_changed
        {
            app.update_or_pause();
        }
        app.sync_slideshow();
        if events.slideshow_timer && app.slide_clock.due(Instant::now()) {
            if let Err(error) = app.advance_slide() {
                show_error(app.owner, "轮播已暂停。", &error);
            }
            app.sync_slideshow();
        }
        if let Some(window) = &mut app.library_window {
            window.refresh(
                &app.settings,
                app.video_path.is_some() || app.pending_video.is_some(),
            );
        }
        let state = app.playback_state();
        tray.set_state(state);
        if let Some(window) = current_settings_window() {
            unsafe {
                if let Ok(label) = GetDlgItem(Some(window), 205) {
                    let text: Vec<u16> = state.text().encode_utf16().chain([0]).collect();
                    let _ = SetWindowTextW(label, PCWSTR(text.as_ptr()));
                }
            }
        }
    }
}

fn main() {
    if let Err(error) = run() {
        show_error(HWND::default(), "LightShade 运行失败。", &error);
        std::process::exit(1);
    }
}

fn choose_images(owner: HWND) -> Result<Vec<String>> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetTitle(w!("选择轮播图片（可多选）"))?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_ALLOWMULTISELECT
                | FOS_FORCEFILESYSTEM
                | FOS_FILEMUSTEXIST
                | FOS_PATHMUSTEXIST,
        )?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: w!("图片"),
            pszSpec: w!("*.jpg;*.jpeg;*.png;*.bmp"),
        }])?;
        match dialog.Show(Some(owner)) {
            Err(error) if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => {
                return Ok(Vec::new());
            }
            result => result?,
        }
        let items = dialog.GetResults()?;
        let mut paths = Vec::new();
        for index in 0..items.GetCount()? {
            let item = items.GetItemAt(index)?;
            let path = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let text = String::from_utf16_lossy(path.as_wide());
            CoTaskMemFree(Some(path.0.cast()));
            paths.push(text);
        }
        Ok(paths)
    }
}
