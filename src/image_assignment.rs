use crate::{
    config::{ImageSettings, MediaKind, MonitorAssignment, Settings},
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
            video: None,
            rotation: assignments
                .iter()
                .find(|old| old.id == monitor.id)
                .and_then(|old| old.rotation.clone()),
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

pub fn begin_independent(settings: &mut Settings, monitors: &[Monitor]) -> Result<()> {
    if settings.per_monitor_images {
        return Ok(());
    }
    settings.monitor_assignments.clear();
    let path = settings.main_image.as_deref().or_else(|| {
        settings
            .current_media
            .as_ref()
            .filter(|media| media.kind == MediaKind::Image)
            .map(|media| media.path.as_str())
    });
    if let Some(path) = path {
        assign(
            &mut settings.monitor_assignments,
            monitors,
            None,
            Path::new(path),
            &settings.image,
        )?;
    }
    Ok(())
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
