//! Fast Shell Thumbnail Provider (`IInitializeWithStream` + `IThumbnailProvider`) for `.MOV`.
//!
//! # Decoding Pipeline
//! Delegates directly to `mf_decoder::decode_mov_thumbnail_stream`, which wraps the
//! Explorer-supplied COM `IStream` with Media Foundation (`MFCreateMFByteStreamOnStream`),
//! decodes a single keyframe (direct NV12 -> scaled BGRA for HEVC, or Media Foundation
//! RGB32 fallback for H.264/other codecs), applies QuickTime `MF_MT_VIDEO_ROTATION`, and
//! returns a top-down 32bpp `HBITMAP` via [`crate::dib::create_top_down_dib`].
//!
//! # Process Isolation Security Model
//! Implements strictly `IInitializeWithStream` (never `IInitializeWithFile`) so Windows
//! Explorer isolates video decoding inside a `dllhost.exe` COM surrogate process.

use std::io::{Seek, SeekFrom};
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

/// Out-of-process Windows Shell Thumbnail Provider for `.MOV` video files.
///
/// Activated by Windows Explorer (`dllhost.exe`) via `CLSID_MOV_THUMB`.
/// Explorer calls `IInitializeWithStream::Initialize` once to attach the video stream,
/// then queries `IThumbnailProvider` and calls `GetThumbnail(cx, ...)`.
#[implement(IInitializeWithStream, IThumbnailProvider)]
pub struct MovThumbnailProvider {
    /// Holds the attached COM `IStream` after `Initialize` succeeds (`None` until initialized).
    stream: Mutex<Option<ComStream>>,
}

impl MovThumbnailProvider {
    /// Creates a new uninitialized [`MovThumbnailProvider`] and increments the DLL object count.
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

impl Default for MovThumbnailProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MovThumbnailProvider {
    /// Decrements the DLL's active COM object count when COM's final `Release()` drops this provider.
    fn drop(&mut self) {
        dec_object_count();
    }
}

impl IInitializeWithStream_Impl for MovThumbnailProvider_Impl {
    /// Attaches the Shell-supplied read-only COM `IStream` to this provider instance.
    ///
    /// Called once by Windows Explorer immediately after `CreateInstance`. Rejects
    /// re-initialization with `HRESULT_FROM_WIN32(ERROR_ALREADY_INITIALIZED)` per
    /// Microsoft's `IInitializeWithStream` contract.
    ///
    /// # Arguments
    /// - `pstream`: Borrowed COM `IStream` pointing at the `.mov` video file.
    ///   Cloned (COM `AddRef`) and wrapped in [`ComStream`].
    /// - `_grfmode`: COM `STGM` access-mode flags supplied by Shell (ignored; read-only).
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
impl IThumbnailProvider_Impl for MovThumbnailProvider_Impl {
    /// Decodes a representative upright video keyframe fitted within a `cx x cx` bounding box.
    ///
    /// Called by Windows Explorer (`dllhost.exe`) after `Initialize`. Rewinds the stream to
    /// byte 0, passes the raw COM `IStream` to `mf_decoder::decode_mov_thumbnail_stream`
    /// (zero full-file copy, critical for multi-gigabyte iPhone 4K `.MOV` videos), and converts
    /// the resulting scaled BGRA thumbnail into a top-down 32bpp GDI `HBITMAP`.
    ///
    /// # Arguments
    /// - `cx`: Maximum width and height of the requested thumbnail in pixels (e.g., `256`).
    /// - `phbmp`: Out-pointer receiving the newly allocated GDI `HBITMAP`. Ownership transfers
    ///   to Windows Explorer, which frees it via `DeleteObject`. Zeroed before branching.
    /// - `pdwalpha`: Out-pointer receiving the alpha interpretation (`WTSAT_RGB` on success;
    ///   `WTSAT_UNKNOWN` on error).
    ///
    /// # Returns
    /// `Ok(())` (`S_OK`) with `*phbmp` and `*pdwalpha` populated.
    ///
    /// # Errors
    /// - `E_POINTER`: `phbmp` or `pdwalpha` is null.
    /// - `E_INVALIDARG`: `cx == 0`.
    /// - `E_UNEXPECTED`: Called before `Initialize`, or internal mutex is poisoned.
    /// - Translated `HRESULT` via [`decode_error_to_hresult`] on Media Foundation or decode
    ///   failure, or Win32 error from [`create_top_down_dib`].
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

        // Rewind to byte 0 before handing the stream to Media Foundation's byte stream wrapper.
        com_stream
            .as_reader()
            .seek(SeekFrom::Start(0))
            .map_err(|err| WinError::from(HRESULT(err.raw_os_error().unwrap_or(E_INVALIDARG.0))))?;

        let thumb = mf_decoder::decode_mov_thumbnail_stream(com_stream.raw(), cx)
            .map_err(|err| WinError::from(HRESULT(decode_error_to_hresult(&err))))?;

        let hbmp = create_top_down_dib(&thumb)?;
        // SAFETY: Both out-pointers were null-checked above; caller owns `hbmp`.
        unsafe {
            *phbmp = hbmp;
            *pdwalpha = WTSAT_RGB;
        }
        Ok(())
    }
}
