use crate::config::{CropRect, VideoDisplayMode};
use std::{
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};
use windows::{
    Win32::{
        Foundation::{COLORREF, E_FAIL, E_UNEXPECTED, HWND, LPARAM, RECT, WPARAM},
        Media::MediaFoundation::*,
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        UI::WindowsAndMessaging::{GetClientRect, PostMessageW, WM_APP},
    },
    core::{BSTR, Error, Interface, PCWSTR, Result, implement},
};
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
pub const VIDEO_ERROR: u32 = WM_APP + 0x40;
pub const VIDEO_READY: u32 = WM_APP + 0x41;
pub const VIDEO_ENDED: u32 = WM_APP + 0x42;

#[implement(IMFMediaEngineNotify)]
struct VideoEvents {
    owner: usize,
    id: usize,
}

impl IMFMediaEngineNotify_Impl for VideoEvents_Impl {
    fn EventNotify(&self, event: u32, _: usize, detail: u32) -> Result<()> {
        let message = match event as i32 {
            event if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 => VIDEO_ERROR,
            event if event == MF_MEDIA_ENGINE_EVENT_CANPLAY.0 => VIDEO_READY,
            event if event == MF_MEDIA_ENGINE_EVENT_ENDED.0 => VIDEO_ENDED,
            _ => return Ok(()),
        };
        // The Media Foundation callback runs on its own threads. Keep player calls on the UI thread.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.owner as _)),
                message,
                WPARAM(self.id),
                LPARAM(detail as i32 as isize),
            );
        }
        Ok(())
    }
}

struct MediaFoundation;

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

pub struct Video {
    engine: IMFMediaEngine,
    id: usize,
    _media_foundation: MediaFoundation,
}

impl Video {
    pub fn new(
        hwnd: HWND,
        path: &Path,
        owner: HWND,
        loop_playback: bool,
        mute: bool,
    ) -> Result<Self> {
        let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
            let media_foundation = MediaFoundation;
            let source = MFCreateFile(
                MF_ACCESSMODE_READ,
                MF_OPENMODE_FAIL_IF_NOT_EXIST,
                MF_FILEFLAGS_NONE,
                PCWSTR(wide_path.as_ptr()),
            )?;
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let callback: IMFMediaEngineNotify = VideoEvents {
                owner: owner.0 as usize,
                id,
            }
            .into();
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 2)?;
            let attributes = attributes.ok_or(E_UNEXPECTED)?;
            attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &callback)?;
            attributes.SetUINT64(&MF_MEDIA_ENGINE_PLAYBACK_HWND, hwnd.0 as usize as u64)?;
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            let engine = factory.CreateInstance(0, &attributes)?;
            let video = Self {
                engine,
                id,
                _media_foundation: media_foundation,
            };
            let engine_ex: IMFMediaEngineEx = video.engine.cast()?;
            video.engine.SetLoop(loop_playback)?;
            video.engine.SetMuted(mute)?;
            video.engine.SetAutoPlay(false)?;
            video.engine.SetPreload(MF_MEDIA_ENGINE_PRELOAD_AUTOMATIC)?;
            // Open the selected path as a local file. The URL hint just identifies the container.
            engine_ex.SetSourceFromByteStream(&source, &BSTR::from("wallpaper.mp4"))?;
            Ok(video)
        }
    }

    pub fn id(&self) -> usize {
        self.id
    }

    /// 读取视频显示比例，优先使用 Media Foundation 返回的画面比例。
    pub fn display_aspect_ratio(&self) -> Option<f64> {
        unsafe {
            if !self.engine.HasVideo().as_bool() {
                return None;
            }
            let (mut native_width, mut native_height) = (0, 0);
            self.engine
                .GetNativeVideoSize(Some(&mut native_width), Some(&mut native_height))
                .ok()?;
            let (mut aspect_width, mut aspect_height) = (0, 0);
            self.engine
                .GetVideoAspectRatio(Some(&mut aspect_width), Some(&mut aspect_height))
                .ok()?;
            let (width, height) = if aspect_width > 0 && aspect_height > 0 {
                (aspect_width, aspect_height)
            } else {
                (native_width, native_height)
            };
            (width > 0 && height > 0).then_some(width as f64 / height as f64)
        }
    }

    pub fn set_paused(&self, paused: bool) -> Result<()> {
        unsafe {
            if paused {
                self.engine.Pause()
            } else {
                self.engine.Play()
            }
        }
    }
    pub fn restart(&self) -> Result<()> {
        unsafe { self.engine.SetCurrentTime(0.0) }
    }

    /// 返回播放器当前时间，供同步的视频预览共用时间位置。
    pub fn current_time(&self) -> f64 {
        unsafe { self.engine.GetCurrentTime() }
    }

    /// 返回视频总时长，无法读取时返回零。
    pub fn duration(&self) -> f64 {
        unsafe { self.engine.GetDuration() }
    }

    /// 将播放器定位到指定时间。
    pub fn seek(&self, seconds: f64) -> Result<()> {
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(E_FAIL.into());
        }
        unsafe { self.engine.SetCurrentTime(seconds) }
    }
    pub fn configure(&self, looping: bool, mute: bool) -> Result<()> {
        unsafe {
            self.engine.SetLoop(looping)?;
        }
        self.set_muted(mute)
    }

    pub fn set_muted(&self, muted: bool) -> Result<()> {
        unsafe { self.engine.SetMuted(muted) }
    }

    pub fn set_volume(&self, percent: u8) -> Result<()> {
        unsafe { self.engine.SetVolume(percent.min(100) as f64 / 100.0) }
    }

    // Compatibility entry point for callers which only need the original Fill layout.
    pub fn update_layout(&self, hwnd: HWND) -> Result<()> {
        self.update_layout_with(
            hwnd,
            VideoDisplayMode::Fill,
            crate::desktop::background_color(),
        )
    }

    pub fn update_layout_with(
        &self,
        hwnd: HWND,
        mode: VideoDisplayMode,
        background: COLORREF,
    ) -> Result<()> {
        self.update_layout_with_target(hwnd, mode, background, None)
    }

    /// 按目标屏幕尺寸计算显示模式，再将目标矩形缩放到预览窗口。
    /// target_size 为空时直接使用窗口尺寸。
    pub fn update_layout_with_target(
        &self,
        hwnd: HWND,
        mode: VideoDisplayMode,
        background: COLORREF,
        target_size: Option<(u32, u32)>,
    ) -> Result<()> {
        unsafe {
            if !self.engine.HasVideo().as_bool() {
                return Err(MF_E_INVALIDMEDIATYPE.into());
            }
            let engine_ex: IMFMediaEngineEx = self.engine.cast()?;
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client)?;
            if client.right <= client.left || client.bottom <= client.top {
                return Ok(());
            }
            let (mut native_width, mut native_height) = (0, 0);
            self.engine
                .GetNativeVideoSize(Some(&mut native_width), Some(&mut native_height))?;
            let (mut aspect_width, mut aspect_height) = (0, 0);
            self.engine
                .GetVideoAspectRatio(Some(&mut aspect_width), Some(&mut aspect_height))?;
            let layout_bounds = target_size.map_or(client, |(width, height)| RECT {
                right: width.clamp(1, i32::MAX as u32) as i32,
                bottom: height.clamp(1, i32::MAX as u32) as i32,
                ..Default::default()
            });
            let Some((source, mut dest)) = layout_rects(
                layout_bounds,
                native_width,
                native_height,
                aspect_width,
                aspect_height,
                mode,
            ) else {
                return Ok(());
            };
            if target_size.is_some() {
                let width = i64::from(client.right) - i64::from(client.left);
                let height = i64::from(client.bottom) - i64::from(client.top);
                let map_x = |x: i32| {
                    client.left + (i64::from(x) * width / i64::from(layout_bounds.right)) as i32
                };
                let map_y = |y: i32| {
                    client.top + (i64::from(y) * height / i64::from(layout_bounds.bottom)) as i32
                };
                let left = map_x(dest.left).clamp(client.left, client.right - 1);
                let top = map_y(dest.top).clamp(client.top, client.bottom - 1);
                dest = RECT {
                    left,
                    top,
                    right: map_x(dest.right).clamp(left + 1, client.right),
                    bottom: map_y(dest.bottom).clamp(top + 1, client.bottom),
                };
            }
            let border = MFARGB {
                rgbRed: background.0 as u8,
                rgbGreen: (background.0 >> 8) as u8,
                rgbBlue: (background.0 >> 16) as u8,
                rgbAlpha: 255,
            };
            engine_ex.UpdateVideoStream(Some(&source), Some(&dest), Some(&border))
        }
    }

    /// 使用归一化源矩形更新目标窗口，保持目标区域比例并裁掉选区外画面。
    pub fn update_layout_with_crop(
        &self,
        hwnd: HWND,
        crop: CropRect,
        background: COLORREF,
    ) -> Result<()> {
        unsafe {
            if !self.engine.HasVideo().as_bool() {
                return Err(MF_E_INVALIDMEDIATYPE.into());
            }
            let engine_ex: IMFMediaEngineEx = self.engine.cast()?;
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client)?;
            let Some(crop) = crop.clamped() else {
                return self.update_layout_with(hwnd, VideoDisplayMode::Fill, background);
            };
            let source_aspect = self
                .display_aspect_ratio()
                .filter(|aspect| aspect.is_finite() && *aspect > 0.0)
                .unwrap_or(1.0);
            let crop_aspect = crop.width as f64 / crop.height as f64 * source_aspect;
            let target_width = (client.right - client.left).max(1);
            let target_height = (client.bottom - client.top).max(1);
            let target_aspect = target_width as f64 / target_height as f64;
            let mut dest = client;
            if crop_aspect > target_aspect {
                let height =
                    ((target_width as f64 / crop_aspect).round() as i32).clamp(1, target_height);
                dest.top += (target_height - height) / 2;
                dest.bottom = dest.top + height;
            } else {
                let width =
                    ((target_height as f64 * crop_aspect).round() as i32).clamp(1, target_width);
                dest.left += (target_width - width) / 2;
                dest.right = dest.left + width;
            }
            let source = MFVideoNormalizedRect {
                left: crop.x,
                top: crop.y,
                right: crop.x + crop.width,
                bottom: crop.y + crop.height,
            };
            let border = MFARGB {
                rgbRed: background.0 as u8,
                rgbGreen: (background.0 >> 8) as u8,
                rgbBlue: (background.0 >> 16) as u8,
                rgbAlpha: 255,
            };
            engine_ex.UpdateVideoStream(Some(&source), Some(&dest), Some(&border))
        }
    }
}

// Keep the destination inside the client area: some renderers reject negative coordinates.
// Center therefore clips the normalized source explicitly while preserving native pixel size.
pub fn layout_rects(
    client: RECT,
    native_width: u32,
    native_height: u32,
    aspect_width: u32,
    aspect_height: u32,
    mode: VideoDisplayMode,
) -> Option<(MFVideoNormalizedRect, RECT)> {
    let width = (client.right as i64 - client.left as i64).clamp(0, i32::MAX as i64) as i32;
    let height = (client.bottom as i64 - client.top as i64).clamp(0, i32::MAX as i64) as i32;
    if width == 0 || height == 0 || native_width == 0 || native_height == 0 {
        return None;
    }
    let mut source = MFVideoNormalizedRect {
        left: 0.0,
        top: 0.0,
        right: 1.0,
        bottom: 1.0,
    };
    let mut dest = client;
    let video_aspect = if aspect_width > 0 && aspect_height > 0 {
        aspect_width as f64 / aspect_height as f64
    } else {
        native_width as f64 / native_height as f64
    };
    match mode {
        VideoDisplayMode::Fill => {
            let target_aspect = width as f64 / height as f64;
            if video_aspect > target_aspect {
                let trim = ((1.0 - target_aspect / video_aspect) * 0.5) as f32;
                source.left = trim;
                source.right = 1.0 - trim;
            } else {
                let trim = ((1.0 - video_aspect / target_aspect) * 0.5) as f32;
                source.top = trim;
                source.bottom = 1.0 - trim;
            }
        }
        VideoDisplayMode::Fit => {
            let (fit_width, fit_height) = if video_aspect > width as f64 / height as f64 {
                (
                    width,
                    (width as f64 / video_aspect)
                        .round()
                        .clamp(1.0, height as f64) as i32,
                )
            } else {
                (
                    (height as f64 * video_aspect)
                        .round()
                        .clamp(1.0, width as f64) as i32,
                    height,
                )
            };
            dest.left += (width - fit_width) / 2;
            dest.top += (height - fit_height) / 2;
            dest.right = dest.left + fit_width;
            dest.bottom = dest.top + fit_height;
        }
        VideoDisplayMode::Center => {
            let shown_width = native_width.min(width as u32) as i32;
            let shown_height = native_height.min(height as u32) as i32;
            dest.left += (width - shown_width) / 2;
            dest.top += (height - shown_height) / 2;
            dest.right = dest.left + shown_width;
            dest.bottom = dest.top + shown_height;
            // Use integral source offsets so odd source sizes remain at native pixel scale.
            source.left = ((native_width - shown_width as u32) / 2) as f32 / native_width as f32;
            source.top = ((native_height - shown_height as u32) / 2) as f32 / native_height as f32;
            source.right = source.left + shown_width as f32 / native_width as f32;
            source.bottom = source.top + shown_height as f32 / native_height as f32;
        }
        VideoDisplayMode::Stretch | VideoDisplayMode::Manual => {}
    }
    Some((source, dest))
}

impl Drop for Video {
    fn drop(&mut self) {
        unsafe {
            let _ = self.engine.Shutdown();
        }
    }
}

// Decode one frame with the source reader. This never creates a renderer or plays audio.
pub fn validate(path: &Path) -> Result<()> {
    if !path.is_file() {
        return Err(Error::new(E_FAIL, "视频文件已移动或删除，请重新选择。"));
    }
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        let _mf = MediaFoundation;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.ok_or(E_UNEXPECTED)?;
        attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let reader =
            MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attributes).map_err(|error| {
                Error::new(
                    error.code(),
                    "无法读取视频容器。请使用完整的本地 MP4 文件，并确认文件未损坏。",
                )
            })?;
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        reader.GetNativeMediaType(stream, 0).map_err(|error| {
            Error::new(
                error.code(),
                "文件中没有可用视频流。请选择包含画面的 MP4，而非仅音频文件。",
            )
        })?;
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader
            .SetCurrentMediaType(stream, None, &media_type)
            .map_err(|error| {
                Error::new(
                    error.code(),
                    "Windows 无法解码该视频编码。请转换为 H.264 编码的 MP4，或安装对应解码器。",
                )
            })?;
        for _ in 0..64 {
            let mut flags = 0;
            let mut sample = None;
            reader
                .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
                .map_err(|error| {
                    Error::new(
                        error.code(),
                        "视频帧解码失败。文件可能损坏，请尝试 H.264 编码的 MP4。",
                    )
                })?;
            if sample.is_some() {
                return Ok(());
            }
            if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 | MF_SOURCE_READERF_ERROR.0) as u32 != 0 {
                break;
            }
        }
        Err(Error::new(
            E_FAIL,
            "视频中没有可解码的画面，请检查文件是否为空或损坏。",
        ))
    }
}
