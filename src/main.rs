#![windows_subsystem = "windows"]

mod desktop;
mod video;

use std::cell::Cell;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use desktop::DesktopWindow;
use video::{VIDEO_ERROR, VIDEO_READY, Video};
use windows::Win32::{
    Foundation::*,
    Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
    System::{
        Com::{
            CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance,
            CoInitializeEx, CoTaskMemFree, CoUninitialize,
        },
        LibraryLoader::GetModuleHandleW,
        RemoteDesktop::{
            NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
            WTSUnRegisterSessionNotification,
        },
        Threading::CreateMutexW,
    },
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
        Shell::{Common::COMDLG_FILTERSPEC, *},
        WindowsAndMessaging::*,
    },
};
use windows::core::{Error, HRESULT, PCWSTR, Result, w};

const WINDOW_CLASS: PCWSTR = w!("LiteWallpaper.Control.2B2703D7");
const APP_NAME: PCWSTR = w!("轻壁纸");
const TRAY_MESSAGE: u32 = WM_APP + 1;
const CHOOSE_MESSAGE: u32 = WM_APP + 2;
const FOREGROUND_MESSAGE: u32 = WM_APP + 3;
const TRAY_KEY_SELECT: u32 = NIN_SELECT | 1;

#[derive(Clone, Copy)]
struct Pending {
    choose: bool,
    menu: bool,
    refresh: bool,
    shell_changed: bool,
    display_changed: bool,
    playback_error: Option<(WPARAM, HRESULT)>,
    playback_ready: Option<WPARAM>,
}

impl Pending {
    const EMPTY: Self = Self {
        choose: false,
        menu: false,
        refresh: false,
        shell_changed: false,
        display_changed: false,
        playback_error: None,
        playback_ready: None,
    };
}

thread_local! {
    static PENDING: Cell<Pending> = const { Cell::new(Pending::EMPTY) };
    static LOCKED: Cell<bool> = const { Cell::new(false) };
    static OWNER: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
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
            WM_CONTEXTMENU => pending(|events| events.menu = true),
            NIN_SELECT | TRAY_KEY_SELECT | WM_LBUTTONDBLCLK => {
                pending(|events| events.choose = true)
            }
            _ => {}
        },
        CHOOSE_MESSAGE => pending(|events| events.choose = true),
        FOREGROUND_MESSAGE => pending(|events| events.refresh = true),
        VIDEO_ERROR => pending(|events| {
            events.playback_error = Some((wparam, HRESULT(lparam.0 as i32)));
        }),
        VIDEO_READY => pending(|events| events.playback_ready = Some(wparam)),
        WM_DISPLAYCHANGE => pending(|events| events.display_changed = true),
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
    fn new() -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(owner_proc),
                hInstance: instance,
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

impl Tray {
    fn new(hwnd: HWND) -> Result<Self> {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: TRAY_MESSAGE,
            hIcon: unsafe { LoadIconW(None, IDI_APPLICATION)? },
            ..Default::default()
        };
        for (slot, code_unit) in data.szTip.iter_mut().zip("轻壁纸".encode_utf16()) {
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

    fn menu(&self, paused: Option<bool>) -> Result<Action> {
        const CHOOSE: usize = 1;
        const TOGGLE: usize = 2;
        const EXIT: usize = 3;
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
            AppendMenuW(menu.0, MF_STRING, EXIT, w!("退出"))?;
            let mut point = POINT::default();
            GetCursorPos(&mut point)?;
            let _ = SetForegroundWindow(self.0.hWnd);
            let selected = TrackPopupMenu(
                menu.0,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                None,
                self.0.hWnd,
                None,
            );
            let _ = PostMessageW(Some(self.0.hWnd), WM_NULL, WPARAM(0), LPARAM(0));
            Ok(match selected.0 as usize {
                CHOOSE => Action::Choose,
                TOGGLE => Action::Toggle,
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

fn apply_picture(path: &Path) -> Result<()> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        let wallpaper: IDesktopWallpaper =
            CoCreateInstance(&DesktopWallpaper, None, CLSCTX_LOCAL_SERVER)?;
        wallpaper.SetWallpaper(PCWSTR::null(), PCWSTR(wide.as_ptr()))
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

struct App {
    owner: HWND,
    video_path: Option<PathBuf>,
    playback: Option<Playback>,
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
            let video = Video::new(window.hwnd(), path, self.owner)?;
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

    fn apply(&mut self, path: PathBuf) {
        if is_video(&path) {
            self.playback = None;
            self.video_path = Some(path);
            self.paused = false;
            self.notifications
                .get_or_insert_with(|| Notifications::new(self.owner));
            self.update_or_pause();
        } else {
            match apply_picture(&path) {
                Ok(()) => {
                    self.playback = None;
                    self.video_path = None;
                    self.notifications = None;
                    LOCKED.set(false);
                }
                Err(error) => show_error(self.owner, "无法设置图片壁纸。", &error),
            }
        }
    }

    fn change(&mut self) {
        self.playback = None;
        match choose_file(self.owner) {
            Ok(Some(path)) => self.apply(path),
            Ok(None) => {}
            Err(error) => show_error(self.owner, "无法打开文件选择器。", &error),
        }
        self.update_or_pause();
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
        Instance(unsafe { CreateMutexW(None, false, w!("Local\\LiteWallpaper.2B2703D7"))? });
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
    let controller = Controller::new()?;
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
    let mut tray = Tray::new(owner)?;
    let mut app = App {
        owner,
        video_path: None,
        playback: None,
        notifications: None,
        paused: false,
    };
    match path {
        Some(path) => app.apply(path),
        None => app.change(),
    }

    let mut message = MSG::default();
    loop {
        match unsafe { GetMessageW(&mut message, None, 0, 0) }.0 {
            -1 => return Err(Error::from_thread()),
            0 => return Ok(()),
            _ => unsafe {
                DispatchMessageW(&message);
            },
        }
        let events = PENDING.replace(Pending::EMPTY);
        if events.shell_changed {
            let _ = tray.add();
            app.playback = None;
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
        let action = if events.menu {
            tray.menu(app.video_path.as_ref().map(|_| app.paused))?
        } else if events.choose {
            Action::Choose
        } else {
            Action::None
        };
        match action {
            Action::Exit => return Ok(()),
            Action::Choose => app.change(),
            Action::Toggle if app.video_path.is_some() => {
                app.paused = !app.paused;
                app.update_or_pause();
            }
            _ => {}
        }
    }
}

fn main() {
    if let Err(error) = run() {
        show_error(HWND::default(), "轻壁纸运行失败。", &error);
        std::process::exit(1);
    }
}
