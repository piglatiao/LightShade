use windows::{
    Win32::{
        Foundation::{E_FAIL, RECT},
        Graphics::Gdi::*,
        System::Com::{CLSCTX_LOCAL_SERVER, CoCreateInstance, CoTaskMemFree},
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Shell::{DesktopWallpaper, IDesktopWallpaper},
        },
    },
    core::{Error, PCWSTR, Result},
};

#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub id: String,
    pub name: String,
    pub bounds: RECT,
    pub primary: bool,
    pub dpi: u32,
}
impl Monitor {
    pub fn size(&self) -> (u32, u32) {
        (
            (self.bounds.right - self.bounds.left).max(1) as u32,
            (self.bounds.bottom - self.bounds.top).max(1) as u32,
        )
    }
    pub fn label(&self) -> String {
        let size = self.size();
        format!(
            "{}  ·  {} × {}  ·  {}%{}",
            self.name,
            size.0,
            size.1,
            (self.dpi * 100 + 48) / 96,
            if self.primary { "  ·  主屏" } else { "" }
        )
    }
}
pub fn enumerate() -> Result<Vec<Monitor>> {
    unsafe {
        let desktop: IDesktopWallpaper =
            CoCreateInstance(&DesktopWallpaper, None, CLSCTX_LOCAL_SERVER)?;
        let mut monitors = Vec::new();
        for index in 0..desktop.GetMonitorDevicePathCount()? {
            let id = desktop.GetMonitorDevicePathAt(index)?;
            let id_text = String::from_utf16_lossy(id.as_wide());
            let bounds = desktop.GetMonitorRECT(id);
            CoTaskMemFree(Some(id.0.cast()));
            let Ok(bounds) = bounds else {
                continue;
            };
            if bounds.right <= bounds.left || bounds.bottom <= bounds.top {
                continue;
            }
            let handle = MonitorFromRect(&bounds, MONITOR_DEFAULTTONULL);
            if handle.is_invalid() {
                continue;
            }
            let mut info = MONITORINFOEXW {
                monitorInfo: MONITORINFO {
                    cbSize: size_of::<MONITORINFOEXW>() as u32,
                    ..Default::default()
                },
                ..Default::default()
            };
            GetMonitorInfoW(handle, &mut info.monitorInfo).ok()?;
            let device = PCWSTR(info.szDevice.as_ptr());
            let mut display = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            let name = if EnumDisplayDevicesW(device, 0, &mut display, 0).as_bool() {
                trim_wide(&display.DeviceString)
            } else {
                trim_wide(&info.szDevice)
            };
            let mut dpi_x = 96;
            let mut dpi_y = 96;
            let _ = GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
            monitors.push(Monitor {
                id: id_text,
                name: format!("显示器 {} · {name}", index + 1),
                bounds,
                primary: info.monitorInfo.dwFlags & 1 != 0,
                dpi: dpi_x.max(96),
            });
        }
        monitors.sort_by_key(|m| (!m.primary, m.bounds.left, m.bounds.top));
        if monitors.is_empty() {
            return Err(Error::new(
                E_FAIL,
                "没有可用显示器，请检查显示器连接和 Windows 显示设置。",
            ));
        }
        Ok(monitors)
    }
}
fn trim_wide(value: &[u16]) -> String {
    String::from_utf16_lossy(&value[..value.iter().position(|&c| c == 0).unwrap_or(value.len())])
}

pub fn target<'a>(monitors: &'a [Monitor], id: Option<&str>) -> Option<&'a Monitor> {
    id.and_then(|id| monitors.iter().find(|m| m.id == id))
        .or_else(|| monitors.iter().find(|m| m.primary))
        .or(monitors.first())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn monitor(id: &str, primary: bool, w: i32, h: i32, dpi: u32) -> Monitor {
        Monitor {
            id: id.into(),
            name: id.into(),
            bounds: RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            primary,
            dpi,
        }
    }
    #[test]
    fn target_survives_disconnect_primary_change_portrait_and_dpi() {
        let landscape = monitor("A", true, 2560, 1440, 144);
        let portrait = monitor("B", false, 1080, 1920, 96);
        let list = [landscape.clone(), portrait.clone()];
        assert_eq!(target(&list, Some("B")).unwrap().size(), (1080, 1920));
        assert!(landscape.label().contains("150%"));
        assert!(landscape.label().contains("主屏"));
        assert!(!portrait.label().contains("主屏"));
        assert_eq!(target(&list, Some("gone")).unwrap().id, "A");
        assert_eq!(target(&[portrait], Some("A")).unwrap().id, "B");
        assert!(target(&[], None).is_none());
    }
}
