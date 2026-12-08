use std::{os::windows::ffi::OsStrExt, path::Path, ptr};

use windows::Win32::{
    Foundation::{
        COLORREF, E_INVALIDARG, E_OUTOFMEMORY, ERROR_NOT_SUPPORTED, GENERIC_READ, RECT,
        WINCODEC_ERR_PROPERTYNOTFOUND, WINCODEC_ERR_UNSUPPORTEDOPERATION,
    },
    Graphics::{
        Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateSolidBrush, DIB_RGB_COLORS, DeleteObject,
            FillRect, HDC, SetDIBitsToDevice,
        },
        Imaging::{
            CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat32bppBGR,
            GUID_WICPixelFormat32bppPBGRA, IWICBitmapFrameDecode, IWICBitmapSource,
            IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
            WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand, WICRect,
        },
    },
    System::Com::{
        CLSCTX_INPROC_SERVER, CoCreateInstance,
        StructuredStorage::{PROPVARIANT, PropVariantClear, PropVariantToUInt32},
    },
    UI::Shell::{DESKTOP_WALLPAPER_POSITION, DWPOS_FILL, DWPOS_FIT, DWPOS_STRETCH},
};
use windows::core::{Error, Interface, PCWSTR, Result, w};

const MAX_PREVIEW_BYTES: u32 = 64 * 1024 * 1024;

pub struct Picture {
    pixels: Vec<u8>,
    info: BITMAPINFO,
    screen: RECT,
    destination: WICRect,
    background: COLORREF,
}

impl Picture {
    pub fn load(
        path: &Path,
        size: (u32, u32),
        position: DESKTOP_WALLPAPER_POSITION,
        background: COLORREF,
    ) -> Result<Self> {
        if !matches!(position, DWPOS_FILL | DWPOS_FIT | DWPOS_STRETCH) {
            return Err(unsupported("Unsupported wallpaper position for preview"));
        }
        let screen_width = positive_dimension(size.0)?;
        let screen_height = positive_dimension(size.1)?;
        let screen = RECT {
            right: screen_width,
            bottom: screen_height,
            ..Default::default()
        };
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        unsafe {
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let decoder = factory.CreateDecoderFromFilename(
                PCWSTR(path.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?;
            let frame = decoder.GetFrame(0)?;
            let jpeg = decoder.GetContainerFormat()? == GUID_ContainerFormatJpeg;
            if jpeg {
                require_normal_orientation(&frame)?;
            }
            let mut width = 0;
            let mut height = 0;
            frame.GetSize(&mut width, &mut height)?;
            let mut source_rect = WICRect {
                Width: positive_dimension(width)?,
                Height: positive_dimension(height)?,
                ..Default::default()
            };
            let mut destination = WICRect {
                Width: screen_width,
                Height: screen_height,
                ..Default::default()
            };
            if position == DWPOS_FILL {
                fit_rect(&mut source_rect, screen_width, screen_height);
            } else if position == DWPOS_FIT {
                fit_rect(&mut destination, source_rect.Width, source_rect.Height);
            }

            let stride = (destination.Width as u32)
                .checked_mul(4)
                .ok_or(E_OUTOFMEMORY)?;
            let bytes = stride
                .checked_mul(destination.Height as u32)
                .filter(|&n| n <= MAX_PREVIEW_BYTES)
                .ok_or(E_OUTOFMEMORY)?;
            let mut source: IWICBitmapSource = frame.cast()?;
            if source_rect.Width as u32 != width || source_rect.Height as u32 != height {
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
                    WICBitmapInterpolationModeFant,
                )?;
                source = scaler.cast()?;
            }

            let format = if jpeg {
                GUID_WICPixelFormat32bppBGR
            } else {
                GUID_WICPixelFormat32bppPBGRA
            };
            let converter = factory.CreateFormatConverter()?;
            converter.Initialize(
                &source,
                &format,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            let mut pixels = Vec::new();
            pixels
                .try_reserve_exact(bytes as usize)
                .map_err(|_| E_OUTOFMEMORY)?;
            pixels.resize(bytes as usize, 0);
            converter.CopyPixels(ptr::null(), stride, &mut pixels)?;
            if !jpeg {
                composite_background(&mut pixels, background);
            }

            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: destination.Width,
                    biHeight: -destination.Height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            Ok(Self {
                pixels,
                info,
                screen,
                destination,
                background,
            })
        }
    }

    pub fn paint(&self, dc: HDC) {
        let rect = self.destination;
        unsafe {
            if rect.Width != self.screen.right || rect.Height != self.screen.bottom {
                let brush = CreateSolidBrush(self.background);
                if !brush.is_invalid() {
                    FillRect(dc, &self.screen, brush);
                    let _ = DeleteObject(brush.into());
                }
            }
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
}

fn positive_dimension(value: u32) -> Result<i32> {
    i32::try_from(value)
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| E_INVALIDARG.into())
}

fn fit_rect(rect: &mut WICRect, aspect_width: i32, aspect_height: i32) {
    let (width, height) = (i64::from(rect.Width), i64::from(rect.Height));
    let (aw, ah) = (i64::from(aspect_width), i64::from(aspect_height));
    if width * ah > height * aw {
        rect.Width = ((height * aw + ah / 2) / ah).max(1) as i32;
    } else {
        rect.Height = ((width * ah + aw / 2) / aw).max(1) as i32;
    }
    rect.X = (width as i32 - rect.Width) / 2;
    rect.Y = (height as i32 - rect.Height) / 2;
}

fn require_normal_orientation(frame: &IWICBitmapFrameDecode) -> Result<()> {
    unsafe {
        let reader = match frame.GetMetadataQueryReader() {
            Err(error) if error.code() == WINCODEC_ERR_UNSUPPORTEDOPERATION => return Ok(()),
            result => result?,
        };
        let mut value = PROPVARIANT::default();
        let query = reader.GetMetadataByName(w!("/app1/ifd/{ushort=274}"), &mut value);
        let orientation = query.and_then(|()| PropVariantToUInt32(&value));
        PropVariantClear(&mut value)?;
        match orientation {
            Ok(1) => Ok(()),
            Err(error) if error.code() == WINCODEC_ERR_PROPERTYNOTFOUND => Ok(()),
            Ok(_) => Err(unsupported("Unsupported EXIF orientation for preview")),
            Err(error) => Err(error),
        }
    }
}

fn composite_background(pixels: &mut [u8], background: COLORREF) {
    let [red, green, blue, _] = background.0.to_le_bytes();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let transparency = u16::from(255 - pixel[3]);
        if transparency != 0 {
            for (channel, backdrop) in pixel.iter_mut().zip([blue, green, red]) {
                *channel = channel
                    .saturating_add(((u16::from(backdrop) * transparency + 127) / 255) as u8);
            }
        }
    }
}

fn unsupported(message: &str) -> Error {
    Error::new(ERROR_NOT_SUPPORTED.to_hresult(), message)
}
