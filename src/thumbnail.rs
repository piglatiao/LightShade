use crate::{
    picture::{Picture, fit_inside},
    slideshow,
};
use std::{
    collections::{HashSet, VecDeque},
    io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Condvar, Mutex},
    thread,
};
use windows::{
    Win32::{
        Foundation::{COLORREF, E_FAIL, E_INVALIDARG, E_UNEXPECTED, HWND, LPARAM, WPARAM},
        Graphics::Gdi::{COLOR_BACKGROUND, GetSysColor},
        Media::MediaFoundation::*,
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        UI::{Shell::DWPOS_FIT, WindowsAndMessaging::PostMessageW},
    },
    core::{Interface, PCWSTR, Result},
};

const PREVIEW_WIDTH: u32 = 640;
const PREVIEW_HEIGHT: u32 = 480;
const OUTSTANDING_LIMIT: usize = 48;
const VIDEO_BACKGROUND: COLORREF = COLORREF(0);

#[derive(Default)]
struct Jobs {
    pending: VecDeque<PathBuf>,
    outstanding: HashSet<PathBuf>,
    ready: Vec<(PathBuf, Option<Picture>)>,
    closed: bool,
}

type SharedJobs = Arc<(Mutex<Jobs>, Condvar)>;

pub struct Worker {
    jobs: SharedJobs,
}

impl Worker {
    pub fn new(owner: HWND) -> io::Result<Self> {
        let jobs = SharedJobs::default();
        let worker_jobs = Arc::clone(&jobs);
        let owner = owner.0 as usize;
        thread::Builder::new()
            .name("wallpaper-thumbnails".into())
            .spawn(move || {
                decode_loop(owner, worker_jobs);
            })?;
        Ok(Self { jobs })
    }

    /// Returns false if the caller should retry after draining completed jobs.
    pub fn request(&self, path: PathBuf) -> bool {
        let (lock, changed) = &*self.jobs;
        let mut jobs = lock.lock().unwrap_or_else(|error| error.into_inner());
        if jobs.outstanding.contains(&path) {
            return true;
        }
        if jobs.closed || jobs.outstanding.len() >= OUTSTANDING_LIMIT {
            return false;
        }
        jobs.outstanding.insert(path.clone());
        jobs.pending.push_back(path);
        changed.notify_one();
        true
    }

    pub fn take(&self) -> Vec<(PathBuf, Option<Picture>)> {
        let mut jobs = self
            .jobs
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let ready = std::mem::take(&mut jobs.ready);
        for (path, _) in &ready {
            jobs.outstanding.remove(path);
        }
        ready
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let (lock, changed) = &*self.jobs;
        let mut jobs = lock.lock().unwrap_or_else(|error| error.into_inner());
        jobs.closed = true;
        jobs.pending.clear();
        jobs.ready.clear();
        changed.notify_one();
    }
}

struct Apartment;

impl Apartment {
    fn start() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

fn decode_loop(owner: usize, shared: SharedJobs) {
    let apartment = Apartment::start();
    let (lock, changed) = &*shared;
    loop {
        let path = {
            let jobs = lock.lock().unwrap_or_else(|error| error.into_inner());
            let mut jobs = changed
                .wait_while(jobs, |jobs| jobs.pending.is_empty() && !jobs.closed)
                .unwrap_or_else(|error| error.into_inner());
            if jobs.closed {
                return;
            }
            jobs.pending.pop_front().expect("a thumbnail request")
        };
        let thumbnail = apartment.as_ref().ok().and_then(|_| decode(&path).ok());
        let mut jobs = lock.lock().unwrap_or_else(|error| error.into_inner());
        if jobs.closed {
            return;
        }
        let notify = jobs.ready.is_empty();
        jobs.ready.push((path, thumbnail));
        if notify {
            // Only post a notification. The data stays in the shared queue.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(owner as _)),
                    crate::THUMBNAIL_MESSAGE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

fn decode(path: &Path) -> Result<Picture> {
    if slideshow::is_image(path) {
        let background = COLORREF(unsafe { GetSysColor(COLOR_BACKGROUND) });
        Picture::load(path, (PREVIEW_WIDTH, PREVIEW_HEIGHT), DWPOS_FIT, background)
    } else if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
    {
        video_frame(path)
    } else {
        Err(E_INVALIDARG.into())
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

pub(crate) fn video_frame(path: &Path) -> Result<Picture> {
    if !path.is_file() {
        return Err(E_FAIL.into());
    }
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        let _mf = MediaFoundation;
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.ok_or(E_UNEXPECTED)?;
        attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attributes)?;
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let native = reader.GetNativeMediaType(stream, 0)?;
        let (width, height) = dimensions(&native)?;
        check_frame_size(width, height)?;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(stream, true)?;
        let output = MFCreateMediaType()?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader.SetCurrentMediaType(stream, None, &output)?;

        for _ in 0..64 {
            let mut flags = 0;
            let mut sample = None;
            reader.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                return Err(E_FAIL.into());
            }
            if let Some(sample) = sample {
                let current = reader.GetCurrentMediaType(stream)?;
                let (width, height) = dimensions(&current)?;
                check_frame_size(width, height)?;
                let rotation = native.GetUINT32(&MF_MT_VIDEO_ROTATION).unwrap_or(0);
                let pixel_aspect = current
                    .GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO)
                    .or_else(|_| native.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO))
                    .unwrap_or(1_u64 << 32 | 1);
                let buffer = sample.ConvertToContiguousBuffer()?;
                return read_buffer(&buffer, &current, (width, height), rotation, pixel_aspect);
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
        }
    }
    Err(E_FAIL.into())
}

fn dimensions(media: &IMFMediaType) -> Result<(u32, u32)> {
    let size = unsafe { media.GetUINT64(&MF_MT_FRAME_SIZE)? };
    Ok(((size >> 32) as u32, size as u32))
}

fn check_frame_size(width: u32, height: u32) -> Result<()> {
    // One 8K frame is allowed, but avoid decoding unbounded or malformed dimensions.
    if width == 0
        || height == 0
        || width > 8192
        || height > 8192
        || u64::from(width) * u64::from(height) > 8192 * 4320
    {
        return Err(E_INVALIDARG.into());
    }
    Ok(())
}

fn read_buffer(
    buffer: &IMFMediaBuffer,
    media: &IMFMediaType,
    size: (u32, u32),
    rotation: u32,
    pixel_aspect: u64,
) -> Result<Picture> {
    unsafe {
        if let Ok(surface) = buffer.cast::<IMF2DBuffer2>() {
            let (mut top, mut start) = (ptr::null_mut(), ptr::null_mut());
            let (mut pitch, mut length) = (0, 0);
            if surface
                .Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut top,
                    &mut pitch,
                    &mut start,
                    &mut length,
                )
                .is_ok()
            {
                let result = (|| {
                    let offset = (top as usize)
                        .checked_sub(start as usize)
                        .ok_or(E_INVALIDARG)?;
                    let bytes = locked_bytes(start, length)?;
                    sample_thumbnail(bytes, offset, pitch, size, rotation, pixel_aspect)
                })();
                surface.Unlock2D()?;
                return result;
            }
        }

        let pitch = match media.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
            Ok(value) => value as i32,
            Err(_) => MFGetStrideForBitmapInfoHeader(MFVideoFormat_RGB32.data1, size.0)?,
        };
        let mut start = ptr::null_mut();
        let mut length = 0;
        buffer.Lock(&mut start, None, Some(&mut length))?;
        let result = (|| {
            let bytes = locked_bytes(start, length)?;
            let top = if pitch < 0 {
                pitch.unsigned_abs() as usize * (size.1 - 1) as usize
            } else {
                0
            };
            sample_thumbnail(bytes, top, pitch, size, rotation, pixel_aspect)
        })();
        buffer.Unlock()?;
        result
    }
}

/// The pointer must belong to a media buffer locked until the returned slice is dropped.
unsafe fn locked_bytes<'a>(start: *const u8, length: u32) -> Result<&'a [u8]> {
    if start.is_null() || length as usize > isize::MAX as usize {
        return Err(E_INVALIDARG.into());
    }
    Ok(unsafe { std::slice::from_raw_parts(start, length as usize) })
}

fn sample_thumbnail(
    bytes: &[u8],
    top: usize,
    pitch: i32,
    (width, height): (u32, u32),
    rotation: u32,
    pixel_aspect: u64,
) -> Result<Picture> {
    check_frame_size(width, height)?;
    let row_width = width as usize * 4;
    let last = top as i64 + i64::from(pitch) * i64::from(height - 1);
    if (pitch.unsigned_abs() as usize) < row_width
        || last < 0
        || (top as u64).max(last as u64) + row_width as u64 > bytes.len() as u64
    {
        return Err(E_INVALIDARG.into());
    }
    let numerator = ((pixel_aspect >> 32) as u32).max(1);
    let denominator = (pixel_aspect as u32).max(1);
    let display_width = ((u64::from(width) * u64::from(numerator) + u64::from(denominator) / 2)
        / u64::from(denominator))
    .clamp(1, 32768) as u32;
    let (source_width, source_height, display_size) = match rotation {
        90 | 270 => (height, width, (height, display_width)),
        _ => (width, height, (display_width, height)),
    };
    let fitted = fit_inside(
        (PREVIEW_WIDTH as i32, PREVIEW_HEIGHT as i32),
        (display_size.0 as i32, display_size.1 as i32),
    );
    let out_width = fitted.Width as u32;
    let out_height = fitted.Height as u32;
    let mut preview = Vec::with_capacity((out_width * out_height * 4) as usize);
    for y in 0..out_height {
        for x in 0..out_width {
            // Average four samples within each target pixel. This samples the locked buffer in
            // place, keeping a high-resolution decode from requiring another full-sized frame.
            let mut sum = [0_u16; 3];
            for dy in [1, 3] {
                for dx in [1, 3] {
                    let px = (4 * x + dx) * source_width / (4 * out_width);
                    let py = (4 * y + dy) * source_height / (4 * out_height);
                    let (sx, sy) = match rotation {
                        90 => (width - 1 - py, px),
                        180 => (width - 1 - px, height - 1 - py),
                        270 => (py, height - 1 - px),
                        _ => (px, py),
                    };
                    let offset =
                        (top as i64 + i64::from(pitch) * i64::from(sy)) as usize + sx as usize * 4;
                    for (total, value) in sum.iter_mut().zip(&bytes[offset..offset + 3]) {
                        *total += u16::from(*value);
                    }
                }
            }
            preview.extend(sum.map(|value| ((value + 2) / 4) as u8));
            preview.push(255);
        }
    }
    Picture::from_preview_pixels(
        preview,
        (out_width, out_height),
        display_size,
        VIDEO_BACKGROUND,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_bottom_up_and_top_down_frames_scale_identically_when_rotated() {
        // Three pixels per row, followed by one padding pixel. Row order and sentinel
        // padding differ so an incorrect stride or origin cannot produce the same result.
        let red = [0, 0, 255, 0];
        let blue = [255, 0, 0, 0];
        let pad = [0, 255, 0, 0];
        let top = [red, red, blue, pad, blue, red, blue, pad].concat();
        let bottom = [blue, red, blue, pad, red, red, blue, pad].concat();
        let aspect = 2_u64 << 32 | 1;
        let normal = sample_thumbnail(&top, 0, 16, (3, 2), 90, aspect).unwrap();
        let reversed = sample_thumbnail(&bottom, 16, -16, (3, 2), 90, aspect).unwrap();
        assert_eq!(normal.source_size(), (2, 6));
        assert_eq!(normal.preview_pixels(), reversed.preview_pixels());
        assert_eq!(&normal.preview_pixels()[..4], &[255, 0, 0, 255]);
        assert_eq!(
            &normal.preview_pixels()[normal.preview_pixels().len() - 4..],
            &[255, 0, 0, 255]
        );
        assert!(sample_thumbnail(&bottom[..24], 16, -16, (3, 2), 90, aspect).is_err());
    }
}
