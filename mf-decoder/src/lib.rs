//! Windows Media Foundation decoding and pixel-processing pipeline.
//!
//! This crate is the middle stage of the thumbnail pipeline: it takes parsed
//! `.HEIC` metadata/streams from `heif-parser` (or `.MOV`/MP4 video streams) and
//! produces upright, tightly packed 32-bit [`BgraImage`] buffers ready for
//! `shell-ext` (Windows Explorer thumbnails & WIC) or `cli-harness` (PNG dumps).
//!
//! # Module Overview
//! - [`mft`]: RAII COM/Media Foundation session management (`MfSession`) and HEVC
//!   `IMFTransform` discovery/negotiation (`HevcMft`).
//! - [`decode`]: Single-frame Annex-B HEVC decoding and fast embedded `.HEIC` thumbnail decoding.
//! - [`stitch`]: Multi-threaded `.HEIC` `grid` tile decoder, clipped blitter, and orientation pipeline.
//! - [`color`]: Pure-Rust NV12 -> BGRA color conversion (BT.601/709/2020 + HLG/PQ HDR tone-mapping),
//!   cache-tiled rotation/mirroring, cropping, and bilinear/direct downscaling.
//! - [`mov`]: `.MOV`/MP4 video inspection and thumbnail extraction via `IMFSourceReader`
//!   (both local files and AppContainer-safe COM `IStream`s).
//!
//! Zero Shell/WIC dependencies live in this crate so it can be tested directly from
//! unit tests and the CLI without registering a COM DLL.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
    )
)]

use std::fmt;

/// Pure-Rust NV12-to-BGRA conversion, HDR tone-mapping, cropping, scaling, and orientation transforms.
pub mod color;
/// Single-frame Annex-B HEVC decoding via `IMFTransform` and embedded `.HEIC` thumbnail extraction.
pub mod decode;
/// RAII COM / Media Foundation session guards and HEVC decoder MFT lifecycle management.
pub mod mft;
/// `.MOV` / MP4 metadata inspection and video thumbnail extraction via `IMFSourceReader`.
pub mod mov;
/// Parallel `.HEIC` `grid` tile decoder and canvas stitcher.
pub mod stitch;

pub use color::{
    ColorMatrix, HdrTransfer, apply_transforms, crop_bgra, estimate_nv12_mean_luma, mirror_bgra,
    nv12_to_bgra, nv12_to_bgra_scaled, rotate_bgra, rotate_bgra_cw, scale_to_fit,
};
pub use decode::{decode_heic_thumbnail, decode_heic_thumbnail_from_parsed};
pub use mft::{
    DEFAULT_PROBE_HEIGHT, DEFAULT_PROBE_WIDTH, HevcMft, MfSession, MftProbeReport, pack_frame_size,
    probe_hevc_mft,
};
pub use mov::{
    MovMetadata, MovSampleProbe, VideoCodec, decode_mov_thumbnail_file,
    decode_mov_thumbnail_stream, display_dimensions_cw, inspect_mov_file, inspect_mov_stream,
};
pub use stitch::{decode_heic_full, decode_heic_full_from_parsed};

/// Hard upper bound on either image dimension to prevent OOM denial-of-service
/// from malformed container headers (`16384 x 16384 x 4` bytes = 1 GiB max).
pub const MAX_IMAGE_EDGE: u32 = 16_384;

/// Convenience result alias for `mf-decoder` operations (`std::result::Result<T, DecodeError>`).
pub type Result<T> = std::result::Result<T, DecodeError>;

/// Errors produced by the Media Foundation decoding and pixel-processing pipeline.
///
/// Implements `From<heif_parser::HeifError>` so `?` automatically lifts container
/// parsing errors into [`DecodeError::Heif`].
#[derive(Debug)]
pub enum DecodeError {
    /// Container parsing failed in `heif-parser`.
    Heif(heif_parser::HeifError),
    /// A Windows Media Foundation or COM call returned a failure `HRESULT`.
    MediaFoundation {
        /// Raw Win32/COM `HRESULT` error code (formatted as hex `0x8007...` in `Display`).
        hresult: i32,
        /// Static API/operation name identifying which call failed.
        context: &'static str,
    },
    /// Decoded or declared dimensions exceed [`MAX_IMAGE_EDGE`] or overflow `usize`.
    DimensionsExceeded {
        /// Offending width in pixels.
        width: u32,
        /// Offending height in pixels.
        height: u32,
        /// Allowed maximum pixels per edge ([`MAX_IMAGE_EDGE`]).
        max_edge: u32,
    },
    /// Pixel buffer size, stride, or sample contract did not match expected image geometry.
    InvalidBuffer(&'static str),
    /// No HEVC -> NV12 decoder MFT is registered on this machine (e.g., Windows HEVC
    /// Video Extensions missing and no hardware HEVC MFT present).
    NoHevcMftFound {
        /// Total HEVC decoder MFTs found regardless of output pixel format.
        any_output_count: usize,
    },
    /// Requested codec feature or format is not yet implemented or unsupported.
    Unsupported(&'static str),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Heif(err) => write!(f, "HEIF container error: {err}"),
            Self::MediaFoundation { hresult, context } => {
                write!(
                    f,
                    "Media Foundation call '{context}' failed with HRESULT 0x{:08X}",
                    *hresult as u32
                )
            }
            Self::DimensionsExceeded {
                width,
                height,
                max_edge,
            } => write!(
                f,
                "image dimensions {width}x{height} exceed safety limit of {max_edge}px per edge"
            ),
            Self::InvalidBuffer(reason) => write!(f, "invalid pixel buffer: {reason}"),
            Self::NoHevcMftFound { any_output_count } => write!(
                f,
                "no registered HEVC->NV12 Media Foundation decoder MFT found (HEVC MFTs with any output: {any_output_count})"
            ),
            Self::Unsupported(detail) => write!(f, "unsupported decode operation: {detail}"),
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Heif(err) => Some(err),
            Self::MediaFoundation { .. }
            | Self::DimensionsExceeded { .. }
            | Self::InvalidBuffer(_)
            | Self::NoHevcMftFound { .. }
            | Self::Unsupported(_) => None,
        }
    }
}

impl From<heif_parser::HeifError> for DecodeError {
    fn from(err: heif_parser::HeifError) -> Self {
        Self::Heif(err)
    }
}

/// Top-down, tightly packed 32-bit BGRA image (`4` bytes per pixel: `[B, G, R, A]`).
///
/// Fields are private so every instance is guaranteed (via [`BgraImage::try_new`])
/// to have non-zero dimensions within [`MAX_IMAGE_EDGE`] and `pixels.len() == width * height * 4`.
/// This layout matches Windows WIC's `GUID_WICPixelFormat32bppBGRA` and GDI top-down
/// DIB sections, allowing `shell-ext` to copy rows directly without channel swizzling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgraImage {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl BgraImage {
    /// Constructs a validated [`BgraImage`], checking dimension caps and exact buffer length.
    ///
    /// Takes ownership of `pixels` (`Vec<u8>`) by move — zero copying occurs.
    ///
    /// # Arguments
    /// * `width` - Image width in pixels (`1..=MAX_IMAGE_EDGE`).
    /// * `height` - Image height in pixels (`1..=MAX_IMAGE_EDGE`).
    /// * `pixels` - Owned top-down BGRA byte buffer of length `width * height * 4`.
    ///
    /// # Returns
    /// A validated [`BgraImage`].
    ///
    /// # Errors
    /// * [`DecodeError::InvalidBuffer`] if `width == 0`, `height == 0`, or `pixels.len()` mismatches.
    /// * [`DecodeError::DimensionsExceeded`] if either edge exceeds [`MAX_IMAGE_EDGE`] or overflows `usize`.
    pub fn try_new(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(DecodeError::InvalidBuffer(
                "image width and height must be non-zero",
            ));
        }
        if width > MAX_IMAGE_EDGE || height > MAX_IMAGE_EDGE {
            return Err(DecodeError::DimensionsExceeded {
                width,
                height,
                max_edge: MAX_IMAGE_EDGE,
            });
        }

        let expected_bytes = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .and_then(|px| px.checked_mul(4))
            .ok_or(DecodeError::DimensionsExceeded {
                width,
                height,
                max_edge: MAX_IMAGE_EDGE,
            })?;

        if pixels.len() != expected_bytes {
            return Err(DecodeError::InvalidBuffer(
                "BGRA buffer length does not match width * height * 4",
            ));
        }

        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    /// Returns the image width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Returns the image height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Returns the tightly packed row stride in bytes (`width * 4`).
    #[must_use]
    pub fn stride(&self) -> u32 {
        // Safe because `width <= MAX_IMAGE_EDGE` (16_384 * 4 = 65_536 < u32::MAX).
        self.width.saturating_mul(4)
    }

    /// Returns a read-only slice of the tightly packed top-down BGRA pixel bytes.
    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_image_accepts_valid_buffer() {
        let img = BgraImage::try_new(2, 3, vec![0u8; 2 * 3 * 4]).unwrap();
        assert_eq!(img.width(), 2);
        assert_eq!(img.height(), 3);
        assert_eq!(img.stride(), 8);
        assert_eq!(img.pixels().len(), 24);
    }

    #[test]
    fn bgra_image_rejects_oversized_dimensions() {
        let err = BgraImage::try_new(MAX_IMAGE_EDGE + 1, 1, Vec::new()).unwrap_err();
        assert!(matches!(err, DecodeError::DimensionsExceeded { .. }));
    }

    #[test]
    fn bgra_image_rejects_mismatched_buffer() {
        let err = BgraImage::try_new(4, 4, vec![0u8; 10]).unwrap_err();
        assert!(matches!(err, DecodeError::InvalidBuffer(_)));
    }
}
