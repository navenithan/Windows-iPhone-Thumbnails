//! In-memory `IWICBitmapSource` backed by a 32-bit [`mf_decoder::BgraImage`]
//! plus shared bounds-checked `CopyPixels` sub-rectangle blitting.
//!
//! Windows Imaging Component (WIC) models every readable image — whether a full frame
//! or a pre-decoded thumbnail — as an `IWICBitmapSource`. Callers such as Windows Photos,
//! WIC PNG encoders, and Direct2D pull pixels by calling `CopyPixels` either once for
//! the entire frame or repeatedly in horizontal strips (e.g., 64 rows at a time).

use mf_decoder::BgraImage;
use windows::Win32::Foundation::{
    E_INVALIDARG, E_POINTER, WINCODEC_ERR_INSUFFICIENTBUFFER, WINCODEC_ERR_PALETTEUNAVAILABLE,
};
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppBGRA, IWICBitmapSource, IWICBitmapSource_Impl, IWICPalette, WICRect,
};
use windows::core::{Error as WinError, GUID, Ref, Result as WinResult, implement};

use crate::{dec_object_count, inc_object_count};

/// Standard Windows display baseline resolution (96.0 dots per inch).
///
/// Returned by `IWICBitmapSource::GetResolution` for both horizontal and vertical DPI.
pub const DEFAULT_DPI: f64 = 96.0;

/// Copies a full frame or sub-rectangle from `image` into a WIC caller's destination buffer.
///
/// Shared by [`BgraBitmapSource`] (thumbnails) and `HeicWicFrame` (full-resolution frames)
/// to implement `IWICBitmapSource::CopyPixels`. Performs strict overflow-checked validation
/// of `prc`, `cb_stride`, and `cb_buffer_size` before writing a single byte.
///
/// Per Microsoft's WIC specification, the required buffer size is
/// `(rect_h - 1) * cb_stride + rect_w * 4`: intermediate rows advance by `cb_stride`
/// (which may include alignment padding), while the final row only needs `rect_w * 4`
/// tightly packed BGRA bytes.
///
/// # Arguments
/// - `image`: Source top-down 32bpp BGRA image (`4` bytes per pixel).
/// - `prc`: Optional pointer to a [`WICRect`] specifying the sub-rectangle `(X, Y, Width, Height)`
///   in pixels. When null, the entire image `(0, 0, width, height)` is copied.
/// - `cb_stride`: Distance in bytes between the start of consecutive rows in `pb_buffer`.
///   Must be at least `rect_width * 4`.
/// - `cb_buffer_size`: Total writable capacity of `pb_buffer` in bytes.
/// - `pb_buffer`: Raw pointer to the caller-allocated destination buffer.
///
/// # Returns
/// `Ok(())` (`S_OK`) once all requested rows have been copied into `pb_buffer`.
///
/// # Errors
/// - `E_POINTER`: `pb_buffer` is null.
/// - `E_INVALIDARG`: `prc` has negative coordinates, non-positive dimensions, overflows `u32`,
///   or extends outside `image`'s bounds.
/// - `WINCODEC_ERR_INSUFFICIENTBUFFER`: `cb_stride` is narrower than one copied row, or
///   `cb_buffer_size` is smaller than the required byte span.
///
/// # Safety
/// - When non-null, `pb_buffer` must point to at least `cb_buffer_size` contiguous, writable
///   bytes that do not alias `image.pixels()`.
/// - When non-null, `prc` must point to a valid, properly aligned, readable [`WICRect`].
pub unsafe fn copy_bgra_pixels(
    image: &BgraImage,
    prc: *const WICRect,
    cb_stride: u32,
    cb_buffer_size: u32,
    pb_buffer: *mut u8,
) -> WinResult<()> {
    if pb_buffer.is_null() {
        return Err(WinError::from(E_POINTER));
    }

    let img_w = image.width();
    let img_h = image.height();

    let (rect_x, rect_y, rect_w, rect_h) = if prc.is_null() {
        (0u32, 0u32, img_w, img_h)
    } else {
        // SAFETY: `prc` was checked non-null above and follows the WIC `CopyPixels` contract.
        let r = unsafe { *prc };
        if r.X < 0 || r.Y < 0 || r.Width <= 0 || r.Height <= 0 {
            return Err(WinError::from(E_INVALIDARG));
        }
        let x = u32::try_from(r.X).map_err(|_| WinError::from(E_INVALIDARG))?;
        let y = u32::try_from(r.Y).map_err(|_| WinError::from(E_INVALIDARG))?;
        let w = u32::try_from(r.Width).map_err(|_| WinError::from(E_INVALIDARG))?;
        let h = u32::try_from(r.Height).map_err(|_| WinError::from(E_INVALIDARG))?;

        let x_end = x.checked_add(w).ok_or_else(|| WinError::from(E_INVALIDARG))?;
        let y_end = y.checked_add(h).ok_or_else(|| WinError::from(E_INVALIDARG))?;
        if x_end > img_w || y_end > img_h {
            return Err(WinError::from(E_INVALIDARG));
        }
        (x, y, w, h)
    };

    let row_bytes_u32 = rect_w
        .checked_mul(4)
        .ok_or_else(|| WinError::from(E_INVALIDARG))?;
    if cb_stride < row_bytes_u32 {
        return Err(WinError::from(WINCODEC_ERR_INSUFFICIENTBUFFER));
    }

    let required_bytes_u64 = u64::from(rect_h.saturating_sub(1))
        .checked_mul(u64::from(cb_stride))
        .and_then(|n| n.checked_add(u64::from(row_bytes_u32)))
        .ok_or_else(|| WinError::from(WINCODEC_ERR_INSUFFICIENTBUFFER))?;
    if u64::from(cb_buffer_size) < required_bytes_u64 {
        return Err(WinError::from(WINCODEC_ERR_INSUFFICIENTBUFFER));
    }

    let dst_len = usize::try_from(cb_buffer_size)
        .map_err(|_| WinError::from(WINCODEC_ERR_INSUFFICIENTBUFFER))?;
    let dst_stride =
        usize::try_from(cb_stride).map_err(|_| WinError::from(WINCODEC_ERR_INSUFFICIENTBUFFER))?;
    let src_stride = usize::try_from(image.stride()).map_err(|_| WinError::from(E_INVALIDARG))?;
    let row_bytes = usize::try_from(row_bytes_u32).map_err(|_| WinError::from(E_INVALIDARG))?;
    let x_offset_bytes = usize::try_from(rect_x)
        .ok()
        .and_then(|x| x.checked_mul(4))
        .ok_or_else(|| WinError::from(E_INVALIDARG))?;
    let y_start = usize::try_from(rect_y).map_err(|_| WinError::from(E_INVALIDARG))?;
    let rows = usize::try_from(rect_h).map_err(|_| WinError::from(E_INVALIDARG))?;

    // SAFETY: Caller guarantees `pb_buffer` is writable for `cb_buffer_size` bytes.
    let dst_all = unsafe { std::slice::from_raw_parts_mut(pb_buffer, dst_len) };
    let src_all = image.pixels();

    for row in 0..rows {
        let src_start = y_start
            .saturating_add(row)
            .saturating_mul(src_stride)
            .saturating_add(x_offset_bytes);
        let src_end = src_start.saturating_add(row_bytes);

        let dst_start = row.saturating_mul(dst_stride);
        let dst_end = dst_start.saturating_add(row_bytes);

        let src_slice = src_all
            .get(src_start..src_end)
            .ok_or_else(|| WinError::from(E_INVALIDARG))?;
        let dst_slice = dst_all
            .get_mut(dst_start..dst_end)
            .ok_or_else(|| WinError::from(WINCODEC_ERR_INSUFFICIENTBUFFER))?;

        dst_slice.copy_from_slice(src_slice);
    }

    Ok(())
}

/// Ready-decoded 32-bit BGRA `IWICBitmapSource` COM object.
///
/// Returned by `HeicWicDecoder::GetThumbnail` and `HeicWicFrame::GetThumbnail` after
/// decoding the embedded HEIC `thmb` item into an immutable [`BgraImage`].
/// Because the underlying pixel buffer is immutable, `BgraBitmapSource` requires no
/// internal locks and can serve concurrent `CopyPixels` calls safely.
#[implement(IWICBitmapSource)]
pub struct BgraBitmapSource {
    /// Immutable decoded 32bpp BGRA pixel buffer owned by this COM object.
    image: BgraImage,
}

impl BgraBitmapSource {
    /// Wraps a decoded [`BgraImage`] as a COM `IWICBitmapSource` and increments the DLL object count.
    ///
    /// # Arguments
    /// - `image`: Decoded top-down 32bpp BGRA image whose ownership moves into this COM object.
    ///
    /// # Returns
    /// A new [`BgraBitmapSource`] ready to be converted `.into()` an `IWICBitmapSource`.
    #[must_use]
    pub fn new(image: BgraImage) -> Self {
        inc_object_count();
        Self { image }
    }
}

impl Drop for BgraBitmapSource {
    /// Decrements the DLL's active COM object count when COM's final `Release()` drops this bitmap.
    fn drop(&mut self) {
        dec_object_count();
    }
}

// `windows-rs` defines `IWICBitmapSource_Impl` methods as safe `fn` taking raw out-pointers.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
impl IWICBitmapSource_Impl for BgraBitmapSource_Impl {
    /// Reports the pixel dimensions of this bitmap to WIC callers.
    ///
    /// # Arguments
    /// - `puiwidth`: Out-pointer receiving the image width in pixels.
    /// - `puiheight`: Out-pointer receiving the image height in pixels.
    ///
    /// # Returns
    /// `Ok(())` (`S_OK`) on success.
    ///
    /// # Errors
    /// - `E_POINTER`: Either `puiwidth` or `puiheight` is null.
    fn GetSize(&self, puiwidth: *mut u32, puiheight: *mut u32) -> WinResult<()> {
        if puiwidth.is_null() || puiheight.is_null() {
            return Err(WinError::from(E_POINTER));
        }
        // SAFETY: Both out-pointers were null-checked above.
        unsafe {
            *puiwidth = self.image.width();
            *puiheight = self.image.height();
        }
        Ok(())
    }

    /// Reports the native pixel format of this bitmap (`GUID_WICPixelFormat32bppBGRA`).
    ///
    /// WIC queries this before allocating a buffer or inserting a format converter.
    ///
    /// # Returns
    /// `Ok(GUID_WICPixelFormat32bppBGRA)` (32 bits per pixel, Blue-Green-Red-Alpha byte order).
    fn GetPixelFormat(&self) -> WinResult<GUID> {
        Ok(GUID_WICPixelFormat32bppBGRA)
    }

    /// Reports the physical pixel density of this bitmap in dots per inch (96.0 x 96.0 DPI).
    ///
    /// # Arguments
    /// - `pdpix`: Out-pointer receiving horizontal DPI.
    /// - `pdpiy`: Out-pointer receiving vertical DPI.
    ///
    /// # Returns
    /// `Ok(())` (`S_OK`) on success.
    ///
    /// # Errors
    /// - `E_POINTER`: Either `pdpix` or `pdpiy` is null.
    fn GetResolution(&self, pdpix: *mut f64, pdpiy: *mut f64) -> WinResult<()> {
        if pdpix.is_null() || pdpiy.is_null() {
            return Err(WinError::from(E_POINTER));
        }
        // SAFETY: Both out-pointers were null-checked above.
        unsafe {
            *pdpix = DEFAULT_DPI;
            *pdpiy = DEFAULT_DPI;
        }
        Ok(())
    }

    /// Rejects palette queries because 32bpp BGRA is a true-color (non-indexed) format.
    ///
    /// # Arguments
    /// - `_pipalette`: Unused destination `IWICPalette`.
    ///
    /// # Errors
    /// Always returns `WINCODEC_ERR_PALETTEUNAVAILABLE` per WIC conventions for non-palettized formats.
    fn CopyPalette(&self, _pipalette: Ref<'_, IWICPalette>) -> WinResult<()> {
        Err(WinError::from(WINCODEC_ERR_PALETTEUNAVAILABLE))
    }

    /// Copies the requested pixel rectangle into the caller's destination buffer.
    ///
    /// Delegates directly to [`copy_bgra_pixels`] for full bounds and stride validation.
    ///
    /// # Arguments
    /// - `prc`: Optional [`WICRect`] sub-rectangle (null copies the full bitmap).
    /// - `cbstride`: Caller's destination row stride in bytes.
    /// - `cbbuffersize`: Total capacity of `pbbuffer` in bytes.
    /// - `pbbuffer`: Caller-allocated writable destination buffer.
    ///
    /// # Returns
    /// `Ok(())` (`S_OK`) once the requested pixels are written.
    ///
    /// # Errors
    /// Propagates `E_POINTER`, `E_INVALIDARG`, or `WINCODEC_ERR_INSUFFICIENTBUFFER`
    /// from [`copy_bgra_pixels`].
    fn CopyPixels(
        &self,
        prc: *const WICRect,
        cbstride: u32,
        cbbuffersize: u32,
        pbbuffer: *mut u8,
    ) -> WinResult<()> {
        // SAFETY: Forwards the caller's WIC `CopyPixels` pointers to bounds-checked `copy_bgra_pixels`.
        unsafe { copy_bgra_pixels(&self.image, prc, cbstride, cbbuffersize, pbbuffer) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_pixels_handles_subrect_and_rejects_short_buffer() {
        // 4x2 BGRA image where pixel (x, y) has B = y*4 + x + 1
        let mut pixels = Vec::with_capacity(4 * 2 * 4);
        for i in 1u8..=8 {
            pixels.extend_from_slice(&[i, 0, 0, 255]);
        }
        let img = BgraImage::try_new(4, 2, pixels).unwrap();

        // Request 2x2 subrect starting at (1, 0) with padded stride = 12 bytes
        let rect = WICRect {
            X: 1,
            Y: 0,
            Width: 2,
            Height: 2,
        };
        let mut dst = vec![0u8; 12 + 8];
        // SAFETY: `rect` and `dst` are valid local stack/heap buffers.
        unsafe {
            copy_bgra_pixels(&img, &rect, 12, dst.len() as u32, dst.as_mut_ptr()).unwrap();
        }
        assert_eq!(&dst[0..8], &[2, 0, 0, 255, 3, 0, 0, 255]);
        assert_eq!(&dst[12..20], &[6, 0, 0, 255, 7, 0, 0, 255]);

        // Too-small buffer must return WINCODEC_ERR_INSUFFICIENTBUFFER
        let mut small = vec![0u8; 4];
        let err = unsafe {
            copy_bgra_pixels(&img, &rect, 12, small.len() as u32, small.as_mut_ptr())
        }
        .unwrap_err();
        assert_eq!(err.code(), WINCODEC_ERR_INSUFFICIENTBUFFER);
    }
}
