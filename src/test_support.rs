use std::sync::atomic::{AtomicUsize, Ordering};
use windows::{
    Win32::System::StationsAndDesktops::{
        CloseDesktop, CreateDesktopW, DESKTOP_CONTROL_FLAGS, DESKTOP_CREATEMENU,
        DESKTOP_CREATEWINDOW, DESKTOP_ENUMERATE, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS, HDESK,
        SetThreadDesktop,
    },
    core::PCWSTR,
};

static SEQUENCE: AtomicUsize = AtomicUsize::new(0);

/// Native message tests get a private desktop with no right to switch the input desktop.
/// The test thread exits before its desktop is closed. No input or wallpaper APIs are used.
pub fn on_private_desktop(test: impl FnOnce() + Send + 'static) {
    let name: Vec<u16> = format!(
        "LightShade-Test-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
    .encode_utf16()
    .chain([0])
    .collect();
    let desktop = unsafe {
        CreateDesktopW(
            PCWSTR(name.as_ptr()),
            PCWSTR::null(),
            None,
            DESKTOP_CONTROL_FLAGS(0),
            DESKTOP_CREATEWINDOW.0
                | DESKTOP_CREATEMENU.0
                | DESKTOP_READOBJECTS.0
                | DESKTOP_WRITEOBJECTS.0
                | DESKTOP_ENUMERATE.0,
            None,
        )
        .expect("create non-interactive test desktop")
    };
    let handle = desktop.0 as usize;
    let result = std::thread::spawn(move || {
        unsafe {
            SetThreadDesktop(HDESK(handle as _)).expect("assign test thread desktop");
        }
        test();
    })
    .join();
    unsafe {
        CloseDesktop(desktop).expect("close test desktop after its thread exits");
    }
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}
