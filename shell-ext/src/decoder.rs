//! `IWICBitmapDecoder` implementation for `.HEIC` / `.HEIF` images ([`HeicWicDecoder`]).
//!
//! # How Windows Imaging Component (WIC) Calls This Decoder
//! When an app such as Windows Photos or `IWICImagingFactory::CreateDecoderFromFilename`
//! opens a `.heic` file, WIC performs the following lifecycle:
//! 1. Matches file header bytes against our registered registry patterns (`ftypheic`, etc.).
//! 2. Instantiates [`HeicWicDecoder`] via `DllGetClassObject` and calls `QueryCapability`
//!    to arbitrate between candidate decoders (leaving the caller's stream cursor unchanged).
//! 3. Calls `Initialize` once with the file's COM `IStream` so we parse the ISO-BMFF metadata.
//! 4. Queries `GetContainerFormat`, `GetDecoderInfo`, `GetFrameCount`, and either:
//!    - `GetThumbnail` for fast embedded `thmb` preview decoding, or
//!    - `GetFrame(0)` to obtain a [`HeicWicFrame`] (`IWICBitmapFrameDecode`) for full-resolution
//!      pixel blitting.

use std::io::{BufReader, Seek, SeekFrom};
use std::sync::{Arc, Mutex};

use heif_parser::ParsedHeic;
use windows::Win32::Foundation::{
    E_INVALIDARG, E_UNEXPECTED, WINCODEC_ERR_CODECNOTHUMBNAIL, WINCODEC_ERR_FRAMEMISSING,
    WINCODEC_ERR_NOTINITIALIZED, WINCODEC_ERR_PALETTEUNAVAILABLE,
    WINCODEC_ERR_UNSUPPORTEDOPERATION, WINCODEC_ERR_WRONGSTATE,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, IWICBitmapDecoder, IWICBitmapDecoder_Impl, IWICBitmapDecoderInfo,
    IWICBitmapFrameDecode, IWICBitmapSource, IWICColorContext, IWICImagingFactory,
    IWICMetadataQueryReader, IWICPalette, WICBitmapDecoderCapabilityCanDecodeAllImages,
    WICBitmapDecoderCapabilityCanDecodeThumbnail, WICBitmapDecoderCapabilitySameEncoder,
    WICDecodeOptions,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IStream};
use windows::core::{Error as WinError, GUID, HRESULT, Interface, Ref, Result as WinResult, implement};

use crate::bitmap::BgraBitmapSource;
use crate::frame::HeicWicFrame;
use crate::stream::{ComStream, IStreamReader, StreamPosGuard};
use crate::{
    CLSID_HEIC_WIC, GUID_CONTAINER_FORMAT_HEIF, dec_object_count, decode_error_to_hresult,
    inc_object_count,
};

/// Shared initialized decoder state handed out to [`HeicWicFrame`] instances.
///
/// Wrapped in `Arc` (atomic reference-counted shared pointer, analogous to a thread-safe
/// Java object reference) so a returned [`HeicWicFrame`] can continue decoding from the
/// same parsed metadata and serialized `IStream` even if the caller releases the parent
/// [`HeicWicDecoder`] first.
pub(crate) struct InitializedHeic {
    /// Immutable ISO-BMFF container metadata (`ftyp`, `meta`, `iloc`, `iprp`, `hvcC`, tile grid).
    pub(crate) parsed: Arc<ParsedHeic>,
    /// Mutex-serialized COM `IStream` backing on-demand thumbnail and tile reads.
    pub(crate) stream: Arc<Mutex<ComStream>>,
}

/// Windows Imaging Component (`IWICBitmapDecoder`) COM class for `.HEIC` / `.HEIF` files.
///
/// Starts in an uninitialized state (`state == None`) until WIC calls `Initialize`.
/// All mutable state lives behind a `Mutex` because COM interface methods take `&self`
/// (shared immutable borrow in Rust), providing thread-safe interior mutability.
#[implement(IWICBitmapDecoder)]
pub struct HeicWicDecoder {
    /// Transitions once from `None` to `Some(InitializedHeic)` during `Initialize`.
    state: Mutex<Option<InitializedHeic>>,
}

impl HeicWicDecoder {
    /// Creates a new uninitialized [`HeicWicDecoder`] and increments the DLL COM object count.
    ///
    /// # Returns
    /// An uninitialized decoder ready to be converted `.into()` an `IWICBitmapDecoder`.
    #[must_use]
    pub fn new() -> Self {
        inc_object_count();
        Self {
            state: Mutex::new(None),
        }
    }

    /// Acquires the internal state mutex, translating a poisoned lock into `E_UNEXPECTED`.
    ///
    /// # Returns
    /// A `MutexGuard` granting exclusive access to the optional [`InitializedHeic`] state.
    ///
    /// # Errors
    /// - `E_UNEXPECTED`: The mutex was poisoned by a panic on another thread.
    fn lock_state(&self) -> WinResult<std::sync::MutexGuard<'_, Option<InitializedHeic>>> {
        self.state
            .lock()
            .map_err(|_| WinError::from(E_UNEXPECTED))
    }
}

impl Default for HeicWicDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HeicWicDecoder {
    /// Decrements the DLL's active COM object count when COM's final `Release()` frees this decoder.
    fn drop(&mut self) {
        dec_object_count();
    }
}

impl IWICBitmapDecoder_Impl for HeicWicDecoder_Impl {
    /// Probes `pistream` to report which WIC decoding capabilities this codec supports for the file.
    ///
    /// Called by WIC's decoder-discovery loop (`CreateDecoderFromFilename` / `CreateDecoderFromStream`)
    /// to rank candidate codecs. Uses [`StreamPosGuard`] so the caller's stream cursor is always
    /// restored before returning, as mandated by the WIC specification.
    ///
    /// Reports `SameEncoder | CanDecodeAllImages` (plus `CanDecodeThumbnail` when an embedded
    /// `thmb` item is present) so WIC arbitration selects our working Media Foundation HEVC
    /// decoder ahead of Windows 11's built-in `CLSID_WICHeifDecoder` stub, which fails without
    /// the paid Microsoft Store HEVC extension.
    ///
    /// # Arguments
    /// - `pistream`: Borrowed COM `IStream` pointing at the candidate image file.
    ///
    /// # Returns
    /// A bitmask of `WICBitmapDecoderCapabilities` flags, or `Ok(0)` if the stream is not a
    /// valid HEVC-coded HEIC image (telling WIC to try the next registered codec).
    ///
    /// # Errors
    /// - `E_INVALIDARG`: `pistream` is null or its current seek position cannot be queried.
    fn QueryCapability(&self, pistream: Ref<'_, IStream>) -> WinResult<u32> {
        let stream = pistream
            .as_ref()
            .ok_or_else(|| WinError::from(E_INVALIDARG))?;

        // WIC requires `QueryCapability` to leave the caller's stream position unchanged.
        let _restore = StreamPosGuard::save(stream).map_err(|_| WinError::from(E_INVALIDARG))?;

        let mut reader = BufReader::with_capacity(16 * 1024, IStreamReader::new(stream));
        if reader.seek(SeekFrom::Start(0)).is_err() {
            return Ok(0);
        }

        match heif_parser::parse_heic(&mut reader) {
            Ok(parsed) if parsed.primary_hvcc().is_some() && parsed.display_dimensions().is_some() => {
                // Report `SameEncoder | CanDecodeAllImages` so WIC arbitration selects our
                // working HEVC-backed decoder ahead of Windows 11's built-in `CLSID_WICHeifDecoder`
                // stub (which claims `0x1A` and then fails with `0xC00D5212` without the Store SKU).
                let mut caps = (WICBitmapDecoderCapabilitySameEncoder.0
                    | WICBitmapDecoderCapabilityCanDecodeAllImages.0) as u32;
                if parsed.items.thumbnail_item_id.is_some() {
                    caps |= WICBitmapDecoderCapabilityCanDecodeThumbnail.0 as u32;
                }
                Ok(caps)
            }
            // Returning 0 tells WIC's discovery loop this file is not a valid HEVC-coded HEIC image.
            _ => Ok(0),
        }
    }

    /// Binds this decoder to `pistream` and parses the HEIC ISO-BMFF container metadata.
    ///
    /// Called once by WIC after selecting this decoder. Performs metadata parsing eagerly
    /// (typically a few kilobytes from `ftyp` and `meta`) while deferring heavy HEVC tile
    /// decoding until `GetThumbnail` or `HeicWicFrame::CopyPixels`.
    ///
    /// # Arguments
    /// - `pistream`: COM `IStream` containing the `.heic` / `.heif` bytes. Cloned (COM `AddRef`)
    ///   and retained inside `InitializedHeic`.
    /// - `_cacheoptions`: WIC caching hint (`WICDecodeMetadataCacheOnDemand` or `OnLoad`);
    ///   metadata is already tiny and parsed immediately.
    ///
    /// # Returns
    /// `Ok(())` (`S_OK`) once container metadata is parsed and stored.
    ///
    /// # Errors
    /// - `E_INVALIDARG`: `pistream` is null.
    /// - `WINCODEC_ERR_WRONGSTATE`: `Initialize` was already called on this decoder instance.
    /// - `E_UNEXPECTED`: Internal mutex is poisoned.
    /// - Translated `HRESULT` via [`decode_error_to_hresult`] (e.g., `WINCODEC_ERR_BADIMAGE`
    ///   for truncated or corrupt files).
    fn Initialize(
        &self,
        pistream: Ref<'_, IStream>,
        _cacheoptions: WICDecodeOptions,
    ) -> WinResult<()> {
        let stream = pistream
            .as_ref()
            .ok_or_else(|| WinError::from(E_INVALIDARG))?
            .clone();

        let mut guard = self.lock_state()?;
        if guard.is_some() {
            return Err(WinError::from(WINCODEC_ERR_WRONGSTATE));
        }

        let mut com_stream = ComStream::new(stream);
        let parsed = {
            let mut reader = BufReader::with_capacity(16 * 1024, com_stream.as_reader());
            reader
                .seek(SeekFrom::Start(0))
                .map_err(|err| WinError::from(HRESULT(err.raw_os_error().unwrap_or(E_INVALIDARG.0))))?;
            heif_parser::parse_heic(&mut reader).map_err(|err| {
                let hr = decode_error_to_hresult(&mf_decoder::DecodeError::from(err));
                WinError::from(HRESULT(hr))
            })?
        };

        *guard = Some(InitializedHeic {
            parsed: Arc::new(parsed),
            stream: Arc::new(Mutex::new(com_stream)),
        });
        Ok(())
    }

    /// Returns Microsoft's standard HEIF container format GUID ([`GUID_CONTAINER_FORMAT_HEIF`]).
    ///
    /// # Returns
    /// `Ok(GUID_CONTAINER_FORMAT_HEIF)`.
    fn GetContainerFormat(&self) -> WinResult<GUID> {
        Ok(GUID_CONTAINER_FORMAT_HEIF)
    }

    /// Looks up this codec's registered metadata (`IWICBitmapDecoderInfo`) from WIC's registry catalog.
    ///
    /// Called by apps and diagnostics (such as `cli-harness wic-discover`) to inspect the
    /// codec's friendly name, author (`Terasyn`), version, and supported extensions.
    ///
    /// # Returns
    /// `Ok(IWICBitmapDecoderInfo)` queried via `IWICImagingFactory::CreateComponentInfo`.
    ///
    /// # Errors
    /// Returns a COM/WIC error if `CLSID_WICImagingFactory` cannot be instantiated or if
    /// [`CLSID_HEIC_WIC`] is not registered in the Windows Registry.
    fn GetDecoderInfo(&self) -> WinResult<IWICBitmapDecoderInfo> {
        // SAFETY: Standard WIC factory lookup for our registered decoder CLSID.
        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
        // SAFETY: Queries WIC registry component metadata for `CLSID_HEIC_WIC`.
        let info = unsafe { factory.CreateComponentInfo(&CLSID_HEIC_WIC)? };
        info.cast::<IWICBitmapDecoderInfo>()
    }

    /// Rejects container-level palette queries because HEIC images decode to 32bpp BGRA.
    ///
    /// # Errors
    /// Always returns `WINCODEC_ERR_PALETTEUNAVAILABLE`.
    fn CopyPalette(&self, _pipalette: Ref<'_, IWICPalette>) -> WinResult<()> {
        Err(WinError::from(WINCODEC_ERR_PALETTEUNAVAILABLE))
    }

    /// Reports that container-level WIC metadata query reading (EXIF/XMP tree) is not implemented.
    ///
    /// # Errors
    /// Always returns `WINCODEC_ERR_UNSUPPORTEDOPERATION`.
    fn GetMetadataQueryReader(&self) -> WinResult<IWICMetadataQueryReader> {
        Err(WinError::from(WINCODEC_ERR_UNSUPPORTEDOPERATION))
    }

    /// Reports that container-level preview images are not exposed separately from thumbnails/frames.
    ///
    /// # Errors
    /// Always returns `WINCODEC_ERR_UNSUPPORTEDOPERATION`.
    fn GetPreview(&self) -> WinResult<IWICBitmapSource> {
        Err(WinError::from(WINCODEC_ERR_UNSUPPORTEDOPERATION))
    }

    /// Reports that container-level ICC color profile contexts are not exported.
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
    /// Decoding the single small embedded thumbnail (~320x240) takes ~10-15ms compared to
    /// decoding and stitching 35-48 full-resolution tiles. Clones the `Arc` handles and
    /// releases `self.state`'s lock before locking `stream` so metadata queries are never blocked.
    ///
    /// # Returns
    /// `Ok(IWICBitmapSource)` backed by [`BgraBitmapSource`] with orientation (`irot`/`imir`) applied.
    ///
    /// # Errors
    /// - `WINCODEC_ERR_NOTINITIALIZED`: `Initialize` has not been called yet.
    /// - `WINCODEC_ERR_CODECNOTHUMBNAIL`: The HEIC file contains no embedded `thmb` item.
    /// - `E_UNEXPECTED`: Internal state or stream mutex is poisoned.
    /// - Translated `HRESULT` via [`decode_error_to_hresult`] if HEVC decoding fails.
    fn GetThumbnail(&self) -> WinResult<IWICBitmapSource> {
        let (parsed, stream_arc) = {
            let guard = self.lock_state()?;
            let init = guard
                .as_ref()
                .ok_or_else(|| WinError::from(WINCODEC_ERR_NOTINITIALIZED))?;
            (Arc::clone(&init.parsed), Arc::clone(&init.stream))
        };

        if parsed.items.thumbnail_item_id.is_none() {
            return Err(WinError::from(WINCODEC_ERR_CODECNOTHUMBNAIL));
        }

        let mut com_stream = stream_arc
            .lock()
            .map_err(|_| WinError::from(E_UNEXPECTED))?;
        let mut reader = BufReader::with_capacity(32 * 1024, com_stream.as_reader());

        let bgra = mf_decoder::decode_heic_thumbnail_from_parsed(&mut reader, &parsed).map_err(
            |err| {
                let hr = decode_error_to_hresult(&err);
                WinError::from(HRESULT(hr))
            },
        )?;

        Ok(BgraBitmapSource::new(bgra).into())
    }

    /// Returns the number of top-level image frames in this HEIC container (`1` primary image).
    ///
    /// # Returns
    /// `Ok(1)` once initialized.
    ///
    /// # Errors
    /// - `WINCODEC_ERR_NOTINITIALIZED`: `Initialize` has not been called yet.
    /// - `E_UNEXPECTED`: Internal mutex is poisoned.
    fn GetFrameCount(&self) -> WinResult<u32> {
        let guard = self.lock_state()?;
        if guard.is_none() {
            return Err(WinError::from(WINCODEC_ERR_NOTINITIALIZED));
        }
        Ok(1)
    }

    /// Returns the primary image frame (`index == 0`) as a lazy [`HeicWicFrame`] (`IWICBitmapFrameDecode`).
    ///
    /// Does not decode HEVC pixels immediately; full tile-grid decoding is deferred until
    /// the caller invokes `IWICBitmapSource::CopyPixels` on the returned frame.
    ///
    /// # Arguments
    /// - `index`: Zero-based frame index. Must be `0`.
    ///
    /// # Returns
    /// `Ok(IWICBitmapFrameDecode)` backed by [`HeicWicFrame`].
    ///
    /// # Errors
    /// - `WINCODEC_ERR_NOTINITIALIZED`: `Initialize` has not been called yet.
    /// - `WINCODEC_ERR_FRAMEMISSING`: `index != 0`.
    /// - `WINCODEC_ERR_BADIMAGE`: Display dimensions are missing or zero.
    /// - `E_UNEXPECTED`: Internal mutex is poisoned.
    fn GetFrame(&self, index: u32) -> WinResult<IWICBitmapFrameDecode> {
        let (parsed, stream_arc) = {
            let guard = self.lock_state()?;
            let init = guard
                .as_ref()
                .ok_or_else(|| WinError::from(WINCODEC_ERR_NOTINITIALIZED))?;
            if index != 0 {
                return Err(WinError::from(WINCODEC_ERR_FRAMEMISSING));
            }
            (Arc::clone(&init.parsed), Arc::clone(&init.stream))
        };

        let frame = HeicWicFrame::try_new(parsed, stream_arc)?;
        Ok(frame.into())
    }
}
