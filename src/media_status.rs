//! Read-only media preflight and configuration-only record maintenance.
//! Callers save settings, invalidate previews/rotation snapshots and refresh the UI.
use crate::config::{MediaKind, Settings};
use crate::thumbs::FailureKind;
use std::{fmt, fs, io, path::Path};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaAvailability {
    Ok,
    Missing,
    Unsupported,
    DecodeFailed,
    AccessDenied,
    IoError,
    Changed,
}

/// Checks existence, file type and extension without starting a decoder.
/// `Ok` means that decoding may be attempted, not that decoding has succeeded.
pub fn availability(path: &Path) -> MediaAvailability {
    match fs::metadata(path) {
        Ok(metadata) if !metadata.is_file() => MediaAvailability::Unsupported,
        Ok(_) if supported_kind(path).is_none() => MediaAvailability::Unsupported,
        Ok(_) => MediaAvailability::Ok,
        Err(error) => match error.kind() {
            io::ErrorKind::NotFound => MediaAvailability::Missing,
            io::ErrorKind::PermissionDenied => MediaAvailability::AccessDenied,
            _ => MediaAvailability::IoError,
        },
    }
}

/// Combine fresh preflight with a worker failure for the same file identity.
/// Pass `None` once the cached failure expires or the source identity changes.
pub fn availability_with_failure(path: &Path, failure: Option<FailureKind>) -> MediaAvailability {
    let state = availability(path);
    if state != MediaAvailability::Ok {
        return state;
    }
    match failure {
        None => MediaAvailability::Ok,
        Some(FailureKind::Unsupported) => MediaAvailability::Unsupported,
        Some(FailureKind::Decode) => MediaAvailability::DecodeFailed,
        Some(FailureKind::AccessDenied) => MediaAvailability::AccessDenied,
        // A fresh preflight found this file: a previous missing result is stale.
        Some(FailureKind::Missing | FailureKind::Changed) => MediaAvailability::Changed,
    }
}

pub fn supported_kind(path: &Path) -> Option<MediaKind> {
    let extension = path.extension()?.to_str()?;
    if ["jpg", "jpeg", "png", "bmp"]
        .iter()
        .any(|value| extension.eq_ignore_ascii_case(value))
    {
        Some(MediaKind::Image)
    } else if extension.eq_ignore_ascii_case("mp4") {
        Some(MediaKind::Video)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelinkStats {
    pub recent_media: usize,
    pub current_media: usize,
    pub main_image: usize,
    pub slideshow_paths: usize,
    pub slideshow_last_path: usize,
    pub monitor_media: usize,
    pub rotation_paths: usize,
    pub rotation_last_path: usize,
}

impl RelinkStats {
    /// Number of updated path references (one item may have several references).
    pub fn total(&self) -> usize {
        self.recent_media
            + self.current_media
            + self.main_image
            + self.slideshow_paths
            + self.slideshow_last_path
            + self.monitor_media
            + self.rotation_paths
            + self.rotation_last_path
    }

    /// Inform the user to reapply; this module never changes the desktop.
    pub fn requires_reapply(&self) -> bool {
        self.current_media + self.main_image + self.monitor_media != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelinkError {
    InvalidPath,
    Unavailable(MediaAvailability),
    SlideshowRequiresImage,
}

impl fmt::Display for RelinkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidPath => "素材路径无效。",
            Self::Unavailable(MediaAvailability::Missing) => "新素材已移动或删除。",
            Self::Unavailable(MediaAvailability::Unsupported) => {
                "请选择 JPG、JPEG、PNG、BMP 或 MP4 文件。"
            }
            Self::Unavailable(MediaAvailability::AccessDenied) => {
                "无法访问新素材，请检查文件权限。"
            }
            Self::Unavailable(_) => "无法读取新素材。",
            Self::SlideshowRequiresImage => "此素材被图片轮播引用，只能重新关联到图片。",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for RelinkError {}

/// Replaces every case-insensitive reference after validating the destination.
/// Failures leave settings unchanged. No source files are changed or removed.
/// Decoding is deliberately left to the worker/application preflight.
pub fn relink(settings: &mut Settings, old: &Path, new: &Path) -> Result<RelinkStats, RelinkError> {
    let old = old
        .to_str()
        .filter(|path| !path.is_empty())
        .ok_or(RelinkError::InvalidPath)?;
    let new_text = new
        .to_str()
        .filter(|path| !path.is_empty())
        .ok_or(RelinkError::InvalidPath)?;
    let state = availability(new);
    if state != MediaAvailability::Ok {
        return Err(RelinkError::Unavailable(state));
    }
    let kind =
        supported_kind(new).ok_or(RelinkError::Unavailable(MediaAvailability::Unsupported))?;
    let in_slideshow = settings
        .slideshow
        .paths
        .iter()
        .any(|path| same_path(path, old))
        || matches_path(&settings.slideshow.last_path, old)
        || settings.monitor_assignments.iter().any(|monitor| {
            monitor.rotation.as_ref().is_some_and(|rotation| {
                rotation.paths.iter().any(|path| same_path(path, old))
                    || matches_path(&rotation.last_path, old)
            })
        });
    if in_slideshow && kind != MediaKind::Image {
        return Err(RelinkError::SlideshowRequiresImage);
    }

    let mut stats = RelinkStats::default();
    for entry in &mut settings.recent_media {
        if same_path(&entry.path, old) {
            entry.path = new_text.to_owned();
            entry.kind = kind.clone();
            stats.recent_media += 1;
        }
    }
    if let Some(entry) = &mut settings.current_media {
        if same_path(&entry.path, old) {
            entry.path = new_text.to_owned();
            entry.kind = kind.clone();
            stats.current_media = 1;
        }
    }
    stats.main_image = replace_optional(&mut settings.main_image, old, new_text);
    stats.slideshow_paths = replace_paths(&mut settings.slideshow.paths, old, new_text);
    stats.slideshow_last_path = replace_optional(&mut settings.slideshow.last_path, old, new_text);
    let mut crop_monitor_changed = false;
    for monitor in &mut settings.monitor_assignments {
        let changed = replace_optional(&mut monitor.media_path, old, new_text);
        if changed != 0 {
            stats.monitor_media += changed;
            monitor.source_id = None;
            monitor.crop = None;
            crop_monitor_changed |= settings.image.crop_monitor_id.as_deref() == Some(&monitor.id);
        }
        if let Some(rotation) = &mut monitor.rotation {
            stats.rotation_paths += replace_paths(&mut rotation.paths, old, new_text);
            stats.rotation_last_path += replace_optional(&mut rotation.last_path, old, new_text);
        }
    }
    if stats.current_media + stats.main_image != 0 || crop_monitor_changed {
        settings.image.crop_source_id = None;
        settings.image.crop = None;
        settings.image.crop_monitor_id = None;
    }
    Ok(stats)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClearInvalidStats {
    pub recent_media: usize,
    pub slideshow_paths: usize,
    pub rotation_paths: usize,
}

impl ClearInvalidStats {
    /// Number of removed list records; assignments and last-path state are retained.
    pub fn total(&self) -> usize {
        self.recent_media + self.slideshow_paths + self.rotation_paths
    }
}

/// Removes missing/unsupported list records only. Permissions, I/O and decoder
/// failures are not proof that a record should be removed. The caller confirms
/// this operation and saves afterward. Current media, assignments, folder sources
/// and last-path state are preserved; no media or cache files are ever deleted.
pub fn clear_invalid_records(settings: &mut Settings) -> ClearInvalidStats {
    let selected_path = settings
        .slideshow
        .paths
        .get(settings.slideshow.current_index)
        .cloned();
    let before = settings.recent_media.len();
    settings
        .recent_media
        .retain(|entry| !invalid_record(Path::new(&entry.path), false));
    let mut stats = ClearInvalidStats {
        recent_media: before - settings.recent_media.len(),
        slideshow_paths: clear_paths(&mut settings.slideshow.paths),
        rotation_paths: 0,
    };
    // Preserve the selected surviving item when earlier records were removed.
    // Folder-mode indices address a scan snapshot, not the manual path list.
    if settings.slideshow.folder.is_none() {
        settings.slideshow.current_index = settings
            .slideshow
            .last_path
            .as_ref()
            .or(selected_path.as_ref())
            .and_then(|last| {
                settings
                    .slideshow
                    .paths
                    .iter()
                    .position(|path| same_path(path, last))
            })
            .unwrap_or_else(|| {
                settings
                    .slideshow
                    .current_index
                    .min(settings.slideshow.paths.len().saturating_sub(1))
            });
    }
    for monitor in &mut settings.monitor_assignments {
        if let Some(rotation) = &mut monitor.rotation {
            stats.rotation_paths += clear_paths(&mut rotation.paths);
        }
    }
    stats
}

fn invalid_record(path: &Path, image_only: bool) -> bool {
    // Reject MP4 in an image playlist even if the file is currently inaccessible.
    let kind = supported_kind(path);
    if kind.is_none() || (image_only && kind != Some(MediaKind::Image)) {
        return true;
    }
    matches!(
        availability(path),
        MediaAvailability::Missing | MediaAvailability::Unsupported
    )
}

fn clear_paths(paths: &mut Vec<String>) -> usize {
    let before = paths.len();
    paths.retain(|path| !invalid_record(Path::new(path), true));
    before - paths.len()
}

fn same_path(left: &str, right: &str) -> bool {
    // Match Windows path spelling without requiring the old file to exist.
    left.replace('/', "\\").to_lowercase() == right.replace('/', "\\").to_lowercase()
}

fn matches_path(path: &Option<String>, old: &str) -> bool {
    path.as_deref().is_some_and(|path| same_path(path, old))
}

fn replace_optional(path: &mut Option<String>, old: &str, new: &str) -> usize {
    if matches_path(path, old) {
        *path = Some(new.to_owned());
        1
    } else {
        0
    }
}

fn replace_paths(paths: &mut [String], old: &str, new: &str) -> usize {
    let mut changed = 0;
    for path in paths {
        if same_path(path, old) {
            *path = new.to_owned();
            changed += 1;
        }
    }
    changed
}
