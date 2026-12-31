#![windows_subsystem = "windows"]

mod cache;
mod config;
mod crop;
mod crop_geometry;
mod desktop;
mod folder;
mod gallery;
mod gallery_actions;
mod image_assignment;
mod launch;
mod library;
mod media_status;
mod media_surface;
mod media_viewer;
mod monitors;
mod picture;
mod playback_state;
mod rotation;
mod rotation_app;
mod settings_update;
mod slideshow;
mod startup;
mod thumbnail;
mod thumbs;
mod video;
mod video_events;
mod video_failure;
mod video_group;
mod video_registry;
mod volume_slider;
mod wallpaper;

use std::cell::Cell;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use desktop::DesktopWindow;
use picture::Picture;
use video::{VIDEO_ENDED, VIDEO_ERROR, VIDEO_READY};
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
const GALLERY_MESSAGE: u32 = WM_APP + 7;
const THUMBNAIL_MESSAGE: u32 = WM_APP + 8;
const FOLDER_SCAN_MESSAGE: u32 = WM_APP + 9;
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
    open_gallery: bool,
    gallery_action: bool,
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
        open_gallery: false,
        gallery_action: false,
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
    static SUSPENDED: Cell<bool> = const { Cell::new(false) };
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
            NIN_SELECT | TRAY_KEY_SELECT | WM_LBUTTONUP | WM_LBUTTONDBLCLK => unsafe {
                pending(|events| events.open_gallery = true);
                let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            },
            _ => {}
        },
        CHOOSE_MESSAGE => pending(|events| events.choose = true),
        FOREGROUND_MESSAGE => pending(|events| events.refresh = true),
        SETTINGS_MODE_MESSAGE => pending(|events| events.image_mode = Some(wparam.0)),
        LIBRARY_MESSAGE => pending(|events| events.library_action = true),
        GALLERY_MESSAGE => pending(|events| events.gallery_action = true),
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
        WM_POWERBROADCAST if wparam.0 as u32 == PBT_APMSUSPEND => {
            SUSPENDED.set(true);
            pending(|events| events.refresh = true);
        }
        WM_POWERBROADCAST
            if matches!(
                wparam.0 as u32,
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND | PBT_APMRESUMECRITICAL
            ) =>
        {
            SUSPENDED.set(false);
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

struct Tray {
    data: NOTIFYICONDATAW,
    registered: bool,
    retry_at: Instant,
}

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
        let mut tray = Self {
            data,
            registered: false,
            retry_at: Instant::now(),
        };
        let _ = tray.add();
        Ok(tray)
    }

    fn add(&mut self) -> Result<()> {
        if self.registered || Instant::now() < self.retry_at {
            return Ok(());
        }
        self.retry_at = Instant::now() + Duration::from_secs(2);
        unsafe {
            if !Shell_NotifyIconW(NIM_ADD, &self.data).as_bool() {
                if Shell_NotifyIconW(NIM_MODIFY, &self.data).as_bool() {
                    self.registered = true;
                    return Ok(());
                }
                return Err(Error::from_thread());
            }
            self.registered = true;
            self.data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &self.data);
        }
        Ok(())
    }

    fn shell_restarted(&mut self) {
        self.registered = false;
        self.retry_at = Instant::now();
        let _ = self.add();
    }

    fn set_state(&mut self, state: playback_state::State) {
        let text = format!("LightShade · {}", state.text());
        let mut tip = [0u16; 128];
        for (out, code) in tip.iter_mut().take(127).zip(text.encode_utf16()) {
            *out = code;
        }
        if !self.registered || self.data.szTip == tip {
            return;
        }
        self.data.szTip = tip;
        let flags = self.data.uFlags;
        self.data.uFlags = NIF_TIP;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &self.data);
        }
        self.data.uFlags = flags;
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
        const GALLERY: usize = 7;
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
            AppendMenuW(menu.0, MF_STRING, GALLERY, w!("我的壁纸"))?;
            AppendMenuW(menu.0, MF_STRING, CHOOSE, w!("快速换图…"))?;
            let recent = CreatePopupMenu()?;
            for (index, item) in settings.recent_media.iter().take(20).enumerate() {
                let available = Path::new(&item.path).is_file();
                let text: Vec<u16> = format!(
                    "{}{}",
                    if available { "" } else { "[不可用] " },
                    Path::new(&item.path)
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .replace('&', "&&")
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
            AppendMenuW(menu.0, MF_STRING, LIBRARY, w!("轮播…"))?;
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
                hWnd: self.data.hWnd,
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
            let _ = SetForegroundWindow(self.data.hWnd);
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
                self.data.hWnd,
                placement.as_ref().map(std::ptr::from_ref),
            );
            TRAY_MENU_BLOCKED.set(false);
            let _ = PostMessageW(Some(self.data.hWnd), WM_NULL, WPARAM(0), LPARAM(0));
            Ok(match selected.0 as usize {
                CHOOSE => Action::Choose,
                TOGGLE => Action::Toggle,
                SETTINGS => Action::Settings,
                EXIT => Action::Exit,
                LIBRARY => Action::Library,
                GALLERY => Action::Gallery,
                NEXT => Action::Next,
                id if (1000..1020).contains(&id) => Action::Recent(id - 1000),
                _ => Action::None,
            })
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if self.registered {
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.data);
            }
        }
    }
}

enum Action {
    None,
    Choose,
    Toggle,
    Settings,
    Library,
    Gallery,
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
    static SETTINGS_STARTUP: Cell<bool> = const { Cell::new(false) };
    static SETTINGS_STARTUP_INFO: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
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
            let push = WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32);
            let check = WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32);
            SETTINGS_STARTUP_INFO.with(|info| {
                let info: Vec<u16> = info.borrow().encode_utf16().chain([0]).collect();
                for (id, class, label, style, (x, y, width, height)) in [
                    (
                        110,
                        w!("STATIC"),
                        w!("常规"),
                        WINDOW_STYLE(0),
                        (24, 20, 352, 24),
                    ),
                    (
                        211,
                        w!("BUTTON"),
                        w!("登录 Windows 后自动启动"),
                        check,
                        (24, 52, 352, 32),
                    ),
                    (
                        212,
                        w!("STATIC"),
                        PCWSTR(info.as_ptr()),
                        WINDOW_STYLE(0),
                        (24, 90, 352, 42),
                    ),
                    (
                        111,
                        w!("STATIC"),
                        w!("自动暂停"),
                        WINDOW_STYLE(0),
                        (24, 144, 352, 24),
                    ),
                    (
                        203,
                        w!("BUTTON"),
                        w!("全屏时暂停视频"),
                        check,
                        (24, 177, 168, 32),
                    ),
                    (
                        204,
                        w!("BUTTON"),
                        w!("锁屏时暂停视频"),
                        check,
                        (202, 177, 174, 32),
                    ),
                    (
                        112,
                        w!("STATIC"),
                        w!("数据管理"),
                        WINDOW_STYLE(0),
                        (24, 230, 352, 24),
                    ),
                    (
                        213,
                        w!("BUTTON"),
                        w!("清理未使用缓存"),
                        push,
                        (24, 264, 168, 36),
                    ),
                    (
                        214,
                        w!("BUTTON"),
                        w!("重置应用设置…"),
                        push,
                        (202, 264, 174, 36),
                    ),
                    (106, w!("BUTTON"), w!("取消"), push, (198, 328, 82, 38)),
                    (
                        105,
                        w!("BUTTON"),
                        w!("保存设置"),
                        WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                        (288, 328, 88, 38),
                    ),
                ] {
                    if let Ok(control) = CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        class,
                        label,
                        WS_CHILD | WS_VISIBLE | style,
                        x,
                        y,
                        width,
                        height,
                        Some(hwnd),
                        Some(HMENU(id as *mut _)),
                        Some(instance),
                        None,
                    ) {
                        let initial = match id {
                            211 => Some(SETTINGS_STARTUP.get()),
                            203 => Some(SETTINGS_FULLSCREEN.get()),
                            204 => Some(SETTINGS_LOCK.get()),
                            _ => None,
                        };
                        if let Some(checked) = initial {
                            SendMessageW(
                                control,
                                BM_SETCHECK,
                                Some(WPARAM(usize::from(checked))),
                                None,
                            );
                        }
                    }
                }
            });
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
            match id {
                211 => SETTINGS_STARTUP.set(!SETTINGS_STARTUP.get()),
                203 => SETTINGS_FULLSCREEN.set(!SETTINGS_FULLSCREEN.get()),
                204 => SETTINGS_LOCK.set(!SETTINGS_LOCK.get()),
                105 | 213 | 214 => unsafe {
                    let flags = match id {
                        213 => 1 << 15,
                        214 => 1 << 16,
                        _ => {
                            (usize::from(SETTINGS_FULLSCREEN.get()) << 11)
                                | (usize::from(SETTINGS_LOCK.get()) << 12)
                                | (usize::from(SETTINGS_STARTUP.get()) << 14)
                        }
                    };
                    let _ = PostMessageW(
                        Some(SETTINGS_OWNER.get()),
                        SETTINGS_MODE_MESSAGE,
                        WPARAM(flags),
                        LPARAM(0),
                    );
                    if id == 105 {
                        let _ = DestroyWindow(hwnd);
                    }
                },
                106 => unsafe {
                    let _ = DestroyWindow(hwnd);
                },
                _ => {}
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
        let font = if (110..=112).contains(&id) {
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
        SETTINGS_STARTUP.set(startup_enabled);
        SETTINGS_STARTUP_INFO.with(|slot| {
            *slot.borrow_mut() = startup::status()
                .map(|s| s.text().to_string())
                .unwrap_or_else(|e| format!("无法检查启动快捷方式：{e}"))
        });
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
            right: (400 * dpi / 96) as i32,
            bottom: (390 * dpi / 96) as i32,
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

fn full_screen_monitor(owner: HWND, id: &str, connected: &[monitors::Monitor]) -> bool {
    if !full_screen(owner) {
        return false;
    }
    let Some(monitor) = connected.iter().find(|m| m.id == id) else {
        return false;
    };
    unsafe {
        let foreground = GetForegroundWindow();
        let mut rect = RECT::default();
        if DwmGetWindowAttribute(
            foreground,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        )
        .is_err()
            && GetWindowRect(foreground, &mut rect).is_err()
        {
            return false;
        }
        rect.left <= monitor.bounds.left
            && rect.top <= monitor.bounds.top
            && rect.right >= monitor.bounds.right
            && rect.bottom >= monitor.bounds.bottom
    }
}

struct PicturePreview {
    window: DesktopWindow,
    path: PathBuf,
    handoff_at: Option<Instant>,
    expires_at: Instant,
}

struct GalleryImport {
    paths: Vec<PathBuf>,
    skipped: u32,
    truncated: bool,
    errors: Vec<String>,
}

struct App {
    owner: HWND,
    settings: config::Settings,
    locations: Option<config::Paths>,
    crop_window: Option<crop::CropWindow>,
    library_window: Option<library::Window>,
    gallery_window: Option<gallery::Gallery>,
    gallery_import: Option<std::sync::mpsc::Receiver<GalleryImport>>,
    rotation: rotation::RotationEngine,
    rotation_start: std::collections::HashSet<rotation::RotationTarget>,
    save_deferred: Cell<bool>,
    save_pending: Cell<bool>,
    videos: video_registry::VideoRegistry,
    picture_preview: Option<PicturePreview>,
    notifications: Option<Notifications>,
    startup_restore_at: Option<Instant>,
    startup_restore_attempts: u8,
    startup_restore_path: Option<PathBuf>,
    startup_restore_slideshow: bool,
    startup_restore_in_flight: bool,
    startup_check_at: Option<Instant>,
    startup_check_attempts: u8,
}

impl App {
    fn playback_state(&self) -> playback_state::State {
        let connected = monitors::enumerate().unwrap_or_default();
        self.videos.state(LOCKED.get(), |id| {
            full_screen_monitor(self.owner, id, &connected)
        })
    }

    fn stage_video(
        &mut self,
        path: PathBuf,
        mut candidate: config::Settings,
        restoring: bool,
    ) -> Result<()> {
        if restoring
            && candidate.video.display_mode == config::VideoDisplayMode::Manual
            && candidate
                .video
                .crop_source_id
                .as_deref()
                .is_some_and(|source_id| {
                    picture::source_identity(&path).ok().as_deref() != Some(source_id)
                })
        {
            candidate.video.crop = None;
            candidate.video.crop_source_id = None;
            candidate.video.crop_overrides.clear();
            candidate.video.display_mode = config::VideoDisplayMode::Fill;
        }
        let connected = monitors::enumerate()?;
        if unsafe { SetTimer(Some(self.owner), VIDEO_TIMER, 1000, None) } == 0 {
            return Err(Error::from_thread());
        }
        let result = self
            .videos
            .stage(self.owner, path, candidate.video, &connected, restoring);
        match result {
            Ok(Some(commit)) => self.commit_video(commit),
            Ok(None) => {}
            Err(error) => {
                let _ = self
                    .videos
                    .audio(&connected, self.settings.video.audio_monitor.as_deref());
                return Err(error);
            }
        }
        self.notifications
            .get_or_insert_with(|| Notifications::new(self.owner));
        self.update_or_pause();
        Ok(())
    }

    fn commit_video(&mut self, commit: video_registry::Commit) {
        if commit.restoring && self.startup_restore_path.as_deref() == Some(commit.path.as_path()) {
            self.startup_restore_path = None;
            self.startup_restore_attempts = 0;
            self.startup_restore_in_flight = false;
        }
        if !commit.restoring {
            self.clear_picture_preview();
            // Seed image assignments before promoting this desktop to mixed media.
            if let Ok(connected) = monitors::enumerate() {
                let _ = image_assignment::begin_independent(&mut self.settings, &connected);
            }
            self.settings.per_monitor_images = true;
            self.settings.video = commit.settings.clone();
            for id in &commit.monitors {
                let index = self
                    .settings
                    .monitor_assignments
                    .iter()
                    .position(|e| &e.id == id);
                if index.is_none() {
                    self.settings
                        .monitor_assignments
                        .push(config::MonitorAssignment {
                            id: id.clone(),
                            media_path: None,
                            mode: Default::default(),
                            crop: None,
                            crop_lock_to_monitor: true,
                            source_id: None,
                            rotation: None,
                            video: None,
                        });
                }
                let entry = self
                    .settings
                    .monitor_assignments
                    .iter_mut()
                    .find(|e| &e.id == id)
                    .unwrap();
                entry.media_path = Some(commit.path.to_string_lossy().into_owned());
                let video = commit
                    .monitor_settings
                    .iter()
                    .find(|(monitor_id, _)| monitor_id == id)
                    .map(|(_, settings)| settings.clone())
                    .unwrap_or_else(|| {
                        let mut settings = commit.settings.clone();
                        settings.target = config::VideoTarget::Monitor(id.clone());
                        settings
                    });
                entry.video = Some(video);
                entry.source_id = None;
                entry.crop = None;
                if let Some(rotation) = &mut entry.rotation {
                    rotation.running = false;
                }
            }
            match &commit.settings.target {
                config::VideoTarget::All => rotation_app::pause_manual(&mut self.settings, None),
                config::VideoTarget::Monitor(id) => {
                    rotation_app::pause_manual(&mut self.settings, Some(id))
                }
                config::VideoTarget::Primary => {
                    for id in &commit.monitors {
                        rotation_app::pause_manual(&mut self.settings, Some(id));
                    }
                }
            }
            self.record_media(&commit.path);
            self.save_settings();
        }
        if commit.report {
            self.gallery_feedback("视频壁纸已应用。");
        }
    }

    fn update_or_pause(&mut self) {
        let Ok(connected) = monitors::enumerate() else {
            return;
        };
        let errors = self
            .videos
            .tick(self.owner, &connected, LOCKED.get(), |id| {
                full_screen_monitor(self.owner, id, &connected)
            });
        for error in errors {
            if self.startup_restore_in_flight {
                self.startup_restore_in_flight = false;
                self.retry_startup_restore("无法恢复上次视频壁纸。", &error);
            } else {
                show_error(
                    self.owner,
                    "一台显示器的视频恢复失败，其他显示器保持播放。",
                    &error,
                );
            }
        }
        if let Err(error) = self
            .videos
            .audio(&connected, self.settings.video.audio_monitor.as_deref())
        {
            show_error(self.owner, "视频音频路由失败，已停止启用新音轨。", &error);
        }
    }

    fn accept_video(&mut self, id: usize) {
        let connected = monitors::enumerate().unwrap_or_default();
        match self.videos.ready(id, LOCKED.get(), |id| {
            full_screen_monitor(self.owner, id, &connected)
        }) {
            Ok(Some(commit)) => self.commit_video(commit),
            Ok(None) => {}
            Err(error) => self.video_error(id, error),
        }
    }

    fn video_error(&mut self, id: usize, error: Error) {
        let disposition = self.videos.fail(id);
        if disposition == Some(video_failure::FailureDisposition::Retrying) {
            return;
        }
        if self.startup_restore_in_flight && disposition.is_some() {
            self.startup_restore_in_flight = false;
            self.retry_startup_restore("无法恢复上次视频壁纸。", &error);
            return;
        }
        match disposition {
            Some(video_failure::FailureDisposition::Report) if self.gallery_window.is_some() => {
                self.gallery_feedback(&format!("视频壁纸应用失败，已保留之前壁纸。{error}"))
            }
            Some(_) => show_error(
                self.owner,
                "视频无法播放；其他显示器与之前有效壁纸已保留。",
                &error,
            ),
            None => {}
        }
    }

    fn toggle_video(&mut self) {
        self.videos.toggle();
        self.update_or_pause();
    }

    fn clear_videos(&mut self, target: Option<&str>) {
        self.videos.clear(target);
        if !self.videos.has_video() {
            self.notifications = None;
            unsafe {
                let _ = KillTimer(Some(self.owner), VIDEO_TIMER);
            }
        } else {
            self.update_or_pause();
        }
    }

    fn restore_monitor_videos(&mut self) {
        let entries = self.settings.monitor_assignments.clone();
        let Ok(connected) = monitors::enumerate() else {
            return;
        };
        for entry in entries {
            let Some(path) = entry
                .media_path
                .as_deref()
                .map(PathBuf::from)
                .filter(|p| is_video(p))
            else {
                continue;
            };
            let mut video = entry.video.unwrap_or_else(|| self.settings.video.clone());
            video.target = config::VideoTarget::Monitor(entry.id.clone());
            if video.display_mode == config::VideoDisplayMode::Manual
                && video.crop_source_id.as_deref().is_some_and(|source_id| {
                    picture::source_identity(&path).ok().as_deref() != Some(source_id)
                })
            {
                video.crop = None;
                video.crop_source_id = None;
                video.crop_overrides.clear();
                video.display_mode = config::VideoDisplayMode::Fill;
            }
            // Persist disconnected records as dormant slots; never move their video onto another screen.
            self.videos
                .restore_record(entry.id, path, video, &connected);
        }
        if self.videos.has_video() {
            unsafe {
                let _ = SetTimer(Some(self.owner), VIDEO_TIMER, 1000, None);
            }
            self.notifications
                .get_or_insert_with(|| Notifications::new(self.owner));
            self.update_or_pause();
        }
    }

    fn record_media(&mut self, path: &Path) {
        config::remember_media(&mut self.settings, media_entry(path));
    }

    fn open_library(&mut self) {
        if let Some(window) = &self.library_window {
            window.show();
            return;
        }
        match library::Window::open(self.owner, &self.settings) {
            Ok(window) => self.library_window = Some(window),
            Err(error) => show_error(self.owner, "无法打开轮播窗口。", &error),
        }
    }

    fn library_actions(&mut self) {
        let actions = self
            .library_window
            .as_mut()
            .map_or_else(Vec::new, |window| window.take_actions());
        for action in actions {
            use library::{Action, Target, TargetEdit};
            let (target, edit) = match action {
                Action::Close => {
                    self.library_window = None;
                    break;
                }
                Action::SetScope(scope) => {
                    self.settings.slideshow.scope = scope;
                    self.sync_slideshow();
                    self.save_settings();
                    continue;
                }
                Action::Edit { target, edit } => (target, edit),
                Action::AddFiles => (Target::All, TargetEdit::AddFiles),
                Action::AddRecent(paths) => (Target::All, TargetEdit::AddRecent(paths)),
                Action::RemoveSlides(paths) => (Target::All, TargetEdit::RemoveSlides(paths)),
                Action::MoveSlide { path, direction } => {
                    (Target::All, TargetEdit::MoveSlide { path, direction })
                }
                Action::Configure {
                    interval,
                    random,
                    start,
                } => {
                    let folder = self.settings.slideshow.folder.clone();
                    (
                        Target::All,
                        TargetEdit::Configure {
                            interval,
                            inherit_interval: false,
                            random,
                            start,
                            folder,
                        },
                    )
                }
                Action::Pause => (Target::All, TargetEdit::Pause),
                Action::Next => (Target::All, TargetEdit::Next),
            };
            if let Err(error) = self.edit_rotation(target, edit) {
                show_error(
                    self.library_window
                        .as_ref()
                        .map_or(self.owner, |window| window.hwnd()),
                    "无法更新轮播。",
                    &error,
                );
            }
        }
        self.refresh_library();
    }

    fn rotation_target(target: &library::Target) -> rotation::RotationTarget {
        match target {
            library::Target::All => rotation::RotationTarget::All,
            library::Target::Monitor(id) => rotation::RotationTarget::Monitor(id.clone()),
        }
    }

    fn library_target(target: &rotation::RotationTarget) -> library::Target {
        match target {
            rotation::RotationTarget::All => library::Target::All,
            rotation::RotationTarget::Monitor(id) => library::Target::Monitor(id.clone()),
        }
    }

    fn edit_rotation(&mut self, target: library::Target, edit: library::TargetEdit) -> Result<()> {
        use library::TargetEdit;
        let owner = self
            .library_window
            .as_ref()
            .map_or(self.owner, |window| window.hwnd());
        let key = Self::rotation_target(&target);
        let mut refresh = false;
        let mut start_requested = false;
        match edit {
            TargetEdit::Next => {
                self.cancel_startup_restore();
                self.sync_slideshow();
                let deferred = self.save_deferred.replace(true);
                let result = self.advance_target(&key);
                self.finish_rotation_save(deferred);
                return result.map(|_| ());
            }
            TargetEdit::AddFiles => {
                let paths = choose_images(owner)?;
                if paths.is_empty() {
                    return Ok(());
                }
                rotation_app::edit(&mut self.settings, &target, |value| {
                    slideshow::add_paths(value, paths);
                });
            }
            TargetEdit::AddRecent(paths) => {
                rotation_app::edit(&mut self.settings, &target, |value| {
                    slideshow::add_paths(value, paths);
                });
            }
            TargetEdit::RemoveSlides(paths) => {
                rotation_app::edit(&mut self.settings, &target, |value| {
                    value
                        .paths
                        .retain(|item| !paths.iter().any(|path| item.eq_ignore_ascii_case(path)));
                    if value.folder.is_none() && value.paths.is_empty() {
                        value.running = false;
                    }
                    if value.last_path.as_ref().is_some_and(|item| {
                        paths.iter().any(|path| item.eq_ignore_ascii_case(path))
                    }) {
                        value.last_path = None;
                    }
                    value.current_index = value
                        .last_path
                        .as_ref()
                        .and_then(|path| {
                            value
                                .paths
                                .iter()
                                .position(|item| item.eq_ignore_ascii_case(path))
                        })
                        .unwrap_or(0);
                });
            }
            TargetEdit::MoveSlide { path, direction } => {
                rotation_app::edit(&mut self.settings, &target, |value| {
                    library::move_slide(value, &path, direction);
                });
            }
            TargetEdit::Configure {
                interval,
                inherit_interval,
                random,
                start,
                folder,
            } => {
                let inherit = matches!(&target, library::Target::Monitor(_))
                    && (inherit_interval || interval.trim().is_empty());
                let seconds = if inherit {
                    self.settings.slideshow.interval_seconds
                } else {
                    interval
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .filter(|n| (slideshow::MIN_INTERVAL..=slideshow::MAX_INTERVAL).contains(n))
                        .ok_or_else(|| {
                            Error::new(E_INVALIDARG, "请输入 5 到 86400 之间的整数秒数。")
                        })?
                };
                let mut value = rotation_app::settings(&self.settings, &target);
                value.interval_seconds = seconds;
                value.random_order = random;
                value.folder = folder;
                if start {
                    value.running = true;
                }
                rotation_app::store(&mut self.settings, &target, value, inherit);
                start_requested = start;
                refresh = start;
            }
            TargetEdit::ChooseFolder { mut source } => {
                let Some(path) = choose_folder(owner)? else {
                    return Ok(());
                };
                source.path = path.to_string_lossy().into_owned();
                rotation_app::edit(&mut self.settings, &target, |value| {
                    value.folder = Some(source)
                });
                refresh = true;
            }
            TargetEdit::RefreshFolder { source } => {
                rotation_app::edit(&mut self.settings, &target, |value| {
                    value.folder = Some(source)
                });
                refresh = true;
            }
            TargetEdit::SetSource(source) => {
                rotation_app::edit(&mut self.settings, &target, |value| value.folder = source);
                refresh = true;
            }
            TargetEdit::Pause => {
                rotation_app::edit(&mut self.settings, &target, |value| value.running = false);
                self.rotation_start.remove(&key);
            }
        }
        self.sync_slideshow();
        if refresh {
            self.rotation.refresh(&key, Instant::now());
        }
        if start_requested {
            self.cancel_startup_restore();
            // Explicit Start can replace a manually selected video, after a folder snapshot is ready.
            self.rotation
                .set_pause(&key, rotation::PauseReason::Manual, false, Instant::now());
            self.rotation.set_pause(
                &key,
                rotation::PauseReason::ApplyError,
                false,
                Instant::now(),
            );
            self.rotation_start.insert(key);
        }
        let deferred = self.save_deferred.replace(true);
        self.save_settings();
        self.rotation_tick(false);
        self.finish_rotation_save(deferred);
        Ok(())
    }

    fn finish_rotation_save(&self, deferred: bool) {
        self.save_deferred.set(deferred);
        if !deferred && self.save_pending.replace(false) {
            self.save_settings();
        }
    }

    fn advance_target(&mut self, target: &rotation::RotationTarget) -> Result<bool> {
        let now = Instant::now();
        let candidates = self.rotation.next_candidates(target, now);
        if candidates.is_empty()
            && self
                .rotation
                .runtime(target)
                .is_some_and(|runtime| runtime.scanning())
        {
            return Ok(false);
        }
        let mut last_error = None;
        for entry in candidates {
            let path = PathBuf::from(&entry.path);
            // Engine and every application boundary independently reject videos.
            if !slideshow::is_image(&path) {
                continue;
            }
            let result = match target {
                rotation::RotationTarget::All => {
                    let mut candidate = self.settings.clone();
                    if candidate.image.mode == config::ImageDisplayMode::Crop {
                        candidate.image = config::ImageSettings::default();
                    }
                    self.apply_candidate(path, candidate)
                }
                rotation::RotationTarget::Monitor(id) => {
                    let connected = monitors::enumerate()?;
                    let mut image = self
                        .settings
                        .monitor_assignments
                        .iter()
                        .find(|entry| entry.id == *id)
                        .map(image_assignment::settings)
                        .unwrap_or_else(|| self.settings.image.clone());
                    if image.mode == config::ImageDisplayMode::Crop {
                        image = config::ImageSettings::default();
                    }
                    self.apply_monitor_image_with_origin(&path, Some(id), image, &connected, false)
                }
            };
            match result {
                Ok(()) => {
                    self.rotation.applied(target, &entry.path, now);
                    let index = self
                        .rotation
                        .runtime(target)
                        .and_then(|runtime| runtime.current_index())
                        .unwrap_or(0);
                    rotation_app::current(
                        &mut self.settings,
                        &Self::library_target(target),
                        &entry.path,
                        index,
                    );
                    self.rotation_start.remove(target);
                    self.save_settings();
                    return Ok(true);
                }
                Err(error) => {
                    self.rotation.failed(target, &entry.path);
                    last_error = Some(error);
                }
            }
        }
        self.rotation.exhausted(target, now);
        self.rotation_start.remove(target);
        let detail = self
            .rotation
            .runtime(target)
            .and_then(|runtime| runtime.last_error.clone())
            .unwrap_or_else(|| "轮播来源中没有可用图片，请添加图片或修复失效路径。".into());
        Err(last_error.unwrap_or_else(|| Error::new(E_FAIL, detail)))
    }

    fn advance_slide(&mut self) -> Result<()> {
        self.sync_slideshow();
        let deferred = self.save_deferred.replace(true);
        let targets = self.rotation.running_targets();
        let mut error = None;
        for target in targets {
            if let Err(failure) = self.advance_target(&target) {
                error = Some(failure);
            }
        }
        self.finish_rotation_save(deferred);
        error.map_or(Ok(()), Err)
    }

    fn sync_slideshow(&mut self) {
        use rotation::{PauseReason, RotationTarget};
        let Ok(connected) = monitors::enumerate() else {
            return;
        };
        let ids = connected
            .iter()
            .map(|monitor| monitor.id.clone())
            .collect::<Vec<_>>();
        let now = Instant::now();
        self.rotation.sync(&self.settings, &ids, now);
        let targets = self
            .rotation
            .runtimes()
            .map(|(target, _)| target.clone())
            .collect::<Vec<_>>();
        for target in targets {
            let monitor = match &target {
                RotationTarget::All => None,
                RotationTarget::Monitor(id) => Some(id.as_str()),
            };
            let fullscreen = if let Some(id) = monitor {
                full_screen_monitor(self.owner, id, &connected)
            } else {
                connected
                    .iter()
                    .any(|display| full_screen_monitor(self.owner, &display.id, &connected))
            };
            self.rotation.set_pause(
                &target,
                PauseReason::Locked,
                SUSPENDED.get() || (LOCKED.get() && self.settings.video.pause_on_lock),
                now,
            );
            self.rotation.set_pause(
                &target,
                PauseReason::Fullscreen,
                self.settings.video.pause_on_fullscreen && fullscreen,
                now,
            );
            self.rotation.set_pause(
                &target,
                PauseReason::Video,
                self.videos.occupies(monitor),
                now,
            );
        }
    }

    fn rotation_tick(&mut self, timed: bool) {
        use rotation::PauseReason;
        let deferred = self.save_deferred.replace(true);
        self.sync_slideshow();
        let now = Instant::now();
        self.rotation.poll(now);
        let mut targets = self
            .rotation
            .runtimes()
            .filter(|(target, runtime)| {
                let requested = self.rotation_start.contains(*target);
                let blocked = [
                    PauseReason::InactiveScope,
                    PauseReason::Disconnected,
                    PauseReason::Locked,
                    PauseReason::Fullscreen,
                    PauseReason::Manual,
                    PauseReason::ScanError,
                ]
                .iter()
                .any(|reason| runtime.pause_reasons.contains(reason));
                runtime.running
                    && !blocked
                    && !runtime.snapshot.entries.is_empty()
                    && (requested || runtime.needs_initial_image())
            })
            .map(|(target, _)| target.clone())
            .collect::<Vec<_>>();
        if timed {
            for target in self.rotation.due(now) {
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
        }
        for target in targets {
            if let Err(error) = self.advance_target(&target) {
                show_error(self.owner, "轮播已暂停，当前壁纸保留。", &error);
            }
        }
        self.rotation_start.retain(|target| {
            self.rotation
                .runtime(target)
                .is_some_and(|runtime| runtime.running)
        });
        self.finish_rotation_save(deferred);
    }

    fn refresh_rotation_sources(&mut self) {
        self.sync_slideshow();
        let targets = self
            .rotation
            .runtimes()
            .map(|(target, _)| target.clone())
            .collect::<Vec<_>>();
        for target in targets {
            self.rotation.refresh(&target, Instant::now());
        }
        self.refresh_library();
    }

    fn refresh_library(&mut self) {
        let Some(window) = self.library_window.as_mut() else {
            return;
        };
        let connected = monitors::enumerate().unwrap_or_default();
        let target = window.target();
        let monitor = match &target {
            library::Target::All => None,
            library::Target::Monitor(id) => Some(id.as_str()),
        };
        window.refresh_with_monitors(&self.settings, &connected, self.videos.occupies(monitor));
        for (key, runtime) in self.rotation.runtimes() {
            let target = Self::library_target(key);
            let paths = runtime
                .snapshot
                .entries
                .iter()
                .map(|entry| entry.path.clone())
                .collect::<Vec<_>>();
            let mut status = format!(
                "已载入 {} 张图片；失效 {} 张；已跳过 {} 项。",
                paths.len(),
                runtime.invalid.len(),
                runtime.snapshot.skipped
            );
            if runtime.scanning() {
                status.push_str(" 正在扫描…");
            }
            if runtime.snapshot.truncated {
                status.push_str(" 来源过大，已截断为前 10000 项。");
            }
            if let Some(error) = &runtime.last_error {
                status.push_str(&format!(" 已暂停：{error}。"));
            } else if runtime
                .pause_reasons
                .contains(&rotation::PauseReason::Disconnected)
            {
                status.push_str(" 目标显示器已断开。");
            } else if runtime
                .pause_reasons
                .contains(&rotation::PauseReason::Locked)
            {
                status.push_str(" 锁屏或休眠暂停。");
            } else if runtime
                .pause_reasons
                .contains(&rotation::PauseReason::Fullscreen)
            {
                status.push_str(" 全屏应用期间暂停。");
            }
            window.refresh_source(&target, &paths, &status, runtime.scanning());
            window.refresh_failures(&target, &runtime.invalid);
        }
    }

    fn apply_manual(&mut self, path: PathBuf) {
        self.cancel_startup_restore();
        self.apply_with_origin(path, true);
    }

    /// 用户选择新壁纸或轮播操作后取消尚未执行的启动恢复。
    fn cancel_startup_restore(&mut self) {
        self.startup_restore_at = None;
        self.startup_restore_attempts = 0;
        self.startup_restore_path = None;
        self.startup_restore_slideshow = false;
        self.startup_restore_in_flight = false;
    }

    /// 启动资源未就绪时延后重试，达到次数上限后再提示用户。
    fn retry_startup_restore(&mut self, message: &str, error: &Error) {
        if self.startup_restore_attempts < 5 {
            self.startup_restore_at = Some(Instant::now() + Duration::from_secs(2));
        } else {
            self.startup_restore_path = None;
            self.startup_restore_slideshow = false;
            self.startup_restore_in_flight = false;
            show_error(self.owner, message, error);
        }
    }

    fn open_settings(&mut self) {
        if let Some(window) = current_settings_window() {
            unsafe {
                let _ = ShowWindow(window, SW_SHOW);
                let _ = SetForegroundWindow(window);
            }
            return;
        }
        match open_settings_window(
            self.owner,
            &self.settings.video,
            self.settings.startup_enabled,
        ) {
            Ok(_) => {}
            Err(error) => show_error(self.owner, "无法打开设置窗口。", &error),
        }
    }

    fn set_settings(&mut self, flags: usize) {
        settings_update::apply(&mut self.settings, flags);
        self.videos.policies(
            self.settings.video.pause_on_fullscreen,
            self.settings.video.pause_on_lock,
        );
        for entry in &mut self.settings.monitor_assignments {
            if let Some(video) = &mut entry.video {
                video.pause_on_fullscreen = self.settings.video.pause_on_fullscreen;
                video.pause_on_lock = self.settings.video.pause_on_lock;
            }
        }
        let startup_enabled = flags & (1 << 14) != 0;
        match startup::set_enabled(startup_enabled) {
            Ok(()) => self.settings.startup_enabled = startup_enabled,
            Err(error) => show_error(self.owner, "开机启动设置失败。", &error),
        }
        self.save_settings();
        self.update_or_pause();
    }

    fn open_gallery(&mut self) {
        if self
            .gallery_window
            .as_ref()
            .is_some_and(|window| window.show())
        {
            return;
        }
        self.gallery_import = None;
        self.gallery_window = None;
        match gallery::Gallery::open(self.owner, &self.settings) {
            Ok(window) => self.gallery_window = Some(window),
            Err(error) => show_error(self.owner, "无法打开我的壁纸。", &error),
        }
    }

    fn gallery_feedback(&mut self, message: &str) {
        if let Some(window) = &mut self.gallery_window {
            window.feedback(message);
        }
    }

    fn gallery_actions(&mut self) {
        let Some(window) = &mut self.gallery_window else {
            return;
        };
        let owner = window.hwnd();
        for action in window.take_actions() {
            use gallery::Action;
            match action {
                Action::Import => match choose_files(owner, false) {
                    Ok(paths) => self.import_gallery_files(paths),
                    Err(error) => self.gallery_feedback(&format!("无法打开文件选择器。{error}")),
                },
                Action::ImportFolder => match choose_folder(owner) {
                    Ok(Some(path)) => self.import_gallery_files(vec![path]),
                    Ok(None) => {}
                    Err(error) => self.gallery_feedback(&format!("无法打开文件夹选择器。{error}")),
                },
                Action::Drop(paths) => self.import_gallery_files(paths),
                Action::Relink(path) => self.gallery_relink(path),
                Action::ClearInvalid => self.gallery_clear_invalid(),
                Action::Apply(selection) => {
                    self.gallery_feedback("正在应用壁纸…");
                    match self.apply_gallery_selection(selection) {
                        Ok(true) => self.gallery_feedback("壁纸已应用。"),
                        Ok(false) => self.gallery_feedback("正在加载视频壁纸…"),
                        Err(error) => self.gallery_feedback(&format!("应用壁纸失败。{error}")),
                    }
                }
                Action::Crop(selection) => {
                    if let Err(error) = self.open_gallery_crop(selection) {
                        self.gallery_feedback(&format!("无法调整裁剪。{error}"));
                    }
                }
                Action::AddToSlideshow(path) => {
                    let before = self.settings.slideshow.paths.len();
                    slideshow::add_paths(
                        &mut self.settings.slideshow,
                        [path.to_string_lossy().into_owned()],
                    );
                    let added = self.settings.slideshow.paths.len() != before;
                    if added {
                        self.save_settings();
                    }
                    self.gallery_feedback(if added {
                        "已加入轮播。"
                    } else {
                        "这张图片已在轮播中。"
                    });
                }
                Action::RemoveRecent(path) => {
                    self.settings.recent_media.retain(|item| {
                        !Path::new(&item.path)
                            .as_os_str()
                            .eq_ignore_ascii_case(path.as_os_str())
                    });
                    self.save_settings();
                }
                Action::ClearRecent => {
                    self.settings.recent_media.clear();
                    self.save_settings();
                }
                Action::Settings => self.open_settings(),
                Action::Slideshow => self.open_library(),
                Action::Close => {
                    self.gallery_import = None;
                    self.crop_window = None;
                    self.gallery_window = None;
                    break;
                }
            }
        }
    }

    fn import_gallery_files(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() || self.gallery_import.is_some() {
            return;
        }
        let Some(window) = self.gallery_window.as_mut() else {
            return;
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        let owner = self.owner.0 as usize;
        let worker = std::thread::Builder::new()
            .name("wallpaper-folder-import".into())
            .spawn(move || {
                let mut result = GalleryImport {
                    paths: Vec::new(),
                    skipped: 0,
                    truncated: false,
                    errors: Vec::new(),
                };
                let mut seen = std::collections::HashSet::new();
                for path in paths {
                    let candidates = if path.is_dir() {
                        let source = config::FolderSource {
                            path: path.to_string_lossy().into_owned(),
                            recursive: false,
                            sort: config::FolderSort::Name,
                            include_hidden: false,
                        };
                        let scan = folder::scan(
                            &source,
                            folder::ScanPurpose::Library,
                            folder::ScanLimits::default(),
                        );
                        result.skipped = result.skipped.saturating_add(scan.skipped);
                        result.truncated |= scan.truncated;
                        if let Some(error) = scan.error {
                            result.errors.push(error);
                        }
                        scan.entries
                            .into_iter()
                            .map(|entry| PathBuf::from(entry.path))
                            .collect()
                    } else if path.is_file() && (is_video(&path) || slideshow::is_image(&path)) {
                        vec![path]
                    } else {
                        result.skipped = result.skipped.saturating_add(1);
                        Vec::new()
                    };
                    for path in candidates {
                        if seen.insert(path.to_string_lossy().to_lowercase()) {
                            if result.paths.len() == 10_000 {
                                result.truncated = true;
                                break;
                            }
                            result.paths.push(path);
                        }
                    }
                    if result.truncated && result.paths.len() == 10_000 {
                        break;
                    }
                }
                if sender.send(result).is_ok() {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(owner as *mut _)),
                            FOLDER_SCAN_MESSAGE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            });
        match worker {
            Ok(_) => {
                window.set_importing(true);
                self.gallery_import = Some(receiver);
                self.gallery_feedback("正在扫描文件夹，请稍候…");
            }
            Err(error) => self.gallery_feedback(&format!("无法启动目录扫描。{error}")),
        }
    }

    fn finish_gallery_import(&mut self) {
        let Some(receiver) = &self.gallery_import else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(_) => {
                self.gallery_import = None;
                if let Some(window) = &mut self.gallery_window {
                    window.set_importing(false);
                }
                self.gallery_feedback("目录扫描未完成，请重试。");
                return;
            }
        };
        self.gallery_import = None;
        let Some(window) = &mut self.gallery_window else {
            return;
        };
        window.set_importing(false);
        let count = result.paths.len();
        for path in result.paths.iter().take(100).rev() {
            config::remember_recent(&mut self.settings, media_entry(path));
        }
        window.refresh(&self.settings);
        window.add_imports(result.paths);
        self.save_settings();
        self.gallery_feedback(&format!(
            "扫描到 {count} 项，已导入最近库前 {} 项，跳过 {} 项。{}{}",
            count.min(100),
            result.skipped,
            if result.truncated {
                "已达到 10,000 项上限。"
            } else {
                ""
            },
            result.errors.join("；")
        ));
    }

    fn open_gallery_crop(&mut self, selection: gallery::Selection) -> Result<()> {
        if let Some(window) = &self.crop_window {
            window.show();
            return Ok(());
        }
        let connected = monitors::enumerate()?;
        let monitor = if let Some(id) = selection.target.as_deref() {
            image_assignment::selected(&connected, Some(id))?[0]
        } else {
            monitors::target(&connected, None).ok_or(E_FAIL)?
        };
        let all_screens = selection.target.is_none();
        let targets = if all_screens {
            connected
                .iter()
                .map(|monitor| crop::Target {
                    id: monitor.id.clone(),
                    size: monitor.size(),
                    name: monitor.name.clone(),
                    all_screens: true,
                })
                .collect()
        } else {
            vec![crop::Target {
                id: monitor.id.clone(),
                size: monitor.size(),
                name: monitor.name.clone(),
                all_screens: false,
            }]
        };
        let initial = selection
            .video_crops
            .get(&monitor.id)
            .copied()
            .or(selection.crop);
        let owner = self
            .gallery_window
            .as_ref()
            .map_or(self.owner, |window| window.hwnd());
        self.crop_window = Some(crop::CropWindow::open(
            owner,
            self.owner,
            &selection.path,
            initial,
            selection.crop_lock,
            COLORREF(unsafe { GetSysColor(COLOR_BACKGROUND) }),
            crop::Target {
                id: monitor.id.clone(),
                size: monitor.size(),
                name: monitor.name.clone(),
                all_screens,
            },
            targets,
            selection.video_crops.clone(),
        )?);
        Ok(())
    }

    fn finish_crop(&mut self, outcome: usize, hwnd: HWND) {
        let Some(window) = self
            .crop_window
            .as_mut()
            .filter(|window| window.hwnd() == hwnd)
        else {
            return;
        };
        let selection = if outcome != 0 {
            window.take_result()
        } else {
            None
        };
        self.crop_window = None;
        let Some(selection) = selection else { return };
        if !selection.target.all_screens
            && !monitors::enumerate().is_ok_and(|monitors| {
                monitors
                    .iter()
                    .any(|monitor| monitor.id == selection.target.id)
            })
        {
            self.gallery_feedback("目标显示器已断开，请重新打开裁剪。");
            return;
        }
        let result = picture::source_identity(&selection.path);
        if result.as_ref().is_err() || result.ok().as_ref() != Some(&selection.source_id) {
            self.gallery_feedback("源文件已更改，请重新打开裁剪。");
            return;
        }
        if let Some(window) = &mut self.gallery_window {
            window.set_crop(
                &selection.path,
                selection.crop,
                selection.lock_ratio,
                (!selection.target.all_screens).then_some(selection.target.id.as_str()),
                &selection.source_id,
                &selection.monitor_crops,
            );
        }
    }

    fn apply_gallery_selection(&mut self, selection: gallery::Selection) -> Result<bool> {
        let path = selection.path;
        if !path.is_file() {
            return Err(Error::new(E_INVALIDARG, "源文件已移动或删除，请重新选择。"));
        }
        self.cancel_startup_restore();
        if is_video(&path) {
            let source_id = picture::source_identity(&path)?;
            if selection.video_mode == config::VideoDisplayMode::Manual
                && selection
                    .video_crop_source_id
                    .as_deref()
                    .is_some_and(|saved| saved != source_id)
            {
                return Err(Error::new(
                    E_INVALIDARG,
                    "视频文件已更改，请重新打开裁剪并确认选区。",
                ));
            }
            let crop_is_current =
                selection.video_crop_source_id.as_deref() == Some(source_id.as_str());
            let mut candidate = self.settings.clone();
            candidate.video.target = selection
                .target
                .as_ref()
                .map_or(config::VideoTarget::All, |id| {
                    config::VideoTarget::Monitor(id.clone())
                });
            candidate.video.mute = selection.mute;
            candidate.video.loop_playback = selection.looping;
            candidate.video.display_mode = selection.video_mode;
            candidate.video.crop_lock_to_monitor = selection.crop_lock;
            candidate.video.volume = selection.volume;
            candidate.video.audio_monitor = selection.audio_monitor;
            candidate.video.crop = if selection.video_mode == config::VideoDisplayMode::Manual {
                Some(if crop_is_current {
                    selection
                        .target
                        .as_deref()
                        .and_then(|id| selection.video_crops.get(id).copied())
                        .or(selection.crop)
                        .unwrap_or(config::CropRect::FULL)
                } else {
                    config::CropRect::FULL
                })
            } else {
                None
            };
            candidate.video.crop_overrides =
                if crop_is_current && selection.video_mode == config::VideoDisplayMode::Manual {
                    selection.video_crops
                } else {
                    Default::default()
                };
            candidate.video.crop_source_id = candidate.video.crop.map(|_| source_id);
            self.apply_candidate(path, candidate)?;
            if self.videos.loading() {
                self.videos.report_pending();
                return Ok(false);
            }
            return Ok(true);
        }
        if !slideshow::is_image(&path) {
            return Err(Error::new(E_INVALIDARG, "请选择 JPG、PNG 或 BMP 图片。"));
        }
        let connected = monitors::enumerate()?;
        let mut image = config::ImageSettings {
            mode: selection.mode,
            ..Default::default()
        };
        if image.mode == config::ImageDisplayMode::Crop {
            image.crop = Some(selection.crop.unwrap_or(config::CropRect::FULL));
            image.crop_source_id = Some(picture::source_identity(&path)?);
            image.crop_monitor_id = selection.target.clone();
            image.crop_lock_to_monitor = selection.crop_lock;
        }
        if selection.target.is_none() && image.mode != config::ImageDisplayMode::Crop {
            let mut candidate = self.settings.clone();
            candidate.image = image;
            rotation_app::pause_manual(&mut candidate, None);
            self.apply_candidate(path, candidate)?;
        } else {
            self.apply_monitor_image(&path, selection.target.as_deref(), image, &connected)?;
        }
        Ok(true)
    }

    fn apply_monitor_image(
        &mut self,
        path: &Path,
        target: Option<&str>,
        image: config::ImageSettings,
        connected: &[monitors::Monitor],
    ) -> Result<()> {
        self.apply_monitor_image_with_origin(path, target, image, connected, true)
    }

    fn apply_monitor_image_with_origin(
        &mut self,
        path: &Path,
        target: Option<&str>,
        image: config::ImageSettings,
        connected: &[monitors::Monitor],
        manual: bool,
    ) -> Result<()> {
        if !slideshow::is_image(path) {
            return Err(Error::new(E_INVALIDARG, "轮播只支持图片。"));
        }
        let locations = self
            .locations
            .as_ref()
            .ok_or_else(|| Error::new(E_FAIL, "用户缓存目录不可用，无法生成显示器图片。"))?;
        let mut candidate = self.settings.clone();
        image_assignment::begin_independent(&mut candidate, connected)?;
        image_assignment::assign(
            &mut candidate.monitor_assignments,
            connected,
            target,
            path,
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
        self.clear_videos(target);
        candidate.per_monitor_images = true;
        candidate.image = image;
        if manual {
            rotation_app::pause_manual(&mut candidate, target);
        }
        for entry in &mut candidate.monitor_assignments {
            if target.is_none_or(|id| id == entry.id) {
                entry.video = None;
            }
        }
        if target.is_none() {
            candidate.main_image = Some(path.to_string_lossy().into_owned());
        }
        self.settings = candidate;
        self.record_media(path);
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
            .main_image
            .as_deref()
            .or_else(|| {
                candidate
                    .current_media
                    .as_ref()
                    .filter(|item| item.kind == config::MediaKind::Image)
                    .map(|item| item.path.as_str())
            })
            .filter(|path| Path::new(path).is_file())
            .map(str::to_owned);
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
            if entry
                .media_path
                .as_deref()
                .is_some_and(|p| is_video(Path::new(p)))
            {
                continue;
            }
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
            let mut report = cache::clean(&locations.cache_dir, &protected)
                .map_err(|e| Error::new(E_FAIL, e.to_string()))?;
            match thumbs::clean(&locations.thumb_dir, 0) {
                Ok(thumbnails) => {
                    report.removed += thumbnails.removed;
                    report.retained += thumbnails.retained;
                    report.freed_bytes = report.freed_bytes.saturating_add(thumbnails.freed_bytes);
                    report.failures.extend(thumbnails.failures);
                }
                Err(error) => report.failures.push(format!("缩略图缓存清理失败：{error}")),
            }
            Ok::<_, Error>(report)
        })();
        match result {
            Ok(report) => {
                let message = format!(
                    "已清理 {} 个未使用缓存，释放 {} 字节。保留 {} 个正在使用、无法确认归属或已修改的文件。{}",
                    report.removed,
                    report.freed_bytes,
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
        self.cancel_startup_restore();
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
                self.gallery_window = None;
                self.clear_videos(None);
                self.rotation = rotation::RotationEngine::default();
                self.rotation_start.clear();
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
        if self.save_deferred.get() {
            self.save_pending.set(true);
            return;
        }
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

    fn apply(&mut self, path: PathBuf) -> Result<()> {
        if is_video(&path) {
            self.stage_video(path, self.settings.clone(), true)
        } else {
            let mut candidate = self.settings.clone();
            let same_media = candidate
                .current_media
                .as_ref()
                .is_some_and(|media| Path::new(&media.path) == path);
            if !same_media {
                candidate.image.crop = None;
                candidate.image.crop_source_id = None;
                candidate.image.crop_monitor_id = None;
                if candidate.image.mode == config::ImageDisplayMode::Crop {
                    candidate.image.mode = config::ImageDisplayMode::Fill;
                }
            }
            self.apply_candidate(path, candidate)
        }
    }

    fn apply_with_origin(&mut self, path: PathBuf, manual: bool) {
        let mut candidate = self.settings.clone();
        if manual && !is_video(&path) {
            rotation_app::pause_manual(&mut candidate, None);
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
        if is_video(&path)
            && !self
                .settings
                .current_media
                .as_ref()
                .is_some_and(|media| Path::new(&media.path) == path)
        {
            candidate.video.crop = None;
            candidate.video.crop_source_id = None;
            candidate.video.crop_overrides.clear();
            candidate.video.display_mode = config::VideoDisplayMode::Fill;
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
        self.clear_videos(None);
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
        candidate.main_image = Some(path.to_string_lossy().into_owned());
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

fn media_entry(path: &Path) -> config::MediaEntry {
    config::MediaEntry {
        path: path.to_string_lossy().into_owned(),
        kind: if is_video(path) {
            config::MediaKind::Video
        } else {
            config::MediaKind::Image
        },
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
        Instance(unsafe { CreateMutexW(None, false, w!("Local\\LightShade.2B2703D7")) }?);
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
        gallery_window: None,
        gallery_import: None,
        rotation: rotation::RotationEngine::new(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(1, |d| d.as_nanos() as u64),
        ),
        rotation_start: std::collections::HashSet::new(),
        save_deferred: Cell::new(false),
        save_pending: Cell::new(false),
        videos: video_registry::VideoRegistry::default(),
        picture_preview: None,
        notifications: None,
        startup_restore_at: None,
        startup_restore_attempts: 0,
        startup_restore_path: None,
        startup_restore_slideshow: false,
        startup_restore_in_flight: false,
        startup_check_at: None,
        startup_check_attempts: 0,
    };
    let first_run = matches!(load_result, config::LoadResult::Missing(_));
    if first_run {
        app.save_settings();
    }
    if let config::LoadResult::Recovered(_, message) = &load_result {
        let detail = Error::new(E_FAIL, message.clone());
        show_error(owner, "LightShade 配置需要恢复。", &detail);
        // 保留损坏文件备份后写入恢复配置，避免每次启动重复提示。
        app.save_settings();
    } else if !first_run
        && app
            .locations
            .as_ref()
            .is_some_and(config::Paths::needs_migration)
    {
        app.save_settings();
    }
    match path {
        Some(path) => app.apply_manual(path),
        None if app.settings.per_monitor_images => {
            // 登录阶段资源管理器和桌面壁纸服务可能尚未就绪，延迟恢复并在失败时重试，
            // 避免启动时先弹出错误而随后又正常进入。
            app.startup_restore_at = Some(Instant::now() + Duration::from_secs(2));
        }
        None => {
            let restored = app
                .settings
                .current_media
                .as_ref()
                .map(|media| PathBuf::from(&media.path));
            if let Some(path) = restored.filter(|path| path.is_file()) {
                app.startup_restore_path = Some(path);
                app.startup_restore_at = Some(Instant::now() + Duration::from_secs(2));
            } else if app.settings.slideshow.running {
                app.startup_restore_slideshow = true;
                app.startup_restore_at = Some(Instant::now() + Duration::from_secs(2));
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

    if app.settings.startup_enabled {
        app.startup_check_at = Some(Instant::now() + Duration::from_secs(2));
    }
    if open_settings {
        app.open_settings();
    } else if interactive_choose {
        app.open_gallery();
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
                    .filter(|&hwnd| message.hwnd == hwnd || IsChild(hwnd, message.hwnd).as_bool())
                    .is_some_and(|hwnd| IsDialogMessageW(hwnd, &message).as_bool());
                let crop_handled = !settings_handled
                    && app.crop_window.as_ref().is_some_and(|window| {
                        (message.hwnd == window.hwnd()
                            || IsChild(window.hwnd(), message.hwnd).as_bool())
                            && IsDialogMessageW(window.hwnd(), &message).as_bool()
                    });
                let library_handled = !settings_handled
                    && !crop_handled
                    && app.library_window.as_ref().is_some_and(|window| {
                        (message.hwnd == window.hwnd()
                            || IsChild(window.hwnd(), message.hwnd).as_bool())
                            && IsDialogMessageW(window.hwnd(), &message).as_bool()
                    });
                let gallery_handled = !settings_handled
                    && !crop_handled
                    && !library_handled
                    && app.gallery_window.as_ref().is_some_and(|window| {
                        (message.hwnd == window.hwnd()
                            || IsChild(window.hwnd(), message.hwnd).as_bool())
                            && IsDialogMessageW(window.hwnd(), &message).as_bool()
                    });
                if !settings_handled && !crop_handled && !library_handled && !gallery_handled {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            },
        }
        let commands = FORWARDED.with(|queue| std::mem::take(&mut *queue.borrow_mut()));
        for command in commands {
            match command {
                launch::Command::Choose => app.open_gallery(),
                launch::Command::File(path) => app.apply_manual(path),
                launch::Command::Settings => app.open_settings(),
            }
        }
        app.finish_gallery_import();
        let events = PENDING.replace(Pending::EMPTY);
        let user_activity = events.choose
            || events.open_gallery
            || events.menu_at.is_some()
            || events.gallery_action
            || events.library_action
            || events.image_mode.is_some()
            || events.crop_complete.is_some()
            || events.display_changed
            || events.shell_changed;
        if !app.settings.startup_enabled {
            app.startup_check_at = None;
            app.startup_check_attempts = 0;
        }
        if app.startup_check_at.is_some_and(|at| Instant::now() >= at) {
            app.startup_check_attempts = app.startup_check_attempts.saturating_add(1);
            let result = startup::status().and_then(|status| {
                if status == startup::Status::Enabled {
                    Ok(())
                } else {
                    startup::set_enabled(true)
                }
            });
            match result {
                Ok(()) => {
                    app.startup_check_at = None;
                    app.startup_check_attempts = 0;
                }
                Err(_) if app.startup_check_attempts < 5 => {
                    app.startup_check_at = Some(Instant::now() + Duration::from_secs(2));
                }
                Err(error) => {
                    app.startup_check_at = None;
                    show_error(owner, "开机启动快捷方式无法自动修复。", &error);
                }
            }
        }
        if !user_activity
            && app
                .startup_restore_at
                .is_some_and(|at| Instant::now() >= at)
        {
            app.startup_restore_at = None;
            app.startup_restore_attempts = app.startup_restore_attempts.saturating_add(1);
            if app.settings.per_monitor_images {
                match app.restore_monitor_images() {
                    Err(error) => {
                        app.retry_startup_restore("无法恢复显示器图片。", &error);
                    }
                    Ok(warnings) => {
                        let retryable = warnings
                            .iter()
                            .any(|warning| warning.contains("恢复失败，保留原壁纸："));
                        if retryable {
                            if app.startup_restore_attempts < 5 {
                                app.startup_restore_at =
                                    Some(Instant::now() + Duration::from_secs(2));
                            } else {
                                app.startup_restore_attempts = 0;
                                show_notice(
                                    owner,
                                    &format!("部分显示器图片未能恢复\n\n{}", warnings.join("\n")),
                                );
                            }
                        } else {
                            app.startup_restore_attempts = 0;
                            if !warnings.is_empty() {
                                show_notice(
                                    owner,
                                    &format!("显示器布局提示\n\n{}", warnings.join("\n")),
                                );
                            }
                            app.restore_monitor_videos();
                        }
                    }
                }
            } else if let Some(path) = app.startup_restore_path.clone() {
                match app.apply(path.clone()) {
                    Err(error) => app.retry_startup_restore("无法恢复上次壁纸。", &error),
                    Ok(()) if is_video(&path) && app.videos.loading() => {
                        app.startup_restore_in_flight = true;
                    }
                    Ok(()) => {
                        app.startup_restore_path = None;
                        app.startup_restore_attempts = 0;
                    }
                }
            } else if app.startup_restore_slideshow {
                match app.advance_slide() {
                    Ok(()) => {
                        app.startup_restore_slideshow = false;
                        app.startup_restore_attempts = 0;
                    }
                    Err(error) => app.retry_startup_restore("无法恢复轮播。", &error),
                }
            }
        }
        let action = if let Some(point) = events.menu_at {
            tray.menu(
                app.videos.has_video().then(|| app.videos.manually_paused()),
                app.playback_state(),
                point,
                &app.settings,
            )?
        } else if events.open_gallery {
            Action::Gallery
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
            Action::Gallery => app.open_gallery(),
            Action::Next => {
                app.cancel_startup_restore();
                if let Err(error) = app.advance_slide() {
                    show_error(app.owner, "无法切换轮播图片。", &error);
                }
            }
            Action::Recent(index) => {
                if let Some(item) = app.settings.recent_media.get(index) {
                    app.apply_manual(PathBuf::from(&item.path));
                }
            }
            Action::Toggle if app.videos.has_video() => app.toggle_video(),
            _ => {}
        }
        if events.gallery_action {
            app.gallery_actions();
        }
        if events.library_action {
            app.library_actions();
        }
        if let Some(flags) = events.image_mode {
            if flags & (1 << 15) != 0 {
                app.clean_cache();
            } else if flags & (1 << 16) != 0 {
                app.reset_settings();
            } else {
                app.set_settings(flags);
            }
        }
        if let Some((result, window)) = events.crop_complete {
            app.finish_crop(result, window);
        }
        if events.shell_changed {
            tray.shell_restarted();
        } else {
            let _ = tray.add();
        }
        if events.display_changed || events.shell_changed {
            if app.settings.per_monitor_images {
                // 显示器或资源管理器刚切换时，桌面壁纸服务可能短暂不可用，统一延迟恢复。
                app.startup_restore_attempts = 0;
                app.startup_restore_in_flight = false;
                app.startup_restore_at = Some(Instant::now() + Duration::from_secs(2));
            } else if app.startup_restore_path.is_some() {
                app.startup_restore_attempts = 0;
                app.startup_restore_in_flight = false;
                app.startup_restore_at = Some(Instant::now() + Duration::from_secs(2));
            }
        }
        if events.display_changed
            && let Some(window) = &mut app.gallery_window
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
                video_events::Event::Ended(id) => app.videos.ended(id),
            }
        }
        if events.display_changed || events.shell_changed {
            if let Ok(connected) = monitors::enumerate() {
                app.videos.topology(&connected, events.shell_changed);
            }
        }
        if events.video_timer {
            for id in app.videos.timed_out() {
                app.video_error(
                    id,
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
        if app.startup_restore_at.is_none() && !app.startup_restore_in_flight {
            app.rotation_tick(events.slideshow_timer);
        }
        app.refresh_library();
        let state = app.playback_state();
        tray.set_state(state);
        if let Some(window) = &mut app.gallery_window {
            window.refresh(&app.settings);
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
    Ok(choose_files(owner, true)?
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect())
}

fn choose_folder(owner: HWND) -> Result<Option<PathBuf>> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetTitle(w!("导入壁纸文件夹"))?;
        dialog.SetOptions(
            dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST,
        )?;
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

fn choose_files(owner: HWND, images_only: bool) -> Result<Vec<PathBuf>> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetTitle(if images_only {
            w!("选择轮播图片")
        } else {
            w!("导入壁纸")
        })?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_ALLOWMULTISELECT
                | FOS_FORCEFILESYSTEM
                | FOS_FILEMUSTEXIST
                | FOS_PATHMUSTEXIST,
        )?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: if images_only {
                w!("图片")
            } else {
                w!("壁纸文件")
            },
            pszSpec: if images_only {
                w!("*.jpg;*.jpeg;*.png;*.bmp")
            } else {
                w!("*.jpg;*.jpeg;*.png;*.bmp;*.mp4")
            },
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
            let text = PathBuf::from(OsString::from_wide(path.as_wide()));
            CoTaskMemFree(Some(path.0.cast()));
            paths.push(text);
        }
        Ok(paths)
    }
}
