pub use crate::thumbs::FailureKind;
use crate::{
    picture::{Picture, fit_inside},
    slideshow,
    thumbs::{Cache, Identity},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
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
        UI::WindowsAndMessaging::PostMessageW,
    },
    core::{Interface, PCWSTR, Result},
};
const PREVIEW_WIDTH: u32 = 640;
const PREVIEW_HEIGHT: u32 = 480;
const OUTSTANDING_LIMIT: usize = 48;
// At most one decoded pixel allocation waits for the UI (2560² BGRA at most).
const READY_LIMIT: usize = 2560 * 2560 * 4;
const VIDEO_BACKGROUND: COLORREF = COLORREF(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ThumbPurpose {
    Card,
    SelectedPreview,
    CropInspect,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbJob {
    pub path: PathBuf,
    pub size: (u32, u32),
    pub purpose: ThumbPurpose,
}
impl ThumbJob {
    pub fn card(path: PathBuf) -> Self {
        Self {
            path,
            size: (640, 480),
            purpose: ThumbPurpose::Card,
        }
    }
    fn normalized(mut self) -> Self {
        if self.purpose == ThumbPurpose::Card {
            self.size = (640, 480);
            return self;
        }
        let video = self
            .path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"));
        let limit = if video {
            1920
        } else if self.purpose == ThumbPurpose::CropInspect {
            2048
        } else {
            2560
        };
        let (width, height) = (self.size.0.max(1), self.size.1.max(1));
        let edge = width.max(height).max(limit);
        self.size = (
            ((u64::from(width) * u64::from(limit)) / u64::from(edge)).max(1) as u32,
            ((u64::from(height) * u64::from(limit)) / u64::from(edge)).max(1) as u32,
        );
        self
    }
    fn key(&self) -> (PathBuf, (u32, u32)) {
        (self.path.clone(), self.size)
    }
    fn max_bytes(&self) -> usize {
        self.size.0 as usize * self.size.1 as usize * 4
    }
}
pub struct ThumbResult {
    pub job: ThumbJob,
    pub picture: Option<Picture>,
    pub failure: Option<FailureKind>,
    pub source_stamp: Option<(u64, std::time::SystemTime)>,
}
#[derive(Default)]
struct Jobs {
    pending: VecDeque<ThumbJob>,
    outstanding: HashSet<(PathBuf, (u32, u32))>,
    subscribers: HashMap<(PathBuf, (u32, u32)), Vec<ThumbJob>>,
    ready: Vec<ThumbResult>,
    ready_bytes: usize,
    latest_preview: Option<ThumbJob>,
    inflight: Option<ThumbJob>,
    closed: bool,
}
impl Jobs {
    fn select_preview(&mut self, job: &ThumbJob) {
        if self.latest_preview.as_ref() == Some(job) {
            return;
        }
        self.latest_preview = Some(job.clone());
        self.subscribers.retain(|_, requests| {
            requests.retain(|request| request.purpose == ThumbPurpose::Card || request == job);
            !requests.is_empty()
        });
        self.pending
            .retain(|pending| self.subscribers.contains_key(&pending.key()));
        for pending in &mut self.pending {
            // Keep a valid card subscriber when its former HD decode is superseded.
            if let Some(request) = self
                .subscribers
                .get(&pending.key())
                .and_then(|requests| requests.iter().max_by_key(|request| request.purpose))
            {
                *pending = request.clone();
            }
        }
        self.ready
            .retain(|result| result.job.purpose == ThumbPurpose::Card || result.job == *job);
        let mut allocations = HashSet::new();
        self.ready_bytes = self
            .ready
            .iter()
            .filter(|result| allocations.insert(result.job.key()))
            .map(|result| result.picture.as_ref().map_or(0, Picture::pixel_bytes))
            .sum();
        self.outstanding.retain(|key| {
            self.subscribers.contains_key(key)
                || self.ready.iter().any(|result| result.job.key() == *key)
                || self.inflight.as_ref().is_some_and(|job| job.key() == *key)
        });
    }
    fn finish(
        &mut self,
        job: &ThumbJob,
        picture: Option<Picture>,
        failure: Option<FailureKind>,
        source_stamp: Option<(u64, std::time::SystemTime)>,
    ) -> bool {
        self.inflight = None;
        let requests = self.subscribers.remove(&job.key()).unwrap_or_default();
        if requests.is_empty() {
            self.outstanding.remove(&job.key());
            return false;
        }
        let notify = self.ready.is_empty();
        // All purpose subscribers below share the same Arc, counted once.
        self.ready_bytes += picture.as_ref().map_or(0, Picture::pixel_bytes);
        for request in requests {
            self.ready.push(ThumbResult {
                job: request,
                picture: picture.clone(),
                failure,
                source_stamp,
            });
        }
        debug_assert!(self.ready_bytes <= READY_LIMIT);
        notify
    }
}
type SharedJobs = Arc<(Mutex<Jobs>, Condvar)>;
pub struct Worker {
    jobs: SharedJobs,
}
impl Worker {
    pub fn new(owner: HWND) -> io::Result<Self> {
        let directory = std::env::var_os("LOCALAPPDATA")
            .map(|path| PathBuf::from(path).join("LightShade").join("thumbs"));
        Self::start(owner, directory)
    }
    pub fn with_cache(owner: HWND, directory: PathBuf) -> io::Result<Self> {
        Self::start(owner, Some(directory))
    }
    fn start(owner: HWND, directory: Option<PathBuf>) -> io::Result<Self> {
        let jobs = SharedJobs::default();
        let worker_jobs = Arc::clone(&jobs);
        let owner = owner.0 as usize;
        thread::Builder::new()
            .name("wallpaper-thumbnails".into())
            .spawn(move || decode_loop(owner, worker_jobs, directory))?;
        Ok(Self { jobs })
    }
    /// False means retry after draining completed jobs.
    pub fn request(&self, path: PathBuf) -> bool {
        self.request_job(ThumbJob::card(path))
    }
    pub fn request_job(&self, job: ThumbJob) -> bool {
        let job = job.normalized();
        let (lock, changed) = &*self.jobs;
        let mut jobs = lock.lock().unwrap_or_else(|error| error.into_inner());
        if jobs.closed {
            return false;
        }
        if job.purpose != ThumbPurpose::Card {
            jobs.select_preview(&job);
            changed.notify_one();
        }
        if jobs.outstanding.contains(&job.key()) {
            if let Some(index) = jobs
                .ready
                .iter()
                .position(|result| result.job.key() == job.key())
            {
                if !jobs.ready.iter().any(|result| {
                    result.job.key() == job.key() && result.job.purpose == job.purpose
                }) {
                    let picture = jobs.ready[index].picture.clone();
                    let failure = jobs.ready[index].failure;
                    let source_stamp = jobs.ready[index].source_stamp;
                    jobs.ready.push(ThumbResult {
                        job,
                        picture,
                        failure,
                        source_stamp,
                    });
                }
                return true;
            }
            {
                let requests = jobs.subscribers.entry(job.key()).or_default();
                if !requests
                    .iter()
                    .any(|request| request.purpose == job.purpose)
                {
                    requests.push(job.clone());
                }
            }
            // A queued card can be promoted without scheduling another decode.
            if let Some(index) = jobs
                .pending
                .iter()
                .position(|pending| pending.key() == job.key() && pending.purpose < job.purpose)
            {
                jobs.pending.remove(index);
            } else {
                return true;
            }
        } else {
            if job.purpose == ThumbPurpose::Card && jobs.outstanding.len() >= OUTSTANDING_LIMIT {
                return false;
            }
            jobs.outstanding.insert(job.key());
            jobs.subscribers.insert(job.key(), vec![job.clone()]);
        }
        let index = jobs
            .pending
            .iter()
            .position(|pending| pending.purpose < job.purpose)
            .unwrap_or(jobs.pending.len());
        jobs.pending.insert(index, job);
        changed.notify_one();
        true
    }
    pub fn take_jobs(&self) -> Vec<ThumbResult> {
        let (lock, changed) = &*self.jobs;
        let mut jobs = lock.lock().unwrap_or_else(|error| error.into_inner());
        let ready = std::mem::take(&mut jobs.ready);
        jobs.ready_bytes = 0;
        for result in &ready {
            jobs.outstanding.remove(&result.job.key());
        }
        changed.notify_one();
        ready
    }
    pub fn take(&self) -> Vec<(PathBuf, Option<Picture>)> {
        self.take_jobs()
            .into_iter()
            .map(|result| (result.job.path, result.picture))
            .collect()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let (lock, changed) = &*self.jobs;
        let mut jobs = lock.lock().unwrap_or_else(|error| error.into_inner());
        jobs.closed = true;
        jobs.pending.clear();
        jobs.ready.clear();
        jobs.outstanding.clear();
        jobs.subscribers.clear();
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
fn decode_loop(owner: usize, shared: SharedJobs, directory: Option<PathBuf>) {
    let apartment = Apartment::start();
    let mut cache = Cache::new(directory);
    let (lock, changed) = &*shared;
    loop {
        let job = {
            let jobs = lock.lock().unwrap_or_else(|error| error.into_inner());
            let mut jobs = changed
                .wait_while(jobs, |jobs| {
                    !jobs.closed && (jobs.pending.is_empty() || !jobs.ready.is_empty())
                })
                .unwrap_or_else(|error| error.into_inner());
            if jobs.closed {
                return;
            }
            let job = jobs.pending.pop_front().expect("a thumbnail request");
            jobs.inflight = Some(job.clone());
            job
        };
        let (decoded, source_stamp) = with_source_stamp(&job.path, || {
            if apartment.is_ok() {
                decode(&job, &mut cache)
            } else {
                Err(FailureKind::Decode)
            }
        });
        let (picture, failure) = match decoded {
            Ok(picture) => (Some(picture), None),
            Err(error) => (None, Some(error)),
        };
        let mut jobs = lock.lock().unwrap_or_else(|error| error.into_inner());
        if jobs.closed {
            return;
        }
        let notify = jobs.finish(&job, picture, failure, source_stamp);
        if notify {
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
fn source_stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let metadata = path.metadata().ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}
fn with_source_stamp(
    path: &Path,
    decode: impl FnOnce() -> std::result::Result<Picture, FailureKind>,
) -> (
    std::result::Result<Picture, FailureKind>,
    Option<(u64, std::time::SystemTime)>,
) {
    let stamp = source_stamp(path);
    let decoded = decode();
    let decoded = if source_stamp(path) != stamp {
        Err(FailureKind::Changed)
    } else {
        decoded
    };
    (decoded, stamp)
}
fn decode(job: &ThumbJob, cache: &mut Cache) -> std::result::Result<Picture, FailureKind> {
    if let Some(failure) = cache.failure(&job.path) {
        return Err(failure);
    }
    let video = job
        .path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"));
    let background = if video {
        VIDEO_BACKGROUND
    } else {
        COLORREF(unsafe { GetSysColor(COLOR_BACKGROUND) })
    };
    let result = (|| {
        if !video && !slideshow::is_image(&job.path) {
            return Err(FailureKind::Unsupported);
        }
        let identity = Identity::new(&job.path, job.size, job.purpose as u8, background)
            .map_err(|e| FailureKind::from_io(&e))?;
        if let Some(picture) = cache.get(&identity) {
            return Ok(picture);
        }
        let picture = if video {
            video_frame_sized(&job.path, job.size)
        } else {
            Picture::load_preview(
                &job.path,
                job.size,
                background,
                job.purpose != ThumbPurpose::Card,
            )
        }
        .map_err(|error| FailureKind::from_decode(&error))?;
        let current = Identity::new(&job.path, job.size, job.purpose as u8, background)
            .map_err(|e| FailureKind::from_io(&e))?;
        if current != identity {
            return Err(FailureKind::Changed);
        }
        cache.put(identity, &picture);
        Ok(picture)
    })();
    if let Err(kind) = result {
        cache.failed(job.path.clone(), kind);
    }
    result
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
    video_frame_sized(path, (PREVIEW_WIDTH, PREVIEW_HEIGHT))
}
fn video_frame_sized(path: &Path, target: (u32, u32)) -> Result<Picture> {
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
        let duration = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .ok()
            .and_then(|mut value| {
                use windows::Win32::System::Com::StructuredStorage::{
                    PropVariantClear, PropVariantToUInt64,
                };
                let duration = PropVariantToUInt64(&value).ok();
                let _ = PropVariantClear(&mut value);
                duration
            });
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
                let mut picture = read_buffer(
                    &buffer,
                    &current,
                    (width, height),
                    rotation,
                    pixel_aspect,
                    target,
                )?;
                picture.set_duration_100ns(duration);
                return Ok(picture);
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
    target: (u32, u32),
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
                    sample_thumbnail(bytes, offset, pitch, size, rotation, pixel_aspect, target)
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
            sample_thumbnail(bytes, top, pitch, size, rotation, pixel_aspect, target)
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
    target: (u32, u32),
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
        (target.0 as i32, target.1 as i32),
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
