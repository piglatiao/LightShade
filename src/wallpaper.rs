use std::{os::windows::ffi::OsStrExt, path::Path};
use windows::{
    Win32::{
        System::Com::{CLSCTX_LOCAL_SERVER, CoCreateInstance, CoTaskMemFree},
        UI::Shell::*,
    },
    core::{PCWSTR, Result},
};

pub fn current_paths() -> Result<Vec<std::path::PathBuf>> {
    use std::os::windows::ffi::OsStringExt;
    unsafe {
        let desktop: IDesktopWallpaper =
            CoCreateInstance(&DesktopWallpaper, None, CLSCTX_LOCAL_SERVER)?;
        let mut paths = Vec::new();
        for index in 0..desktop.GetMonitorDevicePathCount()? {
            let id = desktop.GetMonitorDevicePathAt(index)?;
            let current = desktop.GetWallpaper(id);
            CoTaskMemFree(Some(id.0.cast()));
            let current = current?;
            paths.push(std::path::PathBuf::from(std::ffi::OsString::from_wide(
                current.as_wide(),
            )));
            CoTaskMemFree(Some(current.0.cast()));
        }
        Ok(paths)
    }
}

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

pub fn apply_targets(targets: &[(String, std::path::PathBuf)]) -> Result<()> {
    unsafe {
        let desktop: IDesktopWallpaper =
            CoCreateInstance(&DesktopWallpaper, None, CLSCTX_LOCAL_SERVER)?;
        // Screen-sized derivatives render identically under native center/fill/fit/stretch.
        // Keeping the global position is what preserves untouched Windows wallpapers.
        let previous_position = desktop.GetPosition()?;
        let needs_position = !matches!(
            previous_position,
            DWPOS_CENTER | DWPOS_FILL | DWPOS_FIT | DWPOS_STRETCH
        );
        if needs_position {
            let connected = crate::monitors::enumerate()?;
            if !connected
                .iter()
                .all(|monitor| targets.iter().any(|(id, _)| id == &monitor.id))
            {
                return Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    "Windows 当前使用平铺或跨区显示。请先在壁纸库选择“全部屏幕”并应用填充、适应或拉伸，再独立设置显示器。",
                ));
            }
            desktop.SetPosition(DWPOS_STRETCH)?;
        }
        let result = set_targets(&mut DesktopBackend(desktop.clone()), targets);
        if result.is_err() && needs_position {
            let _ = desktop.SetPosition(previous_position);
        }
        result
    }
}

trait Backend {
    fn get(&mut self, id: &str) -> Result<std::path::PathBuf>;
    fn set(&mut self, id: &str, path: &Path) -> Result<()>;
}
struct DesktopBackend(IDesktopWallpaper);
impl Backend for DesktopBackend {
    fn get(&mut self, id: &str) -> Result<std::path::PathBuf> {
        use std::os::windows::ffi::OsStringExt;
        let monitor: Vec<u16> = id.encode_utf16().chain([0]).collect();
        unsafe {
            let old = self.0.GetWallpaper(PCWSTR(monitor.as_ptr()))?;
            let path = std::path::PathBuf::from(std::ffi::OsString::from_wide(old.as_wide()));
            CoTaskMemFree(Some(old.0.cast()));
            Ok(path)
        }
    }
    fn set(&mut self, id: &str, path: &Path) -> Result<()> {
        let monitor: Vec<u16> = id.encode_utf16().chain([0]).collect();
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        unsafe {
            self.0
                .SetWallpaper(PCWSTR(monitor.as_ptr()), PCWSTR(path.as_ptr()))
        }
    }
}
fn set_targets(backend: &mut impl Backend, targets: &[(String, std::path::PathBuf)]) -> Result<()> {
    let previous = targets
        .iter()
        .map(|(id, _)| backend.get(id).map(|path| (id.clone(), path)))
        .collect::<Result<Vec<_>>>()?;
    for (id, path) in targets {
        if let Err(error) = backend.set(id, path) {
            for (id, old) in &previous {
                let _ = backend.set(id, old);
            }
            return Err(error);
        }
    }
    Ok(())
}
