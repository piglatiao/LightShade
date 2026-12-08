use crate::{
    config::{ImageSettings, MonitorAssignment},
    crop_geometry::normalized_aspect,
    monitors::Monitor,
    picture::{self, Picture},
};
use std::path::{Path, PathBuf};
use windows::{
    Win32::{
        Foundation::{COLORREF, E_FAIL},
        UI::Shell::{DWPOS_FILL, DWPOS_FIT, DWPOS_STRETCH},
    },
    core::{Error, Result},
};

pub fn selected<'a>(connected: &'a [Monitor], id: Option<&str>) -> Result<Vec<&'a Monitor>> {
    let targets: Vec<_> = connected
        .iter()
        .filter(|m| id.is_none_or(|id| m.id == id))
        .collect();
    if targets.is_empty() {
        return Err(Error::new(E_FAIL, "目标显示器已断开，请重新选择显示器。"));
    }
    Ok(targets)
}
pub fn assign(
    assignments: &mut Vec<MonitorAssignment>,
    monitors: &[Monitor],
    target: Option<&str>,
    path: &Path,
    settings: &ImageSettings,
) -> Result<()> {
    for monitor in selected(monitors, target)? {
        let entry = MonitorAssignment {
            id: monitor.id.clone(),
            media_path: Some(path.to_string_lossy().into_owned()),
            mode: settings.mode.clone(),
            crop: settings.crop,
            crop_lock_to_monitor: settings.crop_lock_to_monitor,
            source_id: settings.crop_source_id.clone(),
        };
        if let Some(index) = assignments.iter().position(|old| old.id == entry.id) {
            assignments[index] = entry
        } else {
            assignments.push(entry)
        }
    }
    Ok(())
}
pub fn settings(entry: &MonitorAssignment) -> ImageSettings {
    ImageSettings {
        mode: entry.mode.clone(),
        crop: entry.crop,
        crop_source_id: entry.source_id.clone(),
        crop_monitor_id: Some(entry.id.clone()),
        crop_lock_to_monitor: entry.crop_lock_to_monitor,
    }
}
pub fn prepare(
    entry: &mut MonitorAssignment,
    monitor: &Monitor,
    directory: &Path,
    background: COLORREF,
) -> Result<PathBuf> {
    use crate::config::ImageDisplayMode::*;
    let path = entry
        .media_path
        .as_deref()
        .ok_or_else(|| Error::new(E_FAIL, "未为此显示器选择图片。"))?;
    let path = Path::new(path);
    let crop = if entry.mode == Crop {
        let crop = entry
            .crop
            .and_then(|c| c.clamped())
            .ok_or_else(|| Error::new(E_FAIL, "裁剪选区无效，请重新编辑。"))?;
        let preview = Picture::load(path, (320, 240), DWPOS_FIT, background)?;
        let crop = if entry.crop_lock_to_monitor {
            crop.fit_aspect(normalized_aspect(preview.source_size(), monitor.size()))
        } else {
            crop
        };
        entry.crop = Some(crop);
        Some(crop)
    } else {
        None
    };
    let position = match entry.mode {
        Fit | Crop => DWPOS_FIT,
        Stretch => DWPOS_STRETCH,
        _ => DWPOS_FILL,
    };
    let output =
        picture::render_cache(path, directory, crop, position, monitor.size(), background)?;
    entry.source_id = Some(picture::source_identity(path)?);
    Ok(output)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ImageDisplayMode;
    use windows::Win32::Foundation::RECT;
    fn monitors() -> Vec<Monitor> {
        vec![
            Monitor {
                id: "A".into(),
                name: "Wide".into(),
                bounds: RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                },
                primary: true,
                dpi: 144,
            },
            Monitor {
                id: "B".into(),
                name: "Portrait".into(),
                bounds: RECT {
                    left: 1920,
                    top: 0,
                    right: 3000,
                    bottom: 1920,
                },
                primary: false,
                dpi: 96,
            },
        ]
    }
    #[test]
    fn assigning_one_monitor_preserves_other_monitors_and_crop_boxes() {
        let screens = monitors();
        let mut entries = Vec::new();
        let settings = ImageSettings {
            mode: ImageDisplayMode::Fill,
            ..Default::default()
        };
        assign(
            &mut entries,
            &screens,
            None,
            Path::new("same.png"),
            &settings,
        )
        .unwrap();
        assert_eq!(entries.len(), 2);
        let first = entries[0].clone();
        let cropped = ImageSettings {
            mode: ImageDisplayMode::Crop,
            crop: Some(crate::config::CropRect {
                x: 0.2,
                y: 0.1,
                width: 0.6,
                height: 0.7,
            }),
            ..Default::default()
        };
        assign(
            &mut entries,
            &screens,
            Some("B"),
            Path::new("same.png"),
            &cropped,
        )
        .unwrap();
        assert_eq!(entries[0], first);
        assert_ne!(entries[0].crop, entries[1].crop);
        let before = entries.clone();
        assert!(
            assign(
                &mut entries,
                &screens,
                Some("gone"),
                Path::new("new.png"),
                &settings
            )
            .is_err()
        );
        assert_eq!(entries, before);
        let json = serde_json::to_string(&entries).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<MonitorAssignment>>(&json).unwrap(),
            entries
        );
    }
    #[test]
    fn legacy_millionths_crop_loads_into_normalized_rect() {
        let entry:MonitorAssignment=serde_json::from_str(r#"{"id":"A","crop":{"x_millionths":250000,"y_millionths":0,"width_millionths":500000,"height_millionths":1000000}}"#).unwrap();
        let crop = entry.crop.unwrap();
        assert_eq!(crop.x, 0.25);
        assert_eq!(crop.width, 0.5);
        assert!(entry.crop_lock_to_monitor);
    }
}
