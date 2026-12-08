use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::core::PCWSTR;

pub const CONFIG_VERSION: u32 = 1;
const APP_DIRECTORY: &str = "LightShade";
const CONFIG_FILE: &str = "settings.json";
const CACHE_DIRECTORY: &str = "cache";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    pub version: u32,
    pub user_data_dir: String,
    #[serde(default)]
    pub current_media: Option<MediaEntry>,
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

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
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
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlideshowSettings {
    #[serde(default)]
    pub paths: Vec<String>,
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
            interval_seconds: default_slideshow_interval(),
            random_order: false,
            running: false,
            current_index: 0,
            last_path: None,
        }
    }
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
    settings
        .recent_media
        .retain(|old| !old.path.eq_ignore_ascii_case(&entry.path));
    settings.recent_media.insert(0, entry);
    settings.recent_media.truncate(20);
}

fn default_slideshow_interval() -> u64 {
    300
}

#[derive(Clone)]
pub struct Paths {
    pub data_dir: PathBuf,
    pub config_file: PathBuf,
    pub cache_dir: PathBuf,
    preserve_original: bool,
}

pub fn paths() -> io::Result<Paths> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "未找到 LOCALAPPDATA 环境变量"))?;
    let data_dir = PathBuf::from(local_app_data).join(APP_DIRECTORY);
    Ok(Paths {
        config_file: data_dir.join(CONFIG_FILE),
        cache_dir: data_dir.join(CACHE_DIRECTORY),
        data_dir,
        preserve_original: false,
    })
}

pub fn ensure_directories(locations: Paths) -> io::Result<Paths> {
    fs::create_dir_all(&locations.cache_dir)?;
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
    let bytes = match fs::read(&locations.config_file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((locations, LoadResult::Missing(defaults)));
        }
        Err(error) => return Err(error),
    };
    let settings = match serde_json::from_slice::<Settings>(&bytes) {
        Ok(settings) if settings.version == CONFIG_VERSION => {
            let mut settings = settings;
            settings.user_data_dir = locations.data_dir.to_string_lossy().into_owned();
            settings
        }
        Ok(settings) => {
            let mut locations = locations;
            locations.preserve_original = true;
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
            let mut locations = locations;
            locations.preserve_original = true;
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
    if locations.preserve_original && locations.config_file.is_file() {
        let backup = unique_sibling(&locations.config_file, "recovered");
        fs::copy(&locations.config_file, backup)?;
    }
    let mut normalized = settings.clone();
    normalized.version = CONFIG_VERSION;
    normalized.user_data_dir = locations.data_dir.to_string_lossy().into_owned();
    let bytes = serde_json::to_vec_pretty(&normalized)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_include_every_persisted_group() {
        let settings = Settings::default();
        assert_eq!(settings.version, CONFIG_VERSION);
        assert!(settings.video.loop_playback);
        assert!(settings.video.mute);
        assert_eq!(settings.slideshow.interval_seconds, 300);
        assert!(!settings.startup_enabled);
    }

    #[test]
    fn settings_round_trip_preserves_paths_and_crop() {
        let mut settings = Settings::default();
        settings.current_media = Some(MediaEntry {
            path: r"C:\壁纸\sample.png".into(),
            kind: MediaKind::Image,
        });
        settings.image.crop = Some(CropRect {
            x: 0.1,
            y: 0.2,
            width: 0.7,
            height: 0.6,
        });
        let encoded = serde_json::to_vec(&settings).unwrap();
        let decoded: Settings = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded, settings);
    }

    #[test]
    fn unsupported_version_is_detectable_without_overwriting_input() {
        let mut settings = Settings::default();
        settings.version = CONFIG_VERSION + 1;
        let encoded = serde_json::to_vec(&settings).unwrap();
        let decoded: Settings = serde_json::from_slice(&encoded).unwrap();
        assert_ne!(decoded.version, CONFIG_VERSION);
    }

    fn test_paths(name: &str) -> Paths {
        let data_dir = std::env::temp_dir().join(format!(
            "lightshade-config-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&data_dir);
        Paths {
            config_file: data_dir.join(CONFIG_FILE),
            cache_dir: data_dir.join(CACHE_DIRECTORY),
            data_dir,
            preserve_original: false,
        }
    }

    #[test]
    fn missing_configuration_uses_defaults() {
        let paths = test_paths("missing");
        let (returned_paths, loaded) = load_from(paths).unwrap();
        assert!(
            matches!(loaded, LoadResult::Missing(settings) if settings.version == CONFIG_VERSION)
        );
        assert!(!returned_paths.config_file.exists());
        let _ = fs::remove_dir_all(returned_paths.data_dir);
    }

    #[test]
    fn damaged_configuration_is_preserved_and_backed_up_before_recovery_save() {
        let paths = test_paths("damaged");
        fs::create_dir_all(&paths.data_dir).unwrap();
        let original = b"{not valid json";
        fs::write(&paths.config_file, original).unwrap();

        let (paths, loaded) = load_from(paths).unwrap();
        let settings = match loaded {
            LoadResult::Recovered(settings, _) => settings,
            _ => panic!("damaged settings should fall back to defaults"),
        };
        assert_eq!(fs::read(&paths.config_file).unwrap(), original);

        save(&paths, &settings).unwrap();
        let files: Vec<_> = fs::read_dir(&paths.data_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().contains("recovered"))
            })
            .collect();
        assert_eq!(files.len(), 1);
        assert_eq!(fs::read(&files[0]).unwrap(), original);
        let (_, loaded) = load_from(paths).unwrap();
        assert!(matches!(loaded, LoadResult::Loaded(_)));
        let _ = fs::remove_dir_all(files[0].parent().unwrap());
    }
}

#[cfg(test)]
mod recent_tests {
    use super::*;
    #[test]
    fn remembering_media_deduplicates_case_and_keeps_twenty_newest() {
        let mut settings = Settings::default();
        for i in 0..25 {
            remember_media(
                &mut settings,
                MediaEntry {
                    path: format!("C:/图片/{i}.jpg"),
                    kind: MediaKind::Image,
                },
            );
        }
        assert_eq!(settings.recent_media.len(), 20);
        assert!(
            settings
                .recent_media
                .last()
                .unwrap()
                .path
                .ends_with("5.jpg")
        );
        remember_media(
            &mut settings,
            MediaEntry {
                path: "c:/图片/15.JPG".into(),
                kind: MediaKind::Image,
            },
        );
        assert_eq!(settings.recent_media.len(), 20);
        assert_eq!(settings.recent_media[0].path, "c:/图片/15.JPG");
        assert_eq!(
            settings.current_media.as_ref(),
            settings.recent_media.first()
        );
    }
}
