use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::{cell::Cell, collections::HashMap};

use serde::{Deserialize, Serialize};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::core::PCWSTR;

pub const CONFIG_VERSION: u32 = 4;
const MAX_CONFIG_BYTES: usize = 8 * 1024 * 1024;
const APP_DIRECTORY: &str = "LightShade";
const CONFIG_FILE: &str = "settings.json";
const CACHE_DIRECTORY: &str = "cache";
const THUMB_DIRECTORY: &str = "thumbs";
const MAX_RECENT_MEDIA: usize = 100;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    pub version: u32,
    pub user_data_dir: String,
    #[serde(default)]
    pub current_media: Option<MediaEntry>,
    #[serde(default)]
    pub main_image: Option<String>,
    #[serde(default)]
    pub recent_media: Vec<MediaEntry>,
    #[serde(default)]
    pub image: ImageSettings,
    #[serde(default)]
    pub video: VideoSettings,
    #[serde(default)]
    pub slideshow: SlideshowSettings,
    #[serde(default)]
    pub monitor_assignments: Vec<MonitorAssignment>,
    #[serde(default)]
    pub per_monitor_images: bool,
    #[serde(default)]
    pub startup_enabled: bool,
    #[serde(default)]
    pub close_behavior: CloseBehavior,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaEntry {
    pub path: String,
    #[serde(default)]
    pub kind: MediaKind,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    #[default]
    Image,
    Video,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ImageSettings {
    #[serde(default)]
    pub mode: ImageDisplayMode,
    #[serde(default)]
    pub crop: Option<CropRect>,
    #[serde(default)]
    pub crop_source_id: Option<String>,
    #[serde(default)]
    pub crop_monitor_id: Option<String>,
    #[serde(default = "default_true")]
    pub crop_lock_to_monitor: bool,
}

impl Default for ImageSettings {
    fn default() -> Self {
        Self {
            mode: ImageDisplayMode::System,
            crop: None,
            crop_source_id: None,
            crop_monitor_id: None,
            crop_lock_to_monitor: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ImageDisplayMode {
    #[default]
    System,
    Fill,
    Fit,
    Stretch,
    Crop,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct CropRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct VideoSettings {
    #[serde(default = "default_true")]
    pub loop_playback: bool,
    #[serde(default = "default_true")]
    pub mute: bool,
    #[serde(default = "default_true")]
    pub pause_on_fullscreen: bool,
    #[serde(default = "default_true")]
    pub pause_on_lock: bool,
    #[serde(default)]
    pub target: VideoTarget,
    #[serde(default)]
    pub display_mode: VideoDisplayMode,
    #[serde(default = "default_volume", deserialize_with = "read_volume")]
    pub volume: u8,
    #[serde(default)]
    pub audio_monitor: Option<String>,
    /// 视频画幅内按归一化坐标保存的选区。
    #[serde(default)]
    pub crop: Option<CropRect>,
    /// 选区所属视频文件的身份标识。
    #[serde(default)]
    pub crop_source_id: Option<String>,
    /// 应用到不同屏幕时是否保持屏幕宽高比例。
    #[serde(default = "default_true")]
    pub crop_lock_to_monitor: bool,
    /// 当前会话中每台显示器的临时裁切草稿，不写入配置文件。
    #[serde(skip)]
    pub crop_overrides: HashMap<String, CropRect>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VideoDisplayMode {
    #[default]
    Fill,
    Fit,
    Center,
    Stretch,
    Manual,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VideoTarget {
    #[default]
    Primary,
    All,
    Monitor(String),
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            loop_playback: true,
            mute: true,
            pause_on_fullscreen: true,
            pause_on_lock: true,
            target: VideoTarget::Primary,
            display_mode: VideoDisplayMode::Fill,
            volume: default_volume(),
            audio_monitor: None,
            crop: None,
            crop_source_id: None,
            crop_lock_to_monitor: true,
            crop_overrides: HashMap::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlideshowSettings {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub folder: Option<FolderSource>,
    #[serde(default)]
    pub scope: SlideshowScope,
    #[serde(default = "default_slideshow_interval")]
    pub interval_seconds: u64,
    #[serde(default)]
    pub random_order: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub current_index: usize,
    #[serde(default)]
    pub last_path: Option<String>,
}

impl Default for SlideshowSettings {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            folder: None,
            scope: SlideshowScope::AllScreens,
            interval_seconds: default_slideshow_interval(),
            random_order: false,
            running: false,
            current_index: 0,
            last_path: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FolderSource {
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default)]
    pub sort: FolderSort,
    #[serde(default)]
    pub include_hidden: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FolderSort {
    #[default]
    Name,
    Modified,
    Size,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SlideshowScope {
    #[default]
    AllScreens,
    PerMonitor,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MonitorRotation {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub folder: Option<FolderSource>,
    #[serde(default)]
    pub interval_seconds: Option<u64>,
    #[serde(default)]
    pub random_order: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub last_path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MonitorAssignment {
    pub id: String,
    #[serde(default)]
    pub media_path: Option<String>,
    #[serde(default)]
    pub mode: ImageDisplayMode,
    #[serde(default)]
    #[serde(deserialize_with = "read_monitor_crop")]
    pub crop: Option<CropRect>,
    #[serde(default = "default_true")]
    pub crop_lock_to_monitor: bool,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation: Option<MonitorRotation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<VideoSettings>,
}

fn read_monitor_crop<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<CropRect>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Compatible {
        Normalized(CropRect),
        Millionths(CropRectSerde),
    }
    Ok(
        Option::<Compatible>::deserialize(deserializer)?.map(|crop| match crop {
            Compatible::Normalized(crop) => crop,
            Compatible::Millionths(crop) => CropRect {
                x: crop.x_millionths as f32 / 1_000_000.0,
                y: crop.y_millionths as f32 / 1_000_000.0,
                width: crop.width_millionths as f32 / 1_000_000.0,
                height: crop.height_millionths as f32 / 1_000_000.0,
            },
        }),
    )
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CropRectSerde {
    pub x_millionths: u32,
    pub y_millionths: u32,
    pub width_millionths: u32,
    pub height_millionths: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CloseBehavior {
    #[default]
    KeepRunning,
    Exit,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            user_data_dir: String::new(),
            current_media: None,
            main_image: None,
            recent_media: Vec::new(),
            image: ImageSettings::default(),
            video: VideoSettings::default(),
            slideshow: SlideshowSettings::default(),
            monitor_assignments: Vec::new(),
            per_monitor_images: false,
            startup_enabled: false,
            close_behavior: CloseBehavior::default(),
        }
    }
}

fn default_true() -> bool {
    true
}

pub fn remember_media(settings: &mut Settings, entry: MediaEntry) {
    settings.current_media = Some(entry.clone());
    remember_recent(settings, entry);
}

pub fn remember_recent(settings: &mut Settings, entry: MediaEntry) {
    settings
        .recent_media
        .retain(|old| !old.path.eq_ignore_ascii_case(&entry.path));
    settings.recent_media.insert(0, entry);
    settings.recent_media.truncate(MAX_RECENT_MEDIA);
}

fn default_slideshow_interval() -> u64 {
    300
}

fn default_volume() -> u8 {
    100
}

fn read_volume<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Volume {
        Signed(i64),
        Unsigned(u64),
    }
    Ok(match Volume::deserialize(deserializer)? {
        Volume::Signed(value) => value.clamp(0, 100) as u8,
        Volume::Unsigned(value) => value.min(100) as u8,
    })
}

fn is_rotation_image(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|extension| {
        ["jpg", "jpeg", "png", "bmp"]
            .iter()
            .any(|kind| extension.eq_ignore_ascii_case(kind))
    })
}

fn normalize_rotation_paths(paths: &mut Vec<String>, last_path: &mut Option<String>) {
    paths.retain(|path| is_rotation_image(path));
    if last_path
        .as_deref()
        .is_some_and(|path| !is_rotation_image(path))
    {
        *last_path = None;
    }
}

fn normalize(settings: &mut Settings) {
    settings.recent_media.truncate(MAX_RECENT_MEDIA);
    normalize_video(&mut settings.video);
    let slideshow = &mut settings.slideshow;
    slideshow.interval_seconds = slideshow.interval_seconds.clamp(5, 86400);
    // Keep the current manual image's position when non-images before it are removed.
    if slideshow.folder.is_none() {
        slideshow.current_index = slideshow
            .paths
            .iter()
            .take(slideshow.current_index)
            .filter(|path| is_rotation_image(path))
            .count();
    }
    normalize_rotation_paths(&mut slideshow.paths, &mut slideshow.last_path);
    if slideshow.folder.is_none() {
        slideshow.current_index = slideshow
            .current_index
            .min(slideshow.paths.len().saturating_sub(1));
    }
    for assignment in &mut settings.monitor_assignments {
        if let Some(video) = &mut assignment.video {
            normalize_video(video);
        }
        if let Some(rotation) = &mut assignment.rotation {
            normalize_rotation_paths(&mut rotation.paths, &mut rotation.last_path);
            rotation.interval_seconds = rotation
                .interval_seconds
                .map(|seconds| seconds.clamp(5, 86400));
        }
    }
}

/// 校验视频裁切数据，避免旧配置或失效来源触发错误裁切。
fn normalize_video(video: &mut VideoSettings) {
    video.volume = video.volume.min(100);
    if let Some(crop) = video.crop.and_then(CropRect::clamped) {
        video.crop = Some(crop);
    } else {
        video.crop = None;
        video.crop_source_id = None;
        video.crop_overrides.clear();
        if video.display_mode == VideoDisplayMode::Manual {
            video.display_mode = VideoDisplayMode::Fill;
        }
    }
    if video.display_mode == VideoDisplayMode::Manual
        && video.crop_source_id.as_deref().is_none_or(str::is_empty)
    {
        video.crop = None;
        video.crop_source_id = None;
        video.crop_overrides.clear();
        video.display_mode = VideoDisplayMode::Fill;
    }
    video.crop_overrides.retain(|_, crop| {
        if let Some(normalized) = (*crop).clamped() {
            *crop = normalized;
            true
        } else {
            false
        }
    });
}

#[derive(Clone)]
pub struct Paths {
    pub data_dir: PathBuf,
    pub config_file: PathBuf,
    pub cache_dir: PathBuf,
    pub thumb_dir: PathBuf,
    preserve_original: Cell<bool>,
}

impl Paths {
    /// 判断当前有效配置是否需要完成版本迁移保存。
    pub fn needs_migration(&self) -> bool {
        self.preserve_original.get()
    }
}

pub fn paths() -> io::Result<Paths> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "未找到 LOCALAPPDATA 环境变量"))?;
    let data_dir = PathBuf::from(local_app_data).join(APP_DIRECTORY);
    Ok(Paths {
        config_file: data_dir.join(CONFIG_FILE),
        cache_dir: data_dir.join(CACHE_DIRECTORY),
        thumb_dir: data_dir.join(THUMB_DIRECTORY),
        data_dir,
        preserve_original: Cell::new(false),
    })
}

pub fn ensure_directories(locations: Paths) -> io::Result<Paths> {
    fs::create_dir_all(&locations.cache_dir)?;
    // Thumbnail caching is optional; a denied cache directory must not block startup.
    let _ = fs::create_dir_all(&locations.thumb_dir);
    Ok(locations)
}

pub enum LoadResult {
    Missing(Settings),
    Loaded(Settings),
    Recovered(Settings, String),
}

pub fn load() -> io::Result<(Paths, LoadResult)> {
    let locations = paths()?;
    load_from(locations)
}

fn load_from(locations: Paths) -> io::Result<(Paths, LoadResult)> {
    let defaults = defaults_for(&locations.data_dir);
    let bytes = match File::open(&locations.config_file) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(MAX_CONFIG_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            bytes
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((locations, LoadResult::Missing(defaults)));
        }
        Err(error) => return Err(error),
    };
    if bytes.len() > MAX_CONFIG_BYTES {
        locations.preserve_original.set(true);
        return Ok((
            locations,
            LoadResult::Recovered(
                defaults,
                "配置文件超过 8 MiB 上限，已保留原文件并使用默认设置。".into(),
            ),
        ));
    }
    let settings = match serde_json::from_slice::<Settings>(&bytes) {
        Ok(settings) if (1..=CONFIG_VERSION).contains(&settings.version) => {
            let mut settings = settings;
            if settings.version != CONFIG_VERSION {
                locations.preserve_original.set(true);
                settings.version = CONFIG_VERSION;
            }
            normalize(&mut settings);
            if settings.main_image.is_none() && !settings.per_monitor_images {
                settings.main_image = settings
                    .current_media
                    .as_ref()
                    .filter(|media| media.kind == MediaKind::Image)
                    .map(|media| media.path.clone());
            }
            settings.user_data_dir = locations.data_dir.to_string_lossy().into_owned();
            settings
        }
        Ok(settings) => {
            locations.preserve_original.set(true);
            return Ok((
                locations,
                LoadResult::Recovered(
                    defaults,
                    format!(
                        "配置版本 {} 不受支持（当前版本为 {}）。已保留原文件并使用默认设置。",
                        settings.version, CONFIG_VERSION
                    ),
                ),
            ));
        }
        Err(error) => {
            locations.preserve_original.set(true);
            return Ok((
                locations,
                LoadResult::Recovered(
                    defaults,
                    format!("配置文件格式损坏：{error}。已保留原文件并使用默认设置。"),
                ),
            ));
        }
    };
    Ok((locations, LoadResult::Loaded(settings)))
}

pub fn defaults_for(data_dir: &Path) -> Settings {
    let mut settings = Settings::default();
    settings.user_data_dir = data_dir.to_string_lossy().into_owned();
    settings
}

pub fn save(locations: &Paths, settings: &Settings) -> io::Result<()> {
    fs::create_dir_all(&locations.data_dir)?;
    if locations.preserve_original.get() && locations.config_file.is_file() {
        let backup = unique_sibling(&locations.config_file, "recovered");
        fs::copy(&locations.config_file, &backup)?;
        OpenOptions::new().write(true).open(&backup)?.sync_all()?;
        locations.preserve_original.set(false);
    }
    let mut normalized = settings.clone();
    normalized.version = CONFIG_VERSION;
    normalize(&mut normalized);
    normalized.user_data_dir = locations.data_dir.to_string_lossy().into_owned();
    let bytes = serde_json::to_vec_pretty(&normalized)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "配置超过 8 MiB 上限，本次会话设置未保存。",
        ));
    }
    let (temp, mut file) = create_temp(&locations.config_file)?;
    let write_result = (|| {
        file.write_all(&bytes)?;
        file.flush()?;
        file.sync_all()
    })();
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    replace_file(&temp, &locations.config_file).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

pub fn reset(locations: &Paths) -> io::Result<Settings> {
    let defaults = defaults_for(&locations.data_dir);
    save(locations, &defaults)?;
    Ok(defaults)
}

fn create_temp(destination: &Path) -> io::Result<(PathBuf, File)> {
    for attempt in 0..10 {
        let temp = unique_sibling(destination, &format!("{}.tmp", attempt));
        match OpenOptions::new().create_new(true).write(true).open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "无法创建唯一的配置临时文件",
    ))
}

fn unique_sibling(path: &Path, suffix: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    path.with_file_name(format!(
        "{}.{}.{}.{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        suffix,
        std::process::id(),
        stamp
    ))
}

fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    let source: Vec<u16> = source.as_os_str().encode_wide().chain([0]).collect();
    let destination: Vec<u16> = destination.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(destination.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .map_err(|error| io::Error::new(io::ErrorKind::Other, error.to_string()))
    }
}
