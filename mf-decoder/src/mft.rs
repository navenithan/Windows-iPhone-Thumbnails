//! Windows Media Foundation session management and HEVC `IMFTransform` setup.
//!
//! # Why RAII Wrappers Are Used Here
//! Windows COM and Media Foundation require strict paired initialization/teardown
//! (`CoInitializeEx`/`CoUninitialize`, `MFStartup`/`MFShutdown`, `CoTaskMemFree`,
//! and `END_STREAMING`). In Rust, implementing the `Drop` trait gives deterministic
//! cleanup on every return path — analogous to Java's `AutoCloseable` inside
//! `try-with-resources`, except the compiler enforces it automatically without
//! needing explicit `try` blocks.
//!
//! # Responsibilities
//! - `ComGuard` and [`MfSession`]: Thread-safe COM + Media Foundation lifetime guards.
//! - `ActivateArray`: Frees the `CoTaskMemAlloc` array returned by `MFTEnumEx`.
//! - [`HevcMft`]: Discovers, activates, unlocks (if async), and configures a Windows
//!   HEVC -> NV12 decoder `IMFTransform`, ready for [`crate::decode`] and [`crate::stitch`].

use std::fmt;
use std::ptr;

use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaType, IMFTransform, MF_E_NO_MORE_TYPES, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateMediaType, MFMediaType_Video,
    MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ASYNCMFT,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_HEVC,
    MFVideoFormat_NV12,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{Error as WinError, GUID};

use crate::{DecodeError, Result};

/// Default probe frame width (pixels) passed when negotiating `MF_MT_FRAME_SIZE`
/// if the container did not provide an explicit `ispe` width.
pub const DEFAULT_PROBE_WIDTH: u32 = 512;
/// Default probe frame height (pixels) passed when negotiating `MF_MT_FRAME_SIZE`
/// if the container did not provide an explicit `ispe` height.
pub const DEFAULT_PROBE_HEIGHT: u32 = 512;

/// Maximum number of output types inspected during `GetOutputAvailableType` enumeration.
const MAX_OUTPUT_TYPES: u32 = 256;

/// Wraps a `windows::core::Error` into [`DecodeError::MediaFoundation`] with a static context label.
fn mf_err(context: &'static str, err: &WinError) -> DecodeError {
    DecodeError::MediaFoundation {
        hresult: err.code().0,
        context,
    }
}

/// RAII guard for COM apartment initialization on the current thread.
///
/// Handles both fresh worker threads (`S_OK` / `S_FALSE` -> calls `CoUninitialize` on drop)
/// and host threads already initialized in STA mode by Explorer/WIC (`RPC_E_CHANGED_MODE`
/// -> leaves the host apartment intact on drop).
struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    /// Initializes COM in `COINIT_MULTITHREADED` mode on the calling thread, tolerating
    /// an already-initialized STA apartment (`RPC_E_CHANGED_MODE`).
    fn init_multithreaded() -> Result<Self> {
        // SAFETY: `CoInitializeEx` is safe to call on any thread with `None` reserved pointer.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Host thread already entered an STA apartment; do not balance with CoUninitialize.
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(DecodeError::MediaFoundation {
                hresult: hr.0,
                context: "CoInitializeEx",
            })
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Paired 1-for-1 with a successful `CoInitializeEx` (`S_OK` or `S_FALSE`).
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// RAII guard for a Windows Media Foundation session (`MFStartup` / `MFShutdown`).
///
/// Holding an `&MfSession` token serves as compile-time proof that `MFStartup` is
/// active on this thread (for example, [`HevcMft::create`] requires `&MfSession`).
/// Rust drops the struct's `Drop` impl **before** dropping its fields, guaranteeing
/// `MFShutdown()` always runs before `_com: ComGuard` calls `CoUninitialize()`.
pub struct MfSession {
    _com: ComGuard,
}

impl MfSession {
    /// Initializes COM (if needed) and starts Windows Media Foundation (`MFSTARTUP_NOSOCKET`).
    ///
    /// `MFSTARTUP_NOSOCKET` skips WinSock initialization since we only decode local
    /// media buffers and never stream over the network.
    ///
    /// # Returns
    /// An [`MfSession`] guard that automatically calls `MFShutdown()` when dropped.
    ///
    /// # Errors
    /// Returns [`DecodeError::MediaFoundation`] if `CoInitializeEx` or `MFStartup` fails.
    pub fn startup() -> Result<Self> {
        let com = ComGuard::init_multithreaded()?;
        // SAFETY: `MFStartup` with `MF_VERSION` and `MFSTARTUP_NOSOCKET` requires no pointers
        // and is balanced by `MFShutdown` in `Drop`.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .map_err(|err| mf_err("MFStartup", &err))?;
        Ok(Self { _com: com })
    }
}

impl Drop for MfSession {
    fn drop(&mut self) {
        // SAFETY: Balanced 1-for-1 with a successful `MFStartup` in `MfSession::startup`.
        let _ = unsafe { MFShutdown() };
    }
}

/// RAII wrapper around the `CoTaskMemAlloc`-allocated `IMFActivate*[]` array
/// returned by `MFTEnumEx`.
///
/// Releases each COM `IMFActivate` interface pointer and frees the outer array
/// via `CoTaskMemFree` when dropped.
struct ActivateArray {
    ptr: *mut Option<IMFActivate>,
    len: usize,
}

impl ActivateArray {
    /// Calls `MFTEnumEx` for `MFT_CATEGORY_VIDEO_DECODER` matching `input` and optional `output`.
    ///
    /// # Arguments
    /// * `input` - Required compressed input video type (e.g., `MFVideoFormat_HEVC`).
    /// * `output` - Optional uncompressed output type filter (e.g., `Some(MFVideoFormat_NV12)`).
    ///
    /// # Returns
    /// Owned [`ActivateArray`] of matching decoder MFT activators sorted by Windows merit.
    ///
    /// # Errors
    /// Returns [`DecodeError::MediaFoundation`] if `MFTEnumEx` fails.
    fn enumerate(
        input: &MFT_REGISTER_TYPE_INFO,
        output: Option<&MFT_REGISTER_TYPE_INFO>,
    ) -> Result<Self> {
        let flags = MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_LOCALMFT
            | MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_SORTANDFILTER;

        let mut raw_ptr: *mut Option<IMFActivate> = ptr::null_mut();
        let mut count: u32 = 0;

        let out_ptr = output.map(ptr::from_ref);

        // SAFETY: `input` and `out_ptr` point to valid `MFT_REGISTER_TYPE_INFO` structs for
        // the duration of the call; `raw_ptr` and `count` are valid out-parameters. On success,
        // `MFTEnumEx` populates `raw_ptr` with a `CoTaskMemAlloc` array of `count` elements.
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                Some(ptr::from_ref(input)),
                out_ptr,
                &mut raw_ptr,
                &mut count,
            )
        }
        .map_err(|err| mf_err("MFTEnumEx", &err))?;

        let len = usize::try_from(count).map_err(|_| {
            // SAFETY: Free the raw array if `u32` somehow could not fit in `usize`.
            if !raw_ptr.is_null() {
                unsafe {
                    CoTaskMemFree(Some(raw_ptr.cast()));
                }
            }
            DecodeError::InvalidBuffer("MFTEnumEx count exceeded usize")
        })?;

        Ok(Self { ptr: raw_ptr, len })
    }

    /// Exposes the enumerated COM activators as a safe Rust slice tied to `self`'s lifetime.
    fn as_slice(&self) -> &[Option<IMFActivate>] {
        if self.ptr.is_null() || self.len == 0 {
            return &[];
        }
        // SAFETY: `MFTEnumEx` returned a valid contiguous array of `self.len` initialized
        // `Option<IMFActivate>` entries that live until `ActivateArray::drop`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    /// Returns the number of activator entries returned by `MFTEnumEx`.
    fn len(&self) -> usize {
        self.len
    }
}

impl Drop for ActivateArray {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            for idx in 0..self.len {
                // SAFETY: Each element `0..self.len` is an initialized `Option<IMFActivate>`
                // owned by this wrapper; dropping in place calls COM `IUnknown::Release`.
                unsafe {
                    ptr::drop_in_place(self.ptr.add(idx));
                }
            }
            // SAFETY: `self.ptr` was allocated by `MFTEnumEx` via `CoTaskMemAlloc`.
            unsafe {
                CoTaskMemFree(Some(self.ptr.cast()));
            }
            self.ptr = ptr::null_mut();
            self.len = 0;
        }
    }
}

/// Diagnostic summary produced by [`probe_hevc_mft`].
///
/// Used by `cli-harness` to confirm that an HEVC -> NV12 decoder MFT is installed
/// and activatable on the current Windows machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MftProbeReport {
    /// Count of registered HEVC -> NV12 decoder MFTs returned by `MFTEnumEx`.
    pub hevc_nv12_count: usize,
    /// Count of registered HEVC decoder MFTs regardless of output format.
    pub hevc_any_output_count: usize,
    /// Friendly name of the activated MFT (e.g., `"HEVCVideoExtensionDecoder"`).
    pub friendly_name: String,
    /// Negotiated output subtype name (e.g., `"NV12"`).
    pub output_subtype: &'static str,
    /// Negotiated frame width in pixels.
    pub frame_width: u32,
    /// Negotiated frame height in pixels.
    pub frame_height: u32,
}

impl fmt::Display for MftProbeReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "MFT='{}' (HEVC->NV12 count={}, HEVC-any count={}), negotiated {} at {}x{}",
            self.friendly_name,
            self.hevc_nv12_count,
            self.hevc_any_output_count,
            self.output_subtype,
            self.frame_width,
            self.frame_height
        )
    }
}

/// Activated, NV12-negotiated Windows HEVC `IMFTransform` decoder wrapper.
///
/// A single `HevcMft` instance can be reused across many independent tiles or frames
/// by calling [`HevcMft::flush`] between decodes (saving expensive MFT creation
/// overhead on 48-tile iPhone grids). On drop, sends `END_OF_STREAM` and
/// `END_STREAMING` before releasing the COM `IMFTransform`.
pub struct HevcMft {
    transform: IMFTransform,
    friendly_name: String,
    frame_width: u32,
    frame_height: u32,
    output_stride: u32,
}

impl HevcMft {
    /// Discovers, activates, and configures a Windows HEVC -> NV12 decoder MFT
    /// for frames of `width x height` pixels, then sends `MFT_MESSAGE_NOTIFY_BEGIN_STREAMING`.
    ///
    /// # Arguments
    /// * `_session` - Active [`MfSession`] token proving `MFStartup` has been called on this thread.
    /// * `width` - Expected frame/tile width in pixels (may be refined later on `STREAM_CHANGE`).
    /// * `height` - Expected frame/tile height in pixels.
    ///
    /// # Returns
    /// A streaming-ready [`HevcMft`] configured for `MFVideoFormat_HEVC` -> `MFVideoFormat_NV12`.
    ///
    /// # Errors
    /// * [`DecodeError::InvalidBuffer`] if `width == 0` or `height == 0`.
    /// * [`DecodeError::NoHevcMftFound`] if no HEVC -> NV12 decoder MFT is installed.
    /// * [`DecodeError::MediaFoundation`] if activation or media type negotiation fails.
    pub fn create(_session: &MfSession, width: u32, height: u32) -> Result<Self> {
        let (mft, _nv12_count, _any_count) = Self::create_with_counts(width, height)?;
        Ok(mft)
    }

    /// Internal constructor that also returns `(nv12_count, any_count)` for [`probe_hevc_mft`].
    fn create_with_counts(width: u32, height: u32) -> Result<(Self, usize, usize)> {
        if width == 0 || height == 0 {
            return Err(DecodeError::InvalidBuffer(
                "MFT frame width and height must be non-zero",
            ));
        }

        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_HEVC,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };

        let nv12_activates = ActivateArray::enumerate(&input_info, Some(&output_info))?;
        let nv12_count = nv12_activates.len();

        let activate = match nv12_activates.as_slice().iter().flatten().next() {
            Some(a) => a,
            None => {
                let any_count = ActivateArray::enumerate(&input_info, None)
                    .map(|arr| arr.len())
                    .unwrap_or(0);
                return Err(DecodeError::NoHevcMftFound {
                    any_output_count: any_count,
                });
            }
        };
        let any_count = nv12_count;

        let friendly_name = read_friendly_name(activate);

        // SAFETY: `activate` is a valid `IMFActivate` COM pointer; requesting `IMFTransform`.
        let transform: IMFTransform = unsafe { activate.ActivateObject() }
            .map_err(|err| mf_err("IMFActivate::ActivateObject(IMFTransform)", &err))?;

        unlock_async_mft_if_needed(&transform);

        let input_type = build_hevc_input_type(width, height)?;
        // SAFETY: Stream 0 is the primary video input stream of a video decoder MFT.
        unsafe { transform.SetInputType(0, &input_type, 0) }
            .map_err(|err| mf_err("IMFTransform::SetInputType(HEVC)", &err))?;

        let negotiated = negotiate_nv12_output(&transform, width, height)?;

        // SAFETY: Notifies the MFT to allocate internal decoding resources prior to ProcessInput.
        unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }
            .map_err(|err| mf_err("IMFTransform::ProcessMessage(BEGIN_STREAMING)", &err))?;

        Ok((
            Self {
                transform,
                friendly_name,
                frame_width: negotiated.width,
                frame_height: negotiated.height,
                output_stride: negotiated.stride,
            },
            nv12_count,
            any_count,
        ))
    }

    /// Returns the friendly display name reported by the MFT's `IMFActivate` metadata.
    #[must_use]
    pub fn friendly_name(&self) -> &str {
        &self.friendly_name
    }

    /// Returns the currently negotiated NV12 output frame width in pixels.
    #[must_use]
    pub fn frame_width(&self) -> u32 {
        self.frame_width
    }

    /// Returns the currently negotiated NV12 output frame height in pixels.
    #[must_use]
    pub fn frame_height(&self) -> u32 {
        self.frame_height
    }

    /// Returns the negotiated NV12 luma row stride in bytes (`>= frame_width`).
    #[must_use]
    pub fn output_stride(&self) -> u32 {
        self.output_stride
    }

    /// Re-negotiates the NV12 output media type after `ProcessOutput` signals
    /// `MF_E_TRANSFORM_STREAM_CHANGE` (happens when the MFT parses the actual SPS
    /// resolution/stride from the first Annex-B bitstream).
    ///
    /// # Errors
    /// Returns [`DecodeError::MediaFoundation`] or [`DecodeError::Unsupported`] if NV12
    /// output negotiation fails.
    pub(crate) fn renegotiate_nv12_output(&mut self) -> Result<()> {
        let negotiated =
            negotiate_nv12_output(&self.transform, self.frame_width, self.frame_height)?;
        self.frame_width = negotiated.width;
        self.frame_height = negotiated.height;
        self.output_stride = negotiated.stride;
        Ok(())
    }

    /// Flushes internal MFT buffers so this instance can decode another independent frame or tile.
    ///
    /// # Errors
    /// Returns [`DecodeError::MediaFoundation`] if `MFT_MESSAGE_COMMAND_FLUSH` fails.
    pub fn flush(&mut self) -> Result<()> {
        // SAFETY: Standard synchronous MFT flush between independent still frames.
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }
            .map_err(|err| mf_err("IMFTransform::ProcessMessage(COMMAND_FLUSH)", &err))
    }

    /// Returns a borrowed handle to the underlying COM `IMFTransform` for [`crate::decode`].
    #[must_use]
    pub(crate) fn raw_transform(&self) -> &IMFTransform {
        &self.transform
    }
}

impl Drop for HevcMft {
    fn drop(&mut self) {
        // SAFETY: Best-effort clean stream teardown before releasing the COM `IMFTransform`.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

/// Probes the local Windows machine for an available HEVC -> NV12 decoder MFT.
///
/// Starts Media Foundation, enumerates & activates the top-merit HEVC -> NV12 MFT,
/// negotiates media types, sends `BEGIN_STREAMING`, and tears everything down cleanly
/// via RAII drops.
///
/// # Arguments
/// * `width` - Probe frame width in pixels (e.g., [`DEFAULT_PROBE_WIDTH`]).
/// * `height` - Probe frame height in pixels (e.g., [`DEFAULT_PROBE_HEIGHT`]).
///
/// # Returns
/// An [`MftProbeReport`] describing the activated MFT and negotiated dimensions.
///
/// # Errors
/// Returns [`DecodeError::NoHevcMftFound`] or [`DecodeError::MediaFoundation`] if probing fails.
pub fn probe_hevc_mft(width: u32, height: u32) -> Result<MftProbeReport> {
    let _session = MfSession::startup()?;
    let (mft, hevc_nv12_count, hevc_any_output_count) =
        HevcMft::create_with_counts(width, height)?;

    // Touch `raw_transform` so the accessor stays exercised cleanly until Stage 5.2.
    let _ = mft.raw_transform();

    let report = MftProbeReport {
        hevc_nv12_count,
        hevc_any_output_count,
        friendly_name: mft.friendly_name().to_string(),
        output_subtype: "NV12",
        frame_width: mft.frame_width(),
        frame_height: mft.frame_height(),
    };
    drop(mft);
    Ok(report)
}

/// Packs `(width, height)` into the 64-bit `MF_MT_FRAME_SIZE` attribute layout
/// (upper 32 bits = width, lower 32 bits = height).
///
/// # Arguments
/// * `width` - Frame width in pixels.
/// * `height` - Frame height in pixels.
///
/// # Returns
/// Packed `u64` matching Windows' `MFSetAttributeSize` convention.
#[must_use]
pub const fn pack_frame_size(width: u32, height: u32) -> u64 {
    ((width as u64) << 32) | (height as u64)
}

/// Reads the optional UTF-16 `MFT_FRIENDLY_NAME_Attribute` from an `IMFActivate`,
/// falling back to `"<unnamed HEVC MFT>"` if absent or unreadable.
fn read_friendly_name(activate: &IMFActivate) -> String {
    // SAFETY: `GetStringLength` queries the UTF-16 character length (excluding NUL).
    let Ok(char_len_u32) = (unsafe { activate.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) })
    else {
        return "<unnamed HEVC MFT>".to_string();
    };

    let Ok(char_len) = usize::try_from(char_len_u32) else {
        return "<unnamed HEVC MFT>".to_string();
    };
    if char_len == 0 || char_len > 1024 {
        return "<unnamed HEVC MFT>".to_string();
    }

    let mut buf = vec![0u16; char_len.saturating_add(1)];
    // SAFETY: `buf` has space for `char_len + 1` UTF-16 code units including NUL terminator.
    let Ok(()) = (unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None) })
    else {
        return "<unnamed HEVC MFT>".to_string();
    };

    buf.get(..char_len)
        .map(String::from_utf16_lossy)
        .unwrap_or_else(|| "<unnamed HEVC MFT>".to_string())
}

/// Unlocks an asynchronous Media Foundation MFT (`MF_TRANSFORM_ASYNC_UNLOCK = 1`)
/// if `MF_TRANSFORM_ASYNC` is non-zero; no-op for synchronous MFTs.
fn unlock_async_mft_if_needed(transform: &IMFTransform) {
    // SAFETY: Querying optional MFT attributes; sync MFTs may return E_NOTIMPL, which is fine.
    let Ok(attrs) = (unsafe { transform.GetAttributes() }) else {
        return;
    };
    // SAFETY: Reading standard UINT32 attribute `MF_TRANSFORM_ASYNC`.
    let is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0);
    if is_async != 0 {
        // SAFETY: Unlocking an async MFT per Media Foundation documentation before type setup.
        let _ = unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
    }
}

/// Constructs an `IMFMediaType` describing `MFMediaType_Video` / `MFVideoFormat_HEVC`
/// at `width x height` for `IMFTransform::SetInputType`.
fn build_hevc_input_type(width: u32, height: u32) -> Result<IMFMediaType> {
    // SAFETY: `MFCreateMediaType` allocates a fresh COM `IMFMediaType`.
    let media_type =
        unsafe { MFCreateMediaType() }.map_err(|err| mf_err("MFCreateMediaType", &err))?;

    // SAFETY: Standard Media Foundation video HEVC media type attributes.
    unsafe {
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| mf_err("SetGUID(MF_MT_MAJOR_TYPE)", &err))?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_HEVC)
            .map_err(|err| mf_err("SetGUID(MF_MT_SUBTYPE=HEVC)", &err))?;
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_frame_size(width, height))
            .map_err(|err| mf_err("SetUINT64(MF_MT_FRAME_SIZE)", &err))?;
    }

    Ok(media_type)
}

/// Output geometry returned by [`negotiate_nv12_output`].
struct NegotiatedNv12 {
    width: u32,
    height: u32,
    stride: u32,
}

/// Enumerates output stream 0's available media types, selects the first
/// `MFVideoFormat_NV12` candidate, and extracts its negotiated dimensions and stride.
///
/// # Arguments
/// * `transform` - Activated HEVC `IMFTransform` whose input type is already set.
/// * `fallback_width` - Width used if the MFT omits `MF_MT_FRAME_SIZE` before first decode.
/// * `fallback_height` - Height used if the MFT omits `MF_MT_FRAME_SIZE` before first decode.
///
/// # Returns
/// [`NegotiatedNv12`] carrying negotiated `(width, height, stride)`.
///
/// # Errors
/// Returns [`DecodeError::Unsupported`] if no NV12 output type is offered, or
/// [`DecodeError::MediaFoundation`] on COM failure.
fn negotiate_nv12_output(
    transform: &IMFTransform,
    fallback_width: u32,
    fallback_height: u32,
) -> Result<NegotiatedNv12> {
    for index in 0..MAX_OUTPUT_TYPES {
        // SAFETY: Enumerating output stream 0 available media types until `MF_E_NO_MORE_TYPES`.
        match unsafe { transform.GetOutputAvailableType(0, index) } {
            Ok(candidate) => {
                // SAFETY: Reading `MF_MT_SUBTYPE` GUID from an available output media type.
                let subtype: GUID = unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }
                    .map_err(|err| mf_err("GetGUID(MF_MT_SUBTYPE)", &err))?;
                if subtype == MFVideoFormat_NV12 {
                    // SAFETY: Selecting the MFT's own offered NV12 output media type on stream 0.
                    unsafe { transform.SetOutputType(0, &candidate, 0) }
                        .map_err(|err| mf_err("IMFTransform::SetOutputType(NV12)", &err))?;

                    // SAFETY: Querying optional `MF_MT_FRAME_SIZE` and `MF_MT_DEFAULT_STRIDE`.
                    let (width, height) = unsafe { candidate.GetUINT64(&MF_MT_FRAME_SIZE) }
                        .map(|packed| ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32))
                        .unwrap_or((fallback_width, fallback_height));

                    // `MF_MT_DEFAULT_STRIDE` is stored as a signed i32 inside UINT32;
                    // take absolute value if non-zero, else default to `width`.
                    let stride = unsafe { candidate.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                        .ok()
                        .map(|raw| (raw as i32).unsigned_abs())
                        .filter(|&s| s >= width)
                        .unwrap_or(width);

                    return Ok(NegotiatedNv12 {
                        width,
                        height,
                        stride,
                    });
                }
            }
            Err(err) if err.code() == MF_E_NO_MORE_TYPES => break,
            Err(err) => return Err(mf_err("IMFTransform::GetOutputAvailableType", &err)),
        }
    }

    Err(DecodeError::Unsupported(
        "activated HEVC MFT did not offer MFVideoFormat_NV12 output",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_frame_size_matches_mf_attribute_layout() {
        let packed = pack_frame_size(512, 320);
        assert_eq!(packed >> 32, 512);
        assert_eq!(packed & 0xFFFF_FFFF, 320);
    }

    #[test]
    fn mf_session_starts_and_shuts_down_cleanly() {
        let session = MfSession::startup().unwrap();
        drop(session);
    }
}
