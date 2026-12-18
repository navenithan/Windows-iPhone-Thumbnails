//! Top-down 32-bit BGRA GDI `HBITMAP` builder (`CreateDIBSection`).
//!
//! Windows File Explorer's `IThumbnailProvider::GetThumbnail` contract requires
//! providers to hand back a Win32 GDI bitmap handle (`HBITMAP`) backed by a
//! 32-bit Device-Independent Bitmap (DIB). This module is shared by both
//! `HeicThumbnailProvider` and `MovThumbnailProvider`.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

use mf_decoder::BgraImage;
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, DeleteObject, HBITMAP,
};
use windows::core::{Error as WinError, Result as WinResult};

/// Allocates a top-down 32-bit BGRA GDI DIB section (`HBITMAP`) populated with `image`'s pixels.
///
/// # Why `biHeight` Is Negative
/// Classic Windows GDI bitmaps are stored bottom-up (row 0 at the bottom of the image)
/// when `biHeight > 0`. Passing `-height` requests a *top-down* DIB whose memory layout
/// matches [`BgraImage`] row-for-row, allowing a single flat `memcpy` with no vertical flip.
///
/// # Ownership
/// On `Ok(hbmp)`, ownership of the OS GDI handle transfers to the caller (Windows Explorer
/// or the test harness), which is responsible for releasing it via Win32 `DeleteObject`.
/// Unlike Rust structs, `HBITMAP` is a raw copyable handle with no `Drop` destructor.
///
/// # Arguments
/// - `image`: Source decoded/scaled 32bpp BGRA image (`4 * width * height` bytes).
///
/// # Returns
/// `Ok(HBITMAP)` containing a copy of `image`'s pixels in 32-bit `BI_RGB` (BGRA) layout.
///
/// # Errors
/// - `E_INVALIDARG`: `image` width or height is `0`, exceeds `i32::MAX`, or cannot be negated.
/// - `E_FAIL`: `CreateDIBSection` returned a null pixel buffer pointer (the GDI handle is
///   cleaned up via `DeleteObject` before returning).
/// - Any Win32 error returned by `CreateDIBSection` (e.g., out of GDI resources / memory).
pub fn create_top_down_dib(image: &BgraImage) -> WinResult<HBITMAP> {
    let width_i32 = i32::try_from(image.width()).map_err(|_| WinError::from(E_INVALIDARG))?;
    let height_i32 = i32::try_from(image.height()).map_err(|_| WinError::from(E_INVALIDARG))?;
    if width_i32 <= 0 || height_i32 <= 0 {
        return Err(WinError::from(E_INVALIDARG));
    }

    let neg_height = height_i32
        .checked_neg()
        .ok_or_else(|| WinError::from(E_INVALIDARG))?;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(40),
            biWidth: width_i32,
            // Negative `biHeight` creates a top-down DIB matching `BgraImage`'s top-down layout.
            biHeight: neg_height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut c_void = ptr::null_mut();
    // SAFETY: `bmi` is a valid initialized `BITMAPINFO`; `bits_ptr` receives the pixel buffer pointer.
    let hbmp = unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)? };

    if bits_ptr.is_null() {
        // SAFETY: Free the GDI bitmap handle if `CreateDIBSection` somehow returned null bits.
        unsafe {
            let _ = DeleteObject(hbmp.into());
        }
        return Err(WinError::from(E_FAIL));
    }

    let pixels = image.pixels();
    // SAFETY: `CreateDIBSection` allocated `width * height * 4 == pixels.len()` writable bytes
    // at `bits_ptr`, non-overlapping with `pixels`.
    unsafe {
        ptr::copy_nonoverlapping(pixels.as_ptr(), bits_ptr.cast::<u8>(), pixels.len());
    }

    Ok(hbmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_and_deletes_top_down_32bpp_dib() {
        let img = BgraImage::try_new(4, 3, vec![0x7Fu8; 4 * 3 * 4]).unwrap();
        let hbmp = create_top_down_dib(&img).unwrap();
        assert!(!hbmp.is_invalid());
        // SAFETY: Clean up the test GDI bitmap handle.
        let deleted = unsafe { DeleteObject(hbmp.into()) };
        assert!(deleted.as_bool());
    }
}
