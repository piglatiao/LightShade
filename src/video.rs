use std::{
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, E_UNEXPECTED, HWND, LPARAM, RECT, WPARAM},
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
    pub fn configure(&self, looping: bool, mute: bool) -> Result<()> {
        unsafe {
            self.engine.SetLoop(looping)?;
            self.engine.SetMuted(mute)
        }
    }

    pub fn update_layout(&self, hwnd: HWND) -> Result<()> {
        unsafe {
            if !self.engine.HasVideo().as_bool() {
                return Err(MF_E_INVALIDMEDIATYPE.into());
            }
            let engine_ex: IMFMediaEngineEx = self.engine.cast()?;
            let mut dest = RECT::default();
            GetClientRect(hwnd, &mut dest)?;
            let mut aspect_width = 0;
            let mut aspect_height = 0;
            self.engine
                .GetVideoAspectRatio(Some(&mut aspect_width), Some(&mut aspect_height))?;
            let width = dest.right - dest.left;
            let height = dest.bottom - dest.top;
            if width <= 0 || height <= 0 || aspect_width == 0 || aspect_height == 0 {
                return Ok(());
            }

            let target_aspect = width as f32 / height as f32;
            let video_aspect = aspect_width as f32 / aspect_height as f32;
            let (trim_x, trim_y) = if video_aspect > target_aspect {
                ((1.0 - target_aspect / video_aspect) * 0.5, 0.0)
            } else {
                (0.0, (1.0 - video_aspect / target_aspect) * 0.5)
            };
            let source = MFVideoNormalizedRect {
                left: trim_x,
                top: trim_y,
                right: 1.0 - trim_x,
                bottom: 1.0 - trim_y,
            };
            engine_ex.UpdateVideoStream(Some(&source), Some(&dest), None)
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    #[test]
    fn headless_video_probe_decodes_h264_and_distinguishes_missing_corrupt_and_audio_only() {
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        }
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                unsafe {
                    CoUninitialize();
                }
            }
        }
        let _apartment = Apartment;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-data/video-probe");
        std::fs::create_dir_all(&root).unwrap();
        let video = root.join("测试视频.mp4");
        // Create two plain synthetic frames with the OS H.264 encoder. No render window/audio device.
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
            let _mf = MediaFoundation;
            let wide: Vec<_> = video.as_os_str().encode_wide().chain([0]).collect();
            let writer = MFCreateSinkWriterFromURL(PCWSTR(wide.as_ptr()), None, None).unwrap();
            let output = MFCreateMediaType().unwrap();
            output
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .unwrap();
            output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).unwrap();
            output.SetUINT32(&MF_MT_AVG_BITRATE, 100_000).unwrap();
            output
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .unwrap();
            output
                .SetUINT64(&MF_MT_FRAME_SIZE, (64u64 << 32) | 64)
                .unwrap();
            output
                .SetUINT64(&MF_MT_FRAME_RATE, (10u64 << 32) | 1)
                .unwrap();
            output
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)
                .unwrap();
            let stream = writer.AddStream(&output).unwrap();
            let input = MFCreateMediaType().unwrap();
            output.CopyAllItems(&input).unwrap();
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).unwrap();
            writer.SetInputMediaType(stream, &input, None).unwrap();
            writer.BeginWriting().unwrap();
            for i in 0..2 {
                let buffer = MFCreateMemoryBuffer(64 * 64 * 4).unwrap();
                let mut data = std::ptr::null_mut();
                buffer.Lock(&mut data, None, None).unwrap();
                std::ptr::write_bytes(data, 80 + i as u8 * 40, 64 * 64 * 4);
                buffer.Unlock().unwrap();
                buffer.SetCurrentLength(64 * 64 * 4).unwrap();
                let sample = MFCreateSample().unwrap();
                sample.AddBuffer(&buffer).unwrap();
                sample.SetSampleTime(i * 1_000_000).unwrap();
                sample.SetSampleDuration(1_000_000).unwrap();
                writer.WriteSample(stream, &sample).unwrap();
            }
            writer.Finalize().unwrap();
        }
        validate(&video).unwrap();
        let thumbnail = crate::thumbnail::video_frame(&video).unwrap();
        assert_eq!(thumbnail.source_size(), (64, 64));
        let frame_pixels = thumbnail.preview_pixels();
        assert!(frame_pixels.chunks_exact(4).all(|pixel| {
            pixel[0..3]
                .iter()
                .all(|&channel| (60..=100).contains(&channel))
                && pixel[3] == 255
        }));
        assert!(
            validate(&root.join("missing.mp4"))
                .unwrap_err()
                .message()
                .contains("移动或删除")
        );
        let corrupt = root.join("corrupt.mp4");
        std::fs::write(&corrupt, b"not a media container").unwrap();
        assert!(validate(&corrupt).unwrap_err().message().contains("容器"));
        let audio = root.join("audio-only.wav");
        let mut wav = Vec::from(&b"RIFF"[..]);
        wav.extend(1036u32.to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(8000u32.to_le_bytes());
        wav.extend(16000u32.to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(1000u32.to_le_bytes());
        wav.extend([0; 1000]);
        std::fs::write(&audio, wav).unwrap();
        assert!(
            validate(&audio)
                .unwrap_err()
                .message()
                .contains("没有可用视频流")
        );
        for path in [video, corrupt, audio] {
            std::fs::remove_file(path).unwrap();
        }
    }
}
