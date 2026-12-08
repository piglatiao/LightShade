use std::{os::windows::ffi::OsStrExt, path::Path};

use windows::{
    Win32::{
        Foundation::{E_UNEXPECTED, HWND, LPARAM, RECT, WPARAM},
        Media::MediaFoundation::{
            CLSID_MFMediaEngineClassFactory, IMFMediaEngine, IMFMediaEngineClassFactory,
            IMFMediaEngineEx, IMFMediaEngineNotify, IMFMediaEngineNotify_Impl, MF_ACCESSMODE_READ,
            MF_E_INVALIDMEDIATYPE, MF_FILEFLAGS_NONE, MF_MEDIA_ENGINE_CALLBACK,
            MF_MEDIA_ENGINE_EVENT_ERROR, MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA,
            MF_MEDIA_ENGINE_FORCEMUTE, MF_MEDIA_ENGINE_PLAYBACK_HWND, MF_MT_MAJOR_TYPE,
            MF_OPENMODE_FAIL_IF_NOT_EXIST, MF_VERSION, MFCreateAttributes, MFCreateFile,
            MFMediaType_Audio, MFSTARTUP_FULL, MFShutdown, MFStartup, MFVideoNormalizedRect,
        },
        System::Com::{
            CLSCTX_INPROC_SERVER, CoCreateInstance,
            StructuredStorage::{PropVariantClear, PropVariantToGUID},
        },
        UI::WindowsAndMessaging::{GetClientRect, PostMessageW, WM_APP},
    },
    core::{BSTR, Interface, PCWSTR, Result, implement},
};

pub const VIDEO_ERROR: u32 = WM_APP + 0x40;
pub const VIDEO_READY: u32 = WM_APP + 0x41;

#[implement(IMFMediaEngineNotify)]
struct VideoEvents {
    owner: usize,
    video_window: usize,
}

impl IMFMediaEngineNotify_Impl for VideoEvents_Impl {
    fn EventNotify(&self, event: u32, _: usize, detail: u32) -> Result<()> {
        let message = match event as i32 {
            event if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 => VIDEO_ERROR,
            event if event == MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA.0 => VIDEO_READY,
            _ => return Ok(()),
        };
        // The Media Foundation callback runs on its own threads. Keep player calls on the UI thread.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.owner as _)),
                message,
                WPARAM(self.video_window),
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
    muted: bool,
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
            let callback: IMFMediaEngineNotify = VideoEvents {
                owner: owner.0 as usize,
                video_window: hwnd.0 as usize,
            }
            .into();
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 2)?;
            let attributes = attributes.ok_or(E_UNEXPECTED)?;
            attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &callback)?;
            attributes.SetUINT64(&MF_MEDIA_ENGINE_PLAYBACK_HWND, hwnd.0 as usize as u64)?;
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            let engine_flags = if mute {
                MF_MEDIA_ENGINE_FORCEMUTE.0 as u32
            } else {
                0
            };
            let engine = factory.CreateInstance(engine_flags, &attributes)?;
            let video = Self {
                engine,
                muted: mute,
                _media_foundation: media_foundation,
            };
            let engine_ex: IMFMediaEngineEx = video.engine.cast()?;
            video.engine.SetLoop(loop_playback)?;
            video.engine.SetMuted(mute)?;
            video.engine.SetAutoPlay(true)?;
            // Open the selected path as a local file. The URL hint just identifies the container.
            engine_ex.SetSourceFromByteStream(&source, &BSTR::from("wallpaper.mp4"))?;
            Ok(video)
        }
    }

    pub fn update_layout(&self, hwnd: HWND) -> Result<()> {
        unsafe {
            if !self.engine.HasVideo().as_bool() {
                return Err(MF_E_INVALIDMEDIATYPE.into());
            }
            let engine_ex: IMFMediaEngineEx = self.engine.cast()?;
            if self.muted && self.engine.HasAudio().as_bool() {
                // Container or codec differences may prevent stream selection. Force-mute still applies.
                let _ = disable_audio(&engine_ex);
            }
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

fn disable_audio(engine: &IMFMediaEngineEx) -> Result<()> {
    unsafe {
        let mut changed = false;
        for index in 0..engine.GetNumberOfStreams()? {
            let mut attribute = engine.GetStreamAttribute(index, &MF_MT_MAJOR_TYPE)?;
            let major_type = PropVariantToGUID(&attribute);
            PropVariantClear(&mut attribute)?;
            if major_type? == MFMediaType_Audio && engine.GetStreamSelection(index)?.as_bool() {
                engine.SetStreamSelection(index, false)?;
                changed = true;
            }
        }
        if changed {
            engine.ApplyStreamSelections()?;
        }
        Ok(())
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        unsafe {
            let _ = self.engine.Shutdown();
        }
    }
}
