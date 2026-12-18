//! Fast Shell Thumbnail Provider (`IInitializeWithStream` + `IThumbnailProvider`) for `.HEIC` / `.HEIF`.
//!
//! # Why a Dedicated Thumbnail Provider (In Addition to WIC)?
//! File Explorer's generic WIC thumbnailing path can trigger full-frame decoding of all
//! 35-48 HEVC tiles (~12MP) when rendering folder views. By registering [`HeicThumbnailProvider`]
//! directly under the `.heic`/`.heif` ShellEx `IThumbnailProvider` slot, File Explorer calls us
//! first and we decode only the embedded `thmb` item (~10-15ms), falling back to the full image
//! only if a file omits an embedded thumbnail.
//!
//! # Process Isolation Security Model
//! This class intentionally implements **only** `IInitializeWithStream` (never
//! `IInitializeWithFile` or `IInitializeWithItem`) so Windows Explorer runs our DLL inside
//! an isolated `dllhost.exe` COM surrogate process rather than inside `explorer.exe`.

use std::io::{BufReader, Seek, SeekFrom};
use std::sync::Mutex;

use windows::Win32::Foundation::{
    E_INVALIDARG, E_POINTER, E_UNEXPECTED, ERROR_ALREADY_INITIALIZED,
};
use windows::Win32::Graphics::Gdi::HBITMAP;
use windows::Win32::System::Com::IStream;
use windows::Win32::UI::Shell::PropertiesSystem::{
    IInitializeWithStream, IInitializeWithStream_Impl,
};
use windows::Win32::UI::Shell::{
    IThumbnailProvider, IThumbnailProvider_Impl, WTS_ALPHATYPE, WTSAT_RGB, WTSAT_UNKNOWN,
};
use windows::core::{Error as WinError, HRESULT, Ref, Result as WinResult, implement};

use crate::dib::create_top_down_dib;
use crate::stream::ComStream;
use crate::{dec_object_count, decode_error_to_hresult, inc_object_count};

/// Out-of-process Windows Shell Thumbnail Provider for `.HEIC` / `.HEIF` files.
///
/// Activated by Windows Explorer (`dllhost.exe`) via `CLSID_HEIC_THUMB`.
/// Explorer calls `IInitializeWithStream::Initialize` once to attach the file stream,
/// then queries `IThumbnailProvider` and calls `GetThumbnail(cx, ...)`.
#[implement(IInitializeWithStream, IThumbnailProvider)]
pub struct HeicThumbnailProvider {
    /// Holds the attached COM `IStream` after `Initialize` succeeds (`None` until initialized).
    stream: Mutex<Option<ComStream>>,
}

impl HeicThumbnailProvider {
    /// Creates a new uninitialized [`HeicThumbnailProvider`] and increments the DLL object count.
    ///
    /// # Returns
    /// A new provider ready to be converted `.into()` an `IThumbnailProvider` or `IInitializeWithStream`.
    #[must_use]
    pub fn new() -> Self {
        inc_object_count();
        Self {
            stream: Mutex::new(None),
        }
    }
}

impl Default for HeicThumbnailProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HeicThumbnailProvider {
    /// Decrements the DLL's active COM object count when COM's final `Release()` drops this provider.
    fn drop(&mut self) {
        dec_object_count();
    }
}

impl IInitializeWithStream_Impl for HeicThumbnailProvider_Impl {
    /// Attaches the Shell-supplied read-only COM `IStream` to this provider instance.
    ///
    /// Called once by Windows Explorer immediately after `CreateInstance`. Per Microsoft's
    /// `IInitializeWithStream` specification, a second call on the same instance must fail
    /// with `HRESULT_FROM_WIN32(ERROR_ALREADY_INITIALIZED)`.
    ///
    /// # Arguments
    /// - `pstream`: Borrowed COM `IStream` pointing at the `.heic` / `.heif` file.
    ///   Cloned (COM `AddRef`) and wrapped in [`ComStream`].
    /// - `_grfmode`: COM `STGM` access-mode flags supplied by Shell (ignored; we only ever read).
    ///
    /// # Returns
    /// `Ok(())` (`S_OK`) once the stream is stored.
    ///
    /// # Errors
    /// - `E_INVALIDARG`: `pstream` is null.
    /// - `HRESULT_FROM_WIN32(ERROR_ALREADY_INITIALIZED)`: `Initialize` was already called.
    /// - `E_UNEXPECTED`: Internal mutex is poisoned.
    fn Initialize(&self, pstream: Ref<'_, IStream>, _grfmode: u32) -> WinResult<()> {
        let stream = pstream
            .as_ref()
            .ok_or_else(|| WinError::from(E_INVALIDARG))?
            .clone();

        let mut guard = self
            .stream
            .lock()
            .map_err(|_| WinError::from(E_UNEXPECTED))?;
        if guard.is_some() {
            return Err(WinError::from(HRESULT::from_win32(
                ERROR_ALREADY_INITIALIZED.0,
            )));
        }

        *guard = Some(ComStream::new(stream));
        Ok(())
    }
}

// `windows-rs` defines `IThumbnailProvider_Impl::GetThumbnail` as a safe `fn` taking raw out-pointers.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
impl IThumbnailProvider_Impl for HeicThumbnailProvider_Impl {
    /// Renders an upright, aspect-ratio-preserved thumbnail fitted within a `cx x cx` bounding box.
    ///
    /// Called by Windows Explorer (`dllhost.exe`) after `Initialize`. Rewinds the stream to byte 0,
    /// parses the HEIC container, prefers the fast embedded `thmb` item (falling back to full-frame
    /// decode only when no `thmb` exists), scales to fit `cx`, and packages the pixels into a
    /// top-down 32bpp GDI `HBITMAP` via [`create_top_down_dib`].
    ///
    /// # Arguments
    /// - `cx`: Maximum width and height of the requested thumbnail in pixels (e.g., `256`).
    ///   The returned bitmap preserves aspect ratio and never exceeds `cx` on either edge.
    /// - `phbmp`: Out-pointer receiving the newly allocated GDI `HBITMAP`. Ownership transfers
    ///   to Windows Explorer, which frees it via `DeleteObject`. Zeroed before branching.
    /// - `pdwalpha`: Out-pointer receiving the alpha interpretation (`WTSAT_RGB` on success,
    ///   indicating opaque 32bpp RGB without transparency; `WTSAT_UNKNOWN` on error).
    ///
    /// # Returns
    /// `Ok(())` (`S_OK`) with `*phbmp` and `*pdwalpha` populated.
    ///
    /// # Errors
    /// - `E_POINTER`: `phbmp` or `pdwalpha` is null.
    /// - `E_INVALIDARG`: `cx == 0`.
    /// - `E_UNEXPECTED`: Called before `Initialize`, or internal mutex is poisoned.
    /// - Translated `HRESULT` via [`decode_error_to_hresult`] on parse/decode/scale failure,
    ///   or Win32 error from [`create_top_down_dib`].
    fn GetThumbnail(
        &self,
        cx: u32,
        phbmp: *mut HBITMAP,
        pdwalpha: *mut WTS_ALPHATYPE,
    ) -> WinResult<()> {
        if phbmp.is_null() || pdwalpha.is_null() {
            return Err(WinError::from(E_POINTER));
        }
        // SAFETY: Initialize out-parameters per COM contract before any early return.
        unsafe {
            *phbmp = HBITMAP::default();
            *pdwalpha = WTSAT_UNKNOWN;
        }
        if cx == 0 {
            return Err(WinError::from(E_INVALIDARG));
        }

        let mut guard = self
            .stream
            .lock()
            .map_err(|_| WinError::from(E_UNEXPECTED))?;
        let com_stream = guard
            .as_mut()
            .ok_or_else(|| WinError::from(E_UNEXPECTED))?;

        let mut reader = BufReader::with_capacity(32 * 1024, com_stream.as_reader());
        reader
            .seek(SeekFrom::Start(0))
            .map_err(|err| WinError::from(HRESULT(err.raw_os_error().unwrap_or(E_INVALIDARG.0))))?;

        let parsed = heif_parser::parse_heic(&mut reader).map_err(|err| {
            WinError::from(HRESULT(decode_error_to_hresult(
                &mf_decoder::DecodeError::from(err),
            )))
        })?;

        // Fast path (~10–15ms): decode embedded `thmb` directly whenever present.
        // Fallback: decode full image only if the HEIC contains no embedded thumbnail.
        let decoded = if parsed.items.thumbnail_item_id.is_some() {
            mf_decoder::decode_heic_thumbnail_from_parsed(&mut reader, &parsed)
        } else {
            mf_decoder::decode_heic_full_from_parsed(&mut reader, &parsed)
        }
        .map_err(|err| WinError::from(HRESULT(decode_error_to_hresult(&err))))?;

        let scaled = mf_decoder::scale_to_fit(decoded, cx)
            .map_err(|err| WinError::from(HRESULT(decode_error_to_hresult(&err))))?;

        let hbmp = create_top_down_dib(&scaled)?;
        // SAFETY: Both out-pointers were null-checked above; caller owns `hbmp`.
        unsafe {
            *phbmp = hbmp;
            *pdwalpha = WTSAT_RGB;
        }
        Ok(())
    }
}
