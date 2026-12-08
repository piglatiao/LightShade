#![windows_subsystem = "windows"]

mod config;
mod crop;
mod crop_geometry;
mod desktop;
mod picture;
mod video;
mod wallpaper;

use std::cell::Cell;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use desktop::DesktopWindow;
use picture::Picture;
use video::{VIDEO_ERROR, VIDEO_READY, Video};
use windows::Win32::{
    Foundation::*,
    Graphics::{
        Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        Gdi::{
            CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_BACKGROUND, COLOR_WINDOW, CreateFontW,
            DEFAULT_CHARSET, DEFAULT_PITCH, DeleteObject, FW_NORMAL, GetSysColor, GetSysColorBrush,
            HGDIOBJ, OUT_DEFAULT_PRECIS, UpdateWindow,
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
const TRAY_KEY_SELECT: u32 = NIN_SELECT | 1;
const TRAY_ICON_ID: u32 = 1;
const PICTURE_TIMER: usize = 1;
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
    playback_error: Option<(WPARAM, HRESULT)>,
    playback_ready: Option<WPARAM>,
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
        playback_error: None,
        playback_ready: None,
        image_mode: None,
        crop_complete: None,
    };
}

thread_local! {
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
        CROP_COMPLETE_MESSAGE => {
            pending(|events| events.crop_complete = Some((wparam.0, HWND(lparam.0 as _))))
        }
        VIDEO_ERROR => pending(|events| {
            events.playback_error = Some((wparam, HRESULT(lparam.0 as i32)));
        }),
        VIDEO_READY => pending(|events| events.playback_ready = Some(wparam)),
        WM_DISPLAYCHANGE => pending(|events| events.display_changed = true),
        WM_TIMER if wparam.0 == PICTURE_TIMER => pending(|events| events.picture_timer = true),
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

    fn menu(&self, paused: Option<bool>, fallback: POINT) -> Result<Action> {
        const CHOOSE: usize = 1;
        const TOGGLE: usize = 2;
        const SETTINGS: usize = 3;
        const EXIT: usize = 4;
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
            let toggle_text = if paused == Some(true) {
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
    static SETTINGS_OWNER: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static SETTINGS_MODE: Cell<usize> = const { Cell::new(0) };
    static SETTINGS_LOOP: Cell<bool> = const { Cell::new(true) };
    static SETTINGS_MUTE: Cell<bool> = const { Cell::new(true) };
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
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let font_height = -((10 * dpi + 36) / 72);
            let normal_font = CreateFontW(
                font_height,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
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
            let heading_font = CreateFontW(
                -((11 * dpi + 36) / 72),
                0,
                0,
                0,
                600,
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
            SETTINGS_FONT.set(normal_font.0 as isize);
            SETTINGS_HEADING_FONT.set(heading_font.0 as isize);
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
                268,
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
                268,
                94,
                34,
                Some(hwnd),
                Some(HMENU(106 as *mut _)),
                Some(instance),
                None,
            );
            let _ = EnumChildWindows(Some(hwnd), Some(style_settings_child), LPARAM(0));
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
            } else if id == 105 {
                let flags = SETTINGS_MODE.get()
                    | (usize::from(SETTINGS_LOOP.get()) << 8)
                    | (usize::from(SETTINGS_MUTE.get()) << 9);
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

unsafe extern "system" fn style_settings_child(child: HWND, _: LPARAM) -> BOOL {
    unsafe {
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

fn open_settings_window(owner: HWND, mode: usize, loop_playback: bool, mute: bool) -> Result<HWND> {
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
        SETTINGS_LOOP.set(loop_playback);
        SETTINGS_MUTE.set(mute);
        let window = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            SETTINGS_CLASS,
            w!("LightShade 设置"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            440,
            350,
            Some(owner),
            None,
            Some(instance),
            None,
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
        rect.left <= 0
            && rect.top <= 0
            && rect.right >= GetSystemMetrics(SM_CXSCREEN)
            && rect.bottom >= GetSystemMetrics(SM_CYSCREEN)
    }
}

struct Playback {
    // Shut down Media Foundation before destroying the target HWND.
    video: Video,
    window: DesktopWindow,
    ready: bool,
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
    settings_window: Option<HWND>,
    crop_window: Option<crop::CropWindow>,
    video_path: Option<PathBuf>,
    playback: Option<Playback>,
    picture_preview: Option<PicturePreview>,
    notifications: Option<Notifications>,
    paused: bool,
}

impl App {
    fn update_playback(&mut self) -> Result<()> {
        let Some(path) = &self.video_path else {
            return Ok(());
        };
        if self.paused || LOCKED.get() || full_screen(self.owner) {
            self.playback = None;
        } else if !self
            .playback
            .as_ref()
            .is_some_and(|active| active.window.is_alive())
        {
            self.playback = None;
            let window = DesktopWindow::new()?;
            let video = Video::new(
                window.hwnd(),
                path,
                self.owner,
                self.settings.video.loop_playback,
                self.settings.video.mute,
            )?;
            self.playback = Some(Playback {
                video,
                window,
                ready: false,
            });
        }
        Ok(())
    }

    fn update_or_pause(&mut self) {
        if let Err(error) = self.update_playback() {
            self.paused = true;
            show_error(
                self.owner,
                "视频壁纸启动失败。请确认桌面和视频可用。",
                &error,
            );
        }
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
        self.settings.current_media = Some(entry.clone());
        self.settings
            .recent_media
            .retain(|item| item.path != entry.path);
        self.settings.recent_media.insert(0, entry);
        self.settings.recent_media.truncate(20);
    }

    fn open_settings(&mut self) {
        if self
            .settings_window
            .is_some_and(|window| unsafe { IsWindow(Some(window)).as_bool() })
        {
            if let Some(window) = self.settings_window {
                unsafe {
                    let _ = ShowWindow(window, SW_SHOW);
                    let _ = SetForegroundWindow(window);
                }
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
            self.settings.video.loop_playback,
            self.settings.video.mute,
        ) {
            Ok(window) => self.settings_window = Some(window),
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
            )
        })();
        match opened {
            Ok(window) => self.crop_window = Some(window),
            Err(error) => show_error(self.owner, "无法打开裁剪预览。", &error),
        }
    }

    fn set_settings(&mut self, flags: usize) {
        let mut candidate = self.settings.clone();
        candidate.image.mode = match flags & 0xff {
            1 => config::ImageDisplayMode::Fill,
            2 => config::ImageDisplayMode::Fit,
            3 => config::ImageDisplayMode::Stretch,
            4 => config::ImageDisplayMode::Crop,
            _ => config::ImageDisplayMode::System,
        };
        candidate.video.loop_playback = flags & (1 << 8) != 0;
        candidate.video.mute = flags & (1 << 9) != 0;
        if let Some(media) = &candidate.current_media {
            let path = PathBuf::from(&media.path);
            if let Err(error) = self.apply_candidate(path, candidate) {
                show_error(self.owner, "设置应用失败；保留原设置和壁纸。", &error);
            }
        } else {
            self.settings = candidate;
            self.save_settings();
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
            let target = crop::primary_target()?;
            if target.size != selection.target.size || target.id != selection.target.id {
                return Err(Error::new(
                    E_FAIL,
                    "主屏已改变，请根据更新后的比例重新确认裁剪。",
                ));
            }
            let mut candidate = self.settings.clone();
            candidate.image.mode = config::ImageDisplayMode::Crop;
            candidate.image.crop = Some(selection.crop);
            candidate.image.crop_source_id = Some(selection.source_id);
            candidate.image.crop_monitor_id = Some(selection.target.id);
            candidate.image.crop_lock_to_monitor = selection.lock_ratio;
            self.apply_candidate(selection.path, candidate)
        })();
        match result {
            Ok(()) => self.crop_window = None,
            Err(error) => show_error(hwnd, "裁剪应用失败；当前壁纸保持不变。", &error),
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
        let mut candidate = self.settings.clone();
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
            let window = DesktopWindow::new()?;
            let video = Video::new(
                window.hwnd(),
                &path,
                self.owner,
                candidate.video.loop_playback,
                candidate.video.mute,
            )?;
            self.clear_picture_preview();
            self.playback = Some(Playback {
                video,
                window,
                ready: false,
            });
            self.video_path = Some(path.clone());
            self.paused = false;
            self.notifications
                .get_or_insert_with(|| Notifications::new(self.owner));
            self.settings = candidate;
            self.record_media(&path);
            self.save_settings();
            self.update_or_pause();
            return Ok(());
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
            Ok(Some(path)) => self.apply(path),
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

    fn playback_failed(&mut self, error: Error) {
        self.paused = true;
        self.playback = None;
        show_error(
            self.owner,
            "视频播放失败。请尝试本地 H.264 编码的 MP4。",
            &error,
        );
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
    let instance =
        Instance(unsafe { CreateMutexW(None, false, w!("Local\\LightShade.2B2703D7"))? });
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        if let Ok(owner) = unsafe { FindWindowW(WINDOW_CLASS, PCWSTR::null()) } {
            unsafe {
                let _ = PostMessageW(Some(owner), CHOOSE_MESSAGE, WPARAM(0), LPARAM(0));
            }
        }
        return Ok(());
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
    let path = match std::env::args_os().nth(1) {
        Some(arg) => {
            let path = std::path::absolute(PathBuf::from(arg))?;
            let supported = path.extension().is_some_and(|ext| {
                ["jpg", "jpeg", "png", "bmp", "mp4"]
                    .iter()
                    .any(|kind| ext.eq_ignore_ascii_case(kind))
            });
            if !supported || !path.is_file() {
                return Err(Error::new(
                    E_INVALIDARG,
                    "请选择存在的 JPG、PNG、BMP 或 MP4 文件。",
                ));
            }
            Some(path)
        }
        None => None,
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
            (locations, config::LoadResult::Missing(settings))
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
        settings_window: None,
        crop_window: None,
        video_path: None,
        playback: None,
        picture_preview: None,
        notifications: None,
        paused: false,
    };
    if let config::LoadResult::Recovered(_, message) = load_result {
        let detail = Error::new(E_FAIL, message);
        show_error(owner, "LightShade 配置需要恢复。", &detail);
    }
    match path {
        Some(path) => app.apply(path),
        None => {
            let restored = app
                .settings
                .current_media
                .as_ref()
                .map(|media| PathBuf::from(&media.path));
            if let Some(path) = restored.filter(|path| path.is_file()) {
                app.apply(path);
            } else {
                if app.settings.current_media.is_some() {
                    let detail = Error::new(
                        E_INVALIDARG,
                        "上次使用的壁纸文件已移动或删除，请重新选择壁纸。",
                    );
                    show_error(owner, "无法恢复上次壁纸。", &detail);
                }
                app.change();
            }
        }
    }

    let mut message = MSG::default();
    loop {
        match unsafe { GetMessageW(&mut message, None, 0, 0) }.0 {
            -1 => return Err(Error::from_thread()),
            0 => return Ok(()),
            _ => unsafe {
                let settings_handled = app
                    .settings_window
                    .filter(|&hwnd| IsWindow(Some(hwnd)).as_bool())
                    .is_some_and(|hwnd| IsDialogMessageW(hwnd, &message).as_bool());
                let crop_handled = !settings_handled
                    && app
                        .crop_window
                        .as_ref()
                        .is_some_and(|window| IsDialogMessageW(window.hwnd(), &message).as_bool());
                if !settings_handled && !crop_handled {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            },
        }
        let events = PENDING.replace(Pending::EMPTY);
        let action = if let Some(point) = events.menu_at {
            tray.menu(app.video_path.as_ref().map(|_| app.paused), point)?
        } else if events.choose {
            Action::Choose
        } else {
            Action::None
        };
        match action {
            Action::Exit => return Ok(()),
            Action::Choose => app.change(),
            Action::Settings => app.open_settings(),
            Action::Toggle if app.video_path.is_some() => {
                app.paused = !app.paused;
                app.update_or_pause();
                app.save_settings();
            }
            _ => {}
        }
        if let Some(flags) = events.image_mode {
            if flags & (1 << 10) != 0 {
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
            app.playback = None;
        }
        if events.shell_changed || events.display_changed {
            app.clear_picture_preview();
        } else if events.picture_timer {
            app.update_picture_preview();
        }
        if let Some((failed, code)) = events.playback_error
            && app
                .playback
                .as_ref()
                .is_some_and(|active| active.window.hwnd().0 as usize == failed.0)
        {
            let code = if code.is_err() { code } else { E_FAIL };
            app.playback_failed(Error::from(code));
        }
        if let Some(active) = &mut app.playback {
            let ready = events
                .playback_ready
                .is_some_and(|hwnd| active.window.hwnd().0 as usize == hwnd.0);
            active.ready |= ready;
            if events.display_changed {
                let _ = active.window.resize();
            }
            if active.ready
                && (ready || events.display_changed)
                && let Err(error) = active.video.update_layout(active.window.hwnd())
            {
                app.playback_failed(error);
            }
        }
        if events.refresh || events.shell_changed || events.display_changed {
            app.update_or_pause();
        }
    }
}

fn main() {
    if let Err(error) = run() {
        show_error(HWND::default(), "LightShade 运行失败。", &error);
        std::process::exit(1);
    }
}
