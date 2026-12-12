pub use crate::crop_geometry::CropRect;
use std::{
    fs::{self, OpenOptions},
    hash::{Hash, Hasher},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::{
            COLORREF, E_FAIL, E_INVALIDARG, E_OUTOFMEMORY, GENERIC_READ, GENERIC_WRITE, RECT,
            WINCODEC_ERR_PROPERTYNOTFOUND, WINCODEC_ERR_UNSUPPORTEDOPERATION,
        },
        Graphics::{Gdi::*, Imaging::*},
        Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
        System::Com::{
            CLSCTX_INPROC_SERVER, CoCreateInstance,
            StructuredStorage::{PROPVARIANT, PropVariantClear, PropVariantToUInt32},
        },
        UI::Shell::{DESKTOP_WALLPAPER_POSITION, DWPOS_FILL, DWPOS_FIT, DWPOS_STRETCH},
    },
    core::{Error, Interface, PCWSTR, Result, w},
};
const MAX_PREVIEW_BYTES: u32 = 64 * 1024 * 1024;
const MAX_SOURCE_PIXELS: u64 = 64_000_000;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub struct Picture {
    pixels: Arc<Vec<u8>>,
    info: BITMAPINFO,
    screen: RECT,
    destination: WICRect,
    source_size: (u32, u32),
    duration_100ns: Option<u64>,
    background: COLORREF,
}
impl Picture {
    /// A tightly packed, top-down BGRX preview whose normalized coordinates match the source.
    pub(crate) fn from_preview_pixels(
        pixels: Vec<u8>,
        size: (u32, u32),
        source_size: (u32, u32),
        background: COLORREF,
    ) -> Result<Self> {
        if pixels.len() != checked_bytes(size)? as usize {
            return Err(E_INVALIDARG.into());
        }
        check_source_size(source_size.0, source_size.1)?;
        let (width, height) = (size.0 as i32, size.1 as i32);
        Ok(Self {
            pixels: pixels.into(),
            info: bitmap_info(width, height),
            screen: RECT {
                right: width,
                bottom: height,
                ..Default::default()
            },
            destination: WICRect {
                Width: width,
                Height: height,
                ..Default::default()
            },
            source_size,
            duration_100ns: None,
            background,
        })
    }
    pub fn load(
        path: &Path,
        size: (u32, u32),
        position: DESKTOP_WALLPAPER_POSITION,
        background: COLORREF,
    ) -> Result<Self> {
        Self::render(path, size, position, None, background)
    }
    pub fn render(
        path: &Path,
        size: (u32, u32),
        position: DESKTOP_WALLPAPER_POSITION,
        crop: Option<CropRect>,
        background: COLORREF,
    ) -> Result<Self> {
        Self::render_quality(path, size, position, crop, background, false)
    }
    /// Decode a source-aligned preview; selected/crop previews use WIC high quality cubic.
    pub fn load_preview(
        path: &Path,
        size: (u32, u32),
        background: COLORREF,
        high_quality: bool,
    ) -> Result<Self> {
        Self::render_quality(path, size, DWPOS_FIT, None, background, high_quality)
    }
    fn render_quality(
        path: &Path,
        size: (u32, u32),
        position: DESKTOP_WALLPAPER_POSITION,
        crop: Option<CropRect>,
        background: COLORREF,
        high_quality: bool,
    ) -> Result<Self> {
        if !matches!(position, DWPOS_FILL | DWPOS_FIT | DWPOS_STRETCH) {
            return Err(E_INVALIDARG.into());
        }
        checked_bytes(size)?;
        let screen = RECT {
            right: size.0 as i32,
            bottom: size.1 as i32,
            ..Default::default()
        };
        unsafe {
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let wide = wide_path(path);
            let decoder = factory.CreateDecoderFromFilename(
                PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?;
            let frame = decoder.GetFrame(0)?;
            let mut width = 0;
            let mut height = 0;
            frame.GetSize(&mut width, &mut height)?;
            check_source_size(width, height)?;
            let mut source: IWICBitmapSource = frame.cast()?;
            if decoder.GetContainerFormat()? == GUID_ContainerFormatJpeg {
                let orientation = exif_orientation(&frame)?;
                if orientation != 1 {
                    let rotator = factory.CreateBitmapFlipRotator()?;
                    rotator.Initialize(&source, orientation_transform(orientation)?)?;
                    source = rotator.cast()?;
                    source.GetSize(&mut width, &mut height)?;
                }
            }
            let source_size = (width, height);
            let mut source_rect = crop_to_pixels(crop.unwrap_or(CropRect::FULL), width, height)?;
            let mut destination = WICRect {
                Width: size.0 as i32,
                Height: size.1 as i32,
                ..Default::default()
            };
            if position == DWPOS_FILL {
                let fitted = fit_inside(
                    (source_rect.Width, source_rect.Height),
                    (size.0 as i32, size.1 as i32),
                );
                source_rect.X += fitted.X;
                source_rect.Y += fitted.Y;
                source_rect.Width = fitted.Width;
                source_rect.Height = fitted.Height;
            } else if position == DWPOS_FIT {
                destination = fit_inside(
                    (destination.Width, destination.Height),
                    (source_rect.Width, source_rect.Height),
                );
            }
            if source_rect.X != 0
                || source_rect.Y != 0
                || source_rect.Width as u32 != width
                || source_rect.Height as u32 != height
            {
                let clipper = factory.CreateBitmapClipper()?;
                clipper.Initialize(&source, &source_rect)?;
                source = clipper.cast()?;
            }
            if (source_rect.Width, source_rect.Height) != (destination.Width, destination.Height) {
                let scaler = factory.CreateBitmapScaler()?;
                scaler.Initialize(
                    &source,
                    destination.Width as u32,
                    destination.Height as u32,
                    if high_quality {
                        WICBitmapInterpolationModeHighQualityCubic
                    } else {
                        WICBitmapInterpolationModeFant
                    },
                )?;
                source = scaler.cast()?;
            }
            let converter = factory.CreateFormatConverter()?;
            converter.Initialize(
                &source,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            let bytes = checked_bytes((destination.Width as u32, destination.Height as u32))?;
            let mut pixels = Vec::new();
            pixels
                .try_reserve_exact(bytes as usize)
                .map_err(|_| E_OUTOFMEMORY)?;
            pixels.resize(bytes as usize, 0);
            converter.CopyPixels(ptr::null(), destination.Width as u32 * 4, &mut pixels)?;
            composite_background(&mut pixels, background);
            Ok(Self {
                pixels: pixels.into(),
                info: bitmap_info(destination.Width, destination.Height),
                screen,
                destination,
                source_size,
                duration_100ns: None,
                background,
            })
        }
    }
    pub fn preview_size(&self) -> (u32, u32) {
        (
            self.destination.Width as u32,
            self.destination.Height as u32,
        )
    }
    pub fn duration_100ns(&self) -> Option<u64> {
        self.duration_100ns
    }
    pub(crate) fn set_duration_100ns(&mut self, duration: Option<u64>) {
        self.duration_100ns = duration;
    }
    pub fn pixel_bytes(&self) -> usize {
        self.pixels.len()
    }
    pub(crate) fn restore_source_size(&mut self, size: (u32, u32)) -> Result<()> {
        check_source_size(size.0, size.1)?;
        self.source_size = size;
        Ok(())
    }
    /// Cache only the fitted pixels, without desktop background margins.
    pub(crate) fn write_jpeg(&self, path: &Path) -> Result<()> {
        use windows::Win32::System::Com::StructuredStorage::PROPBAG2;
        use windows::core::PWSTR;
        unsafe {
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let stream = factory.CreateStream()?;
            let wide = wide_path(path);
            stream.InitializeFromFilename(PCWSTR(wide.as_ptr()), GENERIC_WRITE.0)?;
            let encoder = factory.CreateEncoder(&GUID_ContainerFormatJpeg, ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let (mut frame, mut options) = (None, None);
            encoder.CreateNewFrame(&mut frame, &mut options)?;
            let mut name: Vec<u16> = "ImageQuality".encode_utf16().chain([0]).collect();
            let property = PROPBAG2 {
                pstrName: PWSTR(name.as_mut_ptr()),
                ..Default::default()
            };
            // VT_R4 is a scalar VARIANT. Calling its COM ABI avoids enabling all Ole
            // bindings just for IPropertyBag2::Write (gated by windows-rs).
            #[repr(C)]
            struct FloatVariant {
                vt: u16,
                reserved: [u16; 3],
                value: [usize; 2],
            }
            #[repr(C)]
            struct PropertyBagVtable {
                base: windows::core::IUnknown_Vtbl,
                read: usize,
                write: unsafe extern "system" fn(
                    *mut std::ffi::c_void,
                    u32,
                    *const PROPBAG2,
                    *const FloatVariant,
                ) -> windows::core::HRESULT,
            }
            let quality = FloatVariant {
                vt: 4,
                reserved: [0; 3],
                value: [0.8_f32.to_bits() as usize, 0],
            };
            let raw = options.as_ref().ok_or(E_FAIL)?.as_raw();
            let vtable = *(raw as *const *const PropertyBagVtable);
            ((*vtable).write)(raw, 1, &property, &quality).ok()?;
            let frame = frame.ok_or(E_FAIL)?;
            frame.Initialize(options.as_ref())?;
            let (width, height) = self.preview_size();
            frame.SetSize(width, height)?;
            let mut format = GUID_WICPixelFormat24bppBGR;
            frame.SetPixelFormat(&mut format)?;
            if format != GUID_WICPixelFormat24bppBGR {
                return Err(E_FAIL.into());
            }
            let mut row = vec![0u8; width as usize * 3];
            for pixels in self.pixels.chunks_exact(width as usize * 4) {
                for (out, pixel) in row.chunks_exact_mut(3).zip(pixels.chunks_exact(4)) {
                    out.copy_from_slice(&pixel[..3]);
                }
                frame.WritePixels(1, width * 3, &row)?;
            }
            frame.Commit()?;
            encoder.Commit()
        }
    }
    pub fn source_size(&self) -> (u32, u32) {
        self.source_size
    }
    pub fn paint(&self, dc: HDC) {
        let rect = self.destination;
        fill(dc, self.screen, self.background);
        unsafe {
            SetDIBitsToDevice(
                dc,
                rect.X,
                rect.Y,
                rect.Width as u32,
                rect.Height as u32,
                0,
                0,
                0,
                rect.Height as u32,
                self.pixels.as_ptr().cast(),
                &self.info,
                DIB_RGB_COLORS,
            );
        }
    }
    // Reuse the decoded preview during dragging instead of decoding the source on each move.
    pub fn paint_crop(&self, dc: HDC, crop: CropRect, bounds: RECT) {
        self.paint_mode(dc, crop, bounds, DWPOS_FIT);
    }
    pub fn paint_mode(
        &self,
        dc: HDC,
        mut crop: CropRect,
        bounds: RECT,
        position: DESKTOP_WALLPAPER_POSITION,
    ) {
        fill(dc, bounds, self.background);
        if position == DWPOS_FILL {
            crop = crop.fit_aspect(crate::crop_geometry::normalized_aspect(
                self.source_size,
                (
                    (bounds.right - bounds.left).max(1) as u32,
                    (bounds.bottom - bounds.top).max(1) as u32,
                ),
            ));
        }
        let Ok(source) = crop_to_pixels(
            crop,
            self.destination.Width as u32,
            self.destination.Height as u32,
        ) else {
            return;
        };
        let Ok(full_source) = crop_to_pixels(crop, self.source_size.0, self.source_size.1) else {
            return;
        };
        let dest = if position == DWPOS_STRETCH {
            WICRect {
                Width: bounds.right - bounds.left,
                Height: bounds.bottom - bounds.top,
                ..Default::default()
            }
        } else {
            fit_inside(
                (bounds.right - bounds.left, bounds.bottom - bounds.top),
                (full_source.Width, full_source.Height),
            )
        };
        unsafe {
            let old = SetStretchBltMode(dc, HALFTONE);
            StretchDIBits(
                dc,
                bounds.left + dest.X,
                bounds.top + dest.Y,
                dest.Width,
                dest.Height,
                source.X,
                // StretchDIBits uses a bottom-relative source origin even for our top-down DIB.
                self.destination.Height - source.Y - source.Height,
                source.Width,
                source.Height,
                Some(self.pixels.as_ptr().cast()),
                &self.info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            SetStretchBltMode(dc, STRETCH_BLT_MODE(old));
        }
    }
    pub(crate) fn write_png(&self, path: &Path) -> Result<()> {
        unsafe {
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let stream = factory.CreateStream()?;
            let wide = wide_path(path);
            stream.InitializeFromFilename(PCWSTR(wide.as_ptr()), GENERIC_WRITE.0)?;
            let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            let mut options = None;
            encoder.CreateNewFrame(&mut frame, &mut options)?;
            let frame = frame.ok_or(E_FAIL)?;
            frame.Initialize(options.as_ref())?;
            frame.SetSize(self.screen.right as u32, self.screen.bottom as u32)?;
            let mut format = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut format)?;
            if format != GUID_WICPixelFormat32bppBGRA {
                return Err(E_FAIL.into());
            }
            // Row scratch space avoids a second desktop-sized bitmap.
            let [r, g, b, _] = self.background.0.to_le_bytes();
            let stride = self.screen.right as usize * 4;
            let mut row = [b, g, r, 255].repeat(self.screen.right as usize);
            let dest = self.destination;
            for y in 0..self.screen.bottom {
                if y >= dest.Y && y < dest.Y + dest.Height {
                    let offset = (y - dest.Y) as usize * dest.Width as usize * 4;
                    row[dest.X as usize * 4..(dest.X + dest.Width) as usize * 4]
                        .copy_from_slice(&self.pixels[offset..offset + dest.Width as usize * 4]);
                } else {
                    for pixel in row.as_chunks_mut::<4>().0 {
                        *pixel = [b, g, r, 255];
                    }
                }
                frame.WritePixels(1, stride as u32, &row)?;
            }
            frame.Commit()?;
            encoder.Commit()
        }
    }
}

fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn crop_cache(
    source: &Path,
    directory: &Path,
    crop: CropRect,
    size: (u32, u32),
    background: COLORREF,
) -> Result<PathBuf> {
    render_cache(source, directory, Some(crop), DWPOS_FIT, size, background)
}

pub fn render_cache(
    source: &Path,
    directory: &Path,
    crop: Option<CropRect>,
    position: DESKTOP_WALLPAPER_POSITION,
    size: (u32, u32),
    background: COLORREF,
) -> Result<PathBuf> {
    let crop = crop.unwrap_or(CropRect::FULL);
    let crop = crop.clamped().ok_or(E_INVALIDARG)?;
    checked_bytes(size)?;
    let identity = source_identity(source)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ("image-v3", &identity, position.0, size, background.0).hash(&mut hasher);
    for value in [crop.x, crop.y, crop.width, crop.height] {
        value.to_bits().hash(&mut hasher);
    }
    fs::create_dir_all(directory).map_err(io_error)?;
    let destination = directory.join(format!("crop-{:016x}.png", hasher.finish()));
    if valid_cache(&destination, size) {
        return Ok(destination);
    }
    let picture = Picture::render(source, size, position, Some(crop), background)?;
    if source_identity(source)? != identity {
        return Err(Error::new(E_FAIL, "图片在裁剪期间已更改，请重新打开裁剪。"));
    }
    let temp_path = directory.join(format!(
        "crop-{}-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp_path)
        .map_err(io_error)?;
    let temp = TempFile(temp_path);
    picture.write_png(&temp.0)?;
    drop(picture);
    OpenOptions::new()
        .write(true)
        .open(&temp.0)
        .and_then(|file| file.sync_all())
        .map_err(io_error)?;
    if !valid_cache(&temp.0, size) {
        return Err(Error::new(E_FAIL, "裁剪缓存解码验证失败。"));
    }
    let from = wide_path(&temp.0);
    let to = wide_path(&destination);
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )?;
    }
    // Ownership is required for cleanup. A failed marker write must not invalidate a usable wallpaper.
    let _ = crate::cache::register(&destination);
    Ok(destination)
}
struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn source_identity(path: &Path) -> Result<String> {
    let metadata = fs::metadata(path).map_err(io_error)?;
    let stamp = metadata
        .modified()
        .map_err(io_error)?
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    Ok(format!(
        "{}|{}|{stamp}",
        fs::canonicalize(path).map_err(io_error)?.to_string_lossy(),
        metadata.len()
    ))
}
fn valid_cache(path: &Path, size: (u32, u32)) -> bool {
    // Pixel decoding detects truncated PNG data that a header-only check would accept.
    Picture::load(path, size, DWPOS_STRETCH, COLORREF(0))
        .is_ok_and(|picture| picture.source_size == size)
}
fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}
fn io_error(error: std::io::Error) -> Error {
    Error::new(E_FAIL, error.to_string())
}
fn check_source_size(width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 {
        return Err(E_INVALIDARG.into());
    }
    if width > 32768 || height > 32768 || u64::from(width) * u64::from(height) > MAX_SOURCE_PIXELS {
        return Err(Error::new(
            E_OUTOFMEMORY,
            "图片超过 6400 万像素或单边 32768 像素，请先缩小图片。",
        ));
    }
    Ok(())
}
fn checked_bytes(size: (u32, u32)) -> Result<u32> {
    if size.0 == 0 || size.1 == 0 {
        return Err(E_INVALIDARG.into());
    }
    size.0
        .checked_mul(size.1)
        .and_then(|n| n.checked_mul(4))
        .filter(|&n| n <= MAX_PREVIEW_BYTES)
        .ok_or_else(|| Error::new(E_OUTOFMEMORY, "图片输出超过 64 MiB 内存上限。"))
}
fn crop_to_pixels(crop: CropRect, width: u32, height: u32) -> Result<WICRect> {
    check_source_size(width, height)?;
    let crop = crop.clamped().ok_or(E_INVALIDARG)?;
    let x = (f64::from(crop.x) * f64::from(width)).round() as u32;
    let y = (f64::from(crop.y) * f64::from(height)).round() as u32;
    let x = x.min(width - 1);
    let y = y.min(height - 1);
    let right = (f64::from(crop.x + crop.width) * f64::from(width)).round() as u32;
    let bottom = (f64::from(crop.y + crop.height) * f64::from(height)).round() as u32;
    Ok(WICRect {
        X: x as i32,
        Y: y as i32,
        Width: (right.clamp(x + 1, width) - x) as i32,
        Height: (bottom.clamp(y + 1, height) - y) as i32,
    })
}
pub fn fit_inside(bounds: (i32, i32), aspect: (i32, i32)) -> WICRect {
    let (w, h) = (i64::from(bounds.0.max(1)), i64::from(bounds.1.max(1)));
    let (aw, ah) = (i64::from(aspect.0.max(1)), i64::from(aspect.1.max(1)));
    let (width, height) = if w * ah > h * aw {
        (((h * aw + ah / 2) / ah).max(1), h)
    } else {
        (w, ((w * ah + aw / 2) / aw).max(1))
    };
    WICRect {
        X: ((w - width) / 2) as i32,
        Y: ((h - height) / 2) as i32,
        Width: width as i32,
        Height: height as i32,
    }
}
pub fn fill(dc: HDC, rect: RECT, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        if !brush.is_invalid() {
            FillRect(dc, &rect, brush);
            let _ = DeleteObject(brush.into());
        }
    }
}
fn exif_orientation(frame: &IWICBitmapFrameDecode) -> Result<u32> {
    unsafe {
        let reader = match frame.GetMetadataQueryReader() {
            Err(e) if e.code() == WINCODEC_ERR_UNSUPPORTEDOPERATION => return Ok(1),
            other => other?,
        };
        let mut value = PROPVARIANT::default();
        let orientation = reader
            .GetMetadataByName(w!("/app1/ifd/{ushort=274}"), &mut value)
            .and_then(|()| PropVariantToUInt32(&value));
        PropVariantClear(&mut value)?;
        match orientation {
            Err(e) if e.code() == WINCODEC_ERR_PROPERTYNOTFOUND => Ok(1),
            other => other,
        }
    }
}
fn orientation_transform(value: u32) -> Result<WICBitmapTransformOptions> {
    Ok(match value {
        1 => WICBitmapTransformRotate0,
        2 => WICBitmapTransformFlipHorizontal,
        3 => WICBitmapTransformRotate180,
        4 => WICBitmapTransformFlipVertical,
        5 => WICBitmapTransformOptions(
            WICBitmapTransformRotate90.0 | WICBitmapTransformFlipHorizontal.0,
        ),
        6 => WICBitmapTransformRotate90,
        7 => WICBitmapTransformOptions(
            WICBitmapTransformRotate270.0 | WICBitmapTransformFlipHorizontal.0,
        ),
        8 => WICBitmapTransformRotate270,
        _ => return Err(Error::new(E_INVALIDARG, "图片 EXIF 方向信息无效。")),
    })
}
fn composite_background(pixels: &mut [u8], background: COLORREF) {
    let [r, g, b, _] = background.0.to_le_bytes();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let transparency = u16::from(255 - pixel[3]);
        for (channel, backdrop) in pixel.iter_mut().zip([b, g, r]) {
            *channel =
                channel.saturating_add(((u16::from(backdrop) * transparency + 127) / 255) as u8);
        }
        pixel[3] = 255;
    }
}
