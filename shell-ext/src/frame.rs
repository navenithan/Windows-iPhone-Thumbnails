//! `IWICBitmapFrameDecode` + `IWICBitmapSource` implementation ([`HeicWicFrame`]).
//!
//! # Lazy One-Shot Decoding (`OnceLock`)
//! Windows Photos, WIC PNG encoders, and Direct2D commonly read a large photo by
//! calling `CopyPixels` dozens of times in 64-pixel horizontal strips rather than
//! all at once. Because an iPhone `.heic` image is stored as a grid of 35-48
//! independent HEVC tiles plus rotation (`irot`), re-decoding on every strip would
//! be catastrophically slow.
//!
//! [`HeicWicFrame`] stores its decoded full-resolution [`mf_decoder::BgraImage`] inside a
//! [`std::sync::OnceLock`] (Rust's lock-free-after-init one-time cell, similar to thread-safe
//! lazy memoization in Java): metadata queries (`GetSize`, `GetPixelFormat`,
//! `GetResolution`) return instantly without decoding, and the first `CopyPixels`
//! decodes and caches the full stitched canvas once for all subsequent strip reads.

use std::io::BufReader;
use std::sync::{Arc, Mutex, OnceLock};

use heif_parser::ParsedHeic;
use mf_decoder::BgraImage;
use windows::Win32::Foundation::{
    E_POINTER, E_UNEXPECTED, WINCODEC_ERR_BADIMAGE, WINCODEC_ERR_CODECNOTHUMBNAIL,
    WINCODEC_ERR_PALETTEUNAVAILABLE, WINCODEC_ERR_UNSUPPORTEDOPERATION,
};
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppBGRA, IWICBitmapFrameDecode, IWICBitmapFrameDecode_Impl,
    IWICBitmapSource, IWICBitmapSource_Impl, IWICColorContext, IWICMetadataQueryReader,
    IWICPalette, WICRect,
};
use windows::core::{Error as WinError, GUID, HRESULT, Ref, Result as WinResult, implement};

use crate::bitmap::{BgraBitmapSource, DEFAULT_DPI, copy_bgra_pixels};
use crate::stream::ComStream;
use crate::{dec_object_count, decode_error_to_hresult, inc_object_count};

/// Single-frame WIC decoder COM object (`IWICBitmapFrameDecode`) for `.HEIC` images.
///
/// Returned by `HeicWicDecoder::GetFrame(0)`. In COM, `IWICBitmapFrameDecode` inherits
/// from `IWICBitmapSource`, so `windows-rs` requires implementing both
/// `IWICBitmapSource_Impl` and `IWICBitmapFrameDecode_Impl` for `HeicWicFrame_Impl`.
#[implement(IWICBitmapFrameDecode)]
pub struct HeicWicFrame {
    /// Shared parsed ISO-BMFF container metadata (cheaply cloned via `Arc`).
    parsed: Arc<ParsedHeic>,
    /// Shared mutex-serialized COM `IStream` for on-demand tile or thumbnail reads.
    stream: Arc<Mutex<ComStream>>,
    /// Post-rotation (`irot`) display width in pixels reported by `GetSize`.
    display_width: u32,
    /// Post-rotation (`irot`) display height in pixels reported by `GetSize`.
    display_height: u32,
    /// Caches the decoded full-resolution BGRA canvas (or failure `HRESULT` code) on first `CopyPixels`.
    decoded: OnceLock<Result<BgraImage, i32>>,
}

impl HeicWicFrame {
    /// Creates a new [`HeicWicFrame`] sharing parsed metadata and the serialized `IStream`.
    ///
    /// Validates that the HEIC's display dimensions are present and non-zero before
    /// incrementing the DLL's COM object counter.
    ///
    /// # Arguments
    /// - `parsed`: Shared reference-counted [`ParsedHeic`] metadata from `HeicWicDecoder::Initialize`.
    /// - `stream`: Shared mutex-protected [`ComStream`] backing the underlying `.heic` file.
    ///
    /// # Returns
    /// `Ok(HeicWicFrame)` ready to be converted `.into()` an `IWICBitmapFrameDecode`.
    ///
    /// # Errors
    /// - `WINCODEC_ERR_BADIMAGE`: The parsed HEIC lacks valid non-zero display dimensions.
    pub fn try_new(parsed: Arc<ParsedHeic>, stream: Arc<Mutex<ComStream>>) -> WinResult<Self> {
        let dims = parsed
            .display_dimensions()
            .ok_or_else(|| WinError::from(WINCODEC_ERR_BADIMAGE))?;
        if dims.width == 0 || dims.height == 0 {
            return Err(WinError::from(WINCODEC_ERR_BADIMAGE));
        }
        inc_object_count();
        Ok(Self {
            parsed,
            stream,
            display_width: dims.width,
            display_height: dims.height,
            decoded: OnceLock::new(),
        })
    }

    /// Returns a reference to the cached full-resolution [`BgraImage`], decoding all tiles at most once.
    ///
    /// On the first call, acquires `self.stream`, decodes and stitches the full HEIC tile grid
    /// via `mf_decoder::decode_heic_full_from_parsed`, and stores either the resulting `BgraImage`
    /// or its translated `HRESULT` inside `self.decoded`. Subsequent calls return immediately
    /// without touching the stream or Media Foundation.
    ///
    /// # Returns
    /// `Ok(&BgraImage)` borrowed for the lifetime of `&self`.
    ///
    /// # Errors
    /// - `E_UNEXPECTED`: The shared stream mutex is poisoned.
    /// - Translated `HRESULT` via [`decode_error_to_hresult`] (e.g., `E_OUTOFMEMORY` if dimensions
    ///   exceed `MAX_IMAGE_EDGE`, or Media Foundation error codes).
    fn get_or_decode_full(&self) -> WinResult<&BgraImage> {
        let cached = self.decoded.get_or_init(|| {
            let mut com_stream = self.stream.lock().map_err(|_| E_UNEXPECTED.0)?;
            let mut reader = BufReader::with_capacity(64 * 1024, com_stream.as_reader());
            mf_decoder::decode_heic_full_from_parsed(&mut reader, &self.parsed)
                .map_err(|err| decode_error_to_hresult(&err))
        });

        match cached {
            Ok(img) => Ok(img),
            Err(hr) => Err(WinError::from(HRESULT(*hr))),
        }
    }
}

impl Drop for HeicWicFrame {
    /// Decrements the DLL's active COM object count when COM's final `Release()` drops this frame.
    fn drop(&mut self) {
        dec_object_count();
    }
}

// `windows-rs` defines `IWICBitmapSource_Impl` methods as safe `fn` taking raw out-pointers.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
impl IWICBitmapSource_Impl for HeicWicFrame_Impl {
    /// Reports the upright (post-`irot`) display dimensions of the primary HEIC frame.
    ///
    /// Answered directly from cached metadata without triggering HEVC decoding.
    ///
    /// # Arguments
    /// - `puiwidth`: Out-pointer receiving display width in pixels.
    /// - `puiheight`: Out-pointer receiving display height in pixels.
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
            *puiwidth = self.display_width;
            *puiheight = self.display_height;
        }
        Ok(())
    }

    /// Reports this frame's native pixel format (`GUID_WICPixelFormat32bppBGRA`).
    ///
    /// # Returns
    /// `Ok(GUID_WICPixelFormat32bppBGRA)`.
    fn GetPixelFormat(&self) -> WinResult<GUID> {
        Ok(GUID_WICPixelFormat32bppBGRA)
    }

    /// Reports this frame's resolution in dots per inch (`96.0 x 96.0` DPI).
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

    /// Rejects palette queries because 32bpp BGRA is a true-color format.
    ///
    /// # Errors
    /// Always returns `WINCODEC_ERR_PALETTEUNAVAILABLE`.
    fn CopyPalette(&self, _pipalette: Ref<'_, IWICPalette>) -> WinResult<()> {
        Err(WinError::from(WINCODEC_ERR_PALETTEUNAVAILABLE))
    }

    /// Copies the requested full frame or sub-rectangle into the caller's destination buffer.
    ///
    /// Triggers the one-time full HEIC tile-grid decode on the first call via
    /// `HeicWicFrame::get_or_decode_full`, then delegates bounds-checked blitting to
    /// [`copy_bgra_pixels`].
    ///
    /// # Arguments
    /// - `prc`: Optional [`WICRect`] sub-rectangle in display coordinates (null copies full frame).
    /// - `cbstride`: Caller's destination row stride in bytes.
    /// - `cbbuffersize`: Total writable capacity of `pbbuffer` in bytes.
    /// - `pbbuffer`: Caller-allocated destination pixel buffer.
    ///
    /// # Returns
    /// `Ok(())` (`S_OK`) once pixels are copied.
    ///
    /// # Errors
    /// - Decode errors cached from `get_or_decode_full` (e.g., `E_OUTOFMEMORY`, `WINCODEC_ERR_BADIMAGE`).
    /// - Buffer validation errors from [`copy_bgra_pixels`] (`E_POINTER`, `E_INVALIDARG`,
    ///   `WINCODEC_ERR_INSUFFICIENTBUFFER`).
    fn CopyPixels(
        &self,
        prc: *const WICRect,
        cbstride: u32,
        cbbuffersize: u32,
        pbbuffer: *mut u8,
    ) -> WinResult<()> {
        let image = self.get_or_decode_full()?;
        // SAFETY: Forwards caller's WIC `CopyPixels` pointers to bounds-checked `copy_bgra_pixels`.
        unsafe { copy_bgra_pixels(image, prc, cbstride, cbbuffersize, pbbuffer) }
    }
}

impl IWICBitmapFrameDecode_Impl for HeicWicFrame_Impl {
    /// Reports that per-frame WIC metadata query reading (EXIF/XMP) is not implemented.
    ///
    /// # Errors
    /// Always returns `WINCODEC_ERR_UNSUPPORTEDOPERATION`.
    fn GetMetadataQueryReader(&self) -> WinResult<IWICMetadataQueryReader> {
        Err(WinError::from(WINCODEC_ERR_UNSUPPORTEDOPERATION))
    }

    /// Reports that per-frame ICC color profile contexts are not exported.
    ///
    /// # Errors
    /// Always returns `WINCODEC_ERR_UNSUPPORTEDOPERATION`.
    fn GetColorContexts(
        &self,
        _ccount: u32,
        _ppicolorcontexts: *mut Option<IWICColorContext>,
        _pcactualcount: *mut u32,
    ) -> WinResult<()> {
        Err(WinError::from(WINCODEC_ERR_UNSUPPORTEDOPERATION))
    }

    /// Decodes the embedded HEIC `thmb` item into a fast 32bpp BGRA `IWICBitmapSource`.
    ///
    /// Allows WIC callers that already hold `IWICBitmapFrameDecode` (such as Shell fallback
    /// or Windows Photos filmstrip views) to obtain the lightweight embedded thumbnail
    /// without triggering the full tile-grid decode.
    ///
    /// # Returns
    /// `Ok(IWICBitmapSource)` backed by [`BgraBitmapSource`].
    ///
    /// # Errors
    /// - `WINCODEC_ERR_CODECNOTHUMBNAIL`: The HEIC file has no embedded `thmb` item.
    /// - `E_UNEXPECTED`: The shared stream mutex is poisoned.
    /// - Translated `HRESULT` via [`decode_error_to_hresult`] if decoding fails.
    fn GetThumbnail(&self) -> WinResult<IWICBitmapSource> {
        if self.parsed.items.thumbnail_item_id.is_none() {
            return Err(WinError::from(WINCODEC_ERR_CODECNOTHUMBNAIL));
        }
        let mut com_stream = self
            .stream
            .lock()
            .map_err(|_| WinError::from(E_UNEXPECTED))?;
        let mut reader = BufReader::with_capacity(32 * 1024, com_stream.as_reader());
        let bgra = mf_decoder::decode_heic_thumbnail_from_parsed(&mut reader, &self.parsed)
            .map_err(|err| WinError::from(HRESULT(decode_error_to_hresult(&err))))?;
        Ok(BgraBitmapSource::new(bgra).into())
    }
}
