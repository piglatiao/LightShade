use std::{os::windows::ffi::OsStrExt, path::Path};
use windows::{
    Win32::{
        System::Com::{CLSCTX_LOCAL_SERVER, CoCreateInstance, CoTaskMemFree},
        UI::Shell::*,
    },
    core::{PCWSTR, Result},
};

pub fn apply(path: &Path, mode: &crate::config::ImageDisplayMode) -> Result<()> {
    use crate::config::ImageDisplayMode::*;
    unsafe {
        let desktop: IDesktopWallpaper =
            CoCreateInstance(&DesktopWallpaper, None, CLSCTX_LOCAL_SERVER)?;
        let previous_position = desktop.GetPosition()?;
        let position = match mode {
            Fill => DWPOS_FILL,
            Fit => DWPOS_FIT,
            Stretch | Crop => DWPOS_STRETCH,
            System => previous_position,
        };
        let mut previous = Vec::new();
        for index in 0..desktop.GetMonitorDevicePathCount()? {
            let id = desktop.GetMonitorDevicePathAt(index)?;
            let id_wide = id.as_wide().iter().copied().chain([0]).collect::<Vec<_>>();
            CoTaskMemFree(Some(id.0.cast()));
            let old = desktop.GetWallpaper(PCWSTR(id_wide.as_ptr()))?;
            let old_wide = old.as_wide().iter().copied().chain([0]).collect::<Vec<_>>();
            CoTaskMemFree(Some(old.0.cast()));
            previous.push((id_wide, old_wide));
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let result = (|| {
            if previous_position != position {
                desktop.SetPosition(position)?;
            }
            desktop.SetWallpaper(PCWSTR::null(), PCWSTR(wide.as_ptr()))
        })();
        if result.is_err() {
            // COM can fail after a partial monitor update. Restore every saved monitor and style.
            let _ = desktop.SetPosition(previous_position);
            for (monitor, old) in previous {
                let _ = desktop.SetWallpaper(PCWSTR(monitor.as_ptr()), PCWSTR(old.as_ptr()));
            }
        }
        result
    }
}
