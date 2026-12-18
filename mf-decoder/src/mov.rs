//! `.MOV` / MP4 video metadata inspector and fast thumbnail decoder via
//! Windows Media Foundation (`IMFSourceReader`).
//!
//! # Two-Path Video Decoding Strategy
//! - **Fast HEVC Path** (`decode_hevc_mov_fast`): Reads raw compressed keyframes
//!   directly from `IMFSourceReader`, prepends VPS/SPS/PPS if needed, decodes a
//!   single frame on [`HevcMft`], and directly downscales + HDR-tone-maps NV12 -> BGRA
//!   without ever allocating a full-res 4K RGB buffer.
//! - **Universal RGB32 Fallback** (`decode_mov_via_rgb32_reader`): Used for H.264
//!   and other codecs by enabling Media Foundation Advanced Video Processing to
//!   deliver `MFVideoFormat_RGB32` frames.
//!
//! Both paths skip solid-black fade-in frames (retrying at 10% clip duration for
//! clips >= 1.5 s), apply `MF_MT_VIDEO_ROTATION` clockwise rotation so portrait
//! iPhone videos appear upright, and work identically from either a local file path
//! (`cli-harness`) or an AppContainer-safe COM `IStream` (`shell-ext` in `dllhost.exe`).

use std::fmt;
use std::path::Path;
use std::ptr;

use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFByteStream, IMFMediaBuffer, IMFMediaType, IMFSourceReader,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
    MF_MT_VIDEO_ROTATION, MF_MT_YUV_MATRIX, MF_PD_DURATION, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_ENDOFSTREAM, MFCreateAttributes, MFCreateMFByteStreamOnStream,
    MFCreateMediaType, MFCreateSourceReaderFromByteStream, MFCreateSourceReaderFromURL,
    MFMediaType_Video, MFSampleExtension_CleanPoint, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_HEVC_ES, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::IStream;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, HSTRING};

use crate::color::{ColorMatrix, HdrTransfer, rotate_bgra_cw, scale_to_fit};
use crate::mft::{HevcMft, MfSession};
use crate::{BgraImage, DecodeError, MAX_IMAGE_EDGE, Result};

/// Unpacks a 64-bit `MF_MT_FRAME_SIZE` attribute into `(width, height)`
/// (upper 32 bits = width, lower 32 bits = height).
const fn unpack_frame_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

/// Maximum number of leading compressed video samples inspected by [`inspect_mov_file`].
const MAX_PROBED_SAMPLES: usize = 5;
/// Maximum compressed samples scanned while searching for a `CleanPoint` keyframe.
const MAX_KEYFRAME_SCAN: usize = 120;
/// Maximum single compressed sample payload size we will copy into RAM (32 MiB DoS guard).
const MAX_COMPRESSED_SAMPLE_BYTES: usize = 32 * 1024 * 1024;
/// Mean luma below this threshold (0..=255) is treated as a black fade-in frame.
const NEAR_BLACK_LUMA_THRESHOLD: u8 = 14;
/// Minimum clip duration (1.5s in 100ns ticks) before retrying a seek past a black frame 0.
const MIN_DURATION_FOR_SEEK_100NS: u64 = 15_000_000;

/// High-level video codec identified from `MF_MT_SUBTYPE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    /// HEVC / H.265 (`MFVideoFormat_HEVC`).
    Hevc,
    /// HEVC Elementary Stream (`MFVideoFormat_HEVC_ES`).
    HevcEs,
    /// AVC / H.264 (`MFVideoFormat_H264`).
    H264,
    /// Any other Media Foundation video subtype GUID.
    Other(GUID),
}

impl VideoCodec {
    /// Classifies a Media Foundation `MF_MT_SUBTYPE` GUID into a [`VideoCodec`] variant.
    fn from_guid(guid: GUID) -> Self {
        if guid == MFVideoFormat_HEVC {
            Self::Hevc
        } else if guid == MFVideoFormat_HEVC_ES {
            Self::HevcEs
        } else if guid == MFVideoFormat_H264 {
            Self::H264
        } else {
            Self::Other(guid)
        }
    }
}

impl fmt::Display for VideoCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hevc => f.write_str("HEVC"),
            Self::HevcEs => f.write_str("HEVC_ES"),
            Self::H264 => f.write_str("H.264"),
            Self::Other(g) => write!(f, "{g:?}"),
        }
    }
}

/// Summary of one raw compressed video sample read directly from the demuxer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovSampleProbe {
    /// Zero-based sample index read from the first video stream.
    pub index: usize,
    /// Presentation timestamp in 100-nanosecond ticks.
    pub timestamp_100ns: i64,
    /// Compressed payload length in bytes.
    pub byte_len: usize,
    /// Whether `MFSampleExtension_CleanPoint` is set (`1`).
    pub is_clean_point: bool,
    /// Up to the first 16 bytes of the compressed sample payload.
    pub head_bytes: Vec<u8>,
}

/// Video stream metadata extracted from a `.MOV` / MP4 container via `IMFSourceReader`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovMetadata {
    /// Container duration in 100-nanosecond units, if reported by `MF_PD_DURATION`.
    pub duration_100ns: Option<u64>,
    /// Native compressed video codec (`HEVC`, `H.264`, etc.).
    pub codec: VideoCodec,
    /// Coded frame width before rotation (`MF_MT_FRAME_SIZE`).
    pub coded_width: u32,
    /// Coded frame height before rotation (`MF_MT_FRAME_SIZE`).
    pub coded_height: u32,
    /// Clockwise rotation in degrees (`MF_MT_VIDEO_ROTATION`: 0, 90, 180, or 270).
    pub rotation_cw_degrees: u32,
    /// Upright display width after applying `rotation_cw_degrees`.
    pub display_width: u32,
    /// Upright display height after applying `rotation_cw_degrees`.
    pub display_height: u32,
    /// `MF_MT_VIDEO_PRIMARIES` enum value (0 = Unknown, 2 = BT.709, 9 = BT.2020).
    pub primaries: u32,
    /// `MF_MT_TRANSFER_FUNCTION` enum value (0 = Unknown, 5 = BT.709, 15 = PQ/2084, 16 = HLG).
    pub transfer_function: u32,
    /// `MF_MT_YUV_MATRIX` enum value (0 = Unknown, 1 = BT.709, 2 = BT.601, 4 = BT.2020).
    pub yuv_matrix: u32,
    /// `MF_MT_VIDEO_NOMINAL_RANGE` enum value (0 = Unknown, 1 = Full 0..255, 2 = Limited 16..235).
    pub nominal_range: u32,
    /// Out-of-band `MF_MT_MPEG_SEQUENCE_HEADER` length in bytes (0 if absent).
    pub sequence_header_len: usize,
    /// Up to the first 16 bytes of `MF_MT_MPEG_SEQUENCE_HEADER`.
    pub sequence_header_head: Vec<u8>,
    /// Diagnostic peek at the first few compressed video samples.
    pub first_samples: Vec<MovSampleProbe>,
}

impl MovMetadata {
    /// Returns the video duration in seconds, if `MF_PD_DURATION` was present.
    ///
    /// # Returns
    /// `Some(seconds)` converted from 100-nanosecond Media Foundation ticks, or `None`.
    #[must_use]
    pub fn duration_secs(&self) -> Option<f64> {
        self.duration_100ns.map(|d| (d as f64) / 10_000_000.0)
    }

    /// Returns `true` when the stream signals HDR transfer characteristics (HLG or PQ/2084)
    /// or BT.2020 color primaries (typical of iPhone 12+ Dolby Vision `.MOV` recordings).
    #[must_use]
    pub fn is_hdr(&self) -> bool {
        self.primaries == 9 || self.transfer_function == 15 || self.transfer_function == 16
    }

    /// Returns a human-readable label for `MF_MT_VIDEO_PRIMARIES` (e.g., `"BT.709"`, `"BT.2020"`).
    #[must_use]
    pub fn primaries_name(&self) -> &'static str {
        match self.primaries {
            0 => "Unknown",
            2 => "BT.709",
            3 => "BT.470-2 SysM",
            4 => "BT.470-2 SysBG",
            5 => "SMPTE 170M",
            6 => "SMPTE 240M",
            7 => "EBU 3213",
            8 => "SMPTE C",
            9 => "BT.2020",
            _ => "Other",
        }
    }

    /// Returns a human-readable label for `MF_MT_TRANSFER_FUNCTION` (e.g., `"ARIB STD-B67 (HLG)"`).
    #[must_use]
    pub fn transfer_name(&self) -> &'static str {
        match self.transfer_function {
            0 => "Unknown",
            1 => "Linear RGB",
            4 => "Gamma 2.2",
            5 => "BT.709",
            6 => "SMPTE 240M",
            7 => "sRGB",
            8 => "Gamma 2.8",
            15 => "SMPTE ST 2084 (PQ)",
            16 => "ARIB STD-B67 (HLG)",
            _ => "Other",
        }
    }

    /// Returns a human-readable label for `MF_MT_YUV_MATRIX` (e.g., `"BT.709"`, `"BT.2020"`).
    #[must_use]
    pub fn matrix_name(&self) -> &'static str {
        match self.yuv_matrix {
            0 => "Unknown",
            1 => "BT.709",
            2 => "BT.601",
            3 => "SMPTE 240M",
            4 => "BT.2020",
            _ => "Other",
        }
    }

    /// Returns a human-readable label for `MF_MT_VIDEO_NOMINAL_RANGE` (Full vs Limited).
    #[must_use]
    pub fn range_name(&self) -> &'static str {
        match self.nominal_range {
            0 => "Unknown",
            1 => "Full (0-255)",
            2 => "Limited (16-235)",
            3 => "Wide (48-208)",
            _ => "Other",
        }
    }
}

/// Computes upright display dimensions `(width, height)` from coded dimensions and
/// clockwise rotation (`MF_MT_VIDEO_ROTATION`).
///
/// # Arguments
/// * `width` - Coded video frame width in pixels.
/// * `height` - Coded video frame height in pixels.
/// * `rotation_cw_degrees` - Clockwise rotation angle in degrees (`0`, `90`, `180`, `270`).
///
/// # Returns
/// `(height, width)` for 90°/270° rotations, otherwise `(width, height)`.
#[must_use]
pub const fn display_dimensions_cw(width: u32, height: u32, rotation_cw_degrees: u32) -> (u32, u32) {
    match rotation_cw_degrees % 360 {
        90 | 270 => (height, width),
        _ => (width, height),
    }
}

/// Inspects a local `.MOV` / MP4 file using Media Foundation `IMFSourceReader`.
///
/// Reads codec, dimensions, rotation, HDR color attributes, sequence header, and a
/// diagnostic peek at the first few compressed video samples without decoding pixels.
///
/// # Arguments
/// * `path` - Local filesystem path to a `.MOV` or `.MP4` video file.
///
/// # Returns
/// Populated [`MovMetadata`] summary.
///
/// # Errors
/// Returns [`DecodeError::MediaFoundation`], [`DecodeError::InvalidBuffer`], or
/// [`DecodeError::DimensionsExceeded`] if opening or probing the stream fails.
pub fn inspect_mov_file(path: &Path) -> Result<MovMetadata> {
    let _mf = MfSession::startup()?;
    let url = HSTRING::from(path.as_os_str());
    // SAFETY: `MFStartup` is active via `_mf`; `url` is a valid NUL-terminated UTF-16 path.
    let reader = unsafe { MFCreateSourceReaderFromURL(&url, None) }.map_err(|e| {
        DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "MFCreateSourceReaderFromURL",
        }
    })?;
    inspect_source_reader(&reader)
}

/// Inspects a `.MOV` / MP4 COM `IStream` via `MFCreateMFByteStreamOnStream` + `IMFSourceReader`.
///
/// Uses the exact stream entry path required inside Windows' AppContainer / `dllhost.exe`
/// thumbnail surrogate (where filesystem paths are inaccessible and only an `IStream` is given).
///
/// # Arguments
/// * `stream` - Valid COM `IStream` positioned at the start of a `.MOV` / MP4 container.
///
/// # Returns
/// Populated [`MovMetadata`] summary.
///
/// # Errors
/// Returns [`DecodeError::MediaFoundation`], [`DecodeError::InvalidBuffer`], or
/// [`DecodeError::DimensionsExceeded`] if wrapping or inspecting `stream` fails.
pub fn inspect_mov_stream(stream: &IStream) -> Result<MovMetadata> {
    let _mf = MfSession::startup()?;
    // SAFETY: `MFStartup` is active via `_mf`; `stream` is a valid COM `IStream`.
    let byte_stream = unsafe { MFCreateMFByteStreamOnStream(stream) }.map_err(|e| {
        DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "MFCreateMFByteStreamOnStream",
        }
    })?;
    // SAFETY: `byte_stream` is a valid `IMFByteStream` wrapping `stream`.
    let reader = unsafe { MFCreateSourceReaderFromByteStream(&byte_stream, None) }.map_err(|e| {
        DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "MFCreateSourceReaderFromByteStream",
        }
    })?;
    inspect_source_reader(&reader)
}

/// Extracts [`MovMetadata`] from an initialized `IMFSourceReader` without activating a decoder.
fn inspect_source_reader(reader: &IMFSourceReader) -> Result<MovMetadata> {
    // Select only the first video stream so audio/timed-metadata streams are ignored.
    // SAFETY: Standard `IMFSourceReader::SetStreamSelection` calls on a valid reader.
    unsafe {
        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .map_err(|e| DecodeError::MediaFoundation {
                hresult: e.code().0,
                context: "IMFSourceReader::SetStreamSelection(ALL=false)",
            })?;
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .map_err(|e| DecodeError::MediaFoundation {
                hresult: e.code().0,
                context: "IMFSourceReader::SetStreamSelection(FIRST_VIDEO=true)",
            })?;
    }

    // Query optional container duration via `MF_PD_DURATION` (100ns ticks).
    let duration_100ns = read_duration_100ns(reader);

    // Inspect the native compressed video media type (index 0).
    // SAFETY: Valid stream index `MF_SOURCE_READER_FIRST_VIDEO_STREAM`.
    let native_type = unsafe {
        reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
    }
    .map_err(|e| DecodeError::MediaFoundation {
        hresult: e.code().0,
        context: "IMFSourceReader::GetNativeMediaType",
    })?;

    let (coded_width, coded_height) = read_frame_size(&native_type)?;
    if coded_width == 0 || coded_height == 0 {
        return Err(DecodeError::InvalidBuffer(
            "video frame size must be non-zero",
        ));
    }
    if coded_width > MAX_IMAGE_EDGE || coded_height > MAX_IMAGE_EDGE {
        return Err(DecodeError::DimensionsExceeded {
            width: coded_width,
            height: coded_height,
            max_edge: MAX_IMAGE_EDGE,
        });
    }

    // SAFETY: Reading standard GUID and UINT32 attributes from a valid `IMFMediaType`.
    let subtype = unsafe { native_type.GetGUID(&MF_MT_SUBTYPE) }.map_err(|e| {
        DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "IMFMediaType::GetGUID(MF_MT_SUBTYPE)",
        }
    })?;
    let rotation_cw_degrees = unsafe { native_type.GetUINT32(&MF_MT_VIDEO_ROTATION) }.unwrap_or(0);
    let primaries = unsafe { native_type.GetUINT32(&MF_MT_VIDEO_PRIMARIES) }.unwrap_or(0);
    let transfer_function =
        unsafe { native_type.GetUINT32(&MF_MT_TRANSFER_FUNCTION) }.unwrap_or(0);
    let yuv_matrix = unsafe { native_type.GetUINT32(&MF_MT_YUV_MATRIX) }.unwrap_or(0);
    let nominal_range = unsafe { native_type.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE) }.unwrap_or(0);

    let (sequence_header_len, sequence_header_head) = read_sequence_header(&native_type);
    let (display_width, display_height) =
        display_dimensions_cw(coded_width, coded_height, rotation_cw_degrees);

    // Peek at the first few raw compressed video samples (without triggering any decoder MFT).
    let first_samples = probe_compressed_samples(reader, MAX_PROBED_SAMPLES);

    Ok(MovMetadata {
        duration_100ns,
        codec: VideoCodec::from_guid(subtype),
        coded_width,
        coded_height,
        rotation_cw_degrees,
        display_width,
        display_height,
        primaries,
        transfer_function,
        yuv_matrix,
        nominal_range,
        sequence_header_len,
        sequence_header_head,
        first_samples,
    })
}

/// Queries the optional `MF_PD_DURATION` presentation attribute (in 100-nanosecond ticks).
fn read_duration_100ns(reader: &IMFSourceReader) -> Option<u64> {
    // SAFETY: Querying optional `MF_PD_DURATION` on the media source (`0xFFFFFFFF`).
    let prop = unsafe {
        reader.GetPresentationAttribute(
            windows::Win32::Media::MediaFoundation::MF_SOURCE_READER_MEDIASOURCE.0 as u32,
            &MF_PD_DURATION,
        )
    }
    .ok()?;
    u64::try_from(&prop).ok()
}

/// Reads and unpacks `MF_MT_FRAME_SIZE` from `mt` into `(width, height)`.
fn read_frame_size(mt: &IMFMediaType) -> Result<(u32, u32)> {
    // SAFETY: Reading standard `MF_MT_FRAME_SIZE` attribute on a valid `IMFMediaType`.
    let packed = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.map_err(|e| {
        DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "IMFMediaType::GetUINT64(MF_MT_FRAME_SIZE)",
        }
    })?;
    Ok(unpack_frame_size(packed))
}

/// Reads the length and up to 16 leading bytes of `MF_MT_MPEG_SEQUENCE_HEADER` for diagnostics.
fn read_sequence_header(mt: &IMFMediaType) -> (usize, Vec<u8>) {
    match read_sequence_header_full(mt) {
        Some(buf) => {
            let len = buf.len();
            let head = buf.get(..len.min(16)).unwrap_or_default().to_vec();
            (len, head)
        }
        None => (0, Vec::new()),
    }
}

/// Reads the full out-of-band `MF_MT_MPEG_SEQUENCE_HEADER` blob (capped at 64 KiB), if present.
///
/// Media Foundation's MP4/MOV demuxer stores Annex-B VPS/SPS/PPS here when keyframes
/// do not carry inline parameter sets.
fn read_sequence_header_full(mt: &IMFMediaType) -> Option<Vec<u8>> {
    // SAFETY: Optional blob size query on a valid `IMFMediaType`.
    let blob_len = unsafe { mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }.ok()?;
    let len_usize = usize::try_from(blob_len).ok()?;
    if len_usize == 0 || len_usize > 65_536 {
        return None;
    }
    let mut buf = vec![0u8; len_usize];
    // SAFETY: `buf` is sized exactly to `blob_len`.
    unsafe { mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None) }.ok()?;
    Some(buf)
}

/// Decodes a single upright, color-accurate `.MOV` / MP4 thumbnail fitting inside
/// `max_edge x max_edge` from a local file path.
///
/// Automatically selects the fast HEVC MFT path or the RGB32 fallback, tone-maps
/// HLG/PQ HDR clips to sRGB, skips near-black fade-in frame 0 when possible, and
/// rotates the thumbnail upright per `MF_MT_VIDEO_ROTATION`.
///
/// # Arguments
/// * `path` - Local filesystem path to the `.MOV` or `.MP4` video.
/// * `max_edge` - Maximum thumbnail edge in pixels (`0` preserves full coded resolution).
///
/// # Returns
/// Upright, aspect-ratio-preserving 32-bit [`BgraImage`].
///
/// # Errors
/// Returns [`DecodeError::MediaFoundation`], [`DecodeError::NoHevcMftFound`],
/// [`DecodeError::DimensionsExceeded`], or [`DecodeError::InvalidBuffer`].
pub fn decode_mov_thumbnail_file(path: &Path, max_edge: u32) -> Result<BgraImage> {
    let mf = MfSession::startup()?;
    let url = HSTRING::from(path.as_os_str());
    // SAFETY: `MFStartup` is active via `mf`; `url` is a valid NUL-terminated UTF-16 path.
    let reader = unsafe { MFCreateSourceReaderFromURL(&url, None) }.map_err(|e| {
        DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "MFCreateSourceReaderFromURL",
        }
    })?;
    decode_mov_thumbnail_from_reader(&mf, &reader, MovSource::Url(&url), max_edge)
}

/// Decodes a single upright, color-accurate `.MOV` / MP4 thumbnail fitting inside
/// `max_edge x max_edge` from a COM `IStream` (AppContainer / `dllhost.exe` safe).
///
/// Called directly by `shell-ext`'s `MovThumbnailProvider` (`IThumbnailProvider`).
///
/// # Arguments
/// * `stream` - Valid COM `IStream` containing `.MOV` / MP4 bytes.
/// * `max_edge` - Maximum thumbnail edge in pixels (Explorer's `cx` parameter).
///
/// # Returns
/// Upright, aspect-ratio-preserving 32-bit [`BgraImage`].
///
/// # Errors
/// Same failure modes as [`decode_mov_thumbnail_file`].
pub fn decode_mov_thumbnail_stream(stream: &IStream, max_edge: u32) -> Result<BgraImage> {
    let mf = MfSession::startup()?;
    // SAFETY: `MFStartup` is active via `mf`; `stream` is a valid COM `IStream`.
    let byte_stream = unsafe { MFCreateMFByteStreamOnStream(stream) }.map_err(|e| {
        DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "MFCreateMFByteStreamOnStream",
        }
    })?;
    // SAFETY: `byte_stream` wraps `stream`.
    let reader = unsafe { MFCreateSourceReaderFromByteStream(&byte_stream, None) }.map_err(|e| {
        DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "MFCreateSourceReaderFromByteStream",
        }
    })?;
    decode_mov_thumbnail_from_reader(&mf, &reader, MovSource::ByteStream(&byte_stream), max_edge)
}

/// Backing input source retained so the RGB32 fallback can recreate a reader with
/// `MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING` enabled.
enum MovSource<'a> {
    Url(&'a HSTRING),
    ByteStream(&'a IMFByteStream),
}

/// Deselects all streams (audio, timed metadata, etc.) and enables only the first video stream.
fn select_only_first_video(reader: &IMFSourceReader) -> Result<()> {
    // SAFETY: Valid `IMFSourceReader` stream selection calls.
    unsafe {
        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .map_err(|e| DecodeError::MediaFoundation {
                hresult: e.code().0,
                context: "IMFSourceReader::SetStreamSelection(ALL=false)",
            })?;
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .map_err(|e| DecodeError::MediaFoundation {
                hresult: e.code().0,
                context: "IMFSourceReader::SetStreamSelection(FIRST_VIDEO=true)",
            })?;
    }
    Ok(())
}

/// Maps Media Foundation color attribute enums (`primaries`, `transfer_function`,
/// `yuv_matrix`, `nominal_range`) to our [`ColorMatrix`] and [`HdrTransfer`] settings.
fn select_color_settings(
    primaries: u32,
    transfer_function: u32,
    yuv_matrix: u32,
    nominal_range: u32,
) -> (ColorMatrix, HdrTransfer) {
    let is_full_range = nominal_range == 1;
    let matrix = match yuv_matrix {
        4 => ColorMatrix::Bt2020Limited,
        2 => {
            if is_full_range {
                ColorMatrix::Bt601Full
            } else {
                ColorMatrix::Bt601Limited
            }
        }
        1 => {
            if is_full_range {
                ColorMatrix::Bt709Full
            } else {
                ColorMatrix::Bt709Limited
            }
        }
        // Unknown matrix: BT.2020 if BT.2020 primaries, else BT.709 (standard HD iPhone video).
        _ if primaries == 9 => ColorMatrix::Bt2020Limited,
        _ if is_full_range => ColorMatrix::Bt709Full,
        _ => ColorMatrix::Bt709Limited,
    };

    let hdr = match transfer_function {
        16 => HdrTransfer::Hlg,
        15 => HdrTransfer::Pq,
        _ => HdrTransfer::Sdr,
    };

    (matrix, hdr)
}

/// Dispatches a `.MOV` / MP4 `IMFSourceReader` to either the fast HEVC MFT path or
/// the universal RGB32 fallback, then applies clockwise `MF_MT_VIDEO_ROTATION`.
fn decode_mov_thumbnail_from_reader(
    mf: &MfSession,
    reader: &IMFSourceReader,
    source: MovSource<'_>,
    max_edge: u32,
) -> Result<BgraImage> {
    select_only_first_video(reader)?;
    let duration_100ns = read_duration_100ns(reader);

    // SAFETY: Query native compressed video stream metadata.
    let native_type = unsafe {
        reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
    }
    .map_err(|e| DecodeError::MediaFoundation {
        hresult: e.code().0,
        context: "IMFSourceReader::GetNativeMediaType",
    })?;

    let (coded_width, coded_height) = read_frame_size(&native_type)?;
    if coded_width == 0 || coded_height == 0 {
        return Err(DecodeError::InvalidBuffer(
            "video frame size must be non-zero",
        ));
    }
    if coded_width > MAX_IMAGE_EDGE || coded_height > MAX_IMAGE_EDGE {
        return Err(DecodeError::DimensionsExceeded {
            width: coded_width,
            height: coded_height,
            max_edge: MAX_IMAGE_EDGE,
        });
    }

    // SAFETY: Reading standard media type attributes on a valid `IMFMediaType`.
    let subtype = unsafe { native_type.GetGUID(&MF_MT_SUBTYPE) }.map_err(|e| {
        DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "IMFMediaType::GetGUID(MF_MT_SUBTYPE)",
        }
    })?;
    let rotation_cw = unsafe { native_type.GetUINT32(&MF_MT_VIDEO_ROTATION) }.unwrap_or(0);
    let primaries = unsafe { native_type.GetUINT32(&MF_MT_VIDEO_PRIMARIES) }.unwrap_or(0);
    let transfer = unsafe { native_type.GetUINT32(&MF_MT_TRANSFER_FUNCTION) }.unwrap_or(0);
    let yuv_matrix = unsafe { native_type.GetUINT32(&MF_MT_YUV_MATRIX) }.unwrap_or(0);
    let nominal_range = unsafe { native_type.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE) }.unwrap_or(0);
    let codec = VideoCodec::from_guid(subtype);

    let img = match codec {
        VideoCodec::Hevc | VideoCodec::HevcEs => {
            let seq_hdr = read_sequence_header_full(&native_type);
            let (matrix, hdr) = select_color_settings(primaries, transfer, yuv_matrix, nominal_range);
            decode_hevc_mov_fast(
                mf,
                reader,
                coded_width,
                coded_height,
                duration_100ns,
                seq_hdr.as_deref(),
                matrix,
                hdr,
                max_edge,
            )?
        }
        VideoCodec::H264 | VideoCodec::Other(_) => {
            decode_mov_via_rgb32_reader(source, duration_100ns, max_edge)?
        }
    };

    rotate_bgra_cw(img, rotation_cw)
}

/// Fast thumbnail path for HEVC `.MOV` videos: reads one compressed keyframe, decodes
/// and downscales it directly on [`HevcMft`], and retries at 10% duration if frame 0 is black.
#[allow(clippy::too_many_arguments)]
fn decode_hevc_mov_fast(
    mf: &MfSession,
    reader: &IMFSourceReader,
    coded_width: u32,
    coded_height: u32,
    duration_100ns: Option<u64>,
    seq_hdr: Option<&[u8]>,
    matrix: ColorMatrix,
    hdr: HdrTransfer,
    max_edge: u32,
) -> Result<BgraImage> {
    let first_key = read_next_keyframe_bytes(reader)?;
    let packet0 = build_annex_b_packet(seq_hdr, &first_key);

    let mut mft = HevcMft::create(mf, coded_width, coded_height)?;
    let (first_img, mean_luma) = mft.decode_annex_b_scaled(&packet0, matrix, hdr, max_edge)?;

    // Only seek into the video if frame 0 is solid black (fade-in) and the clip is >= 1.5s.
    if mean_luma < NEAR_BLACK_LUMA_THRESHOLD
        && let Some(dur) = duration_100ns
        && dur >= MIN_DURATION_FOR_SEEK_100NS
    {
        let seek_pos = i64::try_from(dur / 10).unwrap_or(0);
        let pos_var = PROPVARIANT::from(seek_pos);
        // SAFETY: Valid `GUID_NULL` time format and `VT_I8` position in 100ns ticks.
        if unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &pos_var) }.is_ok()
            && let Ok(key2) = read_next_keyframe_bytes(reader)
        {
            let packet2 = build_annex_b_packet(seq_hdr, &key2);
            if let Ok((img2, _)) = mft.decode_annex_b_scaled(&packet2, matrix, hdr, max_edge) {
                return Ok(img2);
            }
        }
    }

    Ok(first_img)
}

/// Scans up to `MAX_KEYFRAME_SCAN` compressed samples from `reader` and returns the
/// first `CleanPoint` keyframe payload (or the first non-empty sample as fallback).
fn read_next_keyframe_bytes(reader: &IMFSourceReader) -> Result<Vec<u8>> {
    let mut fallback: Option<Vec<u8>> = None;

    for _ in 0..MAX_KEYFRAME_SCAN {
        let mut flags: u32 = 0;
        let mut sample = None;
        // SAFETY: Valid out-pointers for `ReadSample` on `MF_SOURCE_READER_FIRST_VIDEO_STREAM`.
        unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample),
            )
        }
        .map_err(|e| DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "IMFSourceReader::ReadSample(compressed)",
        })?;

        if let Some(sample) = sample {
            // SAFETY: Querying clean-point attribute and flattening sample buffer.
            let is_clean_point =
                unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
            let bytes = copy_sample_bytes(&sample)?;
            if !bytes.is_empty() {
                if is_clean_point {
                    return Ok(bytes);
                }
                if fallback.is_none() {
                    fallback = Some(bytes);
                }
            }
        }

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
    }

    fallback.ok_or(DecodeError::InvalidBuffer(
        "video stream contained no readable compressed video samples",
    ))
}

/// Copies a Media Foundation `IMFSample`'s bytes into an owned `Vec<u8>`, enforcing
/// `MAX_COMPRESSED_SAMPLE_BYTES` and guaranteeing `Lock`/`Unlock` pairing.
fn copy_sample_bytes(sample: &windows::Win32::Media::MediaFoundation::IMFSample) -> Result<Vec<u8>> {
    // SAFETY: Flattens sample into a single contiguous buffer.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| {
        DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "IMFSample::ConvertToContiguousBuffer(compressed)",
        }
    })?;
    let mut ptr_raw: *mut u8 = ptr::null_mut();
    let mut max_len: u32 = 0;
    let mut cur_len: u32 = 0;
    // SAFETY: Lock/Unlock strictly balanced below.
    unsafe { buffer.Lock(&mut ptr_raw, Some(&mut max_len), Some(&mut cur_len)) }.map_err(|e| {
        DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "IMFMediaBuffer::Lock(compressed)",
        }
    })?;

    let result = if ptr_raw.is_null() {
        Err(DecodeError::InvalidBuffer(
            "compressed sample Lock returned null",
        ))
    } else {
        let len = usize::try_from(cur_len)
            .unwrap_or(0)
            .min(usize::try_from(max_len).unwrap_or(0));
        if len > MAX_COMPRESSED_SAMPLE_BYTES {
            Err(DecodeError::InvalidBuffer(
                "compressed video sample exceeds 32 MiB safety limit",
            ))
        } else {
            // SAFETY: `ptr_raw` is valid for `len` bytes while locked.
            Ok(unsafe { std::slice::from_raw_parts(ptr_raw, len) }.to_vec())
        }
    };

    // SAFETY: Paired 1-for-1 with `buffer.Lock`.
    unsafe {
        let _ = buffer.Unlock();
    }
    result
}

/// Ensures an Annex-B keyframe sample is prefixed with VPS/SPS/PPS if it doesn't
/// already start with an Annex-B VPS (`0x40`) or SPS (`0x42`) NAL unit.
fn build_annex_b_packet(seq_hdr: Option<&[u8]>, sample: &[u8]) -> Vec<u8> {
    let starts_with_param_set = matches!(
        sample.get(..5),
        Some([0, 0, 0, 1, b]) if ((*b >> 1) & 0x3F) == 32 || ((*b >> 1) & 0x3F) == 33
    ) || matches!(
        sample.get(..4),
        Some([0, 0, 1, b]) if ((*b >> 1) & 0x3F) == 32 || ((*b >> 1) & 0x3F) == 33
    );

    if starts_with_param_set {
        return sample.to_vec();
    }

    match seq_hdr {
        Some(hdr) if hdr.starts_with(&[0, 0, 0, 1]) || hdr.starts_with(&[0, 0, 1]) => {
            let mut out = Vec::with_capacity(hdr.len().saturating_add(sample.len()));
            out.extend_from_slice(hdr);
            out.extend_from_slice(sample);
            out
        }
        _ => sample.to_vec(),
    }
}

/// Fallback path for H.264 / non-HEVC `.MOV` clips using Windows' built-in
/// Media Foundation hardware decoder + Advanced Video Processing (`MFVideoFormat_RGB32`).
fn decode_mov_via_rgb32_reader(
    source: MovSource<'_>,
    duration_100ns: Option<u64>,
    max_edge: u32,
) -> Result<BgraImage> {
    // SAFETY: Enable MF Advanced Video Processing so MF converts & tone-maps into RGB32.
    let attrs: IMFAttributes = unsafe {
        let mut a: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut a, 1).map_err(|e| DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "MFCreateAttributes(RGB32 reader)",
        })?;
        let a = a.ok_or(DecodeError::InvalidBuffer("MFCreateAttributes returned null"))?;
        a.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
            .map_err(|e| DecodeError::MediaFoundation {
                hresult: e.code().0,
                context: "IMFAttributes::SetUINT32(ENABLE_ADVANCED_VIDEO_PROCESSING)",
            })?;
        a
    };

    let reader = match source {
        MovSource::Url(url) => {
            // SAFETY: Valid URL and attributes.
            unsafe { MFCreateSourceReaderFromURL(url, &attrs) }.map_err(|e| {
                DecodeError::MediaFoundation {
                    hresult: e.code().0,
                    context: "MFCreateSourceReaderFromURL(RGB32)",
                }
            })?
        }
        MovSource::ByteStream(bs) => {
            // SAFETY: Valid `IMFByteStream` and attributes.
            unsafe { MFCreateSourceReaderFromByteStream(bs, &attrs) }.map_err(|e| {
                DecodeError::MediaFoundation {
                    hresult: e.code().0,
                    context: "MFCreateSourceReaderFromByteStream(RGB32)",
                }
            })?
        }
    };

    select_only_first_video(&reader)?;

    // Request uncompressed 32-bit RGB32 (BGRA layout, alpha byte undefined -> forced to 255).
    // SAFETY: Standard media type setup and `SetCurrentMediaType`.
    unsafe {
        let out_type = MFCreateMediaType().map_err(|e| DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "MFCreateMediaType(RGB32)",
        })?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| DecodeError::MediaFoundation {
                hresult: e.code().0,
                context: "SetGUID(MAJOR_TYPE)",
            })?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|e| DecodeError::MediaFoundation {
                hresult: e.code().0,
                context: "SetGUID(RGB32)",
            })?;
        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &out_type,
            )
            .map_err(|e| DecodeError::MediaFoundation {
                hresult: e.code().0,
                context: "IMFSourceReader::SetCurrentMediaType(RGB32)",
            })?;
    }

    let first = read_one_rgb32_frame(&reader)?;
    let (img, mean_luma) = first;

    let final_img = if mean_luma < NEAR_BLACK_LUMA_THRESHOLD
        && let Some(dur) = duration_100ns
        && dur >= MIN_DURATION_FOR_SEEK_100NS
    {
        let seek_pos = i64::try_from(dur / 10).unwrap_or(0);
        let pos_var = PROPVARIANT::from(seek_pos);
        // SAFETY: Valid seek to 10% duration.
        if unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &pos_var) }.is_ok()
            && let Ok((img2, _)) = read_one_rgb32_frame(&reader)
        {
            img2
        } else {
            img
        }
    } else {
        img
    };

    if max_edge > 0 {
        scale_to_fit(final_img, max_edge)
    } else {
        Ok(final_img)
    }
}

/// Reads one uncompressed `MFVideoFormat_RGB32` video frame from `reader` and converts
/// it into a top-down [`BgraImage`] along with its estimated mean luma (`0..=255`).
fn read_one_rgb32_frame(reader: &IMFSourceReader) -> Result<(BgraImage, u8)> {
    for _ in 0..32 {
        let mut flags: u32 = 0;
        let mut sample = None;
        // SAFETY: Valid `ReadSample` call on `MF_SOURCE_READER_FIRST_VIDEO_STREAM`.
        unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample),
            )
        }
        .map_err(|e| DecodeError::MediaFoundation {
            hresult: e.code().0,
            context: "IMFSourceReader::ReadSample(RGB32)",
        })?;

        if let Some(sample) = sample {
            // SAFETY: Query actual current media type after any stream format tick.
            let cur_type = unsafe {
                reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            }
            .map_err(|e| DecodeError::MediaFoundation {
                hresult: e.code().0,
                context: "IMFSourceReader::GetCurrentMediaType(RGB32)",
            })?;
            let (width, height) = read_frame_size(&cur_type)?;
            if width == 0 || height == 0 || width > MAX_IMAGE_EDGE || height > MAX_IMAGE_EDGE {
                return Err(DecodeError::DimensionsExceeded {
                    width,
                    height,
                    max_edge: MAX_IMAGE_EDGE,
                });
            }
            // SAFETY: Optional stride attribute (may be negative for bottom-up RGB32).
            let raw_stride = unsafe { cur_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                .map(|v| v as i32)
                .unwrap_or_else(|_| (width.saturating_mul(4)) as i32);

            return extract_rgb32_sample(&sample, width, height, raw_stride);
        }

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
    }

    Err(DecodeError::InvalidBuffer(
        "RGB32 source reader reached end-of-stream without producing a video frame",
    ))
}

/// Extracts a top-down [`BgraImage`] and sparse mean luma from an uncompressed RGB32
/// `IMFSample`, flipping rows if `raw_stride < 0` (bottom-up DIB) and forcing alpha to `255`.
fn extract_rgb32_sample(
    sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    width: u32,
    height: u32,
    raw_stride: i32,
) -> Result<(BgraImage, u8)> {
    let bytes = copy_sample_bytes(sample)?;
    let w = usize::try_from(width).map_err(|_| DecodeError::InvalidBuffer("width overflow"))?;
    let h = usize::try_from(height).map_err(|_| DecodeError::InvalidBuffer("height overflow"))?;
    let row_bytes = w
        .checked_mul(4)
        .ok_or(DecodeError::InvalidBuffer("RGB32 row bytes overflow"))?;
    let abs_stride = usize::try_from(raw_stride.unsigned_abs())
        .map_err(|_| DecodeError::InvalidBuffer("stride overflow"))?
        .max(row_bytes);
    let bottom_up = raw_stride < 0;

    let out_len = row_bytes
        .checked_mul(h)
        .ok_or(DecodeError::InvalidBuffer("BGRA output size overflow"))?;
    let mut pixels = vec![0u8; out_len];

    let mut luma_sum: u64 = 0;
    let mut luma_count: u64 = 0;

    for y in 0..h {
        let src_row_idx = if bottom_up {
            h.saturating_sub(1).saturating_sub(y)
        } else {
            y
        };
        let src_start = src_row_idx.saturating_mul(abs_stride);
        let src_end = src_start.saturating_add(row_bytes);
        let dst_start = y.saturating_mul(row_bytes);
        let dst_end = dst_start.saturating_add(row_bytes);

        let src_row = bytes
            .get(src_start..src_end)
            .ok_or(DecodeError::InvalidBuffer("RGB32 sample shorter than frame"))?;
        let dst_row = pixels
            .get_mut(dst_start..dst_end)
            .ok_or(DecodeError::InvalidBuffer("BGRA destination slice overflow"))?;

        let (src_px, _) = src_row.as_chunks::<4>();
        let (dst_px, _) = dst_row.as_chunks_mut::<4>();
        for (dst, &[b, g, r, _]) in dst_px.iter_mut().zip(src_px.iter()) {
            *dst = [b, g, r, 255];
        }

        if y % 16 == 0 {
            for px in src_px.iter().step_by(16) {
                let y_est =
                    (u64::from(px[2]) * 77 + u64::from(px[1]) * 150 + u64::from(px[0]) * 29) >> 8;
                luma_sum = luma_sum.saturating_add(y_est);
                luma_count = luma_count.saturating_add(1);
            }
        }
    }

    let mean_luma = luma_sum.checked_div(luma_count).unwrap_or(128).min(255) as u8;
    let img = BgraImage::try_new(width, height, pixels)?;
    Ok((img, mean_luma))
}

/// Peeks at up to `max_samples` leading raw compressed video samples for [`MovMetadata`].
fn probe_compressed_samples(reader: &IMFSourceReader, max_samples: usize) -> Vec<MovSampleProbe> {
    let mut out = Vec::new();
    for idx in 0..max_samples {
        let mut flags: u32 = 0;
        let mut timestamp: i64 = 0;
        let mut sample = None;
        // SAFETY: Valid out-pointers for `ReadSample` on `MF_SOURCE_READER_FIRST_VIDEO_STREAM`.
        let hr = unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                Some(&mut timestamp),
                Some(&mut sample),
            )
        };
        if hr.is_err() {
            break;
        }
        if let Some(sample) = sample {
            // SAFETY: Reading optional clean-point flag and buffer bytes on a valid `IMFSample`.
            let is_clean_point =
                unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
            let (byte_len, head_bytes) = unsafe { sample.ConvertToContiguousBuffer() }
                .ok()
                .map(|buf| read_buffer_head(&buf, 16))
                .unwrap_or((0, Vec::new()));
            out.push(MovSampleProbe {
                index: idx,
                timestamp_100ns: timestamp,
                byte_len,
                is_clean_point,
                head_bytes,
            });
        }
        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
    }
    out
}

/// Locks `buffer`, copies up to `max_head` leading bytes for hex diagnostics, and unlocks.
///
/// # Returns
/// Tuple `(total_current_len, head_bytes)`.
fn read_buffer_head(buffer: &IMFMediaBuffer, max_head: usize) -> (usize, Vec<u8>) {
    let mut ptr_raw: *mut u8 = ptr::null_mut();
    let mut max_len: u32 = 0;
    let mut cur_len: u32 = 0;
    // SAFETY: Lock/Unlock are strictly balanced below.
    if unsafe { buffer.Lock(&mut ptr_raw, Some(&mut max_len), Some(&mut cur_len)) }.is_err() {
        return (0, Vec::new());
    }
    let result = if ptr_raw.is_null() {
        (0, Vec::new())
    } else {
        let len = usize::try_from(cur_len)
            .unwrap_or(0)
            .min(usize::try_from(max_len).unwrap_or(0));
        let head_len = len.min(max_head);
        // SAFETY: `ptr_raw` is valid for at least `head_len` bytes while locked.
        let head = unsafe { std::slice::from_raw_parts(ptr_raw, head_len) }.to_vec();
        (len, head)
    };
    // SAFETY: Paired 1-for-1 with `buffer.Lock` above.
    unsafe {
        let _ = buffer.Unlock();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_dimensions_swap_only_on_quarter_turns() {
        assert_eq!(display_dimensions_cw(1920, 1080, 0), (1920, 1080));
        assert_eq!(display_dimensions_cw(1920, 1080, 90), (1080, 1920));
        assert_eq!(display_dimensions_cw(1920, 1080, 180), (1920, 1080));
        assert_eq!(display_dimensions_cw(1920, 1080, 270), (1080, 1920));
    }
}
